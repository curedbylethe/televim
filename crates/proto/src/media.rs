//! A message's attachment, fetched or streamed.
//!
//! The framework does the work: it re-reads the message, finds the file the
//! media names, and transfers it. Nothing here builds a request or names a
//! `grammers` type — see `proto`'s module documentation for why that rule
//! exists, and why the wrapper belongs on the other side of it.
//!
//! # Why the identifier is narrowed here
//!
//! Telegram numbers messages with an `i32` and the workspace counts in `i64`,
//! so an identifier outside the wire's range cannot name a message. That is a
//! fact about the two number spaces meeting in this crate, which is why it is
//! [`ProtoError::MessageIdOutOfRange`] here and not something the framework
//! reports — and it is answered before the request, not after.
//!
//! # The embedded thumbnail
//!
//! A message's media usually carries a small preview, and [`ProtoClient::embedded_thumbnail`]
//! hands those bytes back without a download: they are part of the message the
//! fetch already returned. The bytes are an opaque buffer here — `domain` never
//! sees them, and `MediaKind` stays a payload-free description.

#[cfg(feature = "live")]
use crate::ProtoError;
#[cfg(feature = "live")]
use crate::types::{ProtoMessage, framework_media_kind};
#[cfg(feature = "live")]
use domain::message::{MediaKind, Message};
#[cfg(feature = "live")]
use std::path::{Path, PathBuf};
#[cfg(feature = "live")]
use std::sync::Arc;
#[cfg(feature = "live")]
use std::sync::atomic::AtomicBool;

/// Narrows a message identifier to the range Telegram numbers messages in.
///
/// Reported rather than converted: saturating would name the newest or oldest
/// message the account holds, and a download of the wrong message is worse than
/// no download at all.
#[cfg(feature = "live")]
fn narrow(chat_id: i64, message_id: i64) -> Result<i32, ProtoError> {
    let narrowed = i32::try_from(message_id);

    if narrowed.is_err() {
        tracing::warn!(
            chat_id,
            message_id,
            "a download was asked for a message identifier telegram could not have numbered"
        );
    }

    narrowed.map_err(|_| ProtoError::MessageIdOutOfRange {
        peer_id: chat_id,
        id: message_id,
    })
}

#[cfg(feature = "live")]
impl crate::ProtoClient {
    /// Uploads and sends a local photo or document to a conversation.
    ///
    /// Progress counts bytes read by the upload stream, not bytes acknowledged
    /// by Telegram. Cancellation is cooperative: a part already in flight can
    /// still reach Telegram.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::Framework`] when the file cannot be read, upload
    /// fails, or Telegram refuses to send the message.
    pub async fn send_attachment(
        &self,
        chat_id: i64,
        path: &Path,
        kind: MediaKind,
        progress: impl Fn(u64, u64) + Send,
        cancel: Arc<AtomicBool>,
    ) -> Result<Message, ProtoError> {
        let sent = self
            .inner()
            .send_attachment(chat_id, path, framework_media_kind(kind), progress, cancel)
            .await?;

        Ok(Message::from(ProtoMessage::from(sent)))
    }

    /// Sends one attachment or an album. Progress covers all files.
    /// Only messages present in the returned updates are available.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::Framework`] for invalid input, cancellation or transfer failure.
    pub async fn send_media_group(
        &self,
        chat_id: i64,
        paths: &[PathBuf],
        kind: MediaKind,
        caption: &str,
        progress: impl Fn(u64, u64) + Send,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<Message>, ProtoError> {
        let sent = self
            .inner()
            .send_media_group(
                chat_id,
                paths,
                framework_media_kind(kind),
                caption,
                progress,
                cancel,
            )
            .await?;
        Ok(sent
            .into_iter()
            .map(ProtoMessage::from)
            .map(Message::from)
            .collect())
    }

    /// Sends an Ogg Opus recording as a voice message. Duration is in seconds.
    ///
    /// # Errors
    ///
    /// Returns [`ProtoError::Framework`] for invalid input, cancellation or transfer failure.
    pub async fn send_voice(
        &self,
        chat_id: i64,
        bytes: &[u8],
        duration: i32,
        progress: impl Fn(u64, u64) + Send,
        cancel: Arc<AtomicBool>,
    ) -> Result<Message, ProtoError> {
        let sent = self
            .inner()
            .send_voice(chat_id, bytes, duration, progress, cancel)
            .await?;
        Ok(Message::from(ProtoMessage::from(sent)))
    }

    /// Streams the media a message carries to `sink`, one chunk at a time.
    ///
    /// `chat_id` is the bare identifier of the conversation, the same number the
    /// history fetch takes, and the message must be one that conversation's peer
    /// cache can address.
    ///
    /// `sink` is called with each chunk, the total bytes so far, and the size
    /// Telegram declared when it declared one; returning `false` stops the
    /// transfer. The bytes are never collected here, so a caller can stream an
    /// attachment far larger than the program's memory budget.
    ///
    /// # Errors
    ///
    /// - [`ProtoError::MessageIdOutOfRange`] — the identifier could not have
    ///   been numbered by Telegram, so it names no message.
    /// - [`ProtoError::Framework`] — the conversation is not in the peer cache,
    ///   the message carries nothing that can be fetched
    ///   (`FrameworkError::MediaUnavailable`), the sink stopped the transfer
    ///   (`FrameworkError::DownloadAborted`), or a request failed.
    pub async fn download_media_to(
        &self,
        chat_id: i64,
        message_id: i64,
        sink: impl FnMut(&[u8], usize, Option<usize>) -> bool,
    ) -> Result<(), ProtoError> {
        let target = narrow(chat_id, message_id)?;

        self.inner()
            .download_media_to(chat_id, i64::from(target), sink)
            .await?;

        tracing::debug!(chat_id, message_id, "streamed a message's media");

        Ok(())
    }

    /// Fetches the bytes of the media a message carries in one piece.
    ///
    /// For a caller with nowhere to stream to — a sticker decoded in memory once
    /// it is whole. The file path uses
    /// [`download_media_to`](Self::download_media_to), so a large attachment is
    /// never held whole.
    ///
    /// # Errors
    ///
    /// - [`ProtoError::MessageIdOutOfRange`] — the identifier could not have been
    ///   numbered by Telegram, so it names no message.
    /// - [`ProtoError::Framework`] — the conversation is not in the peer cache,
    ///   the message carries nothing that can be fetched
    ///   (`FrameworkError::MediaUnavailable`), or a request failed.
    pub async fn download_media(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Vec<u8>, ProtoError> {
        let target = narrow(chat_id, message_id)?;

        let bytes = self
            .inner()
            .download_media(chat_id, i64::from(target))
            .await?;

        tracing::debug!(
            chat_id,
            message_id,
            bytes = bytes.len(),
            "downloaded a message's media"
        );

        Ok(bytes)
    }

    /// Reads the thumbnail a message's media already carries, if it has one.
    ///
    /// The bytes ride on the message, so no download is asked for: the message
    /// is re-read exactly as [`download_media_to`](Self::download_media_to)
    /// re-reads it, and `Ok(None)` is an ordinary answer — a message whose media
    /// carries no embedded preview. The bytes are an opaque buffer: `domain`
    /// never sees them, and `MediaKind` stays payload-free.
    ///
    /// # Errors
    ///
    /// - [`ProtoError::MessageIdOutOfRange`] — the identifier could not have
    ///   been numbered by Telegram, so it names no message.
    /// - [`ProtoError::Framework`] — the conversation is not in the peer cache,
    ///   or a request failed.
    pub async fn embedded_thumbnail(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Option<Vec<u8>>, ProtoError> {
        let target = narrow(chat_id, message_id)?;

        let thumbnail = self
            .inner()
            .embedded_thumbnail(chat_id, i64::from(target))
            .await?;

        if let Some(bytes) = &thumbnail {
            tracing::debug!(
                chat_id,
                message_id,
                bytes = bytes.len(),
                "read a message's embedded thumbnail"
            );
        }

        Ok(thumbnail)
    }
}

#[cfg(all(test, feature = "live"))]
mod live_tests {
    use super::*;

    /// The transfer itself needs a datacenter, so what runs on CI is the one
    /// decision this crate makes: an identifier outside the wire's range names
    /// no message, and is refused before a request rather than after one.
    #[test]
    fn an_identifier_outside_telegrams_range_names_no_message() {
        assert_eq!(narrow(42, 7).ok(), Some(7));
        assert_eq!(narrow(42, i64::from(i32::MAX)).ok(), Some(i32::MAX));

        assert!(
            matches!(
                narrow(42, i64::from(i32::MAX) + 1),
                Err(ProtoError::MessageIdOutOfRange { peer_id: 42, id })
                    if id == i64::from(i32::MAX) + 1
            ),
            "one past the wire's range cannot be narrowed, and both numbers travel \
             with the refusal — an identifier that cannot exist is only actionable \
             together with the conversation it was addressed to"
        );
    }
}
