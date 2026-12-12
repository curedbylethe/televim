//! Uploads a local attachment and sends it as a message.
//!
//! `grammers` exposes the upload stream but no progress or cancellation hook.
//! [`ProgressReader`] supplies both by wrapping the file reader: progress counts
//! bytes read by the upload, and cancellation takes effect at the next read.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use grammers_client::media::{Attribute, InputMedia};
use grammers_client::message::InputMessage;
use grammers_client::session::types::PeerRef;
use tokio::io::{AsyncRead, ReadBuf};

use crate::client::Client;
use crate::error::{FrameworkError, RequestError};
use crate::history::message_from_raw;
use crate::media::MediaKind;
use crate::updates::MessageInfo;

impl Client {
    /// Uploads and sends a local photo or document to a conversation.
    ///
    /// Progress reports bytes read by the upload stream, not bytes acknowledged
    /// by Telegram. Cancellation is cooperative: a part already in flight can
    /// still reach Telegram.
    pub async fn send_attachment(
        &self,
        peer_id: i64,
        path: &Path,
        kind: MediaKind,
        progress: impl Fn(u64, u64) + Send,
        cancel: Arc<AtomicBool>,
    ) -> Result<MessageInfo, FrameworkError> {
        self.send_media_group(peer_id, &[path.to_owned()], kind, "", progress, cancel)
            .await?
            .pop()
            .ok_or_else(|| RequestError::Deserialize("missing attachment message".into()).into())
    }

    /// Sends one attachment or an album with a caption on the first item.
    /// Only messages present in the returned updates are available.
    pub async fn send_media_group(
        &self,
        peer_id: i64,
        paths: &[PathBuf],
        kind: MediaKind,
        caption: &str,
        mut progress: impl Fn(u64, u64) + Send,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<MessageInfo>, FrameworkError> {
        validate_group(paths.len(), caption)?;
        let peer = self
            .peer_ref(peer_id)
            .ok_or(FrameworkError::UnknownPeer(peer_id))?;
        let (sizes, total) = attachment_sizes(paths, &cancel).await?;
        let mut album = Vec::with_capacity(paths.len());
        let mut offset = 0;
        for (path, size) in paths.iter().zip(sizes) {
            check_cancel(&cancel)?;
            let file = tokio::fs::File::open(path)
                .await
                .map_err(|error| unreadable(path, &error))?;
            let mut reader = ProgressReader::new(file, total, &mut progress, Arc::clone(&cancel));
            reader.sent = offset;
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let uploaded = self
                .inner()
                .upload_stream(&mut reader, size, name)
                .await
                .map_err(|error| map_upload_error(path, &error))?;
            check_cancel(&cancel)?;
            if paths.len() == 1 {
                let input = InputMessage::new().text(caption);
                let input = if sends_as_photo(kind) {
                    input.photo(uploaded)
                } else {
                    input.file(uploaded)
                };
                return Ok(vec![self.send_single(peer_id, peer, input).await?]);
            }
            let media = InputMedia::new().caption(item_caption(album.len(), caption));
            album.push(if sends_as_photo(kind) {
                media.photo(uploaded)
            } else {
                media.file(uploaded)
            });
            offset += size as u64;
        }

        check_cancel(&cancel)?;
        let messages = Box::pin(self.inner().send_album(peer, album))
            .await
            .map_err(|error| RequestError::from_invocation(&error))?;
        self.flush_session();
        Ok(messages
            .into_iter()
            .flatten()
            .filter_map(|message| message_from_raw(&message.raw, peer_id))
            .collect())
    }

    /// Sends an in-memory Ogg Opus recording with a duration in seconds.
    pub async fn send_voice(
        &self,
        peer_id: i64,
        bytes: &[u8],
        duration: i32,
        progress: impl Fn(u64, u64) + Send,
        cancel: Arc<AtomicBool>,
    ) -> Result<MessageInfo, FrameworkError> {
        let attribute = voice_attribute(bytes, duration)?;
        let peer = self
            .peer_ref(peer_id)
            .ok_or(FrameworkError::UnknownPeer(peer_id))?;
        check_cancel(&cancel)?;
        let mut reader =
            ProgressReader::new(bytes, bytes.len() as u64, progress, Arc::clone(&cancel));
        let uploaded = self
            .inner()
            .upload_stream(&mut reader, bytes.len(), "voice.ogg".into())
            .await
            .map_err(|error| map_upload_error(Path::new("voice.ogg"), &error))?;
        check_cancel(&cancel)?;
        let input = InputMessage::new()
            .mime_type("audio/ogg")
            .document(uploaded)
            .attribute(attribute);
        self.send_single(peer_id, peer, input).await
    }

    async fn send_single(
        &self,
        peer_id: i64,
        peer: PeerRef,
        input: InputMessage,
    ) -> Result<MessageInfo, FrameworkError> {
        let message = Box::pin(self.inner().send_message(peer, input))
            .await
            .map_err(|error| RequestError::from_invocation(&error))?;
        self.flush_session();
        tracing::debug!(peer_id, message_id = message.id(), "sent an attachment");
        message_from_raw(&message.raw, peer_id)
            .ok_or_else(|| RequestError::Deserialize("invalid attachment message".into()).into())
    }
}

async fn attachment_sizes(
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<(Vec<usize>, u64), FrameworkError> {
    let mut sizes = Vec::with_capacity(paths.len());
    let mut total = 0u64;
    for path in paths {
        check_cancel(cancel)?;
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|error| unreadable(path, &error))?;
        if !metadata.is_file() {
            return Err(unreadable(
                path,
                &io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
            ));
        }
        let size = usize::try_from(metadata.len()).map_err(|_| {
            unreadable(
                path,
                &io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "file is too large on this platform",
                ),
            )
        })?;
        total = total
            .checked_add(metadata.len())
            .ok_or(FrameworkError::InvalidUpload("attachments are too large"))?;
        sizes.push(size);
    }

    Ok((sizes, total))
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), FrameworkError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(FrameworkError::UploadAborted);
    }
    Ok(())
}

fn validate_group(count: usize, caption: &str) -> Result<(), FrameworkError> {
    if !(1..=10).contains(&count) {
        return Err(FrameworkError::InvalidUpload("select 1 to 10 attachments"));
    }
    let chars = caption.chars().count();
    if chars > 1024 {
        return Err(FrameworkError::TextTooLong { chars, limit: 1024 });
    }
    Ok(())
}

fn item_caption(index: usize, caption: &str) -> &str {
    if index == 0 { caption } else { "" }
}

fn voice_attribute(bytes: &[u8], duration: i32) -> Result<Attribute, FrameworkError> {
    if bytes.is_empty() || duration <= 0 {
        return Err(FrameworkError::InvalidUpload(
            "empty recording or invalid duration",
        ));
    }
    Ok(Attribute::Voice {
        duration: Duration::from_secs(duration.unsigned_abs().into()),
        waveform: None,
    })
}

fn unreadable(path: &Path, error: &io::Error) -> FrameworkError {
    FrameworkError::AttachmentUnreadable {
        path: path.to_string_lossy().into_owned(),
        reason: error.to_string(),
    }
}

fn map_upload_error(path: &Path, error: &io::Error) -> FrameworkError {
    if let Some(source) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<AttachmentReadError>())
    {
        FrameworkError::AttachmentUnreadable {
            path: path.to_string_lossy().into_owned(),
            reason: source.0.to_string(),
        }
    } else if error.kind() == io::ErrorKind::Interrupted {
        FrameworkError::UploadAborted
    } else {
        FrameworkError::Request(RequestError::Network(error.to_string()))
    }
}

fn sends_as_photo(kind: MediaKind) -> bool {
    kind == MediaKind::Photo
}

#[derive(Debug)]
struct AttachmentReadError(io::Error);

impl fmt::Display for AttachmentReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl Error for AttachmentReadError {}

struct ProgressReader<S, F> {
    inner: S,
    total: u64,
    sent: u64,
    progress: Box<F>,
    cancel: Arc<AtomicBool>,
}

impl<S, F> ProgressReader<S, F> {
    fn new(inner: S, total: u64, progress: F, cancel: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            total,
            sent: 0,
            progress: Box::new(progress),
            cancel,
        }
    }
}

impl<S, F> AsyncRead for ProgressReader<S, F>
where
    S: AsyncRead + Unpin,
    F: FnMut(u64, u64),
{
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.cancel.load(Ordering::Relaxed) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "attachment upload cancelled",
            )));
        }

        let before = buffer.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buffer) {
            Poll::Ready(Ok(())) => {
                let read = buffer.filled().len() - before;
                if read > 0 {
                    this.sent += read as u64;
                    (this.progress)(this.sent, this.total);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                Poll::Ready(Err(io::Error::other(AttachmentReadError(error))))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Mutex;
    use std::task::{Context, Poll};

    use tokio::io::AsyncReadExt;

    use super::*;

    struct FailedReader {
        kind: io::ErrorKind,
        message: &'static str,
    }

    impl AsyncRead for FailedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::new(self.kind, self.message)))
        }
    }

    #[tokio::test]
    async fn progress_counts_bytes_monotonically_until_end() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let progress_seen = Arc::clone(&seen);
        let cancel = Arc::new(AtomicBool::new(false));
        let bytes = b"upload bytes".to_vec();
        let total = bytes.len() as u64;
        let mut reader = ProgressReader::new(
            Cursor::new(bytes),
            total,
            move |sent, total| {
                progress_seen
                    .lock()
                    .expect("progress lock")
                    .push((sent, total));
            },
            cancel,
        );
        let mut output = Vec::new();

        reader.read_to_end(&mut output).await.expect("read cursor");

        assert_eq!(output, b"upload bytes");
        let seen = seen.lock().expect("progress lock");
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|(sent, seen_total)| *sent <= *seen_total));
        assert!(seen.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        assert_eq!(seen.last(), Some(&(total, total)));
    }

    #[tokio::test]
    async fn cancel_makes_the_next_read_interrupted_and_maps_to_upload_aborted() {
        let cancel = Arc::new(AtomicBool::new(true));
        let mut reader = ProgressReader::new(Cursor::new(b"payload"), 7, |_, _| {}, cancel);
        let mut buffer = [0; 7];

        let error = reader.read(&mut buffer).await.expect_err("cancelled read");

        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(matches!(
            map_upload_error(Path::new("payload"), &error),
            FrameworkError::UploadAborted
        ));
    }

    #[test]
    fn album_limits_and_caption_placement() {
        assert!(validate_group(0, "").is_err());
        assert!(validate_group(1, "").is_ok());
        assert!(validate_group(10, &"é".repeat(1024)).is_ok());
        assert!(validate_group(11, "").is_err());
        assert!(validate_group(2, &"é".repeat(1025)).is_err());
        assert_eq!(item_caption(0, "title"), "title");
        assert_eq!(item_caption(1, "title"), "");
    }

    #[test]
    fn voice_uses_telegram_voice_flag_and_seconds() {
        use crate::tl::enums::DocumentAttribute;
        assert!(voice_attribute(&[], 3).is_err());
        assert!(voice_attribute(b"OggS", 0).is_err());
        assert!(voice_attribute(b"OggS", -1).is_err());
        let attribute = voice_attribute(b"OggS", 3).expect("voice recording");
        assert!(matches!(DocumentAttribute::from(attribute),
            DocumentAttribute::Audio(audio) if audio.voice && audio.duration == 3));
    }

    #[tokio::test]
    async fn album_sizes_follow_selection_order_and_cover_all_files() {
        let dir = tempfile::tempdir().expect("temporary album");
        let paths = [dir.path().join("first"), dir.path().join("second")];
        std::fs::write(&paths[0], b"abcd").expect("first file");
        std::fs::write(&paths[1], b"abc").expect("second file");
        let sizes = attachment_sizes(&paths, &AtomicBool::new(false))
            .await
            .expect("album sizes");
        assert_eq!(sizes, (vec![4, 3], 7));
    }

    #[tokio::test]
    async fn cancellation_after_final_read_blocks_send() {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = |sent, total| {
            assert_eq!((sent, total), (7, 7));
            cancel.store(true, Ordering::Relaxed);
        };
        let mut reader = ProgressReader::new(&b"abc"[..], 7, progress, Arc::clone(&cancel));
        reader.sent = 4;
        reader.read_exact(&mut [0; 3]).await.expect("last read");
        assert!(matches!(
            check_cancel(&cancel),
            Err(FrameworkError::UploadAborted)
        ));
    }

    #[test]
    fn only_photo_kind_uses_photo_upload() {
        assert!(sends_as_photo(MediaKind::Photo));
        assert!(!sends_as_photo(MediaKind::File));
        assert!(!sends_as_photo(MediaKind::Sticker));
    }

    #[tokio::test]
    async fn an_unreadable_path_error_keeps_the_path() {
        let path = Path::new("missing-attachment.png");
        let error = tokio::fs::metadata(path)
            .await
            .expect_err("fixture path does not exist");

        let mapped = unreadable(path, &error);

        assert!(matches!(
            mapped,
            FrameworkError::AttachmentUnreadable { path, .. }
                if path == "missing-attachment.png"
        ));
    }

    #[tokio::test]
    async fn a_local_read_failure_keeps_its_path_and_reason() {
        let mut reader = ProgressReader::new(
            FailedReader {
                kind: io::ErrorKind::PermissionDenied,
                message: "disk read denied",
            },
            10,
            |_, _| {},
            Arc::new(AtomicBool::new(false)),
        );
        let mut buffer = [0; 10];
        let error = reader
            .read(&mut buffer)
            .await
            .expect_err("disk read failure");

        let mapped = map_upload_error(Path::new("attachment.pdf"), &error);

        assert!(matches!(
            mapped,
            FrameworkError::AttachmentUnreadable { path, reason }
                if path == "attachment.pdf" && reason == "disk read denied"
        ));
    }

    #[tokio::test]
    async fn an_interrupted_local_read_is_not_an_upload_cancellation() {
        let mut reader = ProgressReader::new(
            FailedReader {
                kind: io::ErrorKind::Interrupted,
                message: "disk read interrupted",
            },
            10,
            |_, _| {},
            Arc::new(AtomicBool::new(false)),
        );
        let mut buffer = [0; 10];
        let error = reader
            .read(&mut buffer)
            .await
            .expect_err("interrupted disk read");

        let mapped = map_upload_error(Path::new("attachment.pdf"), &error);

        assert!(matches!(
            mapped,
            FrameworkError::AttachmentUnreadable { path, reason }
                if path == "attachment.pdf" && reason == "disk read interrupted"
        ));
    }

    #[test]
    fn upload_io_error_becomes_a_request_failure() {
        let error = io::Error::other("server failed to store uploaded data");
        let mapped = map_upload_error(Path::new("upload.bin"), &error);

        assert!(matches!(
            mapped,
            FrameworkError::Request(RequestError::Network(_))
        ));
    }
}
