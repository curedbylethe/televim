//! Microphone input and in-memory Ogg Opus encoding. The worker owns the
//! device so the time limit also applies while the event loop is busy.

use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ogg::{PacketWriteEndInfo, PacketWriter};
use opus_rs::{Application, OpusEncoder};
use rodio::conversions::SampleRateConverter;
use rodio::cpal::{
    self, FromSample, Sample, SampleFormat, SizedSample,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use rodio::{ChannelCount, SampleRate};

const LIMIT: Duration = Duration::from_secs(300);
const RATE: usize = 48_000;
const FRAME: usize = 960; // 20 ms at 48 kHz

type Voice = Result<(Vec<u8>, i32), String>;

pub(crate) struct Recording {
    input: mpsc::SyncSender<Option<Vec<f32>>>,
    error: Arc<OnceLock<String>>,
    worker: Option<JoinHandle<Voice>>,
}

impl Recording {
    pub(crate) fn start() -> Result<Self, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("No microphone available")?;
        let config = device.default_input_config().map_err(|e| e.to_string())?;
        let rate = SampleRate::new(config.sample_rate()).ok_or("Invalid microphone rate")?;
        let channels = config.channels();
        if channels == 0 {
            return Err("Invalid microphone channel count".into());
        }

        let (input, blocks) = mpsc::sync_channel(16);
        let sender = input.clone();
        let error = Arc::new(OnceLock::new());
        let overflow = error.clone();
        let failure = error.clone();
        let format = config.sample_format();
        let convert = match format {
            SampleFormat::F32 => mono::<f32>,
            SampleFormat::I16 => mono::<i16>,
            SampleFormat::I32 => mono::<i32>,
            SampleFormat::U16 => mono::<u16>,
            _ => return Err(format!("Unsupported microphone format {format}")),
        };
        let stream = device
            .build_input_stream_raw(
                &config.config(),
                format,
                move |data, _| {
                    let samples = convert(data, channels);
                    if samples.is_none() || sender.try_send(samples).is_err() {
                        overflow.get_or_init(|| "Microphone input lost".into());
                    }
                },
                move |e| {
                    failure.get_or_init(|| e.to_string());
                },
                None,
            )
            .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        let fault = error.clone();
        let worker = thread::Builder::new()
            .name("voice".into())
            .spawn(move || {
                let deadline = Instant::now() + LIMIT;
                let source = std::iter::from_fn(|| {
                    if fault.get().is_some() {
                        return None;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero()
                        && let Ok(block) = blocks.recv_timeout(remaining)
                    {
                        return block;
                    }
                    fault.get_or_init(|| "Voice recording exceeds 5 minutes".into());
                    None
                })
                .fuse()
                .flatten();
                let voice = encode(source, rate);
                drop(stream);
                if let Err(e) = &voice {
                    fault.get_or_init(|| e.clone());
                }
                voice
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            input,
            error,
            worker: Some(worker),
        })
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        self.error.get().map_or(Ok(()), |e| Err(e.clone()))
    }

    pub(crate) fn stop(mut self) -> Voice {
        let _ = self.input.send(None);
        let voice = self
            .worker
            .take()
            .expect("active recording")
            .join()
            .map_err(|_| "Voice encoder stopped")?;
        self.check()?;
        voice
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.error.get_or_init(|| "Recording cancelled".into());
            let _ = self.input.try_send(None);
        }
    }
}

fn mono<T: SizedSample>(data: &cpal::Data, channels: u16) -> Option<Vec<f32>>
where
    f32: FromSample<T>,
{
    Some(
        data.as_slice::<T>()?
            .chunks_exact(usize::from(channels))
            .map(|frame| {
                frame.iter().copied().map(f32::from_sample).sum::<f32>() / f32::from(channels)
            })
            .collect(),
    )
}

fn encode(source: impl Iterator<Item = f32>, rate: SampleRate) -> Voice {
    let mut encoder = OpusEncoder::new(48_000, 1, Application::Voip)?;
    encoder.bitrate_bps = 32_000;
    let skip = u16::try_from(encoder.lookahead()).map_err(|_| "Invalid Opus delay")?;
    let mut writer = PacketWriter::new(Vec::new());
    let mut write = |packet: Vec<u8>, end, granule| {
        writer
            .write_packet(packet, 1, end, granule)
            .map_err(|e| e.to_string())
    };
    let mut head = b"OpusHead\x01\x01".to_vec();
    head.extend(skip.to_le_bytes());
    head.extend(48_000_u32.to_le_bytes());
    head.extend([0; 3]);
    write(head, PacketWriteEndInfo::EndPage, 0)?;
    write(
        b"OpusTags\x07\0\0\0televim\0\0\0\0".to_vec(),
        PacketWriteEndInfo::EndPage,
        0,
    )?;

    // Flush the encoder delay. The last granule excludes frame padding.
    let mut samples = SampleRateConverter::new(
        source,
        rate,
        SampleRate::new(48_000).expect("positive rate"),
        ChannelCount::MIN,
    )
    .chain(std::iter::repeat_n(0.0, usize::from(skip)))
    .peekable();
    let mut total = 0;
    let mut packet = [0; 1275];
    loop {
        let mut frame = [0.0; FRAME];
        for (out, sample) in frame.iter_mut().zip(samples.by_ref()) {
            *out = sample;
            total += 1;
        }
        if total <= usize::from(skip) {
            return Err("No microphone samples".into());
        }
        let len = encoder.encode(&frame, FRAME, &mut packet)?;
        let last = samples.peek().is_none();
        let end = if last {
            PacketWriteEndInfo::EndStream
        } else {
            PacketWriteEndInfo::NormalPacket
        };
        write(packet[..len].to_vec(), end, total as u64)?;
        if last {
            break;
        }
    }
    let duration = (total - usize::from(skip)).div_ceil(RATE);
    Ok((
        writer.into_inner(),
        i32::try_from(duration).map_err(|_| "Recording too long")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ogg::PacketReader;
    use opus_rs::OpusDecoder;
    use std::io::Cursor;

    #[test]
    fn empty_recording_fails() {
        assert!(
            encode(
                std::iter::empty(),
                SampleRate::new(48_000).expect("positive rate")
            )
            .is_err()
        );
    }

    #[test]
    fn resamples_mono_input() {
        let input = std::iter::repeat_n(0.0, 24_001);
        let (_, seconds) =
            encode(input, SampleRate::new(24_000).expect("positive rate")).expect("resample");
        assert_eq!(seconds, 2);
    }

    #[test]
    fn voice_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let input = (0_i16..24_001).map(|i| (f32::from(i) * 0.1).sin() * 0.2);
        let (bytes, seconds) = encode(input, SampleRate::new(48_000).expect("positive rate"))?;
        assert_eq!(seconds, 1);
        let mut reader = PacketReader::new(Cursor::new(bytes));
        let head = reader.read_packet_expected()?.data;
        assert!(head.starts_with(b"OpusHead\x01\x01"));
        let skip = u16::from_le_bytes([head[10], head[11]]);
        assert!(reader.read_packet_expected()?.data.starts_with(b"OpusTags"));
        let mut decoder = OpusDecoder::new(48_000, 1)?;
        let mut pcm = [0.0; FRAME];
        let mut audible = false;
        loop {
            let packet = reader.read_packet_expected()?;
            assert_eq!(decoder.decode(&packet.data, FRAME, &mut pcm)?, FRAME);
            audible |= pcm.iter().any(|s| s.abs() > 0.01);
            if packet.last_in_stream() {
                assert_eq!(packet.absgp_page(), 24_001 + u64::from(skip));
                break;
            }
        }
        assert!(audible);
        Ok(())
    }
}
