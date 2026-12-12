//! The network half of the application.
//!
//! `app` is the composition root: the one crate that may hold a framework
//! `Client` and the `proto` wrapper around it at the same time. This module is
//! where those two meet the event loop, and it is deliberately the only place
//! that knows both halves exist.
//!
//! # What it does
//!
//! Three things, in order of how much they decide:
//!
//! * **Brings the client up** — build it from the configuration, fetch the chat
//!   list and take the update feed **when the stored session is signed in**, and
//!   run the sign-in flow when it is not. Every failure is reported to the screen
//!   rather than raised, because a client that cannot connect is a state the
//!   reader is in, not a crash.
//! * **Asks for pages** — after every event and every tick, the conversation on
//!   show is asked what it needs next, and a fetch is spawned for it. The fetch
//!   runs as its own task so that a round trip does not stop the reader's
//!   keystrokes from being read.
//! * **Folds in what arrives** — a page, an update, or the chat list.
//!
//! # What is decided here rather than performed
//!
//! Everything with a rule in it is a function over the state, so it can be
//! tested without a client, a runtime or a datacenter: [`wanted`] decides which
//! page to ask for, [`open_first_chat`] decides what a fetched list means for
//! the screen, and [`backoff`] decides how long to leave a failure alone. The
//! rest of this module is what performs those decisions.
//!
//! # Where the cursor lives
//!
//! A [`HistoryCursor`] belongs to `proto`, and `tui` may not name `proto` — so
//! the cursor lives here, beside the loop, and the window is told only what it
//! needs to know: that a direction has run out. That is the one fact the trigger
//! cannot work out for itself, because a short page and the last full one look
//! the same once they are in the window.
//!
//! The same is true of the sign-in tokens — [`LoginCode`] and
//! [`PasswordChallenge`], which are `proto` types `tui` may not name — and of
//! the store the session went into. [`State`] holds them, so the one module that
//! may see both halves sees them in one place.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use domain::chat::Chat;
use domain::global_search::{GlobalHit, SearchSpec};
use domain::history::ConversationView;
use domain::message::{MediaKind, Message, ReactionCount, Translation};
use domain::search::SEARCH_MATCHES;
use domain::updates::{ChatList, UpdateEvent, sorts_before};
use domain::user::UserCandidate;
use proto::{
    HistoryCursor, HistoryPage, LoginCode, PasswordChallenge, ProtoClient, ProtoError,
    SearchResults, SignIn, UpdateStream,
};
use telegram_framework::{
    ClientBuilder, FileStore, FrameworkError, KeyProvider, KeyringKeyProvider, PASSWORD_ATTEMPTS,
    PassphraseProvider, PreloadedStore, Refusal, RequestError, SessionError, SessionStore,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tui::app::{Action, App, ConnectionState, FetchDirection, Jump, JumpKind, LoginField};
use tui::state::playback::NowPlaying;

use crate::accounts::{self, AccountSlot, SessionTarget, SlotPaths, SlotStore};
use crate::config::{Config, DEFAULT_HISTORY_LIMIT_BYTES, ReadReceiptMode};
use crate::draft_store::DraftFile;
use crate::history_store::{
    ArchivedPage, HISTORY_CACHE_PEERS, HistoryCache, HistoryFile, HistoryTag, PageKind,
};
use crate::media_cache::{ContentHasher, Key, MediaCache};
use crate::notify::{DesktopNotifier, Notice, Notifier, body_line};
use crate::outbox_store::{OutboxEntry, OutboxFile, restore_outbox};
use crate::player::{Playback, Player};
use crate::profile;
use crate::runtime::AppEvent;
use crate::update;

/// How many messages one page holds.
///
/// Telegram will not return more than this in one answer, so it is both the size
/// asked for and the size a short page is measured against — the framework
/// clamps to the same number, and `proto` reads the clamped value back to decide
/// whether a direction has run out.
const PAGE: usize = 100;

/// How many pinned messages one conversation is asked for.
///
/// The same bound the view keeps its identifiers under — a pin the list could
/// never mark is a row the marker would disagree with — and the list is drawn, so
/// more than this is a list nobody scrolls to the end of.
const PINNED_LIMIT: usize = domain::history::PINNED_IDS;

/// Why a short run stops: the archive has reached its configured limit, so
/// older history is not downloaded. Not a failure, so not `history:`.
const ARCHIVE_FULL_LABEL: &str = "archive full — older history stops here";

/// Catch-up replay older than this cannot interrupt the reader.
const NOTIFY_FRESH_SECS: i64 = 120;

/// How long to wait before asking for a page again after a failure.
///
/// Only used when Telegram did not say how long to wait: its own answer is the
/// useful one, and a fixed backoff is either too short to satisfy it or too long
/// for a failure that will pass on its own.
/// How long a reconnected feed must stay up before it earns another automatic
/// reconnect.
const RECONNECT_STABLE_FOR: Duration = Duration::from_secs(600);

const RETRY: Duration = Duration::from_secs(5);

const SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a naturally ended feed may take to record its position. A manual
/// reconnect does not wait on this: it drops the feed without recording it.
const FEED_FINISH_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times the launch chat-list fetch is asked for before the bring-up is
/// called a failure.
///
/// A bound rather than an open loop because every attempt is another request
/// Telegram may refuse: an unbounded retry against a session it has decided
/// against is a client that never says it is offline. Three is the same bound
/// the two-factor password gets, and it buys two waits — a transient refusal
/// and a flood wait that fits inside one of them.
const CHAT_LIST_ATTEMPTS: u8 = 3;

/// Something that happened away from the keyboard.
pub enum Event {
    /// A durable text send settled under the account that started it.
    OutboxSent {
        generation: u64,
        chat_id: i64,
        temp_id: i64,
        result: Result<Message, ProtoError>,
    },

    /// A durable text send did not answer within the send timeout.
    SendTimedOut {
        generation: u64,
        chat_id: i64,
        temp_id: i64,
    },

    /// The machine carries no application credentials, so there is nothing to
    /// connect as.
    ///
    /// Its own event rather than an [`Event::Offline`], because nothing failed:
    /// there is no client to build and no session to fetch, and the screen's
    /// answer is a sentence about the configuration rather than a failure.
    NoCredentials,

    /// The client is up, the chat list has been fetched, and the account's own
    /// profile has been read.
    Ready {
        /// The wrapper the fetches go through.
        client: Arc<ProtoClient>,

        /// The conversations, newest first.
        chats: Vec<Chat>,

        /// The conversations in the archive folder.
        archived: Vec<Chat>,

        /// The account's own profile, or why there is not one.
        ///
        /// Its own `Result` rather than a second event, because a profile that
        /// could not be read is not a failure of the client: the conversations
        /// are there, and the screen is usable. It travels with the rest of what
        /// "the client is up" means, so the two cannot be applied apart.
        ///
        /// **Three answers, and the empty one is not a failure.**
        /// `Ok(account)` is signed in. `Err(String::new())` is *no session at
        /// all* — the signed-out card, which is a state and not a reason, so it
        /// carries no reason. `Err(reason)` is signed in and the profile read
        /// failed, and the reason is what the card draws under it.
        account: Result<domain::account::Account, String>,

        /// Where the session is kept, as the panel says it.
        session_store: tui::SessionStore,
    },

    /// Telegram accepted a number and sent its code, or refused the request.
    ///
    /// The number travels back because the panel draws where the code went, and
    /// the configuration's copy is a pre-fill rather than the answer: a reader
    /// who changed it must be told about the number that was actually used.
    CodeRequested {
        /// The number the request went out with, as the reader gave it.
        phone: String,

        /// The code to redeem, or why there is not one.
        result: Result<LoginCode, ProtoError>,
    },

    /// A login code was redeemed, or refused.
    ///
    /// A completed step does not merely clear the overlay: the account it named
    /// arrives here, and the chat list and the feed are fetched behind it, so
    /// "you are in" reaches the screen through [`Event::Ready`] either way.
    SignedIn {
        /// The account, the password step to come, or why there is neither.
        result: Result<SignIn, ProtoError>,
    },

    /// A two-factor password was checked, or refused.
    ///
    /// Its own event rather than another [`Event::SignedIn`] because the
    /// question is different and the count is different: only a password answer
    /// carries attempts left, and a panel counting them for the wrong step would
    /// count something Telegram did not count.
    PasswordChecked {
        /// The account, or why it is not signed in.
        result: Result<SignIn, ProtoError>,
    },

    /// A stored session that could not be read has been discarded, and the
    /// startup is carrying on without one.
    ///
    /// Its own event rather than an [`Event::Offline`] because nothing failed:
    /// the bytes were unusable, the reader is being asked to sign in again, and
    /// the [`Event::Ready`] that follows is the signed-out screen doing its
    /// ordinary work. A sentence of its own rather than a reason on the account,
    /// because the empty account already means "no session at all" and a reason
    /// there would turn the sign-in form into an error card.
    SessionDiscarded(String),

    /// An export of the session finished, or was refused; the sentence says which.
    SessionMoved(String),

    /// An import wrote the session into the configured store, and the client is
    /// to be brought up again on it.
    SessionImported(String),

    /// The session file needs a passphrase: none was available, or the one
    /// tried did not open it. The screen asks for one.
    SessionKeyRequired {
        /// A key was tried and the file refused it, rather than none being found.
        rejected: bool,
    },

    /// A passphrase change finished, or was refused.
    ///
    /// `Ok` carries the new passphrase, so this process keeps opening the files
    /// with it. Nothing was written unless it is `Ok`.
    PassphraseChanged(Result<tui::app::Secret, String>),

    /// A legacy plaintext session file was read and sealed in place.
    ///
    /// Once: the file is sealed afterwards, so no later bring-up finds it plain.
    SessionResealed(String),

    /// The client could not be brought up.
    ///
    /// Carries the reason, and the chain behind it: the screen has one line to
    /// say what went wrong, and the most specific answer is the useful one.
    Offline(anyhow::Error),

    /// The launch chat-list fetch failed and is being asked again.
    ///
    /// Its own event rather than a second [`Event::Offline`] because nothing has
    /// failed yet: the screen has one line to spend, and the reader watching a
    /// launch they expect to end in a chat list is better told that the wait is
    /// a wait with a reason and an end than shown an `offline:` they may not be
    /// able to clear. The [`Event::Offline`] behind it comes only once the
    /// attempts are spent.
    ChatListRetrying(ChatListRetry),

    /// The chat list requested after a live message named an unknown chat.
    ChatListRefreshed {
        generation: u64,
        result: Result<Vec<Chat>, ProtoError>,
    },

    /// A feed read failed and is being waited out.
    ///
    /// Its own event rather than silence because the reader watching a live
    /// feed is owed the same account a launch gets: the wait is a wait with a
    /// reason and an end. The [`Event::FeedEnded`] behind it comes only once
    /// the errors are past their bound.
    FeedRetrying(FeedRetry),

    /// The update feed has been read to its end.
    ///
    /// The feed ends when the client shuts down, and `None` is that. Its own
    /// event rather than an [`Event::Offline`] because nothing has failed yet:
    /// the app rebuilds the client from the stored session and takes a new feed,
    /// and only when that reconnect cannot be made — or the feed ends again
    /// before any update has arrived — does the reader see an `offline:`.
    FeedEnded,

    /// A feed is up. Its pump is spawned after this event is sent, so the
    /// sender is in place before any end of that feed can be read. Sending on
    /// `cancel` ends the feed without recording its position.
    FeedStarted(oneshot::Sender<()>),

    /// A page came back, or the fetch that asked for it failed.
    History {
        /// What was asked for.
        direction: FetchDirection,

        /// The id the page was counted from, exclusive: the oldest loaded for
        /// an older page, the newest loaded for a newer one, nothing for the
        /// newest page.
        ///
        /// Taken from the cursor *before* the fetch moved it, because that is
        /// what says whether the page joins the cached history: the cursor
        /// below has already been moved onto the page itself.
        anchor: Option<i64>,

        /// The cursor the fetch ended with.
        ///
        /// Sent back rather than kept here because only the fetch knows whether
        /// the page was short, and that is what settles a direction.
        cursor: HistoryCursor,

        /// The feed generation the page was requested under, read when the
        /// fetch was spawned rather than when it lands.
        ///
        /// A page from an older generation was fetched by a client that has
        /// since gone, and is dropped whole: it knows nothing of what the
        /// reconnect missed, so it must not mark a cached run current.
        generation: u64,

        /// The page — its messages, oldest first, and the reactions they carry —
        /// or why there is not one.
        result: Result<HistoryPage, ProtoError>,
    },

    /// A bounded archive page read on the blocking pool.
    ArchivedPage {
        key: ArchiveReadKey,
        result: Result<(Vec<Message>, Option<i64>), String>,
    },

    /// A page came back around a message the reader jumped to, or the fetch that
    /// asked for it failed.
    ///
    /// Its own event rather than another direction, because what it replaces is
    /// not an end of the window: the page lands somewhere the reader named, and
    /// the only thing that says whether it is still wanted is the target.
    Jumped {
        /// What was asked for.
        jump: Jump,

        /// The cursor for the conversation the page belongs to.
        ///
        /// A page that replaces the window is the caller's to report, so the
        /// cursor travels with the answer rather than being updated where the
        /// fetch ran.
        cursor: HistoryCursor,

        /// The feed generation the jump was asked under, as for
        /// [`Event::History`]: an answer from an older one is dropped.
        generation: u64,

        /// The page, oldest first, or why there is not one.
        result: Result<HistoryPage, ProtoError>,
    },

    /// A contact's profile came back, or the read failed.
    ///
    /// The `peer_id` is the card that asked, and a card the reader has since left
    /// is not the one this answer belongs to — which is checked when it is applied
    /// rather than here, because only the screen knows which card is on show.
    Contact {
        /// Bare identifier of the person who was asked about.
        peer_id: i64,

        /// Their profile and block state, or why there is not one.
        result: Result<domain::account::UserProfile, ProtoError>,
    },

    /// The contact directory came back, or the fetch failed.
    ///
    /// No identifier travels with it: there is one directory, and the list that
    /// asked is the only one that can be on show when the answer lands.
    Contacts {
        result: Result<Vec<UserCandidate>, ProtoError>,
    },

    /// One conversation's pinned messages came back, or the fetch failed.
    ///
    /// The chat travels with it: the reader can leave a conversation while the
    /// list is on its way, and an answer about another chat is not the list on
    /// show — which is checked where it is applied, because only the screen knows
    /// which overlay is up.
    PinnedList {
        /// The conversation whose pins were asked for.
        chat_id: i64,

        /// The pinned messages, newest first, or why there are none.
        result: Result<Vec<Message>, ProtoError>,
    },

    /// An archive change came back, or the request failed.
    Archived {
        chat_id: i64,
        archived: bool,
        result: Result<(), ProtoError>,
    },

    /// A block change came back, or the request failed.
    Blocked {
        peer_id: i64,
        name: String,
        blocked: bool,
        result: Result<(), ProtoError>,
    },

    /// The history file took the local names renamed since its last write, or
    /// could not hold them.
    ///
    /// Only the outcome: the name is already on screen, and only a failure has
    /// anything to say.
    LocalNameSaved { result: Result<(), String> },

    /// A history write failed, so the pages it took are handed back for the
    /// next write rather than lost with the snapshot. The tag names the
    /// account whose write failed, so a cache that has since changed hands
    /// can refuse pages it never owned.
    HistoryWriteFailed {
        pages: Vec<ArchivedPage>,
        tag: HistoryTag,
    },

    /// A conversation deletion came back, or the request failed.
    ConversationDeleted {
        chat_id: i64,
        name: String,
        both: bool,
        result: Result<(), ProtoError>,
    },

    /// A report came back, or the request failed.
    Reported {
        name: String,
        reason: domain::report::ReportReason,
        result: Result<(), ProtoError>,
    },

    /// A send came back, or the request failed.
    Sent {
        /// The account that sent it.
        generation: u64,

        /// The conversation it was sent to, so a result the reader has left can
        /// be dropped.
        chat_id: i64,

        /// The placeholder the message was rendered as.
        temp_id: i64,

        /// The message the server accepted, or why there is not one.
        result: Result<Message, ProtoError>,
    },

    /// Telegram accepted the album, possibly without echoing every message.
    AlbumSent {
        generation: u64,
        chat_id: i64,
        temp_id: i64,
        messages: Vec<Message>,
    },

    /// An attachment upload has read another chunk.
    UploadProgress {
        generation: u64,
        chat_id: i64,
        temp_id: i64,
        sent: u64,
        total: u64,
    },

    /// A media export finished copying to the reader's path.
    MediaExported {
        chat_id: i64,
        message_id: i64,
        kind: MediaKind,
        typed: String,
        result: Result<(), String>,
    },

    /// An edit came back, or the request failed.
    Edited {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message that was edited.
        message_id: i64,

        /// Nothing on success: the new text arrives as an update.
        result: Result<(), ProtoError>,
    },

    /// A reaction change came back, or the request failed.
    ///
    /// Nothing is applied on success: the reaction that landed arrives as a
    /// [`ReactionsChanged`](domain::updates::UpdateEvent::ReactionsChanged)
    /// update, which is the server's answer rather than this client's guess.
    Reacted {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message the reaction was left on.
        message_id: i64,

        /// Nothing on success, or why Telegram refused.
        result: Result<(), ProtoError>,
    },

    /// A pin change came back, or the request failed.
    ///
    /// A success says nothing at all — `P` is silent by design, and the marker
    /// appearing is the answer — while a failure owes the reader a line. The
    /// marker itself arrives as a
    /// [`PinChanged`](domain::updates::UpdateEvent::PinChanged) update.
    Pinned {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message that was pinned or unpinned.
        message_id: i64,

        /// Whether a pin was asked for, so a failure can say which way it failed.
        pin: bool,

        /// Nothing on success, or why Telegram refused.
        result: Result<(), ProtoError>,
    },

    /// A translation came back, or the request failed.
    ///
    /// Its own event rather than a status line from the request: what arrived is
    /// text that has to be stored beside the message it belongs to, in the
    /// conversation on show and nowhere else.
    Translated {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message that was translated.
        message_id: i64,

        /// The translation, or why there is not one.
        result: Result<Translation, ProtoError>,
    },

    /// A pin change came back, or the request failed.
    PinToggled {
        /// The chat whose pin was asked for.
        chat_id: i64,

        /// The pin that was asked for, so a success is applied without asking
        /// the list what it was.
        pinned: bool,

        /// Nothing on success: the list moves here, on the answer.
        result: Result<(), ProtoError>,
    },

    /// A mute change came back, or the request failed.
    MuteSet {
        chat_id: i64,
        muted: bool,
        result: Result<(), ProtoError>,
    },

    /// A manual unread mark change came back, or the request failed.
    UnreadMarked {
        chat_id: i64,
        unread: bool,
        result: Result<(), ProtoError>,
    },

    /// A forward came back, or the request failed.
    Forwarded {
        /// The account that forwarded it.
        generation: u64,

        /// The conversation the messages were forwarded from.
        chat_id: i64,

        /// The conversation they were forwarded to.
        dest_chat_id: i64,

        /// How many messages were asked for.
        requested: usize,

        /// How many landed on success; the failure otherwise.
        result: Result<usize, ProtoError>,
    },

    /// A deletion came back, or the request failed.
    Deleted {
        /// The conversation the messages belonged to. Used only to decide
        /// whether to surface a failure, never to scope the removal.
        chat_id: i64,

        /// The messages that were asked for.
        message_ids: Vec<i64>,

        /// Nothing on success: the messages leave as an update.
        result: Result<(), ProtoError>,
    },

    /// A sign-out was carried out, or the stored session could not be cleared.
    ///
    /// Its own event because it is the only one that *ends* a client: the answer
    /// is not a value to put on screen but a decision about which client there
    /// is, and the reader who asked for it is signed out afterwards.
    LoggedOut {
        /// Nothing on success: the account is gone and the screen says so.
        ///
        /// A failure means the **local** session is still there — the framework
        /// clears the store after a warn-only revocation, so only
        /// `store.session.clear()` can fail and that is the one thing that
        /// decides whether the reader is signed out at all.
        result: Result<(), String>,
    },

    /// Telegram accepted the reader's read marker for a conversation, so its
    /// unread count is cleared on the chat list.
    ///
    /// Sent only on success: a refused marker leaves the count as the server had
    /// it, and the next open asks again.
    ReadMarked {
        /// The account that requested it.
        generation: u64,

        /// The conversation the marker was for.
        chat_id: i64,

        /// The newest message the marker reached, which is what the answer is
        /// recorded against.
        max_id: i64,
    },

    /// The visible-list read fan-out finished.
    BulkReadFinished { done: u32, failed: u32 },

    /// An update arrived for a conversation televim displays.
    Update(UpdateEvent),

    /// A search came back, or the request failed.
    ///
    /// Its own event rather than another direction: a search asks a different
    /// question from "which page does this window need", and its answer writes
    /// only the match list, never the window. The two cannot collide.
    Searched {
        /// The conversation it was for, so a result the reader has left can be
        /// dropped.
        chat_id: i64,

        /// The query, echoed back.
        ///
        /// `chat_id` alone is not the whole identity of an answer: `/foo` and
        /// then `/bar` inside one round trip means foo's answer would otherwise
        /// land on bar's list and the label would name the wrong query. The
        /// reader still wanting the answer is checked against this.
        query: String,

        /// The matching identifiers, oldest first, or why there are none.
        result: Result<SearchResults, ProtoError>,
    },

    /// A global search answered, or failed.
    ///
    /// The spec is echoed back for the same reason as [`Event::Searched`]'s: an
    /// answer to a search the reader has replaced must not replace the newer
    /// list. `append` says whether the answer is a continuation, which joins the
    /// rows already shown rather than replacing them.
    GlobalSearched {
        /// The search it was for, echoed back.
        spec: SearchSpec,

        /// The matches on this page, newest first, or why there are none. Hits
        /// outside the chat list are dropped when this is applied, not here.
        result: Result<proto::search::GlobalSearchResults, ProtoError>,

        /// Whether this page follows the ones already shown.
        append: bool,
    },

    /// A username resolved to the person who owns it, or found nobody.
    ///
    /// `user: None` is not an answer to show: the query was not a handle anyone
    /// owns, and the caller's fallback — the name search — is what supplies a
    /// list. That intermediate state travels as this event's own absence rather
    /// than as a separate event, so the routing rule stays in `looks_like_username`
    /// and the arm that reads it.
    ///
    /// Not an [`Event::Searched`]: a search asks a different question about a
    /// conversation, and its answer writes only that window's match list.
    UserResolved {
        /// The query it was for, echoed back so a late answer can be refused.
        query: String,

        /// The person, or `None` when nobody owns the handle.
        user: Option<UserCandidate>,
    },

    /// A name search listed the people it matched.
    ///
    /// The query is echoed back for the same reason as [`Event::Searched`]'s: a
    /// result for a query the reader has replaced must not land on the newer
    /// list's label.
    UsersListed {
        /// The query it was for, echoed back.
        query: String,

        /// The people the search offered, best first as the server ranked them.
        users: Vec<UserCandidate>,
    },

    /// A user lookup failed.
    ///
    /// Its own event rather than a `Result` on one of the two above, because the
    /// two success shapes differ and a failure is neither: it belongs to the
    /// query, not to a list or to a person.
    UserLookupFailed {
        /// The query it was for, echoed back.
        query: String,

        /// Why the lookup failed, worded for the status line and the label.
        reason: String,
    },

    /// A sticker download that ran off the loop has finished. Settled here,
    /// on the loop, because the cache is single-threaded: the fetch lives in
    /// a task, the answer comes back as this event.
    StickerSettled {
        /// The chat the message is in, echoed back so a reader who has moved
        /// on is not handed a picture for the chat on show.
        chat_id: i64,

        /// The message the sticker belongs to.
        message_id: i64,

        /// The bytes, or why the fetch failed, worded for the log.
        fetched: Result<Vec<u8>, String>,
    },

    /// A media download that ran off the loop has written its file. Nothing has
    /// opened it yet: the path waits in [`State::media`] for the viewer.
    MediaSaved {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message whose media was saved.
        message_id: i64,

        /// The temp file the media was written to, whole.
        path: PathBuf,

        /// What the media is, so the loop can pick its viewer.
        kind: MediaKind,
    },

    /// A media download that ran off the loop has not written a file, worded
    /// for the status line.
    MediaFailed {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message whose media was asked for.
        message_id: i64,

        /// Why no file was written, with the fact that none was.
        reason: String,
    },

    /// A media download has collected another chunk. Nothing settles on it: the
    /// reader's view of the transfer is drawn from it, and the transfer goes on.
    MediaProgress {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message whose media is downloading.
        message_id: i64,

        /// The bytes collected so far.
        downloaded: usize,

        /// The size Telegram declared, when it declared one.
        total: Option<usize>,
    },

    /// A media download was stopped on the reader's request. No file was
    /// written, so there is nothing for a viewer to open.
    MediaCancelled {
        /// The conversation the message belongs to.
        chat_id: i64,

        /// The message whose download was stopped.
        message_id: i64,
    },
}

/// What a chat-list retry in progress has to say about itself.
///
/// One type rather than four fields on the event, because the whole of it is one
/// sentence: none of the reason, the wait, or the count is read apart from the
/// others, and a reader told the client is retrying is owed all three at once.
pub struct ChatListRetry {
    /// Why the attempt that just failed failed.
    reason: ProtoError,

    /// How long until the next attempt, which is [`backoff`]'s answer: Telegram's
    /// own wait when it gave one, the fixed `RETRY` otherwise.
    delay: Duration,

    /// The attempt that failed, of `attempts` in all.
    ///
    /// Counted as attempts *made*, so the last one to be reported is the second
    /// — the third either succeeds, and its [`Event::Ready`] is the answer, or
    /// fails, and its `offline:` is.
    attempt: u8,

    /// The bound those attempts are counted against.
    attempts: u8,
}

/// What a feed retry in progress has to say about itself.
///
/// One type rather than four fields on the event, because the whole of it is one
/// sentence: none of the reason, the wait, or the count is read apart from the
/// others, and a reader watching a live feed is owed all three at once — the
/// same account a launch gets from [`ChatListRetry`].
pub struct FeedRetry {
    /// Why the read that just failed failed.
    reason: ProtoError,

    /// How long until the next read, which is [`backoff`]'s answer: Telegram's
    /// own wait when it gave one, the fixed `RETRY` otherwise.
    delay: Duration,

    /// The failure being waited out, of `attempts` in all.
    ///
    /// Counted as failures *seen*, so the first one to be reported is the
    /// first — every wait inside the bound is slept, and only the error past
    /// it ends the feed.
    attempt: u8,

    /// The bound those failures are counted against.
    attempts: u8,
}

/// Where the reader was when an account was detached, for the `Ready` that
/// signs the next one in to put them back.
///
/// **A peer id and one boolean, and nothing else.** Message ids are a
/// per-account sequence, so no cursor can be mapped across accounts; the
/// window, the words in the input line, the register and the selection belong
/// to the account that is leaving. The id is enough because Telegram user ids
/// are global and the chat list is private users only, so the same id names
/// the same person under either account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CarriedPlace {
    /// The open conversation's peer id, or `None` when nothing was open.
    pub chat_id: Option<i64>,

    /// Whether the reader was at the newest message, which is the only thing
    /// the place can still say about where in the conversation they were.
    pub followed: bool,
}

/// The switch in progress: the slot being left, and what the bring-up opens.
///
/// One value rather than two fields, so a switch cannot carry a target without
/// the account it will return to — the cancel path reads both together.
struct Switch {
    from: AccountSlot,
    target: Opening,
}

struct OpenProbe {
    peer: i64,
    seeded: bool,
    started: Instant,
    launched: Option<Instant>,
    authorized: Option<Instant>,
    first_row: Option<Duration>,
    // Zero means pending; a completed fetch stores microseconds plus one.
    fetch: Arc<AtomicU64>,
    applied: Option<(Duration, usize)>,
}

impl OpenProbe {
    fn new(peer: i64, seeded: bool, started: Instant, launched: Option<Instant>) -> Self {
        Self {
            peer,
            seeded,
            started,
            launched,
            authorized: crate::runtime::authorization_instant(),
            first_row: None,
            fetch: Arc::new(AtomicU64::new(0)),
            applied: None,
        }
    }

    fn painted(&mut self, now: Instant, has_rows: bool) {
        if has_rows && self.first_row.is_none() {
            self.first_row = Some(now.duration_since(self.started));
        }
    }

    fn auth_to_first_row(&self) -> Option<Duration> {
        (self.started + self.first_row?).checked_duration_since(self.authorized?)
    }
}

/// What the loop knows about the network between events.
#[derive(Default)]
pub struct State {
    open_probe: Option<OpenProbe>,
    open_key: Option<Instant>,
    /// The best-effort desktop notification delivery path, disabled by config.
    notify: Option<Arc<dyn Notifier>>,

    /// Cooperative cancellation token for the active update staging worker.
    update_cancel: Option<Arc<AtomicBool>>,
    /// The client, once it is up.
    client: Option<Arc<ProtoClient>>,

    /// The cursor for the conversation on show, and how long it has to be left
    /// alone.
    history: History,

    /// Which feed instance this is, counted up each time one ends or a `Ready`
    /// brings a new client. Stamped on every history request so a page that
    /// returns under an older count can be told from one asked of the current
    /// client. Unrelated to the media cache's `generation`.
    feed_generation: u64,

    /// The global search jump that a cached message landed on when the
    /// conversation was seeded from the cache, held until the newest page
    /// replaces the window: that page moves the cursor to the end, and the
    /// reader is put back on the message if the page still holds it.
    cached_landing: Option<Jump>,

    /// The cursor the next page of a global search starts after, and the spec it
    /// belongs to.
    ///
    /// Here rather than in `tui` because a cursor is a `proto` type and `tui` may
    /// not name one; the action that asks for the page carries the spec and not
    /// the cursor. It survives a flood wait, so the resume [`drive`] schedules
    /// asks for the same page rather than starting the search again.
    global_next: Option<(SearchSpec, proto::search::GlobalCursor)>,

    /// The sign-in tokens, and the store the session is in.
    ///
    /// Both here for the same reason [`History`] is: they are `proto` and
    /// configuration types that `tui` may not name, and they outlive the request
    /// that made them.
    login: Login,

    /// Where the session went, once bring-up has said so.
    session_store: Option<tui::SessionStore>,

    /// Which account's bytes this run uses.
    ///
    /// A launch resolves it from the index once, and every bring-up — the
    /// launch's, a `:retry`'s, a reconnect's — resolves the same store, or a
    /// reader would be signed in under one account and stored under another.
    /// It changes in exactly one way: when a second account's sign-in is
    /// stored, [`State::adopt_slot`] moves this run onto its paths. Set by the
    /// loop beside [`State::set_draft_file`]; `Legacy` is both a test's state
    /// and the state of an install with no index, which is the same layout.
    slot: AccountSlot,

    /// The account the reader is between: the slot whose client was detached
    /// while a second account signs in, and the opening that account is being
    /// brought up on.
    ///
    /// `Some` *is* the switch state — no client of this account's, none of
    /// its caches in memory, and nothing of it written to disk — and it is what
    /// the loop and the cancel path read. Cleared by the [`Event::Ready`] that
    /// signs the new account in, or by the cancel that gives up on it.
    switching: Option<Switch>,

    /// The reader's place under the account that was detached, held for the
    /// first [`Event::Ready`] after it and taken then whatever that `Ready`
    /// says: a second one must not move the reader again.
    carried_place: Option<CarriedPlace>,

    /// Actions taken off the screen while there was no client to answer them.
    ///
    /// Kept in order for the pass that has one, so a message typed with no
    /// client is not thrown away. At most the one that stopped the drain: a
    /// pass with no client takes the oldest action and holds it there.
    held: VecDeque<Action>,

    /// Where the accounts index goes, when this run keeps one.
    ///
    /// Set by the loop after [`State::new`], like [`State::draft_file`] and for
    /// the same reason — the path is derived from the configuration path, which
    /// `apply` is not handed. `None` wherever no loop set one, which is every
    /// test: no test writes an index beside its fixture.
    accounts_index: Option<PathBuf>,

    /// Where unsent words live on disk, so signing out can remove them.
    ///
    /// Set by the loop after [`State::new`]: the path is derived from the
    /// configuration path, which `apply` cannot be handed — the loop owns it.
    /// `None` wherever no loop set one, which is every test.
    draft_file: Option<DraftFile>,

    outbox_file: Option<OutboxFile>,
    outbox_in_flight: Option<(i64, i64)>,
    // Account changes invalidate completions even when local ids are reused.
    outbox_generation: u64,

    /// The path the configuration was read from.
    ///
    /// The base every account-scoped path is derived from, and the base name of
    /// a configured session file. Kept beside [`State::cfg`] for the same
    /// reason: a re-bring-up inside `apply` has to resolve the same paths the
    /// launch did.
    config_path: PathBuf,

    /// Where read messages and the chat list live on disk: written behind
    /// every page, feed event or list change that changes [`State::cached`],
    /// and removed on sign-out.
    ///
    /// Set by the loop beside [`State::draft_file`], and `None` in the same
    /// places for the same reason — with no file the cache is kept in memory
    /// and never written.
    history_file: Option<HistoryFile>,

    /// The media cache: downloads are looked up in it and stored into it.
    ///
    /// Set by the loop at launch, and `None` in the same places for the same
    /// reason. Shared with the download tasks, which lock it off the loop.
    media_cache: Option<Arc<Mutex<MediaCache>>>,

    /// The cached messages, and where writing them to that file has got to.
    cached: CachedHistory,

    /// The media files saved for the viewer, oldest first.
    ///
    /// Pushed by [`apply`] when a download lands, and taken by the loop with
    /// [`State::take_media`] before it hands the terminal to a viewer.
    media: tui::state::pending::MediaQueue,

    /// The media downloads started and not yet settled, each with the flag its
    /// cancel sets. Settling a download removes its entry.
    media_cancel: Vec<MediaCancel>,

    /// The voice note player. Lives on the loop's thread and holds the audio
    /// device only while a note is held.
    player: Player,

    /// The note the player holds, and the file pinned in the media cache for it.
    playing: Option<Playing>,

    /// The voice message whose download will start playback when it lands, so
    /// the file goes to the player instead of the viewer queue.
    play_pending: Option<(i64, i64)>,

    /// Every download a play asked for that has not settled. Such a file goes to
    /// the player or nowhere, never to the viewer, even when `play_pending` has
    /// moved on to another message.
    play_downloads: Vec<(i64, i64)>,

    recording: Option<(i64, crate::recording::Recording)>,
    recorded: Option<(i64, Vec<u8>, i32)>,

    /// Sources kept for pending and failed attachment sends, keyed by their
    /// negative placeholder ids so a failed upload can be retried.
    pending_uploads: HashMap<i64, PendingAttachment>,

    /// The configuration, and the channel to answer on — the pair bring-up needs
    /// to be run again.
    ///
    /// A sign-out has to rebuild the client rather than reuse it, because
    /// `UpdateRelay::take` is single-shot: a second `subscribe_updates()` on the
    /// same client fails, so a reader who signed out and back in would have a
    /// live-looking UI and no updates for the rest of the process. Rebuilding
    /// needs a `Config`, and `apply` has no way to be handed one — the loop owns
    /// it — so it is kept here, and with the sender that has to go with it.
    ///
    /// **Two `Option`s that are read together and set together.** Either alone
    /// does nothing: a configuration with no channel cannot report what it found,
    /// and a channel with no configuration has nothing to bring up. `None` in
    /// tests is therefore the ordinary case, not a special one.
    cfg: Option<Config>,

    /// A passphrase the reader typed at the prompt, held for this process only.
    ///
    /// Never written to the configuration, a profile or a file, and wiped when
    /// replaced or dropped. [`State::cfg_now`] puts it ahead of whatever the
    /// configuration resolved; it only exists after that failed.
    passphrase: Option<zeroize::Zeroizing<String>>,

    /// The key source the session file and the history cache share.
    ///
    /// Set by the loop at launch, and replaced by [`State::set_file_keys`] when
    /// a typed passphrase changes the key. `None` wherever no loop set one,
    /// which is every test: [`State::file_keys`] then builds one from
    /// [`State::cfg_now`], as the bring-up did before the loop shared it.
    file_keys: Option<Arc<dyn KeyProvider>>,

    /// The channel bring-up answers on. Read only beside [`State::cfg`].
    tx: Option<UnboundedSender<AppEvent>>,

    /// The feed generation with a chat-list refresh in flight.
    chat_list_refresh: Option<u64>,

    /// Arrivals for unknown chats that land while that refresh is in flight.
    chat_list_refresh_arrivals: Vec<Message>,

    /// Chats whose unread count changed through a read during that refresh.
    chat_list_refresh_reads: HashSet<i64>,

    /// Chats absent from a successful refresh, until the next bring-up.
    chat_list_refresh_missing: HashSet<i64>,

    /// Whether a bring-up is in flight, so a second one is not started over it.
    ///
    /// Set where a bring-up is *issued* rather than where it is wanted, because
    /// the window that matters is the whole of one — including the retry loop's
    /// own waits, where a reader's `:retry` would otherwise start a second client
    /// beside the first and let two of them fight over one update relay. Cleared
    /// by the two events that end a bring-up, [`Event::Ready`] and
    /// [`Event::Offline`], because those are the only answers it can come back
    /// with.
    ///
    /// `true` from [`State::new`]: the state that can bring the client up is
    /// built immediately before the launch bring-up is issued, so the launch
    /// needs no separate marking.
    bringing_up: bool,

    /// A reconnect the feed's end asked for, waiting for the driver to carry it
    /// out.
    ///
    /// A one-slot request rather than a call into bring-up from [`apply`], for
    /// the same reason the reader's `:retry` is: the driver owns the
    /// configuration and the channel a bring-up needs, and it is the only place
    /// the single-flight guard can be read. Taken once, like a retry: a request
    /// taken is a request being carried out.
    reconnect_requested: bool,

    /// Whether the one automatic reconnect has been spent.
    ///
    /// **One per working feed.** Issuing the reconnect sets it, and an
    /// [`Event::Update`] clears it, because an update is the feed proving it
    /// works — without that, a reconnect that re-subscribes to a feed that
    /// immediately ends again would rebuild the client for ever. A second feed
    /// end while this is set is the reader-visible [`Event::Offline`] rather
    /// than another rebuild.
    auto_reconnect_used: bool,

    /// When the automatic reconnect was last issued. An update clears
    /// [`State::auto_reconnect_used`] only once the replacement has lived for
    /// [`RECONNECT_STABLE_FOR`]: a feed that delivers one update and dies would
    /// otherwise rebuild the client, and re-read the keychain, at every death.
    auto_reconnect_at: Option<Instant>,

    /// Cancels the live update feed. A manual `:reconnect` sends on it. A feed
    /// that has already ended leaves a sender whose receiver is gone, and that
    /// send fails, which is how the command knows to bring the client up itself.
    feed_cancel: Option<oneshot::Sender<()>>,

    /// The conversation and newest message Telegram last accepted a read marker
    /// for. A conversation opened again at the same ceiling is not sent again.
    read_acked: Option<(i64, i64)>,

    /// Conversations owed a read marker. On-open tracks the open conversation's
    /// arrivals or a Latest withheld by a card or blur. On-send retains each
    /// successful send's destination until the driver can ask for its marker.
    read_owed: HashSet<i64>,
}

impl State {
    fn start_feed(&mut self) {
        self.feed_generation += 1;
        self.chat_list_refresh_missing.clear();
        self.chat_list_refresh_reads.clear();
    }

    fn note_refresh_read(&mut self, chat_id: i64) {
        if self.chat_list_refresh == Some(self.feed_generation) {
            self.chat_list_refresh_reads.insert(chat_id);
        }
    }

    pub(crate) fn set_open_key(&mut self, pressed: Option<Instant>) {
        self.open_key = pressed;
    }

    pub(crate) fn probe_open_frame(&mut self, app: &App) {
        let Some(probe) = self.open_probe.as_mut() else {
            return;
        };
        if app.conversation.conversation.window.chat_id != probe.peer {
            return;
        }
        let now = Instant::now();
        probe.painted(now, !app.conversation.conversation.window.is_empty());
        let Some((applied, rows)) = probe.applied else {
            return;
        };
        let fetch = probe.fetch.load(Ordering::Relaxed);
        let first_row_ms = probe.first_row.map(|d| d.as_secs_f64() * 1000.0);
        let launch_first_row_ms = probe.first_row.and_then(|d| {
            probe
                .launched
                .map(|start| (probe.started.duration_since(start) + d).as_secs_f64() * 1000.0)
        });
        tracing::info!(peer = probe.peer, seeded = probe.seeded, limit = PAGE, rows,
            fetch_ms = ?(fetch != 0).then(|| Duration::from_micros(fetch - 1).as_secs_f64() * 1000.0),
            open_to_apply_ms = applied.as_secs_f64() * 1000.0,
            first_row_ms = ?first_row_ms, launch_first_row_ms = ?launch_first_row_ms,
            auth_first_row_ms = ?probe.auth_to_first_row().map(|d| d.as_secs_f64() * 1000.0),
            ok = true, "conversation open measured");
        self.open_probe = None;
    }
    /// The state the loop starts from, able to bring the client up again.
    ///
    /// Both fields at once rather than a setter each: they are read together and
    /// mean nothing apart, and two setters is two ways to set one of them. A
    /// bring-up that reported on a channel nobody is listening to is a bring-up
    /// that hangs rather than fails.
    #[must_use]
    pub fn new(cfg: Config, config_path: PathBuf, tx: UnboundedSender<AppEvent>) -> Self {
        let notify =
            (cfg.notifications != "off").then(|| Arc::new(DesktopNotifier) as Arc<dyn Notifier>);
        Self {
            notify,
            cfg: Some(cfg),
            config_path,
            tx: Some(tx),
            // The launch bring-up is issued immediately after this is built, and
            // it has to be counted as in flight before the reader can ask for a
            // second one.
            bringing_up: true,
            ..Self::default()
        }
    }

    /// The configuration as it is now: [`State::cfg`] with the typed passphrase,
    /// if there is one, ahead of the configured one.
    fn cfg_now(&self) -> Option<Config> {
        let mut cfg = self.cfg.clone()?;
        if let Some(typed) = &self.passphrase {
            cfg.session_passphrase = Some(crate::config::Secret::from(typed.to_string()));
        }
        Some(cfg)
    }

    fn read_receipts(&self) -> ReadReceiptMode {
        self.cfg
            .as_ref()
            .map_or_else(ReadReceiptMode::default, Config::read_receipt_mode)
    }

    /// Reads the archive-full answer when an older page is wanted, and says so
    /// on the status line.
    ///
    /// The answer is a read of the store against the configured limit, asked
    /// only at the point it matters. Once it says full it is asked again only
    /// after a write has landed, since edits and deletions can free room. The
    /// The line changes only when the fullness answer changes.
    fn note_archive_full(&mut self, app: &mut App) -> bool {
        let was_full = self.history.full;
        let settled = self
            .cached
            .write
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished);
        let stale = self.cached.full_at != self.cached.writes && settled;
        if app.wants_older() && (!self.history.full || stale) {
            let limit = self
                .cfg
                .as_ref()
                .map_or(DEFAULT_HISTORY_LIMIT_BYTES, Config::history_limit_bytes);
            self.history.full = self
                .history_file
                .as_ref()
                .is_some_and(|file| file.full(limit));
            self.cached.full_at = self.cached.writes;
        }
        if self.history.full && !was_full {
            app.set_status(ARCHIVE_FULL_LABEL);
        } else if was_full && !self.history.full && app.ui.status == ARCHIVE_FULL_LABEL {
            app.set_status("");
        }
        self.history.full
    }

    fn owe_read_after_send(&mut self, generation: u64, chat_id: i64) {
        if generation == self.outbox_generation && self.read_receipts() == ReadReceiptMode::OnSend {
            self.read_owed.insert(chat_id);
        }
    }

    /// The language this run translates into.
    ///
    /// The configuration's own answer, or its default when no configuration has
    /// been read yet: a translation asked for before the launch reached the file
    /// is still a translation into the reader's language rather than into none.
    fn translation_target(&self) -> String {
        self.cfg_now()
            .unwrap_or_default()
            .translation_target()
            .to_owned()
    }

    /// Points every bring-up at `keys`: the session file's and the history
    /// cache's one key source for the rest of the process.
    pub(crate) fn set_file_keys(&mut self, keys: Arc<dyn KeyProvider>) {
        self.file_keys = Some(keys);
    }

    fn file_key_provider(&self, cfg: &Config) -> Arc<dyn KeyProvider> {
        let paths = accounts::slot_paths(&self.config_path, cfg, self.slot.account());
        file_key_provider_for_session(cfg, session_file_path(&paths.session))
    }

    /// The key source a bring-up from this state uses.
    ///
    /// The launch's shared Arc when the loop set one, and a provider built from
    /// [`State::cfg_now`] when it did not — a test, or a state built without a
    /// loop. The fallback matches [`file_key_provider`]'s keyring source when
    /// there is no configuration at all.
    fn file_keys(&self) -> Arc<dyn KeyProvider> {
        self.file_keys.clone().unwrap_or_else(|| {
            tracing::warn!(
                "no shared key provider was set; this bring-up may read the keychain again"
            );
            self.cfg_now().map_or_else(
                || Arc::new(KeyringKeyProvider::default()) as Arc<dyn KeyProvider>,
                |cfg| self.file_key_provider(&cfg),
            )
        })
    }

    /// The reconnect the feed's end asked for, once.
    ///
    /// Forgotten on the way out, the way [`App::take_retry_request`] is: a
    /// request taken is a request being carried out, and a caller that asks
    /// again on the next pass gets `false` rather than a second bring-up.
    fn take_reconnect_request(&mut self) -> bool {
        std::mem::take(&mut self.reconnect_requested)
    }

    /// Points sign-out at the drafts file, so it can remove it.
    ///
    /// A setter rather than a third `new` parameter: unlike `cfg` and `tx`
    /// this one is read apart from them, only on the logout path, and every
    /// existing caller builds a loop-less state that has no file.
    pub fn set_draft_file(&mut self, file: DraftFile) {
        self.draft_file = Some(file);
    }

    pub(crate) fn set_outbox_file(&mut self, file: OutboxFile) {
        self.outbox_file = Some(file);
    }

    pub(crate) fn outbox_file(&self) -> Option<&OutboxFile> {
        self.outbox_file.as_ref()
    }

    /// Points this state at an account: the slot it resolves paths and the
    /// session for, and where the index of known accounts goes.
    ///
    /// A setter for [`State::set_draft_file`]'s reason: the loop resolves both
    /// before the first event, and every test builds a state with neither. One
    /// setter because they are one decision — the launch read them from the
    /// same index.
    pub(crate) fn set_account(&mut self, slot: AccountSlot, accounts_index: PathBuf) {
        self.slot = slot;
        self.accounts_index = Some(accounts_index);
    }

    /// Whether the reader is between accounts: the first one detached, the
    /// second not signed in yet.
    ///
    /// The loop reads it to stop the per-account writes, and the cancel path
    /// restores the first account out of it.
    pub(crate) fn is_switching(&self) -> bool {
        self.switching.is_some()
    }

    /// The slot this run's files belong to.
    pub(crate) fn slot(&self) -> AccountSlot {
        self.slot
    }

    fn clear_uploads(&mut self) {
        self.recording = None;
        self.recorded = None;
        for (_, pending) in self.pending_uploads.drain() {
            pending.cancel.store(true, Ordering::Relaxed);
        }
        self.held.retain(|action| {
            !matches!(
                action,
                Action::SendAttachment { .. }
                    | Action::SendMediaGroup { .. }
                    | Action::RetryUpload { .. }
                    | Action::DismissUpload { .. }
                    | Action::CancelUpload { .. }
            )
        });
    }

    /// A read-only move off the screen, so the loop can write it.
    fn next_action(&mut self, app: &mut App) -> Option<Action> {
        self.held.pop_front().or_else(|| app.take_action())
    }

    /// Keeps `action` for the pass that has a client to answer it.
    fn hold(&mut self, action: Action) {
        self.held.push_back(action);
    }

    /// The bring-up this state should run: the slot it is on, or the opening
    /// the switch in progress named.
    fn opening(&self) -> Opening {
        self.switching
            .as_ref()
            .map_or(Opening::Slot(self.slot), |switch| switch.target)
    }

    /// Begins a switch to the account the picker named, if the index holds it.
    ///
    /// An id the index does not hold is refused rather than guessed at: a slot
    /// invented from an id is a slot no launch would ever open.
    fn switch_account(&mut self, app: &mut App, id: i64) {
        let slot = self
            .accounts_index
            .as_deref()
            .and_then(accounts::AccountsIndex::load)
            .and_then(|index| index.slot_of(id));
        let Some(slot) = slot else {
            app.flash("that account has no stored session on this machine");
            return;
        };
        self.detach_account(app, Opening::Slot(slot));
    }

    /// Detaches the account that is signed in, without touching one byte of it.
    ///
    /// **Not a sign-out.** Nothing is revoked, deleted or cleared on disk: the
    /// client goes (and its update relay with it), the screen forgets what
    /// belongs to the account being left, and `target` is brought up. For
    /// `add account` that target is a store with no slot yet; for the picker it
    /// is the slot the index holds, already signed in. Every cache stays exactly
    /// where it is, which is what makes the cancel path a return rather than a
    /// recovery.
    ///
    /// The drafts are the one thing written, and they are written *first*:
    /// emptying the list empties the screen's drafts with it, so the file has
    /// to hold the reader's words before that happens.
    fn detach_account(&mut self, app: &mut App, target: Opening) {
        if self.is_switching() {
            return;
        }
        if !self.flush_outbox(app) {
            app.flash("could not save queued sends; account was not switched");
            return;
        }
        let from = self.slot;
        // Taken before anything on the screen is cleared, because the screen is
        // the only place this fact lives — and the peer id rather than a row
        // index, because the next list is ordered by recency and the same index
        // names a different conversation on either side of the switch.
        self.carried_place = Some(CarriedPlace {
            chat_id: Some(app.conversation.conversation.window.chat_id).filter(|id| *id != 0),
            followed: app.conversation.conversation.auto_follow(),
        });
        self.flush_drafts(app);
        self.outbox_file = None;
        self.outbox_in_flight = None;
        self.clear_uploads();
        self.outbox_generation += 1;
        self.feed_generation += 1;
        // Dropping the sender ends the old feed quietly: its pump reports nothing.
        self.feed_cancel = None;
        app.clear_sends();

        self.client = None;
        // Downloads still running belong to the account that is leaving: their
        // flags are set so they stop, and nothing they hold is deleted.
        for cancel in &self.media_cancel {
            cancel.flag.store(true, Ordering::Relaxed);
        }
        self.media_cancel.clear();
        self.media = tui::state::pending::MediaQueue::default();
        app.set_chats(Vec::new());

        self.cached = CachedHistory::default();
        self.history = History::default();
        self.global_next = None;
        self.cached_landing = None;
        self.read_acked = None;
        self.read_owed.clear();
        self.login = Login::default();
        // The account's files, not this program's to open until it knows which
        // account the new session belongs to. `adopt_slot` puts them back.
        self.history_file = None;
        // The note holds a pin in the cache that is about to be let go.
        self.forget_playback(|_, _| true);
        self.media_cache = None;
        self.draft_file = None;
        self.session_store = None;

        self.switching = Some(Switch { from, target });
        self.bringing_up = true;
        if let (Some(cfg), Some(tx)) = (self.cfg_now(), self.tx.clone()) {
            spawn_opening(cfg, &self.config_path, target, self.file_keys(), tx);
        }
    }

    /// Gives up on the second account, and puts the first one's bytes back.
    ///
    /// The client the fresh bring-up installed is not the first account's, so
    /// it goes; the first account's paths, history, drafts and media are
    /// reopened exactly as a launch would, and a bring-up signs it in again.
    /// Nothing was deleted while the switch was on, so there is nothing to
    /// restore — only to reopen.
    fn cancel_switch(&mut self, app: &mut App) {
        let Some(switch) = self.switching.take() else {
            return;
        };
        self.client = None;
        self.login.code = None;
        self.login.challenge = None;
        self.adopt_slot(app, switch.from);
        if let (Some(cfg), Some(tx)) = (self.cfg_now(), self.tx.clone()) {
            self.bringing_up = true;
            spawn_opening(
                cfg,
                &self.config_path,
                Opening::Slot(switch.from),
                self.file_keys(),
                tx,
            );
        }
        app.flash("sign-in cancelled; back to the account you were signed in as");
    }

    /// Moves this run onto `slot`'s paths: its drafts, its history, its media
    /// and the description the panel shows.
    ///
    /// Resolved afresh rather than carried, because a slot *is* its paths in
    /// [`slot_paths`]'s rule — and the cache files are reopened, not deleted, so
    /// a return to a slot finds what it left.
    fn adopt_slot(&mut self, app: &mut App, slot: AccountSlot) {
        let Some(cfg) = self.cfg_now() else {
            self.slot = slot;
            return;
        };
        let paths = accounts::slot_paths(&self.config_path, &cfg, slot.account());
        let label = slot.label(&cfg);

        self.slot = slot;
        self.session_store = Some(paths.description.clone());
        let draft_file = DraftFile::new(paths.drafts.clone());
        crate::runtime::restore_drafts(app, &draft_file, label.as_deref());
        self.draft_file = Some(draft_file);
        let outbox_file = OutboxFile::new(paths.outbox);
        restore_outbox(app, &outbox_file, label.as_deref());
        self.outbox_file = Some(outbox_file);

        let history = HistoryFile::new(paths.history, self.file_keys());
        let (cache, tag) = crate::runtime::load_history(&history, label.as_deref());
        self.restore_history(cache);
        self.restore_history_tag(tag);
        self.history_file = Some(history);

        self.media_cache = Some(Arc::new(Mutex::new(MediaCache::open(
            paths.media,
            label.as_deref(),
            cfg.media_cache_max_bytes,
        ))));
    }

    fn flush_outbox(&self, app: &App) -> bool {
        let Some(file) = &self.outbox_file else {
            return true;
        };
        if file.foreign() {
            return app.snapshot_sends().is_empty();
        }
        let entries: Vec<_> = app
            .snapshot_sends()
            .into_iter()
            .map(OutboxEntry::from)
            .collect();
        file.save(&entries, self.slot_label().as_deref())
    }

    /// Writes this slot's drafts, the live input line included, without ever
    /// clearing the file: a save is the only write a leaving account is owed.
    fn flush_drafts(&self, app: &App) {
        let (Some(file), Some(cfg)) = (&self.draft_file, &self.cfg) else {
            return;
        };
        let chat_id = app.conversation.conversation.window.chat_id;
        let drafts = app.drafts.snapshot(Some((chat_id, &app.input.line)));
        let reads = app.drafts.recent_read_marks(HISTORY_CACHE_PEERS);
        let subjects = app
            .drafts
            .snapshot_subjects(Some((chat_id, &app.input.line)));
        if !drafts.is_empty() || !reads.is_empty() {
            file.save(&drafts, &reads, self.slot.label(cfg).as_deref(), &subjects);
        }
    }

    /// Points sign-out at the history file, so it can remove it.
    ///
    /// A setter for [`State::set_draft_file`]'s reason.
    pub(crate) fn set_history_file(&mut self, file: HistoryFile) {
        self.history_file = Some(file);
    }

    /// Hands the launch's media cache to downloads.
    pub(crate) fn set_media_cache(&mut self, cache: MediaCache) {
        self.media_cache = Some(Arc::new(Mutex::new(cache)));
    }

    /// The launch's media cache, shared, for the viewer hand-off to hold a path.
    pub(crate) fn media_cache(&self) -> Option<Arc<Mutex<MediaCache>>> {
        self.media_cache.clone()
    }

    /// The drafts file of the slot in use, for the loop's sync.
    ///
    /// `None` while a switch is in progress: the new account has no slot yet,
    /// so there is no file of it to write.
    pub(crate) fn draft_file(&self) -> Option<&DraftFile> {
        self.draft_file.as_ref()
    }

    /// The tag this slot's drafts are written under: the configured phone for
    /// the first account, the account id for one added later.
    pub(crate) fn slot_label(&self) -> Option<String> {
        let cfg = self.cfg.as_ref()?;
        self.slot.label(cfg)
    }

    /// Empties the media cache: its files are the account's, and sign-out ends
    /// the account.
    ///
    /// Synchronous, like the history file's clear on the same path. Every
    /// download still in flight is cancelled, not only refused on store: its
    /// flag is set so the transfer stops before its next chunk. A download
    /// that does finish is still refused when it stores, so it leaves no file
    /// behind; the next launch under another account, or none, clears the
    /// directory anyway ([`MediaCache::open`]).
    fn forget_media(&mut self) {
        self.forget_playback(|_, _| true);
        for cancel in &self.media_cancel {
            cancel.flag.store(true, Ordering::Relaxed);
        }
        if let Some(cache) = &self.media_cache {
            cache
                .lock()
                .expect("the media cache lock is not poisoned")
                .clear();
        }
    }

    /// Drops a message's cached media after an edit: the message may now carry
    /// different media, so its cached file is no longer its answer.
    fn forget_media_message(&mut self, chat_id: i64, message_id: i64) {
        self.forget_playback(|chat, id| (chat, id) == (chat_id, message_id));
        if let Some(cache) = &self.media_cache {
            cache
                .lock()
                .expect("the media cache lock is not poisoned")
                .remove_message(chat_id, message_id);
        }
    }

    /// Drops the cached media of deleted messages, in any chat.
    fn forget_media_messages(&mut self, message_ids: &[i64]) {
        self.forget_playback(|_, id| message_ids.contains(&id));
        if let Some(cache) = &self.media_cache {
            cache
                .lock()
                .expect("the media cache lock is not poisoned")
                .remove_messages(message_ids);
        }
    }

    /// Hands over what the history file held at launch, already vetted
    /// against the configured account.
    ///
    /// Not marked as changed: it is what the file already says.
    pub(crate) fn restore_history(&mut self, cache: HistoryCache) {
        self.cached.messages = cache;
    }

    /// Records the tag the history file was loaded under, for the check at
    /// `Ready` and for writes made before it.
    pub(crate) fn restore_history_tag(&mut self, tag: HistoryTag) {
        self.cached.tag = tag;
    }

    /// The messages cached for `peer`, oldest first; empty when there are
    /// none.
    pub(crate) fn cached_history(&self, peer: i64) -> Vec<Message> {
        self.cached.messages.get(peer)
    }

    /// Keeps a fetched page for the archive, ahead of the window draining it.
    ///
    /// The page is written as its own ingest with its own reach on the next
    /// history write; the bounded cache may keep only part of it, and an older
    /// page can fall out of it entirely. The write is marked here so a page
    /// that changed no window still reaches the file.
    fn remember_archived_page(&mut self, peer: i64, page: &[Message], anchor: Option<i64>) {
        if page.is_empty() {
            return;
        }
        self.cached
            .pending_pages
            .push((peer, page.to_vec(), anchor));
        self.cached.dirty = true;
    }

    /// Folds a page the wire answered with into the cache, and marks the
    /// cache for writing if the page changed it.
    fn remember_page(&mut self, peer: i64, page: &[Message], kind: PageKind) {
        if self.cached.messages.merge(peer, page, kind) {
            self.cached.dirty = true;
        }
    }

    /// Folds an event from the feed into the cache, and marks the cache for
    /// writing if the event changed it.
    ///
    /// Whatever conversation is on screen: the cache keeps every peer, and an
    /// edit to one the reader is not looking at is still the newest word on
    /// it.
    fn remember_update(&mut self, event: &UpdateEvent) {
        if self.cached.messages.apply_update(event) {
            self.cached.dirty = true;
        }
        match event {
            UpdateEvent::MessageEdited {
                chat_id,
                message_id,
                ..
            } => {
                // The new words are carried to the archive even when no window
                // holds the row, so an out-of-window edit still owes a save.
                self.cached.dirty = true;
                self.forget_media_message(*chat_id, *message_id);
            }
            UpdateEvent::MessagesDeleted { message_ids } => {
                // The id is carried to the archive even when no window holds a
                // row for it, so a deletion of an older row still owes a save.
                self.cached.dirty = true;
                self.forget_media_messages(message_ids);
            }
            _ => {}
        }
    }

    /// Folds a send the server has numbered into the cache, the way the same
    /// message arriving over the feed would be.
    ///
    /// Its own path because the answer is the one place a send's real
    /// identifier is sure to reach: the feed may or may not carry the same
    /// message back, and when it does the copy lands on the same row. The
    /// placeholder it replaces was never cached.
    fn remember_sent(&mut self, message: &Message) {
        if self.cached.messages.arrive(message) {
            self.cached.dirty = true;
        }
    }

    /// Writes the history cache to its file, if it changed and no write is
    /// still in flight.
    ///
    /// Called by the loop every pass. The snapshot is serialised here, on the
    /// loop's thread, so it is exactly the cache as it stands; only the disk
    /// work goes to the blocking pool, so a slow disk never holds up a frame.
    /// While the previous write is still going the cache stays marked and is
    /// written on a later pass — never beside it, which is what keeps an older
    /// snapshot from landing over a newer one. Failures are the file's to
    /// warn about; the cache in memory is untouched either way.
    ///
    /// **`chats` is the list on screen**, and it is taken into the cache here
    /// rather than where each thing that moves it happens. A list lands with a
    /// `Ready`, is reordered by a pin, and has its previews and unread counts
    /// moved by the feed, by a send and by the reader reading — and the screen
    /// is the one place all of those have already been folded together. Read
    /// once a pass, compared in place, and only a change marks the cache, so a
    /// quiet pass costs a scan of the list and no write.
    ///
    /// **Writes are spaced.** A write starts at once after idle, and a pass
    /// within [`HISTORY_CACHE_WRITE_INTERVAL`] of the last start leaves the
    /// cache marked and returns, so a burst of changes is one write, taken
    /// at the first pass past the window. `now` is passed in rather than read
    /// so a test can step across the window; the loop's tick is what brings
    /// that pass, so no timer is needed.
    pub(crate) fn persist_history(&mut self, chats: &[Chat], now: Instant) {
        self.write_history(chats, Some(now), false);
    }

    /// [`State::persist_history`], with `now` of `None` for a write that
    /// ignores the spacing, and `final_flush` set only for the last write of
    /// the loop: no failure event of that write has a reader left, so its
    /// queued pages are handed to the caller through the task's result
    /// instead of through an event.
    fn write_history(&mut self, chats: &[Chat], now: Option<Instant>, final_flush: bool) {
        if self.cached.messages.set_chats(chats) {
            self.cached.dirty = true;
        }
        if !self.cached.dirty {
            return;
        }
        let Some(file) = self.history_file.clone() else {
            return;
        };
        if self
            .cached
            .write
            .as_ref()
            .is_some_and(|write| !write.is_finished())
        {
            return;
        }
        if let (Some(now), Some(last)) = (now, self.cached.last_write)
            && now.saturating_duration_since(last) < HISTORY_CACHE_WRITE_INTERVAL
        {
            return;
        }

        self.cached.dirty = false;
        self.cached.writes += 1;
        let tx = self.tx.clone();
        let report = std::mem::take(&mut self.cached.rename_pending)
            .then(|| tx.clone())
            .flatten();
        let mut tag = self.cached.tag.clone();
        if tag.account_id.is_none() && tag.phone.is_none() {
            // The slot's label, not the configured phone: a file written before
            // `Ready` names the account still belongs to this slot.
            tag.phone = self.cfg.as_ref().and_then(|cfg| self.slot.label(cfg));
        }
        let revision = self.cached.messages.updates_revision();
        let Some(bytes) =
            file.encode_for_write(&self.cached.messages, &tag, &self.cached.pending_pages)
        else {
            return;
        };
        let pages = std::mem::take(&mut self.cached.pending_pages);
        let retry_pages = pages.clone();
        self.cached.write = Some(tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                // Pages first, all in the same transaction as the window: a
                // deletion must land after every page insert — or a queued page
                // can restore a deleted row — and a death between the two must
                // not leave the page landed and the deletion lost.
                let result = file.ingest_pages_and_write(&pages, &bytes);
                if result.is_ok() {
                    file.acknowledge_save(revision);
                }
                result
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            if let Err(reason) = &result {
                tracing::warn!(%reason, "a history write failed; queued pages will be retried");
                if !final_flush && let Some(tx) = &tx {
                    let _ = tx.send(AppEvent::Net(Event::HistoryWriteFailed {
                        pages: retry_pages.clone(),
                        tag,
                    }));
                }
            }
            if let Some(tx) = report {
                let _ = tx.send(AppEvent::Net(Event::LocalNameSaved {
                    result: result.clone(),
                }));
            }
            (result, retry_pages)
        }));
        self.cached.last_write = now.or(self.cached.last_write);
    }

    /// Waits out the write in flight and writes what it held back, for the
    /// loop to call once on its way out.
    ///
    /// Without it, a page that landed while a write was going would be marked
    /// and never written: the pass that would have written it never comes.
    /// No failure event of either write has a reader left, so each failed
    /// write's queued pages are taken back here: the first is retried by the
    /// final write, and a failure of the final write is returned, because
    /// nothing is left to retry it and the caller must say so.
    ///
    /// # Errors
    ///
    /// The reason the final write failed; the pages it held are lost with the
    /// state.
    pub(crate) async fn finish_history(&mut self, chats: &[Chat]) -> Result<(), String> {
        if let Some(write) = self.cached.write.take() {
            // Retried by the final write below, which is the one that reports.
            let _ = self.reclaim_failed_write(write).await;
        }
        self.write_history(chats, None, true);
        match self.cached.write.take() {
            Some(write) => self.reclaim_failed_write(write).await,
            None => Ok(()),
        }
    }

    /// Waits for `write`; when it failed, its pages are queued again and the
    /// cache owes a write.
    async fn reclaim_failed_write(&mut self, write: HistoryWrite) -> Result<(), String> {
        let Ok((Err(reason), pages)) = write.await else {
            return Ok(());
        };
        tracing::warn!(%reason, "a history write failed at shutdown; its queued pages are kept");
        self.cached.pending_pages.extend(pages);
        self.cached.dirty = true;
        Err(reason)
    }

    /// Forgets the cached messages, in memory and on disk.
    ///
    /// The file is removed at once when nothing is writing it; otherwise the
    /// removal is queued behind the write in flight, which would otherwise
    /// land after it and put the file back.
    fn forget_history(&mut self) {
        // The archive this answered for is gone: the next account starts with
        // room, whatever the last one held. A reconnect never calls this.
        self.history.full = false;
        self.cached.messages = HistoryCache::default();
        self.cached.tag = HistoryTag::default();
        self.cached.dirty = false;
        self.cached.rename_pending = false;
        self.cached.pending_pages.clear();
        let Some(file) = self.history_file.clone() else {
            return;
        };
        match self.cached.write.take() {
            Some(write) if !write.is_finished() => {
                self.cached.write = Some(tokio::spawn(async move {
                    let _ = write.await;
                    let _ = tokio::task::spawn_blocking(move || file.clear()).await;
                    // A removal, not a write: nothing is reported or handed
                    // back, and the cell is left occupied so a later write
                    // still cannot start beside the removal.
                    (Ok(()), Vec::new())
                }));
            }
            _ => file.clear(),
        }
    }

    /// Answers a reader's play or pause of a voice message.
    ///
    /// The note already playing is paused or resumed. Otherwise a cached file
    /// starts at once, with no client needed, and an uncached one is answered
    /// with the download action that will start it when the file lands.
    fn toggle_playback(&mut self, app: &mut App, chat_id: i64, message_id: i64) -> Option<Action> {
        if self
            .playing
            .as_ref()
            .is_some_and(|now| (now.chat_id, now.message_id) == (chat_id, message_id))
        {
            self.player.toggle_pause();
            return None;
        }
        if self.play_downloads.contains(&(chat_id, message_id)) {
            self.play_pending = Some((chat_id, message_id));
            return None;
        }
        let view = &app.conversation.conversation;
        let kind = open_media_kind(view, chat_id, message_id)?;
        if kind != MediaKind::Voice {
            return None;
        }
        let cache = self.media_cache.clone()?;
        let media_id = open_media_id(view, chat_id, message_id);
        if let Some(Event::MediaSaved { path, .. }) =
            cached_media(&cache, chat_id, message_id, media_id, kind)
        {
            self.start_playback(app, chat_id, message_id, path);
            return None;
        }
        if self.client.is_none() {
            app.flash("this voice message is not downloaded and there is no connection");
            return None;
        }
        self.play_pending = Some((chat_id, message_id));
        self.play_downloads.push((chat_id, message_id));
        Some(Action::OpenMedia {
            chat_id,
            message_id,
        })
    }

    /// Plays the file at `path` for the message, replacing any note playing.
    fn start_playback(&mut self, app: &mut App, chat_id: i64, message_id: i64, path: PathBuf) {
        // Whatever was waited for is superseded by this note.
        self.play_pending = None;
        self.stop_playback();
        self.pin(&path);
        match self.player.start(&path) {
            Ok(()) => {
                self.playing = Some(Playing {
                    chat_id,
                    message_id,
                    path,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "a voice message could not be played");
                self.unpin(&path);
                app.flash(format!("cannot play this voice message: {error}"));
            }
        }
    }

    /// Stops the note and unpins its file. The screen's record is cleared by the
    /// next [`drive`] pass.
    pub(crate) fn stop_playback(&mut self) {
        self.player.stop();
        if let Some(now) = self.playing.take() {
            self.unpin(&now.path);
        }
    }

    /// Lets go of the note and of the wait for a download, for each that `hit`
    /// names by its chat and message.
    fn forget_playback(&mut self, hit: impl Fn(i64, i64) -> bool) {
        if self.play_pending.is_some_and(|(chat, id)| hit(chat, id)) {
            self.play_pending = None;
        }
        if self
            .playing
            .as_ref()
            .is_some_and(|now| hit(now.chat_id, now.message_id))
        {
            self.stop_playback();
        }
    }

    fn pin(&self, path: &Path) {
        if let Some(cache) = &self.media_cache {
            cache
                .lock()
                .expect("the media cache lock is not poisoned")
                .hold_for_viewer(path);
        }
    }

    fn unpin(&self, path: &Path) {
        if let Some(cache) = &self.media_cache {
            cache
                .lock()
                .expect("the media cache lock is not poisoned")
                .release_viewer(path);
        }
    }

    /// Ends the note when it has run out or the reader has left its
    /// conversation, and reports what the player says of one that goes on.
    fn playback_report(&mut self, open_chat: i64) -> Option<(i64, Playback)> {
        if self.play_pending.is_some_and(|(chat, _)| chat != open_chat) {
            self.play_pending = None;
        }
        let now = self.playing.as_ref()?;
        let message_id = now.message_id;
        let report = if now.chat_id == open_chat {
            self.player.snapshot().filter(|report| !report.finished)
        } else {
            None
        };
        if report.is_none() {
            self.stop_playback();
        }
        report.map(|report| (message_id, report))
    }

    /// Takes every saved media path, oldest first, for the loop to hand to the
    /// viewer. Leaves the queue empty.
    pub fn take_media(&mut self) -> Vec<(PathBuf, MediaKind)> {
        self.media.take_pending()
    }

    /// Sets the cancel flag of every download of `message_id` in `chat_id` that
    /// is in flight. The transfer checks the flag before each chunk and stops; a
    /// download that has already settled has no entry, so nothing happens.
    fn cancel_media(&self, chat_id: i64, message_id: i64) {
        for cancel in &self.media_cancel {
            if cancel.chat_id == chat_id && cancel.message_id == message_id {
                cancel.flag.store(true, Ordering::Relaxed);
            }
        }
    }

    /// The client, once bring-up has installed one.
    ///
    /// Read by the loop's sticker drain, which downloads the panel's queued
    /// requests in series on the loop thread: a sticker that arrives a tick
    /// later draws `[sticker]` that frame either way, so the round trip needs
    /// no task and no event of its own. `None` while there is no client, and
    /// the drain asks nothing then.
    pub(crate) fn client(&self) -> Option<Arc<ProtoClient>> {
        self.client.clone()
    }
}

/// The newest messages of each private conversation, and the write behind
/// them.
#[derive(Default)]
struct CachedHistory {
    archive_pending: Option<ArchiveReadKey>,
    archive_miss: Option<ArchiveReadKey>,
    /// How many writes have been started: what a full answer is stale against.
    writes: u64,

    /// What `writes` read when the archive-full answer was last asked for.
    full_at: u64,

    /// The messages as the wire has shown them: what the history file was
    /// loaded into at launch, with every fetched page merged in since and
    /// every edit, deletion and arrival the feed carried folded in.
    ///
    /// Held here rather than re-read from the file because every page and
    /// event has to fold into what is cached, and the file is only ever this,
    /// a write behind.
    messages: HistoryCache,

    /// Whether [`CachedHistory::messages`] has changed since its last
    /// snapshot was taken for the file.
    ///
    /// A flag rather than a write per page: pages can land faster than a
    /// write finishes, and only the newest snapshot is worth writing.
    dirty: bool,

    /// The one write of the history file that may be in flight.
    ///
    /// **One at a time is the ordering.** Two writes handed to the blocking
    /// pool together can finish in either order, and the older snapshot
    /// renaming over the newer would leave the file behind the cache. So a
    /// snapshot is only taken once the write before it has finished, and a
    /// sign-out's removal waits behind it too — or the write would put back
    /// the file the sign-out had just removed.
    ///
    /// The task returns what a failed write could not put down: the error
    /// and the queued pages it took, for the final flush to hand back.
    write: Option<HistoryWrite>,

    /// Whether a rename is waiting for the next write, whose outcome is owed
    /// to the reader as [`Event::LocalNameSaved`].
    rename_pending: bool,

    /// Fetched pages waiting for the next write, each with the chat it came
    /// from. A page is archived with its own extent before the bounded window
    /// can drop it, using the same coalescing as the window snapshot.
    pending_pages: Vec<ArchivedPage>,

    /// When the last write was started, for [`HISTORY_CACHE_WRITE_INTERVAL`].
    /// `None` until the first, which therefore starts at once.
    last_write: Option<Instant>,

    /// The account the file is tagged with: what the launch read, then the
    /// signed-in id once `Ready` has named it.
    ///
    /// Never blanked while a cache is held: before `Ready` it is the loaded
    /// tag, and a write with no id yet falls back to the configured phone.
    tag: HistoryTag,
}

/// The blocking-pool task behind [`CachedHistory::write`]: the write's outcome
/// and, when it failed, the pages it took so the caller can queue them again.
type HistoryWrite = tokio::task::JoinHandle<(Result<(), String>, Vec<ArchivedPage>)>;

/// The least time between two starts of a history write. Changes inside it
/// wait, marked, for the first pass past it.
const HISTORY_CACHE_WRITE_INTERVAL: Duration = Duration::from_millis(500);

/// The two answers Telegram has given this sign-in, and nothing else.
///
/// Both are spent, never kept: a login code is redeemed once and a two-factor
/// challenge is answered once, so a token that is still here is a token whose
/// answer has not come back yet. Holding both at once is the ordinary middle of
/// the flow rather than a mistake — the code is spent before the challenge
/// arrives.
#[derive(Default)]
struct Login {
    /// The code Telegram sent, until a login code is redeemed with it.
    code: Option<LoginCode>,

    /// The two-factor challenge, until a password is submitted against it.
    challenge: Option<PasswordChallenge>,
}

/// Identifies an archive read and the state that can invalidate a miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveReadKey {
    /// Which end of the window the read serves; the anchor means the opposite
    /// end in the other direction, so the two are told apart here rather than
    /// by the reader of the key.
    direction: FetchDirection,
    peer: i64,
    anchor: i64,
    writes: u64,
    settled: bool,
    generation: u64,
}

/// Where the loaded part of the open conversation ends.
#[derive(Debug, Default, Clone, Copy)]
struct History {
    /// The cursor for the conversation the window shows.
    ///
    /// Present from the moment that conversation was opened, which is what
    /// stops its first page being asked for twice — and absent while nothing is
    /// open, or after a first page failed and there is nothing to count from.
    cursor: Option<HistoryCursor>,

    /// The jump a page is on its way for, if one is.
    ///
    /// Kept beside the cursor rather than on the window for the same reason the
    /// cursor is: it is about what has been *asked for*, and the window only
    /// ever sees what came back. Without it the driver would ask again on the
    /// next pass, which is a quarter of a second later.
    jump: Option<Jump>,

    /// The earliest instant a page may be asked for again.
    retry_at: Option<Instant>,

    /// The conversation whose page failed, which is the only one `retry_at`
    /// holds. `None` holds every conversation, as a hold with no owner always did.
    retry_peer: Option<i64>,

    /// Whether the archive has reached its configured size limit.
    ///
    /// Only a write changes what the archive holds, so a full answer is asked
    /// again once a write has landed since it was read, because an edit or a
    /// deletion can bring the text back under the limit. A reconnect re-reads
    /// no state that could unset it, and the wire is never asked for a page
    /// below this line — the rows stored below it are still served.
    full: bool,
}

/// What the conversation on show needs next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// Nothing is open, or a page is already on its way, or a fetch failed
    /// recently enough that asking again would be a storm.
    Nothing,

    /// The newest page, because the conversation was just opened.
    Latest(i64),

    /// A page from an end of what is loaded.
    Page(FetchDirection, HistoryCursor),

    /// A page around a message the reader asked to be taken to.
    Jump(Jump),
}

/// What a bring-up opens: an account's slot, or an account not yet minted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Opening {
    /// The slot this run resolved.
    Slot(AccountSlot),

    /// An account being added: no slot until the sign-in names one.
    Fresh,
}

/// Starts the client, and reports to the loop once the screen can be filled.
///
/// Nothing is awaited by the caller: the terminal is already up, and the first
/// frame is worth drawing before a round trip has finished. Every failure
/// arrives as [`Event::Offline`] with the reason, so the screen can say what
/// went wrong instead of staying silently empty.
pub fn spawn_bring_up(
    cfg: Config,
    config_path: &Path,
    slot: AccountSlot,
    file_keys: Arc<dyn KeyProvider>,
    tx: UnboundedSender<AppEvent>,
) {
    spawn_opening(cfg, config_path, Opening::Slot(slot), file_keys, tx);
}

/// [`spawn_bring_up`] for either kind of opening.
fn spawn_opening(
    cfg: Config,
    config_path: &Path,
    opening: Opening,
    file_keys: Arc<dyn KeyProvider>,
    tx: UnboundedSender<AppEvent>,
) {
    let config_path = config_path.to_path_buf();
    tokio::spawn(async move {
        // Half a pair of application credentials is the same as having none, and
        // neither can build a client — so nothing is built. The screen's answer
        // is the sentence about the configuration rather than an `offline:` line
        // with nothing to have gone offline *to*.
        if cfg.credentials().is_none() {
            let _ = tx.send(AppEvent::Net(Event::NoCredentials));
            return;
        }

        if let Err(reason) = bring_up(&cfg, &config_path, opening, file_keys, &tx).await {
            let key = reason.downcast_ref::<KeyRequired>().map(|key| key.rejected);
            // The `offline:` sentence first and the question after it, so the
            // sentence is what stands when the reader leaves the question.
            let _ = tx.send(AppEvent::Net(Event::Offline(reason)));
            if let Some(rejected) = key {
                let _ = tx.send(AppEvent::Net(Event::SessionKeyRequired { rejected }));
            }
        }
    });
}

/// Builds the client, and fetches what a signed-in session may fetch.
///
/// **It never signs in.** A stored session Telegram no longer knows is not a
/// failure of bring-up and not something a file can repair: the reader is asked
/// for the number and the code on the screen, by the flow [`request_action`]
/// runs, which is the only way a sign-in happens now. So the check below is kept
/// as a *value*, and everything that needs a session is skipped when it is false
/// — the conversations, the account's own profile and the update feed are all
/// requests an unauthorised client cannot answer.
#[allow(clippy::too_many_lines)]
async fn bring_up(
    cfg: &Config,
    config_path: &Path,
    opening: Opening,
    file_keys: Arc<dyn KeyProvider>,
    tx: &UnboundedSender<AppEvent>,
) -> Result<()> {
    let (api_id, api_hash) = cfg.credentials().context(
        "no telegram application credentials configured; set TELEVIM_API_ID and TELEVIM_API_HASH",
    )?;

    // Resolved once, probed, and then handed on as the same value: the session
    // is described to the reader out of these paths, and a store resolved a
    // second time could be a second store — so a reader could be told where
    // their session is while a different file is the one being cleared.
    //
    // A fresh opening has no paths: its slot is minted by whatever the sign-in
    // stores, and the store is what puts the session there.
    let (store, keys, session_store) = match opening {
        Opening::Slot(slot) => {
            migrate_slot(cfg, config_path, slot).await?;
            let paths = accounts::slot_paths(config_path, cfg, slot.account());
            let Session { store, keys } = session_store_shared(&paths, file_keys);
            (store, keys, session_description(&paths))
        }
        Opening::Fresh => {
            // Only when the session will be a file: the key is checked below,
            // before a login code that would have nowhere to be kept.
            let keys = cfg.session_path.is_some().then(|| file_keys.clone());
            let store: Box<dyn SessionStore> = Box::new(SlotStore::fresh(
                config_path.to_path_buf(),
                cfg.clone(),
                accounts::index_path(config_path),
                keys.clone(),
            ));
            (store, keys, fresh_description(cfg))
        }
    };

    // Read before the preload: opening a legacy plaintext file seals it in
    // place, so this fact exists only until the store is read.
    let was_plaintext = holds_plaintext_session(cfg);

    // The store is read here, once, and the answer serves both the corruption
    // report and the client build: a second read is slow and a second chance to
    // fail differently. A corrupt snapshot is cleared by the preload.
    let preloaded = PreloadedStore::new(Arc::from(store));
    let discarded = preloaded.discarded().map(str::to_owned);
    let passphrase_helps = keys.as_ref().is_none_or(|keys| keys.accepts_passphrase());
    if let Some(error) = preloaded.take_failure() {
        // Before the key probe: a missing key file must not be replaced with a
        // new key, so a failure returns with the store's bytes as they were.
        return Err(if keys.is_some() {
            key_trouble(&error, passphrase_helps)
        } else {
            anyhow::Error::new(error).context("building the client")
        });
    }

    let resealed = (was_plaintext && !holds_plaintext_session(cfg)).then(|| RESEALED.to_owned());

    // After the probe above, not before: the probe is what opens an existing file
    // and so what derives its key, and a key already derived is not derived
    // twice. What this adds is the case with no file yet: a reader with no key
    // is told so now, rather than after typing a login code that has nowhere to
    // be kept.
    if let Some(keys) = &keys {
        keys.sealing_key()
            .map_err(|error| key_trouble(&error, passphrase_helps))?;
    }

    let client = ClientBuilder::new(api_id, api_hash)
        .session_store(Box::new(preloaded))
        .build()
        .await
        .map_err(|error| match error {
            // A file that did not open is the key's doing, and the sentence says
            // which key. Never a discard: the preload owns that decision.
            FrameworkError::Session(error) if keys.is_some() => {
                key_trouble(&error, passphrase_helps)
            }
            error => anyhow::Error::new(error).context("building the client"),
        })?;

    let authorized = client
        .is_authorized()
        .await
        .context("checking whether the stored session is signed in")?;

    let client = Arc::new(ProtoClient::new(client));

    if !authorized {
        // A drawable state rather than a failure: the signed-out card is what a
        // reader with no session is in, and it says what to do about it. The
        // empty `Err` is the one account meaning that carries no reason.
        let _ = tx.send(AppEvent::Net(Event::Ready {
            client,
            chats: Vec::new(),
            archived: Vec::new(),
            account: Err(String::new()),
            session_store,
        }));
        report_discarded(discarded, tx);
        report_resealed(resealed, tx);
        return Ok(());
    }

    crate::runtime::note_authorized();

    // The one fetch the launch cannot do without, and the one request most
    // likely to be refused on the way in: Telegram rate-limits a client that has
    // been off for a while, and a single refusal would otherwise throw the
    // reader a terminal `offline:` for something that passes on its own. So it
    // is asked again while there is budget left, saying so each time, and only
    // the last refusal is a failure of bring-up. Everything after it — the
    // account, the feed, the `Ready` — still runs exactly once, on the attempt
    // that worked.
    let mut attempts_used: u8 = 0;
    let chats = loop {
        match client.fetch_private_chats().await {
            Ok(chats) => break chats,
            Err(error) => {
                let Some(delay) = chat_list_retry(attempts_used, &error) else {
                    return Err(anyhow::Error::new(error).context("fetching the chat list"));
                };
                attempts_used += 1;
                let _ = tx.send(AppEvent::Net(Event::ChatListRetrying(ChatListRetry {
                    reason: error,
                    delay,
                    attempt: attempts_used,
                    attempts: CHAT_LIST_ATTEMPTS,
                })));
                tokio::time::sleep(delay).await;
            }
        }
    };
    let account = read_account(&client).await;
    let archived = read_archived(&client).await;

    // The list is fetched before the feed is taken. Resolving what arrived while
    // the client was offline reads peers back out of the session, and iterating
    // the dialogs is what puts them there.
    let updates = client
        .subscribe_updates()
        .await
        .context("taking the update feed")?;

    let _ = tx.send(AppEvent::Net(Event::Ready {
        client,
        chats,
        archived,
        account,
        session_store,
    }));
    report_discarded(discarded, tx);
    report_resealed(resealed, tx);
    // Sent before the pump is spawned, so the loop holds the cancel sender before
    // any end of this feed can reach it.
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let _ = tx.send(AppEvent::Net(Event::FeedStarted(cancel_tx)));
    tokio::spawn(pump(updates, tx.clone(), cancel_rx));

    Ok(())
}

/// Says, if a stored session was discarded, why the reader is being signed out.
///
/// Behind the [`Event::Ready`] it belongs to rather than in front of it: the
/// screen's own answer to a client that is up is a status line of its own, so a
/// sentence sent first would be overwritten before it was ever drawn.
fn report_discarded(discarded: Option<String>, tx: &UnboundedSender<AppEvent>) {
    if let Some(sentence) = discarded {
        let _ = tx.send(AppEvent::Net(Event::SessionDiscarded(sentence)));
    }
}

/// What the reader is told when a plaintext session file was read and sealed in place.
const RESEALED: &str =
    "the session file was not encrypted and now is; it is sealed under your key from here on";

/// Whether the session file exists and is plaintext: a legacy file not yet sealed.
///
/// Empty and unreadable files count as no: there is nothing to say about them.
fn holds_plaintext_session(cfg: &Config) -> bool {
    cfg.session_path
        .as_ref()
        .and_then(|path| std::fs::read(path).ok())
        .is_some_and(|bytes| !bytes.is_empty() && !telegram_framework::sealed::is_sealed(&bytes))
}

/// Says a legacy plaintext session was sealed, behind the [`Event::Ready`] like
/// [`report_discarded`], and for the same reason.
fn report_resealed(resealed: Option<String>, tx: &UnboundedSender<AppEvent>) {
    if let Some(sentence) = resealed {
        let _ = tx.send(AppEvent::Net(Event::SessionResealed(sentence)));
    }
}

/// Why the stored session could not be read, in the register of [`key_trouble`]
/// for a file and plainly for the OS keyring.
fn unreadable_session(error: &SessionError, file: bool) -> String {
    if file {
        format!("{:#}", key_trouble(error, true))
    } else {
        format!("the stored session could not be read: {error}")
    }
}

/// Copies the session in `source` into `dest`, the file at `path`.
///
/// The snapshot is copied as it is: the auth key lives inside it, so it is never
/// extracted here, and `source` is only read. Whatever `dest` seals under is its
/// own business.
fn export_snapshot(
    source: &dyn SessionStore,
    source_is_file: bool,
    dest: &dyn SessionStore,
    path: &Path,
) -> Result<String, String> {
    let data = match source.load() {
        Ok(Some(data)) => data,
        Ok(None) => return Err("there is no stored session to export".to_owned()),
        Err(error) => return Err(unreadable_session(&error, source_is_file)),
    };
    dest.save(&data)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    Ok(format!("session exported to {}", path.display()))
}

/// The refusal for a path that is the configured session file itself.
fn is_the_configured_file(cfg: &Config, path: &Path) -> Result<(), String> {
    if cfg.session_path.as_deref() == Some(path) {
        return Err(format!(
            "{} is the configured session file already; name another path",
            path.display()
        ));
    }
    Ok(())
}

/// [`export_snapshot`] from the configured store into the file at `path`, sealed
/// under the current key.
fn export_session(
    cfg: &Config,
    config_path: &Path,
    slot: AccountSlot,
    path: &Path,
    keyring: impl Fn() -> Arc<dyn KeyProvider>,
) -> Result<String, String> {
    is_the_configured_file(cfg, path)?;
    let paths = accounts::slot_paths(config_path, cfg, slot.account());
    let session_path = session_file_path(&paths.session);
    let Session { store, .. } = session_store_with(&paths, cfg, &keyring);
    let dest =
        FileStore::with_key_provider(path, key_provider_for_session(cfg, session_path, &keyring));
    export_snapshot(&*store, cfg.session_path.is_some(), &dest, path)
}

/// Replaces the session in `dest` with the one in `source`, the file at `path`.
///
/// `known` is the account the reader is signed in as, when there is one. A
/// snapshot of another account is refused, and so is one that does not say whose
/// it is while an account is known: the check cannot pass on a guess. Signed out
/// there is nothing to compare, and any snapshot is taken. `dest` is written
/// only after every check has passed. The snapshot is saved whole, so the auth
/// key it carries is neither read nor rewritten.
fn import_snapshot(
    source: &dyn SessionStore,
    dest: &dyn SessionStore,
    dest_is_file: bool,
    known: Option<i64>,
    path: &Path,
) -> Result<String, String> {
    let data = match source.load() {
        Ok(Some(data)) => data,
        Ok(None) => return Err(format!("there is no session in {}", path.display())),
        Err(error) => return Err(unreadable_session(&error, true)),
    };
    if let Some(known) = known {
        match data.account() {
            Some(found) if found.user_id == known => {}
            Some(found) => {
                return Err(format!(
                    "{} holds account {}, but you are signed in as account {known}; \
                     nothing was imported",
                    path.display(),
                    found.user_id
                ));
            }
            None => {
                return Err(format!(
                    "{} does not say which account it is, and you are signed in as \
                     account {known}; nothing was imported",
                    path.display()
                ));
            }
        }
    }
    dest.save(&data).map_err(|error| {
        let kept = if dest_is_file {
            "the session file"
        } else {
            "the keyring"
        };
        format!("could not write the session to {kept}: {error}; it was left as it was")
    })?;
    Ok(format!("session imported from {}", path.display()))
}

/// [`import_snapshot`] from the file at `path`, opened under the current key,
/// into the configured store.
fn import_session(
    cfg: &Config,
    config_path: &Path,
    slot: AccountSlot,
    path: &Path,
    known: Option<i64>,
    keyring: impl Fn() -> Arc<dyn KeyProvider>,
) -> Result<String, String> {
    is_the_configured_file(cfg, path)?;
    let paths = accounts::slot_paths(config_path, cfg, slot.account());
    let session_path = session_file_path(&paths.session);
    let source =
        FileStore::with_key_provider(path, key_provider_for_session(cfg, session_path, &keyring));
    let Session { store, .. } = session_store_with(&paths, cfg, &keyring);
    import_snapshot(&source, &*store, cfg.session_path.is_some(), known, path)
}

/// Runs an import off the loop, for the reason an export is.
fn spawn_import_session(
    cfg: Config,
    config_path: PathBuf,
    slot: AccountSlot,
    path: PathBuf,
    known: Option<i64>,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::task::spawn_blocking(move || {
        let event = match import_session(&cfg, &config_path, slot, &path, known, || {
            Arc::new(KeyringKeyProvider::default())
        }) {
            Ok(sentence) => Event::SessionImported(sentence),
            Err(sentence) => Event::SessionMoved(sentence),
        };
        let _ = tx.send(AppEvent::Net(event));
    });
}

/// Starts every queued session export and import.
fn run_session_actions(app: &mut App, state: &mut State) {
    while let Some(action) = app.take_session_action() {
        let (Some(cfg), Some(tx)) = (state.cfg_now(), state.tx.clone()) else {
            continue;
        };
        match action {
            Action::SubmitSessionPassphrase { value } => {
                submit_passphrase(state, value.expose(), &tx);
            }
            Action::ChangeSessionPassphrase { new } => {
                spawn_change_passphrase(cfg, state.history_file.clone(), new, tx);
            }
            Action::ExportSession { path } => {
                spawn_export_session(cfg, state.config_path.clone(), state.slot, path, tx);
            }
            Action::ImportSession { path } => {
                let known = match &app.session.account {
                    tui::app::AccountState::Known(account) => Some(account.user_id),
                    _ => None,
                };
                spawn_import_session(cfg, state.config_path.clone(), state.slot, path, known, tx);
            }
            _ => {}
        }
    }
}

/// Writes local names through the history cache.
///
/// No client is needed, so this runs before `drive`'s early return: a rename
/// made while the client is down still reaches the file.
fn run_local_name_actions(app: &mut App, state: &mut State) {
    while let Some(Action::SetLocalName { peer_id, name }) = app.take_local_name_action() {
        app.set_local_name(peer_id, name.as_deref());
        if state.cached.messages.set_alias(peer_id, name.as_deref()) {
            state.cached.dirty = true;
            state.cached.rename_pending = true;
            if state.history_file.is_none() {
                app.flash(rename_not_saved("no history file"));
            }
        }
    }
}

/// The sentence for a rename the file did not take.
fn rename_not_saved(reason: &str) -> String {
    format!("rename: could not save — {reason}")
}

/// Holds a typed passphrase for this process and brings the client up again on it.
///
/// The file is opened by the bring-up and by nothing else here, so a wrong
/// passphrase is the read-only failure it always was: it comes back as
/// [`Event::SessionKeyRequired`] with the file untouched. The history cache's
/// key follows the typed one, so it opens and is written under the same key as
/// the session. One bring-up at a time: a submit that lands on one in flight
/// waits for the reader's next try.
fn submit_passphrase(state: &mut State, typed: &str, tx: &UnboundedSender<AppEvent>) {
    state.passphrase = Some(zeroize::Zeroizing::new(typed.to_owned()));
    let Some(cfg) = state.cfg_now() else {
        return;
    };
    // The typed passphrase is the process's key from here on: the history cache
    // and every later bring-up use the same Arc.
    let file_keys = state.file_key_provider(&cfg);
    state.set_file_keys(file_keys.clone());
    if let Some(file) = &state.history_file
        && file.set_provider(Arc::clone(&file_keys))
    {
        let (cache, tag) = crate::runtime::load_history(file, state.slot_label().as_deref());
        state.restore_history(cache);
        state.restore_history_tag(tag);
    }
    if !state.bringing_up {
        state.bringing_up = true;
        spawn_opening(
            cfg,
            &state.config_path,
            state.opening(),
            state.file_keys(),
            tx.clone(),
        );
    }
}

/// Re-seals the session file, and the history archive beside it, under `new`.
///
/// The current file is opened first with the current key, so a key that does
/// not open it fails here, before anything is written. The archive is re-sealed
/// before the session is written, because the archive holds what only the wire
/// once had and a failed re-seal leaves it untouched; a session that then fails
/// to write is put right by re-sealing the archive back under the current key,
/// and the reader is told when even that does not work.
fn change_passphrase(
    cfg: &Config,
    history: Option<&HistoryFile>,
    new: &str,
    keyring: impl Fn() -> Arc<dyn KeyProvider>,
) -> Result<(), String> {
    if cfg.session_key_file.is_some() {
        return Err(
            "this session is encrypted with session_key_file, not a passphrase: sign out, \
             remove session_key_file, delete the old key file, set a passphrase, and sign in"
                .to_owned(),
        );
    }
    let Some(path) = &cfg.session_path else {
        return Err(
            "there is no session file: :passphrase changes the passphrase of the encrypted \
             session file, and none is configured"
                .to_owned(),
        );
    };
    if new.trim().is_empty() {
        return Err("the passphrase cannot be empty".to_owned());
    }
    let current_keys = key_provider_for_session(cfg, Some(path), &keyring);
    let current = FileStore::with_key_provider(path, Arc::clone(&current_keys));
    let data = match current.load() {
        Ok(Some(data)) => data,
        Ok(None) => return Err(format!("there is no session in {}", path.display())),
        Err(error) => return Err(unreadable_session(&error, true)),
    };
    let next: Arc<dyn KeyProvider> =
        Arc::new(PassphraseProvider::with_params(new, cfg.kdf_params()));
    if let Some(history) = history {
        history.reseal(Arc::clone(&next))?;
    }
    let next_store = FileStore::with_key_provider(path, Arc::clone(&next));
    if let Err(error) = next_store.save(&data) {
        // A save fails after its rename when the directory cannot be synced: the
        // session is then already under `next`. Putting the archive back would
        // split the two, so the change stands and the previous envelope stays,
        // letting either passphrase open the archive if a power cut undoes the
        // rename.
        if matches!(next_store.load(), Ok(Some(_))) {
            tracing::warn!(%error, "the new session is in place but its directory was not synced");
            return Ok(());
        }
        if let Some(history) = history
            && let Err(back) = history.reseal(Arc::clone(&current_keys))
        {
            tracing::warn!(%back, "the history archive could not be put back");
            return Err(format!(
                "could not write {}: {error}; the history archive is under the new \
                 passphrase and could not be put back",
                path.display()
            ));
        }
        return Err(format!("could not write {}: {error}", path.display()));
    }
    // The session is durable now, so the way back is no longer needed. A stale
    // previous envelope is harmless and the next reseal overwrites it, so a
    // failure here only warns.
    if let Some(history) = history
        && let Err(error) = history.confirm_rekey()
    {
        tracing::warn!(%error, "a stale previous archive key was left in place");
    }
    Ok(())
}

/// Runs a passphrase change off the loop: deriving the key blocks.
fn spawn_change_passphrase(
    cfg: Config,
    history: Option<HistoryFile>,
    new: tui::app::Secret,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::task::spawn_blocking(move || {
        let result = change_passphrase(&cfg, history.as_ref(), new.expose(), || {
            Arc::new(KeyringKeyProvider::default())
        })
        .map(|()| new);
        let _ = tx.send(AppEvent::Net(Event::PassphraseChanged(result)));
    });
}

/// Runs an export off the loop: the key derivation and the keyring both block.
fn spawn_export_session(
    cfg: Config,
    config_path: PathBuf,
    slot: AccountSlot,
    path: PathBuf,
    tx: UnboundedSender<AppEvent>,
) {
    tokio::task::spawn_blocking(move || {
        let sentence = export_session(&cfg, &config_path, slot, &path, || {
            Arc::new(KeyringKeyProvider::default())
        })
        .unwrap_or_else(|sentence| sentence);
        let _ = tx.send(AppEvent::Net(Event::SessionMoved(sentence)));
    });
}

/// The account's own profile, or why there is not one.
///
/// Read once, here, and not when the panel is opened: the profile does not
/// change under a reader, and a panel that blanked and refilled every time would
/// be a panel they could not trust. A failure is carried rather than raised,
/// because the conversations are here either way and the screen is usable
/// without a profile — the panel says why it has none.
async fn read_account(client: &ProtoClient) -> Result<domain::account::Account, String> {
    match client.fetch_account().await {
        Ok(account) => Ok(account),
        Err(error) => {
            tracing::warn!(%error, "the account's own profile could not be read");
            Err(format!("{error:#}"))
        }
    }
}

/// Reads the archive folder, treating a failure as an empty archive.
///
/// The archive is not load-bearing for bring-up: a reader whose chat list
/// arrived can use the program, and the next launch asks again.
async fn read_archived(client: &ProtoClient) -> Vec<Chat> {
    match client.fetch_archived_chats().await {
        Ok(chats) => chats,
        Err(error) => {
            tracing::warn!(%error, "the archive could not be fetched");
            Vec::new()
        }
    }
}

/// Where the session is kept, in the words the profile panel says it in.
///
/// The decision, and the only one: [`session_store`] builds the store out of
/// the same paths, and this is their description of the session, so the panel
/// cannot describe a store the session is not in.
fn session_description(paths: &SlotPaths) -> tui::SessionStore {
    paths.description.clone()
}

/// The description of a session an account being added will write, before its
/// id is known.
///
/// The keyring entry is the same for every id, so that case is certain. A
/// configured file gains the account's id as a suffix, which cannot be known
/// here — the [`SlotStore::fresh`] save mints it — so the configured spelling is
/// named until [`Event::Ready`] for the signed-in account corrects it.
fn fresh_description(cfg: &Config) -> tui::SessionStore {
    match &cfg.session_path {
        Some(path) => tui::SessionStore::EncryptedFile(path.clone()),
        None => tui::SessionStore::Keyring,
    }
}

/// The store the session goes in, and the key behind it when that is a file.
struct Session {
    store: Box<dyn SessionStore>,

    /// The file's key source. `None` for the OS credential store, which needs no
    /// key from here.
    keys: Option<Arc<dyn KeyProvider>>,
}

/// The store the session goes in, resolved under the process's one key provider.
///
/// A file session gets the shared Arc, so the session file and the history
/// cache keep one key; the OS credential store needs none from here, so it is
/// `None` and a key-file launch makes no credential-store call.
fn session_store_shared(paths: &SlotPaths, keys: Arc<dyn KeyProvider>) -> Session {
    let keys = match paths.session {
        SessionTarget::Keyring(_) => None,
        SessionTarget::File(_) => Some(keys),
    };
    session(paths, keys)
}

/// Moves an older keychain session and key into the slot's files.
///
/// Runs per bring-up on a blocking thread, not at launch: the keychain read can
/// wait on a system prompt, and the first frame must not wait for it. A slot
/// whose file already exists makes no keychain read at all.
async fn migrate_slot(cfg: &Config, config_path: &Path, slot: AccountSlot) -> Result<()> {
    let (cfg, config_path) = (cfg.clone(), config_path.to_path_buf());
    tokio::task::spawn_blocking(move || {
        profile::migrate_derived_key(&config_path, &cfg, slot);
        profile::migrate_legacy_session(&config_path, &cfg, slot);
    })
    .await
    .context("migrating the stored session")
}

/// [`session_store_shared`], with the OS-keyring key source passed in.
///
/// Used by the tests and by the export/import actions — a store resolved
/// outside the loop, without reaching the real credential store.
fn session_store_with(
    paths: &SlotPaths,
    cfg: &Config,
    keyring: impl FnOnce() -> Arc<dyn KeyProvider>,
) -> Session {
    let keys = match &paths.session {
        SessionTarget::Keyring(_) => None,
        SessionTarget::File(path) => Some(key_provider_for_session(cfg, Some(path), keyring)),
    };
    session(paths, keys)
}

/// The store `paths` names, with `keys` when the session is a file.
fn session(paths: &SlotPaths, keys: Option<Arc<dyn KeyProvider>>) -> Session {
    Session {
        keys: keys.clone(),
        store: Box::new(SlotStore::existing(
            accounts::Target::Existing(paths.session.clone()),
            keys,
        )),
    }
}

fn session_file_path(target: &SessionTarget) -> Option<&Path> {
    match target {
        SessionTarget::File(path) => Some(path),
        SessionTarget::Keyring(_) => None,
    }
}

/// Where the session file's key comes from: passphrase, key file, or the
/// keychain only while migrating an older derived-key profile.
///
/// The order is the whole policy. Neither being usable is not answered here with
/// a third source — least of all with no key at all — but when the provider is
/// first asked for a key, as [`key_trouble`].
fn key_provider_for_session(
    cfg: &Config,
    session_path: Option<&Path>,
    keyring: impl FnOnce() -> Arc<dyn KeyProvider>,
) -> Arc<dyn KeyProvider> {
    if let Some(passphrase) = cfg.passphrase() {
        return Arc::new(PassphraseProvider::with_params(
            passphrase,
            cfg.kdf_params(),
        ));
    }
    if let Some(path) = &cfg.session_key_file {
        if cfg.session_key_file_derived && !path.exists() && session_path.is_some_and(Path::exists)
        {
            return keyring();
        }
        return Arc::new(telegram_framework::sealed::KeyFileProvider::new(path));
    }
    keyring()
}

/// The key source the history cache is sealed under: the session file's own,
/// built from the same configuration, so the two share one key.
pub(crate) fn file_key_provider_for_session(
    cfg: &Config,
    session_path: Option<&Path>,
) -> Arc<dyn KeyProvider> {
    key_provider_for_session(
        cfg,
        session_path,
        || Arc::new(KeyringKeyProvider::default()),
    )
}

/// The `offline:` sentence for a session file whose key is missing or wrong.
///
/// Names what the reader can set, and says the file was left alone, because the
/// alternative they will fear is that it was thrown away.
///
/// A missing key and a rejected one are [`KeyRequired`] underneath, which is what
/// opens the passphrase question; the sentence is the same either way. A key
/// file is not a passphrase, so when `passphrase_helps` is false the failure is
/// plain: the provider's sentence names the key file and its recovery, and
/// this one says the session file was left alone and points at the path.
fn key_trouble(error: &SessionError, passphrase_helps: bool) -> anyhow::Error {
    if !passphrase_helps {
        return anyhow::anyhow!(
            "{error}; the session file was left as it was; \
             see docs/installing.md for the session file path"
        );
    }
    match error {
        SessionError::Unavailable(why) => anyhow::Error::new(KeyRequired {
            rejected: false,
            sentence: format!(
                "the session file is encrypted and no key is available: set \
                 TELEVIM_SESSION_PASSPHRASE or make the OS keyring available ({why}); \
                 the file was left as it was"
            ),
        }),
        SessionError::Read(_) => anyhow::anyhow!(
            "{error}; check the file and its permissions; the file was left as it was"
        ),
        other => {
            let sentence = format!(
                "{other}; check TELEVIM_SESSION_PASSPHRASE or the OS keyring; \
                 the file was left as it was"
            );
            if matches!(other, SessionError::Load(_)) {
                anyhow::Error::new(KeyRequired {
                    rejected: true,
                    sentence,
                })
            } else {
                anyhow::anyhow!(sentence)
            }
        }
    }
}

/// A session file that cannot be opened for want of a key, or with the one it
/// was given. Carried inside the `offline:` error so bring-up can tell the
/// screen to ask for a passphrase; it prints as the sentence alone.
#[derive(Debug)]
struct KeyRequired {
    /// A key was tried and the file refused it.
    rejected: bool,
    sentence: String,
}

impl std::fmt::Display for KeyRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.sentence)
    }
}

impl std::error::Error for KeyRequired {}

/// Forwards the feed to the loop for as long as it lasts.
///
/// The feed ends when the client shuts down, and `None` is that: the task stops,
/// and the loop is told so it can rebuild the client and take a new feed. A
/// failure while resolving a gap in the sequence is waited out up to
/// [`CHAT_LIST_ATTEMPTS`] times — [`feed_error_retry`]'s answer, slept here in
/// the pump's task so the driver's 250 ms tick never waits on it — and read
/// past while the feed stays usable. Past the bound the feed is ended instead:
/// the loop below records its position and reports it, which is the feed's end
/// asking for the one rebuild.
async fn pump(
    mut updates: UpdateStream,
    tx: UnboundedSender<AppEvent>,
    mut cancel: oneshot::Receiver<()>,
) {
    let mut errors_seen: u8 = 0;
    // `Some(true)`: a manual reconnect asked for the end. `Some(false)`: the
    // feed was replaced or forgotten, so nobody is waiting on its end. `None`:
    // the feed ended on its own.
    let stopped = loop {
        let next = tokio::select! {
            signal = &mut cancel => break Some(signal.is_ok()),
            next = updates.next() => next,
        };
        let Some(result) = next else { break None };
        match result {
            Ok(event) => {
                if tx.send(AppEvent::Net(Event::Update(event))).is_err() {
                    // The loop is gone, so there is nothing left to tell.
                    break None;
                }
            }
            Err(error) => {
                if let Some(delay) = feed_error_retry(errors_seen, &error) {
                    errors_seen += 1;
                    tracing::warn!(%error, "the update feed reported a failure it can recover from");
                    let retry = FeedRetry {
                        reason: error,
                        delay,
                        attempt: errors_seen,
                        attempts: CHAT_LIST_ATTEMPTS,
                    };
                    if tx.send(AppEvent::Net(Event::FeedRetrying(retry))).is_err() {
                        // The loop is gone, so there is nothing left to tell.
                        break None;
                    }
                    // A manual reconnect cancels the wait rather than sitting it out.
                    let signal = tokio::select! {
                        signal = &mut cancel => Some(signal.is_ok()),
                        () = tokio::time::sleep(delay) => None,
                    };
                    if let Some(manual) = signal {
                        break Some(manual);
                    }
                } else {
                    tracing::warn!(%error, "the update feed kept failing past its bound; ending it so the client is rebuilt");
                    break None;
                }
            }
        }
    };

    match stopped {
        // Dropped without recording the position, so the session keeps the
        // position it last recorded and the rebuilt feed replays anything this
        // one had not delivered. Recording it here could move the position past
        // updates that never reached the loop.
        Some(true) => {}
        // Replaced or forgotten: the connection now belongs to someone else, so
        // this feed reports nothing.
        Some(false) => return,
        // The feed ended on its own, so the position it reached is final.
        // Recording it is an explicit call rather than something the drop does,
        // because it has to be awaited, and the next launch resolves a gap
        // against the stored position — so a session left pointing further back
        // would replay every update in between. Bounded, so a stuck connection
        // cannot hold the rebuild.
        None => match tokio::time::timeout(FEED_FINISH_TIMEOUT, updates.finish()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "the update position could not be recorded");
            }
            Err(_) => {
                tracing::warn!(
                    "recording the update position timed out; the last recorded one stays"
                );
            }
        },
    }

    // The end is reported **after** the position is recorded: the app rebuilds
    // the client and only drops the old one when the new `Ready` replaces it, so
    // this ordering is what keeps the position syncing against the client whose
    // store it belongs to (G9). If the loop is already gone there is nowhere to
    // report it to.
    let _ = tx.send(AppEvent::Net(Event::FeedEnded));
}

/// The request a flood-wait pause is still holding, once its wait has run out.
///
/// The page asked for is the one that was withheld: the continuation the stored
/// cursor names, or the first page when no cursor was reached. Beginning the
/// spec again is a continuation, so the rows already shown stay, and it is what
/// stops the next pass asking a second time. `None` while the wait is still
/// running, and with no search at all.
fn take_resumed_search(app: &mut App, state: &State, now: Instant) -> Option<Action> {
    let search = app.global_search();
    if now < search.paused_until()? {
        return None;
    }
    let spec = search.spec()?.clone();
    let action = match &state.global_next {
        Some((stored, _)) if stored == &spec => Action::MoreGlobal { spec: spec.clone() },
        _ => Action::GlobalSearch { spec: spec.clone() },
    };

    app.begin_global_search(&spec);
    Some(action)
}

/// Whether a client is up whose feed has not started yet, so a reconnect must
/// wait for that feed rather than start a second one. A client with no feed
/// and no pending end is that window; an Offline client is a spent budget, and
/// it is rebuilt.
fn feed_starting(has_client: bool, feed_ended: bool, connection: ConnectionState) -> bool {
    has_client && !feed_ended && connection != ConnectionState::Offline
}

/// Starts a bring-up now, for a manual reconnect with no feed to cancel.
///
/// Spends the automatic budget, so the feed-ended block does not start a second
/// bring-up for the same request.
fn bring_up_now(state: &mut State) {
    if let (Some(cfg), Some(tx)) = (state.cfg_now(), state.tx.clone()) {
        state.auto_reconnect_used = true;
        state.bringing_up = true;
        spawn_opening(
            cfg,
            &state.config_path,
            state.opening(),
            state.file_keys(),
            tx,
        );
    }
}

/// Asks for whatever page the screen is about to need.
///
/// Called after every event and every tick, so it has to be cheap and it has to
/// be idempotent: what it decides is [`wanted`]'s, and what it does is start one
/// fetch and record that it did.
#[allow(clippy::too_many_lines)]
pub fn drive(app: &mut App, state: &mut State, tx: &UnboundedSender<AppEvent>) {
    // A transient status is the one thing here that expires on its own, and a
    // frame cannot expire it: `status_text` is read from a shared reference.
    // This runs every pass, so it is the natural clock.
    app.expire_status(Instant::now());
    // The peer's typing note expires the same way and for the same reason: it is
    // state an event set, and the loop's tick is the only thing that can take it
    // back, because a frame is drawn from a shared reference.
    app.expire_typing(Instant::now());
    // Nothing is open, so there is no conversation for a cursor to describe —
    // nor a jump to be waiting on, because closing a conversation forgets one.
    if app.conversation.conversation.window.chat_id == 0 {
        state.history.cursor = None;
        state.history.jump = None;
    }

    // A chat the reader has highlighted and stopped on shows its card. Taken
    // before the client is looked up, so the card's one contact read is asked
    // for on the same pass the highlight settled on.
    app.open_settled_card(Instant::now());

    // Read here, before the client is looked up, and not as an action: the state a
    // retry is asked for in is the state with no client, where the action drain
    // below never runs.
    if app.take_retry_request() {
        if state.bringing_up {
            app.flash("already trying to connect");
        } else if let (Some(cfg), Some(tx)) = (state.cfg_now(), state.tx.clone()) {
            state.bringing_up = true;
            spawn_opening(
                cfg,
                &state.config_path,
                state.opening(),
                state.file_keys(),
                tx,
            );
        }
    }

    // The reader's `:reconnect`, read beside the retry for the same reason: the
    // state it is asked in may have no feed. A live feed is cancelled, and its end
    // rebuilds through the block below; with no live feed, a bring-up starts now.
    if app.take_reconnect_command() {
        if state.bringing_up {
            app.flash("already trying to connect");
        } else {
            // A client with no feed and no feed-ended pending is the window between
            // `Ready` and the feed's start. A second feed there would run beside the
            // first, so the command waits for the feed that is coming. An Offline
            // client is one whose budget ran out, and it is rebuilt.
            let starting = feed_starting(
                state.client.is_some(),
                state.reconnect_requested,
                app.connection(),
            );
            match state.feed_cancel.take() {
                Some(cancel) => {
                    // The budget resets for this attempt, so the feed's end rebuilds.
                    state.auto_reconnect_used = false;
                    app.set_connection(ConnectionState::Reconnecting);
                    // A failed send means the feed already ended, and no rebuild is pending.
                    if cancel.send(()).is_err() {
                        bring_up_now(state);
                    }
                }
                None if starting => app.flash("already trying to connect"),
                None => bring_up_now(state),
            }
        }
    }

    // The feed ended, so the client is rebuilt and a new feed taken. Read in the
    // same place as the reader's retry and for the same reason — the state a
    // reconnect is needed in has no feed at all. A bring-up already in flight is
    // not stacked on, and the one automatic reconnect is bounded: a second feed
    // end before an update has cleared the flag is the reader-visible failure,
    // exactly as a launch that spent every chat-list attempt is.
    if state.take_reconnect_request() {
        if auto_reconnect(state) {
            state.auto_reconnect_used = true;
            state.auto_reconnect_at = Some(Instant::now());
            if let (Some(cfg), Some(tx)) = (state.cfg_now(), state.tx.clone()) {
                state.bringing_up = true;
                spawn_opening(
                    cfg,
                    &state.config_path,
                    state.opening(),
                    state.file_keys(),
                    tx,
                );
            }
        } else if !state.bringing_up {
            apply_offline(app, state, &anyhow::anyhow!("the update feed ended again"));
        }
    }

    // An arrival under a card or a blur is kept rather than spent: the marker
    // it is owed is refused for as long as the card covers the conversation or
    // the terminal reports itself unfocused, and the pass after the reader
    // backs out of the card or returns focus asks again.
    let arrived = state.read_receipts() == ReadReceiptMode::OnOpen
        && !card_covers_conversation(app)
        && !focus_withholds_read(app)
        && !state.read_owed.is_empty();
    if arrived {
        state.read_owed.clear();
    }
    // Before the client is looked up, like the retry: these touch the stored
    // session and the history file, and no client is the state a reader needs
    // them in.
    run_session_actions(app, state);
    run_local_name_actions(app, state);
    if let Err(reason) = run_recording_actions(app, state) {
        state.recording = None;
        state.recorded = None;
        app.cancel_recording();
        app.flash(reason);
    }

    // The reader's outbound requests are drained before `wanted`, which returns
    // early while a history page backs off and while nothing is open: a send
    // must not be held up by either. An action taken with no client to answer it
    // is held, in order, for the pass that has one, because a message typed
    // offline must not be thrown away.
    //
    // Two of them need no client at all, and are answered before that gate:
    // asking for a second account, and switching to one the picker listed. A
    // client is exactly what a switch does not have, and the cancel has to work
    // with none.
    while let Some(action) = state.next_action(app) {
        if handle_update_action(app, state, &action, tx) {
            continue;
        }
        match &action {
            Action::AddAccount => {
                state.detach_account(app, Opening::Fresh);
                continue;
            }
            Action::SwitchAccount { id } => {
                state.switch_account(app, *id);
                continue;
            }
            Action::LoginCancelled if state.is_switching() => {
                state.cancel_switch(app);
                continue;
            }
            _ => {}
        }
        // A play is answered here, ahead of the client gate, so a cached note
        // plays offline; a miss goes on as the open that downloads it.
        let action = match action {
            Action::TogglePlayback {
                chat_id,
                message_id,
            } => match state.toggle_playback(app, chat_id, message_id) {
                Some(download) => download,
                None => continue,
            },
            action => action,
        };
        let Some(client) = state.client.clone() else {
            // Nothing to answer with: the action waits, in order, for the client
            // that comes up.
            state.hold(action);
            break;
        };
        if matches!(&action, Action::MarkAllRead) {
            request_mark_all_read(&client, app, state.outbox_generation, tx);
            continue;
        }
        let media = media_job(&action, app, state);
        request_action(&client, state, action, media, tx);
    }

    // The note's position advances on the player's own thread; this pass is
    // where the screen's record catches up, and where a note that ended, or
    // whose conversation was left, is let go. After the actions, so a play the
    // reader just asked for is on the screen this pass and not the next.
    let report = state.playback_report(app.conversation.conversation.window.chat_id);
    apply_playback(app, report);

    let Some(client) = state.client.clone() else {
        // No client, so nothing is asked for — but a conversation opened
        // while there is none is still owed what the cache holds for it, or
        // an offline reader switching chats finds every one of them empty.
        // The cursor is left alone: the newest page is still unasked for, and
        // the client that comes up asks for it.
        seed_opened(app, state);
        // Offline the wire owes no page, but the archive may hold the next
        // older stretch: put it in front of the cached window before leaving.
        schedule_archived_older(app, state, tx);
        return;
    };

    if let Some(send) = begin_queued_send(app, state) {
        spawn_text_send(&client, state.outbox_generation, send, tx);
    }

    // A flood wait is the one failure with a time on it, and the reader is not
    // asked for a key once it has passed: the withheld page is asked for again.
    // This is the clock because it runs on every pass, the 250 ms tick included.
    if let Some(action) = take_resumed_search(app, state, Instant::now()) {
        request_action(&client, state, action, None, tx);
    }

    let generation = state.outbox_generation;
    for (chat_id, max_id) in sent_read_targets(app, state) {
        request_read(&client, chat_id, max_id, generation, tx);
    }

    // The fullness answer is read from the archive when an older page is first
    // wanted and then held until sign-out. Saying it here rather than in
    // `wanted` keeps that decision pure, and keeps the line visible across a
    // reconnect, which can replace the status but not the answer.
    state.note_archive_full(app);
    let next = wanted(app, state.history, Instant::now());
    // An arrival in the open conversation asks for the marker again, through the
    // same target as opening does. A Latest does its own just below, once its
    // window has begun, so it is not asked twice on one pass.
    if arrived
        && !matches!(next, Wanted::Latest(_))
        && let Some((chat_id, max_id)) = read_target(app, state)
    {
        request_read(&client, chat_id, max_id, generation, tx);
    }

    match next {
        Wanted::Nothing => {}

        Wanted::Latest(peer_id) => {
            let cursor = begin_latest(app, state, peer_id);
            if let Some((chat_id, max_id)) = latest_read(app, state) {
                request_read(&client, chat_id, max_id, generation, tx);
            }
            request(
                &client,
                FetchDirection::Latest,
                cursor,
                state.feed_generation,
                tx,
                state
                    .open_probe
                    .as_ref()
                    .map(|probe| Arc::clone(&probe.fetch)),
            );
        }

        Wanted::Page(direction, cursor) => {
            // A resumed open owes its read marker to the newest row the store
            // showed, exactly as a freshly opened one owes it to its Latest
            // page: the marker does not wait for the page that confirms the
            // run, whichever end serves that page.
            if direction == FetchDirection::Newer
                && app.tail_unconfirmed()
                && let Some((chat_id, max_id)) = latest_read(app, state)
            {
                request_read(&client, chat_id, max_id, generation, tx);
            }
            // If the archive already holds the stretch below the window, read
            // it instead of asking the wire for a page we have downloaded.
            if direction == FetchDirection::Older && schedule_archived_older(app, state, tx) {
                return;
            }
            // The same above it: a window drawn from the store resumes at its
            // newest row, and the store often holds the run past that row.
            if direction == FetchDirection::Newer && schedule_archived_newer(app, state, tx) {
                return;
            }
            // A full archive is the one refusal the wire honors: there is
            // room for nothing older, so no page is downloaded and the reader
            // was told why by the status line. The serve above has already
            // offered everything stored below the window.
            if direction == FetchDirection::Older && state.history.full {
                return;
            }
            app.begin_fetch(direction);
            request(&client, direction, cursor, state.feed_generation, tx, None);
        }

        Wanted::Jump(jump) => {
            // `wanted` only names a jump once the conversation has a cursor, so
            // this is the same guard it read: a page that replaces a window has
            // to be reported to the cursor that describes it.
            let Some(cursor) = state.history.cursor else {
                return;
            };

            // Recorded before the request, like the cursor above, and for the
            // same reason: the reader holding the key must not turn into a
            // request per pass.
            state.history.jump = Some(jump);
            request_jump(&client, jump, cursor, state.feed_generation, tx);
        }
    }
}

fn handle_update_action(
    app: &mut App,
    state: &mut State,
    action: &Action,
    tx: &UnboundedSender<AppEvent>,
) -> bool {
    let Action::Update(action) = action else {
        return false;
    };
    update::handle(
        app,
        &state.config_path,
        action.clone(),
        &mut state.update_cancel,
        tx,
    );
    true
}

/// The download a media open asks for, if it can be asked for at all.
///
/// Resolved in `drive`, where the conversation on show is: the download task has
/// no state to ask, and a message that is not on show has no kind to name its
/// file by.
fn media_job(action: &Action, app: &mut App, state: &mut State) -> Option<MediaJob> {
    let (chat_id, message_id) = match action {
        Action::OpenMedia {
            chat_id,
            message_id,
        }
        | Action::SaveMedia {
            chat_id,
            message_id,
            ..
        } => (*chat_id, *message_id),
        _ => return None,
    };
    let kind = open_media_kind(&app.conversation.conversation, chat_id, message_id);
    let media_id = open_media_id(&app.conversation.conversation, chat_id, message_id);
    kind.zip(state.media_cache.clone()).map(|(kind, cache)| {
        begin_media_download(app, chat_id, message_id);
        let cancel = Arc::new(AtomicBool::new(false));
        state.media_cancel.push(MediaCancel {
            chat_id,
            message_id,
            flag: Arc::clone(&cancel),
        });
        MediaJob {
            kind,
            media_id,
            cancel,
            cache,
        }
    })
}

/// Starts on a conversation's newest page: puts what the cache holds for it on
/// screen, and records the fetch that will replace it.
///
/// Everything [`drive`]'s `Latest` arm does short of the request itself, which
/// needs a client: these effects can be checked without one, the way
/// [`apply_ready_to_screen`]'s are.
///
/// **Every way of opening a conversation ends here** — the chat list, `:chat`,
/// a search result, the launch landing and `--chat` — because each of them
/// leaves a window the cursor does not name, and that is what [`wanted`] answers
/// with the newest page. It runs on the same pass as the open, so the first
/// frame drawn after it is the cached window, not the `Loading…` row.
///
/// The seed is [`seed_opened`]'s, which a driver with no client runs on its
/// own.
fn begin_latest(app: &mut App, state: &mut State, peer_id: i64) -> HistoryCursor {
    seed_opened(app, state);
    if crate::runtime::measuring() {
        state.open_probe = Some(OpenProbe::new(
            peer_id,
            !app.conversation.conversation.window.is_empty(),
            state.open_key.unwrap_or_else(Instant::now),
            crate::runtime::launch_instant(),
        ));
    }

    let cursor = HistoryCursor::new(peer_id);
    // Recorded before the request rather than after it, so that the next pass —
    // which is a quarter of a second away — does not ask for the same page again
    // while this one is still on its way.
    state.history.cursor = Some(cursor);
    app.begin_fetch(FetchDirection::Latest);
    cursor
}

/// Puts what the cache holds for the conversation just opened on screen.
///
/// *Just opened* is the cursor's word, the one [`wanted`] reads: a
/// conversation the cursor does not name has not had its newest page begun.
/// Once one has, an empty window is the wire's answer — a conversation with
/// nothing in it — and laying cached rows over it would show the reader
/// messages the server has just said are not there.
///
/// The cache is read only for an empty window. A window with rows in it would
/// refuse the seed — a retry after a newest page that failed, or a client
/// brought back up over the conversation the reader was in — and reading the
/// cache for it would copy a page out only to throw it away.
///
/// Needs no client, so it is the whole of an open when there is none:
/// [`begin_latest`] runs it and then asks; [`drive`] runs it alone while
/// offline.
fn seed_opened(app: &mut App, state: &mut State) {
    let open = app.conversation.conversation.window.chat_id;
    if open == 0
        || state
            .history
            .cursor
            .is_some_and(|cursor| cursor.peer_id() == open)
        || !app.conversation.conversation.window.is_empty()
    {
        return;
    }
    // The chips travel with the window: a bring-up lands no wire page, so the
    // reactions and pins the store holds are the only ones that can be seeded.
    // Read them before the window is filled, then seed them after it — the view
    // drops a chip for a message it does not hold.
    let reactions = state.cached.messages.reactions(open);
    let pinned = state.cached.messages.pins(open);
    app.seed_from_cache(open, state.cached_history(open));
    seed_reactions(app, open, reactions);
    seed_pins(app, open, pinned);
    // A search hit the cache holds is landed on now, so that no jump is fetched
    // for it. Every path that seeds a window comes through here.
    state.cached_landing = app.land_search_jump();
}

/// Whether a feed that has just ended may be reconnected, or has spent its one
/// automatic attempt.
///
/// A pure answer over [`State`], so the bound can be checked without a client or
/// a runtime, the way [`chat_list_retry`]'s is. Two refusals, and they mean
/// different things to the caller: `bringing_up` says a bring-up is already on
/// its way and will answer for itself, while [`State::auto_reconnect_used`] says
/// the one attempt is gone and this feed's end is the failure.
fn auto_reconnect(state: &State) -> bool {
    !state.bringing_up && !state.auto_reconnect_used
}

/// Decides which page to ask for, from what the screen and the cursor say.
fn wanted(app: &App, history: History, now: Instant) -> Wanted {
    let open = app.conversation.conversation.window.chat_id;
    if open == 0 {
        return Wanted::Nothing;
    }

    // A fetch that failed holds every direction of its own conversation for a
    // while. Asking again at once is what turns a throttle into a storm, and the
    // page is not going anywhere. Another conversation is not held by it.
    if history.retry_at.is_some_and(|at| now < at)
        && history.retry_peer.is_none_or(|peer| peer == open)
    {
        return Wanted::Nothing;
    }

    // A conversation the cursor does not name has just been opened, and the page
    // it needs is the newest one: there is nothing loaded to page from either
    // end of. A jump waits behind this rather than beside it, because its answer
    // is reported to the same cursor and there is not one yet.
    let Some(cursor) = history.cursor.filter(|cursor| cursor.peer_id() == open) else {
        return Wanted::Latest(open);
    };

    // A jump outranks paging: the window it is going to be answered in has not
    // been fetched, so a page from an end of the one on show is work the
    // replacement would throw away.
    if let Some(jump) = app.pending_jump() {
        return if history.jump == Some(jump) {
            Wanted::Nothing
        } else {
            Wanted::Jump(jump)
        };
    }

    // Older first: a window shorter than the margin is near both of its ends at
    // once, and the reader is more often looking for what came before. A full
    // archive refuses only the wire, not the stored rows: the page is still
    // named, the driver serves what the archive holds below the window, and
    // only the download is stopped — the reader is told why by the status line.
    if app.wants_older() {
        return Wanted::Page(FetchDirection::Older, cursor);
    }
    // A window drawn from the store is waiting to hear what came after it, and
    // the wait is not the reader's to hold up: the view pinned to the newest
    // stored message is exactly the reader the missing stretch matters to, so
    // the confirming page is asked for wherever the reader is scrolled. The
    // other guards are [`App::wants_newer`]'s, for the reason it gives. The
    // wait is cleared — not kept — by the page that reaches the end of the
    // run, so a window that has heard the end falls through to the
    // reader-driven ask below.
    let window = &app.conversation.conversation.window;
    if (app.tail_unconfirmed() || app.wants_newer())
        && !app.is_fetching(FetchDirection::Newer)
        && !app.is_fetching(FetchDirection::Latest)
        && !window.is_empty()
        && !window.exhausted_newer
    {
        return Wanted::Page(FetchDirection::Newer, cursor);
    }

    Wanted::Nothing
}

/// The conversation and newest message the read marker should go up to on this
/// open, if one should be sent.
///
/// Only the conversation on show is considered, and only while its list entry
/// still has unread messages. A profile card covering the conversation, or a
/// terminal that has reported itself unfocused, withholds the marker. The
/// ceiling is the newest message the list knows of (`last_message_id`), not the
/// window's end. A missing or non-positive id is never sent, because it names
/// no message the server holds. A ceiling already accepted is not sent again.
fn read_target(app: &App, state: &State) -> Option<(i64, i64)> {
    read_target_for(app, state, app.conversation.conversation.window.chat_id)
}

fn read_target_for(app: &App, state: &State, chat_id: i64) -> Option<(i64, i64)> {
    if chat_id == 0 || card_covers_conversation(app) || focus_withholds_read(app) {
        return None;
    }
    let chat = app.chats().iter().find(|chat| chat.id == chat_id)?;
    if chat.unread_count == 0 && !chat.unread_mark {
        return None;
    }
    let max_id = chat.last_message_id.filter(|id| *id > 0)?;
    (state.read_acked != Some((chat_id, max_id))).then_some((chat_id, max_id))
}

fn sent_read_targets<'a>(
    app: &'a App,
    state: &'a mut State,
) -> impl Iterator<Item = (i64, i64)> + 'a {
    let owed = if state.read_receipts() == ReadReceiptMode::OnSend
        && !card_covers_conversation(app)
        && !focus_withholds_read(app)
    {
        std::mem::take(&mut state.read_owed)
    } else {
        HashSet::new()
    };
    owed.into_iter()
        .filter_map(move |chat_id| read_target_for(app, state, chat_id))
}

/// Collects visible chats that can be marked read, and mark-only chats to clear.
fn mark_all_targets(app: &App) -> (Vec<(i64, i64)>, Vec<i64>, u32) {
    let mut reads = Vec::new();
    let mut marks = Vec::new();
    let mut failed = 0;
    for chat in app.chats() {
        if chat.unread_count > 0 {
            if let Some(max_id) = chat
                .last_message_id
                .filter(|id| *id > 0 && i32::try_from(*id).is_ok())
            {
                reads.push((chat.id, max_id));
            } else {
                failed += 1;
            }
        } else if chat.unread_mark {
            marks.push(chat.id);
        }
    }
    (reads, marks, failed)
}

/// The sentence for the completed read fan-out.
fn bulk_read_sentence(done: u32, failed: u32) -> String {
    match (done, failed) {
        (1, 0) => "marked 1 chat read".to_owned(),
        (_, 0) => format!("marked {done} chats read"),
        (0, _) => format!("nothing marked read: {failed} failed"),
        _ => format!("marked {done} chats read, {failed} failed"),
    }
}

/// The read marker a freshly opened or a resumed conversation asks for, or
/// none.
///
/// A card that covers the conversation, or a terminal that has reported itself
/// unfocused, refuses the marker, so the conversation is owed it:
/// [`State::read_owed`] keeps it for the pass after the card or the blur, which
/// asks again through [`read_target`].
fn latest_read(app: &App, state: &mut State) -> Option<(i64, i64)> {
    if state.read_receipts() != ReadReceiptMode::OnOpen {
        return None;
    }
    let target = read_target(app, state);
    let open = app.conversation.conversation.window.chat_id;
    if target.is_none() && (card_covers_conversation(app) || focus_withholds_read(app)) && open != 0
    {
        state.read_owed.clear();
        state.read_owed.insert(open);
    }
    target
}

/// Whether a profile card is on show in the conversation's place.
///
/// The window is only ever replaced by a real open, so a conversation the
/// reader has not confirmed is never the one on show: the card is what covers
/// it. Browsing a card therefore keeps the marker back, and confirming the card
/// (or backing out of it) is what puts the conversation in front of the reader
/// again.
fn card_covers_conversation(app: &App) -> bool {
    matches!(app.ui.pane, tui::app::Pane::Profile(_))
}

/// Whether the terminal's focus report withholds the automatic read marker.
///
/// True only once the terminal has reported at least one focus event and the
/// most recent one was a blur; a terminal that never reports focus events keeps
/// sending the marker on open and on arrival.
fn focus_withholds_read(app: &App) -> bool {
    app.focus.reported && !app.focus.focused
}

/// Whether the reader can currently see this conversation's messages.
fn looking_at(app: &App, chat_id: i64) -> bool {
    app.conversation.conversation.window.chat_id == chat_id && !card_covers_conversation(app)
}

/// Builds a desktop notice only for a fresh incoming message worth surfacing.
fn notice_for(app: &App, state: &State, message: &Message) -> Option<Notice> {
    state.notify.as_ref()?;
    if message.is_outgoing || looking_at(app, message.chat_id) {
        return None;
    }
    if app.chat_is_muted(message.chat_id) {
        return None;
    }
    if app.focus.reported && app.focus.focused {
        return None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        });
    if now.saturating_sub(message.timestamp) > NOTIFY_FRESH_SECS {
        return None;
    }
    Some(Notice {
        chat_id: message.chat_id,
        title: app
            .chat_display_name(message.chat_id)
            .map_or_else(|| format!("chat {}", message.chat_id), str::to_owned),
        body: body_line(message)?,
    })
}

/// Tells Telegram the reader has read a conversation up to `max_id`, and hands
/// the answer back to the loop.
///
/// The same shape as [`request`], and for the same reason: the round trip is its
/// own task. Only an accepted marker is reported, and a refused one is logged and
/// dropped — there is no retry, and the count stays, so the next open asks again.
fn request_read(
    client: &Arc<ProtoClient>,
    chat_id: i64,
    max_id: i64,
    generation: u64,
    tx: &UnboundedSender<AppEvent>,
) {
    let client = Arc::clone(client);
    let tx = tx.clone();

    tokio::spawn(async move {
        match client.mark_read(chat_id, max_id).await {
            Ok(()) => {
                let _ = tx.send(AppEvent::Net(Event::ReadMarked {
                    chat_id,
                    max_id,
                    generation,
                }));
            }
            Err(error) => {
                tracing::debug!(%error, chat_id, max_id, "the read marker was not accepted; the unread count is kept");
            }
        }
    });
}

/// Reads every eligible visible chat in one sequential background task.
fn request_mark_all_read(
    client: &Arc<ProtoClient>,
    app: &mut App,
    generation: u64,
    tx: &UnboundedSender<AppEvent>,
) {
    let (reads, marks, mut failed) = mark_all_targets(app);
    if reads.is_empty() && marks.is_empty() {
        app.flash(if failed == 0 {
            "nothing to mark read".to_owned()
        } else {
            bulk_read_sentence(0, failed)
        });
        return;
    }

    let client = Arc::clone(client);
    let tx = tx.clone();
    tokio::spawn(async move {
        let mut done = 0;
        for (chat_id, max_id) in reads {
            match client.mark_read(chat_id, max_id).await {
                Ok(()) => {
                    done += 1;
                    let _ = tx.send(AppEvent::Net(Event::ReadMarked {
                        chat_id,
                        max_id,
                        generation,
                    }));
                }
                Err(error) => {
                    failed += 1;
                    tracing::debug!(%error, chat_id, "mark-all-read: the read marker was not accepted");
                }
            }
        }
        for chat_id in marks {
            match client.set_unread_mark(chat_id, false).await {
                Ok(()) => {
                    done += 1;
                    let _ = tx.send(AppEvent::Net(Event::UnreadMarked {
                        chat_id,
                        unread: false,
                        result: Ok(()),
                    }));
                }
                Err(error) => {
                    failed += 1;
                    tracing::debug!(%error, chat_id, "mark-all-read: the unread mark was not cleared");
                }
            }
        }
        let _ = tx.send(AppEvent::Net(Event::BulkReadFinished { done, failed }));
    });
}

/// Asks for one page, and hands the answer back to the loop.
///
/// The fetch runs as its own task rather than being awaited where it is asked
/// for: the event loop is the only thing drawing the screen, and a round trip is
/// long enough that awaiting one would stop the reader's keystrokes from being
/// read at all.
fn request(
    client: &Arc<ProtoClient>,
    direction: FetchDirection,
    cursor: HistoryCursor,
    generation: u64,
    tx: &UnboundedSender<AppEvent>,
    fetch_probe: Option<Arc<AtomicU64>>,
) {
    let client = Arc::clone(client);
    let tx = tx.clone();

    tokio::spawn(async move {
        let mut cursor = cursor;
        let anchor = match direction {
            FetchDirection::Latest => None,
            FetchDirection::Older => cursor.oldest_loaded_id(),
            FetchDirection::Newer => cursor.newest_loaded_id(),
        };

        let started = fetch_probe.as_ref().map(|_| Instant::now());
        let result = match direction {
            FetchDirection::Latest => client.fetch_latest(cursor.peer_id(), PAGE).await,
            FetchDirection::Older => client.fetch_older(&mut cursor, PAGE).await,
            FetchDirection::Newer => client.fetch_newer(&mut cursor, PAGE).await,
        };

        if let (Some(probe), Some(started)) = (fetch_probe, started) {
            let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX - 1);
            probe.store(micros.saturating_add(1), Ordering::Relaxed);
        }
        // The loop may have gone; there is then nothing to report the page to.
        let _ = tx.send(AppEvent::Net(Event::History {
            direction,
            anchor,
            cursor,
            generation,
            result,
        }));
    });
}

/// Asks for a page around the message or the day the reader jumped to, and hands
/// the answer back to the loop.
///
/// The same shape as [`request`], and for the same reason: the round trip is its
/// own task so that a jump does not stop the reader's keystrokes from being read.
/// A day or date jump's anchor is the target day's first unix second rather than
/// a message id, so it is fetched by that date; every other jump names a message
/// to centre the page on.
fn request_jump(
    client: &Arc<ProtoClient>,
    jump: Jump,
    cursor: HistoryCursor,
    generation: u64,
    tx: &UnboundedSender<AppEvent>,
) {
    let client = Arc::clone(client);
    let tx = tx.clone();

    tokio::spawn(async move {
        let result = match jump.kind {
            JumpKind::Date => {
                client
                    .fetch_around_date(jump.peer_id, jump.target_id, PAGE)
                    .await
            }
            _ => {
                client
                    .fetch_around(jump.peer_id, jump.target_id, PAGE)
                    .await
            }
        };

        let _ = tx.send(AppEvent::Net(Event::Jumped {
            jump,
            cursor,
            generation,
            result,
        }));
    });
}

/// Whether a query is shaped like a `@username` rather than a name.
///
/// The rule is the framework's `normalize_username`, repeated here because it is
/// private there and this module — not `tui` — is where the routing decision
/// lives: a handle is what remains after an optional leading `@` and any
/// surrounding whitespace, and a name is any query with whitespace left in it.
/// An empty handle is not a handle, so a bare `@` falls to the name search.
fn looks_like_username(query: &str) -> bool {
    let trimmed = query.trim();
    let name = trimmed.strip_prefix('@').unwrap_or(trimmed);
    !name.is_empty() && !name.chars().any(char::is_whitespace)
}

/// The one person to open directly, when a result set is exactly one.
///
/// A single candidate — a resolved handle, or a name only one contact matches —
/// is the answer the reader asked for rather than a list to choose from (Q4).
/// Zero or many means the list is shown.
fn sole_candidate(users: &[UserCandidate]) -> Option<&UserCandidate> {
    match users {
        [only] => Some(only),
        _ => None,
    }
}

/// What a `ResolveUser` action found, before it becomes an event.
enum Lookup {
    /// The exact username resolved to one person.
    Resolved(UserCandidate),

    /// The name search listed the people it matched.
    Listed(Vec<UserCandidate>),
}

/// Answers a `ResolveUser`: resolve a handle exactly, or search a name.
///
/// The routing is Q5's: a username-shaped query is tried through the exact
/// resolver first, and only a handle nobody owns falls through to the contact
/// search — a stranger is reachable by handle and by nothing else, while a name
/// is never lost to the handle path because that path declines it first. A
/// name-shaped query goes straight to the search. An empty query names nobody, so
/// it skips both and lists the reader's top correspondents instead.
async fn lookup(client: &ProtoClient, query: &str) -> Result<Lookup, ProtoError> {
    if query.trim().is_empty() {
        return Ok(Lookup::Listed(client.top_peers().await?));
    }

    if looks_like_username(query)
        && let Some(user) = client.resolve_user(query).await?
    {
        return Ok(Lookup::Resolved(user));
    }

    Ok(Lookup::Listed(
        client.search_users(query, SEARCH_MATCHES).await?,
    ))
}

fn begin_queued_send(app: &mut App, state: &mut State) -> Option<tui::OutboxSend> {
    if state.outbox_in_flight.is_some()
        || app.is_sending()
        || app.connection() != ConnectionState::Connected
    {
        return None;
    }
    let send = app.next_queued_send()?;
    state.outbox_in_flight = Some((send.chat_id, send.temp_id));
    app.mark_send_sending(send.chat_id, send.temp_id);
    app.begin_send(send.temp_id);
    Some(send)
}

fn spawn_text_send(
    client: &Arc<ProtoClient>,
    generation: u64,
    send: tui::OutboxSend,
    tx: &UnboundedSender<AppEvent>,
) {
    let client = Arc::clone(client);
    let tx = tx.clone();
    tokio::spawn(async move {
        let event = match tokio::time::timeout(
            SEND_TIMEOUT,
            client.send_message(send.chat_id, &send.text, send.reply_to),
        )
        .await
        {
            Ok(result) => Event::OutboxSent {
                generation,
                chat_id: send.chat_id,
                temp_id: send.temp_id,
                result,
            },
            Err(_) => Event::SendTimedOut {
                generation,
                chat_id: send.chat_id,
                temp_id: send.temp_id,
            },
        };
        let _ = tx.send(AppEvent::Net(event));
    });
}

/// Asks for a message's text in another language, and hands the answer back.
///
/// Its own task for the same reason as every request here: a round trip must not
/// stop the reader's keystrokes being read. The language travels with the action,
/// so nothing here reads the configuration.
fn request_translate(
    client: &Arc<ProtoClient>,
    chat_id: i64,
    message_id: i64,
    lang: String,
    tx: &UnboundedSender<AppEvent>,
) {
    let client = Arc::clone(client);
    let tx = tx.clone();

    tokio::spawn(async move {
        let result = client.translate_message(chat_id, message_id, &lang).await;
        let _ = tx.send(AppEvent::Net(Event::Translated {
            chat_id,
            message_id,
            result,
        }));
    });
}

/// The translation an action asks for, with the language to ask it in.
///
/// `None` for every other action. The action carries the language when the
/// interface has it; a request that names none takes the configured target rather
/// than sending an empty one Telegram would refuse.
fn translate_request(state: &State, action: &Action) -> Option<(i64, i64, String)> {
    let Action::Translate {
        chat_id,
        message_id,
        lang,
    } = action
    else {
        return None;
    };

    let lang = if lang.is_empty() {
        state.translation_target()
    } else {
        lang.clone()
    };

    Some((*chat_id, *message_id, lang))
}

/// Asks for the page the stored cursor starts after.
///
/// Answered before `request_plain` because the cursor lives in `State`, which
/// that function does not hold. A cursor for another spec is no cursor at all —
/// the search it belonged to is gone.
fn request_more_global(
    client: &Arc<ProtoClient>,
    state: &State,
    spec: &SearchSpec,
    tx: &UnboundedSender<AppEvent>,
) {
    let Some((stored, cursor)) = state.global_next.as_ref() else {
        return;
    };
    if stored != spec {
        return;
    }

    let request = global_request(spec, Some(*cursor));
    let spec = spec.clone();
    let client = Arc::clone(client);
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = client.search_global(&request).await;
        let _ = tx.send(AppEvent::Net(Event::GlobalSearched {
            spec,
            result,
            append: true,
        }));
    });
}

/// Performs the operation the reader asked for, and hands the answer back.
///
/// The same shape as the two above, and for the same reason: a round trip in the
/// event loop would stop the reader's keystrokes from being read while it runs.
///
/// It takes the state because the sign-in is the one operation whose *input* is
/// a `proto` token rather than a value the reader typed: the code and the
/// two-factor challenge are `proto` types `tui` may not name, so they are spent
/// here. Both are taken **before** the task is spawned, because a task that
/// borrowed them would outlive this function and neither token can be copied.
// One arm of dispatch per action, in the order the sign-in gate and the state
// have to be consulted: splitting it would only move the arms apart.
#[allow(clippy::too_many_lines)]
fn request_action(
    client: &Arc<ProtoClient>,
    state: &mut State,
    action: Action,
    media: Option<MediaJob>,
    tx: &UnboundedSender<AppEvent>,
) {
    // The sign-out. It needs the client, so it cannot fall through to
    // `request_plain` below with everything else: the session this destroys is
    // reached through it and through nothing else.
    if let Action::Logout = action {
        let client = Arc::clone(client);
        let tx = tx.clone();
        tokio::spawn(async move {
            let result = client.logout().await.map_err(|error| format!("{error:#}"));
            let _ = tx.send(AppEvent::Net(Event::LoggedOut { result }));
        });
        return;
    }

    if handle_upload_action(client, state, &action, tx) {
        return;
    }

    // The reader's cancel sets a flag the transfer reads, so it is answered from
    // the state the flags live in and never reaches the network.
    if let Action::CancelMediaDownload {
        chat_id,
        message_id,
    } = action
    {
        state.cancel_media(chat_id, message_id);
        return;
    }

    // The reader giving up on the step. Nothing to ask for: `tui` has already put
    // its own state back to the phone, and the tokens that step was reached with
    // are what has to go with it.
    let action = match action {
        Action::LoginCancelled => {
            state.login.code = None;
            state.login.challenge = None;
            return;
        }
        other => other,
    };

    // The reader reached the end of the page: ask for the one the stored cursor
    // starts after.
    if let Action::MoreGlobal { spec } = &action {
        request_more_global(client, state, spec, tx);
        return;
    }

    // A translation needs a language, and the configuration is where one is
    // chosen, so it is answered here rather than in `request_plain`.
    if let Some((chat_id, message_id, lang)) = translate_request(state, &action) {
        request_translate(client, chat_id, message_id, lang, tx);
        return;
    }

    // An empty query is no search: nothing is asked of the network for it. The
    // search itself was begun on the `tui` side, before the action was queued.
    // A first page begins a new sequence, so a cursor left from an older search
    // is dropped rather than resumed later.
    if let Action::GlobalSearch { spec } = &action {
        if spec.text.is_empty() {
            return;
        }
        state.global_next = None;
    }

    let Action::Login { field, value } = action else {
        request_plain(client, action, media, state.outbox_generation, tx);
        return;
    };

    let client = Arc::clone(client);
    let tx = tx.clone();
    let session_store = state.session_store.clone().unwrap_or_default();

    match field {
        LoginField::Phone => {
            tokio::spawn(async move {
                // Asked for locally, because Telegram's own answer to an empty
                // number is a throttled round trip that says nothing a reader
                // typing `⏎` on a blank field cannot be told here.
                let phone = value.trim();
                let result = if phone.is_empty() {
                    Err(ProtoError::Auth {
                        refusal: Refusal::PhoneInvalid,
                        detail: None,
                    })
                } else {
                    client.request_login_code(phone).await
                };
                let _ = tx.send(AppEvent::Net(Event::CodeRequested {
                    phone: value,
                    result,
                }));
            });
        }

        LoginField::Code => {
            let Some(code) = state.login.code.take() else {
                // Nothing to redeem: the step was left without answering it, and
                // a request with no hash would burn a login attempt on nothing.
                tracing::debug!("a login code was submitted with no code to redeem it");
                return;
            };
            tokio::spawn(async move {
                let result = client.sign_in(code, value.trim()).await;
                report_sign_in(
                    |result| Event::SignedIn { result },
                    client,
                    result,
                    session_store,
                    &tx,
                )
                .await;
            });
        }

        LoginField::Password => {
            let Some(challenge) = state.login.challenge.take() else {
                tracing::debug!("a password was submitted with no challenge to check it against");
                return;
            };
            tokio::spawn(async move {
                let result = client.check_password(challenge, value.trim()).await;
                report_sign_in(
                    |result| Event::PasswordChecked { result },
                    client,
                    result,
                    session_store,
                    &tx,
                )
                .await;
            });
        }
    }
}

/// Reports a finished sign-in step, and does what being signed in means.
///
/// The answer is wrapped in `as_event` rather than hard-coded, because the two
/// steps are two events: a panel counting password attempts left must not count
/// them against a login code. The account answer is sent first, so the overlay
/// comes down while the chat list is still on its way; a step that did not finish
/// — a refusal, or the password step still to come — reports itself and stops,
/// because there is nothing to fetch for an account that is not signed in yet.
async fn report_sign_in(
    as_event: fn(Result<SignIn, ProtoError>) -> Event,
    client: Arc<ProtoClient>,
    result: Result<SignIn, ProtoError>,
    session_store: tui::SessionStore,
    tx: &UnboundedSender<AppEvent>,
) {
    match result {
        Ok(SignIn::Account(account)) => {
            let _ = tx.send(AppEvent::Net(as_event(Ok(SignIn::Account(
                account.clone(),
            )))));

            // The same tail bring-up runs, and deliberately tolerantly: a
            // sign-in that worked and a chat list that did not is a signed-in
            // account with nothing on show, which is drawable. `Offline` would
            // wipe the account the reader just earned.
            let chats = match client.fetch_private_chats().await {
                Ok(chats) => chats,
                Err(error) => {
                    tracing::warn!(%error, "the chat list could not be fetched after signing in");
                    Vec::new()
                }
            };
            let archived = read_archived(&client).await;
            // The launch path reads the account's own profile, and this one has
            // to reach the same screen: the login hand-back carries the identity
            // and nothing else, and the card does not re-read on open, so a bio
            // or a birthday would be missing until the next launch. A failed read
            // falls back to the hand-back rather than losing the sign-in.
            let account = match read_account(&client).await {
                Ok(full) => full,
                Err(_) => account,
            };
            match client.subscribe_updates().await {
                Ok(updates) => {
                    let (cancel_tx, cancel_rx) = oneshot::channel();
                    let _ = tx.send(AppEvent::Net(Event::FeedStarted(cancel_tx)));
                    tokio::spawn(pump(updates, tx.clone(), cancel_rx));
                }
                Err(error) => {
                    tracing::warn!(%error, "the update feed could not be taken after signing in");
                }
            }

            let _ = tx.send(AppEvent::Net(Event::Ready {
                client,
                chats,
                archived,
                account: Ok(account),
                session_store,
            }));
        }

        other => {
            let _ = tx.send(AppEvent::Net(as_event(other)));
        }
    }
}

// Drain microphone controls even if a network action is waiting for reconnect.
fn run_recording_actions(app: &mut App, state: &mut State) -> Result<(), String> {
    while let Some(action) = app.take_recording_action() {
        match action {
            Action::StartRecording { chat_id } if app.recording_chat() == Some(chat_id) => {
                state.recorded = None;
                state.recording = Some((chat_id, crate::recording::Recording::start()?));
            }
            Action::StopRecording => {
                let Some((chat_id, recording)) = state.recording.take() else {
                    return Err("No recording is active".into());
                };
                let (bytes, duration) = recording.stop()?;
                state.recorded = Some((chat_id, bytes, duration));
            }
            Action::CancelRecording => {
                state.recording = None;
                state.recorded = None;
            }
            Action::SendVoice { chat_id, temp_id } => {
                if let Some((target, bytes, duration)) = state.recorded.take()
                    && target == chat_id
                {
                    store_pending_upload(
                        state,
                        temp_id,
                        UploadSource::Voice {
                            bytes: bytes.into(),
                            duration,
                        },
                    );
                    state.hold(Action::RetryUpload { chat_id, temp_id });
                } else {
                    app.end_send(temp_id);
                    app.dismiss_failed(temp_id);
                    return Err("No recording is available".into());
                }
            }
            _ => {}
        }
    }
    if state.recording.is_some() && app.focus.reported && !app.focus.focused {
        return Err("Recording cancelled on focus loss".into());
    }
    let chat = app.recording_chat();
    if let Some((target, recording)) = &state.recording {
        if Some(*target) == chat {
            recording.check()?;
        } else {
            state.recording = None;
        }
    }
    if state
        .recorded
        .as_ref()
        .is_some_and(|(target, ..)| Some(*target) != chat)
    {
        state.recorded = None;
    }
    Ok(())
}

fn handle_upload_action(
    client: &Arc<ProtoClient>,
    state: &mut State,
    action: &Action,
    tx: &UnboundedSender<AppEvent>,
) -> bool {
    match action {
        Action::SendAttachment {
            chat_id,
            temp_id,
            path,
            kind,
        } => start_upload(
            client,
            state,
            *chat_id,
            *temp_id,
            UploadSource::file(path.clone(), *kind),
            tx,
        ),
        Action::SendMediaGroup {
            chat_id,
            temp_id,
            paths,
            kind,
            caption,
        } => {
            start_upload(
                client,
                state,
                *chat_id,
                *temp_id,
                UploadSource::Files {
                    paths: paths.clone(),
                    kind: *kind,
                    caption: caption.clone(),
                },
                tx,
            );
        }
        Action::RetryUpload { chat_id, temp_id } => {
            if let Some(pending) = state.pending_uploads.get(temp_id) {
                start_upload(
                    client,
                    state,
                    *chat_id,
                    *temp_id,
                    pending.source.clone(),
                    tx,
                );
            } else {
                let _ = tx.send(AppEvent::Net(Event::Sent {
                    generation: state.outbox_generation,
                    chat_id: *chat_id,
                    temp_id: *temp_id,
                    result: Err(missing_upload_error()),
                }));
            }
        }
        Action::CancelUpload { temp_id } => cancel_upload(state, *temp_id),
        Action::DismissUpload { temp_id } => dismiss_upload(state, *temp_id),
        _ => return false,
    }
    true
}

/// Starts a streamed attachment upload and keeps its source available for retry.
fn start_upload(
    client: &Arc<ProtoClient>,
    state: &mut State,
    chat_id: i64,
    temp_id: i64,
    source: UploadSource,
    tx: &UnboundedSender<AppEvent>,
) {
    let cancel = store_pending_upload(state, temp_id, source.clone());
    let generation = state.outbox_generation;

    let client = Arc::clone(client);
    let tx = tx.clone();
    tokio::spawn(async move {
        let progress_tx = tx.clone();
        let progress = move |sent, total| {
            let _ = progress_tx.send(AppEvent::Net(Event::UploadProgress {
                generation,
                chat_id,
                temp_id,
                sent,
                total,
            }));
        };
        let result = match source {
            UploadSource::Files {
                paths,
                kind,
                caption,
            } => {
                let paths: Vec<_> = paths.iter().map(|path| expand_tilde(path)).collect();
                match client
                    .send_media_group(chat_id, &paths, kind, &caption, progress, cancel)
                    .await
                {
                    Ok(messages) => {
                        let _ = tx.send(AppEvent::Net(Event::AlbumSent {
                            generation,
                            chat_id,
                            temp_id,
                            messages,
                        }));
                        return;
                    }
                    Err(error) => Err(error),
                }
            }
            UploadSource::Voice { bytes, duration } => {
                client
                    .send_voice(chat_id, &bytes, duration, progress, cancel)
                    .await
            }
        };
        let _ = tx.send(AppEvent::Net(Event::Sent {
            generation,
            chat_id,
            temp_id,
            result,
        }));
    });
}

fn store_pending_upload(state: &mut State, temp_id: i64, source: UploadSource) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    state.pending_uploads.insert(
        temp_id,
        PendingAttachment {
            source,
            cancel: Arc::clone(&cancel),
        },
    );
    cancel
}

fn cancel_upload(state: &State, temp_id: i64) {
    if let Some(pending) = state.pending_uploads.get(&temp_id) {
        pending.cancel.store(true, Ordering::Relaxed);
    }
}

fn dismiss_upload(state: &mut State, temp_id: i64) {
    state.pending_uploads.remove(&temp_id);
}

fn missing_upload_error() -> ProtoError {
    ProtoError::Framework(FrameworkError::AttachmentUnreadable {
        path: "<unknown>".to_owned(),
        reason: "the upload path is no longer available; attach the file again".to_owned(),
    })
}

/// Everything a sign-in step is *not*: an operation on a conversation, or a
/// question about somebody.
// One arm per action: splitting the match would only move the arms apart.
#[allow(clippy::too_many_lines)]
fn request_plain(
    client: &Arc<ProtoClient>,
    action: Action,
    media: Option<MediaJob>,
    generation: u64,
    tx: &UnboundedSender<AppEvent>,
) {
    let client = Arc::clone(client);
    let tx = tx.clone();

    tokio::spawn(async move {
        match action {
            Action::Edit {
                chat_id,
                message_id,
                text,
            } => {
                let result = client.edit_message(chat_id, message_id, &text).await;
                let _ = tx.send(AppEvent::Net(Event::Edited {
                    chat_id,
                    message_id,
                    result,
                }));
            }

            Action::Delete {
                chat_id,
                message_ids,
            } => {
                let result = client.delete_messages(chat_id, &message_ids).await;
                let _ = tx.send(AppEvent::Net(Event::Deleted {
                    chat_id,
                    message_ids,
                    result,
                }));
            }

            Action::Forward {
                chat_id,
                message_ids,
                dest_chat_id,
            } => {
                let event = forward(&client, chat_id, message_ids, dest_chat_id, generation).await;
                let _ = tx.send(AppEvent::Net(event));
            }

            Action::React {
                chat_id,
                message_id,
                emoticon,
            } => {
                let result = client
                    .set_reaction(chat_id, message_id, emoticon.as_deref())
                    .await;
                let _ = tx.send(AppEvent::Net(Event::Reacted {
                    chat_id,
                    message_id,
                    result,
                }));
            }

            Action::PinMessage {
                chat_id,
                message_id,
                pin,
            } => {
                let result = if pin {
                    client.pin_message(chat_id, message_id).await
                } else {
                    client.unpin_message(chat_id, message_id).await
                };
                let _ = tx.send(AppEvent::Net(Event::Pinned {
                    chat_id,
                    message_id,
                    pin,
                    result,
                }));
            }

            Action::TogglePin { chat_id, pinned } => {
                let result = client.toggle_pin(chat_id, pinned).await;
                let _ = tx.send(AppEvent::Net(Event::PinToggled {
                    chat_id,
                    pinned,
                    result,
                }));
            }

            Action::SetMuted { chat_id, muted } => {
                let result = client.set_muted(chat_id, muted).await;
                let _ = tx.send(AppEvent::Net(Event::MuteSet {
                    chat_id,
                    muted,
                    result,
                }));
            }

            Action::SetUnreadMark { chat_id, unread } => {
                let result = client.set_unread_mark(chat_id, unread).await;
                let _ = tx.send(AppEvent::Net(Event::UnreadMarked {
                    chat_id,
                    unread,
                    result,
                }));
            }

            // A profile is a question about a person rather than an operation on
            // a conversation, for the same reason as the search below, and it shares
            // this task's shape for the same reason: a round trip here would stop
            // the reader's keystrokes being read while it runs.
            Action::FetchContact { peer_id } => {
                let result = client.fetch_user_profile(peer_id).await;
                let _ = tx.send(AppEvent::Net(Event::Contact { peer_id, result }));
            }

            Action::FetchContacts => {
                let result = client.fetch_contacts().await;
                let _ = tx.send(AppEvent::Net(Event::Contacts { result }));
            }

            // The pinned list is a plain fetch, not a page: the caller drew the
            // overlay before it asked, and the whole messages come back because a
            // row shows a sender, a line and an age.
            Action::FetchPinned { chat_id } => {
                let result = client.fetch_pinned(chat_id, PINNED_LIMIT).await;
                let _ = tx.send(AppEvent::Net(Event::PinnedList { chat_id, result }));
            }

            Action::SetArchived { chat_id, archived } => {
                let result = client.set_archived(chat_id, archived).await;
                let _ = tx.send(AppEvent::Net(Event::Archived {
                    chat_id,
                    archived,
                    result,
                }));
            }

            Action::SetBlocked {
                peer_id,
                name,
                blocked,
            } => {
                let result = client.set_blocked(peer_id, blocked).await;
                let _ = tx.send(AppEvent::Net(Event::Blocked {
                    peer_id,
                    name,
                    blocked,
                    result,
                }));
            }

            Action::DeleteConversation {
                chat_id,
                name,
                both,
            } => {
                let result = client.delete_conversation(chat_id, both).await;
                let _ = tx.send(AppEvent::Net(Event::ConversationDeleted {
                    chat_id,
                    name,
                    both,
                    result,
                }));
            }

            Action::ReportPeer {
                peer_id,
                name,
                reason,
            } => {
                let result = client.report_peer(peer_id, reason).await;
                let _ = tx.send(AppEvent::Net(Event::Reported {
                    name,
                    reason,
                    result,
                }));
            }

            // A search is not an operation on the conversation's messages: it
            // asks a question and returns places. It shares this task's shape
            // for the same reason as the three above — a round trip here would
            // stop the reader's keystrokes being read.
            Action::Search { chat_id, query } => {
                let result = client.search(chat_id, &query, SEARCH_MATCHES).await;
                let _ = tx.send(AppEvent::Net(Event::Searched {
                    chat_id,
                    query,
                    result,
                }));
            }

            // One request for the first page across every correspondent, not one
            // per chat: the action queue is bounded, and the server already ranks
            // across peers. A continuation is asked for by `request_action`,
            // which holds the cursor `tui` may not name.
            Action::GlobalSearch { spec } => {
                let request = global_request(&spec, None);
                let result = client.search_global(&request).await;
                let _ = tx.send(AppEvent::Net(Event::GlobalSearched {
                    spec,
                    result,
                    append: false,
                }));
            }

            // The sign-in actions are answered by `drive` and `request_action`,
            // which have to reach the state before this function exists.
            // `Logout` is asked for there too: it needs the client. Adding an
            // account and switching to one the picker named are answered in
            // `drive` before the client gate, because a client is exactly what
            // a switch does not have.
            // Unreachable rather than wrong: a value is one of the three, never
            // two.
            // The cancel is answered by `request_action`, which holds the flag;
            // nothing is asked of the network for it either. A translation is
            // answered there too: it needs the configured language, which lives
            // in `State`.
            Action::AddAccount
            | Action::MarkAllRead
            | Action::SwitchAccount { .. }
            | Action::Login { .. }
            | Action::LoginCancelled
            | Action::Logout
            | Action::MoreGlobal { .. }
            | Action::Translate { .. }
            | Action::SetLocalName { .. }
            | Action::ExportSession { .. }
            | Action::ImportSession { .. }
            | Action::SubmitSessionPassphrase { .. }
            | Action::ChangeSessionPassphrase { .. }
            | Action::Update(_)
            | Action::SendAttachment { .. }
            | Action::SendMediaGroup { .. }
            | Action::StartRecording { .. }
            | Action::StopRecording
            | Action::CancelRecording
            | Action::SendVoice { .. }
            | Action::CancelUpload { .. }
            | Action::RetryUpload { .. }
            | Action::DismissUpload { .. }
            | Action::TogglePlayback { .. }
            | Action::CancelMediaDownload { .. } => {}

            // The download is the network's and the file it leaves is the
            // viewer's. A message with no kind resolved is refused here rather
            // than in `drive`, so the refusal reaches the status line the same
            // way a failed fetch does: as an event.
            Action::OpenMedia {
                chat_id,
                message_id,
            } => {
                let event = save_media(client.as_ref(), &tx, chat_id, message_id, media).await;
                let _ = tx.send(AppEvent::Net(event));
            }

            Action::SaveMedia {
                chat_id,
                message_id,
                path,
                typed,
            } => {
                let event = export_media(
                    client.as_ref(),
                    &tx,
                    chat_id,
                    message_id,
                    path,
                    &typed,
                    media,
                )
                .await;
                let _ = tx.send(AppEvent::Net(event));
            }

            // A person lookup is a question about a person rather than an
            // operation on a conversation, and it shares this task's shape for
            // the same reason as the search above: a round trip here would stop
            // the reader's keystrokes being read while it runs. The answer is
            // one of three events, chosen by what the lookup found.
            Action::ResolveUser { query } => {
                let event = match lookup(client.as_ref(), &query).await {
                    Ok(Lookup::Resolved(user)) => Event::UserResolved {
                        query,
                        user: Some(user),
                    },
                    Ok(Lookup::Listed(users)) => Event::UsersListed { query, users },
                    Err(error) => Event::UserLookupFailed {
                        query,
                        reason: failure_reason(&error),
                    },
                };
                let _ = tx.send(AppEvent::Net(event));
            }
        }
    });
}

/// Puts a signed-out screen up, or says why the sign-out did not happen.
///
/// **The client goes on success and stays on failure.** The framework's
/// `logout` revokes the key over the network warn-only and fails only when the
/// *local* session could not be cleared, so an error means the reader is still
/// signed in: there is nothing to take down and nothing to replace, and wiping
/// the screen on a failure would leave a signed-in reader looking at a signed-out
/// program.
///
/// **The sign-in field is deliberately not opened here.** It is [`Event::Ready`]
/// that opens it, and opening it twice is not harmless: `set_chats` with an empty
/// list calls `select_chat_none`, which forgets the line's purpose — so a field
/// opened first would lose `PromptKind::Phone` and the reader's next `⏎` would
/// take the message path. This arm installs the screen; the `Ready` that follows
/// installs the screen and the field together.
fn apply_logged_out(app: &mut App, state: &mut State, result: Result<(), String>) {
    match result {
        Ok(()) => {
            // Dropping the `Arc` is the point: the client owns the update relay
            // and aborts its runner when it goes, so the pump feeding this
            // screen ends with it.
            state.client = None;
            if let Some(file) = &state.outbox_file {
                file.clear();
            }
            app.clear_sends();
            state.outbox_in_flight = None;
            state.clear_uploads();
            state.outbox_generation += 1;
            state.feed_generation += 1;
            state.read_owed.clear();
            state.read_acked = None;
            // Dropping the sender ends the old feed quietly: its pump reports nothing.
            state.feed_cancel = None;
            app.set_chats(Vec::new());
            // The words go with the account: a peer id can be reused by
            // another one, and the in-memory clear above already flows to the
            // file on the next sync — this removes the file itself, so no
            // empty payload is left behind. Best-effort: `clear` only warns,
            // and a failed delete must not fail the logout.
            if let Some(file) = &state.draft_file {
                file.clear();
            }
            // The read marks go with the account too: the file above is gone,
            // and the next sync would otherwise write this account's marks
            // back out under the next one.
            app.drafts.clear_read_marks();
            // The cached messages go too, for the same reason and with the
            // same best-effort: another account must never open onto them.
            // From memory as well as from disk, or the next write would put
            // them back.
            state.forget_history();
            state.forget_media();
            // The typed passphrase unlocked *this* account's files, which are
            // gone. Holding it on would seal the next sign-in under a secret
            // the reader gave for someone else; dropping it wipes it.
            state.passphrase = None;
            // The empty reason is the signed-out *state*, not a missing one: the
            // reader chose this, so a line saying why it could not read a
            // profile would be an excuse nobody asked for.
            app.set_account(Err(String::new()));
            "signed out".clone_into(&mut app.ui.status);
        }

        // A real failure, so the real-failure wording. The deliberate-refusal
        // words are gone with the refusal they belonged to.
        Err(reason) => app.ui.status = format!("could not sign out: {reason}"),
    }
}

/// Folds something that arrived from the network into the screen's state.
// One arm per event by design; the media events are four patterns of it.
#[allow(clippy::too_many_lines)]
pub fn apply(app: &mut App, state: &mut State, event: Event) {
    match event {
        Event::OutboxSent {
            generation,
            chat_id,
            temp_id,
            result,
        } => {
            if generation != state.outbox_generation
                || state.outbox_in_flight != Some((chat_id, temp_id))
            {
                return;
            }
            if let Ok(message) = &result {
                state.owe_read_after_send(generation, chat_id);
                state.remember_sent(message);
            }
            settle_outbox(
                app,
                state,
                chat_id,
                temp_id,
                result.map_err(|error| {
                    if matches!(error, ProtoError::Framework(FrameworkError::UploadAborted)) {
                        "cancelled".to_owned()
                    } else {
                        failure_reason(&error)
                    }
                }),
            );
        }
        Event::SendTimedOut {
            generation,
            chat_id,
            temp_id,
        } => {
            if generation == state.outbox_generation
                && state.outbox_in_flight == Some((chat_id, temp_id))
            {
                settle_outbox(app, state, chat_id, temp_id, Err("timed out".to_owned()));
            }
        }
        Event::Ready {
            client,
            chats,
            archived,
            account,
            session_store,
        } => {
            crate::runtime::probe_authorized_ready();
            apply_ready(app, state, client, chats, archived, account, session_store);
            // Opened, so whatever lock the launch found is over.
            app.session_unlocked();
        }

        // Nothing failed, so nothing is an `Offline`: the screen's answer is a
        // sentence about the configuration, which is what the flow draws.
        Event::NoCredentials => {
            app.begin_no_credentials();
            "televim has no application credentials".clone_into(&mut app.ui.status);
        }

        // A flash would be the wrong lifetime here. The sentence is the only
        // account of what happened to the session a reader was signed in with,
        // and a reader who reaches the sign-in form a minute later is looking at
        // a screen they did not expect and has to be told why. It says nothing
        // about the client: there is one either way, and the `Ready` beside it is
        // what puts the screen up.
        Event::SessionKeyRequired { rejected } => app.session_key_required(rejected),
        Event::PassphraseChanged(result) => match result {
            Ok(new) => {
                state.passphrase = Some(zeroize::Zeroizing::new(new.expose().to_owned()));
                if let Some(cfg) = state.cfg_now() {
                    // The re-seal inside `change_passphrase` already moved the
                    // shared history provider to the new passphrase; this Arc
                    // is for the session bring-ups that follow.
                    let file_keys = state.file_key_provider(&cfg);
                    state.set_file_keys(file_keys);
                }
                app.passphrase_changed(Ok(()));
            }
            Err(sentence) => app.passphrase_changed(Err(sentence)),
        },

        Event::SessionDiscarded(sentence)
        | Event::SessionResealed(sentence)
        | Event::SessionMoved(sentence) => {
            app.ui.status = sentence;
        }

        // The same bring-up `:retry` runs, so the session just written is the
        // one the client opens. One already in flight read the old session and
        // is not stacked on: the reader is told to ask again.
        Event::SessionImported(sentence) => {
            app.ui.status = match (state.bringing_up, state.cfg_now(), state.tx.clone()) {
                (false, Some(cfg), Some(tx)) => {
                    state.bringing_up = true;
                    spawn_opening(
                        cfg,
                        &state.config_path,
                        state.opening(),
                        state.file_keys(),
                        tx,
                    );
                    format!("{sentence}; reconnecting")
                }
                _ => format!("{sentence}; :retry reconnects with it"),
            };
        }

        Event::CodeRequested { phone, result } => match result {
            Ok(code) => {
                state.login.code = Some(code);
                // The number the request went out with, not the pre-fill: the
                // row under the code says where Telegram sent it.
                app.session.phone.clone_from(&phone);
                app.login_advanced(domain::session::SessionState::AwaitingCode { phone }, None);
            }
            Err(error) => apply_login_refusal(app, &error, 0),
        },

        Event::SignedIn { result } | Event::PasswordChecked { result } => {
            apply_sign_in(app, state, result);
        }

        // A contact's profile, and nothing else: no status and no cursor. The
        // card is already on show and already says it is waiting, so the answer
        // fills it in — and an answer for a card the reader has left is dropped by
        // `set_contact`, which is the only place that knows which card is on show.
        Event::Contact { peer_id, result } => match result {
            Ok(profile) => app.set_contact(peer_id, Some(profile.blocked), Ok(profile.account)),
            Err(error) => app.set_contact(peer_id, None, Err(failure_reason(&error))),
        },

        // The directory, with any local name the reader has given one of its
        // people. The name is applied here rather than in the widget so that the
        // list and the chat row cannot disagree about what somebody is called.
        Event::Contacts { result } => match result {
            Ok(mut people) => {
                for person in &mut people {
                    if let Some(local) = app.local_names.get_mut(&person.user_id) {
                        // The only place a person with no chat is named by the
                        // server, so it is where their alias learns the name a
                        // bare `:rename` should bring back.
                        if person.display_name != local.text {
                            local.server.clone_from(&person.display_name);
                        }
                        person.display_name.clone_from(&local.text);
                    }
                }
                app.conversation.contacts.adopt(people);
            }
            Err(error) => app.conversation.contacts.fail(failure_reason(&error)),
        },

        // The pinned list, for the chat it was asked about. An answer for a chat
        // the reader has left — or for a list they have closed — is not the list
        // on show, and is dropped rather than drawn under another title. A
        // failure is said once and leaves the rows the reader already had: a
        // refetch that failed must not empty a list, and it is not retried.
        Event::PinnedList { chat_id, result } => match result {
            Ok(messages) => {
                let ids = messages.iter().map(|message| message.id).collect();
                if app.conversation.pinned.adopt(chat_id, messages) {
                    // The answer is the set as well as the rows: a pin whose
                    // message is older than the window is still pinned, and the
                    // rows are the conversation's identifiers rather than this
                    // list's. Nothing is removed here — the update stream owns
                    // that, and the fetch is capped.
                    let _ = app
                        .conversation
                        .conversation
                        .apply_event(&UpdateEvent::PinChanged {
                            chat_id,
                            message_ids: ids,
                            pinned: true,
                        });
                }
            }
            Err(error) => {
                if app.conversation.pinned.fail(chat_id) {
                    app.flash(format!("pinned: {}", failure_reason(&error)));
                }
            }
        },

        Event::Offline(reason) => apply_offline(app, state, &reason),

        Event::ChatListRetrying(retry) => apply_chat_list_retrying(app, &retry),

        Event::ChatListRefreshed { generation, result } => {
            if state.chat_list_refresh == Some(generation) {
                state.chat_list_refresh = None;
            }
            if generation != state.feed_generation {
                return;
            }
            let arrivals = std::mem::take(&mut state.chat_list_refresh_arrivals);
            let reads = std::mem::take(&mut state.chat_list_refresh_reads);
            match result {
                Ok(mut chats) => {
                    for fetched in &mut chats {
                        if let Some(local) = app.chats().iter().find(|chat| chat.id == fetched.id) {
                            let newer = local.last_timestamp > fetched.last_timestamp
                                || (local.last_timestamp == fetched.last_timestamp
                                    && local.last_message_id > fetched.last_message_id);
                            if newer {
                                fetched.last_message.clone_from(&local.last_message);
                                fetched.last_message_id = local.last_message_id;
                                fetched.last_timestamp = local.last_timestamp;
                                fetched.unread_count = local.unread_count;
                            } else if reads.contains(&local.id)
                                && local.last_message_id.is_some()
                                && local.last_message_id == fetched.last_message_id
                            {
                                fetched.unread_count = fetched.unread_count.min(local.unread_count);
                            }
                        }
                    }
                    chats.sort_by(|a, b| {
                        if sorts_before(a, b) {
                            std::cmp::Ordering::Less
                        } else if sorts_before(b, a) {
                            std::cmp::Ordering::Greater
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    });
                    state
                        .chat_list_refresh_missing
                        .retain(|id| !chats.iter().any(|chat| chat.id == *id));
                    for message in &arrivals {
                        if !chats.iter().any(|chat| chat.id == message.chat_id) {
                            state.chat_list_refresh_missing.insert(message.chat_id);
                        }
                    }
                    let mut refreshed = ChatList::with_chats(chats);
                    for message in arrivals {
                        let last_id = refreshed
                            .chats
                            .iter()
                            .find(|chat| chat.id == message.chat_id)
                            .and_then(|chat| chat.last_message_id);
                        if last_id.is_none_or(|last_id| message.id > last_id) {
                            let _ = refreshed.apply_update(UpdateEvent::NewMessage(message));
                        }
                    }
                    let mut chats = refreshed.chats;
                    app.apply_local_names(&mut chats);
                    app.record_read_positions(&chats);
                    let archived = app
                        .archived_chats()
                        .iter()
                        .filter(|archived| !chats.iter().any(|chat| chat.id == archived.id))
                        .cloned()
                        .collect();
                    app.set_archived_chats(archived);
                    app.refresh_chats(chats);
                }
                Err(error) => tracing::warn!(%error, "the chat list could not be refreshed"),
            }
        }

        Event::FeedRetrying(retry) => {
            // The feed reads past the failure, so what it failed to deliver
            // may be gone: no cached run is known current behind it.
            state.cached.messages.feed_interrupted();
            apply_feed_retrying(app, &retry);
        }

        Event::FeedEnded => apply_feed_ended(app, state),
        Event::FeedStarted(cancel) => state.feed_cancel = Some(cancel),

        Event::ReadMarked {
            generation,
            chat_id,
            max_id,
        } => {
            if generation == state.outbox_generation {
                state.read_acked = Some((chat_id, max_id));
                state.note_refresh_read(chat_id);
                app.mark_chat_read(chat_id);
            }
        }

        Event::BulkReadFinished { done, failed } => app.flash(bulk_read_sentence(done, failed)),

        Event::LoggedOut { result } => apply_logged_out_and_reconnect(app, state, result),

        Event::Update(event) => {
            // An update is the feed working, so it earns the next automatic
            // reconnect: without this, a reconnect that re-subscribes to a feed
            // that immediately ends again would rebuild the client for ever.
            if state
                .auto_reconnect_at
                .is_none_or(|at| at.elapsed() >= RECONNECT_STABLE_FOR)
            {
                state.auto_reconnect_used = false;
            }
            // And the connection holds: a working feed is a connected one.
            app.set_connection(ConnectionState::Connected);
            state.remember_update(&event);
            if let UpdateEvent::InboxRead { chat_id, .. } = &event {
                state.note_refresh_read(*chat_id);
            }
            if state.read_receipts() == ReadReceiptMode::OnOpen
                && let UpdateEvent::NewMessage(message) = &event
                && message.chat_id == app.conversation.conversation.window.chat_id
            {
                state.read_owed.clear();
                state.read_owed.insert(message.chat_id);
            }
            let refresh_chat_list = chat_list_needs_refresh(app, state, &event);
            // Whether it moved anything is not acted on: the loop redraws on
            // every pass, so the report has no decision to feed here.
            let _ = app.apply_update(&event);
            if refresh_chat_list && let UpdateEvent::NewMessage(message) = &event {
                request_chat_list_refresh(state, message);
            }
            if let UpdateEvent::NewMessage(message) = &event
                && let Some(notice) = notice_for(app, state, message)
                && let Some(notifier) = &state.notify
            {
                notifier.notify(notice);
            }
        }

        Event::Searched {
            chat_id,
            query,
            result,
        } => apply_searched(app, chat_id, &query, result),

        Event::GlobalSearched {
            spec,
            result,
            append,
        } => apply_global_searched(app, state, &spec, result, append),

        Event::UserResolved { query, user } => apply_user_resolved(app, &query, user),
        Event::UsersListed { query, users } => apply_users_listed(app, &query, users),
        Event::UserLookupFailed { query, reason } => apply_user_lookup_failed(app, &query, reason),
        Event::AlbumSent {
            generation,
            chat_id,
            temp_id,
            messages,
        } => {
            if generation != state.outbox_generation {
                return;
            }
            state.owe_read_after_send(generation, chat_id);
            let mut messages = messages.into_iter();
            if let Some(first) = messages.next() {
                state.remember_sent(&first);
                apply_sent(app, state, chat_id, temp_id, Ok(first));
                for message in messages {
                    state.remember_sent(&message);
                    let _ = app.apply_update(&UpdateEvent::NewMessage(message));
                }
            } else {
                // A successful RPC with no echoes must never invite a duplicate send.
                state.pending_uploads.remove(&temp_id);
                app.end_send(temp_id);
                app.conversation.downloads.forget(chat_id, temp_id);
                if app.conversation.conversation.window.chat_id == chat_id {
                    app.dismiss_failed(temp_id);
                    app.flash("Sent. Reopen the chat to refresh messages.");
                }
            }
        }
        Event::Sent {
            generation,
            chat_id,
            temp_id,
            result,
        } => {
            if generation != state.outbox_generation {
                return;
            }
            // Cached whether or not the reader is still in the conversation:
            // the screen drops an answer it has left, the cache does not.
            if let Ok(message) = &result {
                state.owe_read_after_send(generation, chat_id);
                state.remember_sent(message);
            }
            apply_sent(app, state, chat_id, temp_id, result);
        }

        Event::UploadProgress {
            generation,
            chat_id,
            temp_id,
            sent,
            total,
        } => {
            if generation == state.outbox_generation
                && app.conversation.conversation.window.chat_id == chat_id
            {
                if !app.conversation.downloads.is_in_flight(chat_id, temp_id) {
                    app.conversation.downloads.start(chat_id, temp_id);
                }
                app.conversation.downloads.progress(
                    chat_id,
                    temp_id,
                    usize::try_from(sent).unwrap_or(usize::MAX),
                    Some(usize::try_from(total).unwrap_or(usize::MAX)),
                );
            }
        }

        Event::MediaExported {
            chat_id,
            message_id,
            kind,
            typed,
            result,
        } => apply_media_exported(app, state, chat_id, message_id, kind, &typed, result),

        Event::Edited {
            chat_id,
            message_id,
            result,
        } => apply_edited(app, chat_id, message_id, result),

        Event::Reacted {
            chat_id,
            message_id,
            result,
        } => apply_reacted(app, chat_id, message_id, result),

        Event::Pinned {
            chat_id,
            message_id,
            pin,
            result,
        } => apply_pinned(app, chat_id, message_id, pin, result),

        Event::Translated {
            chat_id,
            message_id,
            result,
        } => apply_translated(app, chat_id, message_id, result),

        Event::PinToggled {
            chat_id,
            pinned,
            result,
        } => apply_pin_toggled(app, chat_id, pinned, result),

        Event::MuteSet {
            chat_id,
            muted,
            result,
        } => apply_mute_set(app, chat_id, muted, result),

        Event::UnreadMarked {
            chat_id,
            unread,
            result,
        } => {
            if !unread && result.is_ok() {
                state.note_refresh_read(chat_id);
            }
            apply_unread_mark(app, chat_id, unread, result);
        }

        Event::Archived {
            chat_id,
            archived,
            result,
        } => match result {
            Ok(()) => {
                if let Some(name) = app.set_archived(chat_id, archived) {
                    app.flash(format!(
                        "{}{name}",
                        if archived { "archived " } else { "unarchived " }
                    ));
                }
            }
            Err(error) => app.flash(format!("archive: {}", failure_reason(&error))),
        },

        Event::Blocked {
            peer_id,
            name,
            blocked,
            result,
        } => match result {
            Ok(()) => {
                app.set_blocked(peer_id, blocked);
                app.flash(format!(
                    "{}{name}",
                    if blocked { "blocked " } else { "unblocked " },
                ));
            }
            Err(error) => app.flash(format!("block: {}", failure_reason(&error))),
        },

        // A successful save is silent: the title is already changed on screen.
        Event::LocalNameSaved { result } => {
            if let Err(reason) = result {
                app.flash(rename_not_saved(&reason));
            }
        }

        Event::HistoryWriteFailed { pages, tag } => {
            if tag.tags_the_same_account_as(&state.cached.tag) {
                state.cached.pending_pages.extend(pages);
                state.cached.dirty = true;
                tracing::warn!("a history write failed; its queued pages are kept for a retry");
            } else {
                tracing::warn!("a history write failure from another account's write is refused");
            }
        }

        Event::ConversationDeleted {
            chat_id,
            name,
            both,
            result,
        } => match result {
            Ok(()) => {
                app.remove_conversation(chat_id);
                state.cached.messages.remove(chat_id);
                state.cached.dirty = true;
                state.forget_playback(|chat, _| chat == chat_id);
                if let Some(cache) = state.media_cache.as_ref()
                    && let Ok(mut cache) = cache.lock()
                {
                    cache.remove_chat(chat_id);
                }
                app.flash(format!(
                    "deleted {name}{}",
                    if both { " for both sides" } else { "" }
                ));
            }
            Err(error) => app.flash(format!("delete chat: {}", failure_reason(&error))),
        },

        Event::Reported {
            name,
            reason,
            result,
        } => match result {
            Ok(()) => app.flash(format!("reported {name} as {}", reason.label())),
            Err(error) => app.flash(format!("report: {}", failure_reason(&error))),
        },

        Event::Deleted {
            chat_id,
            message_ids,
            result,
        } => {
            // Before the answer: a failed batch may have removed some of them.
            state.forget_media_messages(&message_ids);
            apply_deleted(app, chat_id, &message_ids, result);
        }

        Event::Forwarded {
            generation,
            chat_id,
            dest_chat_id,
            requested,
            result,
        } => {
            if let Ok(1..)
            | Err(ProtoError::Framework(FrameworkError::PartialForward {
                forwarded: 1..,
                ..
            })) = &result
            {
                state.owe_read_after_send(generation, dest_chat_id);
            }
            apply_forwarded(app, chat_id, dest_chat_id, requested, result);
        }

        Event::History {
            direction,
            anchor,
            cursor,
            generation,
            result,
        } => apply_history(app, state, direction, anchor, cursor, generation, result),

        Event::ArchivedPage { key, result } => finish_archived_page(app, state, key, result),

        Event::Jumped {
            jump,
            cursor,
            generation,
            result,
        } => apply_jumped(app, state, jump, cursor, generation, result),

        Event::StickerSettled {
            chat_id,
            message_id,
            fetched,
        } => apply_sticker_settled(app, chat_id, message_id, fetched),

        Event::MediaSaved { .. }
        | Event::MediaFailed { .. }
        | Event::MediaCancelled { .. }
        | Event::MediaProgress { .. } => apply_media(app, state, event),
    }
}

fn apply_sticker_settled(
    app: &mut App,
    chat_id: i64,
    message_id: i64,
    fetched: Result<Vec<u8>, String>,
) {
    // A reader who has moved to another chat has had the cache cleared, the
    // in-flight mark with it. The picture belongs to the chat on show, so this
    // one is dropped rather than cached under a message id it does not match.
    if app.current_chat_id() != chat_id {
        return;
    }
    tui::sticker::resolve_fetch(&mut app.conversation.stickers, chat_id, message_id, fetched);
}

/// A media download in flight, as the loop keeps it: the message, and the flag
/// its cancel sets. The flag is the only thing the loop and the transfer share.
struct MediaCancel {
    chat_id: i64,
    message_id: i64,
    flag: Arc<AtomicBool>,
}

/// The voice note the player holds.
struct Playing {
    chat_id: i64,
    message_id: i64,
    /// Pinned in the media cache until playback stops.
    path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UploadSource {
    Files {
        paths: Vec<PathBuf>,
        kind: MediaKind,
        caption: String,
    },
    Voice {
        bytes: Arc<[u8]>,
        duration: i32,
    },
}

impl UploadSource {
    fn file(path: PathBuf, kind: MediaKind) -> Self {
        Self::Files {
            paths: vec![path],
            kind,
            caption: String::new(),
        }
    }
}

struct PendingAttachment {
    source: UploadSource,
    cancel: Arc<AtomicBool>,
}

/// What one media download needs to run: the kind its file is stored under, the
/// Telegram media id it is also stored under when the message carries one, the
/// flag that stops it, and the cache it is looked up in and stored into.
struct MediaJob {
    kind: MediaKind,
    media_id: Option<i64>,
    cancel: Arc<AtomicBool>,
    cache: Arc<Mutex<MediaCache>>,
}

/// The status sentence for an open whose message is not on the screen, so its
/// kind, and so its file name, is not known.
const MEDIA_NOT_LOADED: &str = "that message's media is not loaded; nothing was downloaded";

/// What the status row says when translating is refused for want of Premium.
///
/// The design's own sentence, and a whole answer rather than a reason: the gate
/// is not a failure the reader can retry, so it is told what the feature is and
/// that nothing happened — not a `translate:` reason it could act on. Kept here
/// so the wording and the check that chooses it cannot drift apart.
const PREMIUM_TRANSLATION_SENTENCE: &str =
    "Translation is a premium feature: this message was not translated.";

/// The kind of the media on `message_id` in `chat_id`, when the conversation on
/// show holds that message with media.
///
/// `None` for a message that is not on show or carries nothing: the file's name
/// needs the kind, and a message the reader can no longer see is refused rather
/// than fetched without one.
fn open_media_kind(view: &ConversationView, chat_id: i64, message_id: i64) -> Option<MediaKind> {
    view.message(message_id)
        .filter(|message| message.chat_id == chat_id)
        .and_then(|message| message.media)
}

/// Marks a media download as begun and says so on the status line.
///
/// The sentence goes through [`App::set_status`], which carries no deadline: a
/// flash still on its own deadline when the reader pressed `o` would otherwise
/// expire and clear it while the transfer is still running.
fn begin_media_download(app: &mut App, chat_id: i64, message_id: i64) {
    app.set_status("downloading media…");
    app.conversation.downloads.start(chat_id, message_id);
}

/// The Telegram media id of the media on `message_id` in `chat_id`, when the
/// conversation on show holds that message and it carries one.
fn open_media_id(view: &ConversationView, chat_id: i64, message_id: i64) -> Option<i64> {
    view.message(message_id)
        .filter(|message| message.chat_id == chat_id)
        .and_then(|message| message.media_id)
}

/// The status sentence for a download that wrote no file.
///
/// Every failure the download can report gets a sentence, so none is silent.
fn media_failure(error: &ProtoError) -> String {
    match error {
        ProtoError::Framework(FrameworkError::MediaUnavailable { .. }) => {
            "this message carries no media televim can fetch; nothing was saved".to_owned()
        }
        ProtoError::MessageIdOutOfRange { .. } => {
            "that message id is outside telegram's range; nothing was saved".to_owned()
        }
        other => format!("media download failed: {other}; nothing was saved"),
    }
}

/// The headroom a streamed download keeps beyond its declared size, so a
/// download does not fill the disk to its very last byte.
const MEDIA_FREE_SPACE_MARGIN: u64 = 16 * 1024 * 1024;

/// Why a streamed download was refused before its bytes were stored.
enum StreamRefusal {
    /// The media is larger than the cache's byte cap.
    OverCap { size: u64, cap: u64 },

    /// The cache's filesystem does not have room for the media plus the margin.
    NoSpace { needed: u64, available: u64 },
}

impl StreamRefusal {
    /// The status sentence the refusal becomes. It says nothing was saved.
    fn sentence(&self) -> String {
        match self {
            Self::OverCap { size, cap } => format!(
                "media is {size} bytes, over the {cap} byte media cache cap; nothing was saved"
            ),
            Self::NoSpace { needed, available } => format!(
                "not enough disk space for the media ({needed} bytes needed, {available} \
                 available); nothing was saved"
            ),
        }
    }
}

/// The refusal to report before a download starts, if any.
///
/// `total` is the size Telegram declared, when it declared one: media over the
/// byte cap, or media the cache's filesystem has no room for once the margin is
/// kept back, is refused before its bytes are stored. Free of the filesystem, so
/// the decision is tested without one.
fn stream_refusal(cap: u64, total: Option<u64>, available: Option<u64>) -> Option<StreamRefusal> {
    let size = total?;
    if size > cap {
        return Some(StreamRefusal::OverCap { size, cap });
    }
    let available = available?;
    let needed = size.saturating_add(MEDIA_FREE_SPACE_MARGIN);
    (available < needed).then_some(StreamRefusal::NoSpace { needed, available })
}

/// A streamed download's bytes, as they were written to its temp file.
struct StreamedMedia {
    hash: String,
    crc: u32,
    size: u64,
}

/// Writes the chunks arriving on `chunks` to `temp`, hashing as it goes, and
/// returns the content hash, checksum and size.
///
/// The temp file is owner-only from the first byte, like every cached file, and
/// the sha256 that names the blob and the CRC32 that verifies it are computed in
/// the one pass over the bytes.
fn write_streamed(temp: &Path, chunks: Receiver<Vec<u8>>) -> std::io::Result<StreamedMedia> {
    let mut file = write_temp(temp)?;
    let mut hasher = ContentHasher::new();

    for chunk in chunks {
        file.write_all(&chunk)?;
        hasher.update(&chunk);
    }
    file.flush()?;

    let (hash, crc, size) = hasher.finish();
    Ok(StreamedMedia { hash, crc, size })
}

/// Creates `temp` owner-only, mirroring the atomic-write helper's discipline:
/// the file is restricted as it is made, before a byte is in it.
#[cfg(unix)]
fn write_temp(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn write_temp(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

/// Reports one chunk's progress on the loop's channel, and answers whether to
/// keep going: `false` once the reader has cancelled, which stops the transfer
/// before the next chunk.
///
/// The send is unbounded, so the chunk loop never waits on the loop draining
/// events; progress is one event per chunk, which bounds how many there are.
fn report_progress(
    tx: &UnboundedSender<AppEvent>,
    chat_id: i64,
    message_id: i64,
    cancel: &AtomicBool,
    downloaded: usize,
    total: Option<usize>,
) -> bool {
    if cancel.load(Ordering::Relaxed) {
        return false;
    }

    let _ = tx.send(AppEvent::Net(Event::MediaProgress {
        chat_id,
        message_id,
        downloaded,
        total,
    }));

    true
}

/// The event for a download the sink stopped before it was stored — a refusal, a
/// cancel, or a write failure — and the temp file it leaves is removed.
fn settle_interrupted(
    refusal: &Mutex<Option<StreamRefusal>>,
    cancel: &AtomicBool,
    temp: &Path,
    chat_id: i64,
    message_id: i64,
) -> Event {
    let _ = fs::remove_file(temp);

    if let Some(refusal) = refusal
        .lock()
        .expect("the refusal lock is not poisoned")
        .take()
    {
        return Event::MediaFailed {
            chat_id,
            message_id,
            reason: refusal.sentence(),
        };
    }

    if cancel.load(Ordering::Relaxed) {
        return Event::MediaCancelled {
            chat_id,
            message_id,
        };
    }

    Event::MediaFailed {
        chat_id,
        message_id,
        reason: "the media download was interrupted; nothing was saved".to_owned(),
    }
}

/// The sink a media download feeds: checks the declared size and the free space
/// once, before the first chunk is stored, hands each chunk to `chunks` for the
/// writer, reports progress, and stops on a cancel or a refusal.
///
/// `chunks` is a channel to the blocking writer, so the transfer never waits on
/// the disk. A refusal — over the byte cap, or no room for the declared size —
/// is recorded in `refusal` and reported by the caller; a closed channel means
/// the writer died and stops the transfer too.
#[allow(clippy::too_many_arguments)]
fn media_sink(
    dir: &Path,
    cap: u64,
    chunks: Sender<Vec<u8>>,
    refusal: Arc<Mutex<Option<StreamRefusal>>>,
    cancel: Arc<AtomicBool>,
    tx: UnboundedSender<AppEvent>,
    chat_id: i64,
    message_id: i64,
) -> impl FnMut(&[u8], usize, Option<usize>) -> bool {
    let dir = dir.to_path_buf();
    let mut checked = false;
    move |chunk: &[u8], downloaded: usize, total: Option<usize>| {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }

        // The declared size, when Telegram gave one, is checked once, before the
        // first chunk is stored.
        if !checked {
            checked = true;
            let available = fs4::available_space(&dir).ok();
            let declared = total.and_then(|total| u64::try_from(total).ok());
            if let Some(value) = stream_refusal(cap, declared, available) {
                *refusal.lock().expect("the refusal lock is not poisoned") = Some(value);
                return false;
            }
        }

        // A size Telegram did not declare is only caught here, as it grows.
        let downloaded_u64 = u64::try_from(downloaded).unwrap_or(u64::MAX);
        if downloaded_u64 > cap {
            *refusal.lock().expect("the refusal lock is not poisoned") =
                Some(StreamRefusal::OverCap {
                    size: downloaded_u64,
                    cap,
                });
            return false;
        }

        if chunks.send(chunk.to_vec()).is_err() {
            return false;
        }

        report_progress(&tx, chat_id, message_id, &cancel, downloaded, total)
    }
}

/// Downloads the media on a message into the cache, or serves it from there.
///
/// A message already cached is answered from disk with no request on the wire.
/// A miss streams the download to a temp file in the cache directory — hashing
/// as it lands and writing off the loop, on a blocking thread — then renames it
/// into its content-named place and commits it. A cancelled or failed download
/// leaves no temp file.
///
/// Its embedded thumbnail is persisted first, and looked up before it is read,
/// so a second open serves both from disk.
async fn save_media(
    client: &ProtoClient,
    tx: &UnboundedSender<AppEvent>,
    chat_id: i64,
    message_id: i64,
    media: Option<MediaJob>,
) -> Event {
    // A message with no kind resolved is refused here, so the refusal reaches the
    // status line the same way a failed fetch does: as an event.
    let Some(job) = media else {
        return Event::MediaFailed {
            chat_id,
            message_id,
            reason: MEDIA_NOT_LOADED.to_owned(),
        };
    };

    // The embedded thumbnail is persisted first, and only when it is not cached
    // already: a second open never asks for it again. It is the media's own
    // preview, so it is captured independently of the file itself, which may
    // already be cached.
    cache_embedded_thumbnail(client, &job.cache, chat_id, message_id).await;

    if let Some(event) = cached_media(&job.cache, chat_id, message_id, job.media_id, job.kind) {
        return event;
    }

    // The cache's directory and quota, read under the lock and released at once.
    let (dir, cap, temp) = {
        let cache = job
            .cache
            .lock()
            .expect("the media cache lock is not poisoned");
        (
            cache.dir().to_path_buf(),
            cache.max_bytes(),
            cache.download_temp_path(),
        )
    };
    // A copy for the cleanup paths: the original is moved into the writer.
    let temp_cleanup = temp.clone();

    // The chunks are written on a blocking thread so the download loop never
    // waits on the disk: the sink only hands each chunk over and reports
    // progress. Dropping the sender is what ends the writer.
    let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let writer = tokio::task::spawn_blocking(move || write_streamed(&temp, chunk_rx));

    let refusal = Arc::new(Mutex::new(None::<StreamRefusal>));
    let sink = media_sink(
        &dir,
        cap,
        chunk_tx,
        Arc::clone(&refusal),
        Arc::clone(&job.cancel),
        tx.clone(),
        chat_id,
        message_id,
    );

    let download = client.download_media_to(chat_id, message_id, sink).await;
    let written = writer.await;

    match (download, written) {
        (Ok(()), Ok(Ok(streamed))) => {
            keep_streamed(
                Arc::clone(&job.cache),
                chat_id,
                message_id,
                job.media_id,
                job.kind,
                temp_cleanup,
                streamed,
            )
            .await
        }
        // A writer failure reaches the sink as a closed channel, so it is
        // inspected here rather than trusted to the download's outcome.
        (_, Ok(Err(error))) => {
            let _ = fs::remove_file(&temp_cleanup);
            Event::MediaFailed {
                chat_id,
                message_id,
                reason: format!("could not write the media: {error}; nothing was saved"),
            }
        }
        (_, Err(_join)) => {
            let _ = fs::remove_file(&temp_cleanup);
            Event::MediaFailed {
                chat_id,
                message_id,
                reason: "could not write the media; nothing was saved".to_owned(),
            }
        }
        (Err(ProtoError::Framework(FrameworkError::DownloadAborted { .. })), Ok(Ok(_))) => {
            settle_interrupted(&refusal, &job.cancel, &temp_cleanup, chat_id, message_id)
        }
        (Err(error), Ok(Ok(_))) => {
            let _ = fs::remove_file(&temp_cleanup);
            Event::MediaFailed {
                chat_id,
                message_id,
                reason: media_failure(&error),
            }
        }
    }
}

/// Persists a message's embedded thumbnail, unless it is cached already.
///
/// The thumbnail rides on the message, so reading it is no download — but it is
/// still re-read off the message, so a second open would ask for it again. The
/// cache is consulted first and the read is skipped when it hits, which is the
/// whole point of storing it. A failure to read it is logged and ignored: the
/// file's own download is not made to fail over its preview.
async fn cache_embedded_thumbnail(
    client: &ProtoClient,
    cache: &Mutex<MediaCache>,
    chat_id: i64,
    message_id: i64,
) {
    if thumbnail_is_cached(cache, chat_id, message_id) {
        return;
    }

    match client.embedded_thumbnail(chat_id, message_id).await {
        Ok(Some(bytes)) => {
            MediaCache::store_thumbnail(cache, chat_id, message_id, &bytes);
        }
        Ok(None) => tracing::debug!(
            chat_id,
            message_id,
            "the message carries no embedded thumbnail"
        ),
        Err(error) => tracing::debug!(
            %error,
            chat_id,
            message_id,
            "a message's embedded thumbnail could not be read"
        ),
    }
}

/// Whether a message's thumbnail is already cached, so it is not read again.
///
/// The gate [`cache_embedded_thumbnail`] checks before it asks the client at
/// all: a hit means the thumbnail is served from disk and no read happens.
fn thumbnail_is_cached(cache: &Mutex<MediaCache>, chat_id: i64, message_id: i64) -> bool {
    cache
        .lock()
        .expect("the media cache lock is not poisoned")
        .lookup_thumbnail(chat_id, message_id)
        .is_some()
}

fn copy_exported_media(source: &Path, destination: &Path) -> Result<(), String> {
    fs::copy(source, destination)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn expand_tilde(path: &Path) -> PathBuf {
    expand_tilde_with_home(path, dirs::home_dir().as_deref())
}

fn expand_tilde_with_home(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(typed) = path.to_str() else {
        return path.to_path_buf();
    };
    if typed == "~" {
        return home.map_or_else(|| path.to_path_buf(), Path::to_path_buf);
    }
    if let Some(suffix) = typed.strip_prefix("~/") {
        return home.map_or_else(|| path.to_path_buf(), |home| home.join(suffix));
    }
    path.to_path_buf()
}

/// The answer for a message already in the cache, if it is.
///
/// The media id is asked first, when the message carries one: a copy forwarded
/// from another chat is cached under the id, not under this message. Only then
/// the message's own key, which is all a message without an id has.
fn cached_media(
    cache: &Mutex<MediaCache>,
    chat_id: i64,
    message_id: i64,
    media_id: Option<i64>,
    kind: MediaKind,
) -> Option<Event> {
    let path = {
        let mut cache = cache.lock().expect("the media cache lock is not poisoned");
        media_id
            .and_then(|id| cache.lookup_media(id))
            .or_else(|| cache.lookup(chat_id, message_id))?
    };
    Some(Event::MediaSaved {
        chat_id,
        message_id,
        path,
        kind,
    })
}

/// Downloads media through the normal cache path, then copies it to the reader's
/// destination off the loop thread.
async fn export_media(
    client: &ProtoClient,
    tx: &UnboundedSender<AppEvent>,
    chat_id: i64,
    message_id: i64,
    path: PathBuf,
    typed: &str,
    media: Option<MediaJob>,
) -> Event {
    match save_media(client, tx, chat_id, message_id, media).await {
        Event::MediaSaved {
            kind, path: source, ..
        } => {
            let destination = expand_tilde(&path);
            let result =
                tokio::task::spawn_blocking(move || copy_exported_media(&source, &destination))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
            Event::MediaExported {
                chat_id,
                message_id,
                kind,
                typed: typed.to_owned(),
                result,
            }
        }
        event => event,
    }
}

/// Stores a finished stream in the cache, and answers with the file it is in.
///
/// The file is named for the message it was downloaded for, and for its media id
/// when it has one, so a later copy in another chat finds it.
///
/// The commit — the rename into the blob, the stale-temp removal and the pointer
/// index rewrite — runs on a blocking thread, so the current-thread runtime that
/// carries the key handling never waits on the disk. The cache is shared by
/// `Arc`, and `store_from_path` still locks it per phase.
async fn keep_streamed(
    cache: Arc<Mutex<MediaCache>>,
    chat_id: i64,
    message_id: i64,
    media_id: Option<i64>,
    kind: MediaKind,
    temp: PathBuf,
    streamed: StreamedMedia,
) -> Event {
    let mut keys = vec![Key::Message(chat_id, message_id)];
    keys.extend(media_id.map(Key::Media));
    let committed = tokio::task::spawn_blocking(move || {
        MediaCache::store_from_path(
            &cache,
            &keys,
            kind,
            &temp,
            &streamed.hash,
            streamed.crc,
            streamed.size,
        )
    })
    .await;
    // A commit that panicked is a commit that stored nothing.
    let stored = committed.unwrap_or(None);
    match stored {
        Some(path) => Event::MediaSaved {
            chat_id,
            message_id,
            path,
            kind,
        },
        None => Event::MediaFailed {
            chat_id,
            message_id,
            reason: "could not cache the media; nothing was saved".to_owned(),
        },
    }
}

/// Stores a finished whole-buffer download in the cache, for the tests: the
/// production path streams and uses [`keep_streamed`].
#[cfg(test)]
fn keep_download(
    cache: &Mutex<MediaCache>,
    chat_id: i64,
    message_id: i64,
    media_id: Option<i64>,
    kind: MediaKind,
    bytes: &[u8],
) -> Event {
    let mut keys = vec![Key::Message(chat_id, message_id)];
    keys.extend(media_id.map(Key::Media));
    match MediaCache::store_shared(cache, &keys, kind, bytes) {
        Some(path) => Event::MediaSaved {
            chat_id,
            message_id,
            path,
            kind,
        },
        None => Event::MediaFailed {
            chat_id,
            message_id,
            reason: "could not cache the media; nothing was saved".to_owned(),
        },
    }
}

fn apply_media_exported(
    app: &mut App,
    state: &mut State,
    chat_id: i64,
    message_id: i64,
    kind: MediaKind,
    typed: &str,
    result: Result<(), String>,
) {
    state
        .media_cancel
        .retain(|cancel| cancel.chat_id != chat_id || cancel.message_id != message_id);
    app.conversation.downloads.forget(chat_id, message_id);
    match result {
        Ok(()) => {
            let noun = kind.label().trim_start_matches('[').trim_end_matches(']');
            app.flash(format!("saved {noun} to {typed}"));
        }
        Err(reason) => app.flash(format!("save: could not write {typed} — {reason}")),
    }
}

/// Forgets that a download was to start playback, once it has settled.
fn forget_play_pending(state: &mut State, chat_id: i64, message_id: i64) {
    state
        .play_downloads
        .retain(|key| *key != (chat_id, message_id));
    if state.play_pending == Some((chat_id, message_id)) {
        state.play_pending = None;
    }
}

/// Brings the screen's playback record in line with what the player reports.
///
/// Writes only when the record differs, so a held note costs nothing per pass.
fn apply_playback(app: &mut App, report: Option<(i64, Playback)>) {
    let record = &mut app.conversation.playback;
    let Some((message_id, report)) = report else {
        if record.current().is_some() {
            record.clear();
        }
        return;
    };
    let now = NowPlaying {
        message_id,
        position: report.position,
        total: report.total,
        paused: report.paused,
    };
    if record.current() != Some(&now) {
        record.set(now);
    }
}

/// Settles a media download: a saved file is queued for the viewer and said on
/// the status line, and a failed one is said there and queues nothing.
fn apply_media(app: &mut App, state: &mut State, event: Event) {
    // Every settled download leaves the in-flight list, so a cancel that arrives
    // after it has finished finds no flag and does nothing.
    if let Event::MediaSaved {
        chat_id,
        message_id,
        ..
    }
    | Event::MediaFailed {
        chat_id,
        message_id,
        ..
    }
    | Event::MediaCancelled {
        chat_id,
        message_id,
    } = &event
    {
        let (chat_id, message_id) = (*chat_id, *message_id);
        state
            .media_cancel
            .retain(|cancel| cancel.chat_id != chat_id || cancel.message_id != message_id);
    }

    match event {
        // Progress is for the conversation view to draw; nothing settles on it.
        Event::MediaProgress {
            chat_id,
            message_id,
            downloaded,
            total,
        } => {
            app.conversation
                .downloads
                .progress(chat_id, message_id, downloaded, total);
            tracing::trace!(chat_id, message_id, downloaded, ?total, "media progress");
        }
        Event::MediaCancelled {
            chat_id,
            message_id,
        } => {
            app.conversation.downloads.forget(chat_id, message_id);
            forget_play_pending(state, chat_id, message_id);
            tracing::debug!(chat_id, message_id, "media download cancelled");
        }
        Event::MediaSaved {
            chat_id,
            message_id,
            path,
            kind,
        } => {
            app.conversation.downloads.forget(chat_id, message_id);
            if state.play_downloads.contains(&(chat_id, message_id)) {
                let wanted = state.play_pending == Some((chat_id, message_id));
                forget_play_pending(state, chat_id, message_id);
                // Only the note last asked for plays, and only if it is still on
                // show; any other file stays cached, and none goes to the viewer.
                if wanted
                    && open_media_kind(&app.conversation.conversation, chat_id, message_id)
                        == Some(MediaKind::Voice)
                {
                    state.start_playback(app, chat_id, message_id, path);
                }
                return;
            }
            tracing::debug!(chat_id, message_id, path = %path.display(), "media saved");
            app.flash(format!("media saved to {}", path.display()));
            state.media.push(path, kind);
        }
        Event::MediaFailed {
            chat_id,
            message_id,
            reason,
        } => {
            tracing::warn!(chat_id, message_id, %reason, "a media download failed");
            forget_play_pending(state, chat_id, message_id);
            app.conversation
                .downloads
                .fail(chat_id, message_id, reason.clone());
            app.flash(reason);
        }
        _ => {}
    }
}

/// Pushes the picker's rows from the index.
///
/// `index` is `None` when there is no index; the card then lists nothing, which
/// is what an install with one account draws anyway. Called at launch and after
/// any `Ready` that names an account — never on a pass, so the index is not read
/// twice for one landing.
pub(crate) fn push_known_accounts(app: &mut App, index: Option<&accounts::AccountsIndex>) {
    let accounts = index.map_or_else(Vec::new, |index| {
        index
            .accounts
            .iter()
            .map(|known| tui::KnownAccount {
                id: known.id,
                label: known
                    .phone
                    .clone()
                    .unwrap_or_else(|| format!("account {}", known.id)),
                active: index.active == Some(known.id),
            })
            .collect()
    });
    app.set_known_accounts(accounts);
}

/// Lands the account a `Ready` names, and says whether it was the switch.
///
/// The slot is the one the index holds for the id that came back, never the id
/// the picker asked for and never an assumed `Id(id)`: a switch to a stored
/// account keeps that account's slot, and only a genuinely new one — no entry
/// in the index — is minted from its own snapshot id. The index write then
/// records the adopted slot, so `active` and `last_used` move with the reader.
fn adopt_arrival(app: &mut App, state: &mut State, account: &domain::account::Account) -> bool {
    let switched = if state.switching.take().is_some() {
        let slot = state
            .accounts_index
            .as_deref()
            .and_then(accounts::AccountsIndex::load)
            .and_then(|index| index.slot_of(account.user_id))
            .unwrap_or(AccountSlot::Id(account.user_id));
        state.adopt_slot(app, slot);
        true
    } else {
        false
    };

    if let Some(index) = &state.accounts_index {
        if let Err(error) =
            accounts::note_signed_in(index, account.user_id, account.phone.as_deref(), state.slot)
        {
            tracing::warn!(%error, "the accounts index could not be written");
        }
        // The picker is one push from the index, after the write that moved
        // `active`. A `Ready` that names an account is the moment its rows
        // change, whether or not this run was switching.
        push_known_accounts(app, accounts::AccountsIndex::load(index).as_ref());
    }
    switched
}

fn apply_ready(
    app: &mut App,
    state: &mut State,
    client: Arc<ProtoClient>,
    chats: Vec<Chat>,
    archived: Vec<Chat>,
    account: Result<domain::account::Account, String>,
    session_store: tui::SessionStore,
) {
    // The index is a launch hint, and a hint is written only once something has
    // named the account — never at open time, because a slot with no session is
    // an unknown account, not a signed-in one (Q7). A signed-out `Ready` names
    // nobody and writes nothing.
    let switched = account
        .as_ref()
        .is_ok_and(|account| adopt_arrival(app, state, account));
    apply_ready_to_screen_with_archive(app, state, chats, archived, account, session_store);
    if switched {
        // The event carried the description the sign-in started with, which is
        // the new slot's only once its id is known.
        if let Some(store) = state.session_store.clone() {
            app.set_session_store(store);
        }
    }
    state.client = Some(client);
    state.bringing_up = false;
    // The client is there, so the sign-in flow's `waiting` flag means what
    // it says: a request a client is carrying.
    app.set_client_available(true);
}

fn apply_logged_out_and_reconnect(app: &mut App, state: &mut State, result: Result<(), String>) {
    apply_logged_out(app, state, result);
    // The signed-out client is gone — and the fresh one below is not up
    // yet, so the screen is client-less until its `Ready` says otherwise.
    app.set_client_available(false);

    // A fresh client, because the one that just signed out cannot be
    // reused — see [`State::cfg`]. Its `Ready` carries
    // `Err(String::new())`, and `apply_ready_to_screen` is what opens
    // the phone field off the back of it.
    if let (Some(cfg), Some(tx)) = (state.cfg_now(), state.tx.clone()) {
        // Counted as in flight from here rather than from the `Ready` it
        // will send, so a `:retry` typed while it is on its way is refused
        // rather than answered with a second client.
        state.bringing_up = true;
        spawn_opening(
            cfg,
            &state.config_path,
            state.opening(),
            state.file_keys(),
            tx,
        );
    }
}

fn apply_jumped(
    app: &mut App,
    state: &mut State,
    jump: Jump,
    mut cursor: HistoryCursor,
    generation: u64,
    result: Result<HistoryPage, ProtoError>,
) {
    // However it ended, the jump is over — unless a later one has taken
    // its place, in which case that one is still on its way and must not
    // be asked for again.
    if state.history.jump == Some(jump) {
        state.history.jump = None;
    }

    // An answer from a client whose feed has since ended may be for another
    // account's conversation with the same peer id, and would be archived under
    // this one. The marker is cleared above first, so a jump still wanted is
    // asked again under the new generation instead of waiting for this answer.
    if generation != state.feed_generation {
        return;
    }

    // A page was fetched for one conversation, and the reader can open
    // another while it is in flight. The window refuses a page that is
    // not its own; the cursor has to be refused here too, or it would
    // start describing a conversation that is no longer on screen.
    if state.history.cursor.map(|open| open.peer_id()) != Some(cursor.peer_id()) {
        return;
    }

    match result {
        Ok(page) => {
            let chat_id = cursor.peer_id();
            let reactions = page.reactions;
            let pinned = page.pinned;

            // Cached whether or not the window takes it: the page is what the
            // wire said about that stretch either way, and the merge decides
            // for itself whether it joins what is cached. Archived whole, as a
            // paging page is, so a page disjoint from the cached run is kept.
            state.remember_archived_page(chat_id, &page.messages, None);
            state.remember_page(chat_id, &page.messages, PageKind::Around);
            // Only a page the window took is worth telling the cursor
            // about: a jump the reader abandoned leaves it describing
            // what is still on screen.
            if app.apply_jump(&page.messages, jump.target_id) {
                cursor.reset_to(&page.messages);
                seed_reactions(app, chat_id, reactions);
                seed_pins(app, chat_id, pinned);
                settle(app, cursor);
                state.history.cursor = Some(cursor);
            }
        }

        // The reader is left where they were, with the reason on the
        // status line — and the wait is over, or the key would be wedged
        // by one bad request. No backoff is set, unlike a paging fetch:
        // this one was asked for by a keystroke rather than by the
        // driver, so nothing is going to ask again on its own, and
        // holding every direction would stall the paging the reader did
        // not interrupt.
        Err(error) => {
            app.clear_jump(jump.target_id);
            app.ui.status = format!("history: {error}");
        }
    }
}

/// Puts a fetched page on screen, or holds every direction for a while.
///
/// A page is for the conversation the cursor names, and the reader can open
/// another one while it is in flight: the window refuses a page that is not its
/// own, and the cursor is refused here too, or it would go on describing a
/// conversation that is no longer on screen.
fn apply_history(
    app: &mut App,
    state: &mut State,
    direction: FetchDirection,
    anchor: Option<i64>,
    mut cursor: HistoryCursor,
    generation: u64,
    result: Result<HistoryPage, ProtoError>,
) {
    // A page asked of a client whose feed has since ended knows nothing of what
    // the reconnect missed. The peer guard below cannot tell it apart when the
    // reader reopened the same conversation, so it goes first, whole.
    if generation != state.feed_generation {
        return;
    }

    if state.history.cursor.map(|open| open.peer_id()) != Some(cursor.peer_id()) {
        if let Ok(page) = &result {
            state.remember_archived_page(cursor.peer_id(), &page.messages, anchor);
        }
        return;
    }

    // Marks are per direction, so a stale page must not clear the current fetch.
    app.end_fetch(direction);

    match result {
        Ok(page) => {
            let rows = page.messages.len();
            let chat_id = cursor.peer_id();
            let reactions = page.reactions;
            let pinned = page.pinned;

            // Archive the page before the bounded window can drain it: an
            // older page may fall out of the cache entirely on this very fold.
            state.remember_archived_page(chat_id, &page.messages, anchor);
            let kind = page_kind(direction, anchor, cursor, rows);
            // A forward page that reached the end confirms the resumed run, so
            // the cached window is no longer waiting for anything.
            let forward_confirmed = matches!(
                kind,
                Some(PageKind::Newer {
                    reached_end: true,
                    ..
                })
            );
            if let Some(kind) = kind {
                state.remember_page(chat_id, &page.messages, kind);
            }
            if direction == FetchDirection::Latest {
                cursor.reset_to(&page.messages);
            }
            apply_page(app, direction, page.messages);
            // After the messages are in the window, not before: the view takes a
            // count only for a message it holds, and a page is where a chat that
            // has just been opened learns that any of them carries one — or is
            // pinned.
            seed_reactions(app, chat_id, reactions);
            seed_pins(app, chat_id, pinned);
            if forward_confirmed {
                app.tail_confirmed();
            }
            // The newest page moved the cursor to the end. A search hit that
            // the cache landed on is put back on: if the page does not hold it,
            // `go_to_search_hit` asks for it as a jump, as it would have had
            // the cache not held it.
            if direction == FetchDirection::Latest
                && let Some(landed) = state.cached_landing.take()
                && landed.peer_id == cursor.peer_id()
            {
                app.go_to_search_hit(landed.target_id);
            }
            settle(app, cursor);
            state.history.cursor = Some(cursor);
            if direction == FetchDirection::Latest
                && let Some(probe) = state.open_probe.as_mut()
                && probe.peer == cursor.peer_id()
            {
                probe.applied = Some((probe.started.elapsed(), rows));
            }
        }

        Err(error) => {
            if direction == FetchDirection::Latest
                && state
                    .open_probe
                    .as_ref()
                    .is_some_and(|probe| probe.peer == cursor.peer_id())
                && let Some(probe) = state.open_probe.take()
            {
                tracing::info!(peer = probe.peer, seeded = probe.seeded, limit = PAGE, ok = false, %error, "conversation open measured");
            }
            app.ui.status = format!("history: {error}");
            state.history.retry_at = Some(Instant::now() + backoff(&error));
            state.history.retry_peer = Some(cursor.peer_id());

            // A first page that failed leaves nothing to count from, so
            // the conversation is opened again once the backoff has
            // passed rather than staying empty for good.
            if direction == FetchDirection::Latest {
                state.history.cursor = None;
            }
        }
    }
}

/// Serves the next older page from the archive when the wire cannot supply it.
///
/// Two cases use this: an offline reader, for whom no wire page is on its way,
/// and a reader whose archive already holds the stretch below the window —
/// asking the wire for it again would waste a round trip and can land a page
/// that leaves a hole against what was already downloaded. The page is the
/// newest [`PAGE`] rows below the window's oldest id, put in front of it in
/// ascending order, exactly where a wire page would go. Only the one recorded
/// range that reaches the window is read; a short page, or a page that starts
/// at that range's low end, settles the direction for an offline reader, who
/// has no wire to fill the gap — an online reader keeps the direction open so
/// the wire can fetch the gap below the range.
fn schedule_archived_older(
    app: &mut App,
    state: &mut State,
    tx: &UnboundedSender<AppEvent>,
) -> bool {
    if !app.wants_older() {
        return state.cached.archive_pending.is_some();
    }
    let Some(anchor) = app.conversation.conversation.window.oldest_id() else {
        return false;
    };
    let Some(file) = state.history_file.clone() else {
        return false;
    };
    let key = ArchiveReadKey {
        direction: FetchDirection::Older,
        peer: app.conversation.conversation.window.chat_id,
        anchor,
        writes: state.cached.writes,
        settled: state
            .cached
            .write
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished),
        generation: state.outbox_generation,
    };
    if state.cached.archive_pending.is_some() {
        return true;
    }
    if state.cached.archive_miss == Some(key) {
        return false;
    }
    state.cached.archive_pending = Some(key);
    let tx = tx.clone();
    tokio::spawn(async move {
        let result =
            tokio::task::spawn_blocking(move || file.page_checked(key.peer, key.anchor, PAGE))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
        let _ = tx.send(AppEvent::Net(Event::ArchivedPage { key, result }));
    });
    true
}

/// Serves the next newer page from the archive when it holds the stretch above
/// the window.
///
/// The resume case this exists for: bring-up anchors the cursor at the newest
/// row the store showed, and the store often holds the run past that row — the
/// window is bounded, so an older page can have trimmed rows the archive still
/// has. Asking the wire for them downloads a page the reader already has; the
/// page is the oldest [`PAGE`] rows above the window's newest id, appended in
/// ascending order, exactly where a wire page would go. Only the one recorded
/// range that reaches the window is read; the tail stays unconfirmed either
/// way, because only the wire can say what came after the stored run.
fn schedule_archived_newer(
    app: &mut App,
    state: &mut State,
    tx: &UnboundedSender<AppEvent>,
) -> bool {
    let Some(anchor) = app.conversation.conversation.window.newest_id() else {
        return false;
    };
    let Some(file) = state.history_file.clone() else {
        return false;
    };
    let key = ArchiveReadKey {
        direction: FetchDirection::Newer,
        peer: app.conversation.conversation.window.chat_id,
        anchor,
        writes: state.cached.writes,
        settled: state
            .cached
            .write
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished),
        generation: state.outbox_generation,
    };
    if state.cached.archive_pending.is_some() {
        return true;
    }
    if state.cached.archive_miss == Some(key) {
        return false;
    }
    state.cached.archive_pending = Some(key);
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            file.page_above_checked(key.peer, key.anchor, PAGE)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result.map_err(|error| error.to_string()));
        let _ = tx.send(AppEvent::Net(Event::ArchivedPage { key, result }));
    });
    true
}

/// Lands a page the archive read, whichever end it extends.
///
/// The key names the direction, so the one validation covers both: the window
/// end the read was anchored to has to be the end still, or the page belongs
/// to a want that has passed. The miss is recorded with the key it failed
/// under, so a pass that reads nothing does not read it again every tick.
fn finish_archived_page(
    app: &mut App,
    state: &mut State,
    key: ArchiveReadKey,
    result: Result<(Vec<Message>, Option<i64>), String>,
) {
    if state.cached.archive_pending != Some(key) {
        return;
    }
    state.cached.archive_pending = None;
    if key.generation != state.outbox_generation
        || app.conversation.conversation.window.chat_id != key.peer
    {
        return;
    }
    let settled = state
        .cached
        .write
        .as_ref()
        .is_none_or(tokio::task::JoinHandle::is_finished);
    // `Latest` is never scheduled, so a key that claims it describes a read
    // that was never asked for.
    let anchored = match key.direction {
        FetchDirection::Older => app.conversation.conversation.window.oldest_id(),
        FetchDirection::Newer => app.conversation.conversation.window.newest_id(),
        FetchDirection::Latest => return,
    };
    if anchored != Some(key.anchor)
        || app.is_fetching(FetchDirection::Latest)
        || state.cached.writes != key.writes
        || settled != key.settled
    {
        return;
    }
    match result {
        Ok((page, range_bound)) => {
            let applied = match key.direction {
                FetchDirection::Older => {
                    apply_archived_older(app, state, page, range_bound, state.client.is_none())
                }
                FetchDirection::Newer => {
                    apply_archived_newer(app, state, page, range_bound, state.client.is_none())
                }
                FetchDirection::Latest => false,
            };
            if !applied {
                state.cached.archive_miss = Some(key);
            }
        }
        Err(error) => {
            tracing::warn!(%error, "a history page could not be read");
            state.cached.archive_miss = Some(key);
        }
    }
}

fn apply_archived_older(
    app: &mut App,
    state: &mut State,
    mut page: Vec<Message>,
    range_lo: Option<i64>,
    offline: bool,
) -> bool {
    let Some(anchor) = app.conversation.conversation.window.oldest_id() else {
        return false;
    };
    page.retain(|message| message.id > 0 && message.id < anchor);
    if page.is_empty() {
        return false;
    }
    let count = page.len();
    let oldest = page.first().map(|message| message.id);
    if let Some(cursor) = state.history.cursor.as_mut()
        && cursor.peer_id() == app.conversation.conversation.window.chat_id
    {
        cursor.note_older(count, oldest, if offline { PAGE } else { count });
    }
    apply_page(app, FetchDirection::Older, page);
    if offline && (count < PAGE || oldest == range_lo) {
        app.exhaust(FetchDirection::Older);
    }
    true
}

/// Appends a page the archive holds above the window, and moves the cursor
/// with it.
///
/// The forward counterpart to [`apply_archived_older`]: the cursor must point
/// above what was appended or the wire downloads the same rows again, and an
/// offline reader settles the direction at the top of the stored range, since
/// no wire page is coming to fill past it.
fn apply_archived_newer(
    app: &mut App,
    state: &mut State,
    mut page: Vec<Message>,
    range_hi: Option<i64>,
    offline: bool,
) -> bool {
    let Some(anchor) = app.conversation.conversation.window.newest_id() else {
        return false;
    };
    page.retain(|message| message.id > 0 && message.id > anchor);
    if page.is_empty() {
        return false;
    }
    let count = page.len();
    let newest = page.last().map(|message| message.id);
    if let Some(cursor) = state.history.cursor.as_mut()
        && cursor.peer_id() == app.conversation.conversation.window.chat_id
    {
        cursor.note_newer(count, newest, if offline { PAGE } else { count });
    }
    apply_page(app, FetchDirection::Newer, page);
    if offline && (count < PAGE || newest == range_hi) {
        app.exhaust(FetchDirection::Newer);
    }
    true
}

#[cfg(test)]
fn serve_archived_older(app: &mut App, state: &mut State, offline: bool) -> bool {
    if !app.wants_older() {
        return false;
    }
    let Some(anchor) = app.conversation.conversation.window.oldest_id() else {
        return false;
    };
    let Some(file) = state.history_file.as_ref() else {
        return false;
    };
    let (page, range_lo) = file.page(app.conversation.conversation.window.chat_id, anchor, PAGE);
    app.begin_fetch(FetchDirection::Older);
    let served = apply_archived_older(app, state, page, range_lo, offline);
    app.end_fetch(FetchDirection::Older);
    served
}

#[cfg(test)]
fn serve_archived_newer(app: &mut App, state: &mut State, offline: bool) -> bool {
    let Some(anchor) = app.conversation.conversation.window.newest_id() else {
        return false;
    };
    let Some(file) = state.history_file.as_ref() else {
        return false;
    };
    let (page, range_hi) =
        file.page_above(app.conversation.conversation.window.chat_id, anchor, PAGE);
    app.begin_fetch(FetchDirection::Newer);
    let served = apply_archived_newer(app, state, page, range_hi, offline);
    app.end_fetch(FetchDirection::Newer);
    served
}

/// What a bring-up that failed says, everywhere it has to be said.
///
/// The panel is told as well as the status line. A status is a flash: it is gone
/// within seconds, and a reader who opens the profile a minute later must still
/// be told why it is empty rather than shown a blank panel they cannot tell from
/// a broken one.
///
/// **This also ends the bring-up**, which is why it takes the state: a bring-up
/// that answered is not in flight, and a `:retry` from the `offline:` screen it
/// just wrote is a retry of nothing.
fn apply_offline(app: &mut App, state: &mut State, reason: &anyhow::Error) {
    let reason = format!("{reason:#}");
    app.set_account(Err(reason.clone()));
    // A persistent sentence, so the flash deadline goes with it: `expire_status`
    // is the clock a flash carries, and a failure must not revert to idle
    // while the reader is still looking at it.
    app.set_status(format!("offline: {reason}"));
    // The spent budget reads as the failed state, beside the sentence.
    app.set_connection(ConnectionState::Offline);
    // No client to carry anything, so an in-flight sign-in is not in flight: the
    // flag would only keep the panel saying "Checking…".
    app.set_client_available(false);
    state.bringing_up = false;
}

/// What the feed's end says to the screen, and what it leaves for the driver.
///
/// The request is recorded rather than carried out here: the driver owns the
/// configuration and the channel a bring-up needs, and it is the only place the
/// single-flight guard can be read.
///
/// The status is written straight rather than through `flash`, because a
/// reconnect is not a thing that passes on its own — it ends in an event, and
/// that event brings its own sentence. The wording is the manual `:retry` path's,
/// so the two cannot disagree about what "reconnecting" looks like.
fn apply_feed_ended(app: &mut App, state: &mut State) {
    state.reconnect_requested = true;
    // Pages still in flight were asked of the client that just ended.
    state.feed_generation += 1;
    // Whatever arrives before the new feed is up is never seen, so no cached
    // run is known current until its next newest page.
    state.cached.messages.feed_interrupted();
    // Persistent rather than a flash, for the same reason as the retry
    // sentence: a pending flash deadline must not take it down.
    app.set_status("reconnecting");
    // The feed dropped and the driver is rebuilding: reconnecting, in words and
    // in state.
    app.set_connection(ConnectionState::Reconnecting);

    // Nothing has a client until the rebuilt one's `Ready`: the flag says so to
    // every surface that would otherwise claim a request can be carried.
    app.set_client_available(false);
}

/// Puts a client that is up on screen: its conversations, its store, and its
/// account.
///
/// **The sign-in flow comes down here.** A sign-in that has just finished
/// leaves the overlay up, and [`App::login_complete`] is the one call that takes
/// it down — before the account, because the account is what the card draws and a
/// card drawn under an overlay is a card nobody sees. At a launch there is no
/// flow open, and the method only settles the focus and the status line: the
/// line itself is then the open conversation's draft, and it is kept.
///
/// **And the one case that opens the flow instead: credentials, no session.**
/// That is `Err("")` — not an account and not a reason — and a reader who lands
/// on an empty chat list is being asked to notice that they are signed out, which
/// `:signin` in a hint row is a poor way of saying. So the same entry point that
/// command uses is called here, and a non-empty reason never reaches it: a
/// session that authorizes with a profile this build could not read is a signed-in
/// account, and answering that with a sign-in form would be wrong twice.
///
/// Both decisions are read *before* `login_complete`, because that call takes any
/// flow down unconditionally — read after, `signin()` is always `None` and the
/// guard against clobbering a flow the reader already started would be a guard
/// against nothing. It is not reachable today (`Ready` is sent once, by bring-up,
/// before the reader can type anything) but a `Ready` that arrived mid-flow would
/// cost the reader a code they had already sent, which is exactly what the guard is
/// for. A `Ready` carrying an account still takes the overlay down as it always
/// has: that is a sign-in that *worked*.
///
/// Everything a `Ready` says *about the screen*, with the client itself left to
/// the caller: a client cannot be built without a runtime, and these effects can
/// be checked without one.
#[cfg(test)]
fn apply_ready_to_screen(
    app: &mut App,
    state: &mut State,
    chats: Vec<Chat>,
    account: Result<domain::account::Account, String>,
    session_store: tui::SessionStore,
) {
    apply_ready_to_screen_with_archive(app, state, chats, Vec::new(), account, session_store);
}

#[allow(clippy::too_many_lines)]
fn apply_ready_to_screen_with_archive(
    app: &mut App,
    state: &mut State,
    mut chats: Vec<Chat>,
    mut archived: Vec<Chat>,
    account: Result<domain::account::Account, String>,
    session_store: tui::SessionStore,
) {
    // The client is up: connected, whatever the screen says underneath it.
    app.set_connection(ConnectionState::Connected);
    // A new client brings a new feed: pages asked of the old one are stale.
    state.start_feed();
    app.end_fetch(FetchDirection::Older);
    app.end_fetch(FetchDirection::Newer);
    let no_session = matches!(&account, Err(reason) if reason.is_empty());
    // A conversation already on screen is the reader's place, and a `Ready` that
    // lands on top of one is the client being brought back up — or a launch the
    // cache drew before the wire answered — so the list is refreshed around that
    // place rather than the reader being moved to the top of it. A launch with
    // nothing open keeps the old landing. Either way the stale network anchors
    // go: the cursor, the in-flight jump and the retry gate all described the
    // list and the feed that are gone, and holding them makes `wanted` fall to a
    // paging direction whose page can never arrive (G5), because the preserved
    // window is not empty.
    // The cache's word that a run is current was a word about the old feed,
    // and this client brings a new one: forgotten for every peer, so each is
    // trusted again only once its next newest page lands — which, for the
    // conversation on show, the reset below asks for at once.
    state.cached.messages.feed_interrupted();
    // **No session is no place to keep.** The cache was read for a session that
    // is gone, and the form about to open takes any number — so it goes the way
    // a sign-out sends it, from memory and from disk, and the landing below
    // closes whatever conversation the cache had open rather than leaving its
    // rows behind the form. Whoever signs in next fetches their own.
    //
    // Except while a second account is being added: the session that is gone is
    // the *new* one that was never there, and the cache named no account of its
    // own any more — but the files it belonged to are the first account's, and a
    // switch deletes nothing of theirs.
    if no_session && !state.is_switching() {
        state.forget_history();
    }
    // **The signed-in account is the cache's tag.** The launch accepted a file
    // on a tag it could not verify; `Ready` is where the account is known. A
    // cache that is another account's goes here, before the list below draws
    // over it, and the open conversation is not kept as the reader's place:
    // it was the other account's.
    let mut other_account = false;
    if let Ok(account) = &account {
        if !state
            .cached
            .tag
            .holds_for(account.user_id, account.phone.as_deref())
            && !state.is_switching()
        {
            state.forget_history();
            other_account = true;
        }
        let live = HistoryTag {
            account_id: Some(account.user_id),
            // The slot's label, so the file says which slot it belongs to the
            // same way drafts and media do. The id stays the tag the check
            // above reads.
            phone: state.cfg.as_ref().and_then(|cfg| state.slot.label(cfg)),
        };
        // A legacy or untagged file is re-tagged by the next write, which
        // this does not ask for: a quiet `Ready` owes the file nothing.
        state.cached.tag = live;
    }
    // Local names are loaded before anything is installed: the fetched titles
    // are the server's, and the reader's own names have to win.
    app.local_names.clear();
    for (peer_id, text) in state.cached.messages.aliases() {
        let server = chats
            .iter()
            .chain(archived.iter())
            .find(|chat| chat.id == *peer_id)
            .map(|chat| chat.title.clone())
            .unwrap_or_default();
        app.local_names.insert(
            *peer_id,
            tui::app::LocalName {
                text: text.clone(),
                server,
            },
        );
    }
    app.apply_local_names(&mut chats);
    app.apply_local_names(&mut archived);

    // The list is the feed's word on what this account's messages the peer has
    // read, which may be a read the feed never delivered. It is folded in
    // before the list lands, so the open view and the record agree on it.
    app.record_read_positions(&chats);
    let conversation_open = app.conversation.conversation.window.chat_id != 0 && !other_account;
    // **The reader's place survives the switch.** The first `Ready` after a
    // detach carries the conversation they were reading, and the first `Ready`
    // that names an account spends it; a switch's signed-out `Ready` names
    // nobody, so it keeps the place for the cancel's return.
    let switching = state.is_switching();
    let carried = state.carried_place.take_if(|_| !switching);
    let mut carried_line: Option<&str> = None;
    let restored = if conversation_open && !no_session {
        (state.history.cursor, state.history.jump) = (None, None);
        (state.history.retry_at, state.history.retry_peer) = (None, None);
        app.conversation.conversation.window.exhausted_older = false;
        // The wire's "nothing newer" is the gone feed's answer: this client
        // brings a new one, whose run may have grown past the stored newest,
        // so the direction is asked about again rather than settled forever.
        app.conversation.conversation.window.exhausted_newer = false;
        // A window drawn from the store is the run to resume: its newest row is
        // the newest stored id. Anchor the fresh cursor there so the next pass
        // asks only for what came after it, never a newest page over rows we
        // already hold. A window the wire filled is not a resume — it stays on
        // the old path, which is what a reconnect over a live window expects.
        if app.window_is_cached() && !app.conversation.conversation.window.is_empty() {
            let windows_messages: Vec<_> = app
                .conversation
                .conversation
                .window
                .iter()
                .cloned()
                .collect();
            let mut cursor = HistoryCursor::new(app.conversation.conversation.window.chat_id);
            cursor.reset_to(&windows_messages);
            state.history.cursor = Some(cursor);
            // The cache's word that a run is current was a word about the old
            // feed, and it does not cross a bring-up either: the window waits
            // for the new feed's confirming page again, so its missing tail is
            // asked for wherever the reader is scrolled.
            app.resume_unconfirmed();
        }
        app.set_archived_chats(archived);
        app.refresh_chats(chats)
    } else if let Some(place) = carried.as_ref().filter(|place| place.chat_id.is_some()) {
        // The list first, so the id is looked up in *this* account's order.
        carried_line = land_switch(app, chats, archived, place);
        true
    } else {
        open_first_chat(app, chats);
        app.set_archived_chats(archived);
        true
    };

    // The `--chat` id, taken once the first list has landed: a known id moves
    // the reader there, before the sign-in flow below is entered, so a
    // signed-out launch lands on the requested chat. An unknown id keeps the
    // launch landing and is named persistently afterwards — unlike `:chat`,
    // which stays silent — because `login_complete` below puts the status
    // line back to its resting sentence and would overwrite it said here.
    let mut unknown_initial_chat: Option<i64> = None;
    if let Some(id) = app.take_initial_chat()
        && !app.select_chat_by_id(id)
    {
        if app.conversation.conversation.window.chat_id == 0 {
            app.select_chat(0);
        }
        unknown_initial_chat = Some(id);
    }

    app.set_session_store(session_store.clone());
    state.session_store = Some(session_store);
    let interrupted = app.signin().is_some();
    if !no_session || !interrupted {
        // `login_complete` empties the line because with a flow up the line is
        // the flow's field, holding a code or a password. With none up and a
        // buffer on it, it is the open conversation's draft — resumed into it
        // at the landing, or typed into a conversation the cache drew before
        // the wire answered — and the reader's words are not the flow's to
        // take. A `:` or `/` prompt mid-answer is still cleared, as it was.
        let draft = (!interrupted && app.input.line.purpose().is_buffer())
            .then(|| std::mem::take(&mut app.input.line));
        // `login_complete` also settles focus onto the conversation. A reader
        // typing a draft into an open conversation has put it in the input
        // line, and a `Ready` is not theirs to move: it goes back there.
        let keep_input =
            draft.is_some() && conversation_open && app.ui.focus == tui::app::Focus::Input;
        app.login_complete();
        if let Some(draft) = draft {
            app.input.line = draft;
        }
        if keep_input {
            app.ui.focus = tui::app::Focus::Input;
        }
    }
    app.set_account(account);
    if no_session && !interrupted {
        app.begin_signin();
    }

    // Said last, because `login_complete` is what puts the status line back to
    // its resting sentence and would otherwise overwrite this.
    if !restored {
        "the open conversation is no longer in the chat list".clone_into(&mut app.ui.status);
    }
    if let Some(id) = unknown_initial_chat {
        app.ui.status = format!("no chat with id {id}");
    }
    // Said last, so it outlives `login_complete`'s resting sentence.
    if let Some(line) = carried_line {
        line.clone_into(&mut app.ui.status);
    }
}

/// Puts the reader back in the conversation they were in before the switch.
///
/// The list is installed first, so an id finds *this* account's position for
/// the peer: the list is ordered by recency, and an index means a different
/// conversation on either side of the switch. The window is opened empty —
/// nothing of the other account's is carried — and the loop's next pass asks
/// for this account's newest page, because no cursor was carried either.
///
/// Answers the line the reader is owed, if any: `newest` when they had scrolled
/// away from the end, because there is no cursor to map and the newest message
/// is where they land; the absent sentence when this account has no such chat,
/// which leaves the highlight on the first row and nothing open.
fn land_switch(
    app: &mut App,
    chats: Vec<Chat>,
    archived: Vec<Chat>,
    place: &CarriedPlace,
) -> Option<&'static str> {
    app.set_chats(chats);
    app.set_archived_chats(archived);
    let id = place.chat_id?;
    if app.select_chat_by_id(id) {
        return (!place.followed).then_some("newest");
    }
    Some("that account has no chat with this person")
}

/// Folds a sign-in answer into the flow, whatever step it came from.
///
/// The two events differ only in which sentence they carry, so they are applied
/// by one function: a code and a password are the same shape of answer, and a
/// third copy of this match would be a third place for the two to disagree.
fn apply_sign_in(app: &mut App, state: &mut State, result: Result<SignIn, ProtoError>) {
    match result {
        Ok(SignIn::Account(account)) => {
            // The account first, then the flow down: `login_complete` is what
            // puts the status line back to its resting sentence, and the flash
            // naming the account is read out of the account state by the reader's
            // own next action — so this order is what lets both be true.
            app.set_account(Ok(account.clone()));
            app.login_complete();
        }

        Ok(SignIn::PasswordRequired(challenge)) => {
            // Read once, and owned from here: the hint borrows from the
            // challenge, and the challenge is kept for the request that spends it.
            let hint = challenge.hint().map(str::to_owned);
            state.login.challenge = Some(challenge);
            let phone = app.session.phone.clone();
            app.login_advanced(
                domain::session::SessionState::AwaitingPassword { phone },
                hint,
            );
        }

        Err(error) => {
            let used =
                password_attempts_used(error.refusal()).unwrap_or_else(|| used_attempts(app));
            apply_login_refusal(app, &error, used);
        }
    }
}

/// How many password attempts the reader has spent, if this refusal knows.
///
/// `None` for every refusal that is not about a password, which is most of them:
/// a wrong code says nothing about the two-factor count, and answering it with a
/// count would move a row Telegram did not move.
fn password_attempts_used(refusal: Option<&Refusal>) -> Option<u8> {
    match refusal {
        Some(Refusal::PasswordInvalid { attempts_left }) => {
            Some(PASSWORD_ATTEMPTS.saturating_sub(*attempts_left))
        }
        _ => None,
    }
}

/// The count the flow is already showing, which is the answer for a refusal that
/// says nothing about the count.
fn used_attempts(app: &App) -> u8 {
    app.signin()
        .and_then(tui::app::SignIn::flow)
        .map_or(0, |flow| flow.used)
}

/// Says what Telegram refused, in the reader's own words.
///
/// The sentence is `proto`'s — it is where the refusal vocabulary lives — and
/// only the count is decided here, because only this half can read what a
/// refusal was about.
fn apply_login_refusal(app: &mut App, error: &ProtoError, used: u8) {
    let sentence = match error.refusal() {
        Some(refusal) => proto::refusal_sentence(refusal),
        // Not a refusal at all — a request that never arrived. Its own words are
        // the only ones there are.
        None => error.to_string(),
    };
    app.login_refused(sentence, used);
}

fn settle_outbox(
    app: &mut App,
    state: &mut State,
    chat_id: i64,
    temp_id: i64,
    result: Result<Message, String>,
) {
    state.outbox_in_flight = None;
    app.end_send(temp_id);
    match result {
        Ok(message) => {
            app.settle_send_success(chat_id, temp_id, message);
        }
        Err(reason) => {
            app.settle_send_failure(chat_id, temp_id, reason.clone());
            if app.conversation.conversation.window.chat_id == chat_id {
                app.flash(reason);
            }
        }
    }
}

/// Folds a send's answer into the conversation it was for.
///
/// The in-flight gate is freed before the conversation is checked: a result for
/// a conversation the reader has left still has to free the send key, or it
/// would stay wedged for every conversation they open after, with no visible
/// symptom to explain it.
fn apply_sent(
    app: &mut App,
    state: &mut State,
    chat_id: i64,
    temp_id: i64,
    result: Result<Message, ProtoError>,
) {
    let is_upload = state.pending_uploads.contains_key(&temp_id)
        || app.conversation.downloads.get(chat_id, temp_id).is_some()
        || (temp_id < 0
            && app.conversation.conversation.window.chat_id == chat_id
            && app
                .conversation
                .conversation
                .message(temp_id)
                .is_some_and(|message| message.media.is_some()));
    if result.is_ok() {
        state.pending_uploads.remove(&temp_id);
    }
    app.end_send(temp_id);

    if is_upload {
        app.conversation.downloads.forget(chat_id, temp_id);
    }

    if app.conversation.conversation.window.chat_id != chat_id {
        return;
    }

    match result {
        Ok(message) => {
            app.confirm_sent(temp_id, message);
        }
        Err(error) => {
            let reason = if matches!(&error, ProtoError::Framework(FrameworkError::UploadAborted)) {
                "cancelled".to_owned()
            } else {
                failure_reason(&error)
            };
            tracing::debug!(chat_id, temp_id, %error, "a send failed");
            if is_upload {
                app.conversation
                    .downloads
                    .fail(chat_id, temp_id, reason.clone());
            }
            app.fail_send(temp_id, reason.clone());
            app.flash(reason);
        }
    }
}

/// Folds an edit's answer in.
///
/// An edit is gated per message rather than globally, so there is no key to free
/// here. Nothing is applied on success: the new text is the edit's
/// `MessageEdited` update and nothing else, because `grammers` discards the
/// updates the request answers with.
fn apply_edited(app: &mut App, chat_id: i64, message_id: i64, result: Result<(), ProtoError>) {
    if app.conversation.conversation.window.chat_id != chat_id {
        return;
    }

    match result {
        Ok(()) => tracing::debug!(chat_id, message_id, "an edit was accepted"),
        Err(error) => {
            tracing::debug!(chat_id, message_id, %error, "an edit failed");
            app.flash(format!("edit: {}", failure_reason(&error)));
        }
    }
}

/// Folds a reaction's answer in.
///
/// A success is silent: the chip line is redrawn by the update the server sends
/// back, and a status line saying "reacted" would report a request rather than
/// anything the reader can see. A failure has nothing to apply and one thing to
/// say.
fn apply_reacted(app: &mut App, chat_id: i64, message_id: i64, result: Result<(), ProtoError>) {
    if app.conversation.conversation.window.chat_id != chat_id {
        return;
    }

    match result {
        Ok(()) => tracing::debug!(chat_id, message_id, "a reaction was accepted"),
        Err(error) => {
            tracing::debug!(chat_id, message_id, %error, "a reaction failed");
            app.flash(format!("react: {}", failure_reason(&error)));
        }
    }
}

/// Folds a message pin's answer in.
///
/// A success is silent: `P` says nothing, the marker arriving from the server's
/// own update is the answer, and a status line would report a request rather
/// than anything the reader asked to be told about. A failure owes one line, in
/// the area's own words, so it cannot be mistaken for the chat-list pin.
fn apply_pinned(
    app: &mut App,
    chat_id: i64,
    message_id: i64,
    pin: bool,
    result: Result<(), ProtoError>,
) {
    if app.conversation.conversation.window.chat_id != chat_id {
        return;
    }

    match result {
        Ok(()) => tracing::debug!(chat_id, message_id, pin, "a pin change was accepted"),
        Err(error) => {
            tracing::debug!(chat_id, message_id, pin, %error, "a pin change failed");
            app.flash(format!("pin message: {}", failure_reason(&error)));
        }
    }
}

/// Folds a translation's answer in.
///
/// A translation is stored beside the message it belongs to, in the conversation
/// on show — never in the message's text, and never for a chat the reader has
/// left, which is what the guard refuses. A failure owes one line: the premium
/// gate reads as the sentence the design fixed, because it is not a failed
/// request and a retry cannot succeed; everything else says what went wrong under
/// its own area name.
fn apply_translated(
    app: &mut App,
    chat_id: i64,
    message_id: i64,
    result: Result<Translation, ProtoError>,
) {
    if app.conversation.conversation.window.chat_id != chat_id {
        return;
    }

    match result {
        Ok(translation) => {
            tracing::debug!(
                chat_id,
                message_id,
                target = translation.target.as_str(),
                "a translation was accepted"
            );
            let _ = app
                .conversation
                .conversation
                .set_translation(message_id, translation);
        }
        Err(error) => {
            tracing::debug!(chat_id, message_id, %error, "a translation failed");
            if matches!(
                error,
                ProtoError::Framework(FrameworkError::TranslationPremiumRequired)
            ) {
                app.flash(PREMIUM_TRANSLATION_SENTENCE);
            } else {
                app.flash(format!("translate: {}", failure_reason(&error)));
            }
        }
    }
}

/// Folds a pin's answer in. The list moves and the status says so when Telegram
/// agreed; the status says why not when it did not.
fn apply_pin_toggled(app: &mut App, chat_id: i64, pinned: bool, result: Result<(), ProtoError>) {
    match result {
        Ok(()) => {
            app.set_pinned(chat_id, pinned);
            app.flash(if pinned { "pinned" } else { "unpinned" });
        }
        Err(error) => {
            tracing::debug!(chat_id, %error, "a pin change failed");
            app.flash(format!("pin: {}", failure_reason(&error)));
        }
    }
}

/// Applies a mute only after Telegram accepts it.
fn apply_mute_set(app: &mut App, chat_id: i64, muted: bool, result: Result<(), ProtoError>) {
    match result {
        Ok(()) => app.set_muted(chat_id, muted),
        Err(error) => {
            tracing::debug!(chat_id, %error, "a mute change failed");
            app.flash(format!("mute: {}", failure_reason(&error)));
        }
    }
}

/// Applies a manual unread mark only after Telegram accepts it.
fn apply_unread_mark(app: &mut App, chat_id: i64, unread: bool, result: Result<(), ProtoError>) {
    match result {
        Ok(()) => app.set_unread_mark(chat_id, unread),
        Err(error) => {
            tracing::debug!(chat_id, %error, "a manual unread mark change failed");
            app.flash(format!("mark unread: {}", failure_reason(&error)));
        }
    }
}

/// Folds a deletion's answer in.
///
/// The removal itself is the feed's, and the update that does it names no
/// conversation — so `chat_id` decides only whether the reader is told about a
/// failure. A failure for a conversation they have left is not worth a line they
/// cannot act on.
///
/// A deletion of more than one request can be part-way through when it fails, and
/// "deleted 200 of 250" and "failed" are different events: one leaves the reader
/// with a conversation to finish cleaning up, the other leaves them with the same
/// one they started with. The count is reported because only one of them is
/// actionable.
fn apply_deleted(app: &mut App, chat_id: i64, message_ids: &[i64], result: Result<(), ProtoError>) {
    match result {
        Ok(()) => {
            tracing::debug!(
                chat_id,
                deleted = message_ids.len(),
                "a deletion was accepted"
            );
        }
        Err(error) => {
            let partial = deleted_before_failure(&error);
            tracing::debug!(chat_id, partial, %error, "a deletion failed");

            if app.conversation.conversation.window.chat_id == chat_id {
                app.flash(match partial {
                    Some(deleted) => format!(
                        "delete: {deleted} of {} went through, the rest did not",
                        message_ids.len()
                    ),
                    None => format!("delete: {}", failure_reason(&error)),
                });
            }
        }
    }
}

/// Sends a forward and says what came back.
///
/// The batch is sent as one call, which the proto wrapper splits; a refusal from
/// the wire is what the reply carries, not something checked up front.
async fn forward(
    client: &ProtoClient,
    chat_id: i64,
    message_ids: Vec<i64>,
    dest_chat_id: i64,
    generation: u64,
) -> Event {
    let requested = message_ids.len();
    let result = client
        .forward_messages(chat_id, dest_chat_id, &message_ids)
        .await;
    Event::Forwarded {
        generation,
        chat_id,
        dest_chat_id,
        requested,
        result,
    }
}

/// Reports how a forward went on the status line.
///
/// The source and destination are named by title, because the reader thinks of
/// a conversation by its name and not its identifier.
fn apply_forwarded(
    app: &mut App,
    chat_id: i64,
    dest_chat_id: i64,
    requested: usize,
    result: Result<usize, ProtoError>,
) {
    let source = chat_title(app, chat_id);
    let text = match result {
        Ok(forwarded) => {
            let dest = chat_title(app, dest_chat_id);
            format!("Forwarded {forwarded} message(s) to {dest}")
        }
        Err(ProtoError::Framework(FrameworkError::PartialForward { forwarded, .. })) => {
            format!(
                "Forwarded {forwarded} of {requested} message(s) from {source}; the rest failed"
            )
        }
        Err(error) if is_forward_refusal(&error) => {
            format!("{source} does not allow forwarding")
        }
        Err(error) => format!("forward: {}", failure_reason(&error)),
    };
    app.flash(text);
}

/// Whether the wire refused the forward because the source is content-protected.
fn is_forward_refusal(error: &ProtoError) -> bool {
    matches!(
        error,
        ProtoError::Framework(FrameworkError::Request(RequestError::Rpc { name, .. }))
            if name == "CHAT_FORWARDS_RESTRICTED"
    )
}

/// The title of a conversation on the chat list, or its identifier if the list
/// does not hold it.
fn chat_title(app: &App, chat_id: i64) -> String {
    app.chats()
        .iter()
        .find(|chat| chat.id == chat_id)
        .map_or_else(|| format!("chat {chat_id}"), |chat| chat.title.clone())
}

/// How many identifiers a failed deletion had already removed, if it had got
/// that far.
///
/// `None` for a failure before anything landed, which is the ordinary case and
/// which the caller reports as itself rather than as a partial deletion.
fn deleted_before_failure(error: &ProtoError) -> Option<usize> {
    match error {
        ProtoError::Framework(FrameworkError::PartialDelete { deleted, .. }) => Some(*deleted),
        _ => None,
    }
}

/// Folds a search's answer in, or says why there is not one.
///
/// A failure never empties the local list: the reader asked a question and the
/// window answered it, and a failed request says nothing about that answer. The
/// reason travels with the search so the label can say the list is local.
///
/// It deliberately does **not** touch [`History::retry_at`]. That gate holds
/// history *paging*, and a search that was throttled must not stall the
/// conversation the reader is standing in — the wrong wiring here would be
/// invisible until a reader noticed they could not scroll.
fn apply_searched(
    app: &mut App,
    chat_id: i64,
    query: &str,
    result: Result<SearchResults, ProtoError>,
) {
    match result {
        Ok(results) => {
            tracing::debug!(
                chat_id,
                query,
                found = results.ids.len(),
                total = results.total,
                "a search landed"
            );
            // Whether it landed is not acted on: a result for a conversation
            // the reader has left, or for a query they have replaced, is
            // refused by the screen and owes no redraw of its own.
            app.apply_searched(chat_id, query, results.ids, results.total);
        }
        Err(error) => {
            tracing::debug!(chat_id, query, %error, "a search failed");
            app.search_failed(query, failure_reason(&error));
        }
    }
}

/// The request `spec` makes: its first page, or the page after `after`.
///
/// One place builds it so a continuation repeats the query, the attachment kind
/// and the date bounds the first page asked for, rather than dropping them.
fn global_request(
    spec: &SearchSpec,
    after: Option<proto::search::GlobalCursor>,
) -> proto::search::GlobalSearchRequest {
    proto::search::GlobalSearchRequest {
        query: spec.text.clone(),
        media: spec.media,
        since: spec.since,
        until: spec.until,
        after,
        limit: SEARCH_MATCHES,
    }
}

/// Folds a global search's page in, or says why there is not one.
///
/// A first page replaces the list: the server's answer is the whole search, and
/// a local list would be a partial one. A continuation appends, keeping what the
/// reader has already read. Hits outside the chat list are dropped here and
/// counted in [`App::global_dropped`], because search results do not seed the
/// peer cache. A stale spec is refused by the state itself.
///
/// A **flood wait** pauses rather than fails, keeping the rows and the cursor, so
/// [`drive`] can ask again once the wait has passed. Any other failure on a
/// continuation calls `settle`, because the page already shown is still good; the
/// same failure on the first page clears the list, because there is nothing in it.
///
/// Like [`apply_searched`], a failure does **not** touch [`History::retry_at`]:
/// it leaves the open conversation as it was.
fn apply_global_searched(
    app: &mut App,
    state: &mut State,
    spec: &SearchSpec,
    result: Result<proto::search::GlobalSearchResults, ProtoError>,
    append: bool,
) {
    match result {
        Ok(results) => {
            let total = results.total;
            let next = results.next;
            let (hits, dropped) = listed_hits(app.chats(), results.hits);
            let shown = if append {
                app.global_search().len() + hits.len()
            } else {
                hits.len()
            };
            // The server's total is the last word: a cursor past it is not a
            // page the reader is owed.
            let has_more = next.is_some() && shown < total;
            let landed = if append {
                app.append_global_search(spec, hits, total, dropped, has_more)
            } else {
                app.adopt_global_search(spec, hits, total, dropped, has_more)
            };

            if landed {
                state.global_next = next
                    .filter(|_| has_more)
                    .map(|cursor| (spec.clone(), cursor));
            }
        }
        Err(error) => {
            tracing::debug!(query = %spec.text, %error, "a global search failed");

            if is_flood_wait(&error) {
                // `backoff` is the server's own wait, and the cursor is left
                // where it is: the page that failed is the page resumed.
                app.pause_global_search(spec, backoff(&error));
            } else if append {
                let reason = failure_reason(&error);
                app.settle_global_search(spec);
                app.flash(reason);
            } else {
                let reason = failure_reason(&error);
                // A stale failure must leave the newer search's cursor alone.
                if app.fail_global_search(spec, reason) {
                    state.global_next = None;
                }
            }
        }
    }
}

/// The hits whose chat the list holds, and how many were dropped for being
/// anything else.
///
/// The list holds people only, so a hit in a bot's direct messages, a group, a
/// channel or a chat the client never listed is dropped and counted: it could
/// not be opened from the overlay.
fn listed_hits(chats: &[Chat], hits: Vec<proto::search::GlobalHit>) -> (Vec<GlobalHit>, usize) {
    let listed: HashSet<i64> = chats
        .iter()
        .filter(|chat| chat.is_private())
        .map(|chat| chat.id)
        .collect();
    let total = hits.len();
    let kept: Vec<GlobalHit> = hits
        .into_iter()
        .filter(|hit| listed.contains(&hit.chat_id))
        .map(|hit| GlobalHit {
            chat_id: hit.chat_id,
            message_id: hit.message_id,
            text: hit.text,
            media: hit.media,
            sent_at: hit.sent_at,
            outgoing: hit.outgoing,
        })
        .collect();
    let dropped = total - kept.len();

    (kept, dropped)
}

/// Opens the person a resolution named, when it is still the answer wanted.
///
/// A `None` is not an answer: the caller's fallback — the name search — will
/// supply the list, so nothing is shown here. A resolution for a query the
/// reader has replaced is dropped, exactly as a stale list would be, because the
/// chat it would open is one nobody is looking for any more.
fn apply_user_resolved(app: &mut App, query: &str, user: Option<UserCandidate>) {
    let Some(user) = user else {
        return;
    };
    if app.user_search().query() != Some(query) {
        return;
    }

    app.open_user(&user);
}

/// Shows the people a name search listed, opening a lone one directly.
///
/// A single candidate is the reader's answer rather than a list (Q4); zero or
/// more than one is a list to choose from, and [`App::apply_users`] refuses it
/// if the query has been replaced.
fn apply_users_listed(app: &mut App, query: &str, users: Vec<UserCandidate>) {
    if app.user_search().query() != Some(query) {
        return;
    }

    // One candidate is the answer; the rest are a list. The borrow of `users`
    // ends before `open_user`, which needs the application mutably.
    if let Some(only) = sole_candidate(&users) {
        app.open_user(only);
    } else {
        app.apply_users(query, users);
    }
}

/// Records a failed lookup on the search it belongs to, and says why.
///
/// A reason for a query the reader has replaced is not theirs to be told: only
/// the search the failure belongs to is flashed, and [`App::fail_users`] is the
/// one that decides that.
fn apply_user_lookup_failed(app: &mut App, query: &str, reason: String) {
    if app.fail_users(query, reason.clone()) {
        app.flash(reason);
    }
}

/// Draws what the history file held, before the client is up: the cached chat
/// list, and the conversation a launch lands in, seeded from the cache.
///
/// The launch landing run early, so the first frame is the reader's
/// conversations rather than an empty screen saying `connecting…`. The
/// sentence stays — nothing has connected — and nothing is asked for: the
/// [`Event::Ready`] that follows finds a conversation open and takes
/// [`apply_ready_to_screen`]'s refresh path, which keeps the reader where they
/// are and clears the cursor, so the next pass asks for the newest page.
///
/// **`--chat` is spent here only when the cache can answer it.** An id the
/// cached list holds is opened now and consumed. One it does not hold is put
/// back for the `Ready`, whose fresh list may hold it — and which names it when
/// it does not — and the cached head is opened in the meantime.
///
/// A cold cache draws nothing, and the launch is what it always was.
pub(crate) fn open_from_cache(app: &mut App, state: &mut State) {
    let chats = state.cached.messages.chats();
    if chats.is_empty() {
        return;
    }
    app.set_chats(chats);
    match app.take_initial_chat() {
        Some(id) if app.select_chat_by_id(id) => {}
        Some(id) => {
            app.set_initial_chat(id);
            app.select_chat(0);
        }
        None => app.select_chat(0),
    }
    seed_opened(app, state);
}

/// Puts a fetched chat list on screen, and the reader into it.
///
/// The list is newest first, so the first entry is the conversation that last
/// had something to say — which is the one opening the client should land in.
fn open_first_chat(app: &mut App, chats: Vec<Chat>) {
    let count = chats.len();
    app.set_chats(chats);
    app.ui.status = format!("{count} conversation(s)");

    if count > 0 {
        app.select_chat(0);
    }
}

/// Puts a fetched page where it belongs in the window.
///
/// Whether the window took it is not acted on: the loop redraws on every pass,
/// and a page that added nothing — the overlap with the cursor is one message
/// wide — is an ordinary outcome rather than a failure.
fn apply_page(app: &mut App, direction: FetchDirection, page: Vec<Message>) {
    match direction {
        FetchDirection::Latest => {
            app.apply_latest(page);
        }
        FetchDirection::Older => {
            app.apply_older(page);
        }
        FetchDirection::Newer => {
            app.apply_newer(page);
        }
    }
}

/// Seeds a page's reaction counts into the conversation on show.
///
/// A page is the only place a conversation that has just been opened learns what
/// its messages carry, so the counts travel with it and are folded in through the
/// same event the feed sends — one code path, so a strip drawn from a page and one
/// redrawn from an update cannot disagree.
///
/// The view drops a count for a message it does not hold, which is what makes a
/// page that was refused, or a chat the reader has left, harmless to call this
/// with: nothing lands where there is no message to draw under.
fn seed_reactions(app: &mut App, chat_id: i64, reactions: Vec<(i64, Vec<ReactionCount>)>) {
    for (message_id, reactions) in reactions {
        // Whether it landed is not acted on: a count for a message the window
        // does not hold is an ordinary outcome, and the loop redraws either way.
        let _ = app
            .conversation
            .conversation
            .apply_event(&UpdateEvent::ReactionsChanged {
                chat_id,
                message_id,
                reactions,
            });
    }
}

/// Seeds a page's pinned identifiers into the conversation on show.
///
/// A page says which of its messages Telegram holds pinned, so a chat opened
/// fresh is marked before any pin update arrives. One event for the whole page,
/// because that is the shape the update has too: adding is all a page can do — a
/// page cannot say a message is *not* pinned — and the domain's rule for an id it
/// already holds is to leave it once.
fn seed_pins(app: &mut App, chat_id: i64, pinned: Vec<i64>) {
    if pinned.is_empty() {
        return;
    }

    let _ = app
        .conversation
        .conversation
        .apply_event(&UpdateEvent::PinChanged {
            chat_id,
            message_ids: pinned,
            pinned: true,
        });
}

/// Which stretch of the conversation a page that came back was fetched from,
/// in the cache's terms.
///
/// `None` for a paging fetch with no anchor, which is one that short-circuited
/// to an empty page before anything was loaded — nothing to fold in. Whether a
/// page was short is the cursor's answer for the two paging directions, which
/// the fetch has already noted, and the page's own length for the newest page,
/// which the cursor is not told about: the same rule against the same `PAGE`.
fn page_kind(
    direction: FetchDirection,
    anchor: Option<i64>,
    cursor: HistoryCursor,
    len: usize,
) -> Option<PageKind> {
    match direction {
        FetchDirection::Latest => Some(PageKind::Latest { whole: len < PAGE }),
        FetchDirection::Older => anchor.map(|before| PageKind::Older {
            before,
            reached_start: cursor.exhausted_older(),
        }),
        FetchDirection::Newer => anchor.map(|after| PageKind::Newer {
            after,
            reached_end: cursor.exhausted_newer(),
        }),
    }
}

/// Keeps the window's idea of what is left in step with the cursor's.
///
/// Only the cursor can tell a short page from a full one, and the trigger reads
/// the window, so the answer has to be carried across.
fn settle(app: &mut App, cursor: HistoryCursor) {
    if cursor.exhausted_older() {
        app.exhaust(FetchDirection::Older);
    }
    if cursor.exhausted_newer() {
        app.exhaust(FetchDirection::Newer);
    }
}

/// How long to leave a failed direction alone.
///
/// Telegram says how long to wait when it refuses a request for being too
/// frequent, and its answer is the only useful one: a fixed backoff would be
/// either too short to satisfy it or too long for a failure that will pass.
fn backoff(error: &ProtoError) -> Duration {
    match error {
        ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            name, value, ..
        })) if name.contains("FLOOD") => {
            value.map_or(RETRY, |seconds| Duration::from_secs(u64::from(seconds)))
        }
        _ => RETRY,
    }
}

/// What a chat-list retry in progress says on the status line.
///
/// Persistent, not a flash: the wait is the second-longest thing that happens
/// during a launch, and a reader who looks away and back must not find an empty
/// status line and no client — which is the `offline:` screen it is not yet. Both
/// the wait and the count are here because a wait with no visible end of it is
/// the thing this sentence exists to prevent.
fn apply_chat_list_retrying(app: &mut App, retry: &ChatListRetry) {
    // A wait shorter than a second still has to be announced as one: "retrying in
    // 0s" reads as no retry at all.
    let seconds = retry.delay.as_secs().max(1);
    app.set_status(format!(
        "fetching the chat list failed ({:#}); retrying in {}s (attempt {}/{})",
        retry.reason, seconds, retry.attempt, retry.attempts
    ));
    // A wait with a visible end of it is still a wait: reconnecting, beside the
    // sentence that says how long.
    app.set_connection(ConnectionState::Reconnecting);
}

/// What a feed retry in progress says on the status line.
///
/// Persistent, not a flash, for the same reason as the chat-list sentence: a
/// reader who looks away and back must find the wait with its reason and its
/// end, not an empty status line — and never above a confirmation, which is
/// what the rank in `status_text` guarantees. Both the wait and the count are
/// here because a wait with no visible end of it is the thing this sentence
/// exists to prevent.
fn apply_feed_retrying(app: &mut App, retry: &FeedRetry) {
    // A wait shorter than a second still has to be announced as one: "retrying in
    // 0s" reads as no retry at all.
    let seconds = retry.delay.as_secs().max(1);
    app.set_status(format!(
        "the update feed failed ({:#}); retrying in {}s (attempt {}/{})",
        retry.reason, seconds, retry.attempt, retry.attempts
    ));
    // The same wait the launch gets, and the same state beside its sentence.
    app.set_connection(ConnectionState::Reconnecting);
}

fn chat_list_needs_refresh(app: &App, state: &State, event: &UpdateEvent) -> bool {
    matches!(event, UpdateEvent::NewMessage(message)
        if !app.chats().iter().any(|chat| chat.id == message.chat_id)
            && !state.chat_list_refresh_missing.contains(&message.chat_id)
            && !app.archived_chats().iter().any(|chat| chat.id == message.chat_id && chat.muted))
}

fn request_chat_list_refresh(state: &mut State, message: &Message) {
    let generation = state.feed_generation;
    if state.chat_list_refresh == Some(generation) {
        state.chat_list_refresh_arrivals.push(message.clone());
        return;
    }
    let (Some(client), Some(tx)) = (state.client.clone(), state.tx.clone()) else {
        return;
    };

    state.chat_list_refresh_arrivals.clear();
    state.chat_list_refresh_reads.clear();
    state.chat_list_refresh_arrivals.push(message.clone());
    state.chat_list_refresh = Some(generation);
    tokio::spawn(async move {
        let result = client.fetch_private_chats().await;
        let _ = tx.send(AppEvent::Net(Event::ChatListRefreshed {
            generation,
            result,
        }));
    });
}

/// Whether the launch chat-list fetch may be asked again, and how long to wait.
///
/// `None` once [`CHAT_LIST_ATTEMPTS`] attempts have been spent, which is the one
/// decision this makes and the only reason the bring-up loop is a loop rather
/// than a recursion: past the bound the refusal is a failure of bring-up, and it
/// goes back up as one. The wait is [`backoff`]'s — Telegram's own when it asked
/// for one, the fixed `RETRY` otherwise — because a chat list refused for being
/// asked too often has exactly the same answer as a page that was.
fn chat_list_retry(attempts_used: u8, error: &ProtoError) -> Option<Duration> {
    (attempts_used < CHAT_LIST_ATTEMPTS).then(|| backoff(error))
}

/// Whether a failed update-feed read may be tried again, and how long to wait.
///
/// `None` once [`CHAT_LIST_ATTEMPTS`] errors have been seen, mirroring
/// [`chat_list_retry`]: past the bound the failure goes back up rather than
/// looping. The wait is [`backoff`]'s — Telegram's own when it asked for one,
/// the fixed `RETRY` otherwise.
fn feed_error_retry(errors_seen: u8, error: &ProtoError) -> Option<Duration> {
    (errors_seen < CHAT_LIST_ATTEMPTS).then(|| backoff(error))
}

/// Whether a failure is Telegram asking the client to wait before trying again.
fn is_flood_wait(error: &ProtoError) -> bool {
    matches!(
        error,
        ProtoError::Framework(FrameworkError::Request(RequestError::Rpc { name, .. }))
            if name.contains("FLOOD")
    )
}

/// A short description of a failed operation, for a row and the status line.
///
/// A flood wait is labelled with the wait it asks for, because that is the one
/// part of it the reader can act on; everything else is the error's own
/// description. The wait is reported rather than slept through: holding the
/// in-flight gate for up to a minute would freeze the key with no way out — the
/// gate is freed as soon as the answer arrives, so a re-Enter is possible.
fn failure_reason(error: &ProtoError) -> String {
    if is_flood_wait(error) {
        format!("flood wait, retry in {}s", backoff(error).as_secs())
    } else {
        error.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use domain::chat::ChatKind;
    use domain::message::MessageStatus;

    use super::*;
    use crate::history_store::HistoryCache;
    use tui::app::AccountState;
    use tui::app::CHAT_SWITCH_DELAY;
    use tui::app::ConnectionState;
    use tui::app::Focus;
    use tui::app::JUMP_DAY_LABEL;
    use tui::app::JUMP_SEARCH_LABEL;
    use tui::app::JumpKind;
    use tui::app::REVALIDATING_LABEL;

    /// The conversation the sample messages belong to.
    const CHAT: i64 = 7;

    fn chat(id: i64) -> Chat {
        Chat {
            read_outbox_max_id: None,
            id,
            title: format!("chat-{id}"),
            kind: ChatKind::Private,
            last_message: None,
            unread_count: 0,
            last_message_id: None,
            last_timestamp: None,
            pinned: false,
            muted: false,
            unread_mark: false,
            presence: None,
            deleted: false,
        }
    }

    #[test]
    fn an_unknown_message_arrival_requests_a_chat_list_refresh() {
        let mut app = App::new();
        app.set_chats(vec![chat(7)]);
        let state = State::default();
        let message = |chat_id| {
            UpdateEvent::NewMessage(Message {
                id: 1,
                chat_id,
                text: Cow::Borrowed("hello"),
                timestamp: 1,
                status: MessageStatus::Received,
                is_outgoing: false,
                is_service: false,
                reply_to: None,
                media: None,
                media_id: None,
            })
        };

        assert!(chat_list_needs_refresh(&app, &state, &message(999)));
        assert!(!chat_list_needs_refresh(
            &app,
            &state,
            &message(app.chats()[0].id)
        ));

        app.set_archived_chats(vec![chat(8)]);
        assert!(chat_list_needs_refresh(&app, &state, &message(8)));

        let mut muted = chat(9);
        muted.muted = true;
        app.set_archived_chats(vec![muted]);
        assert!(!chat_list_needs_refresh(&app, &state, &message(9)));
    }

    #[test]
    fn a_chat_list_refresh_installs_new_chats_around_the_open_conversation() {
        let mut app = App::new();
        app.set_chats(vec![chat(7)]);
        let open = app.current_chat_id();
        let arrival = |id, text| Message {
            id,
            chat_id: 999,
            text: Cow::Borrowed(text),
            timestamp: id,
            status: MessageStatus::Received,
            is_outgoing: false,
            is_service: false,
            reply_to: None,
            media: None,
            media_id: None,
        };
        let mut state = State {
            chat_list_refresh: Some(0),
            chat_list_refresh_arrivals: vec![arrival(1, "first"), arrival(2, "second")],
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::ChatListRefreshed {
                generation: 0,
                result: Ok(vec![chat(open), chat(999)]),
            },
        );

        assert!(app.chats().iter().any(|chat| chat.id == 999));
        assert_eq!(app.current_chat_id(), open);
        let added = app
            .chats()
            .iter()
            .find(|chat| chat.id == 999)
            .expect("the fetched unknown chat is present");
        assert_eq!(added.unread_count, 2);
        assert_eq!(added.last_message.as_deref(), Some("second"));
        assert_eq!(state.chat_list_refresh, None);
    }

    #[test]
    fn a_missing_chat_is_not_refetched_after_a_successful_refresh() {
        let mut app = App::new();
        app.set_chats(vec![chat(7)]);
        let message = Message {
            id: 1,
            chat_id: 999,
            text: Cow::Borrowed("hello"),
            timestamp: 1,
            status: MessageStatus::Received,
            is_outgoing: false,
            is_service: false,
            reply_to: None,
            media: None,
            media_id: None,
        };
        let mut state = State {
            chat_list_refresh: Some(0),
            chat_list_refresh_arrivals: vec![message.clone()],
            ..State::default()
        };
        apply(
            &mut app,
            &mut state,
            Event::ChatListRefreshed {
                generation: 0,
                result: Ok(vec![chat(7)]),
            },
        );
        assert!(!chat_list_needs_refresh(
            &app,
            &state,
            &UpdateEvent::NewMessage(message.clone())
        ));
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(7)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        assert!(chat_list_needs_refresh(
            &app,
            &state,
            &UpdateEvent::NewMessage(message)
        ));
    }

    #[test]
    fn a_chat_returned_to_the_main_list_leaves_the_archive() {
        let mut app = App::new();
        app.set_chats(vec![chat(7)]);
        app.set_archived_chats(vec![chat(8)]);
        let mut state = State {
            chat_list_refresh: Some(0),
            ..State::default()
        };
        apply(
            &mut app,
            &mut state,
            Event::ChatListRefreshed {
                generation: 0,
                result: Ok(vec![chat(7), chat(8)]),
            },
        );
        assert!(app.archived_chats().is_empty());
    }

    #[test]
    fn a_chat_list_refresh_keeps_reads_accepted_during_the_fetch() {
        let mut app = App::new();
        let mut first = chat(7);
        first.last_message_id = Some(11);
        first.last_timestamp = Some(1_000);
        first.unread_count = 2;
        let mut second = chat(8);
        second.last_message_id = Some(12);
        second.last_timestamp = Some(1_000);
        second.unread_count = 5;
        let mut third = chat(9);
        third.last_message_id = Some(13);
        third.last_timestamp = Some(1_000);
        let mut fourth = chat(10);
        fourth.last_message_id = Some(14);
        fourth.last_timestamp = Some(1_000);
        fourth.unread_count = 3;
        let mut fifth = chat(11);
        fifth.last_message_id = Some(15);
        fifth.last_timestamp = Some(1_000);
        fifth.unread_count = 2;
        app.set_chats(vec![
            first.clone(),
            second.clone(),
            third.clone(),
            fourth.clone(),
            fifth.clone(),
        ]);
        let mut state = State {
            chat_list_refresh: Some(0),
            ..State::default()
        };
        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: 7,
                max_id: 11,
            },
        );
        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::InboxRead {
                chat_id: 8,
                unread_count: 1,
            }),
        );
        apply(
            &mut app,
            &mut state,
            Event::UnreadMarked {
                chat_id: 10,
                unread: false,
                result: Ok(()),
            },
        );
        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: 11,
                max_id: 15,
            },
        );
        third.unread_count = 2;
        fifth.last_message_id = Some(16);
        fifth.unread_count = 1;
        apply(
            &mut app,
            &mut state,
            Event::ChatListRefreshed {
                generation: 0,
                result: Ok(vec![first, second, third, fourth, fifth]),
            },
        );
        assert_eq!(app.chats()[0].unread_count, 0);
        assert_eq!(app.chats()[1].unread_count, 1);
        assert_eq!(app.chats()[2].unread_count, 2);
        assert_eq!(app.chats()[3].unread_count, 0);
        assert_eq!(app.chats()[4].unread_count, 1);
        assert!(state.chat_list_refresh_reads.is_empty());
    }

    #[test]
    fn a_chat_list_refresh_reorders_after_merging_newer_local_state() {
        let mut app = App::new();
        let mut local = chat(7);
        local.last_timestamp = Some(2_000);
        local.last_message_id = Some(11);
        local.last_message = Some(Cow::Borrowed("new"));
        local.unread_count = 3;
        app.set_chats(vec![local]);
        let mut other = chat(8);
        other.last_timestamp = Some(1_500);
        let mut fetched = chat(7);
        fetched.last_timestamp = Some(1_000);
        fetched.last_message_id = Some(10);
        fetched.unread_count = 2;
        let mut pinned_first = chat(9);
        pinned_first.pinned = true;
        let mut pinned_second = chat(10);
        pinned_second.pinned = true;
        let mut state = State {
            chat_list_refresh: Some(0),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::ChatListRefreshed {
                generation: 0,
                result: Ok(vec![pinned_first, pinned_second, other, fetched]),
            },
        );

        assert_eq!(
            app.chats().iter().map(|chat| chat.id).collect::<Vec<_>>(),
            vec![9, 10, 7, 8]
        );
        assert_eq!(app.chats()[2].last_message.as_deref(), Some("new"));
        assert_eq!(app.chats()[2].unread_count, 3);
    }

    #[test]
    fn a_chat_list_refresh_from_an_old_feed_is_ignored() {
        let mut app = App::new();
        app.set_chats(vec![chat(7)]);
        let mut state = State {
            feed_generation: 2,
            chat_list_refresh: Some(2),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::ChatListRefreshed {
                generation: 1,
                result: Ok(vec![chat(999)]),
            },
        );

        assert!(!app.chats().iter().any(|chat| chat.id == 999));
        assert_eq!(state.chat_list_refresh, Some(2));
    }

    #[test]
    fn open_probe_keeps_first_paint_before_page_applies() {
        let authorized = Instant::now();
        let start = authorized + Duration::from_millis(10);
        let mut probe = OpenProbe::new(CHAT, true, start, None);
        probe.painted(start + Duration::from_millis(1), false);
        assert!(probe.first_row.is_none());
        probe.painted(start + Duration::from_millis(5), true);
        probe.painted(start + Duration::from_millis(20), true);
        assert_eq!(probe.first_row, Some(Duration::from_millis(5)));
        probe.authorized = Some(authorized);
        assert_eq!(probe.auth_to_first_row(), Some(Duration::from_millis(15)));
        probe.authorized = Some(start + Duration::from_millis(6));
        assert_eq!(probe.auth_to_first_row(), None);
    }

    #[test]
    fn mark_all_targets_include_visible_counts_and_mark_only_chats() {
        let mut counted = chat(1);
        counted.unread_count = 2;
        counted.last_message_id = Some(10);
        let mut no_id = chat(2);
        no_id.unread_count = 1;
        let mut mark_only = chat(3);
        mark_only.unread_mark = true;
        let mut plain = chat(4);
        plain.unread_mark = false;
        let mut too_large = chat(5);
        too_large.unread_count = 1;
        too_large.last_message_id = Some(i64::from(i32::MAX) + 1);
        let mut counted_with_mark = chat(6);
        counted_with_mark.unread_count = 1;
        counted_with_mark.last_message_id = Some(20);
        counted_with_mark.unread_mark = true;
        let mut archived = chat(7);
        archived.unread_count = 1;
        archived.last_message_id = Some(30);

        let mut app = App::new();
        app.set_chats(vec![
            counted,
            no_id,
            mark_only,
            plain,
            too_large,
            counted_with_mark,
        ]);
        app.set_archived_chats(vec![archived]);

        assert_eq!(mark_all_targets(&app), (vec![(1, 10), (6, 20)], vec![3], 2));
    }

    #[test]
    fn bulk_read_sentences_cover_success_and_partial_failure() {
        assert_eq!(bulk_read_sentence(1, 0), "marked 1 chat read");
        assert_eq!(bulk_read_sentence(3, 0), "marked 3 chats read");
        assert_eq!(bulk_read_sentence(0, 2), "nothing marked read: 2 failed");
        assert_eq!(bulk_read_sentence(2, 1), "marked 2 chats read, 1 failed");
    }

    #[test]
    fn a_failed_mute_answer_leaves_the_chat_unmuted() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);

        apply_mute_set(
            &mut app,
            CHAT,
            true,
            Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
        );

        assert!(!app.chats()[0].muted);
        assert!(app.ui.status.starts_with("mute:"));
    }

    fn messages(chat_id: i64, ids: impl IntoIterator<Item = i64>) -> Vec<Message> {
        ids.into_iter()
            .map(|id| Message {
                id,
                chat_id,
                text: Cow::Borrowed("text"),
                timestamp: id,
                status: MessageStatus::Received,
                is_outgoing: false,
                is_service: false,
                reply_to: None,
                media: None,
                media_id: None,
            })
            .collect()
    }

    /// A fetched page of `messages`, carrying no reactions and no pins.
    fn history_page(messages: Vec<Message>) -> HistoryPage {
        HistoryPage {
            messages,
            reactions: Vec::new(),
            pinned: Vec::new(),
        }
    }

    /// The conversation the forwards are sent to in these tests.
    const DEST: i64 = 9;

    /// An application with the source conversation open and a destination on the
    /// chat list, so both titles can be named.
    fn forward_app() -> App {
        let mut app = app_with_a_conversation(CHAT, 3);
        app.set_chats(vec![chat(CHAT), chat(DEST)]);
        app
    }

    /// An application with one conversation open and `count` messages loaded.
    fn app_with_a_conversation(chat_id: i64, count: i64) -> App {
        let mut app = App::new();
        app.set_chats(vec![chat(chat_id)]);
        app.select_chat(0);
        app.apply_latest(messages(chat_id, 1..=count));
        app
    }

    /// A reaction the server refused reaches the status line as the one thing
    /// the reader can act on, under the area's own name.
    #[test]
    fn a_refused_reaction_flashes_the_reason() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Reacted {
                chat_id: CHAT,
                message_id: 2,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.status_text().starts_with("react: "),
            "the failure belongs to reacting, not to whatever failed last: {}",
            app.status_text()
        );
    }

    /// A reaction the server accepted says nothing: the strip is redrawn from the
    /// update the server sends back, and a status line would report a request the
    /// reader already saw happen.
    #[test]
    fn an_accepted_reaction_is_silent() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Reacted {
                chat_id: CHAT,
                message_id: 2,
                result: Ok(()),
            },
        );

        assert!(
            !app.status_text().starts_with("react: "),
            "a success has nothing to explain: {}",
            app.status_text()
        );
    }

    /// A reaction for a conversation the reader has left is not worth a line on
    /// the status of the one they are in.
    #[test]
    fn a_refused_reaction_in_another_conversation_is_not_flashed() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Reacted {
                chat_id: CHAT + 1,
                message_id: 2,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT + 1))),
            },
        );

        assert!(!app.status_text().starts_with("react: "));
    }

    /// A refused pin owes the reader a line, under its own area name so it
    /// cannot be mistaken for the chat-list pin.
    #[test]
    fn a_refused_pin_flashes_the_reason() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Pinned {
                chat_id: CHAT,
                message_id: 2,
                pin: true,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.status_text().starts_with("pin message: "),
            "the failure belongs to pinning a message: {}",
            app.status_text()
        );
    }

    /// `P` says nothing when it worked: the marker arriving from the server is
    /// the answer, and a status line would report the request instead.
    #[test]
    fn an_accepted_pin_is_silent() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Pinned {
                chat_id: CHAT,
                message_id: 2,
                pin: true,
                result: Ok(()),
            },
        );

        assert!(
            !app.status_text().starts_with("pin message: "),
            "a success has nothing to explain: {}",
            app.status_text()
        );
    }

    /// A pin for a conversation the reader has left is not worth a line on the
    /// status of the one they are in.
    #[test]
    fn a_refused_pin_in_another_conversation_is_not_flashed() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Pinned {
                chat_id: CHAT + 1,
                message_id: 2,
                pin: false,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT + 1))),
            },
        );

        assert!(!app.status_text().starts_with("pin message: "));
    }

    fn translation(text: &str) -> Translation {
        Translation {
            text: text.to_owned(),
            source: None,
            target: "en".to_owned(),
        }
    }

    /// A translation is stored beside the message it was asked for, and the
    /// message's own text is untouched: the client's copy still says what the
    /// sender wrote.
    #[test]
    fn an_answer_lands_beside_the_message_it_translates() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Translated {
                chat_id: CHAT,
                message_id: 2,
                result: Ok(translation("hola")),
            },
        );

        assert_eq!(
            app.conversation
                .conversation
                .translation(2)
                .map(|held| held.text.as_str()),
            Some("hola")
        );
        assert_eq!(
            app.conversation
                .conversation
                .message(2)
                .map(|message| message.text.as_ref()),
            Some("text"),
            "and the message still says what it said"
        );
    }

    /// An answer for a conversation the reader has left is refused: the chat that
    /// owns it asks again when it is opened, and a translation held here would be
    /// drawn under a message it never described.
    #[test]
    fn a_translation_for_another_conversation_is_refused() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Translated {
                chat_id: CHAT + 1,
                message_id: 2,
                result: Ok(translation("hola")),
            },
        );

        assert!(app.conversation.conversation.translation(2).is_none());
    }

    /// A refusal says what failed under its own area name, and leaves the message
    /// as it was — a translation that did not arrive changes nothing.
    #[test]
    fn a_refused_translation_flashes_the_reason() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Translated {
                chat_id: CHAT,
                message_id: 2,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.status_text().starts_with("translate: "),
            "the failure belongs to translating: {}",
            app.status_text()
        );
        assert!(app.conversation.conversation.translation(2).is_none());
    }

    /// The premium gate is not a failed request — it cannot succeed on retry — so
    /// it reads as the design's one sentence instead of a `translate:` reason.
    #[test]
    fn a_premium_refusal_reads_as_its_own_sentence() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Translated {
                chat_id: CHAT,
                message_id: 2,
                result: Err(ProtoError::Framework(
                    FrameworkError::TranslationPremiumRequired,
                )),
            },
        );

        assert_eq!(app.status_text(), PREMIUM_TRANSLATION_SENTENCE);
    }

    /// An application whose open conversation has unread messages in front of
    /// what is loaded: the list says the conversation runs to 20, and the window
    /// stops at 8.
    ///
    /// A second conversation is in the list so that opening another one is
    /// something these tests can do — which is how a page in flight comes to be
    /// one nobody is waiting for.
    fn app_with_unread_out_of_reach(unread: u32) -> App {
        let mut app = App::new();
        let mut conversation = chat(CHAT);
        conversation.unread_count = unread;
        conversation.last_message_id = Some(20);
        app.set_chats(vec![conversation, chat(CHAT + 1)]);
        app.select_chat(0);
        app.apply_latest(messages(CHAT, 1..=8));
        app
    }

    /// Asks to be taken to the unread messages the way a reader does: `gg`.
    fn ask_to_jump(app: &mut App) {
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
    }

    /// Moves the reader up, which is what disengages following.
    fn scroll_up(app: &mut App, times: usize) {
        for _ in 0..times {
            app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
        }
    }

    /// A cursor for an open conversation, as the driver would have left it.
    fn opened(peer_id: i64) -> History {
        History {
            cursor: Some(HistoryCursor::new(peer_id)),
            jump: None,
            retry_at: None,
            retry_peer: None,
            full: false,
        }
    }

    // ---- what to ask for ------------------------------------------------

    #[test]
    fn nothing_is_asked_for_while_no_conversation_is_open() {
        let app = App::new();

        assert_eq!(
            wanted(&app, History::default(), Instant::now()),
            Wanted::Nothing
        );
    }

    #[test]
    fn opening_a_conversation_asks_for_its_newest_page() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);

        assert_eq!(
            wanted(&app, History::default(), Instant::now()),
            Wanted::Latest(CHAT),
            "there is nothing loaded to page from either end of"
        );
    }

    #[test]
    fn a_view_pinned_to_the_newest_message_asks_for_nothing() {
        let app = app_with_a_conversation(CHAT, 40);

        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Nothing,
            "the reader is at the end of what is loaded, and nothing is arriving \
             faster than the feed delivers it"
        );
    }

    #[test]
    fn the_top_of_what_is_loaded_asks_for_what_came_before() {
        let mut app = app_with_a_conversation(CHAT, 40);
        scroll_up(&mut app, 39);

        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Page(FetchDirection::Older, HistoryCursor::new(CHAT))
        );
    }

    #[test]
    fn a_full_archive_still_names_the_older_page() {
        let mut app = app_with_a_conversation(CHAT, 40);
        scroll_up(&mut app, 39);
        let full = History {
            full: true,
            ..opened(CHAT)
        };

        assert_eq!(
            wanted(&app, full, Instant::now()),
            Wanted::Page(FetchDirection::Older, HistoryCursor::new(CHAT)),
            "the archive is full, so the wire is refused — not the page itself"
        );
    }

    /// A real archive over its configured limit: the fullness answer comes
    /// from the store, the wire is refused the older page, and nothing stored —
    /// neither rows nor their recorded stretches — changes.
    #[test]
    fn a_full_archive_stops_older_pages_without_changing_stored_rows() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let file = HistoryFile::for_test(dir.path().join("televim.history.json"));
        let mut cache = HistoryCache::default();
        cache.put(CHAT, &messages(CHAT, 1..=3));
        file.save(&cache, None);

        let mut app = app_with_a_conversation(CHAT, 40);
        scroll_up(&mut app, 39);
        let mut state = State {
            cfg: Some(Config {
                history_limit_bytes: Some(1),
                ..Config::default()
            }),
            history: opened(CHAT),
            ..State::default()
        };
        state.set_history_file(file.clone());

        let rows: Vec<i64> = file.get(CHAT).iter().map(|row| row.id).collect();
        let ranges = file.ranges(CHAT);
        assert!(
            state.note_archive_full(&mut app),
            "the store is over its limit"
        );
        assert_eq!(app.status_text(), ARCHIVE_FULL_LABEL);
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Older, HistoryCursor::new(CHAT)),
            "the wire is refused, not the stored page"
        );
        assert_eq!(
            file.get(CHAT).iter().map(|row| row.id).collect::<Vec<_>>(),
            rows,
            "the stored rows are untouched"
        );
        assert_eq!(file.ranges(CHAT), ranges, "and so are their ranges");
    }

    #[test]
    fn a_reader_who_scrolled_away_asks_for_what_came_after() {
        let mut app = app_with_a_conversation(CHAT, 30);
        scroll_up(&mut app, 5);

        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Page(FetchDirection::Newer, HistoryCursor::new(CHAT))
        );
    }

    /// The cursor describes the conversation on show. One for another
    /// conversation is not a cursor at all as far as this window is concerned,
    /// and what it needs is the newest page.
    #[test]
    fn a_cursor_for_another_conversation_asks_for_a_first_page() {
        let app = app_with_a_conversation(CHAT, 40);

        assert_eq!(
            wanted(&app, opened(CHAT + 1), Instant::now()),
            Wanted::Latest(CHAT)
        );
    }

    /// A jump the reader asked for is answered before paging — and asked for
    /// once, however long the key is held.
    #[test]
    fn a_jump_the_reader_asked_for_outranks_paging() {
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);

        let jump = Jump {
            peer_id: CHAT,
            target_id: 19,
            kind: JumpKind::Unread,
        };
        assert_eq!(app.pending_jump(), Some(jump), "counting back two from 20");
        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Jump(jump),
            "and the page it lands in has not been fetched, so paging can wait"
        );

        let on_its_way = History {
            jump: Some(jump),
            ..opened(CHAT)
        };
        assert_eq!(
            wanted(&app, on_its_way, Instant::now()),
            Wanted::Nothing,
            "one jump at a time"
        );
    }

    /// A jump to the message a reply quotes takes the same road as `gg`'s, and
    /// the page that comes back replaces the window as it does for any other
    /// jump: one fetch path, asked for by two keys.
    #[test]
    fn a_reply_jump_reaches_the_network_and_replaces_the_window() {
        let mut app = app_with_unread_out_of_reach(2);
        let quotes: Vec<Message> = messages(CHAT, 1..=8)
            .into_iter()
            .map(|mut message| {
                message.reply_to = Some(19);
                message
            })
            .collect();
        app.apply_latest(quotes);
        for key in [KeyCode::Char('g'), KeyCode::Char('d')] {
            app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
        }

        let jump = Jump {
            peer_id: CHAT,
            target_id: 19,
            kind: JumpKind::Reply,
        };
        assert_eq!(app.pending_jump(), Some(jump));
        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Jump(jump),
            "a reply the client does not hold is a fetch like any other"
        );

        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        assert_eq!(
            app.conversation.conversation.window.len(),
            5,
            "the window was replaced"
        );
        assert_eq!(
            app.conversation
                .conversation
                .window
                .get(app.conversation.vim.cursor())
                .map(|message| message.id),
            Some(19),
            "and the reader is on the message that was quoted"
        );
    }

    /// `Ctrl-o` after a jump that replaced the window is a fetch like any
    /// other: the mark it walks to is a message the window no longer holds, so
    /// the page has to come back for it.
    #[test]
    fn a_back_jump_reaches_the_network_and_lands() {
        let mut app = app_with_unread_out_of_reach(2);
        let quotes: Vec<Message> = messages(CHAT, 1..=8)
            .into_iter()
            .map(|mut message| {
                message.reply_to = Some(19);
                message
            })
            .collect();
        app.apply_latest(quotes);
        for key in [KeyCode::Char('g'), KeyCode::Char('d')] {
            app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
        }
        let replied = app
            .pending_jump()
            .expect("the reader asked to be taken to the message it quoted");
        apply(
            &mut app,
            &mut State {
                history: opened(CHAT),
                ..State::default()
            },
            Event::Jumped {
                jump: replied,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));

        let back = Jump {
            peer_id: CHAT,
            target_id: 8,
            kind: JumpKind::Back,
        };
        assert_eq!(
            app.pending_jump(),
            Some(back),
            "the message the reader left is not in the window that replaced it"
        );
        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Jump(back),
            "so the page around it is fetched like any other jump's"
        );

        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump: back,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 1..=8))),
            },
        );

        assert_eq!(
            app.conversation
                .conversation
                .window
                .get(app.conversation.vim.cursor())
                .map(|message| message.id),
            Some(8),
            "and the reader is back on the message they left"
        );
        assert_eq!(app.pending_jump(), None);
    }

    /// A day or date jump is a place the window does not hold, so it travels like
    /// any other jump — the difference is the anchor: the target day's first unix
    /// second in place of a message id, and a kind that says which reading applies,
    /// which is what the request is dispatched on.
    #[test]
    fn a_date_jump_is_asked_for_with_its_day() {
        const DAY: i64 = 1_700_000_000;

        let mut app = app_with_unread_out_of_reach(2);
        let jump = Jump {
            peer_id: CHAT,
            target_id: DAY,
            kind: JumpKind::Date,
        };
        app.set_jump(Some(jump));

        assert_eq!(
            app.pending_jump(),
            Some(jump),
            "the reader asked for a day, not a message"
        );
        assert_eq!(app.jump_label(), JUMP_DAY_LABEL);
        assert_eq!(
            wanted(&app, opened(CHAT), Instant::now()),
            Wanted::Jump(jump),
            "and the request carries the day, outranking paging like every other jump"
        );
    }

    /// A page around a day replaces the window rather than extending it, and the
    /// jump is over: the day-anchored fetch is the same landing path a message id
    /// takes, told to the same cursor.
    #[test]
    fn a_date_jump_page_replaces_the_window_and_ends_the_jump() {
        const DAY: i64 = 1_700_000_000;

        let mut app = app_with_unread_out_of_reach(2);
        let jump = Jump {
            peer_id: CHAT,
            target_id: DAY,
            kind: JumpKind::Date,
        };
        app.set_jump(Some(jump));
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        assert_eq!(
            app.conversation.conversation.window.len(),
            5,
            "the window was replaced by the page the day's fetch returned"
        );
        let landed = app
            .conversation
            .conversation
            .window
            .get(app.conversation.vim.cursor())
            .map(|message| message.id);
        assert!(
            matches!(landed, Some(16..=20)),
            "the cursor was placed on a message of the page, got {landed:?}"
        );
        assert_eq!(app.pending_jump(), None, "and the jump is over");
        assert!(
            state.history.jump.is_none(),
            "the in-flight mark is cleared too, or the driver would ask again"
        );
        assert_eq!(
            state
                .history
                .cursor
                .and_then(|cursor| cursor.oldest_loaded_id()),
            Some(16),
            "the cursor counts from the window that replaced the old one"
        );
    }

    /// A date jump's landing is the first message **at or after** the day, not
    /// the page's first row: the page straddles the day, and only a day-precise
    /// landing puts the cursor on the message the jump asked for rather than on
    /// an older one the fetch happened to include.
    #[test]
    fn a_date_jump_lands_on_the_first_message_of_the_day() {
        fn on(id: i64, (year, month, day): (i64, u32, u32)) -> Message {
            Message {
                id,
                chat_id: CHAT,
                text: Cow::Borrowed("text"),
                timestamp: tui::date::days_from_civil(tui::date::CivilDate { year, month, day })
                    * 86_400,
                status: MessageStatus::Received,
                is_outgoing: false,
                reply_to: None,
                media: None,
                is_service: false,
                media_id: None,
            }
        }

        let mut app = app_with_a_conversation(CHAT, 8);
        let day = tui::date::days_from_civil(tui::date::CivilDate {
            year: 2024,
            month: 10,
            day: 26,
        });
        let jump = Jump {
            peer_id: CHAT,
            target_id: tui::date::day_start(day, 0),
            kind: JumpKind::Date,
        };
        app.set_jump(Some(jump));

        // A page that straddles the day: two messages the day before it and two
        // on the day after it.
        let page = vec![
            on(1, (2024, 10, 25)),
            on(2, (2024, 10, 25)),
            on(3, (2024, 10, 27)),
            on(4, (2024, 10, 27)),
        ];
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(page)),
            },
        );

        assert_eq!(
            app.conversation
                .conversation
                .window
                .get(app.conversation.vim.cursor())
                .map(|message| message.id),
            Some(3),
            "the first message on or after the target day, not the page's first row"
        );
    }

    /// However a date jump ended, it is over: a failure must not leave the key
    /// wedged, exactly as for a message jump.
    #[test]
    fn a_failed_date_jump_leaves_the_key_free() {
        const DAY: i64 = 1_700_000_000;

        let mut app = app_with_unread_out_of_reach(2);
        let jump = Jump {
            peer_id: CHAT,
            target_id: DAY,
            kind: JumpKind::Date,
        };
        app.set_jump(Some(jump));
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.ui.status.contains("history:"),
            "got {:?}",
            app.ui.status
        );
        assert_eq!(
            app.pending_jump(),
            None,
            "asking again is one keystroke away, and a wedged key is not"
        );
        assert!(state.history.jump.is_none());
        assert_eq!(
            app.conversation.conversation.window.len(),
            8,
            "and the reader stayed where they were"
        );
    }

    /// A jump's answer is reported to the cursor the conversation is described
    /// by, so it waits behind the first page rather than beside it.
    #[test]
    fn a_jump_waits_until_the_conversation_has_a_cursor() {
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);

        assert_eq!(
            wanted(&app, History::default(), Instant::now()),
            Wanted::Latest(CHAT)
        );
    }

    #[test]
    fn a_fetch_that_failed_holds_every_direction_until_its_backoff_passes() {
        let mut app = app_with_a_conversation(CHAT, 40);
        scroll_up(&mut app, 39);
        let now = Instant::now();

        let holding = History {
            cursor: Some(HistoryCursor::new(CHAT)),
            jump: None,
            retry_at: Some(now + RETRY),
            retry_peer: None,
            full: false,
        };
        assert_eq!(wanted(&app, holding, now), Wanted::Nothing);

        assert_eq!(
            wanted(&app, holding, now + RETRY),
            Wanted::Page(FetchDirection::Older, HistoryCursor::new(CHAT)),
            "and asks again once it has"
        );
    }

    // ---- what an idle arrival waits on ----------------------------------
    //
    // Triage (CUR-330 STAGE-01). A live arrival in the open conversation reaches
    // the screen through `Event::Update` alone: `apply` appends it to the window
    // whatever the cursor, the backoff or the client say. `wanted` is never
    // consulted for it. So an idle arrival fails only when the feed is not
    // delivering it, and the suppressions below are the ones that stop a
    // *fetch* (the open-time refetch, the only recovery for what the feed missed).

    /// Two chats, the first open with its window holding `1..=count`.
    fn two_chats_open_on_first(count: i64) -> App {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(0);
        app.apply_latest(messages(CHAT, 1..=count));
        app
    }

    /// Idle at the newest page, `wanted` asks for nothing: the feed is the only
    /// thing that brings a message in, by design. An arrival that the feed
    /// delivers lands in the window, and nothing is requested for it.
    #[test]
    fn an_idle_arrival_is_delivered_by_the_feed_and_nothing_is_asked_for() {
        let mut app = app_with_a_conversation(CHAT, 40);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 41..=41).remove(0))),
        );

        assert_eq!(window_ids(&app).last(), Some(&41), "the feed delivered it");
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Nothing,
            "so the idle screen owes no page: wanted() is feed-only at idle"
        );
    }

    /// A held backoff stops fetches, not arrivals: `retry_at` is consulted by
    /// `wanted` alone, so a feed arrival lands while every direction is held.
    #[test]
    fn a_feed_arrival_lands_while_a_fetch_is_held_by_its_backoff() {
        let mut app = app_with_a_conversation(CHAT, 40);
        let now = Instant::now();
        let holding = History {
            retry_at: Some(now + RETRY),
            ..opened(CHAT)
        };
        let mut state = State {
            history: holding,
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 41..=41).remove(0))),
        );

        assert_eq!(window_ids(&app).last(), Some(&41));
        assert_eq!(
            wanted(&app, holding, now),
            Wanted::Nothing,
            "the backoff holds the fetch, which is what the reader's refetch waits on"
        );
    }

    /// Suppression cause: `retry_at` backoff after a failed newest page. The
    /// status the reader sees is the `history:` sentence, the cursor is cleared,
    /// and the open is re-asked only once the backoff has passed.
    #[test]
    fn a_failed_open_holds_the_refetch_until_its_backoff_passes_and_says_so() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        let at = state
            .history
            .retry_at
            .expect("a failed newest page sets a backoff");
        assert!(app.status_text().starts_with("history:"));
        assert_eq!(state.history.cursor, None);
        let just_before = at
            .checked_sub(Duration::from_millis(1))
            .expect("a backoff is longer than a millisecond");
        assert_eq!(
            wanted(&app, state.history, just_before),
            Wanted::Nothing,
            "held while the backoff runs"
        );
        assert_eq!(
            wanted(&app, state.history, at),
            Wanted::Latest(CHAT),
            "and the open is asked for again once it has passed"
        );
    }

    /// The hold is for the conversation whose newest page failed. Another
    /// conversation opened during it is owed its own newest page now: the hold
    /// would leave its window empty for as long as the other one's backoff runs
    /// (Telegram's flood wait, when it gave one), and back on the failed one it
    /// still holds.
    #[test]
    fn a_failed_open_holds_its_own_conversation_and_no_other() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        let now = Instant::now();
        app.select_chat(1);
        assert_eq!(
            wanted(&app, state.history, now),
            Wanted::Latest(CHAT + 1),
            "the other conversation is not held by the failure"
        );

        app.select_chat(0);
        assert_eq!(
            wanted(&app, state.history, now),
            Wanted::Nothing,
            "and the failed one still is"
        );
    }

    /// Suppression cause: no client. `wanted` does ask for the newest page, but
    /// `drive` returns before it is carried: nothing is sent, nothing is in
    /// flight, and the cursor stays unset for the client that comes up.
    #[test]
    fn an_open_with_no_client_is_owed_its_newest_page_and_asks_for_none() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);
        let mut state = State::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        drive(&mut app, &mut state, &tx);

        assert!(rx.try_recv().is_err(), "no client, so no request");
        assert!(!app.is_fetching(FetchDirection::Latest));
        assert_eq!(state.history.cursor, None);
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Latest(CHAT),
            "the newest page is still owed, to whichever client comes up"
        );
    }

    /// Suppression cause: the feed ended. No feed means no arrival, and the
    /// screen says `reconnecting` with no client to ask. The idle view still
    /// asks for nothing.
    #[test]
    fn a_feed_end_says_reconnecting_and_asks_for_nothing_while_no_client_is_up() {
        let mut app = app_with_a_conversation(CHAT, 40);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert_eq!(app.connection(), ConnectionState::Reconnecting);
        assert_eq!(app.status_text(), "reconnecting");
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Nothing,
            "idle at the newest page"
        );
        assert!(rx.try_recv().is_err());
    }

    /// Suppression cause: offline. A chat opened while offline is owed its
    /// newest page and gets nothing from the wire; the status says `offline:`.
    #[test]
    fn an_offline_open_is_owed_its_newest_page_and_the_status_says_offline() {
        let mut app = two_chats_open_on_first(40);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("no route to the datacenter")),
        );
        app.select_chat(1);
        drive(&mut app, &mut state, &tx);

        assert!(rx.try_recv().is_err(), "nothing is requested offline");
        assert_eq!(app.connection(), ConnectionState::Offline);
        assert!(app.status_text().starts_with("offline:"));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Latest(CHAT + 1),
            "still owed, to the client that comes back"
        );
    }

    // ---- live read receipts reach the watermark -------------------------

    /// The receipt half of the live path that `net` owns: a `ReadReceipt` on
    /// the feed moves the open conversation's watermark, monotonically, and
    /// leaves the reader's own read marker (`read_acked`) alone.
    #[test]
    fn a_live_read_receipt_moves_the_open_watermark_monotonically() {
        let mut app = app_with_a_conversation(CHAT, 40);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::ReadReceipt {
                chat_id: CHAT,
                max_id: 30,
            }),
        );
        assert_eq!(
            app.conversation.conversation.read_watermark(),
            Some(30),
            "the peer read up to 30"
        );

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::ReadReceipt {
                chat_id: CHAT,
                max_id: 25,
            }),
        );
        assert_eq!(
            app.conversation.conversation.read_watermark(),
            Some(30),
            "a late, lower receipt cannot take the read back"
        );
        assert_eq!(state.read_acked, None, "a receipt is not our marker");
    }

    /// A receipt for a conversation that is not open is recorded, not dropped,
    /// and it is restored when that conversation is opened in this session. It
    /// does not reach the open view's watermark.
    #[test]
    fn a_receipt_for_a_closed_conversation_is_kept_for_its_next_open() {
        let mut app = two_chats_open_on_first(40);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::ReadReceipt {
                chat_id: CHAT + 1,
                max_id: 12,
            }),
        );
        assert_eq!(
            app.conversation.conversation.read_watermark(),
            None,
            "the open view is not the conversation the receipt names"
        );

        app.select_chat(1);
        assert_eq!(
            app.conversation.conversation.read_watermark(),
            Some(12),
            "restored from the receipt the feed delivered while it was closed"
        );
    }

    // ---- a chat-list refresh recovers a missed read ---------------------

    /// A chat-list refresh carries each conversation's outgoing read position, so
    /// a read the feed never delivered reaches the watermark with no receipt in
    /// flight, and is what the next launch restores.
    #[test]
    fn a_list_refresh_recovers_a_missed_read_into_the_record() {
        let mut app = app_with_a_conversation(CHAT, 40);
        let mut listed = chat(CHAT);
        listed.read_outbox_max_id = Some(30);

        app.record_read_positions(&[listed]);

        assert_eq!(
            app.conversation.conversation.read_watermark(),
            Some(30),
            "the open view takes the position the list reported"
        );
        assert_eq!(app.drafts.recent_read_marks(32), vec![(CHAT, 30)]);
    }

    /// A stale list cannot take a reading back: a position below the one already
    /// recorded, from a live receipt or an earlier list, moves nothing.
    #[test]
    fn a_stale_list_never_moves_a_mark_backwards() {
        let mut app = app_with_a_conversation(CHAT, 40);
        app.drafts.restore_read_marks(vec![(CHAT, 50)]);
        let mut stale = chat(CHAT);
        stale.read_outbox_max_id = Some(30);

        app.record_read_positions(&[stale]);

        assert_eq!(app.drafts.recent_read_marks(32), vec![(CHAT, 50)]);
        assert_eq!(
            app.conversation.conversation.read_watermark(),
            Some(50),
            "the open view shows the record, not the stale figure"
        );
    }

    /// A list refresh is not a read by this account: it leaves the peer's unread
    /// counts as the list reported them.
    #[test]
    fn a_list_refresh_does_not_clear_own_unread_counts() {
        let mut app = app_with_a_conversation(CHAT, 40);
        let mut listed = chat(CHAT);
        listed.unread_count = 3;
        listed.read_outbox_max_id = Some(30);
        app.set_chats(vec![listed.clone()]);

        app.record_read_positions(&[listed]);

        assert_eq!(app.chats()[0].unread_count, 3);
    }

    /// The list is newest first and the persisted window keeps the most recently
    /// moved marks, so the most recent conversation is the one recorded last.
    #[test]
    fn the_newest_conversation_keeps_its_mark_in_the_persisted_window() {
        let mut app = App::new();
        let listed: Vec<Chat> = [(1, 10), (2, 20), (3, 30)]
            .into_iter()
            .map(|(id, read)| {
                let mut c = chat(id);
                c.read_outbox_max_id = Some(read);
                c
            })
            .collect();

        app.record_read_positions(&listed);

        assert_eq!(
            app.drafts.recent_read_marks(1),
            vec![(1, 10)],
            "the first, newest conversation outlasts the older ones"
        );
    }

    /// A list for another account does not adopt marks stored for the one before
    /// it: the launch gate drops a file tagged for another account, so the stored
    /// figure is never restored, and the refresh records only what its own list
    /// reports.
    #[test]
    fn a_list_for_another_account_does_not_adopt_stored_marks() {
        let mut app = App::new();
        if crate::draft_store::drafts_acceptable(Some("+1 previous"), Some("+1 current")) {
            app.drafts.restore_read_marks(vec![(CHAT, 50)]);
        }
        let mut listed = chat(CHAT);
        listed.read_outbox_max_id = Some(12);

        app.record_read_positions(&[listed]);

        assert_eq!(
            app.drafts.recent_read_marks(32),
            vec![(CHAT, 12)],
            "the other account's 50 was never adopted, so this list's 12 is the record"
        );
    }

    // ---- marking a conversation read on open ----------------------------

    /// An application with the conversation open, its list entry showing
    /// `unread` messages up to `last`, and a few messages in the window.
    fn listed(unread: u32, last: Option<i64>) -> App {
        let mut app = App::new();
        let mut conversation = chat(CHAT);
        conversation.unread_count = unread;
        conversation.last_message_id = last;
        app.set_chats(vec![conversation]);
        app.select_chat(0);
        app.apply_latest(messages(CHAT, 1..=3));
        app
    }

    #[test]
    fn an_open_conversation_with_unread_messages_is_read_up_to_its_newest() {
        assert_eq!(
            read_target(&listed(2, Some(20)), &State::default()),
            Some((CHAT, 20))
        );
    }

    fn receipt_mode(mode: &str) -> State {
        State {
            cfg: Some(Config {
                read_receipts: mode.to_owned(),
                ..Config::default()
            }),
            ..State::default()
        }
    }

    #[test]
    fn read_receipt_modes_can_suppress_open_and_arrival_markers() {
        for mode in ["on-send", "off"] {
            let mut app = listed(2, Some(20));
            let mut state = receipt_mode(mode);
            assert_eq!(latest_read(&app, &mut state), None, "{mode}");

            apply(
                &mut app,
                &mut state,
                Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
            );

            assert!(state.read_owed.is_empty(), "{mode}");
            assert_eq!(app.chats()[0].unread_count, 3, "{mode}");

            if mode == "off" {
                apply(
                    &mut app,
                    &mut state,
                    Event::Sent {
                        generation: 0,
                        chat_id: CHAT,
                        temp_id: -1,
                        result: Ok(messages(CHAT, 22..=22).remove(0)),
                    },
                );
                assert_eq!(sent_read_targets(&app, &mut state).count(), 0);
                assert!(state.read_owed.is_empty());
                assert_eq!(app.chats()[0].unread_count, 3);
            }
        }
    }

    #[test]
    fn read_receipt_on_send_is_owed_for_a_success_in_the_open_chat() {
        let mut app = listed(2, Some(20));
        let mut state = receipt_mode("on-send");

        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                result: Ok(messages(CHAT, 21..=21).remove(0)),
            },
        );

        assert_eq!(latest_read(&app, &mut state), None);
        assert_eq!(
            sent_read_targets(&app, &mut state).collect::<Vec<_>>(),
            vec![(CHAT, 20)]
        );
    }

    #[test]
    fn read_receipt_on_send_uses_the_destinations_after_switching_chats() {
        let mut app = listed(2, Some(20));
        let source = CHAT + 1;
        let destination = CHAT + 2;
        let mut chats = app.chats().to_vec();
        for (id, newest) in [(source, 40), (destination, 50)] {
            let mut entry = chat(id);
            entry.unread_count = 2;
            entry.last_message_id = Some(newest);
            chats.push(entry);
        }
        app.set_chats(chats);
        app.focus.reported = true;
        app.focus.focused = false;
        let mut state = receipt_mode("on-send");
        state.outbox_in_flight = Some((source, -1));

        apply(
            &mut app,
            &mut state,
            Event::OutboxSent {
                generation: 0,
                chat_id: source,
                temp_id: -1,
                result: Ok(messages(source, 41..=41).remove(0)),
            },
        );
        apply(
            &mut app,
            &mut state,
            Event::Forwarded {
                generation: 0,
                chat_id: source,
                dest_chat_id: destination,
                requested: 1,
                result: Ok(1),
            },
        );

        assert_eq!(sent_read_targets(&app, &mut state).count(), 0);
        assert_eq!(state.read_owed, HashSet::from([source, destination]));
        app.focus.focused = true;
        assert_eq!(app.conversation.conversation.window.chat_id, CHAT);
        assert_eq!(
            sent_read_targets(&app, &mut state).collect::<HashSet<_>>(),
            HashSet::from([(source, 40), (destination, 50)])
        );
        assert_eq!(sent_read_targets(&app, &mut state).count(), 0);
    }

    #[test]
    fn read_receipt_events_from_a_previous_account_do_not_change_unread_state() {
        let mut app = listed(2, Some(20));
        let mut state = receipt_mode("on-send");
        state.outbox_generation = 1;

        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                result: Ok(messages(CHAT, 21..=21).remove(0)),
            },
        );
        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: CHAT,
                max_id: 20,
            },
        );

        assert!(state.read_owed.is_empty());
        assert_eq!(state.read_acked, None);
        assert_eq!(app.chats()[0].unread_count, 2);
    }

    #[test]
    fn an_already_read_conversation_sends_nothing() {
        assert_eq!(read_target(&listed(0, Some(20)), &State::default()), None);
    }

    #[test]
    fn an_open_conversation_with_only_a_manual_mark_is_read() {
        let mut app = listed(0, Some(20));
        app.set_unread_mark(CHAT, true);
        assert_eq!(read_target(&app, &State::default()), Some((CHAT, 20)));

        apply(
            &mut app,
            &mut State::default(),
            Event::ReadMarked {
                generation: 0,
                chat_id: CHAT,
                max_id: 20,
            },
        );

        assert!(!app.chats()[0].unread_mark);
    }

    #[test]
    fn nothing_is_sent_without_a_real_message_to_read_up_to() {
        for last in [None, Some(0), Some(-1)] {
            assert_eq!(
                read_target(&listed(2, last), &State::default()),
                None,
                "last_message_id {last:?}"
            );
        }
    }

    #[test]
    fn nothing_is_sent_while_no_conversation_is_open() {
        assert_eq!(read_target(&App::new(), &State::default()), None);
    }

    #[test]
    fn a_ceiling_already_accepted_is_not_sent_again() {
        let app = listed(2, Some(20));
        let acked = State {
            read_acked: Some((CHAT, 20)),
            ..State::default()
        };
        assert_eq!(read_target(&app, &acked), None);

        let older = State {
            read_acked: Some((CHAT, 19)),
            ..State::default()
        };
        assert_eq!(read_target(&app, &older), Some((CHAT, 20)));
    }

    #[test]
    fn an_accepted_marker_clears_the_count_and_is_recorded() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: CHAT,
                max_id: 20,
            },
        );

        assert_eq!(app.chats()[0].unread_count, 0);
        assert_eq!(state.read_acked, Some((CHAT, 20)));
        assert_eq!(read_target(&app, &state), None);
    }

    #[test]
    fn a_refused_marker_leaves_the_count_for_the_next_open() {
        // A refusal sends no event, so nothing is applied: the count and the
        // record are what they were, and the next open asks again.
        let app = listed(2, Some(20));
        let state = State::default();

        assert_eq!(app.chats()[0].unread_count, 2);
        assert_eq!(state.read_acked, None);
        assert_eq!(read_target(&app, &state), Some((CHAT, 20)));
    }

    #[test]
    fn an_open_with_no_client_sends_nothing_and_leaves_the_cursor_for_the_client() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        drive(&mut app, &mut state, &tx);

        assert!(rx.try_recv().is_err(), "nothing is sent with no client");
        assert_eq!(app.chats()[0].unread_count, 2);
        assert!(state.history.cursor.is_none());
    }

    #[test]
    fn an_arrival_in_the_open_conversation_asks_for_its_newest_again() {
        let mut app = listed(0, Some(3));
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 4..=4).remove(0))),
        );

        assert_eq!(state.read_owed, HashSet::from([CHAT]));
        assert_eq!(read_target(&app, &state), Some((CHAT, 4)));
    }

    #[test]
    fn a_second_identical_arrival_is_deduped_once_the_first_is_accepted() {
        let mut app = listed(0, Some(3));
        let mut state = State::default();
        let arrival = || Event::Update(UpdateEvent::NewMessage(messages(CHAT, 4..=4).remove(0)));

        apply(&mut app, &mut state, arrival());
        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: CHAT,
                max_id: 4,
            },
        );
        apply(&mut app, &mut state, arrival());

        assert_eq!(state.read_owed, HashSet::from([CHAT]));
        assert_eq!(read_target(&app, &state), None);
    }

    #[test]
    fn an_arrival_in_another_conversation_leaves_the_open_one_alone() {
        let mut app = listed(0, Some(3));
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT + 1, 4..=4).remove(0))),
        );

        assert!(state.read_owed.is_empty());
        assert_eq!(read_target(&app, &state), None);
    }

    /// Shows `CHAT`'s card over the open conversation, as the chat list does when
    /// the highlight stops on the chat that is already open.
    fn card_over_the_open_chat(app: &mut App) {
        app.ui.pane = tui::app::Pane::Profile(tui::app::ProfileId::User(CHAT));
    }

    #[test]
    fn a_card_only_show_marks_nothing_and_keeps_the_count_until_confirm() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        card_over_the_open_chat(&mut app);

        assert_eq!(
            read_target(&app, &state),
            None,
            "the card alone asks for nothing"
        );

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );

        assert_eq!(
            state.read_owed,
            HashSet::from([CHAT]),
            "the arrival is kept, not spent on a refused marker"
        );
        assert_eq!(read_target(&app, &state), None);
        assert_eq!(
            app.chats()[0].unread_count,
            3,
            "the arrival is counted, not read"
        );

        // Backing out of the card puts the conversation back on show, and the
        // arrival it was owed is then the marker's to ask for.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(read_target(&app, &state), Some((CHAT, 21)));
    }

    #[test]
    fn confirming_the_card_marks_the_conversation_as_an_open_does() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        card_over_the_open_chat(&mut app);

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.ui.pane, tui::app::Pane::Conversation);
        assert_eq!(app.conversation.conversation.window.chat_id, CHAT);
        assert_eq!(read_target(&app, &state), Some((CHAT, 20)));

        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: CHAT,
                max_id: 20,
            },
        );
        assert_eq!(app.chats()[0].unread_count, 0);
    }

    #[test]
    fn confirming_after_an_arrival_marks_once_with_the_newest_message() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        card_over_the_open_chat(&mut app);
        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            read_target(&app, &state),
            Some((CHAT, 21)),
            "the confirm asks for the newest message, once"
        );

        apply(
            &mut app,
            &mut state,
            Event::ReadMarked {
                generation: 0,
                chat_id: CHAT,
                max_id: 21,
            },
        );

        assert_eq!(app.chats()[0].unread_count, 0);
        assert_eq!(
            read_target(&app, &state),
            None,
            "a second drive after the single accepted marker sends nothing"
        );
    }

    #[test]
    fn an_arrival_with_no_client_sends_nothing_and_is_not_carried_forward() {
        let mut app = listed(0, Some(3));
        let mut state = State::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 4..=4).remove(0))),
        );
        drive(&mut app, &mut state, &tx);

        assert!(rx.try_recv().is_err(), "nothing is sent with no client");
        assert!(state.read_owed.is_empty(), "the flag is taken on the pass");
    }

    #[test]
    fn a_pass_under_the_open_chats_own_card_keeps_the_arrival_owed() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        card_over_the_open_chat(&mut app);
        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );

        drive(&mut app, &mut state, &tx);

        assert!(rx.try_recv().is_err(), "the card sends no marker");
        assert_eq!(
            state.read_owed,
            HashSet::from([CHAT]),
            "a pass under the card does not spend the arrival"
        );
    }

    #[test]
    fn a_latest_under_a_card_owes_its_read_marker_to_the_pass_after_back() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        card_over_the_open_chat(&mut app);

        assert_eq!(latest_read(&app, &mut state), None, "the card refuses it");
        assert_eq!(state.read_owed, HashSet::from([CHAT]), "the marker is owed");

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // The pass after backing out: the arrival gating drive uses.
        let arrived =
            !card_covers_conversation(&app) && !std::mem::take(&mut state.read_owed).is_empty();
        assert!(arrived);
        assert_eq!(read_target(&app, &state), Some((CHAT, 20)));
    }

    #[test]
    fn a_latest_with_no_card_asks_now_and_owes_nothing() {
        let app = listed(2, Some(20));
        let mut state = State::default();

        assert_eq!(latest_read(&app, &mut state), Some((CHAT, 20)));
        assert!(state.read_owed.is_empty());
    }

    #[test]
    fn a_reported_unfocused_terminal_refuses_the_marker_for_an_open() {
        let mut app = listed(2, Some(20));
        app.focus.reported = true;
        app.focus.focused = false;
        let state = State::default();

        assert_eq!(
            read_target(&app, &state),
            None,
            "a blurred terminal withholds the marker"
        );
    }

    #[test]
    fn the_marker_a_blur_withheld_is_owed_and_taken_on_the_first_focused_pass() {
        let mut app = listed(2, Some(20));
        app.focus.reported = true;
        app.focus.focused = false;
        let mut state = State::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );
        drive(&mut app, &mut state, &tx);

        assert_eq!(read_target(&app, &state), None, "the blur refuses it");
        assert_eq!(
            state.read_owed,
            HashSet::from([CHAT]),
            "a blurred pass does not spend it"
        );

        app.focus.focused = true;
        assert_eq!(read_target(&app, &state), Some((CHAT, 21)));

        drive(&mut app, &mut state, &tx);
        assert!(state.read_owed.is_empty(), "the flag is taken on the pass");
    }

    #[test]
    fn a_key_after_a_lost_gain_lets_the_marker_through() {
        let mut app = listed(2, Some(20));
        app.focus.reported = true;
        app.focus.focused = false;
        let mut state = State::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );
        drive(&mut app, &mut state, &tx);

        assert_eq!(read_target(&app, &state), None, "the blur refuses it");
        assert_eq!(
            state.read_owed,
            HashSet::from([CHAT]),
            "a blurred pass does not spend it"
        );

        app.focus.key_proves_focus();
        assert_eq!(read_target(&app, &state), Some((CHAT, 21)));

        drive(&mut app, &mut state, &tx);
        assert!(state.read_owed.is_empty(), "the key lets the pass take it");
    }

    #[test]
    fn an_unreported_terminal_still_marks_an_arrival_read() {
        let mut app = listed(2, Some(20));
        let mut state = State::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );
        drive(&mut app, &mut state, &tx);

        assert!(state.read_owed.is_empty(), "the flag is taken on the pass");
        assert_eq!(read_target(&app, &state), Some((CHAT, 21)));
    }

    #[test]
    fn a_latest_page_on_a_blurred_terminal_owes_its_marker() {
        let mut app = listed(2, Some(20));
        app.focus.reported = true;
        app.focus.focused = false;
        let mut state = State::default();

        assert_eq!(latest_read(&app, &mut state), None, "the blur refuses it");
        assert_eq!(state.read_owed, HashSet::from([CHAT]), "the marker is owed");

        app.focus.focused = true;

        // Stands in for a focused pass after focus returns.
        let arrived =
            !card_covers_conversation(&app) && !std::mem::take(&mut state.read_owed).is_empty();
        assert!(arrived);
        assert_eq!(read_target(&app, &state), Some((CHAT, 20)));
    }

    #[test]
    fn a_card_over_a_blurred_terminal_neither_sends_nor_loses_the_marker() {
        let mut app = listed(2, Some(20));
        app.focus.reported = true;
        app.focus.focused = false;
        card_over_the_open_chat(&mut app);
        let mut state = State::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 21..=21).remove(0))),
        );
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            state.read_owed,
            HashSet::from([CHAT]),
            "owed under card and blur"
        );

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            state.read_owed,
            HashSet::from([CHAT]),
            "backing out of the card while blurred keeps the marker owed"
        );
        assert_eq!(read_target(&app, &state), None);

        app.focus.focused = true;
        assert_eq!(read_target(&app, &state), Some((CHAT, 21)));
        drive(&mut app, &mut state, &tx);

        assert!(
            state.read_owed.is_empty(),
            "the first focused pass takes the marker"
        );
    }

    #[test]
    fn a_focused_terminal_still_marks_the_open_conversation_read() {
        let mut app = listed(2, Some(20));
        app.focus.reported = true;
        app.focus.focused = true;

        assert_eq!(read_target(&app, &State::default()), Some((CHAT, 20)));
    }

    #[test]
    fn focus_withholds_read_only_after_a_reported_blur() {
        for (reported, focused, expected) in [
            (false, true, false),
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let mut app = App::new();
            app.focus.reported = reported;
            app.focus.focused = focused;
            assert_eq!(
                focus_withholds_read(&app),
                expected,
                "reported={reported}, focused={focused}"
            );
        }
    }

    // ---- what a failure costs -------------------------------------------

    #[test]
    fn telegram_s_own_answer_is_what_a_flood_wait_waits_for() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(31),
        }));

        assert_eq!(backoff(&error), Duration::from_secs(31));
    }

    /// A flood wait with no number is still a flood wait: the fixed backoff is
    /// the conservative answer rather than the immediate retry.
    #[test]
    fn a_flood_wait_without_a_number_still_waits() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: None,
        }));

        assert_eq!(backoff(&error), RETRY);
    }

    #[test]
    fn anything_else_waits_the_fixed_time() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Network(
            "connection reset".to_owned(),
        )));

        assert_eq!(backoff(&error), RETRY);
    }

    // ---- what a chat-list failure costs ----------------------------------

    #[test]
    fn a_chat_list_refusal_waits_what_telegram_asked_for() {
        let flood = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(31),
        }));

        assert_eq!(chat_list_retry(0, &flood), Some(Duration::from_secs(31)));
        assert_eq!(
            chat_list_retry(CHAT_LIST_ATTEMPTS - 1, &flood),
            Some(Duration::from_secs(31)),
            "the last attempt still gets its wait"
        );
    }

    #[test]
    fn a_chat_list_refusal_of_another_kind_waits_the_fixed_time() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Network(
            "connection reset".to_owned(),
        )));

        assert_eq!(chat_list_retry(1, &error), Some(RETRY));
    }

    /// The bound is what stops the retry; the delay is never consulted again
    /// once it is reached, however willing the error is to wait.
    #[test]
    fn a_chat_list_that_will_not_answer_stops_at_the_bound() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(31),
        }));

        assert_eq!(chat_list_retry(CHAT_LIST_ATTEMPTS, &error), None);
        assert_eq!(chat_list_retry(CHAT_LIST_ATTEMPTS + 1, &error), None);
    }

    // ---- what a feed failure costs -------------------------------------

    #[test]
    fn a_feed_refusal_waits_what_telegram_asked_for() {
        let flood = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(31),
        }));

        assert_eq!(feed_error_retry(0, &flood), Some(Duration::from_secs(31)));
        assert_eq!(
            feed_error_retry(CHAT_LIST_ATTEMPTS - 1, &flood),
            Some(Duration::from_secs(31)),
            "the last error still gets its wait"
        );
    }

    #[test]
    fn a_feed_refusal_of_another_kind_waits_the_fixed_time() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Network(
            "connection reset".to_owned(),
        )));

        assert_eq!(feed_error_retry(1, &error), Some(RETRY));
    }

    /// The bound is what stops the retry; the delay is never consulted again
    /// once it is reached, however willing the error is to wait.
    #[test]
    fn a_feed_that_will_not_answer_stops_at_the_bound() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(31),
        }));

        assert_eq!(feed_error_retry(CHAT_LIST_ATTEMPTS, &error), None);
        assert_eq!(feed_error_retry(CHAT_LIST_ATTEMPTS + 1, &error), None);
    }

    #[test]
    fn a_chat_list_being_retried_says_so_on_the_status_line() {
        let mut app = App::new();
        let mut state = State::default();
        app.flash("something went wrong");

        apply(
            &mut app,
            &mut state,
            Event::ChatListRetrying(ChatListRetry {
                reason: ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
                    code: 420,
                    name: "FLOOD_WAIT".to_owned(),
                    value: Some(31),
                })),
                delay: Duration::from_secs(31),
                attempt: 1,
                attempts: CHAT_LIST_ATTEMPTS,
            }),
        );

        assert!(
            app.ui.status.contains("31s") && app.ui.status.contains("1/3"),
            "got {:?}",
            app.ui.status
        );
        assert!(
            !app.expire_status(Instant::now() + Duration::from_secs(10)),
            "the sentence does not go away on its own: {:?}",
            app.ui.status
        );
    }

    /// The feed's wait names the same three things the launch's does: the
    /// reason, the wait, and the count. Persistent too — a flash deadline left
    /// over from something transient must not take it down on the next tick.
    #[test]
    fn a_feed_retry_says_so_on_the_status_line() {
        let mut app = App::new();
        let mut state = State::default();
        app.flash("something went wrong");

        apply(
            &mut app,
            &mut state,
            Event::FeedRetrying(FeedRetry {
                reason: ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
                    code: 420,
                    name: "FLOOD_WAIT".to_owned(),
                    value: Some(31),
                })),
                delay: Duration::from_secs(31),
                attempt: 1,
                attempts: CHAT_LIST_ATTEMPTS,
            }),
        );

        assert!(
            app.ui.status.contains("FLOOD_WAIT")
                && app.ui.status.contains("31s")
                && app.ui.status.contains("1/3"),
            "got {:?}",
            app.ui.status
        );
        assert!(
            !app.expire_status(Instant::now() + Duration::from_secs(10)),
            "the sentence does not go away on its own: {:?}",
            app.ui.status
        );
    }

    // ---- what a fetched list means --------------------------------------

    #[test]
    fn a_fetched_list_puts_the_reader_in_the_newest_conversation() {
        let mut app = App::new();

        open_first_chat(&mut app, vec![chat(CHAT), chat(CHAT + 1)]);

        assert_eq!(app.chats().len(), 2);
        assert_eq!(app.list.selected_chat, 0);
        assert_eq!(
            app.conversation.conversation.window.chat_id, CHAT,
            "the list is newest first, so the first entry is the one to open"
        );
        assert!(app.ui.status.contains('2'), "got {:?}", app.ui.status);
    }

    #[test]
    fn a_fetched_list_with_nobody_in_it_opens_nothing() {
        let mut app = App::new();

        open_first_chat(&mut app, Vec::new());

        assert!(app.chats().is_empty());
        assert_eq!(app.conversation.conversation.window.chat_id, 0);
    }

    /// The highlight moves on the keystroke, but the conversation it names is
    /// opened by the driver once the reader has stopped — and opening it has to
    /// forget the cursor, or the new conversation would be described by the old
    /// one's history and its first page would never be asked for.
    #[test]
    fn the_driver_opens_the_conversation_the_reader_stopped_on() {
        let mut app = app_with_unread_out_of_reach(2);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        // Off the chat list, onto the second conversation.
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));

        drive(&mut app, &mut state, &tx);
        assert_eq!(
            app.conversation.conversation.window.chat_id, CHAT,
            "the highlight has moved but the reader has not stopped"
        );

        std::thread::sleep(CHAT_SWITCH_DELAY);
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            app.ui.pane,
            tui::app::Pane::Profile(tui::app::ProfileId::User(CHAT + 1)),
            "the reader stopped on the second chat, so its card is shown"
        );
        assert_eq!(
            app.conversation.conversation.window.chat_id, CHAT,
            "and the conversation is left as it was: browsing does not open it"
        );

        drive(&mut app, &mut state, &tx);
        assert_ne!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Latest(CHAT + 1),
            "so nothing asks for the second chat's messages while only its card shows"
        );
    }

    // ---- what arrives ---------------------------------------------------

    #[test]
    fn an_older_page_lands_in_front_of_the_window() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        app.begin_fetch(FetchDirection::Older);

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Older,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, -1..=0))),
            },
        );

        assert_eq!(app.conversation.conversation.window.len(), 5);
        assert!(
            !app.is_fetching(FetchDirection::Older),
            "the direction is open again"
        );
    }

    /// A page around a message the reader asked for replaces the window rather
    /// than extending it, and the cursor is told so: it now describes the window
    /// that is on screen, not the one that was.
    #[test]
    fn a_page_around_a_jump_replaces_the_window() {
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);
        let jump = app
            .pending_jump()
            .expect("the reader asked to be taken to the unread messages");
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        assert_eq!(app.conversation.conversation.window.len(), 5);
        assert_eq!(
            app.conversation
                .conversation
                .window
                .get(app.conversation.vim.cursor())
                .map(|message| message.id),
            Some(19),
            "the reader is on the message the jump was for"
        );
        assert_eq!(app.pending_jump(), None, "and the jump is over");
        assert!(
            !app.conversation.conversation.window.exhausted_older
                && !app.conversation.conversation.window.exhausted_newer,
            "a window that jumped is surrounded by the unknown on both sides"
        );
        assert_eq!(
            state
                .history
                .cursor
                .and_then(|cursor| cursor.oldest_loaded_id()),
            Some(16),
            "the cursor counts from the window that replaced the old one"
        );
    }

    /// A page around a message the reader jumped to is archived even when the
    /// cache refuses it for being disjoint from its run: what was downloaded
    /// and viewed is stored, and still there after a restart.
    #[tokio::test]
    async fn a_disjoint_jump_page_is_archived() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);
        let jump = app
            .pending_jump()
            .expect("the reader asked to be taken to the unread messages");
        let mut state = caching_state(&path);
        state.remember_page(
            CHAT,
            &messages(CHAT, 301..=400),
            PageKind::Latest { whole: false },
        );
        persist(&mut state).await;

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );
        persist(&mut state).await;

        assert_eq!(
            HistoryFile::for_test(path).ranges(CHAT),
            vec![(16, 20), (301, 400)],
            "the jump page is stored beside the run it does not join"
        );
    }

    /// However a jump ended, it is over: a failure must not leave the key wedged,
    /// and it must not hold up the paging the reader did not interrupt.
    #[test]
    fn a_failed_jump_says_so_and_leaves_the_key_free() {
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);
        let jump = app
            .pending_jump()
            .expect("the reader asked to be taken to the unread messages");
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.ui.status.contains("history:"),
            "got {:?}",
            app.ui.status
        );
        assert_eq!(
            app.pending_jump(),
            None,
            "asking again is one keystroke away, and a wedged key is not"
        );
        assert!(state.history.jump.is_none());
        assert!(
            state.history.retry_at.is_none(),
            "nothing asks again on its own, so holding every direction would stall \
             the paging the reader did not interrupt"
        );
        assert_eq!(
            app.conversation.conversation.window.len(),
            8,
            "and the reader stayed where they were"
        );
    }

    /// A page for a conversation the reader has left: the window refuses it, and
    /// the cursor is not told about a page that did not land.
    #[test]
    fn a_jump_for_a_conversation_that_is_no_longer_open_is_dropped() {
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);
        let jump = app
            .pending_jump()
            .expect("the reader asked to be taken to the unread messages");
        app.select_chat(1);

        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        assert_eq!(
            state
                .history
                .cursor
                .and_then(|cursor| cursor.oldest_loaded_id()),
            None,
            "the cursor kept describing the conversation it was for"
        );
    }

    /// A jump the reader abandoned — `Esc`, not that any more — leaves the
    /// cursor describing what is still on screen.
    #[test]
    fn an_abandoned_jump_leaves_the_cursor_alone() {
        let mut app = app_with_unread_out_of_reach(2);
        ask_to_jump(&mut app);
        let jump = app
            .pending_jump()
            .expect("the reader asked to be taken to the unread messages");

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.pending_jump(), None);

        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        assert_eq!(
            app.conversation.conversation.window.len(),
            8,
            "the window kept what it had"
        );
        assert_eq!(
            state
                .history
                .cursor
                .and_then(|cursor| cursor.oldest_loaded_id()),
            None,
            "and the cursor was not told about a window that was never replaced"
        );
    }

    #[test]
    fn a_page_for_a_conversation_that_is_no_longer_open_is_dropped() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State {
            history: opened(CHAT + 1),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 1..=2))),
            },
        );

        assert_eq!(
            app.conversation.conversation.window.len(),
            3,
            "the window on show kept what it had"
        );
        assert_eq!(
            state.history.cursor.map(|cursor| cursor.peer_id()),
            Some(CHAT + 1),
            "and the cursor still describes the conversation it was for"
        );
    }

    #[test]
    fn a_failed_first_page_leaves_the_conversation_to_be_opened_again() {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.ui.status.contains("history:"),
            "got {:?}",
            app.ui.status
        );
        assert!(
            state.history.cursor.is_none(),
            "nothing was loaded, so the next pass opens the conversation again"
        );
        assert!(state.history.retry_at.is_some(), "but not immediately");
    }

    #[test]
    fn a_client_that_could_not_be_brought_up_says_so_on_the_status_line() {
        let mut app = App::new();
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!(
                "no telegram application credentials configured"
            )),
        );

        assert!(
            app.ui.status.starts_with("offline:") && app.ui.status.contains("credentials"),
            "got {:?}",
            app.ui.status
        );
    }

    /// The launch bring-up is counted as in flight before it is issued: the state
    /// that can bring the client up is built for exactly that bring-up.
    #[test]
    fn a_state_that_can_bring_the_client_up_starts_with_one_in_flight() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let state = State::new(
            Config::default(),
            std::path::PathBuf::from("televim.toml"),
            tx,
        );

        assert!(
            state.bringing_up,
            "a `:retry` before the launch answered would be a second client"
        );
    }

    /// Signing out removes the drafts file, best-effort: the words belong to
    /// the account that is leaving, and a failed delete still signs out.
    #[test]
    fn signing_out_removes_the_drafts_file() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let file = DraftFile::new(dir.path().join("televim.drafts.json"));
        file.save(&[(CHAT, "unsent".to_owned())], &[], Some("+1555"), &[]);
        assert!(dir.path().join("televim.drafts.json").exists());

        let mut app = app_with_a_conversation(CHAT, 2);
        app.drafts.restore_read_marks(vec![(CHAT, 2)]);
        let mut state = State::default();
        state.set_draft_file(file);
        apply_logged_out(&mut app, &mut state, Ok(()));

        assert!(
            !dir.path().join("televim.drafts.json").exists(),
            "the words went with the account"
        );
        assert!(
            app.drafts.recent_read_marks(32).is_empty(),
            "and so did the read positions, in memory as well as on disk"
        );
        assert_eq!(
            app.ui.status, "signed out",
            "and the sign-out itself is unaffected: {:?}",
            app.ui.status
        );
    }

    #[test]
    fn signing_out_keeps_a_foreign_drafts_file() {
        let dir = tempfile::tempdir().expect("scratch directory");
        let path = dir.path().join("televim.drafts.json");
        let raw = br#"{"version":2,"drafts":{"7":"future"}}"#;
        std::fs::write(&path, raw).expect("future file");
        let file = DraftFile::new(path.clone());
        file.load();
        assert!(file.foreign());
        let mut state = State::default();
        state.set_draft_file(file);
        let mut app = app_with_a_conversation(CHAT, 2);
        apply_logged_out(&mut app, &mut state, Ok(()));
        assert_eq!(std::fs::read(path).expect("future file remains"), raw);
        assert_eq!(app.ui.status, "signed out");
    }

    /// Signing out removes the archive and everything SQLite keeps beside it:
    /// the cached messages belong to the account that is leaving.
    #[test]
    fn signing_out_removes_the_history_file() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        HistoryFile::for_test(path.clone()).save(&HistoryCache::default(), Some("+1555"));
        let paths = archive_paths(&path);
        assert!(
            paths[0].exists() && paths[4].exists(),
            "the database and its salt were written before sign-out"
        );

        let mut app = app_with_a_conversation(CHAT, 2);
        let mut state = State::default();
        state.set_history_file(HistoryFile::for_test(path.clone()));
        apply_logged_out(&mut app, &mut state, Ok(()));

        assert!(
            paths.iter().all(|path| !path.exists()),
            "the archive, its WAL, shared memory, journal and salt went with the account"
        );
        assert_eq!(app.ui.status, "signed out");
    }

    // ---- the history cache ------------------------------------------------

    /// The archive and the four files SQLite and the salt writer keep beside
    /// it, in the order `HistoryFile::clear` removes them.
    fn archive_paths(legacy: &std::path::Path) -> Vec<std::path::PathBuf> {
        let db = legacy.with_extension("db");
        let name = db.file_name().expect("a file name").to_os_string();
        let sibling = |suffix: &str| {
            let mut name = name.clone();
            name.push(suffix);
            db.with_file_name(name)
        };
        vec![
            db.clone(),
            sibling("-wal"),
            sibling("-shm"),
            sibling("-journal"),
            sibling(".salt"),
        ]
    }

    /// A state with [`CHAT`] open and the history file at `path`.
    fn caching_state(path: &std::path::Path) -> State {
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        state.set_history_file(HistoryFile::for_test(path.to_path_buf()));
        state
    }

    /// A page of [`CHAT`] arriving the way the fetch sends it, asked of the
    /// feed that is up now.
    fn page_arrives(
        app: &mut App,
        state: &mut State,
        direction: FetchDirection,
        anchor: Option<i64>,
        page: Vec<Message>,
    ) {
        let generation = state.feed_generation;
        apply(
            app,
            state,
            Event::History {
                direction,
                anchor,
                cursor: HistoryCursor::new(CHAT),
                generation,
                result: Ok(history_page(page)),
            },
        );
    }

    fn reaction(emoticon: &str, count: u32) -> ReactionCount {
        ReactionCount {
            reaction: domain::message::Reaction::Emoticon(emoticon.to_owned()),
            count,
            chosen: false,
        }
    }

    /// A chat opened fresh learns about reactions from its first page: the counts
    /// travel with it, so the strip is drawn before any update arrives.
    #[test]
    fn a_fetched_page_seeds_the_reactions_it_carries() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(HistoryPage {
                    messages: messages(CHAT, 1..=3),
                    reactions: vec![(2, vec![reaction("👍", 3)])],
                    pinned: Vec::new(),
                }),
            },
        );

        assert_eq!(
            app.conversation.conversation.reactions(2),
            vec![reaction("👍", 3)],
            "the page's counts are on screen without waiting for an update"
        );
        assert!(
            app.conversation.conversation.reactions(1).is_empty(),
            "and a message the page says nothing about carries nothing"
        );
    }

    /// A page says which of its messages are pinned, so a chat opened fresh is
    /// marked before any pin update arrives — and an unpin never has to be
    /// replayed by a page, because a page can only add.
    #[test]
    fn a_fetched_page_seeds_the_pins_it_carries() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(HistoryPage {
                    messages: messages(CHAT, 1..=3),
                    reactions: Vec::new(),
                    pinned: vec![2],
                }),
            },
        );

        assert!(
            app.conversation.conversation.is_pinned(2),
            "the page's pinned message is marked without waiting for an update"
        );
        assert!(!app.conversation.conversation.is_pinned(1));
    }

    /// A page asked of a feed that has since ended knows nothing of what the
    /// reconnect missed, so it is dropped whole — its reaction counts with it.
    #[test]
    fn a_stale_page_seeds_no_reactions() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        // The page below was asked under generation 0, and the feed has moved on.
        state.feed_generation = 1;

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(HistoryPage {
                    messages: messages(CHAT, 1..=3),
                    reactions: vec![(2, vec![reaction("👍", 3)])],
                    pinned: Vec::new(),
                }),
            },
        );

        assert!(
            app.conversation.conversation.reactions(2).is_empty(),
            "a page the reconnect has overtaken must not seed a strip"
        );
        assert_eq!(app.conversation.conversation.window.len(), 0);
    }

    /// An instant a full window past every one this has handed out, so a pass
    /// that is not about the spacing is never held back by it.
    fn after_the_window() -> Instant {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        static STEPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let step = STEPS.fetch_add(1, Ordering::Relaxed) + 1;
        *BASE.get_or_init(Instant::now) + HISTORY_CACHE_WRITE_INTERVAL * 2 * step
    }

    /// What the loop does after the pass, waited out: the write is taken off
    /// the loop's thread, so a test has to wait for it to land.
    async fn persist(state: &mut State) {
        state.persist_history(&[], after_the_window());
        if let Some(write) = state.cached.write.take() {
            let _ = write.await.expect("the history write ran");
        }
    }

    #[tokio::test]
    async fn saved_out_of_window_updates_are_not_rewritten_but_guard_late_pages() {
        let dir = tempfile::tempdir().expect("scratch directory");
        let path = dir.path().join("history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );
        persist(&mut state).await;
        state.cached.messages.put(CHAT, &messages(CHAT, 3..=4));
        state.remember_update(&UpdateEvent::MessageEdited {
            chat_id: CHAT,
            message_id: 1,
            new_text: Cow::Borrowed("edited"),
        });
        state.remember_update(&UpdateEvent::MessagesDeleted {
            message_ids: vec![2],
        });
        persist(&mut state).await;
        let conn = rusqlite::Connection::open(path.with_extension("db")).expect("archive opens");
        let read_row = || {
            conn.query_row(
                "SELECT sealed FROM messages WHERE message_id = 1",
                [],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .expect("row exists")
        };
        let read_chips = || {
            conn.query_row("SELECT sealed FROM chips LIMIT 1", [], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .expect("chips exist")
        };
        let (row, chips) = (read_row(), read_chips());
        state.cached.dirty = true;
        persist(&mut state).await;
        assert_eq!(read_row(), row, "unchanged edit is not re-sealed");
        assert_eq!(read_chips(), chips, "unchanged chips are not re-sealed");
        state.remember_archived_page(CHAT, &messages(CHAT, 1..=3), None);
        persist(&mut state).await;
        let deleted: i64 = conn
            .query_row(
                "SELECT count(*) FROM messages WHERE message_id = 2",
                [],
                |r| r.get(0),
            )
            .expect("count reads");
        assert_eq!(deleted, 0, "a late page cannot restore the deletion");
    }

    #[tokio::test]
    async fn a_failed_write_does_not_acknowledge_history_updates() {
        let dir = tempfile::tempdir().expect("scratch directory");
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "block").expect("blocking file");
        let mut state = caching_state(&blocker.join("history.json"));
        state.remember_update(&UpdateEvent::MessageEdited {
            chat_id: CHAT,
            message_id: 1,
            new_text: Cow::Borrowed("edited"),
        });
        persist(&mut state).await;
        let file = state.history_file.as_ref().expect("history file");
        let bytes = file
            .encode_for_write(&state.cached.messages, &state.cached.tag, &[])
            .expect("payload");
        let payload: serde_json::Value = serde_json::from_slice(&bytes).expect("payload decodes");
        assert_eq!(payload["updated_messages"][CHAT.to_string()]["1"], "edited");
    }

    fn cached_ids(state: &State) -> Vec<i64> {
        state
            .cached_history(CHAT)
            .iter()
            .map(|message| message.id)
            .collect()
    }

    fn file_ids(path: &std::path::Path) -> Vec<i64> {
        HistoryFile::for_test(path.to_path_buf())
            .load()
            .cache
            .get(CHAT)
            .iter()
            .map(|message| message.id)
            .collect()
    }

    #[tokio::test]
    async fn a_latest_page_lands_in_the_cache_and_on_disk() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );
        assert_eq!(cached_ids(&state), vec![1, 2, 3], "in memory at once");
        let db = path.with_extension("db");
        assert!(!db.exists(), "and on disk only once the loop writes it");

        persist(&mut state).await;
        let raw = std::fs::read(&db).expect("the database the loop wrote");
        assert!(
            raw.starts_with(b"SQLite format 3\0"),
            "the loop writes an archive, not a JSON envelope"
        );
        assert_eq!(
            file_ids(&path),
            vec![1, 2, 3],
            "the page's records are on disk"
        );
    }

    #[tokio::test]
    async fn only_numbered_messages_are_persisted() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, -2..=3),
        );
        persist(&mut state).await;

        assert_eq!(
            file_ids(&path),
            vec![1, 2, 3],
            "no placeholder reaches the file"
        );
    }

    #[tokio::test]
    async fn a_second_page_merges_and_the_cap_keeps_the_newest() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=150),
        );
        persist(&mut state).await;
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 101..=250),
        );
        persist(&mut state).await;

        let kept = file_ids(&path);
        assert_eq!(kept, cached_ids(&state), "the file is the cache");
        assert_eq!(
            kept,
            (51..=250).collect::<Vec<_>>(),
            "merged rather than replaced, then cut to the newest 200"
        );
    }

    /// An older page is written with its own extent before the bounded window
    /// can drop its oldest half; a reopen reads every message of the page back.
    #[tokio::test]
    async fn an_older_page_is_archived_before_the_window_drains_it() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 201..=300),
        );
        persist(&mut state).await;
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(201),
            messages(CHAT, 1..=200),
        );
        // The window now holds only 101..=300: half the page fell out of it.
        assert_eq!(cached_ids(&state), (101..=300).collect::<Vec<_>>());
        persist(&mut state).await;

        let file = HistoryFile::for_test(path.clone());
        assert_eq!(
            file.get(CHAT)
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>(),
            (1..=300).collect::<Vec<_>>(),
            "every row of the older page is in the archive"
        );
        assert_eq!(file.ranges(CHAT), vec![(1, 300)]);
    }

    /// Two pages that touch no common range are both kept, under their own
    /// extents, and both read back after a reopen.
    #[tokio::test]
    async fn two_disconnected_pages_keep_both_ranges() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 201..=300),
        );
        persist(&mut state).await;
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=100),
        );
        persist(&mut state).await;

        let file = HistoryFile::for_test(path.clone());
        assert_eq!(file.ranges(CHAT), vec![(1, 100), (201, 300)]);
        let stored: Vec<i64> = file.get(CHAT).iter().map(|message| message.id).collect();
        assert!(stored.contains(&1) && stored.contains(&100));
        assert!(stored.contains(&201) && stored.contains(&300));
        assert_eq!(stored.len(), 200, "both pages, and only both pages");
    }

    /// A page that bridges a known gap closes it into one recorded stretch.
    #[tokio::test]
    async fn a_page_filling_a_gap_merges_the_stored_ranges() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 201..=300),
        );
        persist(&mut state).await;
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=100),
        );
        persist(&mut state).await;
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(211),
            messages(CHAT, 90..=210),
        );
        persist(&mut state).await;

        let file = HistoryFile::for_test(path.clone());
        assert_eq!(file.ranges(CHAT), vec![(1, 300)]);
        assert_eq!(
            file.get(CHAT)
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>(),
            (1..=300).collect::<Vec<_>>()
        );
    }

    /// With no wire to ask, the next older page is served from the archive
    /// into the conversation, exactly where a fetched page would go.
    #[tokio::test]
    async fn an_offline_reader_gets_the_next_older_page_from_the_archive() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=300),
        );
        persist(&mut seed_state).await;

        // A cold, offline reader: the window is the newest 200 rows the load
        // kept, and there is no client to fetch the next older page.
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        state.restore_history(HistoryFile::for_test(path.clone()).load().cache);
        state.history.cursor = None;
        seed_opened(&mut app, &mut state);
        state.history.cursor = Some(HistoryCursor::new(CHAT));
        assert_eq!(
            app.conversation.conversation.window.oldest_id(),
            Some(101),
            "the loaded window is the newest 200"
        );
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(app.wants_older(), "the reader is at the top of the window");
        assert!(state.client.is_none(), "and there is no wire");

        assert!(serve_archived_older(&mut app, &mut state, true));
        let window: Vec<i64> = app
            .conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(window.first(), Some(&1), "the older page landed in front");
        assert_eq!(window.len(), 200, "the bounded window still holds 200");
        let cursor = state.history.cursor.expect("the reader still has a cursor");
        assert_eq!(
            cursor.oldest_loaded_id(),
            Some(1),
            "and it moved with the page"
        );
    }

    /// A full archive refuses the wire, not the archive itself: the stretch
    /// stored below the window is still served, whatever the limit says.
    #[tokio::test]
    async fn a_full_archive_still_serves_the_pages_it_stores() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=300),
        );
        persist(&mut seed_state).await;

        // A cold reader over a full archive: the window is the newest 200
        // rows the load kept, and the store is over its configured limit.
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        state.restore_history(HistoryFile::for_test(path.clone()).load().cache);
        state.history.cursor = None;
        seed_opened(&mut app, &mut state);
        state.history.cursor = Some(HistoryCursor::new(CHAT));
        state.cfg = Some(Config {
            history_limit_bytes: Some(1),
            ..Config::default()
        });
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(app.wants_older(), "the reader is at the top of the window");
        assert!(
            state.note_archive_full(&mut app),
            "the store is over its limit"
        );

        // The online serve: no wire is needed, because the answer is stored.
        assert!(serve_archived_older(&mut app, &mut state, false));
        let window: Vec<i64> = app
            .conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(window.first(), Some(&1), "the older page landed in front");
        assert_eq!(window.len(), 200, "the bounded window still holds 200");
    }

    /// A deletion can bring the archive back under its limit, so the full
    /// answer is read again once the write that applies it has landed.
    #[tokio::test]
    async fn deleting_below_the_limit_clears_the_archive_full_answer() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=10),
        );
        persist(&mut state).await;
        let used = HistoryFile::for_test(path.clone())
            .text_bytes()
            .expect("the archive reads");
        state.cfg = Some(Config {
            history_limit_bytes: Some(u64::try_from(used).expect("the size fits")),
            ..Config::default()
        });
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(app.wants_older(), "the reader is at the top of the window");
        assert!(
            state.note_archive_full(&mut app),
            "the store is at its limit"
        );
        app.flash("a later failure");
        assert!(state.note_archive_full(&mut app));
        assert_eq!(app.ui.status, "a later failure");
        app.set_status(ARCHIVE_FULL_LABEL);

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::MessagesDeleted {
                message_ids: vec![1, 2, 3, 4, 5],
            }),
        );
        persist(&mut state).await;
        assert!(
            !state.note_archive_full(&mut app),
            "the deletion freed room, so older pages are downloaded again"
        );
        assert!(app.ui.status.is_empty(), "the old full status is cleared");
    }

    /// An offline older page serves only the single range that reaches the
    /// window. It never joins an older range across a gap, and running out of
    /// the reaching range settles the direction rather than stepping into it.
    #[tokio::test]
    async fn an_older_page_never_joins_a_disconnected_range() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");

        // Seed two disjoint stored stretches: 301-400 and 1-100.
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 301..=400),
        );
        persist(&mut seed_state).await;
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=100),
        );
        persist(&mut seed_state).await;
        assert_eq!(
            HistoryFile::for_test(path.clone()).ranges(CHAT),
            vec![(1, 100), (301, 400)]
        );

        // The window sits just above the 301-400 range. No wire client here.
        let mut app = app_with_a_conversation(CHAT, 0);
        app.apply_latest(messages(CHAT, 401..=500));
        let mut state = caching_state(&path);
        state.history.cursor = Some(HistoryCursor::new(CHAT));
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(app.wants_older(), "the reader is at the top of the window");
        assert!(state.client.is_none(), "and there is no wire");

        assert!(serve_archived_older(&mut app, &mut state, true));
        let window: Vec<i64> = app
            .conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(window.first(), Some(&301), "the 301 range landed in front");
        assert!(
            !window.contains(&100),
            "the 1-100 range was not joined across the gap"
        );
        assert!(
            app.conversation.conversation.window.exhausted_older,
            "the 301 range ran out, so the direction is settled"
        );
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT)],
            Ok(signed_in(1, None)),
            tui::SessionStore::Keyring,
        );
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(app.wants_older(), "reconnection reopens older paging");
    }

    /// An online reader whose archive holds a disjoint stretch does not
    /// settle the direction at the bottom of one range: the wire still owes
    /// the gap below it.
    #[tokio::test]
    async fn an_online_reader_keeps_asking_past_the_end_of_a_stored_range() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");

        // Seed two disjoint stored stretches: 301-400 and 1-100.
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 301..=400),
        );
        persist(&mut seed_state).await;
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=100),
        );
        persist(&mut seed_state).await;

        // The window sits just above the 301-400 range. A wire is present,
        // so running out of the range must leave the direction open for the
        // gap below it.
        let mut app = app_with_a_conversation(CHAT, 0);
        app.apply_latest(messages(CHAT, 401..=500));
        let mut state = caching_state(&path);
        state.history.cursor = Some(HistoryCursor::new(CHAT));
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(app.wants_older(), "the reader is at the top of the window");

        assert!(serve_archived_older(&mut app, &mut state, false));
        let window: Vec<i64> = app
            .conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(window.first(), Some(&301), "the 301 range landed in front");
        assert!(
            !app.conversation.conversation.window.exhausted_older,
            "the wire still owes the 101-300 gap"
        );
        // The full page put a hundred rows in front of the reader, so the ask
        // only resumes once the reader is back at the top — and it must: an
        // exhausted direction would have refused the wire fetch of the gap.
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(
            app.wants_older(),
            "the direction stays open for the wire fetch"
        );
    }

    /// A stored range shorter than a page is not the end of the conversation:
    /// the cursor of an online reader stays open, or the wire would refuse to
    /// fetch the gap below it.
    #[tokio::test]
    async fn a_short_stored_page_leaves_the_online_cursor_open() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 351..=400),
        );
        persist(&mut seed_state).await;

        let mut app = app_with_a_conversation(CHAT, 0);
        app.apply_latest(messages(CHAT, 401..=500));
        let mut state = caching_state(&path);
        state.history.cursor = Some(HistoryCursor::new(CHAT));
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }

        assert!(serve_archived_older(&mut app, &mut state, false));
        let cursor = state.history.cursor.expect("the cursor is kept");
        assert_eq!(cursor.oldest_loaded_id(), Some(351));
        assert!(
            !cursor.exhausted_older(),
            "the wire still owes everything below the stored range"
        );
    }

    #[tokio::test]
    async fn an_offline_page_does_not_move_another_chats_cursor() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 351..=400),
        );
        persist(&mut seed_state).await;

        let mut app = app_with_a_conversation(CHAT, 0);
        app.apply_latest(messages(CHAT, 401..=500));
        let mut state = caching_state(&path);
        state.history.cursor = Some(HistoryCursor::new(CHAT + 1));
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        assert!(serve_archived_older(&mut app, &mut state, true));
        assert_eq!(
            state
                .history
                .cursor
                .expect("cursor retained")
                .oldest_loaded_id(),
            None
        );
    }

    #[tokio::test]
    async fn an_empty_archive_page_is_not_read_on_every_pass() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let mut app = app_with_a_conversation(CHAT, 1);
        let mut state = caching_state(&dir.path().join("history.json"));
        let reads = Arc::clone(
            &state
                .history_file
                .as_ref()
                .expect("history file")
                .page_reads,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(schedule_archived_older(&mut app, &mut state, &tx));
        let Some(AppEvent::Net(event)) = rx.recv().await else {
            panic!("archive result");
        };
        apply(&mut app, &mut state, event);
        for _ in 0..5 {
            assert!(!schedule_archived_older(&mut app, &mut state, &tx));
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        state.cached.writes += 1;
        assert!(schedule_archived_older(&mut app, &mut state, &tx));
        let Some(AppEvent::Net(event)) = rx.recv().await else {
            panic!("archive result");
        };
        apply(&mut app, &mut state, event);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn an_archive_page_read_on_the_blocking_pool_reaches_the_window() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("history.json");
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 351..=400),
        );
        persist(&mut seed_state).await;
        let mut app = app_with_a_conversation(CHAT, 0);
        app.apply_latest(messages(CHAT, 401..=500));
        let mut state = caching_state(&path);
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(schedule_archived_older(&mut app, &mut state, &tx));
        let Some(AppEvent::Net(event)) = rx.recv().await else {
            panic!("archive result");
        };
        apply(&mut app, &mut state, event);
        assert_eq!(app.conversation.conversation.window.oldest_id(), Some(351));
        assert!(app.conversation.conversation.window.exhausted_older);
    }

    #[tokio::test]
    async fn a_delayed_archive_read_does_not_cross_accounts() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let mut app = app_with_a_conversation(CHAT, 1);
        let mut state = caching_state(&dir.path().join("history.json"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(schedule_archived_older(&mut app, &mut state, &tx));
        state.outbox_generation += 1;
        let Some(AppEvent::Net(event)) = rx.recv().await else {
            panic!("archive result");
        };
        apply(&mut app, &mut state, event);
        assert!(state.cached.archive_miss.is_none());
        assert_eq!(app.conversation.conversation.window.len(), 1);
    }

    /// A read that failed is a miss like an empty one: the pass yields to the
    /// wire instead of scheduling the same failing read every tick.
    #[tokio::test]
    async fn a_failed_archive_read_yields_to_the_wire() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let mut app = app_with_a_conversation(CHAT, 1);
        let mut state = caching_state(&dir.path().join("history.json"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(schedule_archived_older(&mut app, &mut state, &tx));
        let key = state.cached.archive_pending.expect("the read is pending");
        let _ = rx.recv().await;
        apply(
            &mut app,
            &mut state,
            Event::ArchivedPage {
                key,
                result: Err("the archive is locked".to_owned()),
            },
        );
        assert!(
            !schedule_archived_older(&mut app, &mut state, &tx),
            "the failed read is not scheduled again"
        );
    }

    /// A jump answered after the feed moved on belongs to a client that has
    /// ended, and may be for another account's conversation with the same peer
    /// id: it is archived nowhere.
    #[test]
    fn a_jump_answer_from_an_old_feed_generation_is_not_archived() {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = State {
            history: opened(CHAT),
            feed_generation: 1,
            ..State::default()
        };
        let jump = Jump {
            peer_id: CHAT,
            target_id: 19,
            kind: JumpKind::Reply,
        };
        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );
        assert!(state.cached.pending_pages.is_empty());
    }

    /// An older page joins the cache through the anchor it was counted from,
    /// which the event carries because the cursor beside it has moved on.
    #[test]
    fn an_older_page_from_the_cached_oldest_joins_the_cache() {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 101..=200),
        );
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 51..=100),
        );
        assert_eq!(cached_ids(&state), (51..=200).collect::<Vec<_>>());
        assert_eq!(
            state.cached.pending_pages.last().map(|page| page.2),
            Some(Some(101)),
            "the archive is handed the anchor the page was counted from"
        );

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(10),
            messages(CHAT, 1..=9),
        );
        assert_eq!(
            cached_ids(&state),
            (51..=200).collect::<Vec<_>>(),
            "a page counted from outside the cache cannot be shown to join it"
        );
    }

    #[tokio::test]
    async fn a_failed_write_does_not_fail_the_page() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        // A regular file where the directory should be, so the write fails.
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "").expect("the blocking file");
        let path = blocker.join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );
        persist(&mut state).await;

        assert!(!path.exists());
        assert_eq!(cached_ids(&state), vec![1, 2, 3], "the cache is untouched");
        assert_eq!(
            app.conversation.conversation.window.len(),
            3,
            "and the page reached the screen"
        );
    }

    /// A page queued before a deletion must not restore the deleted row: pages
    /// are ingested first and the window's deletions applied last.
    #[tokio::test]
    async fn a_deletion_lands_after_a_page_queued_in_the_same_write() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 101..=105),
        );
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=5),
        );
        assert!(!state.cached.pending_pages.is_empty(), "the page is queued");
        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::MessagesDeleted {
                message_ids: vec![5],
            }),
        );
        persist(&mut state).await;

        let stored: Vec<i64> = HistoryFile::for_test(path)
            .get(CHAT)
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(stored, vec![1, 2, 3, 4, 101, 102, 103, 104, 105]);
    }

    /// A failed write hands its queued pages back, so a later write on a path
    /// that works can still store them.
    #[tokio::test]
    async fn a_failed_history_write_returns_its_queued_pages() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        // A regular file where the directory should be, so the write fails.
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "").expect("the blocking file");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&blocker.join("televim.history.json"));
        state.tx = Some(tx);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=5),
        );
        persist(&mut state).await;

        let Some(AppEvent::Net(Event::HistoryWriteFailed { pages, .. })) = rx.recv().await else {
            panic!("the failed write reports its pages");
        };
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].1.len(), 5);

        let working = dir.path().join("working.history.json");
        state.set_history_file(HistoryFile::for_test(working.clone()));
        apply(
            &mut app,
            &mut state,
            Event::HistoryWriteFailed {
                pages,
                tag: HistoryTag::default(),
            },
        );
        assert_eq!(state.cached.pending_pages.len(), 1);
        assert!(state.cached.dirty);
        state
            .finish_history(&[])
            .await
            .expect("the final write lands");

        let stored: Vec<i64> = HistoryFile::for_test(working)
            .get(CHAT)
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(stored, vec![1, 2, 3, 4, 5]);
    }

    /// The last write of the loop reports to no one, so a failure of it hands
    /// its queued pages straight back to the state rather than to an event no
    /// loop is left to read.
    #[tokio::test]
    async fn a_failure_during_the_final_flush_keeps_its_queued_pages() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        // A regular file where the directory should be, so the write fails.
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "").expect("the blocking file");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx); // the loop is gone; nothing reads a failure event
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&blocker.join("televim.history.json"));
        state.tx = Some(tx);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Older,
            Some(101),
            messages(CHAT, 1..=5),
        );
        let result = state.finish_history(&[]).await;
        assert!(result.is_err(), "the final failure reaches the caller");

        assert_eq!(state.cached.pending_pages.len(), 1, "the pages are kept");
        assert_eq!(
            state.cached.pending_pages[0]
                .1
                .iter()
                .map(|message| message.id)
                .collect::<Vec<_>>(),
            (1..=5).collect::<Vec<_>>()
        );
        assert!(state.cached.dirty, "the cache still owes a write");
    }

    /// A write still in flight when the loop ends can fail after its failure
    /// event lost its reader; its pages come back to the final flush instead.
    #[tokio::test]
    async fn an_in_flight_failure_at_shutdown_is_retried_by_the_final_flush() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "").expect("the blocking file");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx); // the loop is gone; nothing reads a failure event
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&blocker.join("televim.history.json"));
        state.tx = Some(tx);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=5),
        );
        // The write starts on the failing path and is left in flight.
        state.persist_history(&[], Instant::now());

        let working = dir.path().join("working.history.json");
        state.set_history_file(HistoryFile::for_test(working.clone()));
        state
            .finish_history(&[])
            .await
            .expect("the final write lands");

        let stored: Vec<i64> = HistoryFile::for_test(working)
            .get(CHAT)
            .iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(stored, vec![1, 2, 3, 4, 5], "the pages were not dropped");
    }

    /// A write failure from another account's write is refused: the pages it
    /// took never belonged to the cache that is live now.
    #[test]
    fn a_write_failure_from_another_account_is_refused() {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = State::default();
        state.cached.tag = HistoryTag {
            account_id: Some(2),
            phone: Some("B".to_owned()),
        };

        // A write for account 1 failed after the switch to account 2: handing
        // its pages back would write account 1's rows into account 2's archive.
        apply(
            &mut app,
            &mut state,
            Event::HistoryWriteFailed {
                pages: vec![(CHAT, messages(CHAT, 1..=3), None)],
                tag: HistoryTag {
                    account_id: Some(1),
                    phone: Some("A".to_owned()),
                },
            },
        );
        assert!(
            state.cached.pending_pages.is_empty(),
            "the other account's pages are refused"
        );
        assert!(!state.cached.dirty);

        // The live account's own failure is kept for a retry.
        apply(
            &mut app,
            &mut state,
            Event::HistoryWriteFailed {
                pages: vec![(CHAT, messages(CHAT, 1..=3), None)],
                tag: HistoryTag {
                    account_id: Some(2),
                    phone: Some("B".to_owned()),
                },
            },
        );
        assert_eq!(state.cached.pending_pages.len(), 1);
        assert!(state.cached.dirty);
    }

    /// An edit of a row outside the window still owes a save, even though no
    /// cached row changed.
    #[test]
    fn an_out_of_window_edit_owes_a_write() {
        let mut state = state_caching(CHAT, 1..=3);
        state.cached.dirty = false;
        state.remember_update(&UpdateEvent::MessageEdited {
            chat_id: CHAT,
            message_id: 99,
            new_text: Cow::Borrowed("edited"),
        });
        assert!(state.cached.dirty);
    }

    /// Whether a write is running, or ran, since the last look; takes it.
    async fn write_started(state: &mut State) -> bool {
        match state.cached.write.take() {
            Some(write) => {
                let _ = write.await.expect("the history write ran");
                true
            }
            None => false,
        }
    }

    /// Passes inside the window leave the cache marked and start nothing;
    /// the first one past it writes the lot. Ten changes, two writes.
    #[tokio::test]
    async fn ten_rapid_updates_are_coalesced_into_at_most_two_writes() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        let t0 = Instant::now();
        let mut writes = 0;
        for id in 1..=10_u32 {
            page_arrives(
                &mut app,
                &mut state,
                FetchDirection::Latest,
                None,
                messages(CHAT, 1..=i64::from(id)),
            );
            state.persist_history(&[], t0 + Duration::from_millis(10) * id);
            writes += usize::from(write_started(&mut state).await);
        }
        assert_eq!(writes, 1, "the first is at once, the other nine wait");
        assert!(state.cached.dirty, "and the rest is still owed");

        state.persist_history(
            &[],
            t0 + HISTORY_CACHE_WRITE_INTERVAL + Duration::from_millis(10),
        );
        writes += usize::from(write_started(&mut state).await);
        assert_eq!(writes, 2);
        assert!(!state.cached.dirty);
        assert_eq!(file_ids(&path), (1..=10).collect::<Vec<_>>());
    }

    /// A burst ends with the file equal to the cache, the exit flush
    /// ignoring the window.
    #[tokio::test]
    async fn a_burst_leaves_the_file_equal_to_memory() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        let t0 = Instant::now();
        for id in 1..=10_u32 {
            page_arrives(
                &mut app,
                &mut state,
                FetchDirection::Latest,
                None,
                messages(CHAT, 1..=i64::from(id)),
            );
            state.persist_history(&[], t0 + Duration::from_millis(10) * id);
        }
        state
            .finish_history(&[])
            .await
            .expect("the final write lands");
        assert_eq!(file_ids(&path), cached_ids(&state));
        assert_eq!(file_ids(&path), (1..=10).collect::<Vec<_>>());
    }

    /// While a write is in flight no second one starts beside it, so an older
    /// snapshot can never land over a newer one; the newer is written once
    /// the first has finished.
    #[tokio::test]
    async fn a_write_waits_for_the_one_in_flight() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        state.cached.write = Some(tokio::spawn(async move {
            let _ = held.await;
            (Ok(()), Vec::new())
        }));

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );
        state.persist_history(&[], after_the_window());
        assert!(!path.exists(), "nothing started beside the write in flight");
        assert!(state.cached.dirty, "the snapshot is still owed");

        release.send(()).expect("the held write is waiting");
        while !state
            .cached
            .write
            .as_ref()
            .is_some_and(tokio::task::JoinHandle::is_finished)
        {
            tokio::task::yield_now().await;
        }
        persist(&mut state).await;
        assert_eq!(file_ids(&path), vec![1, 2, 3]);
    }

    /// What the loop does after the pass with the list on screen, waited out.
    async fn persist_list(state: &mut State, app: &App) {
        state.persist_history(app.chats(), after_the_window());
        if let Some(write) = state.cached.write.take() {
            let _ = write.await.expect("the history write ran");
        }
    }

    fn file_chats(path: &std::path::Path) -> Vec<(i64, Option<String>)> {
        HistoryFile::for_test(path.to_path_buf())
            .load()
            .cache
            .chats()
            .iter()
            .map(|chat| (chat.id, chat.last_message.as_deref().map(str::to_owned)))
            .collect()
    }

    /// The list a `Ready` lands is written behind, a quiet pass writes
    /// nothing, and the feed moving a preview owes the file the new list.
    #[tokio::test]
    async fn the_chat_list_is_written_behind_as_it_lands_and_moves() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = App::new();
        let mut state = State::default();
        state.set_history_file(HistoryFile::for_test(path.clone()));

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        persist_list(&mut state, &app).await;
        assert_eq!(file_chats(&path), vec![(CHAT, None), (CHAT + 1, None)]);

        state.persist_history(app.chats(), after_the_window());
        assert!(
            !state.cached.dirty && state.cached.write.is_none(),
            "the same list on the next pass is no write"
        );

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT + 1, 9..=9).remove(0))),
        );
        persist_list(&mut state, &app).await;
        assert_eq!(
            file_chats(&path),
            vec![(CHAT + 1, Some("text".to_owned())), (CHAT, None)],
            "the arrival moved its conversation's preview"
        );
    }

    #[tokio::test]
    async fn signing_out_empties_the_cache_in_memory() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = caching_state(&path);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );
        persist(&mut state).await;

        apply_logged_out(&mut app, &mut state, Ok(()));
        persist(&mut state).await;

        assert!(cached_ids(&state).is_empty(), "nothing left to seed from");
        assert!(!state.cached.dirty, "and nothing owed to the file");
        assert!(!path.exists(), "nor written back after the removal");
    }

    // ---- the feed into the cache ------------------------------------------

    /// [`CHAT`] open with its newest page, `1..=3`, landed — so its cached run
    /// is current — and nothing owed to the file yet.
    fn current_state() -> (App, State) {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );
        state.cached.dirty = false;
        (app, state)
    }

    fn arrives(app: &mut App, state: &mut State, id: i64) {
        apply(
            app,
            state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, id..=id).remove(0))),
        );
    }

    /// Edits and deletions are safe on any run, so they reach one the wire
    /// has not confirmed this session: here, one restored from the file.
    #[test]
    fn feed_edits_and_deletions_reach_the_cache_and_owe_a_write() {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = state_caching(CHAT, 1..=3);

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::MessageEdited {
                chat_id: CHAT,
                message_id: 2,
                new_text: Cow::Borrowed("edited"),
            }),
        );
        assert_eq!(&*state.cached_history(CHAT)[1].text, "edited");
        assert!(state.cached.dirty, "the edit is owed to the file");

        state.cached.dirty = false;
        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::MessagesDeleted {
                message_ids: vec![1],
            }),
        );
        assert_eq!(cached_ids(&state), vec![2, 3]);
        assert!(state.cached.dirty, "the deletion is owed to the file");
    }

    #[test]
    fn a_feed_arrival_joins_the_cache_once_the_newest_page_has_landed() {
        let (mut app, mut state) = current_state();

        arrives(&mut app, &mut state, 4);

        assert_eq!(cached_ids(&state), vec![1, 2, 3, 4]);
        assert!(state.cached.dirty);
    }

    /// A run restored from the file may end long before the newest message,
    /// so an arrival is not appended to it.
    #[test]
    fn a_feed_arrival_is_left_out_of_a_run_not_confirmed_this_session() {
        let mut app = app_with_a_conversation(CHAT, 0);
        let mut state = state_caching(CHAT, 1..=3);

        arrives(&mut app, &mut state, 10);

        assert_eq!(cached_ids(&state), vec![1, 2, 3]);
        assert!(!state.cached.dirty, "nothing changed, nothing owed");
    }

    /// A send's answer carries its real identifier, and that is what is
    /// cached; the placeholder it replaces never was.
    #[test]
    fn a_send_the_server_numbered_joins_a_current_cache() {
        let (mut app, mut state) = current_state();
        let mut sent = messages(CHAT, 4..=4).remove(0);
        sent.is_outgoing = true;
        sent.status = MessageStatus::Sent;

        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                result: Ok(sent),
            },
        );

        assert_eq!(cached_ids(&state), vec![1, 2, 3, 4]);
        assert!(state.cached_history(CHAT)[3].is_outgoing);
        assert!(state.cached.dirty);
    }

    /// The feed ending, reading past a failure, or a new client coming up
    /// each may have missed a message, so no run is current behind them —
    /// until the next newest page lands.
    #[test]
    fn an_interrupted_feed_forgets_which_runs_are_current() {
        type Interrupt = fn(&mut App, &mut State);
        let interruptions: [(&str, Interrupt); 3] = [
            ("the feed ended", |app, state| {
                apply(app, state, Event::FeedEnded);
            }),
            ("the feed read past a failure", |app, state| {
                apply(
                    app,
                    state,
                    Event::FeedRetrying(FeedRetry {
                        reason: ProtoError::Framework(FrameworkError::UnknownPeer(CHAT)),
                        delay: RETRY,
                        attempt: 1,
                        attempts: CHAT_LIST_ATTEMPTS,
                    }),
                );
            }),
            ("a client came up", |app, state| {
                apply_ready_to_screen(
                    app,
                    state,
                    vec![chat(CHAT)],
                    Ok(domain::account::Account::default()),
                    tui::SessionStore::Keyring,
                );
            }),
        ];

        for (what, interrupt) in interruptions {
            let (mut app, mut state) = current_state();

            interrupt(&mut app, &mut state);
            arrives(&mut app, &mut state, 4);

            assert_eq!(cached_ids(&state), vec![1, 2, 3], "{what}");
            assert!(!state.cached.dirty, "{what}");
        }

        let (mut app, mut state) = current_state();
        apply(&mut app, &mut state, Event::FeedEnded);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=4),
        );
        arrives(&mut app, &mut state, 5);
        assert_eq!(
            cached_ids(&state),
            vec![1, 2, 3, 4, 5],
            "the next newest page makes the run current again"
        );
    }

    /// Signing out with no drafts file is still a sign-out: `clear` on a
    /// missing file succeeds rather than failing the logout.
    #[test]
    fn signing_out_without_a_drafts_file_still_signs_out() {
        let dir = tempfile::tempdir().expect("a scratch directory");

        let mut app = app_with_a_conversation(CHAT, 2);
        let mut state = State::default();
        state.set_draft_file(DraftFile::new(dir.path().join("televim.drafts.json")));
        apply_logged_out(&mut app, &mut state, Ok(()));

        assert_eq!(app.ui.status, "signed out");
    }

    /// An `offline:` is the end of a bring-up, so the retry the reader types at it
    /// is a retry of a bring-up that has stopped.
    #[test]
    fn an_offline_bring_up_is_no_longer_in_flight() {
        let mut app = App::new();
        let mut state = State {
            bringing_up: true,
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("connection reset")),
        );

        assert!(!state.bringing_up, "got the offline screen");
    }

    /// The request is read before the client is looked up, because the state a
    /// retry is needed in is the state with no client — where the action drain
    /// never runs. The bring-up is issued, which is what the guard records.
    ///
    /// On a runtime because that is where a bring-up can be spawned at all: it is
    /// `tokio::spawn`, and a bring-up issued off one is a panic rather than a
    /// request.
    #[tokio::test]
    async fn a_retry_request_brings_the_client_up_again() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            ..State::default()
        };
        app.request_retry();

        drive(&mut app, &mut state, &tx);

        assert!(
            state.bringing_up,
            "nothing else sets it on this path, so this is the bring-up"
        );
        assert!(
            !app.take_retry_request(),
            "and the request was taken, so a second pass asks for nothing"
        );
    }

    /// A bring-up already in flight — the launch, or a retry's own attempt loop —
    /// is not restarted by a second `:retry`. The reader is told, transiently:
    /// the refusal is about this second press, not about the state of the client.
    #[tokio::test]
    async fn a_retry_asked_for_during_a_bring_up_is_refused() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            bringing_up: true,
            ..State::default()
        };
        app.request_retry();

        drive(&mut app, &mut state, &tx);

        assert!(
            app.ui.status.contains("already trying to connect"),
            "got {:?}",
            app.ui.status
        );
    }

    // ---- opening a conversation from the cache ---------------------------

    /// A state whose cache holds `ids` for `peer`, as a launch restores it.
    fn state_caching(peer: i64, ids: std::ops::RangeInclusive<i64>) -> State {
        let mut cache = HistoryCache::default();
        cache.put(peer, &messages(peer, ids));
        let mut state = State::default();
        state.restore_history(cache);
        state
    }

    /// An application with [`CHAT`] just opened and nothing loaded.
    fn app_just_opened() -> App {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(0);
        app
    }

    fn window_ids(app: &App) -> Vec<i64> {
        app.conversation
            .conversation
            .window
            .iter()
            .map(|message| message.id)
            .collect()
    }

    /// The driver's own pass, short of the request: what `wanted` names for a
    /// conversation that has just been opened, begun.
    fn open_pass(app: &mut App, state: &mut State) {
        assert_eq!(
            wanted(app, state.history, Instant::now()),
            Wanted::Latest(CHAT),
            "a conversation just opened asks for its newest page"
        );
        begin_latest(app, state, CHAT);
    }

    #[test]
    fn stale_peer_page_keeps_current_fetch_mark() {
        let mut app = app_just_opened();
        let mut state = State::default();
        open_pass(&mut app, &mut state);
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT + 1),
                generation: 0,
                result: Ok(history_page(messages(CHAT + 1, 1..=2))),
            },
        );
        assert!(app.is_fetching(FetchDirection::Latest));
        assert!(app.conversation.conversation.window.is_empty());
        assert_eq!(
            state.cached.pending_pages.len(),
            1,
            "the other chat's page is archived"
        );
        assert_eq!(state.cached.pending_pages[0].0, CHAT + 1);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=2),
        );
        assert!(!app.is_fetching(FetchDirection::Latest));
        assert_eq!(window_ids(&app), vec![1, 2]);
    }

    #[test]
    fn a_page_from_a_detached_account_is_not_archived() {
        let mut app = app_just_opened();
        let mut state = State::default();
        let generation = state.feed_generation;
        state.detach_account(&mut app, Opening::Fresh);
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation,
                result: Ok(history_page(messages(CHAT, 1..=2))),
            },
        );
        assert_ne!(state.feed_generation, generation);
        assert!(state.cached.pending_pages.is_empty());
    }

    #[test]
    fn a_page_from_a_signed_out_account_is_not_archived() {
        let mut app = app_just_opened();
        let mut state = State::default();
        let generation = state.feed_generation;
        apply_logged_out(&mut app, &mut state, Ok(()));
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation,
                result: Ok(history_page(messages(CHAT, 1..=2))),
            },
        );
        assert_ne!(state.feed_generation, generation);
        assert!(state.cached.pending_pages.is_empty());
    }

    #[test]
    fn stale_generation_page_keeps_current_fetch_mark() {
        let mut app = app_just_opened();
        let mut state = State::default();
        open_pass(&mut app, &mut state);
        state.feed_generation += 1;
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 1..=2))),
            },
        );
        assert!(app.is_fetching(FetchDirection::Latest));
        assert!(app.conversation.conversation.window.is_empty());
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=2),
        );
        assert!(!app.is_fetching(FetchDirection::Latest));
        assert_eq!(window_ids(&app), vec![1, 2]);
    }

    /// A warm cache paints the conversation before the wire has said anything,
    /// and says on the status line that it is waiting to be confirmed. The
    /// forward page appends behind those rows; it does not replace them, and
    /// reaching the end of the run is what ends the wait.
    #[test]
    fn a_cached_conversation_is_shown_until_its_forward_page_confirms_it() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=3);

        open_pass(&mut app, &mut state);
        assert_eq!(window_ids(&app), vec![1, 2, 3], "the cache is on screen");

        // The bring-up asks for what came after the stored newest, not another
        // newest page over the rows already on screen.
        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=3));
        state.history.cursor = Some(cursor);
        app.end_fetch(FetchDirection::Latest);
        app.begin_fetch(FetchDirection::Newer);

        assert!(app.is_fetching(FetchDirection::Newer));
        assert_eq!(app.status_text(), REVALIDATING_LABEL);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Newer,
            Some(3),
            messages(CHAT, 4..=6),
        );
        app.tail_confirmed();

        assert_eq!(
            window_ids(&app),
            vec![1, 2, 3, 4, 5, 6],
            "the forward page extended the cached rows"
        );
        assert!(!app.is_revalidating());
        assert_ne!(app.status_text(), REVALIDATING_LABEL);
    }

    /// A cold cache is today's open: an empty window under the `Loading…` row
    /// until the page lands, and no word of a revalidation.
    #[test]
    fn a_cold_cache_opens_a_conversation_as_it_always_has() {
        let mut app = app_just_opened();
        let mut state = State::default();

        open_pass(&mut app, &mut state);

        assert!(app.conversation.conversation.window.is_empty());
        assert!(app.is_fetching(FetchDirection::Latest), "Loading… is drawn");
        assert!(!app.is_revalidating());
        assert_ne!(app.status_text(), REVALIDATING_LABEL);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=2),
        );

        assert_eq!(window_ids(&app), vec![1, 2]);
    }

    #[test]
    fn reconnect_releases_paging_marks_without_clearing_new_fetches() {
        for direction in [FetchDirection::Older, FetchDirection::Newer] {
            let mut app = app_just_opened();
            let mut state = state_caching(CHAT, 1..=3);
            open_pass(&mut app, &mut state);
            page_arrives(
                &mut app,
                &mut state,
                FetchDirection::Latest,
                None,
                messages(CHAT, 1..=3),
            );
            app.begin_fetch(direction);
            let old_generation = state.feed_generation;

            apply(&mut app, &mut state, Event::FeedEnded);
            apply_ready_to_screen(
                &mut app,
                &mut state,
                vec![chat(CHAT), chat(CHAT + 1)],
                Ok(domain::account::Account::default()),
                tui::SessionStore::Keyring,
            );
            open_pass(&mut app, &mut state);
            page_arrives(
                &mut app,
                &mut state,
                FetchDirection::Latest,
                None,
                messages(CHAT, 1..=3),
            );

            assert!(
                !app.is_fetching(direction),
                "old paging mark survives reconnect"
            );
            assert!(
                app.wants_older(),
                "older paging resumes after the latest page"
            );
            app.begin_fetch(direction);
            apply(
                &mut app,
                &mut state,
                Event::History {
                    direction,
                    anchor: Some(1),
                    cursor: HistoryCursor::new(CHAT),
                    generation: old_generation,
                    result: Ok(history_page(messages(CHAT, 1..=1))),
                },
            );
            assert!(
                app.is_fetching(direction),
                "stale page cleared the new fetch"
            );
        }
    }

    /// A reconnect replaces the cursor and the status, not the fullness: the
    /// archive the new feed sees is the same archive, so older pages stay
    /// stopped and the reader is told again.
    #[test]
    fn reconnect_does_not_reset_the_archive_full_answer() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=40);
        state.history.full = true;
        open_pass(&mut app, &mut state);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=40),
        );
        scroll_up(&mut app, 39);

        apply(&mut app, &mut state, Event::FeedEnded);
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        open_pass(&mut app, &mut state);
        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=40),
        );
        scroll_up(&mut app, 39);

        assert!(state.history.full, "the reconnect did not clear the answer");
        assert!(
            matches!(
                wanted(&app, state.history, Instant::now()),
                Wanted::Page(FetchDirection::Older, _)
            ),
            "and the older page is still named, so the wire stays refused"
        );
    }

    /// The reconnect race: a newest page asked of the dead client lands after
    /// the feed ended and a new `Ready` came, with the same conversation
    /// reopened. It names the same peer, so only its generation tells it apart.
    /// Nothing of it may reach the cache, the window or the cursor.
    #[test]
    fn a_page_from_a_dead_feed_cannot_mark_a_run_current_after_a_reconnect() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=3);
        open_pass(&mut app, &mut state);
        let asked_under = state.feed_generation;

        apply(&mut app, &mut state, Event::FeedEnded);
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        assert_ne!(state.feed_generation, asked_under, "the feed moved on");
        // The reader opens the same conversation again: a fresh cursor, same peer.
        state.history = opened(CHAT);

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: asked_under,
                result: Ok(history_page(messages(CHAT, 4..=6))),
            },
        );

        assert_eq!(state.cached_history(CHAT).len(), 3, "no merge");
        assert_eq!(state.cached_history(CHAT)[0].id, 1);
        assert!(
            !state.cached.messages.arrive(&messages(CHAT, 7..=7)[0]),
            "the run was not made current"
        );
        assert_eq!(window_ids(&app), vec![1, 2, 3], "the window is untouched");
        assert!(
            state
                .history
                .cursor
                .is_some_and(|c| c.newest_loaded_id().is_none()),
            "the cursor did not move onto the page"
        );
    }

    /// The other half: a page asked under the generation now current lands as
    /// it always did, and marks the run current.
    #[test]
    fn a_current_generation_page_still_marks_a_run_current() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=3);
        open_pass(&mut app, &mut state);

        apply(&mut app, &mut state, Event::FeedEnded);
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        state.history = opened(CHAT);
        let generation = state.feed_generation;

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation,
                result: Ok(history_page(messages(CHAT, 4..=6))),
            },
        );

        assert_eq!(window_ids(&app), vec![4, 5, 6]);
        assert!(
            state.cached.messages.arrive(&messages(CHAT, 7..=7)[0]),
            "the run is current"
        );
    }

    /// What is cached for another conversation is never shown in this one.
    #[test]
    fn another_conversations_cache_does_not_seed_the_one_opened() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT + 1, 1..=3);

        open_pass(&mut app, &mut state);

        assert!(app.conversation.conversation.window.is_empty());
        assert!(!app.is_revalidating());
    }

    /// A newest page that failed is asked for again once the backoff has
    /// passed, and that second open finds the cached rows still on screen: it
    /// leaves them be, and is revalidating again.
    #[test]
    fn a_retried_newest_page_leaves_the_cached_window_alone() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=3);
        open_pass(&mut app, &mut state);

        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Latest,
                anchor: None,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );
        assert!(app.ui.status.contains("history:"), "the failure is said");
        assert_eq!(window_ids(&app), vec![1, 2, 3], "and the cache stays");

        state.history.retry_at = None;
        open_pass(&mut app, &mut state);

        assert_eq!(window_ids(&app), vec![1, 2, 3]);
        // What confirms a resumed window is the forward page, not another
        // newest page: the wait is on that fetch.
        app.end_fetch(FetchDirection::Latest);
        app.begin_fetch(FetchDirection::Newer);
        assert!(app.is_revalidating());
    }

    /// A launch with a warm cache: the chat list's round trip opens the first
    /// conversation, and the same pass seeds it, so the frame drawn after the
    /// list is the cached conversation rather than `Loading…`.
    #[test]
    fn the_launch_landing_opens_on_the_cached_conversation() {
        let mut app = App::new();
        let mut state = state_caching(CHAT, 1..=3);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        open_pass(&mut app, &mut state);

        assert_eq!(window_ids(&app), vec![1, 2, 3]);
        // The forward page is the one whose landing ends the wait.
        app.end_fetch(FetchDirection::Latest);
        app.begin_fetch(FetchDirection::Newer);
        assert_eq!(app.status_text(), REVALIDATING_LABEL);
    }

    /// `--chat` lands on the conversation it names, and that one is seeded
    /// rather than the head of the list.
    #[test]
    fn the_initial_chat_opens_on_its_cached_conversation() {
        let mut app = App::new();
        app.set_initial_chat(CHAT);
        let mut state = state_caching(CHAT, 1..=3);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT + 1), chat(CHAT)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
        open_pass(&mut app, &mut state);

        assert_eq!(app.current_chat_id(), CHAT);
        assert_eq!(window_ids(&app), vec![1, 2, 3]);
    }

    // ---- reading offline -------------------------------------------------

    /// A failed bring-up leaves no client, and a chat switch still paints
    /// the cache: nothing is asked for, the newest page is left unbegun for
    /// the client that comes up, and the status line still says `offline:`.
    #[test]
    fn a_chat_switch_offline_seeds_from_the_cache_and_asks_for_nothing() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT + 1, 1..=3);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("no route to the datacenter")),
        );

        app.select_chat(1);
        drive(&mut app, &mut state, &tx);

        assert_eq!(window_ids(&app), vec![1, 2, 3], "the cache is on screen");
        assert!(
            !app.is_fetching(FetchDirection::Latest),
            "nothing asked for"
        );
        assert!(
            !app.is_revalidating(),
            "so nothing is said to be on its way"
        );
        assert_eq!(state.history.cursor, None, "the newest page is still owed");
        assert!(
            app.status_text().starts_with("offline:"),
            "cached rows are not an answer: {:?}",
            app.status_text()
        );

        app.select_chat(0);
        drive(&mut app, &mut state, &tx);
        assert!(
            app.conversation.conversation.window.is_empty(),
            "an uncached conversation opens empty, as it always has offline"
        );
    }

    /// Once a newest page has been begun for the conversation, an empty
    /// window is the wire's answer, and losing the client does not paint the
    /// cache over it.
    #[test]
    fn a_window_the_wire_answered_empty_is_not_seeded_offline() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=3);
        state.history = opened(CHAT);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        drive(&mut app, &mut state, &tx);

        assert!(app.conversation.conversation.window.is_empty());
    }

    // ---- a focus change with a key half-typed ---------------------------

    /// A window that loses focus between the two presses of `gg` must not leave
    /// the first press armed: the next `k` is a motion, not the second half of a
    /// sequence that can no longer finish. The event loop calls the reset on
    /// `FocusLost` and again on `FocusGained`.
    #[test]
    fn a_regain_after_a_half_typed_g_lets_the_next_motion_through() {
        let mut app = app_with_a_conversation(CHAT, 3);
        app.ui.focus = Focus::Conversation;
        app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        let last = app.conversation.vim.cursor();

        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        app.reset_pending_input();
        app.reset_pending_input();
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));

        assert_eq!(
            app.ui.focus,
            Focus::Conversation,
            "focus stays where it was"
        );
        assert_eq!(
            app.conversation.vim.cursor(),
            last - 1,
            "k moved, not swallowed"
        );
    }

    // ---- a launch drawn from the cache ----------------------------------

    /// A state as a warm launch restores it: the list `[CHAT, CHAT + 1]`, and
    /// `1..=3` cached for [`CHAT`].
    fn warm_state() -> State {
        let mut cache = HistoryCache::default();
        cache.put(CHAT, &messages(CHAT, 1..=3));
        assert!(cache.set_chats(&[chat(CHAT), chat(CHAT + 1)]));
        let mut state = State::default();
        state.restore_history(cache);
        state
    }

    fn search_hit(chat_id: i64, message_id: i64) -> domain::global_search::GlobalHit {
        domain::global_search::GlobalHit {
            chat_id,
            message_id,
            text: "hit".to_owned(),
            media: None,
            sent_at: None,
            outgoing: false,
        }
    }

    /// The reader in the second of two conversations, with a global search for
    /// `hit` answered by a hit at `message_id` in the first, and the key that
    /// accepts it pressed. The first conversation has unread messages up to 20.
    fn accepted_search_hit(message_id: i64) -> App {
        let mut app = App::new();
        let mut first = chat(CHAT);
        first.unread_count = 2;
        first.last_message_id = Some(20);
        app.set_chats(vec![first, chat(CHAT + 1)]);
        app.select_chat(1);
        app.handle_key(KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE));
        for c in "hit".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = app.take_action();
        assert!(app.adopt_global_search(
            &SearchSpec::plain("hit"),
            vec![search_hit(CHAT, message_id)],
            1,
            0,
            false
        ));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app.pending_jump().map(|jump| jump.kind),
            Some(JumpKind::Search),
            "accepting it leaves a search jump for the driver"
        );
        app
    }

    /// The message the cursor is on in the window, if the window holds one.
    fn cursor_id(app: &App) -> Option<i64> {
        app.conversation
            .conversation
            .window
            .get(app.conversation.vim.cursor())
            .map(|message| message.id)
    }

    /// An accepted hit the cache holds opens on its message: the cache seeds the
    /// window, the jump is landed rather than fetched, and the newest page that
    /// follows does not take the reader off it.
    #[test]
    fn an_accepted_hit_in_the_cache_opens_on_its_message_without_a_fetch() {
        let mut app = accepted_search_hit(2);
        let mut state = warm_state();

        open_pass(&mut app, &mut state);

        assert_eq!(app.pending_jump(), None, "no jump is left to fetch");
        assert_eq!(cursor_id(&app), Some(2), "the cursor is on the hit");
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Nothing,
            "only the newest page is on its way"
        );

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=3),
        );

        assert_eq!(
            cursor_id(&app),
            Some(2),
            "the newest page keeps the reader on it"
        );
        assert_eq!(app.pending_jump(), None);
        assert!(
            !matches!(wanted(&app, state.history, Instant::now()), Wanted::Jump(_)),
            "and no jump is asked for"
        );
    }

    /// The newest page does not hold the cached hit: the reader is still taken
    /// to it, by the jump the page's arrival leaves for the driver to fetch.
    #[test]
    fn a_cached_hit_the_newest_page_lacks_is_fetched_as_a_jump() {
        let mut app = accepted_search_hit(2);
        let mut state = warm_state();
        open_pass(&mut app, &mut state);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 5..=8),
        );

        let jump = app.pending_jump().expect("the hit is still wanted");
        assert_eq!((jump.target_id, jump.kind), (2, JumpKind::Search));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Jump(jump)
        );
    }

    /// A hit the cache does not hold is fetched as before, under the same label,
    /// and `Esc` cancels that fetch.
    #[test]
    fn a_hit_the_cache_lacks_is_fetched_and_esc_cancels_it() {
        let mut app = accepted_search_hit(9);
        let mut state = warm_state();
        open_pass(&mut app, &mut state);

        let jump = app.pending_jump().expect("the jump is still wanted");
        assert_eq!(jump.target_id, 9);
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Jump(jump)
        );
        assert_eq!(app.jump_label(), JUMP_SEARCH_LABEL);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert_eq!(app.pending_jump(), None, "`Esc` drops the jump");
        assert_eq!(wanted(&app, state.history, Instant::now()), Wanted::Nothing);
    }

    /// Opening the hit from the cache leaves the read marker owed to the
    /// conversation's newest message, as opening it any other way does.
    #[test]
    fn an_accepted_cached_hit_still_owes_the_read_marker_to_the_newest() {
        let mut app = accepted_search_hit(2);
        let mut state = warm_state();
        open_pass(&mut app, &mut state);

        assert_eq!(latest_read(&app, &mut state), Some((CHAT, 20)));
    }

    /// A resumed open owes the same marker to the newest row the store showed:
    /// the forward page confirms the run later, and the marker does not wait
    /// for it.
    #[test]
    fn a_resumed_open_owes_the_read_marker_to_the_stored_newest() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=30);
        let mut unread = chat(CHAT);
        unread.unread_count = 2;
        unread.last_message_id = Some(30);
        assert!(state.cached.messages.set_chats(&[unread.clone()]));
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![unread]);

        assert!(app.tail_unconfirmed(), "the open is a resume, not a reload");
        assert_eq!(latest_read(&app, &mut state), Some((CHAT, 30)));
    }

    /// An application as the runtime builds it before the first frame.
    fn launching() -> App {
        let mut app = App::new();
        "connecting…".clone_into(&mut app.ui.status);
        app
    }

    /// The conversation the window holds — not the highlight, which a list
    /// that lost the conversation moves off it.
    fn open_id(app: &App) -> i64 {
        app.conversation.conversation.window.chat_id
    }

    fn ready(app: &mut App, state: &mut State, chats: Vec<Chat>) {
        apply_ready_to_screen(
            app,
            state,
            chats,
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );
    }

    /// Before any `Ready`, with no client: the cached list and the first
    /// conversation, seeded — and the status line and the dot still saying
    /// that nothing has connected, because nothing has.
    #[test]
    fn a_warm_start_draws_the_cached_list_and_conversation_before_any_ready() {
        let mut app = launching();
        let mut state = warm_state();

        open_from_cache(&mut app, &mut state);

        assert!(state.client.is_none());
        assert_eq!(
            app.chats().iter().map(|chat| chat.id).collect::<Vec<_>>(),
            vec![CHAT, CHAT + 1]
        );
        assert_eq!(open_id(&app), CHAT);
        assert_eq!(window_ids(&app), vec![1, 2, 3], "the cache is on screen");
        assert!(
            !app.is_fetching(FetchDirection::Latest),
            "nothing asked for"
        );
        assert_eq!(app.status_text(), "connecting…");
        assert_eq!(app.connection(), ConnectionState::Connecting);
        assert_eq!(state.history.cursor, None, "the newest page is still owed");
    }

    /// The `Ready` lands over the cached conversation: the list is refreshed
    /// around it, the reader stays, and the next pass asks only for messages
    /// after the stored newest — never a newest page over rows we already hold.
    #[test]
    fn a_ready_over_the_cached_launch_refreshes_around_it_and_asks_only_for_newer() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=40);
        assert!(
            state
                .cached
                .messages
                .set_chats(&[chat(CHAT), chat(CHAT + 1)])
        );
        open_from_cache(&mut app, &mut state);

        ready(&mut app, &mut state, vec![chat(CHAT + 1), chat(CHAT)]);

        assert_eq!(app.connection(), ConnectionState::Connected);
        assert_eq!(open_id(&app), CHAT, "the reader stays");
        assert_eq!(window_ids(&app).len(), 40);
        assert_eq!(app.list.selected_chat, 1, "the highlight followed the id");
        assert_ne!(app.status_text(), "connecting…", "it has connected");

        scroll_up(&mut app, 1);
        let mut expected = HistoryCursor::new(CHAT);
        expected.reset_to(&messages(CHAT, 1..=40));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, expected),
            "the resume asks after the stored newest id, not for a newest page"
        );
        assert_eq!(
            window_ids(&app).len(),
            40,
            "the cached rows are still on screen"
        );

        app.begin_fetch(FetchDirection::Newer);
        assert_eq!(app.status_text(), REVALIDATING_LABEL);

        page_arrives(
            &mut app,
            &mut state,
            FetchDirection::Newer,
            Some(40),
            messages(CHAT, 41..=43),
        );
        app.tail_confirmed();
        assert_eq!(
            window_ids(&app).last().copied(),
            Some(43),
            "the page appended"
        );
        assert_ne!(app.status_text(), REVALIDATING_LABEL);
    }

    /// The cached conversation is gone from the fresh list: the reconnect rule
    /// holds — the window stays, the highlight goes to the top, and the reader
    /// is told — while the resume still pages from its stored newest id.
    #[test]
    fn a_ready_without_the_cached_conversation_keeps_it_and_pages_from_its_newest() {
        let mut app = launching();
        let mut state = warm_state();
        open_from_cache(&mut app, &mut state);

        ready(&mut app, &mut state, vec![chat(CHAT + 1)]);

        assert_eq!(open_id(&app), CHAT);
        assert_eq!(app.list.selected_chat, 0);
        assert!(
            app.ui.status.contains("no longer"),
            "got {:?}",
            app.ui.status
        );
        assert!(
            matches!(
                wanted(&app, state.history, Instant::now()),
                Wanted::Page(_, cursor) if cursor.newest_loaded_id() == Some(3)
            ),
            "a preserved window is paged from its stored newest id, not re-fetched"
        );
    }

    /// `--chat` naming a cached conversation is opened before the wire answers,
    /// and spent: the `Ready` leaves the reader there.
    #[test]
    fn a_cached_initial_chat_opens_before_the_ready_and_is_spent() {
        let mut app = launching();
        app.set_initial_chat(CHAT + 1);
        let mut state = warm_state();

        open_from_cache(&mut app, &mut state);
        assert_eq!(open_id(&app), CHAT + 1);

        ready(&mut app, &mut state, vec![chat(CHAT), chat(CHAT + 1)]);
        assert_eq!(open_id(&app), CHAT + 1);
        assert_eq!(app.take_initial_chat(), None);
        assert!(!app.ui.status.contains("no chat with id"));
    }

    /// A stored run that already reaches its newest message is drawn from the
    /// store at launch: the only history request asks after the stored newest
    /// id, and no `Latest` page is asked over the rows the reader already has.
    #[test]
    fn a_stored_run_reaches_its_newest_without_a_latest_request() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=30);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![chat(CHAT)]);

        scroll_up(&mut app, 1);
        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=30));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "only what follows the stored newest id is asked for"
        );
        assert_eq!(
            window_ids(&app).len(),
            30,
            "the stored rows are still shown"
        );
    }

    /// A reader who has scrolled back into older history served from the store
    /// keeps that stretch when the app is brought back up: the stretch arrives
    /// with no wire request, and the resume neither reloads the conversation
    /// nor asks for rows the store already showed — the trimmed rows past the
    /// window's newest id are served the same way, and only what follows the
    /// stored run is left for the wire.
    #[tokio::test]
    async fn a_bring_up_keeps_the_older_stretch_the_store_served() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");

        // A previous session stored a long run and its chat list.
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=300),
        );
        seed_state.persist_history(seed_app.chats(), after_the_window());
        if let Some(write) = seed_state.cached.write.take() {
            let _ = write.await.expect("the history write ran");
        }

        // Launch: the newest 200 come from the store, with no client.
        let mut app = launching();
        let mut state = caching_state(&path);
        state.restore_history(HistoryFile::for_test(path.clone()).load().cache);
        state.history.cursor = None;
        open_from_cache(&mut app, &mut state);
        assert!(state.client.is_none(), "no client, so no wire request");
        assert_eq!(open_id(&app), CHAT);
        assert_eq!(
            app.conversation.conversation.window.oldest_id(),
            Some(101),
            "the loaded window is the newest 200"
        );

        // Scroll past it: the older stretch arrives from the store, not the wire.
        scroll_up(&mut app, 199);
        assert!(app.wants_older(), "the reader is at the top of the window");
        assert!(serve_archived_older(&mut app, &mut state, false));
        assert_eq!(
            app.conversation.conversation.window.oldest_id(),
            Some(1),
            "the older stretch is on screen"
        );
        assert!(
            state.client.is_none(),
            "no wire request fetched the stretch"
        );

        // Bring-up over the open conversation: the stretch stays on screen, and
        // the resume asks only for messages after the window's newest id.
        ready(&mut app, &mut state, vec![chat(CHAT)]);
        assert_eq!(
            app.conversation.conversation.window.oldest_id(),
            Some(1),
            "the resume kept the stored stretch on screen"
        );
        // `G` to the last row, then one up: near the end but not following, so
        // the only page wanted follows the window's newest stored id.
        app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        scroll_up(&mut app, 1);
        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=200));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "no request over the rows the store already showed"
        );

        // The store still holds the rows the bounded window trimmed, so the
        // forward stretch is served from it before the wire is asked anything.
        assert!(serve_archived_newer(&mut app, &mut state, false));
        assert_eq!(
            app.conversation.conversation.window.newest_id(),
            Some(300),
            "the trimmed rows are back on screen"
        );
        assert!(
            state.client.is_none(),
            "no wire request fetched the stored rows"
        );
        assert_eq!(
            state
                .history
                .cursor
                .as_ref()
                .and_then(HistoryCursor::newest_loaded_id),
            Some(300),
            "the cursor points above what the store served"
        );
        assert!(
            !serve_archived_newer(&mut app, &mut state, false),
            "the store holds nothing above the stored run"
        );
        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=300));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "only what follows the stored run is asked for"
        );
    }

    /// The forward serve runs through the same read the older one does: the
    /// pass schedules it, the page event lands it, and a store with nothing
    /// above the run yields to the wire instead of reading every tick.
    #[tokio::test]
    async fn a_resume_serves_the_stored_forward_stretch_over_the_page_event() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");

        // A previous session stored a long run; the launch shows its newest
        // 200 rows, and the resume anchors the cursor at them.
        let mut seed_app = app_with_a_conversation(CHAT, 0);
        let mut seed_state = caching_state(&path);
        page_arrives(
            &mut seed_app,
            &mut seed_state,
            FetchDirection::Latest,
            None,
            messages(CHAT, 1..=300),
        );
        seed_state.persist_history(seed_app.chats(), after_the_window());
        if let Some(write) = seed_state.cached.write.take() {
            let _ = write.await.expect("the history write ran");
        }

        let mut app = launching();
        let mut state = caching_state(&path);
        state.restore_history(HistoryFile::for_test(path.clone()).load().cache);
        state.history.cursor = None;
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![chat(CHAT)]);

        // Scroll back into the older stretch: the bounded window trims its
        // newest rows, which the store still holds.
        scroll_up(&mut app, 199);
        assert!(serve_archived_older(&mut app, &mut state, false));
        assert_eq!(
            app.conversation.conversation.window.newest_id(),
            Some(200),
            "the trimmed window ends at the stored run's drained end"
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(schedule_archived_newer(&mut app, &mut state, &tx));
        let Some(AppEvent::Net(event)) = rx.recv().await else {
            panic!("the forward read is scheduled");
        };
        apply(&mut app, &mut state, event);
        assert_eq!(
            app.conversation.conversation.window.newest_id(),
            Some(300),
            "the stored forward stretch is appended"
        );
        assert!(
            state.cached.archive_miss.is_none(),
            "the read that served a page is not a miss"
        );

        // Above the stored run the read is empty, so the pass yields to the
        // wire rather than scheduling the same empty read every tick.
        assert!(schedule_archived_newer(&mut app, &mut state, &tx));
        let Some(AppEvent::Net(event)) = rx.recv().await else {
            panic!("the forward read is scheduled");
        };
        apply(&mut app, &mut state, event);
        assert!(
            !schedule_archived_newer(&mut app, &mut state, &tx),
            "the empty read is not scheduled again"
        );
    }

    /// A live arrival over an unconfirmed stored window is held back rather
    /// than shown past a hole: the forward page that confirms the run lands
    /// first, and the held arrival joins the window contiguous with it.
    #[test]
    fn an_arrival_over_an_unconfirmed_window_waits_for_the_page_that_confirms_it() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 91..=100);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![chat(CHAT)]);
        assert!(app.tail_unconfirmed(), "the stored window is not confirmed");

        // A live arrival lands beyond the stored newest id, before the forward
        // page has filled the stretch up to it.
        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 151..=151).remove(0))),
        );
        assert_eq!(
            window_ids(&app).last(),
            Some(&100),
            "the arrival is not shown past a hole"
        );

        // The confirming forward page fills the run, and the held arrival
        // joins it: one stretch, no gap, the wait over.
        let mut landed = HistoryCursor::new(CHAT);
        landed.reset_to(&messages(CHAT, 91..=100));
        landed.note_newer(50, Some(150), PAGE);
        let generation = state.feed_generation;
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Newer,
                anchor: Some(100),
                cursor: landed,
                generation,
                result: Ok(history_page(messages(CHAT, 101..=150))),
            },
        );
        assert_eq!(
            window_ids(&app),
            (91..=151).collect::<Vec<i64>>(),
            "page and held arrival are one contiguous run"
        );
        assert!(
            !app.tail_unconfirmed(),
            "the page that reached the end confirms the window"
        );
    }

    /// A reader with a stored window, connected and ready to be brought back
    /// up. All three entry points end at the same `Ready`, so the forward
    /// request is asserted once for each of them below.
    fn reconnectable() -> (App, State, tokio::sync::mpsc::UnboundedSender<AppEvent>) {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=30);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        state.cfg = Some(Config::default());
        state.tx = Some(tx.clone());
        (app, state, tx)
    }

    /// The common tail of every bring-up: the `Ready` lands over the stored
    /// window, untouched by any key, and the only page asked for follows its
    /// newest id.
    fn assert_resume_asks_newer(app: &mut App, state: &mut State) {
        ready(app, state, vec![chat(CHAT)]);
        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=30));
        assert_eq!(
            wanted(app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "the bring-up asks after the stored newest id, never a newest page"
        );
    }

    /// A launch that drew the window from the store asks for what came after
    /// it without being touched: the view pinned to the newest stored row is
    /// exactly the reader the missing stretch matters to, and the tail is
    /// confirmed wherever they are scrolled.
    #[test]
    fn an_untouched_launch_asks_for_the_missing_tail() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=30);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![chat(CHAT)]);
        assert!(
            app.conversation.conversation.auto_follow(),
            "the view is pinned to the bottom, the way a launch leaves it"
        );

        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=30));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "no scroll was needed to ask for what came after the store's run"
        );
    }

    /// A reconnect after the tail was confirmed still resumes: the wait is
    /// over, but where the window came from did not change, so the fresh
    /// cursor is anchored at the window's newest row rather than the
    /// conversation being reloaded from the wire.
    #[test]
    fn a_reconnect_after_the_tail_is_confirmed_still_resumes() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=30);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![chat(CHAT)]);

        // The forward page reaches the end of the run: the wait ends, the
        // window grows to 1..=50, and it is still the store's rows extended.
        let mut landed = HistoryCursor::new(CHAT);
        landed.reset_to(&messages(CHAT, 41..=50));
        landed.note_newer(10, Some(50), PAGE);
        let generation = state.feed_generation;
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Newer,
                anchor: Some(30),
                cursor: landed,
                generation,
                result: Ok(history_page(messages(CHAT, 41..=50))),
            },
        );
        assert!(
            !app.tail_unconfirmed(),
            "the confirming page ended the wait"
        );
        assert!(
            app.window_is_cached(),
            "the window is still the store's run"
        );
        assert!(
            app.conversation.conversation.window.exhausted_newer,
            "the old feed's answer settled the direction"
        );

        // A later bring-up over the same window re-anchors rather than
        // reloading it, and the new feed is not trusted on the old one's
        // word: the wait restarts, the stale settlement does not keep it
        // from being asked about what came after the stored newest id.
        ready(&mut app, &mut state, vec![chat(CHAT)]);
        assert!(
            app.tail_unconfirmed(),
            "the fresh feed has not confirmed the window yet"
        );
        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=50));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "the reconnect asks after the confirmed newest id, never a newest page"
        );
    }

    /// `:reconnect` rebuilds around the reader's stored window; the page that
    /// follows is the only one asked for.
    #[tokio::test]
    async fn a_reconnect_command_resumes_from_the_store_without_a_latest_page() {
        let (mut app, mut state, tx) = reconnectable();
        app.request_reconnect();
        drive(&mut app, &mut state, &tx);
        assert!(state.bringing_up, "the command asked for a bring-up");
        assert_resume_asks_newer(&mut app, &mut state);
    }

    /// The automatic reconnect after a feed end takes the same path: no
    /// `Latest` over the rows the store already supplied.
    #[tokio::test]
    async fn an_automatic_reconnect_resumes_from_the_store_without_a_latest_page() {
        let (mut app, mut state, tx) = reconnectable();
        state.reconnect_requested = true;
        drive(&mut app, &mut state, &tx);
        assert!(state.bringing_up, "the feed's end asked for a bring-up");
        assert_resume_asks_newer(&mut app, &mut state);
    }

    /// `:retry` after a failed bring-up ends in the same `Ready`, and asks the
    /// same forward page rather than reloading the conversation.
    #[tokio::test]
    async fn a_retry_resumes_from_the_store_without_a_latest_page() {
        let (mut app, mut state, tx) = reconnectable();
        app.request_retry();
        drive(&mut app, &mut state, &tx);
        assert!(state.bringing_up, "the retry asked for a bring-up");
        assert_resume_asks_newer(&mut app, &mut state);
    }

    /// A stored run short of the wire's newest fetches the missing stretch in
    /// order: each request follows the last id fetched, and the window holds
    /// every id between the stored newest and the page's newest.
    #[test]
    fn a_short_stored_run_fetches_the_missing_stretch_in_order() {
        let mut app = launching();
        let mut state = state_caching(CHAT, 1..=40);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);
        ready(&mut app, &mut state, vec![chat(CHAT)]);
        scroll_up(&mut app, 1);

        let mut cursor = HistoryCursor::new(CHAT);
        cursor.reset_to(&messages(CHAT, 1..=40));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, cursor),
            "the first page follows the stored newest id"
        );

        let mut landed = HistoryCursor::new(CHAT);
        landed.reset_to(&messages(CHAT, 41..=50));
        let generation = state.feed_generation;
        apply(
            &mut app,
            &mut state,
            Event::History {
                direction: FetchDirection::Newer,
                anchor: Some(40),
                cursor: landed,
                generation,
                result: Ok(history_page(messages(CHAT, 41..=50))),
            },
        );
        assert_eq!(
            window_ids(&app),
            (1..=50).collect::<Vec<_>>(),
            "no id is missing between the stored run and the page"
        );
        assert!(
            matches!(
                wanted(&app, state.history, Instant::now()),
                Wanted::Page(FetchDirection::Newer, cursor) if cursor.newest_loaded_id() == Some(50)
            ),
            "the next page follows the one just fetched"
        );
    }

    /// A conversation opened from the store keeps the reactions and pins that
    /// were stored with it, even though no wire page lands to seed them.
    #[test]
    fn a_resumed_window_keeps_its_stored_chips_without_a_page() {
        let mut cache = HistoryCache::default();
        cache.put(CHAT, &messages(CHAT, 1..=3));
        let stored_reaction = reaction("👍", 3);
        assert!(cache.apply_update(&UpdateEvent::ReactionsChanged {
            chat_id: CHAT,
            message_id: 2,
            reactions: vec![stored_reaction.clone()],
        }));
        assert!(cache.apply_update(&UpdateEvent::PinChanged {
            chat_id: CHAT,
            message_ids: vec![3],
            pinned: true,
        }));

        let mut app = launching();
        let mut state = State::default();
        state.restore_history(cache);
        assert!(state.cached.messages.set_chats(&[chat(CHAT)]));
        open_from_cache(&mut app, &mut state);

        assert_eq!(window_ids(&app), vec![1, 2, 3]);
        assert_eq!(
            app.conversation.conversation.reactions(2),
            vec![stored_reaction].as_slice()
        );
        assert!(app.conversation.conversation.is_pinned(3));
    }

    /// `--chat` naming a conversation the cache does not list is left for the
    /// `Ready`: the cached head is open meanwhile, and the fresh list either
    /// holds the id and moves the reader there, or does not and names it.
    #[test]
    fn an_uncached_initial_chat_waits_for_the_ready() {
        let mut app = launching();
        app.set_initial_chat(99);
        let mut state = warm_state();
        open_from_cache(&mut app, &mut state);
        assert_eq!(open_id(&app), CHAT, "the cached head meanwhile");

        ready(&mut app, &mut state, vec![chat(99), chat(CHAT)]);
        assert_eq!(open_id(&app), 99, "the fresh list held it");

        let mut app = launching();
        app.set_initial_chat(99);
        let mut state = warm_state();
        open_from_cache(&mut app, &mut state);

        ready(&mut app, &mut state, vec![chat(CHAT), chat(CHAT + 1)]);
        assert_eq!(open_id(&app), CHAT, "nowhere to go, so it stays");
        assert!(
            app.ui.status.contains("99"),
            "and the id is named: {:?}",
            app.ui.status
        );
    }

    /// A `Ready` with no session closes the cached conversation and forgets
    /// the cache, in memory and on disk, before the form opens: whoever signs
    /// in next may be another account.
    #[test]
    fn a_ready_with_no_session_takes_the_cache_down_before_the_form() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let mut app = launching();
        app.session.credentials_configured = true;
        let mut state = warm_state();
        HistoryFile::for_test(path.clone()).save(&state.cached.messages, None);
        state.set_history_file(HistoryFile::for_test(path.clone()));
        open_from_cache(&mut app, &mut state);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(open_id(&app), 0, "no conversation behind the form");
        assert!(app.chats().is_empty());
        assert_eq!(app.signin_field(), Some(tui::app::LoginField::Phone));
        assert!(state.cached_history(CHAT).is_empty());
        assert!(state.cached.messages.chats().is_empty());
        assert!(!path.exists(), "and the file is gone");
        state.persist_history(app.chats(), after_the_window());
        assert!(!state.cached.dirty, "nothing owed to the file");
    }

    /// A warm launch on `tag`, the cache on disk, and the screen drawn from it.
    fn tagged_launch(path: &Path, tag: HistoryTag) -> (App, State) {
        let mut app = launching();
        let mut state = warm_state();
        HistoryFile::for_test(path.to_path_buf()).save(&state.cached.messages, None);
        state.set_history_file(HistoryFile::for_test(path.to_path_buf()));
        state.restore_history_tag(tag);
        open_from_cache(&mut app, &mut state);
        assert_eq!(open_id(&app), CHAT, "the cache drew the conversation");
        (app, state)
    }

    fn signed_in(user_id: i64, phone: Option<&str>) -> domain::account::Account {
        domain::account::Account {
            user_id,
            phone: phone.map(str::to_owned),
            ..domain::account::Account::default()
        }
    }

    fn assert_cache_gone(app: &App, state: &State, path: &Path) {
        assert_ne!(open_id(app), CHAT, "none of the other account's rows draw");
        assert!(app.chats().iter().all(|chat| chat.id != CHAT));
        assert!(state.cached_history(CHAT).is_empty());
        assert!(state.cached.messages.chats().is_empty());
        assert!(!path.exists(), "and the file is gone");
    }

    /// The cache is tagged with the account it was read for, and a `Ready` for
    /// another account takes it down before the refreshed list draws.
    #[test]
    fn a_ready_for_another_account_discards_the_cache_before_it_draws() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let tag = HistoryTag {
            account_id: Some(1),
            phone: None,
        };
        let (mut app, mut state) = tagged_launch(&path, tag);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT + 1)],
            Ok(signed_in(2, None)),
            tui::SessionStore::Keyring,
        );

        assert_cache_gone(&app, &state, &path);
        assert_eq!(state.cached.tag.account_id, Some(2));
    }

    /// The same for a file that only carries the configured phone.
    #[test]
    fn a_ready_for_another_phone_discards_a_legacy_tagged_cache() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let tag = HistoryTag {
            account_id: None,
            phone: Some("+1555".to_owned()),
        };
        let (mut app, mut state) = tagged_launch(&path, tag);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT + 1)],
            Ok(signed_in(2, Some("+1666"))),
            tui::SessionStore::Keyring,
        );

        assert_cache_gone(&app, &state, &path);
    }

    /// Once an id is known the configured phone is no part of the rule: a
    /// cache tagged with the signed-in account survives any phone, and a
    /// legacy tag the account cannot disprove is kept and re-tagged.
    #[test]
    fn a_cache_tagged_with_the_signed_in_account_survives_a_different_configured_phone() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let cfg = Config {
            phone: Some("+1999".to_owned()),
            ..Config::default()
        };
        let tag = HistoryTag {
            account_id: Some(1),
            phone: None,
        };
        let (mut app, mut state) = tagged_launch(&path, tag);
        state.cfg = Some(cfg);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(signed_in(1, Some("+1888"))),
            tui::SessionStore::Keyring,
        );

        assert!(!state.cached_history(CHAT).is_empty());
        assert!(path.with_extension("db").exists(), "the archive is on disk");
        assert_eq!(open_id(&app), CHAT);

        let legacy = HistoryTag {
            account_id: None,
            phone: Some("+1999".to_owned()),
        };
        let (mut app, mut state) = tagged_launch(&path, legacy);
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT)],
            Ok(signed_in(1, None)),
            tui::SessionStore::Keyring,
        );
        assert!(
            !state.cached_history(CHAT).is_empty(),
            "unknown is no mismatch"
        );
        assert_eq!(state.cached.tag.account_id, Some(1), "re-tagged");
    }

    /// The first write after a `Ready` carries the signed-in id and drops the
    /// legacy phone, and a write before any id keeps the loaded tag.
    #[tokio::test]
    async fn the_write_after_a_ready_is_tagged_with_the_signed_in_id() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("televim.history.json");
        let legacy = HistoryTag {
            account_id: None,
            phone: Some("+1555".to_owned()),
        };
        let (mut app, mut state) = tagged_launch(&path, legacy);
        state.cached.dirty = true;
        persist_list(&mut state, &app).await;
        let loaded = HistoryFile::for_test(path.clone()).load();
        assert_eq!(
            loaded.account.as_deref(),
            Some("+1555"),
            "kept before Ready"
        );

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT)],
            Ok(signed_in(9, None)),
            tui::SessionStore::Keyring,
        );
        state.cached.dirty = true;
        persist_list(&mut state, &app).await;

        let loaded = HistoryFile::for_test(path).load();
        assert_eq!((loaded.account_id, loaded.account), (Some(9), None));
    }

    /// The landing resumes the open conversation's draft into the line, and
    /// a warm launch lets the reader type into it before the wire answers:
    /// either way the `Ready` that follows leaves the words where they are.
    #[test]
    fn the_open_conversations_draft_survives_the_ready() {
        for (what, mut state) in [("warm", warm_state()), ("cold", State::default())] {
            let mut app = launching();
            app.drafts
                .restore(vec![(CHAT, "unsent".to_owned())], Vec::new());
            open_from_cache(&mut app, &mut state);

            ready(&mut app, &mut state, vec![chat(CHAT), chat(CHAT + 1)]);

            assert_eq!(app.input.line.text(), "unsent", "{what}");
        }
    }

    /// A reader typing into the open conversation's line while `connecting…`
    /// is up keeps the line when the `Ready` lands.
    #[test]
    fn ready_leaves_input_focus_with_a_conversation_open() {
        let mut app = launching();
        let mut state = warm_state();
        open_from_cache(&mut app, &mut state);
        app.ui.focus = tui::app::Focus::Input;
        app.input.line.restore("typing".to_owned());

        ready(&mut app, &mut state, vec![chat(CHAT), chat(CHAT + 1)]);

        assert_eq!(app.ui.focus, tui::app::Focus::Input);
        assert_eq!(app.input.line.text(), "typing");
    }

    /// With nothing open the `Ready` lands the reader as it always did.
    #[test]
    fn ready_settles_focus_with_no_conversation_open() {
        let mut app = launching();
        let mut state = State::default();
        app.ui.focus = tui::app::Focus::Input;

        ready(&mut app, &mut state, vec![chat(CHAT), chat(CHAT + 1)]);

        assert_ne!(app.ui.focus, tui::app::Focus::Input);
    }

    /// A bring-up that fails leaves the cached list and conversation readable
    /// under the `offline:` sentence.
    #[test]
    fn a_failed_bring_up_leaves_the_cached_launch_readable() {
        let mut app = launching();
        let mut state = warm_state();
        open_from_cache(&mut app, &mut state);

        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("no route to the datacenter")),
        );

        assert_eq!(app.chats().len(), 2);
        assert_eq!(window_ids(&app), vec![1, 2, 3]);
        assert!(app.status_text().starts_with("offline:"));
        assert_eq!(app.connection(), ConnectionState::Offline);
    }

    /// A cold cache draws nothing, and the `Ready` lands as it always has.
    #[test]
    fn a_cold_cache_launches_as_it_always_has() {
        let mut app = launching();
        let mut state = State::default();

        open_from_cache(&mut app, &mut state);

        assert!(app.chats().is_empty());
        assert_eq!(open_id(&app), 0);
        assert_eq!(app.status_text(), "connecting…");

        ready(&mut app, &mut state, vec![chat(CHAT), chat(CHAT + 1)]);
        assert_eq!(open_id(&app), CHAT);
        assert!(app.conversation.conversation.window.is_empty());
    }

    // ---- reconnecting when the feed ends --------------------------------

    /// One automatic reconnect, and only while nothing else is being brought up:
    /// the caller can tell the two refusals apart by [`State::bringing_up`], so a
    /// bring-up already on its way is left to answer for itself while the spent
    /// attempt is the failure.
    #[test]
    fn an_update_right_after_a_reconnect_does_not_earn_another() {
        let mut app = App::new();
        let mut state = State {
            auto_reconnect_used: true,
            auto_reconnect_at: Some(Instant::now()),
            ..State::default()
        };
        let update = || Event::Update(UpdateEvent::NewMessage(messages(CHAT, 41..=41).remove(0)));

        apply(&mut app, &mut state, update());
        assert!(
            state.auto_reconnect_used,
            "a feed that just died is not stable"
        );

        state.auto_reconnect_at = Instant::now().checked_sub(RECONNECT_STABLE_FOR);
        apply(&mut app, &mut state, update());
        assert!(!state.auto_reconnect_used, "a feed up for the window is");
    }

    #[test]
    fn the_automatic_reconnect_is_allowed_once_and_never_over_a_bring_up() {
        assert!(
            auto_reconnect(&State::default()),
            "the first feed end may rebuild the client"
        );
        assert!(
            !auto_reconnect(&State {
                bringing_up: true,
                ..State::default()
            }),
            "a bring-up already in flight is not stacked on"
        );
        assert!(
            !auto_reconnect(&State {
                auto_reconnect_used: true,
                ..State::default()
            }),
            "the one attempt is spent"
        );
    }

    /// The feed's end says a reconnect is under way and gives up the client. The
    /// sentence is persistent and not a flash: it is replaced by the reconnect's
    /// own answer, not by a clock.
    #[test]
    fn the_feed_ending_says_it_is_reconnecting_and_gives_up_the_client() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        let mut state = State::default();

        apply(&mut app, &mut state, Event::FeedEnded);

        assert_eq!(app.ui.status, "reconnecting");
        assert!(
            state.reconnect_requested,
            "the driver is told to carry the reconnect out"
        );

        // The client flag is observable through the sign-in path, which reports
        // rather than claiming a request is on its way when there is no client.
        app.begin_signin();
        for ch in "123".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(
            app.take_action().is_none(),
            "nothing was queued against a client that is gone"
        );
        assert_eq!(
            app.ui.status, "not connected yet — the client is not up",
            "the client flag was cleared"
        );
    }

    /// The request is read at the top of the pass and issued through the same
    /// single-flight guard the reader's retry uses. On a runtime because a
    /// bring-up is `tokio::spawn`, and a bring-up issued off one is a panic
    /// rather than a request.
    #[tokio::test]
    async fn a_feed_end_brings_the_client_up_again_once() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            ..State::default()
        };

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert!(state.bringing_up, "the bring-up was issued");
        assert!(
            state.auto_reconnect_used,
            "and the one automatic attempt is spent"
        );
        assert!(
            !state.take_reconnect_request(),
            "the request was taken, so a second pass asks for nothing"
        );
    }

    /// A manual reconnect on a live feed cancels it and waits for its end, which
    /// rebuilds once, even though the automatic attempt was already spent.
    #[tokio::test]
    async fn a_reconnect_command_cancels_the_live_feed_and_rebuilds_once() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            feed_cancel: Some(cancel_tx),
            auto_reconnect_used: true,
            ..State::default()
        };

        app.request_reconnect();
        drive(&mut app, &mut state, &tx);

        assert!(cancel_rx.try_recv().is_ok(), "the live feed was cancelled");
        assert!(!state.bringing_up, "no bring-up before the feed has ended");
        assert!(
            !state.auto_reconnect_used,
            "the budget reset for this attempt"
        );

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert!(state.bringing_up, "the feed's end rebuilt the client");
        assert!(
            state.auto_reconnect_used,
            "and that rebuild spent the budget"
        );
    }

    /// With no feed and no client, `:reconnect` starts a bring-up at once, even
    /// though the automatic attempt was already spent.
    #[tokio::test]
    async fn a_reconnect_command_with_no_feed_starts_a_bring_up_now() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            auto_reconnect_used: true,
            ..State::default()
        };

        app.request_reconnect();
        drive(&mut app, &mut state, &tx);

        assert!(state.bringing_up, "the bring-up was issued at once");
        assert!(state.auto_reconnect_used, "and it is the one attempt");
    }

    /// The three states the startup-window guard tells apart.
    #[test]
    fn a_reconnect_waits_only_for_a_feed_that_is_starting() {
        assert!(feed_starting(true, false, ConnectionState::Connected));
        assert!(!feed_starting(true, true, ConnectionState::Reconnecting));
        assert!(!feed_starting(true, false, ConnectionState::Offline));
        assert!(!feed_starting(false, false, ConnectionState::Connected));
    }

    /// A bring-up already running is not stacked on: the command says so.
    #[tokio::test]
    async fn a_reconnect_command_during_a_bring_up_says_so_and_waits() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            bringing_up: true,
            feed_cancel: Some(cancel_tx),
            ..State::default()
        };

        app.request_reconnect();
        drive(&mut app, &mut state, &tx);

        assert_eq!(app.ui.status, "already trying to connect");
        assert!(cancel_rx.try_recv().is_err(), "the live feed is left alone");
    }

    /// A feed that starts is stored, so a later reconnect can cancel it; sign-out
    /// drops it, so the old feed ends quietly.
    #[test]
    fn a_started_feed_is_stored_and_sign_out_drops_it() {
        let mut app = App::new();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let mut state = State::default();

        apply(&mut app, &mut state, Event::FeedStarted(cancel_tx));
        assert!(state.feed_cancel.is_some(), "stored for a later reconnect");

        apply_logged_out(&mut app, &mut state, Ok(()));
        assert!(state.feed_cancel.is_none(), "sign-out drops it");
        assert!(
            cancel_rx.try_recv().is_err(),
            "the dropped sender tells the old feed to stop quietly"
        );
    }

    /// The second feed end before any update has arrived is not another rebuild:
    /// the one attempt is gone, so it lands on the reader-visible failure.
    #[test]
    fn a_second_feed_end_without_an_update_says_offline() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            auto_reconnect_used: true,
            ..State::default()
        };

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert!(
            app.ui.status.starts_with("offline:") && app.ui.status.contains("feed"),
            "got {:?}",
            app.ui.status
        );
        assert!(!state.bringing_up, "and it is not a bring-up");
    }

    /// An update is the feed working, so it earns the next automatic reconnect:
    /// otherwise a reconnect to a feed that immediately ends again would rebuild
    /// the client for ever.
    #[test]
    fn an_update_earns_the_next_automatic_reconnect() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State {
            auto_reconnect_used: true,
            ..State::default()
        };

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 4..=4).remove(0))),
        );

        assert!(
            !state.auto_reconnect_used,
            "a working feed re-arms the one reconnect"
        );
    }

    // ---- connection state -------------------------------------------------

    /// A state built before any event is a launch, and a launch is waiting for
    /// its `Ready`: the state agrees with the `"connecting…"` the runtime
    /// writes before the first bring-up answers.
    #[test]
    fn a_new_app_starts_connecting() {
        assert_eq!(App::new().connection(), ConnectionState::Connecting);
    }

    /// A chat-list retry in progress is a rebuild being waited out: the state
    /// holds reconnecting beside the sentence that says how long.
    #[test]
    fn a_chat_list_retry_marks_the_connection_as_reconnecting() {
        let mut app = App::new();
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::ChatListRetrying(ChatListRetry {
                reason: ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
                    code: 420,
                    name: "FLOOD_WAIT".to_owned(),
                    value: Some(31),
                })),
                delay: Duration::from_secs(31),
                attempt: 1,
                attempts: CHAT_LIST_ATTEMPTS,
            }),
        );

        assert_eq!(app.connection(), ConnectionState::Reconnecting);
        assert!(
            app.ui.status.contains("retrying in 31s"),
            "the sentence is untouched: {:?}",
            app.ui.status
        );
    }

    /// The feed's wait is the launch's wait, and the state beside it is the
    /// same one.
    #[test]
    fn a_feed_retry_marks_the_connection_as_reconnecting() {
        let mut app = App::new();
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::FeedRetrying(FeedRetry {
                reason: ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
                    code: 420,
                    name: "FLOOD_WAIT".to_owned(),
                    value: Some(31),
                })),
                delay: Duration::from_secs(31),
                attempt: 1,
                attempts: CHAT_LIST_ATTEMPTS,
            }),
        );

        assert_eq!(app.connection(), ConnectionState::Reconnecting);
        assert!(
            app.ui.status.contains("retrying in 31s"),
            "the sentence is untouched: {:?}",
            app.ui.status
        );
    }

    /// The feed's end asks for a rebuild: reconnecting, in words and in state.
    #[test]
    fn a_feed_end_marks_the_connection_as_reconnecting() {
        let mut app = App::new();
        let mut state = State::default();
        app.set_connection(ConnectionState::Connected);

        apply(&mut app, &mut state, Event::FeedEnded);

        assert_eq!(app.connection(), ConnectionState::Reconnecting);
        assert_eq!(app.ui.status, "reconnecting");
    }

    /// A spent budget is the reader-visible failure: the second feed end before
    /// any update lands as `offline:`, and the state lands as offline with it.
    #[test]
    fn an_exhausted_reconnect_marks_the_connection_as_offline() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            auto_reconnect_used: true,
            ..State::default()
        };
        app.set_connection(ConnectionState::Reconnecting);

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert_eq!(app.connection(), ConnectionState::Offline);
        assert_eq!(app.ui.status, "offline: the update feed ended again");
    }

    /// A bring-up that failed says `offline:`, and the state says offline with
    /// it.
    #[test]
    fn an_offline_marks_the_connection_as_offline() {
        let mut app = App::new();
        let mut state = State::default();
        app.set_connection(ConnectionState::Connected);

        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("connection reset")),
        );

        assert_eq!(app.connection(), ConnectionState::Offline);
        assert_eq!(app.ui.status, "offline: connection reset");
    }

    /// An update is the feed working: the connection holds connected, and the
    /// one reconnect the working feed earned is re-armed as before.
    #[test]
    fn an_update_marks_the_connection_as_connected() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State {
            auto_reconnect_used: true,
            ..State::default()
        };
        app.set_connection(ConnectionState::Reconnecting);

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 4..=4).remove(0))),
        );

        assert_eq!(app.connection(), ConnectionState::Connected);
        assert!(
            !state.auto_reconnect_used,
            "a working feed still re-arms the one reconnect"
        );
    }

    /// A `Ready` is the client being up: connected, from whatever held before.
    #[test]
    fn a_ready_marks_the_connection_as_connected() {
        let mut app = App::new();
        let mut state = State::default();
        app.set_connection(ConnectionState::Reconnecting);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(app.connection(), ConnectionState::Connected);
    }

    // ---- feed errors that recover, then exhaust ---------------------------

    /// A feed failure below the bound is waited out on the feed, not escalated:
    /// the policy answers `Some`, which is the pump sleeping and reading on —
    /// so no rebuild is asked for and nothing says `offline:`.
    #[test]
    fn a_feed_error_below_the_bound_schedules_a_wait_not_a_rebuild() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Network(
            "connection reset".to_owned(),
        )));

        assert!(
            feed_error_retry(0, &error).is_some(),
            "the first failure is waited out"
        );
        assert!(
            feed_error_retry(CHAT_LIST_ATTEMPTS - 1, &error).is_some(),
            "and so is the last one inside the bound"
        );

        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::default();

        drive(&mut app, &mut state, &tx);

        assert!(!state.reconnect_requested, "no rebuild is asked for");
        assert!(!state.bringing_up, "and none is in flight");
        assert!(
            !app.ui.status.starts_with("offline:"),
            "and nothing says it: {:?}",
            app.ui.status
        );
    }

    /// Past the bound the pump gives up the feed — `None` is what sends it to
    /// record the position and report the end — which is the feed's end asking
    /// for the one rebuild. The retries before it spend nothing of the
    /// reconnect; only the rebuild the driver issues consumes it (Q4). The
    /// `Ready` that answers keeps the reader's place and drops the stale
    /// anchors.
    #[tokio::test]
    async fn a_feed_that_keeps_failing_is_rebuilt_around_the_reader() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Network(
            "connection reset".to_owned(),
        )));

        assert_eq!(
            feed_error_retry(CHAT_LIST_ATTEMPTS, &error),
            None,
            "the bound is what ends the feed"
        );

        let mut app = App::new();
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(1);
        app.select_chat(0);
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        for character in "half a th".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        // Leaving the conversation parks the draft under it; the window the
        // reader is in is loaded after, so it is the one the rebuild finds.
        app.select_chat(1);
        app.apply_latest(messages(CHAT + 1, 1..=2));
        let read_at = app.conversation.vim.cursor();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            history: History {
                cursor: Some(HistoryCursor::new(CHAT + 1)),
                jump: Some(Jump {
                    peer_id: CHAT + 1,
                    target_id: 20,
                    kind: JumpKind::Unread,
                }),
                retry_at: Some(Instant::now() + RETRY),
                retry_peer: None,
                full: false,
            },
            ..State::default()
        };

        // What the pump sends on exhaustion, after recording the position.
        apply(&mut app, &mut state, Event::FeedEnded);

        assert!(
            state.reconnect_requested,
            "the driver is told to carry the reconnect out"
        );
        assert!(
            !state.auto_reconnect_used,
            "the retries and the request spend nothing of the one reconnect"
        );

        drive(&mut app, &mut state, &tx);

        assert!(state.bringing_up, "the bring-up was issued");
        assert!(
            state.auto_reconnect_used,
            "and only the rebuild consumes the one attempt"
        );

        // What the rebuild answers with. The old client is still the screen's
        // until this lands; the re-fetch only reorders the list.
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT + 1), chat(CHAT)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id,
            CHAT + 1,
            "the conversation the reader was in is still the one on screen"
        );
        assert_eq!(
            app.conversation.conversation.window.len(),
            2,
            "with its loaded window intact"
        );
        assert_eq!(
            app.conversation.vim.cursor(),
            read_at,
            "and the reader where they were"
        );
        assert_eq!(
            app.list.selected_chat, 0,
            "the highlight followed the conversation's id into the reordered list"
        );
        assert_eq!(state.history.cursor, None, "the cursor goes");
        assert_eq!(state.history.jump, None, "and the jump on its way");
        assert_eq!(state.history.retry_at, None, "and the retry gate");

        // The draft parked under the other conversation is not a fact about
        // the page on show, so the rebuild leaves it alone.
        app.select_chat(1);
        assert_eq!(
            app.input.line.text(),
            "half a th",
            "and the parked draft is still where it was left"
        );
    }

    /// The rebuild the exhausted feed asked for is the one automatic attempt,
    /// so a second feed end before any update has arrived is the
    /// reader-visible failure rather than another rebuild.
    #[tokio::test]
    async fn a_second_exhausted_feed_end_before_any_update_says_the_feed_ended_again() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            ..State::default()
        };

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);
        assert!(state.auto_reconnect_used, "the one attempt is spent");

        // The rebuild answers with its own failure rather than a client, and
        // no update arrives to re-arm the reconnect.
        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("connection reset")),
        );
        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            app.ui.status, "offline: the update feed ended again",
            "got {:?}",
            app.ui.status
        );
        assert!(!state.bringing_up, "and it is not a bring-up");
    }

    // ---- feed sentences that stay up ------------------------------------

    /// The regression `status_until` is: a flash deadline left over from
    /// something transient must not take a persistent feed sentence down on the
    /// next tick. Fired through `drive`, which is the clock that would do it.
    #[test]
    fn a_reconnecting_feed_sentence_survives_the_tick() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::default();
        app.flash("something went wrong");

        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert_eq!(app.ui.status, "reconnecting", "got {:?}", app.ui.status);
    }

    /// The same deadline, cleared the same way, on the failure slot: an
    /// `offline:` is not a thing that passes on its own either.
    #[test]
    fn an_offline_sentence_survives_longer_than_a_flash() {
        let mut app = App::new();
        let mut state = State::default();
        app.flash("something went wrong");

        apply(
            &mut app,
            &mut state,
            Event::Offline(anyhow::anyhow!("connection reset")),
        );

        assert_eq!(app.ui.status, "offline: connection reset");
        assert!(
            !app.expire_status(Instant::now() + Duration::from_secs(10)),
            "the sentence does not go away on its own: {:?}",
            app.ui.status
        );
    }

    /// The whole visible sequence of an exhaustion with no reconnect left: the
    /// waits name their reason, wait and count, and the end past the bound is
    /// the reader-visible failure rather than another rebuild.
    #[test]
    fn an_exhausted_feed_end_with_no_reconnect_left_says_offline() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            // A previous rebuild spent the one attempt, and no update has
            // arrived since to re-arm it.
            auto_reconnect_used: true,
            ..State::default()
        };
        let retry = || FeedRetry {
            reason: ProtoError::Framework(FrameworkError::Request(RequestError::Network(
                "connection reset".to_owned(),
            ))),
            delay: RETRY,
            attempt: 0,
            attempts: CHAT_LIST_ATTEMPTS,
        };
        app.flash("something went wrong");

        for attempt in 1..=CHAT_LIST_ATTEMPTS {
            apply(
                &mut app,
                &mut state,
                Event::FeedRetrying(FeedRetry { attempt, ..retry() }),
            );
        }

        assert!(
            app.ui.status.contains("connection reset")
                && app
                    .ui
                    .status
                    .contains(&format!("{CHAT_LIST_ATTEMPTS}/{CHAT_LIST_ATTEMPTS}")),
            "the last wait is still waited out loud: {:?}",
            app.ui.status
        );

        // Past the bound the pump records the position and reports the end.
        apply(&mut app, &mut state, Event::FeedEnded);
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            app.ui.status, "offline: the update feed ended again",
            "got {:?}",
            app.ui.status
        );
        assert!(!state.bringing_up, "and it is not a bring-up");
        assert!(
            !app.expire_status(Instant::now() + Duration::from_secs(10)),
            "and the failure stays up: {:?}",
            app.ui.status
        );
    }

    /// The way out of that failure is the reader's own `:retry`: unlike the
    /// automatic reconnect it is not a budgeted attempt, so it re-runs the
    /// bring-up — whose chat-list budget starts over inside it — and leaves
    /// the spent flag for the next update to clear.
    #[tokio::test]
    async fn a_retry_after_an_exhausted_feed_brings_the_client_up_again() {
        let mut app = App::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            cfg: Some(Config::default()),
            tx: Some(tx.clone()),
            auto_reconnect_used: true,
            ..State::default()
        };
        app.ui.status = "offline: the update feed ended again".to_owned();

        app.request_retry();
        drive(&mut app, &mut state, &tx);

        assert!(state.bringing_up, "the bring-up was issued");
        assert!(
            !app.take_retry_request(),
            "the request was taken, so a second pass asks for nothing"
        );
        assert!(
            state.auto_reconnect_used,
            "the manual retry spends nothing of the automatic one"
        );
        assert_eq!(app.ui.status, "reconnecting", "got {:?}", app.ui.status);
    }

    /// The feed's event reaches the windows through the same call the screen's
    /// own tests pin, so this is only that the wiring is there at all.
    #[test]
    fn an_update_reaches_the_open_conversation() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::NewMessage(messages(CHAT, 4..=4).remove(0))),
        );

        assert_eq!(app.conversation.conversation.window.newest_id(), Some(4));
    }

    /// "Deleted 200 of 250" and "failed" are different events: one leaves a
    /// conversation to finish cleaning up, the other leaves the same one. Only the
    /// first is actionable, so it is the one the status line carries.
    #[test]
    fn a_deletion_that_got_part_way_says_how_far() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let partial = || {
            ProtoError::from(FrameworkError::PartialDelete {
                deleted: 200,
                source: Box::new(RequestError::Network("reset".to_owned())),
            })
        };

        assert_eq!(deleted_before_failure(&partial()), Some(200));

        apply_deleted(&mut app, CHAT, &[1, 2, 3], Err(partial()));

        assert_eq!(
            app.ui.status, "delete: 200 of 3 went through, the rest did not",
            "got {:?}",
            app.ui.status
        );
    }

    #[test]
    fn a_deletion_that_failed_before_it_started_is_reported_as_a_plain_failure() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let failed = || {
            ProtoError::from(FrameworkError::Request(RequestError::Network(
                "reset".to_owned(),
            )))
        };

        assert_eq!(deleted_before_failure(&failed()), None);

        apply_deleted(&mut app, CHAT, &[1], Err(failed()));

        assert_eq!(
            app.ui.status, "delete: network error: reset",
            "got {:?}",
            app.ui.status
        );
    }

    /// A forward that lands names the destination, and the count is what landed.
    #[test]
    fn a_forward_that_lands_names_the_destination() {
        let mut app = forward_app();

        apply_forwarded(&mut app, CHAT, DEST, 3, Ok(3));

        assert_eq!(
            app.ui.status, "Forwarded 3 message(s) to chat-9",
            "got {:?}",
            app.ui.status
        );
    }

    /// A partial forward says how many landed of how many were asked for, and
    /// names the source, since the rest can be found there.
    #[test]
    fn a_partial_forward_counts_what_landed_and_names_the_source() {
        let mut app = forward_app();
        let partial = ProtoError::from(FrameworkError::PartialForward {
            forwarded: 40,
            source: Box::new(RequestError::Network("reset".to_owned())),
        });

        apply_forwarded(&mut app, CHAT, DEST, 100, Err(partial));

        assert_eq!(
            app.ui.status, "Forwarded 40 of 100 message(s) from chat-7; the rest failed",
            "got {:?}",
            app.ui.status
        );
    }

    /// The wire's content-protection refusal names the source, because that is the
    /// conversation that does not allow it.
    #[test]
    fn a_refused_forward_names_the_source() {
        let mut app = forward_app();
        let refused = ProtoError::from(FrameworkError::Request(RequestError::Rpc {
            code: 406,
            name: "CHAT_FORWARDS_RESTRICTED".to_owned(),
            value: None,
        }));

        assert!(is_forward_refusal(&refused));
        apply_forwarded(&mut app, CHAT, DEST, 2, Err(refused));

        assert_eq!(
            app.ui.status, "chat-7 does not allow forwarding",
            "got {:?}",
            app.ui.status
        );
    }

    /// Only the content-protection name is a refusal; a flood wait or a plain
    /// network failure is reported as the failure it is.
    #[test]
    fn only_the_protected_content_name_is_a_forward_refusal() {
        let flood = ProtoError::from(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(31),
        }));
        let network = ProtoError::from(FrameworkError::Request(RequestError::Network(
            "reset".to_owned(),
        )));

        assert!(!is_forward_refusal(&flood));
        assert!(!is_forward_refusal(&network));
    }

    /// A forward that failed before anything landed is a plain failure line.
    #[test]
    fn a_forward_that_failed_outright_is_a_plain_failure() {
        let mut app = forward_app();
        let failed = ProtoError::from(FrameworkError::Request(RequestError::Network(
            "reset".to_owned(),
        )));

        apply_forwarded(&mut app, CHAT, DEST, 2, Err(failed));

        assert_eq!(
            app.ui.status, "forward: network error: reset",
            "got {:?}",
            app.ui.status
        );
    }

    /// A failure for a conversation the reader has left is not worth a line they
    /// cannot act on.
    #[test]
    fn a_deletion_that_failed_elsewhere_is_silent() {
        let mut app = app_with_a_conversation(CHAT, 3);

        apply_deleted(
            &mut app,
            CHAT + 1,
            &[1],
            Err(ProtoError::from(FrameworkError::PartialDelete {
                deleted: 200,
                source: Box::new(RequestError::Network("reset".to_owned())),
            })),
        );

        assert_eq!(app.ui.status, "televim", "got {:?}", app.ui.status);
    }

    // ---- what a send answers --------------------------------------------
    /// A result for a conversation the reader has left must still free the send
    /// key: the gate is released before the conversation is checked, because a
    /// return that happened first would wedge it with no visible symptom.
    #[test]
    fn a_send_result_frees_the_key_even_for_a_conversation_that_was_left() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let temp_id = app.conversation.conversation.queue_send("hi", None);
        app.begin_send(temp_id);

        // The reader opens another conversation while the send is on its way.
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(1);
        assert_eq!(
            app.conversation.sending,
            Some(temp_id),
            "the send is still in flight"
        );

        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert!(
            app.conversation.sending.is_none(),
            "a dropped result must not leave the send key wedged"
        );
    }

    /// The other half: the result changes nothing in the conversation the reader
    /// opened, because it was not for that one.
    #[test]
    fn a_send_result_for_a_conversation_that_is_no_longer_open_changes_nothing() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let temp_id = app.conversation.conversation.queue_send("hi", None);
        app.begin_send(temp_id);
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(1);

        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                result: Ok(messages(CHAT, 99..=99).remove(0)),
            },
        );

        assert!(
            app.conversation.conversation.window.is_empty(),
            "the conversation the reader opened is still empty"
        );
    }

    /// Composing in another chat queues text without releasing the active send.
    #[test]
    fn a_send_in_flight_allows_queueing_after_a_conversation_change() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let temp_id = app.conversation.conversation.queue_send("first", None);
        app.begin_send(temp_id);
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(1);

        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        for character in "second".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert_eq!(app.snapshot_sends().len(), 1);
        assert!(
            app.conversation
                .conversation
                .window
                .iter()
                .any(|message| message.text == "second")
        );
        assert!(app.is_sending(), "the first send still owns the gate");
    }

    /// A media result cannot confirm another chat's reused placeholder id.
    #[test]
    fn a_stale_result_does_not_confirm_a_placeholder_reissued_the_same_id() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let old_temp = app.conversation.conversation.queue_send("first", None);
        app.begin_send(old_temp);
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(1);

        // Different conversations may reuse the same local identifier.
        let new_temp = app.conversation.conversation.queue_send("second", None);
        app.begin_send(new_temp);
        assert_eq!(
            new_temp, old_temp,
            "the re-created view reissues the placeholder id"
        );

        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id: old_temp,
                result: Ok(messages(CHAT, 99..=99).remove(0)),
            },
        );

        assert_eq!(
            app.conversation
                .conversation
                .message(new_temp)
                .map(|message| message.status),
            Some(MessageStatus::Sending),
            "a result for another conversation must not confirm this one's message"
        );
        assert!(
            app.conversation.conversation.window.newest_id().is_none(),
            "and the real message did not land here"
        );
    }

    #[test]
    fn a_send_result_replaces_the_placeholder_the_reader_was_shown() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let temp_id = app.conversation.conversation.queue_send("hi", None);
        app.begin_send(temp_id);

        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                result: Ok(messages(CHAT, 4..=4).remove(0)),
            },
        );

        assert!(
            app.conversation.conversation.message(temp_id).is_none(),
            "the placeholder left"
        );
        assert_eq!(app.conversation.conversation.window.newest_id(), Some(4));
        assert!(app.conversation.sending.is_none(), "the key is free again");
    }

    #[test]
    fn a_failed_send_keeps_the_message_and_says_why() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let temp_id = app.conversation.conversation.queue_send("hi", None);
        app.begin_send(temp_id);

        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::Sent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert_eq!(
            app.conversation
                .conversation
                .message(temp_id)
                .map(|message| message.status),
            Some(MessageStatus::Failed),
            "the reader's message stays, marked as failed"
        );
        assert!(
            app.conversation.conversation.failure(temp_id).is_some(),
            "and it carries a reason"
        );
        assert!(
            app.conversation.sending.is_none(),
            "the key is free to try again"
        );
    }

    /// A flood wait is a delay, not a freeze: it is labelled with the wait it
    /// asks for, and the key is freed at once rather than for the whole wait.
    #[test]
    fn a_flood_wait_is_labelled_with_the_wait_it_asks_for() {
        let error = ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(42),
        }));

        assert_eq!(failure_reason(&error), "flood wait, retry in 42s");
    }

    #[test]
    fn anything_else_is_labelled_with_its_own_description() {
        let error = ProtoError::Framework(FrameworkError::UnknownPeer(CHAT));

        assert!(
            failure_reason(&error).contains("peer cache"),
            "got {:?}",
            failure_reason(&error)
        );
    }

    // ---- what a search answers ------------------------------------------

    /// A search whose matches are the given places.
    ///
    /// The local pass is skipped: these tests are about matching an *answer* to
    /// the question it was asked for, and a real window would only give the
    /// fixture a list it then has to be reasoned about. The query is left as
    /// *answering an unrelated search* would.
    fn awaiting(query: &str) -> App {
        let mut app = app_with_a_conversation(CHAT, 3);
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in query.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = app.take_action();
        app
    }

    #[test]
    fn a_search_result_lands_on_the_match_list() {
        let mut app = awaiting("text");
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT,
                query: "text".to_owned(),
                result: Ok(SearchResults {
                    ids: vec![1, 3],
                    total: 2,
                }),
            },
        );

        assert_eq!(app.search_query(), Some("text"));
        assert_eq!(app.search().ids().to_vec(), vec![1, 3]);
        assert_eq!(app.search().total(), 2);
    }

    #[test]
    fn a_search_result_for_another_conversation_is_dropped() {
        let mut app = awaiting("text");
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT + 1,
                query: "text".to_owned(),
                result: Ok(SearchResults {
                    ids: vec![9],
                    total: 1,
                }),
            },
        );

        assert_eq!(
            app.search().source(),
            domain::search::SearchSource::Local,
            "the local list is still the one on screen"
        );
        assert_eq!(app.search().total(), 3, "and not the dropped answer's");
    }

    #[test]
    fn a_search_result_for_a_replaced_query_is_dropped() {
        let mut app = awaiting("first");
        let mut state = State::default();
        // The first search is answered, and the reader then types another.
        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT,
                query: "first".to_owned(),
                result: Ok(SearchResults {
                    ids: vec![2],
                    total: 1,
                }),
            },
        );
        let _ = app.take_action();
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in "second".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = app.take_action();

        // The answer to the first search arrives while the second is being
        // asked for: it must not overwrite what the reader is looking at.
        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT,
                query: "first".to_owned(),
                result: Ok(SearchResults {
                    ids: vec![3],
                    total: 1,
                }),
            },
        );

        assert_eq!(
            app.search_query(),
            Some("second"),
            "the query the reader is asking still stands"
        );
        assert_eq!(
            app.search().total(),
            0,
            "and the second search's own local list is untouched"
        );
    }

    /// A failed search leaves the local list alone, and — the natural wrong
    /// wiring — must not hold up history paging.
    #[test]
    fn a_failed_search_keeps_the_local_list_and_does_not_stall_paging() {
        let mut app = awaiting("text");
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT,
                query: "text".to_owned(),
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
            },
        );

        assert_eq!(
            app.search().ids().to_vec(),
            vec![1, 2, 3],
            "the reader asked a question and the window answered it"
        );
        assert!(
            state.history.retry_at.is_none(),
            "search failure must not hold every direction of history paging"
        );
    }

    #[test]
    fn a_flood_wait_on_a_search_is_labelled_with_the_wait_it_asks_for() {
        let mut app = awaiting("text");
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT,
                query: "text".to_owned(),
                result: Err(ProtoError::Framework(FrameworkError::Request(
                    RequestError::Rpc {
                        code: 420,
                        name: "FLOOD_WAIT".to_owned(),
                        value: Some(42),
                    },
                ))),
            },
        );

        assert!(
            app.search().label().contains("flood wait, retry in 42s"),
            "got {:?}",
            app.search().label()
        );
    }

    // ---- what a global search answers -----------------------------------

    /// A global page carrying the given `(chat, message, text)` hits, newest
    /// first, as the proto layer hands them over, with nowhere to continue.
    fn global_answer(
        hits: &[(i64, i64, &str)],
        total: usize,
    ) -> proto::search::GlobalSearchResults {
        global_page(hits, total, None)
    }

    /// The same, naming the cursor a later page starts after.
    fn global_page(
        hits: &[(i64, i64, &str)],
        total: usize,
        next: Option<proto::search::GlobalCursor>,
    ) -> proto::search::GlobalSearchResults {
        proto::search::GlobalSearchResults {
            hits: hits
                .iter()
                .map(|&(chat_id, message_id, text)| proto::search::GlobalHit {
                    chat_id,
                    message_id,
                    text: text.to_owned(),
                    media: None,
                    sent_at: None,
                    outgoing: false,
                })
                .collect(),
            total,
            next,
        }
    }

    /// A cursor for `message_id` in the test conversation.
    fn cursor(message_id: i64) -> proto::search::GlobalCursor {
        proto::search::GlobalCursor {
            rate: 100,
            peer: proto::search::GlobalPeer::User(CHAT),
            message_id,
        }
    }

    /// `count` hits in the test conversation, identified from `first` upward.
    fn page_of(first: i64, count: i64) -> Vec<(i64, i64, &'static str)> {
        (first..first + count).map(|id| (CHAT, id, "hit")).collect()
    }

    /// The flood wait the server answers with.
    fn flood_wait(seconds: u32) -> ProtoError {
        ProtoError::Framework(FrameworkError::Request(RequestError::Rpc {
            code: 420,
            name: "FLOOD_WAIT".to_owned(),
            value: Some(seconds),
        }))
    }

    #[test]
    fn a_global_answer_lands_on_the_global_state() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_answer(
                    &[(CHAT, 4, "hello two"), (CHAT, 1, "hello one")],
                    9,
                )),
                append: false,
            },
        );

        assert_eq!(app.global_search().spec(), Some(&spec));
        assert!(!app.global_search().in_flight());
        assert_eq!(app.global_search().hits().len(), 2);
        assert_eq!(app.global_search().hits()[0].message_id, 4);
        assert_eq!(app.global_search().hits()[0].display_body(), "hello two");
        assert_eq!(app.global_search().hits()[1].message_id, 1);
        assert_eq!(app.global_search().total(), 9, "the server's total stands");
    }

    #[test]
    fn a_media_only_hit_shows_the_token_for_its_kind() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("pic");
        app.begin_global_search(&spec);
        let mut answer = global_answer(&[(CHAT, 1, "")], 1);
        answer.hits[0].media = Some(MediaKind::Photo);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec,
                result: Ok(answer),
                append: false,
            },
        );

        assert_eq!(app.global_search().hits()[0].display_body(), "[image]");
    }

    #[test]
    fn a_global_answer_replaces_rather_than_joins_what_was_there() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_answer(&[(CHAT, 1, "old")], 1)),
                append: false,
            },
        );

        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec,
                result: Ok(global_answer(&[(CHAT, 2, "new")], 1)),
                append: false,
            },
        );

        assert_eq!(app.global_search().hits().len(), 1);
        assert_eq!(app.global_search().hits()[0].display_body(), "new");
    }

    /// An answer for a spec the reader has replaced lands nowhere: the hits stay
    /// the newer search's, and the late page's cursor is not kept.
    #[test]
    fn a_late_first_page_does_not_displace_a_newer_search() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let first = SearchSpec::plain("first");
        let second = SearchSpec::plain("second");
        app.begin_global_search(&first);
        app.begin_global_search(&second);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: first,
                result: Ok(global_page(&[(CHAT, 1, "first hit")], 250, Some(cursor(1)))),
                append: false,
            },
        );

        assert_eq!(app.global_search().spec(), Some(&second));
        assert!(
            app.global_search().in_flight(),
            "still waiting on the second"
        );
        assert!(
            app.global_search().hits().is_empty(),
            "and not the first's hits"
        );
        assert!(
            state.global_next.is_none(),
            "a page nobody is waiting for leaves no cursor behind"
        );
    }

    /// A first page that fails for a search the reader has replaced must not take
    /// the newer search's cursor with it: the newer search still has to page.
    #[test]
    fn a_late_failed_first_page_keeps_the_newer_searchs_cursor() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let slow = SearchSpec::plain("slow");
        let newer = SearchSpec::plain("newer");
        app.begin_global_search(&slow);
        app.begin_global_search(&newer);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: newer.clone(),
                result: Ok(global_page(&page_of(1, 100), 250, Some(cursor(100)))),
                append: false,
            },
        );

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: slow,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
                append: false,
            },
        );

        assert_eq!(app.global_search().len(), 100, "the newer rows stand");
        assert_eq!(
            state
                .global_next
                .as_ref()
                .map(|(spec, cursor)| (spec, *cursor)),
            Some((&newer, cursor(100))),
            "and the newer search can still ask for its next page"
        );
    }

    /// A failed first page leaves nothing to show, so the rows and the cursor go.
    #[test]
    fn a_failed_first_page_clears_the_rows() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
                append: false,
            },
        );

        assert!(app.global_search().hits().is_empty());
        assert!(app.global_search().label(0).contains("search failed"));
        assert!(state.global_next.is_none());
    }

    /// A failed global search leaves the open conversation alone, and must not
    /// hold history paging: `retry_at` keeps exactly the value it had.
    #[test]
    fn a_failed_global_search_keeps_the_conversation_and_the_paging_gate() {
        let mut app = awaiting("text");
        let mut state = State::default();
        let gate = Instant::now() + RETRY;
        state.history.retry_at = Some(gate);
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec,
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
                append: false,
            },
        );

        assert_eq!(
            app.search().ids().to_vec(),
            vec![1, 2, 3],
            "the open conversation's matches are untouched"
        );
        assert_eq!(
            state.history.retry_at,
            Some(gate),
            "the paging gate is not moved"
        );
        assert!(app.global_search().label(0).contains("search failed"));
    }

    /// A flood wait is a pause, not a failure: the rows already fetched stay, the
    /// cursor stays with them, and the label names the wait it asks for.
    #[test]
    fn a_flood_wait_pauses_and_keeps_the_rows() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_page(&page_of(100, 2), 250, Some(cursor(100)))),
                append: false,
            },
        );
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Err(flood_wait(42)),
                append: true,
            },
        );

        assert!(app.global_search().is_paused());
        assert!(!app.global_search().in_flight());
        assert_eq!(app.global_search().hits().len(), 2, "nothing is discarded");
        assert_eq!(app.global_dropped(), 0);
        assert_eq!(
            state.global_next.as_ref().map(|(_, cursor)| *cursor),
            Some(cursor(100)),
            "the cursor is kept so the resume asks for the same page"
        );
        assert!(
            app.global_search()
                .label(0)
                .contains("paused: retry in 42s"),
            "got {:?}",
            app.global_search().label(0)
        );
    }

    /// Once the wait the server asked for has run out, the withheld page is asked
    /// for again — with no key, and without losing what is already shown.
    #[test]
    fn a_pause_resumes_when_the_wait_expires() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_page(&page_of(100, 2), 250, Some(cursor(100)))),
                append: false,
            },
        );
        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Err(flood_wait(42)),
                append: true,
            },
        );

        let until = app
            .global_search()
            .paused_until()
            .expect("a pause names its end");
        let start = until
            .checked_sub(Duration::from_secs(42))
            .expect("the test clock is after the epoch");

        assert_eq!(
            take_resumed_search(&mut app, &state, start),
            None,
            "nothing is asked for while the wait is still running"
        );
        assert!(app.global_search().is_paused());

        assert_eq!(
            take_resumed_search(&mut app, &state, until),
            Some(Action::MoreGlobal { spec: spec.clone() }),
            "the same page, once the wait has passed"
        );
        assert!(!app.global_search().is_paused());
        assert!(
            app.global_search().is_paging(),
            "the resume is one request, not one per pass"
        );
        assert_eq!(
            app.global_search().hits().len(),
            2,
            "and the rows already read stay put"
        );
    }

    /// The second page joins the first, and the count grows with it.
    #[test]
    fn a_second_page_appends_to_the_first() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_page(&page_of(1, 100), 250, Some(cursor(100)))),
                append: false,
            },
        );
        assert_eq!(
            app.global_search().label(0),
            "?hello — 100 results in 1 chat"
        );
        for _ in 0..5 {
            app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        }
        assert_eq!(app.global_search().selected(), 5);

        let mut second = page_of(101, 100);
        second.push((CHAT + 9, 999, "unheld"));
        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_page(&second, 250, Some(cursor(200)))),
                append: true,
            },
        );

        assert_eq!(
            app.global_search().selected(),
            5,
            "appending moves nothing under the reader"
        );
        assert_eq!(
            app.global_dropped(),
            1,
            "a page's drops join the running count"
        );
        assert_eq!(app.global_search().hits().len(), 200);
        assert_eq!(app.global_search().hits()[199].message_id, 200);
        assert_eq!(
            app.global_search().label(0),
            "?hello — 200 results in 1 chat, 1 dropped",
            "the label counts what is held, not the server's total"
        );
        assert!(app.global_search().has_more());
        assert_eq!(
            state.global_next.as_ref().map(|(_, cursor)| *cursor),
            Some(cursor(200)),
            "the newer cursor is the one the next page starts after"
        );
    }

    /// The page after the first asks the same question, narrowed the same way.
    #[test]
    fn a_second_page_carries_the_same_filters() {
        let spec = SearchSpec {
            media: domain::global_search::MediaFilter::PhotoVideo,
            since: Some(1_600_000_000),
            until: Some(1_700_000_000),
            ..SearchSpec::plain("holiday")
        };

        let request = global_request(&spec, Some(cursor(100)));

        assert_eq!(request.query, "holiday");
        assert_eq!(
            request.media,
            domain::global_search::MediaFilter::PhotoVideo
        );
        assert_eq!(request.since, Some(1_600_000_000));
        assert_eq!(request.until, Some(1_700_000_000));
        assert_eq!(request.after, Some(cursor(100)));
        assert_eq!(request.limit, SEARCH_MATCHES);
    }

    /// A continuation that fails leaves the page already shown alone and says why
    /// on the status line; the end of the list simply asks again.
    #[test]
    fn a_second_page_failure_keeps_the_first_page() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Ok(global_page(&page_of(1, 2), 250, Some(cursor(2)))),
                append: false,
            },
        );
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));

        app.begin_global_search(&spec);
        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec: spec.clone(),
                result: Err(ProtoError::Framework(FrameworkError::UnknownPeer(CHAT))),
                append: true,
            },
        );

        assert_eq!(
            app.global_search().hits().len(),
            2,
            "page one is still here"
        );
        assert_eq!(app.global_search().selected(), 1, "under the reader");
        assert!(!app.global_search().in_flight(), "nothing is on its way");
        assert!(
            app.ui.status.contains("not in the session's peer cache"),
            "the failure is flashed: {:?}",
            app.ui.status
        );
        assert!(
            app.global_search().needs_more(),
            "and the end of the list asks again"
        );
    }

    /// Hits in chats the list does not show as a person are dropped at the seam,
    /// and the drop is counted: a group, a bot, and a chat the list does not hold.
    /// A bot's hit could not be opened from the overlay, so it is not kept.
    #[test]
    fn hits_outside_the_chat_list_are_dropped_and_counted() {
        let mut app = App::new();
        let mut group = chat(CHAT + 2);
        group.kind = ChatKind::Group;
        let mut bot = chat(CHAT + 3);
        bot.kind = ChatKind::Bot;
        app.set_chats(vec![chat(CHAT), group, bot]);
        let mut state = State::default();
        let spec = SearchSpec::plain("hello");
        app.begin_global_search(&spec);

        apply(
            &mut app,
            &mut state,
            Event::GlobalSearched {
                spec,
                result: Ok(global_answer(
                    &[
                        (CHAT, 5, "private"),
                        (CHAT + 3, 4, "from a bot"),
                        (CHAT + 9, 3, "unknown peer"),
                        (CHAT + 2, 2, "in a group"),
                        (CHAT, 1, "private again"),
                    ],
                    5,
                )),
                append: false,
            },
        );

        let kept: Vec<i64> = app
            .global_search()
            .hits()
            .iter()
            .map(|hit| hit.message_id)
            .collect();
        assert_eq!(kept, vec![5, 1], "only the private chat's hits remain");
        assert_eq!(
            app.global_dropped(),
            3,
            "and the bot, the group and the unknown chat are counted"
        );
    }

    /// The old `gg` jump path is untouched by search, and a jump landing keeps
    /// the match list so the next `n` works.
    #[test]
    fn a_search_survives_a_jump_page() {
        let mut app = app_with_unread_out_of_reach(2);
        let mut state = State {
            history: opened(CHAT),
            ..State::default()
        };
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for c in "text".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let _ = app.take_action();

        apply(
            &mut app,
            &mut state,
            Event::Searched {
                chat_id: CHAT,
                query: "text".to_owned(),
                result: Ok(SearchResults {
                    ids: vec![3, 19],
                    total: 2,
                }),
            },
        );

        ask_to_jump(&mut app);
        let jump = app
            .pending_jump()
            .expect("the reader asked to be taken to the unread messages");

        apply(
            &mut app,
            &mut state,
            Event::Jumped {
                jump,
                cursor: HistoryCursor::new(CHAT),
                generation: 0,
                result: Ok(history_page(messages(CHAT, 16..=20))),
            },
        );

        assert!(
            app.search().is_active(),
            "the landed page keeps the match list, so the next n works"
        );
        assert!(app.search().is_match(19));
    }

    // ---- signing in ----------------------------------------------------

    /// The one account meaning that is not a failure: no session at all.
    ///
    /// It travels as an empty `Err` rather than as an `Offline` because the
    /// signed-out card is a state the reader is in — and it draws no reason,
    /// which is why an empty reason is not a blank line on it.
    #[test]
    fn a_client_up_with_no_session_leaves_the_card_signed_out() {
        let mut app = App::new();
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert!(
            matches!(&app.session.account, AccountState::Unavailable(reason) if reason.is_empty()),
            "signed out with no reason to draw, not offline: {:?}",
            app.session.account
        );
        assert_eq!(app.session.session_store, tui::SessionStore::Keyring);
    }

    /// Credentials, no session: the reader lands on the form rather than on an
    /// empty chat list with a hint row they have to notice.
    ///
    /// It is `begin_signin` — the entry point `:signin` uses — and not a second
    /// way in, so the two cannot open differently.
    #[test]
    fn a_client_up_with_no_session_opens_the_sign_in_field() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(app.signin_field(), Some(tui::app::LoginField::Phone));
        assert_eq!(app.ui.focus, tui::Focus::Input, "the field has the keys");
    }

    /// A reason is not a sign-in. A session that authorizes with a profile this
    /// build could not read is a signed-in account, and answering that with a
    /// form would be wrong twice.
    #[test]
    fn a_reason_is_not_taken_for_a_missing_session() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err("the profile could not be read".to_owned()),
            tui::SessionStore::Keyring,
        );

        assert!(app.signin().is_none(), "the account is signed in");
    }

    // ---- a launch carrying --chat -----------------------------------------

    /// A `Ready` landing on a pending `--chat` id opens that conversation:
    /// the id is taken once the list is set, and the launch lands there
    /// rather than on the first chat.
    #[test]
    fn a_ready_with_a_known_pending_chat_id_selects_it() {
        let mut app = App::new();
        app.set_initial_chat(CHAT + 1);
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id,
            CHAT + 1,
            "the requested conversation is the one on screen"
        );
        assert_eq!(app.list.selected_chat, 1, "and the highlight is on it");
        assert_eq!(
            app.take_initial_chat(),
            None,
            "the id applied once and is gone"
        );
    }

    /// An id the list does not hold is not invented: the launch lands on the
    /// first chat, and the status line names the unknown id persistently —
    /// unlike `:chat`, which stays silent.
    #[test]
    fn a_ready_with_an_unknown_pending_chat_id_lands_first_and_names_it() {
        let mut app = App::new();
        app.set_initial_chat(999);
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id, CHAT,
            "the launch landing, not an invented conversation"
        );
        assert_eq!(app.list.selected_chat, 0);
        assert!(
            app.ui.status.contains("999"),
            "the sentence names the id: {:?}",
            app.ui.status
        );
        assert_eq!(app.chats().len(), 2, "and nothing was added to the list");
    }

    /// The pending selection applies before the sign-in flow is entered, so a
    /// signed-out launch with `--chat` lands on the requested chat and then
    /// opens the form — not the other way round.
    #[test]
    fn a_signed_out_launch_with_a_pending_chat_id_selects_then_signs_in() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        app.set_initial_chat(CHAT + 1);
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id,
            CHAT + 1,
            "the requested conversation is on screen under the form"
        );
        assert_eq!(app.signin_field(), Some(tui::app::LoginField::Phone));
        assert_eq!(app.ui.focus, tui::Focus::Input, "the field has the keys");
    }

    // ---- a client brought back up over an open conversation --------------

    /// A `Ready` landing while a conversation is open is the client being
    /// brought back up, not a launch: the list is refreshed around the reader's
    /// place rather than the reader being moved to the top of it. The highlight
    /// comes back by id, because the re-fetched list is ordered by recency and
    /// an index means a different conversation on either side of the fetch.
    #[test]
    fn a_ready_over_an_open_conversation_keeps_it_and_restores_the_highlight_by_id() {
        let mut app = app_with_unread_out_of_reach(2);
        let read_at = app.conversation.vim.cursor();
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT + 1), chat(CHAT)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id, CHAT,
            "the conversation the reader was in is still the one on screen"
        );
        assert_eq!(
            app.conversation.conversation.window.len(),
            8,
            "with its loaded window intact"
        );
        assert_eq!(
            app.conversation.vim.cursor(),
            read_at,
            "and the reader where they were"
        );
        assert_eq!(
            app.list.selected_chat, 1,
            "the highlight followed the conversation's id into the reordered list"
        );
    }

    /// The stale network anchors describe a list and a feed that are gone, so
    /// they go with the `Ready`: the in-flight jump and the retry gate are
    /// dropped, and the cursor is re-anchored on the stored window rather than
    /// left naming a page that can never arrive (G5).
    #[test]
    fn a_ready_over_an_open_conversation_replaces_the_stale_network_anchors() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=5);
        seed_opened(&mut app, &mut state);
        state.history = History {
            cursor: Some(HistoryCursor::new(CHAT)),
            jump: Some(Jump {
                peer_id: CHAT,
                target_id: 20,
                kind: JumpKind::Unread,
            }),
            retry_at: Some(Instant::now() + RETRY),
            retry_peer: Some(CHAT),
            full: false,
        };

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        let cursor = state
            .history
            .cursor
            .expect("the stored window gets a fresh cursor");
        assert_eq!(cursor.peer_id(), CHAT);
        assert_eq!(
            cursor.newest_loaded_id(),
            Some(5),
            "anchored at the stored id"
        );
        assert_eq!(state.history.jump, None, "and the jump on its way goes");
        assert_eq!(state.history.retry_at, None, "and the retry gate");
        assert_eq!(state.history.retry_peer, None);
    }

    /// A stored window re-anchors from its own newest message: the next pass
    /// asks after that id, and never `Latest` over the rows we already hold.
    #[test]
    fn paging_re_anchors_after_a_ready_over_an_open_conversation() {
        let mut app = app_just_opened();
        let mut state = state_caching(CHAT, 1..=40);
        seed_opened(&mut app, &mut state);
        state.history = opened(CHAT);

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        scroll_up(&mut app, 1);
        let mut expected = HistoryCursor::new(CHAT);
        expected.reset_to(&messages(CHAT, 1..=40));
        assert_eq!(
            wanted(&app, state.history, Instant::now()),
            Wanted::Page(FetchDirection::Newer, expected),
            "the preserved conversation asks for what follows its stored newest id"
        );
    }

    /// A re-fetch that no longer holds the reader's conversation keeps the
    /// window and falls back to the top of the list, saying so, rather than
    /// silently opening whichever conversation now happens to be first.
    #[test]
    fn a_ready_whose_conversation_is_gone_keeps_the_window_and_says_so() {
        let mut app = app_with_a_conversation(CHAT, 5);
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id, CHAT,
            "the window the reader was reading is preserved"
        );
        assert_eq!(
            app.list.selected_chat, 0,
            "the highlight falls back to the top"
        );
        assert!(
            app.ui.status.contains("no longer"),
            "and the reader is told where they landed: {:?}",
            app.ui.status
        );
    }

    /// A launch has nothing open, so the old landing is untouched: the reader
    /// is still put into the newest conversation rather than left on an empty
    /// screen.
    #[test]
    fn a_ready_with_no_conversation_open_still_selects_the_first_chat() {
        let mut app = App::new();
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(CHAT), chat(CHAT + 1)],
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(app.list.selected_chat, 0);
        assert_eq!(app.conversation.conversation.window.chat_id, CHAT);
    }

    // ---- a stored session that cannot be read --------------------------

    /// The sentence is what the reader is left with, and it is the *status*
    /// line rather than a flash: a reader who reaches the sign-in form a minute
    /// later has to be able to read why their session is gone.
    #[test]
    fn a_discarded_session_says_so_on_the_status_line() {
        let mut app = App::new();
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::SessionDiscarded("the stored session could not be read".to_owned()),
        );

        assert_eq!(app.ui.status, "the stored session could not be read");
        assert!(
            state.client.is_none(),
            "the sentence is about a session, not about a client"
        );

        // No deadline on it: `expire_status` is the clock a flash carries.
        assert!(
            !app.expire_status(Instant::now() + Duration::from_secs(10)),
            "the sentence does not go away on its own"
        );
        assert_eq!(app.ui.status, "the stored session could not be read");
    }

    // ---- signing out ---------------------------------------------------

    /// The screen a successful sign-out leaves: no conversations, no account,
    /// no client, and **no field**.
    ///
    /// The last one is the assertion that earns the test. Opening the sign-in
    /// here as well would be the obvious thing to do and it is wrong twice:
    /// `set_chats` with an empty list closes the conversation and forgets the
    /// line's purpose, so the reader's next `⏎` would go down the message path.
    /// The `Ready` that follows opens the field instead.
    #[test]
    fn signing_out_empties_the_screen_and_the_client() {
        let mut app = App::new();
        let mut state = State {
            passphrase: Some(zeroize::Zeroizing::new("typed".to_owned())),
            ..State::default()
        };

        apply_logged_out(&mut app, &mut state, Ok(()));

        assert!(
            app.chats().is_empty(),
            "the conversations went with the session"
        );
        assert!(
            matches!(&app.session.account, AccountState::Unavailable(reason) if reason.is_empty()),
            "signed out, and not as a failure to read a profile: {:?}",
            app.session.account
        );
        assert!(state.client.is_none(), "and so did the client behind it");
        assert!(app.signin().is_none(), "the field is the next event's job");
        assert_eq!(app.ui.status, "signed out");
        assert!(
            state.passphrase.is_none(),
            "the passphrase typed for the signed-out account is not carried to the next"
        );
    }

    /// The whole sequence in two events: the sign-out empties the screen, and
    /// the fresh client's `Ready` — which finds no session, because the old one
    /// cleared the store — is what puts the reader back in front of a form.
    #[test]
    fn a_signed_out_client_comes_back_asking_to_sign_in() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        let mut state = State::default();

        apply_logged_out(&mut app, &mut state, Ok(()));
        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(app.signin_field(), Some(tui::app::LoginField::Phone));
        assert_eq!(
            app.ui.focus,
            tui::Focus::Input,
            "and the keys are going there"
        );
    }

    /// A failure is a failure, and the reader is still signed in: the framework
    /// revokes over the network warn-only and fails only when the *local*
    /// session could not be cleared. So the screen is left exactly as it was —
    /// wiping it would show a signed-in reader a signed-out program.
    #[test]
    fn a_sign_out_that_could_not_clear_the_session_leaves_the_reader_signed_in() {
        let mut app = App::new();
        let mut state = State::default();
        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        state.passphrase = Some(zeroize::Zeroizing::new("typed".to_owned()));
        apply_logged_out(
            &mut app,
            &mut state,
            Err("the session could not be cleared".to_owned()),
        );

        assert!(matches!(app.session.account, AccountState::Known(_)));
        assert!(
            state.passphrase.is_some(),
            "still signed in, so the passphrase is still needed"
        );
        assert_eq!(
            app.ui.status,
            "could not sign out: the session could not be cleared"
        );
    }

    /// The account itself is the other answer: nothing opens, because there is
    /// nothing to sign in to.
    #[test]
    fn a_signed_in_account_opens_no_sign_in_field() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert!(app.signin().is_none());
        assert_eq!(app.signin_field(), None);
    }

    /// And a `Ready` landing on a flow the reader is already inside does not
    /// restart it. The reader who has sent a code keeps the step they sent it
    /// at — which is why both halves of this decision are read before
    /// `login_complete` rather than after.
    #[test]
    fn a_ready_does_not_replace_a_sign_in_the_reader_already_started() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        app.begin_signin();
        app.login_advanced(
            domain::session::SessionState::AwaitingCode {
                phone: "+44 7700 900142".to_owned(),
            },
            None,
        );
        assert_eq!(app.signin_field(), Some(tui::app::LoginField::Code));
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.signin_field(),
            Some(tui::app::LoginField::Code),
            "still the step they sent a code for, not a fresh phone field"
        );
    }

    /// Signing in ends with a `Ready` behind the account, and that is what takes
    /// the overlay down — a reader who typed a password and then typed nothing
    /// else must not be left with the form still up.
    #[test]
    fn a_signed_in_account_takes_the_sign_in_surface_down() {
        let mut app = App::new();
        app.session.credentials_configured = true;
        app.begin_signin();
        assert!(app.signin().is_some(), "the flow is up to begin with");
        let mut state = State::default();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Ok(domain::account::Account::default()),
            tui::SessionStore::Keyring,
        );

        assert!(
            app.signin().is_none(),
            "and the conversation is the program again"
        );
        assert!(matches!(app.session.account, AccountState::Known(_)));
    }

    /// A machine with no `api_id` and `api_hash` gets a sentence rather than a
    /// bring-up failure: nothing failed, because nothing was built.
    #[test]
    fn no_credentials_opens_the_sentence_rather_than_a_failure() {
        let mut app = App::new();
        let mut state = State::default();

        apply(&mut app, &mut state, Event::NoCredentials);

        assert_eq!(app.signin(), Some(&tui::app::SignIn::NoCredentials));
        assert_eq!(app.ui.status, "televim has no application credentials");
        assert!(
            state.client.is_none(),
            "there is no client to have asked for anything"
        );
    }

    // ---- finding a person to start a conversation with --------------------

    /// A person a user search offered.
    fn candidate(user_id: i64) -> UserCandidate {
        UserCandidate {
            user_id,
            display_name: format!("user-{user_id}"),
            username: Some(format!("user{user_id}")),
        }
    }

    /// Runs `/`-on-the-chat-list and submits `query`, leaving the search open.
    ///
    /// The lookup the `⏎` queues is the caller's, not this test's, so it is
    /// drained rather than left to surprise the next read.
    fn begin_user_query(app: &mut App, query: &str) {
        app.ui.focus = Focus::ChatList;
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for character in query.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        while app.take_action().is_some() {}
    }

    /// An application with one conversation in the list and it open.
    fn app_with_a_chat() -> App {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        app.select_chat(0);
        app
    }

    /// A handle is a query with an optional leading `@` and no whitespace; a
    /// name is anything else.
    #[test]
    fn a_username_looks_like_a_handle_and_a_name_does_not() {
        assert!(looks_like_username("@alice"));
        assert!(looks_like_username("alice"));
        assert!(
            looks_like_username("  @alice  "),
            "the prompt's surrounding spaces are not part of the name"
        );
        assert!(
            !looks_like_username("alice smith"),
            "whitespace makes it a name"
        );
        assert!(!looks_like_username(""), "an empty query names nobody");
        assert!(!looks_like_username("@"), "a bare at is not a handle");
    }

    /// One candidate is the answer to open; zero or many is a list to show.
    #[test]
    fn a_lone_candidate_is_opened_and_several_are_listed() {
        assert_eq!(sole_candidate(&[candidate(1)]).map(|u| u.user_id), Some(1));
        assert!(
            sole_candidate(&[candidate(1), candidate(2)]).is_none(),
            "two candidates are a list, not an answer"
        );
        assert!(
            sole_candidate(&[]).is_none(),
            "nobody is not an answer either"
        );
    }

    /// A name search that listed exactly one person opens that person's chat.
    #[test]
    fn a_lone_listed_candidate_opens_the_chat() {
        let mut app = app_with_a_chat();
        let mut state = State::default();
        begin_user_query(&mut app, "ada");

        apply(
            &mut app,
            &mut state,
            Event::UsersListed {
                query: "ada".to_owned(),
                users: vec![candidate(CHAT + 1)],
            },
        );

        assert_eq!(
            app.current_chat_id(),
            CHAT + 1,
            "the lone result is the answer"
        );
        assert_eq!(app.chats().len(), 2, "and it was listed");
        assert!(!app.user_search().is_active(), "the overlay is put away");
    }

    /// A resolution that found nobody is not an answer to act on: the name
    /// search it falls back to is still in flight, and its list lands after.
    #[test]
    fn a_resolution_without_a_person_defers_to_the_listed_candidates() {
        let mut app = app_with_a_chat();
        let mut state = State::default();
        begin_user_query(&mut app, "ada");

        apply(
            &mut app,
            &mut state,
            Event::UserResolved {
                query: "ada".to_owned(),
                user: None,
            },
        );
        assert!(
            app.user_search().is_active(),
            "the fallback is still on its way"
        );

        apply(
            &mut app,
            &mut state,
            Event::UsersListed {
                query: "ada".to_owned(),
                users: vec![candidate(CHAT + 1), candidate(CHAT + 2)],
            },
        );

        assert!(
            app.user_search().is_active(),
            "two candidates are a list to choose from"
        );
        assert_eq!(app.user_search().candidates().len(), 2);
        assert_eq!(
            app.current_chat_id(),
            CHAT,
            "and no chat was opened outright"
        );
    }

    /// A resolution for a query the reader has replaced opens nothing: the chat
    /// it would open is one nobody is looking for any more.
    #[test]
    fn a_resolution_for_a_replaced_query_opens_nothing() {
        let mut app = app_with_a_chat();
        let mut state = State::default();
        begin_user_query(&mut app, "bar");

        apply(
            &mut app,
            &mut state,
            Event::UserResolved {
                query: "foo".to_owned(),
                user: Some(candidate(CHAT + 1)),
            },
        );

        assert_eq!(app.current_chat_id(), CHAT, "the stale answer is dropped");
        assert!(app.user_search().is_active());
    }

    /// A lookup that failed records the reason on the search's own label.
    #[test]
    fn a_failed_lookup_lands_on_the_user_search() {
        let mut app = app_with_a_chat();
        let mut state = State::default();
        begin_user_query(&mut app, "ada");

        apply(
            &mut app,
            &mut state,
            Event::UserLookupFailed {
                query: "ada".to_owned(),
                reason: "flood wait, retry in 5s".to_owned(),
            },
        );

        assert!(app.user_search().is_active());
        assert_eq!(
            app.user_search().label(),
            "/ada — no candidates (search failed: flood wait, retry in 5s)"
        );
    }

    /// A settled sticker releases its in-flight mark only when it is for the
    /// chat on show: a settle for another chat leaves the mark held, so the
    /// pair is not queued twice, and a failed fetch for this chat releases it,
    /// so the next miss re-requests.
    #[test]
    fn a_settled_sticker_releases_its_mark_only_for_the_chat_on_show() {
        let mut app = App::new();
        let chat = app.current_chat_id();
        app.conversation.stickers.request(chat, 7);
        assert_eq!(app.conversation.stickers.take_pending(), vec![(chat, 7)]);

        apply_sticker_settled(&mut app, chat + 1, 7, Err("gone".to_owned()));
        app.conversation.stickers.request(chat, 7);
        assert!(
            app.conversation.stickers.take_pending().is_empty(),
            "a settle for another chat leaves the pair in flight"
        );

        apply_sticker_settled(&mut app, chat, 7, Err("gone".to_owned()));
        app.conversation.stickers.request(chat, 7);
        assert_eq!(
            app.conversation.stickers.take_pending(),
            vec![(chat, 7)],
            "a failed fetch for this chat is re-requested on the next miss"
        );
    }
    #[test]
    fn outbox_drain_waits_offline_and_allows_only_one_text_in_flight() {
        let mut app = app_with_a_conversation(CHAT, 3);
        app.enqueue_send(CHAT, -1, "first".to_owned(), None);
        app.enqueue_send(CHAT, -2, "second".to_owned(), None);
        let mut state = State::default();
        app.set_connection(ConnectionState::Offline);
        assert!(begin_queued_send(&mut app, &mut state).is_none());
        app.set_connection(ConnectionState::Connected);
        app.begin_send(-3);
        assert!(begin_queued_send(&mut app, &mut state).is_none());
        app.end_send(-3);
        assert_eq!(
            begin_queued_send(&mut app, &mut state)
                .expect("first queued")
                .temp_id,
            -1
        );
        assert!(begin_queued_send(&mut app, &mut state).is_none());
        assert_eq!(state.outbox_in_flight, Some((CHAT, -1)));
        apply(
            &mut app,
            &mut state,
            Event::SendTimedOut {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
            },
        );
        assert_eq!(
            app.snapshot_sends()[0].failure.as_deref(),
            Some("timed out")
        );
        assert_eq!(
            begin_queued_send(&mut app, &mut state)
                .expect("failed first does not block")
                .temp_id,
            -2
        );
    }

    #[test]
    fn outbox_success_settles_a_chat_the_reader_left() {
        let mut app = app_with_a_conversation(CHAT, 3);
        app.enqueue_send(CHAT, -1, "first".to_owned(), None);
        let mut state = State::default();
        app.set_connection(ConnectionState::Connected);
        assert!(begin_queued_send(&mut app, &mut state).is_some());
        app.set_chats(vec![chat(CHAT), chat(CHAT + 1)]);
        app.select_chat(1);
        apply(
            &mut app,
            &mut state,
            Event::OutboxSent {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                result: Ok(messages(CHAT, 9..=9).remove(0)),
            },
        );
        assert!(app.snapshot_sends().is_empty());
        assert!(!app.is_sending());
        assert!(app.conversation.conversation.window.is_empty());
    }

    #[test]
    fn outbox_failure_keeps_the_entry_and_its_reply_target() {
        let mut app = app_with_a_conversation(CHAT, 3);
        let temp_id = app.conversation.conversation.queue_send("reply", Some(2));
        app.enqueue_send(CHAT, temp_id, "reply".to_owned(), Some(2));
        let mut state = State::default();
        app.set_connection(ConnectionState::Connected);
        assert!(begin_queued_send(&mut app, &mut state).is_some());
        apply(
            &mut app,
            &mut state,
            Event::OutboxSent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                result: Err(ProtoError::Framework(FrameworkError::UploadAborted)),
            },
        );
        let sends = app.snapshot_sends();
        assert_eq!(sends[0].reply_to, Some(2));
        assert_eq!(sends[0].failure.as_deref(), Some("cancelled"));
        assert_eq!(
            app.conversation
                .conversation
                .message(temp_id)
                .expect("failed row")
                .status,
            domain::MessageStatus::Failed
        );
        assert!(!app.is_sending());
    }

    #[test]
    fn outbox_logout_clears_file_and_rejects_old_account_results() {
        let dir = tempfile::tempdir().expect("sandbox");
        let path = dir.path().join("televim.outbox.json");
        let mut app = app_with_a_conversation(CHAT, 3);
        app.enqueue_send(CHAT, -1, "old account".to_owned(), None);
        let mut state = State::default();
        state.set_outbox_file(OutboxFile::new(path.clone()));
        state.flush_outbox(&app);
        assert!(path.exists());
        app.set_connection(ConnectionState::Connected);
        assert!(begin_queued_send(&mut app, &mut state).is_some());
        apply_logged_out(&mut app, &mut state, Ok(()));
        assert!(!path.exists());
        assert!(app.snapshot_sends().is_empty());
        app.enqueue_send(CHAT, -1, "new account".to_owned(), None);
        app.set_connection(ConnectionState::Connected);
        assert!(begin_queued_send(&mut app, &mut state).is_some());
        apply(
            &mut app,
            &mut state,
            Event::OutboxSent {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                result: Ok(messages(CHAT, 9..=9).remove(0)),
            },
        );
        apply(
            &mut app,
            &mut state,
            Event::SendTimedOut {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
            },
        );
        assert_eq!(app.snapshot_sends()[0].text, "new account");
        assert!(app.snapshot_sends()[0].failure.is_none());
        assert_eq!(state.outbox_in_flight, Some((CHAT, -1)));
    }

    #[test]
    fn outbox_detach_keeps_the_account_when_its_flush_fails() {
        let dir = tempfile::tempdir().expect("sandbox");
        let parent = dir.path().join("blocked");
        fs::write(&parent, b"not a directory").expect("write blocker");
        let mut app = app_with_a_conversation(CHAT, 3);
        app.enqueue_send(CHAT, -1, "keep my words".to_owned(), None);
        let mut state = State::default();
        state.set_outbox_file(OutboxFile::new(parent.join("outbox.json")));
        state.detach_account(&mut app, Opening::Fresh);
        assert!(!state.is_switching());
        assert_eq!(app.snapshot_sends()[0].text, "keep my words");
        assert!(state.outbox_file().is_some());
    }

    #[test]
    fn outbox_detach_flushes_and_adopt_restores_slot_sends() {
        let dir = tempfile::tempdir().expect("sandbox");
        let config = dir.path().join("televim.toml");
        let mut state = State {
            cfg: Some(Config::default()),
            config_path: config.clone(),
            ..State::default()
        };
        let paths = accounts::slot_paths(&config, state.cfg.as_ref().expect("config"), None);
        state.set_outbox_file(OutboxFile::new(paths.outbox.clone()));
        let mut app = app_with_a_conversation(CHAT, 3);
        app.enqueue_send(CHAT, -1, "preserved".to_owned(), None);
        state.detach_account(&mut app, Opening::Fresh);
        assert!(app.snapshot_sends().is_empty());
        assert!(state.outbox_file().is_none());
        assert_eq!(state.outbox_generation, 1);
        assert_eq!(
            OutboxFile::new(paths.outbox).load().sends[0].text,
            "preserved"
        );
        state.adopt_slot(&mut app, AccountSlot::Legacy);
        assert_eq!(app.snapshot_sends()[0].text, "preserved");
    }
}

#[cfg(test)]
mod session_store_tests {
    use telegram_framework::{FileKey, MemoryStore, SessionData};

    use super::*;
    use crate::config::Secret;
    use std::sync::atomic::AtomicUsize;

    /// The configuration path the store is resolved from. Every test here
    /// names its own session file, so this base is never touched.
    fn config_path() -> &'static std::path::Path {
        std::path::Path::new("televim.toml")
    }

    /// The paths the tests here resolve: every one of them is the legacy slot.
    fn legacy_paths(cfg: &Config) -> SlotPaths {
        accounts::slot_paths(config_path(), cfg, None)
    }

    /// A key that never touches the OS credential store.
    #[derive(Debug)]
    pub(super) struct Fixed;

    impl KeyProvider for Fixed {
        fn sealing_key(&self) -> Result<([u8; 16], FileKey), SessionError> {
            Ok(([7; 16], FileKey::from_bytes([7; 32])))
        }

        fn opening_key(&self, _salt: &[u8; 16]) -> Result<FileKey, SessionError> {
            Ok(FileKey::from_bytes([7; 32]))
        }
    }

    /// A credential store that cannot be reached: a headless machine.
    #[derive(Debug)]
    struct NoKeyring;

    impl KeyProvider for NoKeyring {
        fn sealing_key(&self) -> Result<([u8; 16], FileKey), SessionError> {
            Err(SessionError::Unavailable("no secret service".to_owned()))
        }

        fn opening_key(&self, _salt: &[u8; 16]) -> Result<FileKey, SessionError> {
            Err(SessionError::Unavailable("no secret service".to_owned()))
        }
    }

    /// A key that counts how often it is asked for one, over [`Fixed`]'s answer.
    #[derive(Debug, Default)]
    struct Counting {
        sealed: AtomicUsize,
    }

    impl KeyProvider for Counting {
        fn sealing_key(&self) -> Result<([u8; 16], FileKey), SessionError> {
            self.sealed.fetch_add(1, Ordering::Relaxed);
            Fixed.sealing_key()
        }

        fn opening_key(&self, salt: &[u8; 16]) -> Result<FileKey, SessionError> {
            Fixed.opening_key(salt)
        }
    }

    /// A session store that counts its reads, to show a preload reads once.
    #[derive(Debug, Default)]
    struct CountingStore {
        loads: AtomicUsize,
    }

    impl SessionStore for CountingStore {
        fn load(&self) -> Result<Option<SessionData>, SessionError> {
            self.loads.fetch_add(1, Ordering::Relaxed);
            Ok(None)
        }

        fn save(&self, _session: &SessionData) -> Result<(), SessionError> {
            Ok(())
        }

        fn clear(&self) -> Result<(), SessionError> {
            Ok(())
        }
    }

    /// A session for `user_id` carrying an auth key whose bytes are `fill`.
    fn snapshot(user_id: i64, fill: u8) -> SessionData {
        SessionData {
            user_id: Some(user_id),
            phone: Some("+100".to_owned()),
            home_dc_id: Some(2),
            dc_options: vec![telegram_framework::DcOption {
                id: 2,
                ipv4: "149.154.167.50:443".to_owned(),
                ipv6: "[2001:67c:4e8:f002::a]:443".to_owned(),
                auth_key: Some(telegram_framework::AuthKey::from_bytes([fill; 256])),
            }],
            ..SessionData::default()
        }
    }

    /// The bytes of the auth key a snapshot carries for its home datacenter.
    fn auth_key_bytes(data: &SessionData) -> [u8; 256] {
        *data.dc_options[0]
            .auth_key
            .as_ref()
            .expect("the datacenter has a key")
            .as_bytes()
    }

    #[test]
    fn an_export_writes_a_sealed_file_another_store_loads_with_the_key_intact() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (from, to) = (dir.path().join("a.bin"), dir.path().join("b.bin"));
        let cfg = file_config(&from, Some("right"));
        let Session { store, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
        store.save(&snapshot(7, 0xAB)).expect("a session is stored");

        let sentence = export_session(&cfg, config_path(), AccountSlot::Legacy, &to, || {
            Arc::new(NoKeyring)
        })
        .expect("it exports");
        assert!(sentence.contains("b.bin"), "{sentence}");

        let bytes = std::fs::read(&to).expect("the export is a file");
        assert!(telegram_framework::sealed::is_sealed(&bytes), "never plain");
        let other = FileStore::with_key_provider(
            &to,
            key_provider_for_session(&cfg, cfg.session_path.as_deref(), || Arc::new(NoKeyring)),
        );
        let copy = other.load().expect("it opens").expect("it holds a session");
        assert_eq!(copy.account().map(|a| a.user_id), Some(7));
        assert_eq!(auth_key_bytes(&copy), [0xAB; 256], "the key travelled");
        assert!(store.load().expect("still loads").is_some(), "source kept");
    }

    #[test]
    fn an_export_from_the_keyring_side_reaches_a_file() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let to = dir.path().join("out.bin");
        let source = MemoryStore::default();
        source.save(&snapshot(7, 1)).expect("stored");
        let dest = FileStore::with_key_provider(&to, Arc::new(Fixed));

        export_snapshot(&source, false, &dest, &to).expect("it exports");
        assert_eq!(
            auth_key_bytes(&dest.load().expect("loads").expect("some")),
            [1; 256]
        );
    }

    #[test]
    fn an_export_with_nothing_stored_or_onto_the_configured_file_is_refused() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (from, to) = (dir.path().join("a.bin"), dir.path().join("b.bin"));
        let cfg = file_config(&from, Some("right"));

        let none = export_session(&cfg, config_path(), AccountSlot::Legacy, &to, || {
            Arc::new(NoKeyring)
        })
        .expect_err("nothing");
        assert!(none.contains("no stored session"), "{none}");
        assert!(!to.exists(), "nothing was written");

        let same = export_session(&cfg, config_path(), AccountSlot::Legacy, &from, || {
            Arc::new(NoKeyring)
        })
        .expect_err("same file");
        assert!(same.contains("configured session file"), "{same}");
    }

    /// A file at `path` sealed under `Fixed`, holding `data`.
    fn sealed_file(path: &std::path::Path, data: &SessionData) -> FileStore {
        let store = FileStore::with_key_provider(path, Arc::new(Fixed));
        store.save(data).expect("a session is written");
        store
    }

    #[test]
    fn an_import_into_the_keyring_side_keeps_the_account_and_the_auth_key() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("in.bin");
        let source = sealed_file(&path, &snapshot(7, 0xCD));
        let keyring = MemoryStore::default();

        for known in [None, Some(7)] {
            import_snapshot(&source, &keyring, false, known, &path).expect("it imports");
            let copy = keyring.load().expect("loads").expect("some");
            assert_eq!(copy.account().map(|a| a.user_id), Some(7));
            assert_eq!(auth_key_bytes(&copy), [0xCD; 256], "{known:?}");
        }
    }

    #[test]
    fn an_import_of_another_account_is_refused_and_the_destination_is_untouched() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("in.bin");
        let source = sealed_file(&path, &snapshot(8, 2));
        let dest = MemoryStore::default();
        dest.save(&snapshot(7, 1)).expect("stored");
        let before = dest.load().expect("loads");

        let refusal = import_snapshot(&source, &dest, false, Some(7), &path).expect_err("refused");
        assert!(refusal.contains('7') && refusal.contains('8'), "{refusal}");
        assert_eq!(dest.load().expect("loads"), before, "untouched");
    }

    #[test]
    fn an_import_that_does_not_say_whose_it_is_is_refused_while_signed_in() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("in.bin");
        let source = sealed_file(&path, &SessionData::default());
        let dest = MemoryStore::default();

        import_snapshot(&source, &dest, false, Some(7), &path).expect_err("cannot compare");
        assert_eq!(dest.load().expect("loads"), None, "untouched");
        import_snapshot(&source, &dest, false, None, &path).expect("signed out takes it");
    }

    #[test]
    fn an_import_names_a_missing_file_and_a_key_that_does_not_open_it() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("in.bin");
        let cfg = file_config(&dir.path().join("session.bin"), Some("right"));

        let missing = import_session(
            &cfg,
            config_path(),
            AccountSlot::Legacy,
            &path,
            None,
            || Arc::new(NoKeyring),
        )
        .expect_err("none");
        assert!(missing.contains("in.bin"), "{missing}");

        sealed_file(&path, &snapshot(7, 1));
        let wrong = import_session(
            &cfg,
            config_path(),
            AccountSlot::Legacy,
            &path,
            None,
            || Arc::new(NoKeyring),
        )
        .expect_err("key");
        assert!(wrong.contains("TELEVIM_SESSION_PASSPHRASE"), "{wrong}");
        assert!(wrong.contains("left as it was"), "{wrong}");
        assert!(!dir.path().join("session.bin").exists(), "nothing written");
    }

    #[test]
    fn an_import_into_the_configured_file_round_trips_the_key_and_is_sealed() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (path, session) = (dir.path().join("in.bin"), dir.path().join("session.bin"));
        let cfg = file_config(&session, Some("right"));
        let keys = || -> Arc<dyn KeyProvider> { Arc::new(NoKeyring) };
        FileStore::with_key_provider(
            &path,
            key_provider_for_session(&cfg, cfg.session_path.as_deref(), keys),
        )
        .save(&snapshot(7, 0xEE))
        .expect("a session is written");

        import_session(
            &cfg,
            config_path(),
            AccountSlot::Legacy,
            &path,
            Some(7),
            keys,
        )
        .expect("it imports");
        let bytes = std::fs::read(&session).expect("the file exists");
        assert!(telegram_framework::sealed::is_sealed(&bytes));
        let Session { store, .. } = session_store_with(&legacy_paths(&cfg), &cfg, keys);
        let copy = store.load().expect("loads").expect("some");
        assert_eq!(auth_key_bytes(&copy), [0xEE; 256]);

        let same = import_session(
            &cfg,
            config_path(),
            AccountSlot::Legacy,
            &session,
            None,
            keys,
        )
        .expect_err("the file itself");
        assert!(same.contains("configured session file"), "{same}");
    }

    #[test]
    fn an_imported_session_reconnects_or_says_how() {
        let mut app = App::new();
        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::SessionImported("done".to_owned()),
        );
        assert!(app.ui.status.starts_with("done") && app.ui.status.contains(":retry"));
    }

    fn file_config(path: &std::path::Path, passphrase: Option<&str>) -> Config {
        Config {
            session_path: Some(path.to_owned()),
            session_passphrase: passphrase.map(|text| Secret::from(text.to_owned())),
            ..Config::default()
        }
    }

    /// The panel names the store, and it names the one the session is in. The
    /// two are the same decision rather than two reads of a field, so this test
    /// is about the description alone — which is the half a reader sees.
    #[test]
    fn the_panel_names_the_store_the_session_goes_in() {
        let cfg = Config::default();
        assert_eq!(
            cfg.session_path, None,
            "nothing named, so nothing asked for"
        );
        assert_eq!(
            session_description(&legacy_paths(&cfg)),
            tui::SessionStore::Keyring
        );

        let cfg = Config {
            session_path: Some("/tmp/televim.session".into()),
            ..Config::default()
        };
        assert_eq!(
            session_description(&legacy_paths(&cfg)),
            tui::SessionStore::EncryptedFile("/tmp/televim.session".into()),
            "a file is named, and named as the encrypted thing it is"
        );

        // The key is not the store: the passphrase changes where the key comes
        // from and nothing the reader is told about where the session is.
        let cfg = file_config("/tmp/televim.session".as_ref(), Some("hunter2"));
        assert_eq!(
            session_description(&legacy_paths(&cfg)),
            tui::SessionStore::EncryptedFile("/tmp/televim.session".into())
        );
    }

    /// With a passphrase set, what lands on disk is the envelope, and the keyring
    /// is never asked.
    #[test]
    fn a_passphrase_makes_the_file_ciphertext_and_the_keyring_is_not_asked() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let cfg = file_config(&path, Some("test"));

        let Session { store, keys } = session_store_with(&legacy_paths(&cfg), &cfg, || {
            panic!("the keyring is not asked")
        });
        keys.expect("a file has a key source")
            .sealing_key()
            .expect("a passphrase is a key");
        store
            .save(&SessionData::default())
            .expect("the session is saved");

        let bytes = std::fs::read(&path).expect("the file exists");
        assert!(bytes.starts_with(b"TVIM1"), "an envelope, not JSON");
        assert!(
            !bytes.windows(7).any(|window| window == b"version"),
            "and nothing readable inside it"
        );
        assert!(
            store.load().expect("it opens again").is_some(),
            "under the same passphrase"
        );
    }

    /// No passphrase falls through to the keyring's key, and a blank one is no
    /// passphrase.
    #[test]
    fn without_a_passphrase_the_keyring_key_seals_the_file() {
        for passphrase in [None, Some("   ")] {
            let dir = tempfile::tempdir().expect("a scratch directory");
            let path = dir.path().join("session.bin");
            let cfg = file_config(&path, passphrase);

            let Session { store, keys } =
                session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(Fixed));
            keys.expect("a file has a key source")
                .sealing_key()
                .expect("the keyring has a key");
            store
                .save(&SessionData::default())
                .expect("the session is saved");

            assert!(
                std::fs::read(&path)
                    .expect("the file exists")
                    .starts_with(b"TVIM1"),
                "ciphertext under the keyring key (passphrase {passphrase:?})"
            );
        }
    }

    /// The credential store is not even looked at when there is no file for it
    /// to be the key to.
    #[test]
    fn no_file_configured_means_no_key_source() {
        let cfg = Config::default();
        let session = session_store_with(&legacy_paths(&cfg), &cfg, || {
            panic!("the keyring is not asked")
        });
        assert!(session.keys.is_none());
    }

    /// The launch's one Arc is the state's and the session store's, and the
    /// state builds no second provider when asked again.
    #[test]
    fn one_key_provider_is_shared_by_the_state_and_the_session_store() {
        let counter = Arc::new(Counting::default());
        let keys: Arc<dyn KeyProvider> = counter.clone();
        let mut state = State::default();
        state.set_file_keys(keys.clone());

        assert!(
            Arc::ptr_eq(&keys, &state.file_keys()),
            "the state keeps the shared Arc"
        );
        assert!(
            Arc::ptr_eq(&state.file_keys(), &state.file_keys()),
            "no second provider is built"
        );
        assert_eq!(
            counter.sealed.load(Ordering::Relaxed),
            0,
            "wiring the provider seals nothing"
        );

        let dir = tempfile::tempdir().expect("a scratch directory");
        let cfg = file_config(&dir.path().join("session.bin"), None);
        let Session {
            keys: session_keys, ..
        } = session_store_shared(&legacy_paths(&cfg), keys.clone());
        assert!(
            Arc::ptr_eq(
                &keys,
                &session_keys.expect("a file session has a key source")
            ),
            "the session store uses the shared Arc"
        );

        let keyring = Config::default();
        let Session { keys: none, .. } = session_store_shared(&legacy_paths(&keyring), keys);
        assert!(none.is_none(), "the credential store needs no file key");
    }

    /// The preload is the launch's one read: every later load is answered from
    /// the snapshot it took.
    #[test]
    fn the_preload_reads_the_store_once() {
        let store = Arc::new(CountingStore::default());
        let inner: Arc<dyn SessionStore> = store.clone();
        let preloaded = PreloadedStore::new(inner);
        assert!(preloaded.load().expect("the store loads").is_none());
        assert!(preloaded.load().expect("the cache answers").is_none());
        assert_eq!(
            store.loads.load(Ordering::Relaxed),
            1,
            "one read for the corruption probe and the build"
        );
    }

    /// With `session_path` and `session_key_file` set, the key file is the
    /// source and the OS credential store is never asked.
    #[test]
    fn a_key_file_session_never_asks_the_keyring() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let mut cfg = file_config(&dir.path().join("session.bin"), None);
        cfg.session_key_file = Some(dir.path().join("session.key"));

        let Session { keys, .. } = session_store_with(&legacy_paths(&cfg), &cfg, || {
            panic!("the keyring is not asked")
        });
        assert!(
            format!("{:?}", keys.expect("a file session has a key source"))
                .contains("KeyFileProvider"),
            "the key file is the source"
        );
    }

    /// The shipped default: a configuration loaded with nothing in it opens its
    /// session from a key file, so the OS credential store is never asked.
    #[test]
    fn the_default_configuration_never_asks_the_keyring() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cfg = Config::load(&dir.path().join("config.toml")).expect("an empty config loads");

        let Session { keys, .. } = session_store_with(&legacy_paths(&cfg), &cfg, || {
            panic!("the keyring is not asked")
        });
        assert!(
            format!("{:?}", keys.expect("a default session has a key source"))
                .contains("KeyFileProvider"),
            "the key file is the default source"
        );
    }

    /// Neither key: an `offline:` sentence that names what to set, and the file
    /// is exactly as it was — no discard, and no plaintext written to get round
    /// it.
    #[test]
    fn with_no_key_at_all_the_reader_is_told_which_and_the_file_is_untouched() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let sealed = {
            let store = FileStore::with_key_provider(&path, Arc::new(Fixed));
            store
                .save(&SessionData::default())
                .expect("a session is written");
            std::fs::read(&path).expect("the file exists")
        };
        let cfg = file_config(&path, None);

        let Session { keys, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
        let error = keys
            .expect("a file has a key source")
            .sealing_key()
            .expect_err("there is no key");
        let sentence = format!("{:#}", key_trouble(&error, true));
        assert!(
            sentence.contains("TELEVIM_SESSION_PASSPHRASE") && sentence.contains("keyring"),
            "the sentence names both keys: {sentence}"
        );
        assert!(sentence.contains("left as it was"), "{sentence}");

        assert_eq!(
            std::fs::read(&path).expect("the file is still there"),
            sealed,
            "byte for byte"
        );
    }

    /// A file the OS will not read is not a key problem: the sentence names the
    /// file and its permissions, not the passphrase or the keyring, and the file
    /// is not discarded.
    #[test]
    fn an_unreadable_file_names_the_file_and_its_permissions() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        std::fs::create_dir(&path).expect("a stand-in that cannot be read as a file");

        let cfg = file_config(&path, Some("any"));
        let Session { store, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));

        let error = store.load().expect_err("the file cannot be read");
        assert!(matches!(error, SessionError::Read(_)), "{error:?}");
        let sentence = format!("{:#}", key_trouble(&error, true));
        assert!(sentence.contains("permissions"), "{sentence}");
        assert!(sentence.contains("left as it was"), "{sentence}");
        assert!(
            !sentence.contains("TELEVIM_SESSION_PASSPHRASE") && !sentence.contains("keyring"),
            "{sentence}"
        );
        assert!(path.is_dir(), "still there");
    }

    /// The configured KDF cost reaches the key: a file sealed under it opens under
    /// it, and not under the defaults.
    #[test]
    fn the_configured_kdf_cost_seals_the_file_and_the_defaults_cannot_open_it() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let mut cfg = file_config(&path, Some("right"));
        cfg.session_kdf_memory_kib = Some(8_192);
        cfg.session_kdf_passes = Some(1);

        let Session { store, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
        store
            .save(&SessionData::default())
            .expect("a session is written");
        let Session { store, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
        assert!(store.load().expect("opens with the same cost").is_some());

        let defaults = file_config(&path, Some("right"));
        let Session { store, .. } =
            session_store_with(&legacy_paths(&defaults), &defaults, || Arc::new(NoKeyring));
        let error = store
            .load()
            .expect_err("the default cost derives another key");
        assert!(matches!(error, SessionError::Load(_)), "{error:?}");
    }

    /// A legacy plaintext file is sealed by the first load, and the reader is told
    /// once: the probe sees it plain before and sealed after, and never again.
    #[test]
    fn a_legacy_plaintext_session_is_sealed_and_reported_once() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let plain = serde_json::to_vec(&SessionData::default()).expect("a session serialises");
        std::fs::write(&path, plain).expect("a legacy file");
        let cfg = file_config(&path, Some("right"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        for round in 0..2 {
            let Session { store, .. } =
                session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
            // Before the preload: the read itself seals a legacy file.
            let was_plaintext = holds_plaintext_session(&cfg);
            assert_eq!(was_plaintext, round == 0);
            let preloaded = PreloadedStore::new(Arc::from(store));
            preloaded.load().expect("the preloaded file loads");
            let resealed =
                (was_plaintext && !holds_plaintext_session(&cfg)).then(|| RESEALED.to_owned());
            report_resealed(resealed, &tx);
        }
        drop(tx);

        let Some(AppEvent::Net(Event::SessionResealed(sentence))) = rx.try_recv().ok() else {
            panic!("the first bring-up reports the re-seal");
        };
        assert!(sentence.contains("not encrypted and now is"), "{sentence}");
        assert!(
            rx.try_recv().is_err(),
            "the second finds it sealed: said once"
        );

        let mut app = App::new();
        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::SessionResealed(sentence.clone()),
        );
        assert_eq!(app.ui.status, sentence);
    }

    /// A wrong passphrase is a typo, not a corrupt session: the file stays, and
    /// the sentence points at the passphrase.
    #[test]
    fn a_wrong_passphrase_leaves_the_file_and_names_the_passphrase() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("right")))
            .save(&SessionData::default())
            .expect("a session is written");
        let sealed = std::fs::read(&path).expect("the file exists");

        let cfg = file_config(&path, Some("wrong"));
        let Session { store, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));

        let error = store.load().expect_err("the wrong key does not open it");
        assert!(matches!(error, SessionError::Load(_)), "{error:?}");
        let sentence = format!("{:#}", key_trouble(&error, true));
        assert!(
            sentence.contains("TELEVIM_SESSION_PASSPHRASE"),
            "{sentence}"
        );
        assert_eq!(
            std::fs::read(&path).expect("the file is still there"),
            sealed
        );
    }

    /// A missing key and a rejected one are the two reasons to ask for a
    /// passphrase; a file the OS would not read is neither.
    #[test]
    fn only_a_missing_or_rejected_key_asks_for_a_passphrase() {
        let wanted = |error: &SessionError| {
            key_trouble(error, true)
                .downcast_ref::<KeyRequired>()
                .map(|key| key.rejected)
        };
        assert_eq!(
            wanted(&SessionError::Unavailable("none".into())),
            Some(false)
        );
        assert_eq!(wanted(&SessionError::Load("wrong key".into())), Some(true));
        assert_eq!(wanted(&SessionError::Read("denied".into())), None);
        assert_eq!(wanted(&SessionError::Corrupt("junk".into())), None);
        // The sentence is unchanged by the type it travels in.
        let sentence = format!(
            "{:#}",
            key_trouble(&SessionError::Unavailable("x".into()), true)
        );
        assert!(
            sentence.contains("TELEVIM_SESSION_PASSPHRASE"),
            "{sentence}"
        );
    }

    /// A key file is a key none of the keyring's failures can be answered with a
    /// passphrase, so its errors are plain and name the file and the recovery.
    #[test]
    fn a_key_file_failure_is_plain_and_names_the_key_file_and_recovery() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let key_path = dir.path().join("session.key");
        let provider = telegram_framework::sealed::KeyFileProvider::new(&key_path);
        let error = provider
            .opening_key(&[0; 16])
            .expect_err("the key file is absent");
        assert!(matches!(error, SessionError::Load(_)), "{error:?}");

        let raised = key_trouble(&error, false);
        assert!(
            raised.downcast_ref::<KeyRequired>().is_none(),
            "a key file never opens the passphrase question"
        );
        let sentence = format!("{raised:#}");
        assert!(
            sentence.contains(&key_path.display().to_string()),
            "{sentence}"
        );
        assert!(
            sentence.contains("delete the session file and this key file"),
            "{sentence}"
        );
        assert!(sentence.contains("relaunch"), "{sentence}");
        assert!(!sentence.contains(":logout"), "{sentence}");
        assert!(!sentence.contains("sign out"), "{sentence}");
        assert!(!sentence.contains("sign in again"), "{sentence}");
        assert_eq!(
            sentence
                .matches("the session file was left as it was")
                .count(),
            1,
            "{sentence}"
        );
        assert!(
            sentence.ends_with("; see docs/installing.md for the session file path"),
            "{sentence}"
        );
        assert!(!sentence.contains("remove it"), "{sentence}");
        assert!(
            !sentence.contains("TELEVIM_SESSION_PASSPHRASE"),
            "{sentence}"
        );

        for error in [
            SessionError::Load(format!("the file key at {} is short", key_path.display())),
            SessionError::Unavailable(format!(
                "could not read the file key at {}: denied",
                key_path.display()
            )),
        ] {
            let raised = key_trouble(&error, false);
            assert!(raised.downcast_ref::<KeyRequired>().is_none(), "{error:?}");
            let sentence = format!("{raised:#}");
            assert!(
                sentence.contains(&key_path.display().to_string()),
                "{sentence}"
            );
            assert!(
                sentence.ends_with(
                    "; the session file was left as it was; \
                     see docs/installing.md for the session file path"
                ),
                "{sentence}"
            );
            assert_eq!(
                sentence
                    .matches("the session file was left as it was")
                    .count(),
                1,
                "{sentence}"
            );
        }
    }

    /// A missing key file is found by the preload, before any key is made: the
    /// session file is left byte for byte and no key file appears.
    #[tokio::test]
    async fn a_missing_key_file_returns_before_the_key_probe_and_creates_no_key() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        FileStore::with_key_provider(&path, Arc::new(Fixed))
            .save(&SessionData::default())
            .expect("a session is written");
        let sealed = std::fs::read(&path).expect("the file exists");

        let key_path = dir.path().join("session.key");
        let mut cfg = file_config(&path, None);
        cfg.session_key_file = Some(key_path.clone());
        cfg.api_id = Some(1);
        cfg.api_hash = Some("0123456789abcdef".to_owned());

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let error = bring_up(
            &cfg,
            config_path(),
            Opening::Slot(AccountSlot::Legacy),
            file_key_provider_for_session(&cfg, cfg.session_path.as_deref()),
            &tx,
        )
        .await
        .expect_err("the key file is missing");

        assert!(
            error.downcast_ref::<KeyRequired>().is_none(),
            "a key file never opens the passphrase question"
        );
        let sentence = format!("{error:#}");
        assert!(
            sentence.contains(&key_path.display().to_string()),
            "{sentence}"
        );
        assert!(!key_path.exists(), "no key was created on the failure path");
        assert_eq!(
            std::fs::read(&path).expect("the session is still there"),
            sealed,
            "the session file is left as it was"
        );
    }

    /// The key file is chosen ahead of the keyring, and a passphrase ahead of the
    /// key file. Neither configured falls through to the keyring.
    #[test]
    fn a_key_file_outranks_the_keyring_and_a_passphrase_outranks_the_key_file() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let session = dir.path().join("session.bin");
        let key_path = dir.path().join("session.key");

        let mut keyed = file_config(&session, None);
        keyed.session_key_file = Some(key_path.clone());
        let provider = key_provider_for_session(&keyed, Some(&session), || {
            panic!("the keyring is not asked")
        });
        assert!(
            format!("{provider:?}").contains("KeyFileProvider"),
            "the key file is the source"
        );
        FileStore::with_key_provider(&session, provider)
            .save(&SessionData::default())
            .expect("a session is written");
        assert_eq!(
            std::fs::metadata(&key_path)
                .expect("the key file is created")
                .len(),
            32
        );

        let both = Config {
            session_path: Some(dir.path().join("both.bin")),
            session_passphrase: Some(Secret::from("chosen".to_owned())),
            session_key_file: Some(dir.path().join("unused.key")),
            ..Config::default()
        };
        let path = both.session_path.as_ref().expect("a session path");
        let provider = key_provider_for_session(&both, both.session_path.as_deref(), || {
            panic!("the keyring is not asked")
        });
        FileStore::with_key_provider(path, provider)
            .save(&SessionData::default())
            .expect("saved under the passphrase");
        assert!(
            !dir.path().join("unused.key").exists(),
            "the key file is not used"
        );
        assert!(
            FileStore::with_key_provider(path, Arc::new(PassphraseProvider::new("chosen")))
                .load()
                .expect("opens with the passphrase")
                .is_some()
        );

        let keyring = file_config(&dir.path().join("keyring.bin"), None);
        let provider = key_provider_for_session(&keyring, keyring.session_path.as_deref(), || {
            Arc::new(Fixed)
        });
        assert!(
            format!("{provider:?}").contains("Fixed"),
            "neither configured asks the keyring"
        );
    }

    #[test]
    fn a_derived_key_falls_back_for_an_existing_account_session() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let base = dir.path().join("session");
        let key = dir.path().join("session.key");
        let cfg = Config {
            session_path: Some(base),
            session_key_file: Some(key),
            session_key_file_derived: true,
            ..Config::default()
        };
        let paths = accounts::slot_paths(config_path(), &cfg, Some(7));
        let SessionTarget::File(session_path) = &paths.session else {
            panic!("account session is a file");
        };
        std::fs::write(session_path, b"existing session").expect("account session exists");

        let session = session_store_with(&paths, &cfg, || Arc::new(Fixed));
        let keys = session.keys.expect("file session has a key provider");
        assert!(
            format!("{keys:?}").contains("Fixed"),
            "the account session falls back to the legacy keychain key"
        );
    }

    /// A key-file session cannot be re-sealed under a passphrase: the guard runs
    /// before the file is opened, and leaves both files untouched.
    #[test]
    fn a_key_file_session_refuses_a_passphrase_change_and_the_file_is_untouched() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let key_path = dir.path().join("session.key");
        FileStore::with_key_provider(
            &path,
            Arc::new(telegram_framework::sealed::KeyFileProvider::new(&key_path)),
        )
        .save(&snapshot(7, 9))
        .expect("a session is written");
        let sealed = std::fs::read(&path).expect("the file exists");

        let mut cfg = file_config(&path, None);
        cfg.session_key_file = Some(key_path.clone());
        let error = change_passphrase(&cfg, None, "new", || panic!("the key file is not opened"))
            .expect_err("a key-file session is not re-sealed");

        assert!(error.contains("session_key_file"), "{error}");
        assert!(
            error.contains("sign out") && error.contains("remove"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).expect("the file exists"), sealed);
        assert!(key_path.exists(), "the key file is not deleted");
    }

    #[test]
    fn the_key_required_event_opens_the_question() {
        let mut app = App::new();
        let mut state = State::default();
        apply(
            &mut app,
            &mut state,
            Event::SessionKeyRequired { rejected: true },
        );

        assert!(app.session.locked);
        assert!(
            app.session
                .pass
                .as_ref()
                .is_some_and(|pass| pass.bad.is_some())
        );
    }

    /// The typed passphrase beats a configured one that failed, in the
    /// configuration every bring-up reads — and lives nowhere else.
    #[test]
    fn a_typed_passphrase_is_tried_ahead_of_the_configured_one_and_is_not_kept() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("right")))
            .save(&snapshot(1, 1))
            .expect("a session is written");
        let sealed = std::fs::read(&path).expect("the file exists");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(
            file_config(&path, Some("wrong")),
            std::path::PathBuf::from("televim.toml"),
            tx.clone(),
        );
        // A bring-up is in flight already, so none is spawned here.
        submit_passphrase(&mut state, "right", &tx);

        let cfg = state.cfg_now().expect("a configuration");
        assert_eq!(cfg.passphrase(), Some("right"));
        assert_eq!(
            state.cfg.as_ref().and_then(Config::passphrase),
            Some("wrong"),
            "the configured value is untouched, so nothing typed is persisted"
        );
        let Session { store, .. } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
        assert!(store.load().expect("it opens").is_some());
        assert_eq!(std::fs::read(&path).expect("still there"), sealed);
    }

    /// A passphrase that does not open the file is a read-only failure: the
    /// question comes back, and the bytes are exactly what they were.
    #[test]
    fn a_wrong_typed_passphrase_writes_nothing_and_asks_again() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("right")))
            .save(&snapshot(1, 1))
            .expect("a session is written");
        let sealed = std::fs::read(&path).expect("the file exists");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(
            file_config(&path, None),
            std::path::PathBuf::from("televim.toml"),
            tx.clone(),
        );
        submit_passphrase(&mut state, "nope", &tx);

        let cfg = state.cfg_now().expect("a configuration");
        let Session { store, keys } =
            session_store_with(&legacy_paths(&cfg), &cfg, || Arc::new(NoKeyring));
        let error = store.load().expect_err("the wrong key does not open it");
        let required = key_trouble(&error, true);
        assert_eq!(
            required
                .downcast_ref::<KeyRequired>()
                .map(|key| key.rejected),
            Some(true)
        );
        drop(keys);
        assert_eq!(std::fs::read(&path).expect("still there"), sealed);

        let mut app = App::new();
        apply(
            &mut app,
            &mut state,
            Event::SessionKeyRequired { rejected: true },
        );
        assert!(app.session.locked);
    }

    /// Replacing the typed passphrase drops the old one; nothing else holds it.
    #[test]
    fn the_typed_passphrase_is_held_only_in_the_state() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(
            Config::default(),
            std::path::PathBuf::from("televim.toml"),
            tx.clone(),
        );
        submit_passphrase(&mut state, "first", &tx);
        submit_passphrase(&mut state, "second", &tx);

        assert_eq!(
            state.passphrase.as_deref().map(String::as_str),
            Some("second")
        );
    }

    fn sealed_under(path: &std::path::Path, passphrase: &str) -> bool {
        let bytes = std::fs::read(path).expect("the file exists");
        telegram_framework::sealed::open(&bytes, &PassphraseProvider::new(passphrase))
            .is_ok_and(|plain| plain.is_some())
    }

    /// The archive is no longer one envelope file: its whole state is sealed
    /// inside the database. The account tag comes back only when the store
    /// opens under `passphrase`, so it says whether this key reads the archive.
    fn history_tag_under(path: &std::path::Path, passphrase: &str) -> Option<String> {
        HistoryFile::new(
            path.to_path_buf(),
            Arc::new(PassphraseProvider::new(passphrase)),
        )
        .load()
        .account
    }

    /// The database and its salt: the two files the stage-01 writer makes.
    fn archive_files(path: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let db = path.with_extension("db");
        let mut salt = db.file_name().expect("a file name").to_os_string();
        salt.push(".salt");
        (db.clone(), db.with_file_name(salt))
    }

    /// A change moves the session file and the history cache to the new
    /// passphrase together: both open with it, and neither with the old.
    #[test]
    fn changing_the_passphrase_reseals_the_session_and_the_history() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let history_path = dir.path().join("history.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("old")))
            .save(&snapshot(7, 9))
            .expect("a session is written");
        let history = HistoryFile::new(
            history_path.clone(),
            Arc::new(PassphraseProvider::new("old")),
        );
        history.save(&crate::history_store::HistoryCache::default(), Some("+1"));
        assert_eq!(
            history_tag_under(&history_path, "old").as_deref(),
            Some("+1")
        );

        let cfg = file_config(&path, Some("old"));
        change_passphrase(&cfg, Some(&history), "new", || Arc::new(NoKeyring))
            .expect("the change is made");

        assert!(sealed_under(&path, "new"));
        assert!(!sealed_under(&path, "old"));
        assert_eq!(
            history_tag_under(&history_path, "new").as_deref(),
            Some("+1"),
            "the archive opens under the new passphrase"
        );
        assert_eq!(
            history_tag_under(&history_path, "old"),
            None,
            "and not under the old one"
        );
        let reopened =
            FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("new")))
                .load()
                .expect("it opens")
                .expect("a session");
        assert_eq!(reopened.account().map(|a| a.user_id), Some(7));
        assert_eq!(auth_key_bytes(&reopened), auth_key_bytes(&snapshot(7, 9)));
    }

    /// The current key does not open the file: nothing is written, to either file.
    #[test]
    fn a_change_under_the_wrong_current_key_writes_nothing() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let history_path = dir.path().join("history.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("old")))
            .save(&snapshot(7, 9))
            .expect("a session is written");
        let history = HistoryFile::new(
            history_path.clone(),
            Arc::new(PassphraseProvider::new("old")),
        );
        history.save(&crate::history_store::HistoryCache::default(), Some("+1"));
        let (history_db, history_salt) = archive_files(&history_path);
        let session_bytes = std::fs::read(&path).expect("exists");
        let history_bytes = std::fs::read(&history_db).expect("the archive exists");
        let salt_bytes = std::fs::read(&history_salt).expect("the salt exists");

        let cfg = file_config(&path, Some("wrong"));
        let error = change_passphrase(&cfg, Some(&history), "new", || Arc::new(NoKeyring))
            .expect_err("the file does not open");

        assert!(error.contains("TELEVIM_SESSION_PASSPHRASE"), "{error}");
        assert_eq!(std::fs::read(&path).expect("exists"), session_bytes);
        assert_eq!(
            std::fs::read(&history_db).expect("the archive is still there"),
            history_bytes,
            "the wrong key changed no record"
        );
        assert_eq!(
            std::fs::read(&history_salt).expect("the salt is still there"),
            salt_bytes,
            "and no salt"
        );
    }

    /// The archive does not open under the key the change is reading with: the
    /// change fails before the session is written, so a reader whose passphrase
    /// did not change keeps an archive that still opens.
    #[test]
    fn a_history_archive_that_cannot_be_resealed_leaves_the_session_alone() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let history_path = dir.path().join("history.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("old")))
            .save(&snapshot(7, 9))
            .expect("a session is written");
        HistoryFile::new(
            history_path.clone(),
            Arc::new(PassphraseProvider::new("other")),
        )
        .save(&crate::history_store::HistoryCache::default(), Some("+1"));
        let history = HistoryFile::new(
            history_path.clone(),
            Arc::new(PassphraseProvider::new("wrong")),
        );

        let cfg = file_config(&path, Some("old"));
        let error = change_passphrase(&cfg, Some(&history), "new", || Arc::new(NoKeyring))
            .expect_err("the archive does not open under this key");

        assert!(error.contains("could not be read"), "{error}");
        assert!(
            sealed_under(&path, "old"),
            "the session is still sealed under the passphrase it had"
        );
        assert!(!sealed_under(&path, "new"));
        assert_eq!(
            history_tag_under(&history_path, "other").as_deref(),
            Some("+1"),
            "and the archive still opens under the key it was written with"
        );
    }

    /// The session write itself fails, after the archive was already resealed:
    /// the change is rolled back, so the archive still opens under the
    /// passphrase it had and the session file was never replaced. The flush the
    /// real write now does is not something a test can observe, so what is
    /// checked here is the recovery around it.
    #[test]
    fn a_session_that_cannot_be_written_puts_the_archive_back() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        let history_path = dir.path().join("history.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("old")))
            .save(&snapshot(7, 9))
            .expect("a session is written");
        let history = HistoryFile::new(
            history_path.clone(),
            Arc::new(PassphraseProvider::new("old")),
        );
        history.save(&crate::history_store::HistoryCache::default(), Some("+1"));

        // The write goes through a temp sibling; a directory sitting on that
        // one name makes the write fail while the load before it still works.
        std::fs::create_dir(path.with_file_name(format!("session.bin.{}.tmp", std::process::id())))
            .expect("the temp name is blocked");

        let cfg = file_config(&path, Some("old"));
        let error = change_passphrase(&cfg, Some(&history), "new", || Arc::new(NoKeyring))
            .expect_err("the session write is refused");

        assert!(error.contains("could not write"), "{error}");
        assert!(
            sealed_under(&path, "old"),
            "the session file was never replaced"
        );
        assert_eq!(
            history_tag_under(&history_path, "old").as_deref(),
            Some("+1"),
            "the archive was put back under the passphrase it had"
        );
    }

    /// The session write fails after its rename: the new session is in place,
    /// so the change stands, and the archive is not put back under a passphrase
    /// the session no longer uses.
    #[cfg(unix)]
    #[test]
    fn a_session_saved_before_its_sync_failed_keeps_the_new_passphrase() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("a scratch directory");
        let session_dir = dir.path().join("session");
        std::fs::create_dir(&session_dir).expect("a session directory");
        let path = session_dir.join("session.bin");
        let history_path = dir.path().join("history.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("old")))
            .save(&snapshot(7, 9))
            .expect("a session is written");
        let history = HistoryFile::new(
            history_path.clone(),
            Arc::new(PassphraseProvider::new("old")),
        );
        history.save(&crate::history_store::HistoryCache::default(), Some("+1"));

        // Write and search but no read: the temp is created and renamed, and
        // the directory then cannot be opened to be synced.
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o300))
            .expect("the directory is restricted");
        let cfg = file_config(&path, Some("old"));
        let result = change_passphrase(&cfg, Some(&history), "new", || Arc::new(NoKeyring));
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700))
            .expect("the directory is restored");

        result.expect("the new session is in place, so the change stands");
        assert!(
            sealed_under(&path, "new"),
            "the session is under the new passphrase"
        );
        assert_eq!(
            history_tag_under(&history_path, "new").as_deref(),
            Some("+1"),
            "and the archive still opens under it"
        );
    }

    #[test]
    fn an_empty_new_passphrase_and_a_missing_session_file_are_refused() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let path = dir.path().join("session.bin");
        FileStore::with_key_provider(&path, Arc::new(PassphraseProvider::new("old")))
            .save(&snapshot(7, 9))
            .expect("a session is written");
        let sealed = std::fs::read(&path).expect("exists");

        let cfg = file_config(&path, Some("old"));
        assert!(change_passphrase(&cfg, None, "  ", || Arc::new(NoKeyring)).is_err());
        assert_eq!(std::fs::read(&path).expect("exists"), sealed);

        let error = change_passphrase(&Config::default(), None, "new", || Arc::new(NoKeyring))
            .expect_err("no session file is configured");
        assert!(error.contains("no session file"), "{error}");
    }

    /// The event for a finished change keeps the new passphrase in the state, so
    /// a reconnect in this process opens the file with it.
    #[test]
    fn a_finished_change_is_held_for_the_rest_of_the_process() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(
            file_config(std::path::Path::new("/x"), Some("old")),
            std::path::PathBuf::from("televim.toml"),
            tx,
        );
        let mut app = App::new();
        apply(
            &mut app,
            &mut state,
            Event::PassphraseChanged(Ok(tui::app::Secret::new("new".to_owned()))),
        );
        assert_eq!(
            state
                .cfg_now()
                .and_then(|cfg| cfg.passphrase().map(str::to_owned)),
            Some("new".to_owned())
        );

        // A refused change leaves what was held as it was.
        apply(
            &mut app,
            &mut state,
            Event::PassphraseChanged(Err("denied".to_owned())),
        );
        assert_eq!(
            state
                .cfg_now()
                .and_then(|cfg| cfg.passphrase().map(str::to_owned)),
            Some("new".to_owned())
        );
    }
}

/// Tests for the media open: the suffix table, the failure sentences, the kind
/// lookup and the file write. Its own module because the helpers above want
/// their own sample messages, not the ones the chat tests build.
#[cfg(test)]
mod media_tests {
    use std::borrow::Cow;
    use std::path::PathBuf;

    use domain::message::MessageStatus;

    use super::*;

    /// The conversation the sample messages belong to.
    const CHAT: i64 = 7;

    fn app_for_chat(chat_id: i64) -> App {
        let mut app = App::new();
        app.set_chats(vec![Chat {
            read_outbox_max_id: None,
            id: chat_id,
            title: format!("chat-{chat_id}"),
            kind: domain::chat::ChatKind::Private,
            last_message: None,
            unread_count: 0,
            last_message_id: None,
            last_timestamp: None,
            pinned: false,
            muted: false,
            unread_mark: false,
            presence: None,
            deleted: false,
        }]);
        app.select_chat(0);
        app
    }

    /// A media message of `kind` in `chat_id`, for the view the open looks in.
    fn media_message(chat_id: i64, id: i64, kind: Option<MediaKind>) -> Message {
        Message {
            id,
            chat_id,
            text: Cow::Borrowed(""),
            timestamp: id,
            status: MessageStatus::Received,
            is_outgoing: false,
            is_service: false,
            reply_to: None,
            media: kind,
            media_id: None,
        }
    }

    /// Every failure is a sentence that says nothing was saved.
    #[test]
    fn every_download_failure_becomes_a_sentence_that_says_nothing_was_saved() {
        let unavailable = ProtoError::Framework(FrameworkError::MediaUnavailable {
            peer_id: 1,
            message_id: 2,
        });
        assert!(media_failure(&unavailable).contains("no media televim can fetch"));
        assert!(media_failure(&unavailable).contains("nothing was saved"));

        let out_of_range = ProtoError::MessageIdOutOfRange {
            peer_id: 1,
            id: i64::MAX,
        };
        assert!(media_failure(&out_of_range).contains("outside telegram's range"));
    }

    /// The kind is read only from a message on show, in the chat it was asked
    /// for: a message that is gone, bare, or in another chat is refused.
    #[test]
    fn an_open_resolves_the_kind_only_for_a_message_on_show_with_media() {
        let mut view = ConversationView::new(CHAT);
        view.window.replace([
            media_message(CHAT, 1, Some(MediaKind::Gif)),
            media_message(CHAT, 2, None),
        ]);

        assert_eq!(open_media_kind(&view, CHAT, 1), Some(MediaKind::Gif));
        assert_eq!(open_media_kind(&view, CHAT, 2), None, "carries no media");
        assert_eq!(open_media_kind(&view, CHAT, 3), None, "not on show");
        assert_eq!(open_media_kind(&view, CHAT + 1, 1), None, "another chat");
    }

    /// An app on `CHAT` holding one voice message, and a state with an empty
    /// media cache and no client.
    fn voice_setup(dir: &Path) -> (App, State) {
        let mut app = app_for_chat(CHAT);
        app.conversation.conversation.window.replace([media_message(
            CHAT,
            1,
            Some(MediaKind::Voice),
        )]);
        let mut state = State::default();
        state.set_media_cache(MediaCache::open(dir.to_path_buf(), None, None));
        (app, state)
    }

    /// A voice message that is not cached and has no client to fetch it is
    /// refused out loud, and nothing is left waiting on a download.
    #[test]
    fn a_play_with_nothing_cached_and_no_client_says_so() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());

        assert_eq!(state.toggle_playback(&mut app, CHAT, 1), None);

        assert!(app.ui.status.contains("no connection"));
        assert_eq!(state.play_pending, None);
        assert!(state.playing.is_none());
    }

    /// Only a voice note is played: other media, and a message not on show, are
    /// ignored without a download.
    #[test]
    fn a_play_of_anything_but_a_voice_note_does_nothing() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());
        app.conversation.conversation.window.replace([media_message(
            CHAT,
            2,
            Some(MediaKind::Photo),
        )]);

        let status = app.ui.status.clone();

        assert_eq!(state.toggle_playback(&mut app, CHAT, 2), None);
        assert_eq!(state.toggle_playback(&mut app, CHAT, 1), None);
        assert_eq!(state.play_pending, None);
        assert_eq!(app.ui.status, status, "nothing was said");
    }

    /// A download that was to start playback goes to the player and not to the
    /// viewer queue; with the reader gone from the chat it goes nowhere.
    #[test]
    fn a_play_download_that_lands_elsewhere_is_not_opened_in_a_viewer() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());
        app.conversation.conversation.window.replace([]);
        state.play_pending = Some((CHAT, 1));
        state.play_downloads = vec![(CHAT, 1)];

        apply_media(
            &mut app,
            &mut state,
            Event::MediaSaved {
                chat_id: CHAT,
                message_id: 1,
                path: dir.path().join("note.ogg"),
                kind: MediaKind::Voice,
            },
        );

        assert_eq!(state.play_pending, None);
        assert!(state.take_media().is_empty(), "the viewer got nothing");
        assert!(state.playing.is_none());
    }

    /// A failed or cancelled download forgets that it was to start playback.
    #[test]
    fn a_failed_play_download_stops_waiting() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());

        state.play_pending = Some((CHAT, 1));
        apply_media(
            &mut app,
            &mut state,
            Event::MediaFailed {
                chat_id: CHAT,
                message_id: 1,
                reason: "offline".to_owned(),
            },
        );
        assert_eq!(state.play_pending, None);

        state.play_pending = Some((CHAT, 1));
        apply_media(
            &mut app,
            &mut state,
            Event::MediaCancelled {
                chat_id: CHAT,
                message_id: 1,
            },
        );
        assert_eq!(state.play_pending, None);
    }

    /// A message deleted while its note plays ends the note, and the next pass
    /// clears the screen's record.
    #[test]
    fn deleting_the_playing_message_stops_it() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());
        state.playing = Some(Playing {
            chat_id: CHAT,
            message_id: 1,
            path: dir.path().join("note.ogg"),
        });

        state.forget_media_messages(&[2]);
        assert!(state.playing.is_some(), "another message's deletion");

        state.forget_media_messages(&[1]);
        assert!(state.playing.is_none());
        assert_eq!(state.playback_report(CHAT), None);
        apply_playback(&mut app, None);
        assert_eq!(app.conversation.playback.current(), None);
    }

    fn saved(message_id: i64, dir: &Path) -> Event {
        Event::MediaSaved {
            chat_id: CHAT,
            message_id,
            path: dir.join("note.ogg"),
            kind: MediaKind::Voice,
        }
    }

    /// A download the reader asked to play, overtaken by a second play, still
    /// goes to no viewer when it lands, and does not take the second's place.
    #[test]
    fn an_overtaken_play_download_reaches_no_viewer_and_no_player() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());
        state.play_downloads = vec![(CHAT, 1), (CHAT, 2)];
        state.play_pending = Some((CHAT, 2));

        apply_media(&mut app, &mut state, saved(1, dir.path()));

        assert!(state.take_media().is_empty(), "the viewer got nothing");
        assert_eq!(
            state.play_pending,
            Some((CHAT, 2)),
            "the second still waits"
        );
        assert_eq!(state.play_downloads, vec![(CHAT, 2)]);
        assert!(state.playing.is_none());
    }

    /// Playing another note drops the wait for a download, so a late file does
    /// not cut the note off.
    #[test]
    fn starting_a_note_drops_the_wait_for_a_download() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());
        state.play_pending = Some((CHAT, 1));

        state.start_playback(&mut app, CHAT, 2, dir.path().join("missing.ogg"));

        assert_eq!(state.play_pending, None);
    }

    /// Leaving the chat drops the wait, with no note playing to notice it.
    #[test]
    fn leaving_the_chat_drops_the_wait_for_a_download() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (_app, mut state) = voice_setup(dir.path());
        state.play_pending = Some((CHAT, 1));

        assert_eq!(state.playback_report(CHAT), None);
        assert_eq!(state.play_pending, Some((CHAT, 1)), "still in the chat");
        assert_eq!(state.playback_report(CHAT + 1), None);
        assert_eq!(state.play_pending, None);
    }

    /// A message deleted while its download runs is not played when it lands.
    #[test]
    fn a_deleted_message_is_not_played_when_its_download_lands() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (mut app, mut state) = voice_setup(dir.path());
        state.play_downloads = vec![(CHAT, 1)];
        state.play_pending = Some((CHAT, 1));

        state.forget_media_messages(&[1]);
        assert_eq!(state.play_pending, None);

        // And with the wait still set, a message that has left the window is
        // not played either.
        state.play_pending = Some((CHAT, 1));
        app.conversation.conversation.window.replace([]);
        apply_media(&mut app, &mut state, saved(1, dir.path()));
        assert!(state.playing.is_none());
        assert!(state.take_media().is_empty());
    }

    /// Every way the media cache is dropped or edited out from under a note lets
    /// the note go first, so its pin is released against the cache that holds it.
    #[test]
    fn dropping_the_cache_stops_the_note_it_holds() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (_app, mut state) = voice_setup(dir.path());
        let play = |state: &mut State| {
            state.playing = Some(Playing {
                chat_id: CHAT,
                message_id: 1,
                path: dir.path().join("note.ogg"),
            });
            state.play_pending = Some((CHAT, 2));
        };

        play(&mut state);
        state.forget_media();
        assert!(state.playing.is_none() && state.play_pending.is_none());

        play(&mut state);
        state.forget_media_message(CHAT, 2);
        assert!(state.playing.is_some(), "another message was edited");
        state.forget_media_message(CHAT, 1);
        assert!(state.playing.is_none());

        play(&mut state);
        state.forget_playback(|chat, _| chat == CHAT + 1);
        assert!(state.playing.is_some(), "another chat was deleted");
        state.forget_playback(|chat, _| chat == CHAT);
        assert!(state.playing.is_none() && state.play_pending.is_none());
    }

    /// The record follows the player's report and is cleared when there is none.
    #[test]
    fn the_playback_record_follows_the_report() {
        let mut app = app_for_chat(CHAT);
        let report = Playback {
            position: Duration::from_secs(2),
            total: Some(Duration::from_secs(9)),
            paused: true,
            finished: false,
        };

        apply_playback(&mut app, Some((4, report)));
        assert_eq!(
            app.conversation.playback.current(),
            Some(&NowPlaying {
                message_id: 4,
                position: Duration::from_secs(2),
                total: Some(Duration::from_secs(9)),
                paused: true,
            })
        );

        apply_playback(&mut app, None);
        assert_eq!(app.conversation.playback.current(), None);
    }

    /// A miss stores the download and answers with its file; the next open of the
    /// same message is answered from disk, with no download to ask for.
    #[test]
    fn a_download_is_stored_once_and_the_next_open_is_served_from_disk() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Mutex::new(MediaCache::open(dir.path().to_path_buf(), None, None));

        assert!(
            cached_media(&cache, CHAT, 5, None, MediaKind::Video).is_none(),
            "nothing cached yet"
        );

        let Event::MediaSaved { path, .. } =
            keep_download(&cache, CHAT, 5, None, MediaKind::Video, b"clip")
        else {
            panic!("a stored download answers with its file");
        };
        assert_eq!(std::fs::read(&path).expect("the file"), b"clip");

        let Some(Event::MediaSaved {
            path: again,
            message_id,
            ..
        }) = cached_media(&cache, CHAT, 5, None, MediaKind::Video)
        else {
            panic!("the cached message is served from disk");
        };
        assert_eq!(again, path);
        assert_eq!(message_id, 5);
    }

    /// An animated sticker's saved event keeps its own kind, and the file it
    /// names is the one the viewer's extension tells the opener to use.
    #[test]
    fn an_animated_sticker_keeps_its_kind_when_saved_and_served() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Mutex::new(MediaCache::open(dir.path().to_path_buf(), None, None));
        let bytes = [0x1a, 0x45, 0xdf, 0xa3, 0x01];

        let Event::MediaSaved {
            path,
            kind,
            message_id,
            ..
        } = keep_download(&cache, CHAT, 8, None, MediaKind::AnimatedSticker, &bytes)
        else {
            panic!("a stored download answers with its file");
        };
        assert_eq!(kind, MediaKind::AnimatedSticker);
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("webm"));
        assert_eq!(message_id, 8);

        let Some(Event::MediaSaved {
            path: again, kind, ..
        }) = cached_media(&cache, CHAT, 8, None, MediaKind::AnimatedSticker)
        else {
            panic!("the cached message is served from disk");
        };
        assert_eq!(again, path, "the same file, not a second copy");
        assert_eq!(
            kind,
            MediaKind::AnimatedSticker,
            "the kind is not lost on the way back"
        );
    }

    /// A flash still on its deadline when a download begins must not clear the
    /// progress sentence: the sentence carries no deadline of its own.
    #[test]
    fn the_download_sentence_outlasts_an_older_flash() {
        let mut app = App::new();
        app.flash("an older flash");

        begin_media_download(&mut app, CHAT, 5);

        assert_eq!(app.ui.status, "downloading media…");
        // Far past any flash deadline the tui can set.
        let later = Instant::now() + Duration::from_secs(3600);
        assert!(!app.expire_status(later), "the sentence has no deadline");
        assert_eq!(app.ui.status, "downloading media…");
    }

    /// An edit drops its message's cached file, and only that one.
    #[test]
    fn an_edited_message_drops_its_cache_entry() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let mut app = App::new();
        let mut state = State::default();
        state.set_media_cache(MediaCache::open(dir.path().to_path_buf(), None, None));
        let cache = state.media_cache.clone().expect("the cache is set");
        keep_download(&cache, CHAT, 5, None, MediaKind::Video, b"clip");
        keep_download(&cache, CHAT, 6, None, MediaKind::Video, b"more");
        keep_download(&cache, CHAT, 7, None, MediaKind::Video, b"own");
        keep_download(&cache, CHAT + 1, 5, None, MediaKind::Video, b"other");

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::MessageEdited {
                chat_id: CHAT,
                message_id: 6,
                new_text: Cow::Borrowed("edited"),
            }),
        );
        assert!(
            cached_media(&cache, CHAT, 6, None, MediaKind::Video).is_none(),
            "the edited file goes"
        );
        assert!(
            cached_media(&cache, CHAT, 5, None, MediaKind::Video).is_some(),
            "others stay"
        );
    }

    /// A deletion drops the cached file whichever way it arrives, the feed's or
    /// the reader's own. The feed names no chat, so the id's copy in every chat
    /// goes.
    #[test]
    fn a_deleted_message_is_dropped_from_the_cache_in_every_chat() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let mut app = App::new();
        let mut state = State::default();
        state.set_media_cache(MediaCache::open(dir.path().to_path_buf(), None, None));
        let cache = state.media_cache.clone().expect("the cache is set");
        keep_download(&cache, CHAT, 5, None, MediaKind::Video, b"clip");
        keep_download(&cache, CHAT + 1, 5, None, MediaKind::Video, b"other");
        keep_download(&cache, CHAT, 7, None, MediaKind::Video, b"own");

        apply(
            &mut app,
            &mut state,
            Event::Update(UpdateEvent::MessagesDeleted {
                message_ids: vec![5],
            }),
        );
        assert!(cached_media(&cache, CHAT, 5, None, MediaKind::Video).is_none());
        assert!(
            cached_media(&cache, CHAT + 1, 5, None, MediaKind::Video).is_none(),
            "the same id in another chat goes too"
        );

        apply(
            &mut app,
            &mut state,
            Event::Deleted {
                chat_id: CHAT,
                message_ids: vec![7],
                result: Ok(()),
            },
        );
        assert!(
            cached_media(&cache, CHAT, 7, None, MediaKind::Video).is_none(),
            "the reader's own delete too"
        );
    }

    /// A file downloaded for one chat is cached under its media id too, so the
    /// same file forwarded into another chat is served from disk. A hit is an
    /// answer, and `save_media` returns it before any download is asked for.
    #[test]
    fn a_forwarded_file_in_another_chat_is_served_from_the_cache() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Mutex::new(MediaCache::open(dir.path().to_path_buf(), None, None));
        let Event::MediaSaved { path, .. } =
            keep_download(&cache, CHAT, 5, Some(77), MediaKind::Video, b"clip")
        else {
            panic!("a stored download answers with its file");
        };

        let Some(Event::MediaSaved {
            path: forwarded,
            chat_id,
            message_id,
            ..
        }) = cached_media(&cache, CHAT + 1, 9, Some(77), MediaKind::Video)
        else {
            panic!("the forwarded copy is served from disk");
        };
        assert_eq!(forwarded, path);
        assert_eq!((chat_id, message_id), (CHAT + 1, 9));
    }

    /// The media id written to the history file is what a *restart* finds: the
    /// id comes back through the file, and a copy in another chat is served from
    /// the cache without a download — its own message key was never stored.
    #[test]
    fn a_restored_media_id_serves_a_forwarded_copy_after_a_restart() {
        const MEDIA: i64 = 77;
        let root = tempfile::tempdir().expect("a scratch directory");

        // The download is filed under the media id as well as the message key,
        // exactly as `keep_download` files it.
        let cache = Mutex::new(MediaCache::open(root.path().join("media"), None, None));
        let Event::MediaSaved { path, .. } =
            keep_download(&cache, CHAT, 5, Some(MEDIA), MediaKind::Video, b"clip")
        else {
            panic!("a stored download answers with its file");
        };
        drop(cache);

        // A history file remembers the id on a copy in another chat.
        let mut forwarded = media_message(CHAT + 1, 9, Some(MediaKind::Video));
        forwarded.media_id = Some(MEDIA);
        let mut history = HistoryCache::default();
        history.put(CHAT + 1, &[forwarded]);
        let file = HistoryFile::for_test(root.path().join("televim.history.json"));
        file.save(&history, Some("+1555"));

        // A new launch: the cache is reopened, the file re-read, and the id
        // arrives through the file rather than a hand-built message.
        let cache = Mutex::new(MediaCache::open(root.path().join("media"), None, None));
        let restored = file
            .load()
            .cache
            .get(CHAT + 1)
            .into_iter()
            .next()
            .expect("the saved message comes back");
        assert_eq!(
            restored.media_id,
            Some(MEDIA),
            "the restored message carries the id"
        );

        let Some(Event::MediaSaved {
            path: served,
            chat_id,
            message_id,
            ..
        }) = cached_media(
            &cache,
            CHAT + 1,
            restored.id,
            restored.media_id,
            MediaKind::Video,
        )
        else {
            panic!("the forwarded copy is served from the cache, not the wire");
        };
        assert_eq!(served, path, "the file the first chat downloaded");
        assert_eq!((chat_id, message_id), (CHAT + 1, restored.id));
    }

    /// Without an id a message is looked up by its own key alone, as it always
    /// was: another chat's copy is not its file, and an id that was never stored
    /// falls back to the message's key.
    #[test]
    fn a_file_without_an_id_falls_back_to_the_message_key() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Mutex::new(MediaCache::open(dir.path().to_path_buf(), None, None));
        keep_download(&cache, CHAT, 5, None, MediaKind::Video, b"clip");

        assert!(
            cached_media(&cache, CHAT + 1, 9, None, MediaKind::Video).is_none(),
            "no id and another chat is a miss"
        );
        assert!(cached_media(&cache, CHAT, 5, None, MediaKind::Video).is_some());
        assert!(
            cached_media(&cache, CHAT, 5, Some(77), MediaKind::Video).is_some(),
            "an id that is not stored falls back to the message's own key"
        );
    }

    /// A download larger than the old 16 MiB ceiling streams to disk in chunks
    /// and is stored whole: the writer hashes as it writes, and the cache keeps
    /// the result — the memory ceiling is the disk quota now, not the payload.
    #[tokio::test]
    async fn a_download_larger_than_the_old_ceiling_streams_and_is_stored() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Arc::new(Mutex::new(MediaCache::open(
            dir.path().to_path_buf(),
            None,
            None,
        )));
        let temp = cache
            .lock()
            .expect("the media cache lock is not poisoned")
            .download_temp_path();

        let chunk = vec![7_u8; 512 * 1024];
        let count = 40_usize; // 20 MiB, past the removed 16 MiB ceiling.
        let expected = (chunk.len() as u64) * (count as u64);

        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let writer = std::thread::spawn({
            let temp = temp.clone();
            move || write_streamed(&temp, rx)
        });
        for _ in 0..count {
            tx.send(chunk.clone()).expect("the writer is reading");
        }
        drop(tx);
        let streamed = writer
            .join()
            .expect("the writer does not panic")
            .expect("the stream writes to disk");

        assert_eq!(streamed.size, expected, "the whole payload was written");
        assert!(
            streamed.size > 16 * 1024 * 1024,
            "larger than the ceiling that used to refuse it"
        );

        let Event::MediaSaved { path, .. } =
            keep_streamed(cache, CHAT, 5, None, MediaKind::Video, temp, streamed).await
        else {
            panic!("a stored stream answers with its file");
        };
        assert_eq!(
            std::fs::metadata(&path).expect("the file is there").len(),
            expected,
            "the stored blob is the whole stream"
        );
        assert_eq!(
            std::fs::read(&path).expect("the file is there")[0],
            7,
            "and carries the streamed bytes"
        );
    }

    /// A cancelled download leaves nothing behind: its temp file is removed and
    /// nothing is stored.
    #[test]
    fn a_cancelled_download_removes_its_temp_and_leaves_no_blob() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Mutex::new(MediaCache::open(dir.path().to_path_buf(), None, None));
        let temp = cache
            .lock()
            .expect("the media cache lock is not poisoned")
            .download_temp_path();
        std::fs::write(&temp, b"partial").expect("a temp file is written");

        let cancel = AtomicBool::new(true);
        let refusal = Mutex::new(None);
        let event = settle_interrupted(&refusal, &cancel, &temp, CHAT, 5);

        assert!(matches!(event, Event::MediaCancelled { .. }));
        assert!(!temp.exists(), "the cancelled download's temp file is gone");
        assert!(
            cached_media(&cache, CHAT, 5, None, MediaKind::Video).is_none(),
            "and nothing was stored"
        );
    }

    /// A refused download is the same: its temp file goes, and the refusal is a
    /// sentence that says nothing was saved.
    #[test]
    fn a_refused_download_removes_its_temp_and_says_nothing_was_saved() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let temp = dir.path().join(".download-test.tmp");
        std::fs::write(&temp, b"partial").expect("a temp file is written");

        let cancel = AtomicBool::new(false);
        let refusal = Mutex::new(Some(StreamRefusal::OverCap { size: 10, cap: 5 }));
        let event = settle_interrupted(&refusal, &cancel, &temp, CHAT, 5);

        let Event::MediaFailed { reason, .. } = event else {
            panic!("a refusal is a failure event");
        };
        assert!(reason.contains("nothing was saved"), "{reason}");
        assert!(!temp.exists(), "the refused download's temp file is gone");
    }

    /// The progress report puts each chunk on the channel, in order; once the
    /// cancel flag is set it answers `false`, and that chunk is not reported.
    #[test]
    fn progress_reports_each_chunk_and_a_cancel_stops_the_next() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = AtomicBool::new(false);

        assert!(report_progress(&tx, CHAT, 9, &cancel, 3, Some(10)));
        assert!(report_progress(&tx, CHAT, 9, &cancel, 7, Some(10)));
        cancel.store(true, Ordering::Relaxed);
        assert!(
            !report_progress(&tx, CHAT, 9, &cancel, 8, Some(10)),
            "a cancel stops the transfer before its next chunk"
        );

        let mut seen = Vec::new();
        while let Ok(AppEvent::Net(Event::MediaProgress {
            downloaded, total, ..
        })) = rx.try_recv()
        {
            seen.push((downloaded, total));
        }
        assert_eq!(
            seen,
            vec![(3, Some(10)), (7, Some(10))],
            "the refused chunk is not reported"
        );
    }

    /// The admission decision refuses media over the cap and media the disk has
    /// no room for, and admits what fits — the free-space check AC2 asks for,
    /// tested without a filesystem.
    #[test]
    fn a_stream_is_refused_over_the_cap_or_when_space_is_short() {
        let cap = 1_000;

        assert!(
            stream_refusal(cap, Some(900), Some(u64::MAX)).is_none(),
            "under the cap with room is admitted"
        );
        assert!(
            matches!(
                stream_refusal(cap, Some(cap + 1), Some(u64::MAX)),
                Some(StreamRefusal::OverCap { size, cap: c }) if size == cap + 1 && c == cap
            ),
            "over the byte cap is refused"
        );
        assert!(
            matches!(
                stream_refusal(cap, Some(900), Some(0)),
                Some(StreamRefusal::NoSpace { .. })
            ),
            "no room for the declared size plus the margin is refused"
        );
        assert!(
            stream_refusal(cap, None, Some(0)).is_none(),
            "an undeclared size is not refused up front"
        );
    }

    /// A cancel reaches the in-flight download of its own message only, and a
    /// download that settles leaves the in-flight list, so a later cancel finds
    /// nothing to set.
    #[test]
    fn a_cancel_sets_only_its_own_download_and_settling_forgets_it() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(
            Config::default(),
            std::path::PathBuf::from("televim.toml"),
            tx,
        );
        let mut app = App::new();
        let ours = Arc::new(AtomicBool::new(false));
        let other = Arc::new(AtomicBool::new(false));
        state.media_cancel.push(MediaCancel {
            chat_id: CHAT,
            message_id: 9,
            flag: Arc::clone(&ours),
        });
        state.media_cancel.push(MediaCancel {
            chat_id: CHAT,
            message_id: 10,
            flag: Arc::clone(&other),
        });

        state.cancel_media(CHAT, 9);
        assert!(ours.load(Ordering::Relaxed));
        assert!(
            !other.load(Ordering::Relaxed),
            "a neighbour is not cancelled"
        );

        apply(
            &mut app,
            &mut state,
            Event::MediaCancelled {
                chat_id: CHAT,
                message_id: 9,
            },
        );
        assert_eq!(
            state.media_cancel.len(),
            1,
            "the settled download is forgotten"
        );
        assert!(
            state.take_media().is_empty(),
            "a cancelled download queues no viewer"
        );
    }

    /// Signing out cancels every download in flight: each flag is set, and the
    /// entries stay until their settle event removes them.
    #[test]
    fn signing_out_cancels_every_media_download_in_flight() {
        let mut app = App::new();
        let mut state = State::default();
        let flags: Vec<Arc<AtomicBool>> = (0..2)
            .map(|message_id| {
                let flag = Arc::new(AtomicBool::new(false));
                state.media_cancel.push(MediaCancel {
                    chat_id: CHAT,
                    message_id,
                    flag: Arc::clone(&flag),
                });
                flag
            })
            .collect();

        apply_logged_out(&mut app, &mut state, Ok(()));

        assert!(
            flags.iter().all(|flag| flag.load(Ordering::Relaxed)),
            "every in-flight download is cancelled by the sign-out"
        );
        assert_eq!(
            state.media_cancel.len(),
            2,
            "the entries leave with their settle events, not the sign-out"
        );
    }

    /// A saved file is queued for the viewer and said on the status line; a
    /// failed one is said there and queues nothing.
    #[test]
    fn apply_queues_a_saved_media_path_and_flashes_a_failure() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State::new(
            Config::default(),
            std::path::PathBuf::from("televim.toml"),
            tx,
        );
        let mut app = App::new();

        apply(
            &mut app,
            &mut state,
            Event::MediaSaved {
                chat_id: CHAT,
                message_id: 9,
                path: PathBuf::from("televim-1-7-9.mp4"),
                kind: MediaKind::Video,
            },
        );
        assert!(
            app.ui.status.contains("televim-1-7-9.mp4"),
            "{}",
            app.ui.status
        );
        assert_eq!(
            state.media.take_pending(),
            vec![(PathBuf::from("televim-1-7-9.mp4"), MediaKind::Video)]
        );

        apply(
            &mut app,
            &mut state,
            Event::MediaFailed {
                chat_id: CHAT,
                message_id: 9,
                reason: "media is over the 16 MiB limit; nothing was saved".to_owned(),
            },
        );
        assert_eq!(
            app.ui.status,
            "media is over the 16 MiB limit; nothing was saved"
        );
        assert!(state.media.take_pending().is_empty());
    }

    #[test]
    fn export_path_expands_only_tilde_and_leaves_unknown_home_unchanged() {
        let home = Path::new("/home/reader");
        assert_eq!(
            expand_tilde_with_home(Path::new("~"), Some(home)),
            home.to_path_buf()
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~/Pictures/a.png"), Some(home)),
            home.join("Pictures/a.png")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("/tmp/a.png"), Some(home)),
            PathBuf::from("/tmp/a.png")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~/a.png"), None),
            PathBuf::from("~/a.png")
        );
        assert_eq!(
            expand_tilde_with_home(Path::new("~other/a.png"), Some(home)),
            PathBuf::from("~other/a.png")
        );
    }

    #[test]
    fn exported_media_copy_overwrites_the_named_destination() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let source = dir.path().join("cached.png");
        let destination = dir.path().join("out.png");
        fs::write(&source, b"media bytes").expect("source exists");
        fs::write(&destination, b"old bytes").expect("destination exists");

        copy_exported_media(&source, &destination).expect("copy succeeds");

        assert_eq!(
            fs::read(destination).expect("destination exists"),
            b"media bytes"
        );
    }

    #[test]
    fn media_export_fold_reports_success_and_copy_failure() {
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();
        let flag = Arc::new(AtomicBool::new(false));
        state.media_cancel.push(MediaCancel {
            chat_id: CHAT,
            message_id: 9,
            flag,
        });
        app.conversation.downloads.start(CHAT, 9);

        apply_media_exported(
            &mut app,
            &mut state,
            CHAT,
            9,
            MediaKind::Photo,
            "~/Pictures/a.png",
            Ok(()),
        );

        assert_eq!(app.ui.status, "saved image to ~/Pictures/a.png");
        assert!(app.conversation.downloads.get(CHAT, 9).is_none());
        assert!(state.media_cancel.is_empty());

        apply_media_exported(
            &mut app,
            &mut state,
            CHAT,
            10,
            MediaKind::File,
            "/read-only/report.pdf",
            Err("permission denied".to_owned()),
        );

        assert_eq!(
            app.ui.status,
            "save: could not write /read-only/report.pdf — permission denied"
        );
    }

    #[test]
    fn upload_progress_creates_and_updates_the_row_state() {
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::UploadProgress {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                sent: 42,
                total: 100,
            },
        );

        assert_eq!(
            app.conversation.downloads.get(CHAT, -1),
            Some(&tui::download::Outcome::InFlight {
                downloaded: 42,
                total: Some(100),
            })
        );
    }

    #[test]
    fn upload_progress_for_a_closed_chat_creates_no_row_state() {
        let mut app = app_for_chat(CHAT);
        app.conversation.conversation.window.chat_id = CHAT + 1;
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::UploadProgress {
                generation: 0,
                chat_id: CHAT,
                temp_id: -1,
                sent: 42,
                total: 100,
            },
        );

        assert!(app.conversation.downloads.get(CHAT, -1).is_none());
    }

    #[test]
    fn settling_an_upload_for_a_closed_chat_forgets_its_progress() {
        let mut app = app_for_chat(CHAT);
        app.conversation.conversation.window.chat_id = CHAT + 1;
        let mut state = State::default();
        app.conversation.downloads.start(CHAT, -1);
        app.conversation.downloads.progress(CHAT, -1, 10, Some(20));
        let sent = Message {
            id: 5,
            chat_id: CHAT,
            text: Cow::Borrowed(""),
            timestamp: 5,
            status: MessageStatus::Sent,
            is_outgoing: true,
            reply_to: None,
            media: Some(MediaKind::Photo),
            is_service: false,
            media_id: Some(8),
        };

        apply_sent(&mut app, &mut state, CHAT, -1, Ok(sent));

        assert!(app.conversation.downloads.get(CHAT, -1).is_none());
    }

    #[test]
    fn successful_upload_frees_progress_and_local_path_but_failure_keeps_them() {
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();
        let cancel = store_pending_upload(
            &mut state,
            -1,
            UploadSource::file(PathBuf::from("picture.png"), MediaKind::Photo),
        );
        app.begin_send(-1);
        app.conversation.downloads.start(CHAT, -1);
        app.conversation.downloads.progress(CHAT, -1, 10, Some(20));
        let sent = Message {
            id: 5,
            chat_id: CHAT,
            text: Cow::Borrowed(""),
            timestamp: 5,
            status: MessageStatus::Sent,
            is_outgoing: true,
            reply_to: None,
            media: Some(MediaKind::Photo),
            is_service: false,
            media_id: Some(8),
        };

        apply_sent(&mut app, &mut state, CHAT, -1, Ok(sent));

        assert!(!cancel.load(Ordering::Relaxed));
        assert!(!state.pending_uploads.contains_key(&-1));
        assert!(app.conversation.downloads.get(CHAT, -1).is_none());

        let cancel = store_pending_upload(
            &mut state,
            -2,
            UploadSource::file(PathBuf::from("document.pdf"), MediaKind::File),
        );
        app.begin_send(-2);
        app.conversation.downloads.start(CHAT, -2);
        cancel_upload(&state, -2);

        apply_sent(
            &mut app,
            &mut state,
            CHAT,
            -2,
            Err(ProtoError::Framework(FrameworkError::UploadAborted)),
        );

        assert!(cancel.load(Ordering::Relaxed));
        assert!(state.pending_uploads.contains_key(&-2));
        assert_eq!(
            app.conversation.downloads.get(CHAT, -2),
            Some(&tui::download::Outcome::Failed("cancelled".to_owned()))
        );
        assert_eq!(app.ui.status, "cancelled");
    }

    #[test]
    fn a_synthetic_upload_failure_marks_its_media_placeholder_failed() {
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();
        let temp_id = app
            .conversation
            .conversation
            .queue_media_send(MediaKind::Photo, None);
        app.conversation.downloads.start(CHAT, temp_id);
        app.conversation
            .downloads
            .progress(CHAT, temp_id, 4, Some(8));
        let error = missing_upload_error();
        let reason = failure_reason(&error);

        assert!(!state.pending_uploads.contains_key(&temp_id));
        apply_sent(&mut app, &mut state, CHAT, temp_id, Err(error));

        assert_eq!(
            app.conversation.downloads.get(CHAT, temp_id),
            Some(&tui::download::Outcome::Failed(reason))
        );
        assert_eq!(
            app.conversation
                .conversation
                .message(temp_id)
                .map(|message| message.status),
            Some(MessageStatus::Failed)
        );
    }

    #[test]
    fn album_upload_replaces_one_placeholder_and_retains_every_echo() {
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();
        let temp_id = app
            .conversation
            .conversation
            .queue_media_send(MediaKind::Photo, None);
        let source = UploadSource::Files {
            paths: vec!["a.jpg".into(), "b.jpg".into()],
            kind: MediaKind::Photo,
            caption: "Trip".into(),
        };
        store_pending_upload(&mut state, temp_id, source.clone());
        apply_sent(
            &mut app,
            &mut state,
            CHAT,
            temp_id,
            Err(missing_upload_error()),
        );
        assert_eq!(state.pending_uploads[&temp_id].source, source);
        let messages = [1, 2].map(|id| Message {
            status: MessageStatus::Sent,
            is_outgoing: true,
            text: Cow::Borrowed(if id == 1 { "Trip" } else { "" }),
            ..media_message(CHAT, id, Some(MediaKind::Photo))
        });
        apply(
            &mut app,
            &mut state,
            Event::AlbumSent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                messages: messages.to_vec(),
            },
        );
        let view = &app.conversation.conversation;
        assert!(view.message(temp_id).is_none());
        for message in messages {
            let echoed = view.message(message.id).expect("album item");
            assert_eq!(echoed.text, message.text);
            assert_eq!(echoed.media, message.media);
        }
        assert!(state.pending_uploads.is_empty());
    }

    #[test]
    fn album_upload_without_echoes_never_offers_a_duplicate_retry() {
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();
        let temp_id = app
            .conversation
            .conversation
            .queue_media_send(MediaKind::Photo, None);
        app.begin_send(temp_id);
        store_pending_upload(
            &mut state,
            temp_id,
            UploadSource::file("a.jpg".into(), MediaKind::Photo),
        );
        apply(
            &mut app,
            &mut state,
            Event::AlbumSent {
                generation: 0,
                chat_id: CHAT,
                temp_id,
                messages: Vec::new(),
            },
        );
        assert!(app.conversation.conversation.message(temp_id).is_none());
        assert!(state.pending_uploads.is_empty());
    }

    #[test]
    fn confirmed_voice_upload_keeps_bytes_offline_and_clears_on_switch() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = app_for_chat(CHAT);
        let mut state = State::default();
        for code in ":attach --voice".chars().map(KeyCode::Char).chain([
            KeyCode::Enter,
            KeyCode::Char('y'),
            KeyCode::Enter,
        ]) {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        // Substitute a completed capture without touching the microphone.
        assert_eq!(
            app.take_recording_action(),
            Some(Action::StartRecording { chat_id: CHAT })
        );
        assert_eq!(app.take_recording_action(), Some(Action::StopRecording));
        state.recorded = Some((CHAT, vec![1, 2], 3));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        run_recording_actions(&mut app, &mut state).expect("voice queued");
        let Some(Action::RetryUpload {
            chat_id: CHAT,
            temp_id,
        }) = state.held.front()
        else {
            panic!("expected an offline voice upload");
        };
        let pending = &state.pending_uploads[temp_id];
        assert_eq!(
            pending.source,
            UploadSource::Voice {
                bytes: Arc::from([1, 2]),
                duration: 3
            }
        );
        let cancel = pending.cancel.clone();
        state.clear_uploads();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(state.pending_uploads.is_empty());
        assert!(state.held.is_empty());
    }

    #[test]
    fn upload_cancel_dismiss_and_retry_state_use_the_same_path_and_fresh_flag() {
        let mut state = State::default();
        let first = store_pending_upload(
            &mut state,
            -1,
            UploadSource::file(PathBuf::from("picture.png"), MediaKind::Photo),
        );
        cancel_upload(&state, -1);
        cancel_upload(&state, -2);
        assert!(first.load(Ordering::Relaxed));

        let retry = store_pending_upload(
            &mut state,
            -1,
            UploadSource::file(PathBuf::from("picture.png"), MediaKind::Photo),
        );
        let pending = state.pending_uploads.get(&-1).expect("retry is stored");
        assert_eq!(
            pending.source,
            UploadSource::file(PathBuf::from("picture.png"), MediaKind::Photo)
        );
        assert!(!retry.load(Ordering::Relaxed));
        assert!(!Arc::ptr_eq(&first, &retry));

        dismiss_upload(&mut state, -1);
        dismiss_upload(&mut state, -2);
        assert!(!state.pending_uploads.contains_key(&-1));
    }

    #[test]
    fn a_missing_upload_path_returns_a_retry_failure() {
        assert_eq!(
            failure_reason(&missing_upload_error()),
            "could not read attachment <unknown>: the upload path is no longer available; attach the file again"
        );
    }

    /// A thumbnail already on disk is served from the cache: the gate
    /// `cache_embedded_thumbnail` checks before it reads the message answers
    /// `true`, so the read — and the request it makes for the message — is
    /// skipped. A second open of the same message never asks for its preview
    /// again.
    #[test]
    fn a_cached_thumbnail_is_served_before_it_is_read_again() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let cache = Mutex::new(MediaCache::open(dir.path().to_path_buf(), None, None));
        assert!(
            !thumbnail_is_cached(&cache, CHAT, 9),
            "nothing is cached for the message yet"
        );

        MediaCache::store_thumbnail(&cache, CHAT, 9, b"preview").expect("a thumbnail is cached");

        assert!(
            thumbnail_is_cached(&cache, CHAT, 9),
            "a cached thumbnail is served before it is read again"
        );
        assert!(
            !thumbnail_is_cached(&cache, CHAT, 10),
            "and only for the message it belongs to"
        );
    }
}

#[cfg(test)]
mod action_status_tests {
    use super::*;
    use domain::chat::{Chat, ChatKind};

    const CHAT: i64 = 7;

    fn chat(id: i64) -> Chat {
        Chat {
            id,
            title: format!("chat-{id}"),
            kind: ChatKind::Private,
            last_message: None,
            unread_count: 0,
            last_message_id: None,
            last_timestamp: None,
            pinned: false,
            muted: false,
            unread_mark: false,
            presence: None,
            deleted: false,
            read_outbox_max_id: None,
        }
    }

    #[test]
    fn an_archived_answer_moves_the_chat_out_of_the_list() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Archived {
                chat_id: CHAT,
                archived: true,
                result: Ok(()),
            },
        );

        assert!(app.chats().is_empty(), "the chat left the visible list");
        assert_eq!(app.ui.status, "archived chat-7");
    }

    #[test]
    fn a_deleted_conversation_leaves_the_list_and_the_cache() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        let mut state = State::default();
        state.cached.messages.set_chats(&[chat(CHAT)]);

        apply(
            &mut app,
            &mut state,
            Event::ConversationDeleted {
                chat_id: CHAT,
                name: "chat-7".to_owned(),
                both: false,
                result: Ok(()),
            },
        );

        assert!(app.chats().is_empty());
        // The pass that follows takes the screen's list into the cache.
        state.persist_history(app.chats(), Instant::now());
        assert!(state.cached.messages.chats().is_empty());
        assert!(state.cached.dirty, "the next save forgets it on disk");
        assert_eq!(app.ui.status, "deleted chat-7");
    }

    #[test]
    fn a_block_answer_names_the_person() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Blocked {
                peer_id: CHAT,
                name: "chat-7".to_owned(),
                blocked: true,
                result: Ok(()),
            },
        );

        assert_eq!(app.ui.status, "blocked chat-7");
    }

    #[test]
    fn a_report_answer_names_the_person_and_the_reason() {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Reported {
                name: "chat-7".to_owned(),
                reason: domain::report::ReportReason::Spam,
                result: Ok(()),
            },
        );

        assert_eq!(app.ui.status, "reported chat-7 as spam");
    }

    #[test]
    fn a_block_answer_names_a_person_who_has_no_chat() {
        let mut app = App::new();
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::Blocked {
                peer_id: 987_654_321,
                name: "Grace".to_owned(),
                blocked: true,
                result: Ok(()),
            },
        );

        assert_eq!(app.ui.status, "blocked Grace");
    }

    #[test]
    fn a_rename_the_file_cannot_hold_is_said_and_a_saved_one_is_silent() {
        let mut app = App::new();
        let mut state = State::default();

        apply(
            &mut app,
            &mut state,
            Event::LocalNameSaved { result: Ok(()) },
        );
        assert_eq!(app.ui.status, "televim");

        apply(
            &mut app,
            &mut state,
            Event::LocalNameSaved {
                result: Err("disk full".to_owned()),
            },
        );
        assert_eq!(app.ui.status, "rename: could not save — disk full");
    }

    #[test]
    fn a_rename_with_no_history_file_says_so_at_once() {
        use crossterm::event::{KeyCode, KeyEvent};

        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        let mut state = State::default();
        for key in ":rename Ada".chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(key)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));

        run_local_name_actions(&mut app, &mut state);

        assert_eq!(app.ui.status, "rename: could not save — no history file");
    }

    #[tokio::test]
    async fn a_rename_the_write_refuses_comes_back_as_an_event() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"").expect("a plain file");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut state = State {
            tx: Some(tx),
            ..State::default()
        };
        state.set_history_file(HistoryFile::for_test(blocker.join("televim.history.json")));
        assert!(state.cached.messages.set_alias(CHAT, Some("Ada")));
        state.cached.dirty = true;
        state.cached.rename_pending = true;

        // An ordinary pass's write, not the final flush: the loop is still
        // running here, so the failure and the rename come back as events.
        state.persist_history(&[], std::time::Instant::now());
        if let Some(write) = state.cached.write.take() {
            let _ = write.await.expect("the history write ran");
        }

        // The failed write first hands back the pages it took, then reports the
        // rename it could not save.
        let Some(AppEvent::Net(Event::HistoryWriteFailed { pages, .. })) = rx.recv().await else {
            panic!("the refused write reports its pages");
        };
        assert!(pages.is_empty());
        let Some(AppEvent::Net(Event::LocalNameSaved { result })) = rx.recv().await else {
            panic!("the refused write reports the rename");
        };
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn a_refused_action_says_why_and_changes_nothing() {
        let refusal = || {
            Err(ProtoError::Framework(
                telegram_framework::FrameworkError::UnknownPeer(CHAT),
            ))
        };
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT)]);
        let mut state = State::default();
        state.cached.messages.set_chats(&[chat(CHAT)]);
        state.cached.dirty = false;

        for (event, prefix) in [
            (
                Event::Archived {
                    chat_id: CHAT,
                    archived: true,
                    result: refusal(),
                },
                "archive: ",
            ),
            (
                Event::Blocked {
                    peer_id: CHAT,
                    name: "chat-7".to_owned(),
                    blocked: true,
                    result: refusal(),
                },
                "block: ",
            ),
            (
                Event::ConversationDeleted {
                    chat_id: CHAT,
                    name: "chat-7".to_owned(),
                    both: true,
                    result: refusal(),
                },
                "delete chat: ",
            ),
            (
                Event::Reported {
                    name: "chat-7".to_owned(),
                    reason: domain::report::ReportReason::Spam,
                    result: refusal(),
                },
                "report: ",
            ),
        ] {
            apply(&mut app, &mut state, event);

            assert!(app.ui.status.starts_with(prefix), "{}", app.ui.status);
            assert_eq!(app.chats().len(), 1, "{prefix}the chat is still listed");
            assert_eq!(state.cached.messages.chats().len(), 1);
            assert!(!state.cached.dirty, "{prefix}nothing to write");
        }
    }

    #[test]
    fn the_contacts_answer_teaches_an_alias_the_name_a_clear_brings_back() {
        let mut app = App::new();
        let mut state = State::default();
        app.local_names.insert(
            99,
            tui::app::LocalName {
                text: "Countess".to_owned(),
                server: String::new(),
            },
        );

        apply(
            &mut app,
            &mut state,
            Event::Contacts {
                result: Ok(vec![domain::user::UserCandidate {
                    user_id: 99,
                    display_name: "Ada Lovelace".to_owned(),
                    username: None,
                }]),
            },
        );

        assert_eq!(app.local_names[&99].server, "Ada Lovelace");
        assert_eq!(
            app.conversation.contacts.items()[0].display_name,
            "Countess"
        );
    }
}

#[cfg(test)]
mod notification_trigger_tests {
    use std::borrow::Cow;

    use domain::chat::ChatKind;
    use domain::message::MessageStatus;

    use super::*;

    const CHAT: i64 = 7;
    const OTHER: i64 = 8;

    #[derive(Default)]
    struct RecordingNotifier(Mutex<Vec<Notice>>);

    impl Notifier for RecordingNotifier {
        fn notify(&self, notice: Notice) {
            self.0.lock().expect("notifier lock").push(notice);
        }
    }

    fn chat(id: i64) -> Chat {
        Chat {
            read_outbox_max_id: None,
            id,
            title: format!("chat-{id}"),
            kind: ChatKind::Private,
            last_message: None,
            unread_count: 0,
            last_message_id: None,
            last_timestamp: None,
            pinned: false,
            muted: false,
            unread_mark: false,
            presence: None,
            deleted: false,
        }
    }

    fn app() -> App {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT), chat(OTHER)]);
        app
    }

    fn message(chat_id: i64, text: &'static str) -> Message {
        Message {
            id: 1,
            chat_id,
            text: Cow::Borrowed(text),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_secs()
                .try_into()
                .expect("current Unix timestamp fits in i64"),
            status: MessageStatus::Received,
            is_outgoing: false,
            is_service: false,
            reply_to: None,
            media: None,
            media_id: None,
        }
    }

    fn configured_state(notifier: Arc<RecordingNotifier>) -> State {
        State {
            notify: Some(notifier),
            ..State::default()
        }
    }

    fn arrive(app: &mut App, state: &mut State, message: Message) {
        apply(app, state, Event::Update(UpdateEvent::NewMessage(message)));
    }

    fn notices(notifier: &RecordingNotifier) -> Vec<Notice> {
        notifier.0.lock().expect("notifier lock").clone()
    }

    #[test]
    fn a_fresh_arrival_in_a_chat_not_open_sends_one_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(OTHER, "hello\nthere"));

        assert_eq!(
            notices(&notifier),
            vec![Notice {
                chat_id: OTHER,
                title: "chat-8".to_owned(),
                body: "hello".to_owned(),
            }]
        );
    }

    #[test]
    fn an_arrival_in_the_open_chat_sends_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        app.conversation.conversation.window.chat_id = CHAT;
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(CHAT, "hello"));

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn an_arrival_under_a_card_over_the_open_chat_sends_a_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        app.conversation.conversation.window.chat_id = CHAT;
        app.ui.pane = tui::app::Pane::Profile(tui::app::ProfileId::User(CHAT));
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(CHAT, "hello"));

        assert_eq!(notices(&notifier).len(), 1);
    }

    #[test]
    fn muted_visible_and_archived_chats_send_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        app.set_muted(CHAT, true);
        let mut archived = chat(OTHER);
        archived.muted = true;
        app.set_archived_chats(vec![archived]);
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(CHAT, "visible"));
        arrive(&mut app, &mut state, message(OTHER, "archived"));

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn an_outgoing_message_sends_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = configured_state(Arc::clone(&notifier));
        let mut outgoing = message(OTHER, "mine");
        outgoing.is_outgoing = true;

        arrive(&mut app, &mut state, outgoing);

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn a_reported_focused_terminal_sends_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        app.focus.reported = true;
        app.focus.focused = true;
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(OTHER, "hello"));

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn an_unreported_terminal_does_not_suppress_a_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(OTHER, "hello"));

        assert_eq!(notices(&notifier).len(), 1);
    }

    #[test]
    fn a_key_after_a_lost_gain_suppresses_the_next_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        app.focus.reported = true;
        app.focus.focused = false;
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(OTHER, "before"));
        assert_eq!(notices(&notifier).len(), 1, "a blurred terminal notices");

        app.focus.key_proves_focus();

        arrive(&mut app, &mut state, message(OTHER, "after"));
        assert_eq!(notices(&notifier).len(), 1, "the key restores suppression");
    }

    #[test]
    fn notifications_off_sends_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = State::default();

        arrive(&mut app, &mut state, message(OTHER, "hello"));

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn a_message_five_minutes_old_sends_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = configured_state(Arc::clone(&notifier));
        let mut old_message = message(OTHER, "old");
        old_message.timestamp -= 300;

        arrive(&mut app, &mut state, old_message);

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn a_media_message_with_empty_text_uses_its_label() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = configured_state(Arc::clone(&notifier));
        let mut media = message(OTHER, "");
        media.media = Some(MediaKind::Photo);

        arrive(&mut app, &mut state, media);

        assert_eq!(notices(&notifier)[0].body, "[image]");
    }

    #[test]
    fn a_message_without_text_or_media_sends_no_notice() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(OTHER, ""));

        assert!(notices(&notifier).is_empty());
    }

    #[test]
    fn a_local_chat_name_is_used_as_the_notice_title() {
        let notifier = Arc::new(RecordingNotifier::default());
        let mut app = app();
        app.set_local_name(OTHER, Some("Work friend"));
        let mut state = configured_state(Arc::clone(&notifier));

        arrive(&mut app, &mut state, message(OTHER, "hello"));

        assert_eq!(notices(&notifier)[0].title, "Work friend");
    }
}

/// The add-account flow: what a switch leaves behind, and what a cancel puts
/// back.
#[cfg(test)]
mod switch_tests {
    use super::*;

    /// The conversation account A's draft was written in.
    const CHAT: i64 = 7;

    /// Account A's two files, with contents the test can compare byte for byte.
    ///
    /// The history file is real bytes rather than a cache the test could rebuild:
    /// the assertion is about the file, not about what it holds.
    fn account_a(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let config_path = dir.join("televim.toml");
        let drafts = config_path.with_extension("drafts.json");
        let history = config_path.with_extension("history.json");
        DraftFile::new(drafts.clone()).save(
            &[(CHAT, "half a sentence".to_owned())],
            &[(CHAT, 3)],
            Some("+1555"),
            &[],
        );
        fs::write(&history, b"account A's own bytes").expect("the fixture is written");
        (config_path, drafts, history)
    }

    /// A state that was signed in as account A, holding its two files.
    fn holding_account_a(config_path: &Path, drafts: &Path, history: &Path) -> State {
        let cfg = Config::default();
        let mut state = State::default();
        state.set_account(AccountSlot::Legacy, accounts::index_path(config_path));
        state.set_draft_file(DraftFile::new(drafts.to_path_buf()));
        state.set_history_file(HistoryFile::new(
            history.to_path_buf(),
            file_key_provider_for_session(&cfg, cfg.session_path.as_deref()),
        ));
        state.switching = Some(Switch {
            from: AccountSlot::Legacy,
            target: Opening::Fresh,
        });
        state
    }

    fn bytes_of(drafts: &Path, history: &Path) -> (Vec<u8>, Vec<u8>) {
        (
            fs::read(drafts).expect("the drafts file reads"),
            fs::read(history).expect("the history file reads"),
        )
    }

    /// The regression that matters: the signed-out `Ready` a switch brings up
    /// must not take the account it left with it.
    #[test]
    fn a_signed_out_ready_while_switching_deletes_none_of_the_account_it_left() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (config_path, drafts, history) = account_a(dir.path());
        let before = bytes_of(&drafts, &history);
        let mut state = holding_account_a(&config_path, &drafts, &history);
        let mut app = App::new();

        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            bytes_of(&drafts, &history),
            before,
            "both of account A's files were left exactly as they were"
        );
        assert!(state.is_switching(), "and the switch is still waiting");
        assert!(
            app.signin().is_some(),
            "the phone prompt is what the reader sees"
        );
    }

    /// Cancelling is a return, not a recovery: the first account's files are
    /// untouched, its paths are back, and a bring-up is asked for.
    #[tokio::test]
    async fn cancelling_a_switch_restores_the_first_account_and_touches_no_file() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let (config_path, drafts, history) = account_a(dir.path());
        let before = bytes_of(&drafts, &history);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut state = State::new(Config::default(), config_path.clone(), tx.clone());
        state.set_account(AccountSlot::Legacy, accounts::index_path(&config_path));
        state.set_draft_file(DraftFile::new(drafts.clone()));
        state.set_history_file(HistoryFile::new(
            history.clone(),
            file_key_provider_for_session(&Config::default(), None),
        ));
        let mut app = App::new();

        // The reader asks for a second account, then gives up at the code step
        // — which is where `Esc` queues the cancel. The sign-in surface is the
        // one the switch's own `Ready { Err }` opens.
        app.session.credentials_configured = true;
        state.detach_account(&mut app, Opening::Fresh);
        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );
        app.login_advanced(
            domain::session::SessionState::AwaitingCode {
                phone: "+1555".to_owned(),
            },
            None,
        );
        for character in "42424".chars() {
            app.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(character),
                crossterm::event::KeyModifiers::NONE,
            ));
        }
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ));

        drive(&mut app, &mut state, &tx);

        assert_eq!(
            bytes_of(&drafts, &history),
            before,
            "account A's files were never opened for writing, moved or removed"
        );
        assert!(!state.is_switching(), "the switch is over");
        assert_eq!(state.slot(), AccountSlot::Legacy, "and points at account A");
        assert!(
            state.draft_file().is_some(),
            "its drafts file is the one the loop syncs again"
        );
        assert!(
            state.history_file.is_some(),
            "and its history cache is open again"
        );
        assert!(
            matches!(state.session_store, Some(tui::SessionStore::Keyring)),
            "the panel names the store account A is in"
        );

        // A bring-up was asked for: with no credentials configured it says so
        // instead of building a client, which is the task running.
        tokio::task::yield_now().await;
        let mut bring_ups = 0;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, AppEvent::Net(Event::NoCredentials)) {
                bring_ups += 1;
            }
        }
        assert_eq!(
            bring_ups, 2,
            "one for the switch, one for the return: a cancel is a bring-up"
        );
    }

    fn chat(id: i64) -> Chat {
        Chat {
            read_outbox_max_id: None,
            id,
            title: format!("chat-{id}"),
            kind: domain::chat::ChatKind::Private,
            last_message: None,
            unread_count: 0,
            last_message_id: None,
            last_timestamp: None,
            pinned: false,
            muted: false,
            unread_mark: false,
            presence: None,
            deleted: false,
        }
    }

    /// The other account: who the switch signs in to.
    fn other_account() -> domain::account::Account {
        domain::account::Account {
            user_id: 2,
            ..domain::account::Account::default()
        }
    }

    /// The reader's place is the peer id, not the row: the new account's list
    /// orders the same chat differently, and the conversation reopens empty
    /// because only the new account's newest page may fill it.
    #[test]
    fn a_switch_keeps_the_open_conversation_by_id_not_by_row() {
        let mut app = App::new();
        app.set_chats(vec![chat(10), chat(20), chat(30)]);
        assert!(app.select_chat_by_id(20), "the fixture opens chat 20");
        let mut state = State::default();

        state.detach_account(&mut app, Opening::Fresh);
        // The order `apply_ready` runs in: the arrival is adopted, ending the
        // switch, and the screen call lands the place after it.
        assert!(
            adopt_arrival(&mut app, &mut state, &other_account()),
            "this is the switch arriving"
        );
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(20), chat(50)],
            Ok(other_account()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.list.selected_chat, 1,
            "the highlight followed the id to its row in the new list"
        );
        assert_eq!(
            app.conversation.conversation.window.chat_id, 20,
            "and the conversation is the one that was open"
        );
        assert!(
            app.conversation.conversation.window.is_empty(),
            "with none of the first account's messages: the newest page has not answered"
        );
    }

    /// An account that does not hold the chat is stated, not faked: nothing is
    /// open, the top row is highlighted, and one line says why.
    #[test]
    fn a_switch_to_an_account_without_that_chat_opens_nothing_and_says_so() {
        let mut app = App::new();
        app.set_chats(vec![chat(10), chat(20), chat(30)]);
        assert!(app.select_chat_by_id(20), "the fixture opens chat 20");
        let mut state = State::default();

        state.detach_account(&mut app, Opening::Fresh);
        // The order `apply_ready` runs in: the arrival is adopted, ending the
        // switch, and the screen call lands the place after it.
        assert!(
            adopt_arrival(&mut app, &mut state, &other_account()),
            "this is the switch arriving"
        );
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(50)],
            Ok(other_account()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.list.selected_chat, 0,
            "the highlight is on the first row"
        );
        assert_eq!(
            app.conversation.conversation.window.chat_id, 0,
            "and no conversation is open"
        );
        assert!(
            app.conversation.conversation.window.is_empty(),
            "nothing of the first account's survived"
        );
        assert_eq!(
            app.ui.status, "that account has no chat with this person",
            "the reader is told where they landed"
        );
    }

    /// A reader who had scrolled away from the end cannot be put back where they
    /// were — message ids are per-account — so they land at the newest message
    /// and the line says that, without a number or a position claim.
    #[test]
    fn a_reader_who_had_scrolled_away_lands_at_the_newest_message() {
        let mut app = App::new();
        app.set_chats(vec![chat(10), chat(20), chat(30)]);
        assert!(app.select_chat_by_id(20), "the fixture opens chat 20");
        app.conversation.conversation.unfollow();
        let mut state = State::default();

        state.detach_account(&mut app, Opening::Fresh);
        // The order `apply_ready` runs in: the arrival is adopted, ending the
        // switch, and the screen call lands the place after it.
        assert!(
            adopt_arrival(&mut app, &mut state, &other_account()),
            "this is the switch arriving"
        );
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(20), chat(50)],
            Ok(other_account()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id, 20,
            "the same conversation is open"
        );
        assert_eq!(app.ui.status, "newest", "and the line says where they are");
    }

    /// The place is spent by the first `Ready`: a later one lands the way any
    /// list without a place does, on its first row.
    #[test]
    fn the_carried_place_is_spent_by_the_first_ready() {
        let mut app = App::new();
        app.set_chats(vec![chat(10), chat(20), chat(30)]);
        assert!(app.select_chat_by_id(20), "the fixture opens chat 20");
        let mut state = State::default();

        state.detach_account(&mut app, Opening::Fresh);
        // The order `apply_ready` runs in: the arrival is adopted, ending the
        // switch, and the screen call lands the place after it.
        assert!(
            adopt_arrival(&mut app, &mut state, &other_account()),
            "this is the switch arriving"
        );
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(20), chat(50)],
            Ok(other_account()),
            tui::SessionStore::Keyring,
        );
        // The account loses its list, so the second `Ready` finds nothing open:
        // the place it was given has been spent.
        app.set_chats(Vec::new());
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(20), chat(50)],
            Ok(other_account()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.list.selected_chat, 0,
            "the second landing is the top row"
        );
        assert_eq!(
            app.conversation.conversation.window.chat_id, 30,
            "and the first row's chat, not the chat the switch carried"
        );
        assert!(
            state.carried_place.is_none(),
            "nothing was left to re-apply"
        );
    }

    /// A switch whose target store holds no session keeps the reader's place:
    /// the `Err` `Ready` opens the sign-in surface, and the cancel's return
    /// lands the conversation they left rather than the newest one.
    #[test]
    fn a_failed_switch_keeps_the_place_for_the_cancel() {
        let mut app = App::new();
        app.set_chats(vec![chat(10), chat(20), chat(30)]);
        assert!(app.select_chat_by_id(20), "the fixture opens chat 20");
        let mut state = State::default();

        state.detach_account(&mut app, Opening::Slot(AccountSlot::Id(7)));
        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::Keyring,
        );
        assert!(state.is_switching(), "the switch waits on the sign-in");
        assert!(
            state.carried_place.is_some(),
            "the place is kept for the return"
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        state.held.push_back(Action::LoginCancelled);
        drive(&mut app, &mut state, &tx);
        assert!(!state.is_switching(), "the switch is over");

        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(20), chat(50)],
            Ok(other_account()),
            tui::SessionStore::Keyring,
        );

        assert_eq!(
            app.conversation.conversation.window.chat_id, 20,
            "the reader is back in the conversation they left, not the top row"
        );
    }

    /// Writes the index with two known accounts: the first in the legacy slot
    /// and the other added later, with the first active.
    fn two_account_index(path: &Path) {
        let index = accounts::AccountsIndex {
            version: 1,
            active: Some(42),
            accounts: vec![
                accounts::KnownAccount {
                    id: 42,
                    phone: Some("+1555".to_owned()),
                    slot: AccountSlot::Legacy,
                    last_used: 100,
                },
                accounts::KnownAccount {
                    id: 7,
                    phone: Some("+1777".to_owned()),
                    slot: AccountSlot::Id(7),
                    last_used: 200,
                },
            ],
        };
        fs::write(
            path,
            serde_json::to_vec(&index).expect("the index serialises"),
        )
        .expect("the index fixture is written");
    }

    /// Account A's bytes, as a signed-in launch leaves them, and the configured
    /// file each of the two slots' sessions goes in.
    fn two_slots(dir: &Path, config_path: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let drafts = config_path.with_extension("drafts.json");
        let history = config_path.with_extension("history.json");
        let session = dir.join("televim.session");
        DraftFile::new(drafts.clone()).save(
            &[(CHAT, "half a sentence".to_owned())],
            &[(CHAT, 3)],
            Some("+1555"),
            &[],
        );
        fs::write(&history, b"account A's own bytes").expect("the fixture is written");
        fs::write(&session, b"account A's session").expect("the fixture is written");
        let media = config_path.with_extension("media");
        fs::create_dir_all(&media).expect("the media directory is created");
        fs::write(media.join("a-file"), b"account A's media").expect("the fixture is written");
        (drafts, history, session, media)
    }

    /// The picker's whole point: `d` on a listed account moves this run onto
    /// that account's slot, keeps the reader's place, and changes nothing of the
    /// account it left.
    #[tokio::test]
    async fn switching_to_a_listed_account_lands_it_and_leaves_the_first_untouched() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let config_path = dir.path().join("televim.toml");
        let index = accounts::index_path(&config_path);
        two_account_index(&index);
        let cfg = Config {
            session_path: Some(dir.path().join("televim.session")),
            ..Config::default()
        };
        let (a_drafts, a_history, a_session, a_media) = two_slots(dir.path(), &config_path);
        let a_bytes = (
            fs::read(&a_drafts).expect("the drafts file reads"),
            fs::read(&a_history).expect("the history file reads"),
            fs::read(&a_session).expect("the session file reads"),
            fs::read(a_media.join("a-file")).expect("the media file reads"),
        );
        let b_session = dir.path().join("televim.7.session");
        fs::write(&b_session, b"account B's session").expect("the fixture is written");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut state = State::new(cfg.clone(), config_path.clone(), tx.clone());
        state.set_account(AccountSlot::Legacy, index.clone());
        state.set_draft_file(DraftFile::new(a_drafts.clone()));
        state.set_history_file(HistoryFile::new(
            a_history.clone(),
            file_key_provider_for_session(&cfg, cfg.session_path.as_deref()),
        ));
        let mut app = App::new();
        app.set_chats(vec![chat(10), chat(20), chat(30)]);
        assert!(app.select_chat_by_id(20), "the fixture opens chat 20");

        // The reader presses `d` on the other account's row.
        state.held.push_back(Action::SwitchAccount { id: 7 });
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            (
                fs::read(&a_drafts).expect("the drafts file reads"),
                fs::read(&a_history).expect("the history file reads"),
                fs::read(&a_session).expect("the session file reads"),
                fs::read(a_media.join("a-file")).expect("the media file reads"),
            ),
            a_bytes,
            "the account that was left kept every byte"
        );

        // Its `Ready`: the account that came back names the index's slot, not
        // the id the row asked for.
        let account = domain::account::Account {
            user_id: 7,
            ..domain::account::Account::default()
        };
        assert!(
            adopt_arrival(&mut app, &mut state, &account),
            "this is the switch arriving"
        );
        apply_ready_to_screen(
            &mut app,
            &mut state,
            vec![chat(30), chat(20), chat(50)],
            Ok(account),
            tui::SessionStore::EncryptedFile(b_session),
        );

        assert_eq!(state.slot(), AccountSlot::Id(7), "the store is account B's");
        assert_eq!(
            app.list.selected_chat, 1,
            "the highlight followed the carried peer id into B's order"
        );
        assert_eq!(
            app.conversation.conversation.window.chat_id, 20,
            "and the same conversation is open under B"
        );

        let stored = accounts::AccountsIndex::load(&index).expect("the index reads");
        assert_eq!(
            stored.active,
            Some(7),
            "the index moved to the account used"
        );
        let b = stored
            .accounts
            .iter()
            .find(|known| known.id == 7)
            .expect("account B is still known");
        assert!(
            b.last_used >= 200,
            "the switch is newer than B's own last use"
        );
        let a = stored
            .accounts
            .iter()
            .find(|known| known.id == 42)
            .expect("account A is still known");
        assert_eq!(a.last_used, 100, "and the account left is untouched");

        assert!(
            app.known_accounts
                .iter()
                .any(|known| known.id == 7 && known.active),
            "the picker marks the account now signed in"
        );
        assert!(
            app.known_accounts
                .iter()
                .any(|known| known.id == 42 && !known.active),
            "and no longer marks the one left"
        );
    }

    /// A stored session that loads nothing lands on that account's sign-in
    /// surface, and `Esc` is still the way back: the previous account's files are
    /// never opened for writing.
    #[tokio::test]
    async fn a_switch_to_a_slot_with_no_session_signs_in_and_esc_returns() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let config_path = dir.path().join("televim.toml");
        let index = accounts::index_path(&config_path);
        two_account_index(&index);
        let cfg = Config {
            session_path: Some(dir.path().join("televim.session")),
            ..Config::default()
        };
        let (a_drafts, a_history, a_session, a_media) = two_slots(dir.path(), &config_path);
        let a_bytes = (
            fs::read(&a_drafts).expect("the drafts file reads"),
            fs::read(&a_history).expect("the history file reads"),
            fs::read(&a_session).expect("the session file reads"),
            fs::read(a_media.join("a-file")).expect("the media file reads"),
        );
        let b_session = dir.path().join("televim.7.session");

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut state = State::new(cfg.clone(), config_path.clone(), tx.clone());
        state.set_account(AccountSlot::Legacy, index.clone());
        state.set_draft_file(DraftFile::new(a_drafts.clone()));
        state.set_history_file(HistoryFile::new(
            a_history.clone(),
            file_key_provider_for_session(&cfg, cfg.session_path.as_deref()),
        ));
        let mut app = App::new();

        state.held.push_back(Action::SwitchAccount { id: 7 });
        drive(&mut app, &mut state, &tx);

        // B's store held no session: the bring-up's `Ready` says exactly that.
        apply_ready_to_screen(
            &mut app,
            &mut state,
            Vec::new(),
            Err(String::new()),
            tui::SessionStore::EncryptedFile(b_session),
        );
        assert!(state.is_switching(), "the switch waits on the sign-in");
        assert!(
            app.signin().is_some(),
            "the phone prompt is the account's own sign-in"
        );
        assert!(
            !dir.path().join("televim.7.session").exists(),
            "nothing was written for the account that is not signed in"
        );

        // `Esc` at the phone step.
        state.held.push_back(Action::LoginCancelled);
        drive(&mut app, &mut state, &tx);

        assert!(!state.is_switching(), "the switch is over");
        assert_eq!(state.slot(), AccountSlot::Legacy, "back on account A");
        assert!(
            state.draft_file().is_some() && state.history_file.is_some(),
            "A's files are open again for the loop"
        );
        assert_eq!(
            (
                fs::read(&a_drafts).expect("the drafts file reads"),
                fs::read(&a_history).expect("the history file reads"),
                fs::read(&a_session).expect("the session file reads"),
                fs::read(a_media.join("a-file")).expect("the media file reads"),
            ),
            a_bytes,
            "and none of them changed on the way there and back"
        );
    }

    /// An id no index entry holds is refused rather than guessed at: no detach,
    /// no bring-up, no file touched, and one line saying so.
    #[tokio::test]
    async fn switching_to_an_id_the_index_does_not_hold_is_refused() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let config_path = dir.path().join("televim.toml");
        let index = accounts::index_path(&config_path);
        let index_fixture = accounts::AccountsIndex {
            version: 1,
            active: Some(42),
            accounts: vec![accounts::KnownAccount {
                id: 42,
                phone: Some("+1555".to_owned()),
                slot: AccountSlot::Legacy,
                last_used: 100,
            }],
        };
        fs::write(
            &index,
            serde_json::to_vec(&index_fixture).expect("the index serialises"),
        )
        .expect("the index fixture is written");
        let index_before = fs::read(&index).expect("the index reads");
        let cfg = Config {
            session_path: Some(dir.path().join("televim.session")),
            ..Config::default()
        };
        let (a_drafts, a_history, a_session, _media) = two_slots(dir.path(), &config_path);
        let a_bytes = (
            fs::read(&a_drafts).expect("the drafts file reads"),
            fs::read(&a_history).expect("the history file reads"),
            fs::read(&a_session).expect("the session file reads"),
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut state = State::new(cfg.clone(), config_path.clone(), tx.clone());
        state.set_account(AccountSlot::Legacy, index.clone());
        state.set_draft_file(DraftFile::new(a_drafts.clone()));
        state.set_history_file(HistoryFile::new(
            a_history.clone(),
            file_key_provider_for_session(&cfg, cfg.session_path.as_deref()),
        ));
        // A settled launch: the bring-up in flight is over.
        state.bringing_up = false;
        let mut app = App::new();

        state.held.push_back(Action::SwitchAccount { id: 99 });
        drive(&mut app, &mut state, &tx);

        assert_eq!(
            app.ui.status, "that account has no stored session on this machine",
            "the reader is told why nothing happened"
        );
        assert!(!state.is_switching(), "no switch was begun");
        assert_eq!(state.slot(), AccountSlot::Legacy, "still on account A");
        assert!(!state.bringing_up, "and no bring-up was asked for");
        assert_eq!(
            (
                fs::read(&a_drafts).expect("the drafts file reads"),
                fs::read(&a_history).expect("the history file reads"),
                fs::read(&a_session).expect("the session file reads"),
            ),
            a_bytes,
            "nothing of account A was opened or changed"
        );
        assert_eq!(
            fs::read(&index).expect("the index reads"),
            index_before,
            "and the index was not rewritten"
        );
    }

    /// The launch pushes the picker before any `Ready` names an account, so the
    /// card can draw a switch on the first frame the sign-in surface does.
    #[test]
    fn the_launch_pushes_the_picker_from_the_index_it_read() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let config_path = dir.path().join("televim.toml");
        let index_path = accounts::index_path(&config_path);
        two_account_index(&index_path);
        let index = accounts::AccountsIndex::load(&index_path).expect("the index reads");
        let mut app = App::new();

        push_known_accounts(&mut app, Some(&index));

        assert_eq!(
            app.known_accounts,
            vec![
                tui::KnownAccount {
                    id: 42,
                    label: "+1555".to_owned(),
                    active: true,
                },
                tui::KnownAccount {
                    id: 7,
                    label: "+1777".to_owned(),
                    active: false,
                },
            ],
            "one row per known account, the active one marked"
        );
    }
}

/// `migrate_slot` against an in-memory keychain, so the real keychain read runs
/// without the OS prompting. The keychain is process-wide, so the tests share a
/// lock and each starts from an empty one.
#[cfg(test)]
mod migrate_slot_tests {
    use std::any::Any;
    use std::collections::BTreeMap;
    use std::sync::{Mutex, MutexGuard, Once};

    use telegram_framework::sealed::KeyFileProvider;
    use telegram_framework::{KeyringStore, SessionData};

    use super::*;

    type Key = (String, String);

    /// Every secret the test keychain holds, by service and user.
    static ENTRIES: Mutex<BTreeMap<Key, Vec<u8>>> = Mutex::new(BTreeMap::new());
    static LOCK: Mutex<()> = Mutex::new(());
    static INSTALL: Once = Once::new();

    /// One entry in the test keychain.
    struct Entry(Key);

    impl keyring::credential::CredentialApi for Entry {
        fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
            ENTRIES
                .lock()
                .expect("test keychain lock")
                .insert(self.0.clone(), secret.to_vec());
            Ok(())
        }

        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            ENTRIES
                .lock()
                .expect("test keychain lock")
                .get(&self.0)
                .cloned()
                .ok_or(keyring::Error::NoEntry)
        }

        fn delete_credential(&self) -> keyring::Result<()> {
            ENTRIES
                .lock()
                .expect("test keychain lock")
                .remove(&self.0)
                .map(drop)
                .ok_or(keyring::Error::NoEntry)
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Builds entries that all share [`ENTRIES`].
    struct Keychain;

    impl keyring::credential::CredentialBuilderApi for Keychain {
        fn build(
            &self,
            _target: Option<&str>,
            service: &str,
            user: &str,
        ) -> keyring::Result<Box<keyring::Credential>> {
            Ok(Box::new(Entry((service.to_owned(), user.to_owned()))))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    /// Takes the lock, installs the test keychain once, and empties it.
    fn keychain() -> MutexGuard<'static, ()> {
        let guard = LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        INSTALL.call_once(|| keyring::set_default_credential_builder(Box::new(Keychain)));
        ENTRIES.lock().expect("test keychain lock").clear();
        guard
    }

    /// A configuration whose session is a file under `dir`, sealed with a key
    /// file rather than the keychain, so the only keychain touch is the legacy read.
    fn file_session(dir: &Path) -> Config {
        Config {
            session_path: Some(dir.join("session")),
            session_key_file: Some(dir.join("session.key")),
            ..Config::default()
        }
    }

    /// Puts a session in the keychain the way an older build left it.
    fn legacy_session() {
        KeyringStore::new("televim", accounts::session_name(AccountSlot::Legacy))
            .save(&SessionData::default())
            .expect("the test keychain takes the legacy session");
    }

    /// Runs the migration to completion on a runtime of its own. Synchronous, so
    /// the keychain guard is never held across an await point.
    fn migrate(cfg: &Config, config_path: &Path) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(migrate_slot(cfg, config_path, AccountSlot::Legacy))
            .expect("migration runs");
    }

    #[test]
    fn a_legacy_keychain_session_moves_into_the_slot_file_and_clears_the_keychain() {
        let _guard = keychain();
        let dir = tempfile::tempdir().expect("scratch directory");
        let cfg = file_session(dir.path());
        legacy_session();

        migrate(&cfg, &dir.path().join("televim.toml"));

        let file = FileStore::with_key_provider(
            dir.path().join("session"),
            Arc::new(KeyFileProvider::new(dir.path().join("session.key"))),
        );
        assert_eq!(
            file.load().expect("the slot file opens"),
            Some(SessionData::default()),
            "the keychain session is now in the slot's file"
        );
        assert_eq!(
            KeyringStore::new("televim", accounts::session_name(AccountSlot::Legacy))
                .load()
                .expect("the test keychain answers"),
            None,
            "and the keychain copy is cleared once the file holds it"
        );
    }

    #[test]
    fn a_slot_whose_session_file_exists_makes_no_keychain_move() {
        let _guard = keychain();
        let dir = tempfile::tempdir().expect("scratch directory");
        let cfg = file_session(dir.path());
        std::fs::write(dir.path().join("session"), b"already here").expect("slot file");
        legacy_session();

        migrate(&cfg, &dir.path().join("televim.toml"));

        assert!(
            KeyringStore::new("televim", accounts::session_name(AccountSlot::Legacy))
                .load()
                .expect("the test keychain answers")
                .is_some(),
            "a slot that already has its file leaves the keychain alone"
        );
        assert_eq!(
            std::fs::read(dir.path().join("session")).expect("slot file"),
            b"already here",
            "and the file is not overwritten"
        );
    }
}

/// The pinned list's answer, applied where the overlay is.
///
/// Its own module because it needs a conversation open and a list begun, and the
/// modules above are about operations rather than about one overlay's fetch.
#[cfg(test)]
mod pinned_list_tests {
    use std::borrow::Cow;

    use domain::chat::ChatKind;
    use domain::message::MessageStatus;

    use super::*;

    const CHAT: i64 = 7;
    const OTHER: i64 = 8;

    fn chat(id: i64) -> Chat {
        Chat {
            id,
            title: format!("chat-{id}"),
            kind: ChatKind::Private,
            last_message: None,
            unread_count: 0,
            last_message_id: None,
            last_timestamp: None,
            pinned: false,
            muted: false,
            unread_mark: false,
            presence: None,
            deleted: false,
            read_outbox_max_id: None,
        }
    }

    fn message(id: i64, chat_id: i64) -> Message {
        Message {
            id,
            chat_id,
            text: Cow::Borrowed("a pin"),
            timestamp: 1_730_000_000 + id,
            status: MessageStatus::Received,
            is_outgoing: false,
            is_service: false,
            reply_to: None,
            media: None,
            media_id: None,
        }
    }

    /// The application with `CHAT` open and its pinned list up, as `:pinned`
    /// leaves them while the fetch is on its way.
    fn listing() -> (App, State) {
        let mut app = App::new();
        app.set_chats(vec![chat(CHAT), chat(OTHER)]);
        assert!(app.select_chat_by_id(CHAT));
        assert!(app.apply_latest(vec![message(1, CHAT)]));
        app.conversation.pinned.begin(CHAT);

        (app, State::default())
    }

    fn answer(chat_id: i64, messages: Vec<Message>) -> Event {
        Event::PinnedList {
            chat_id,
            result: Ok(messages),
        }
    }

    #[test]
    fn the_answer_fills_the_list_and_marks_what_it_names() {
        let (mut app, mut state) = listing();

        apply(&mut app, &mut state, answer(CHAT, vec![message(9, CHAT)]));

        assert!(!app.conversation.pinned.is_fetching(), "the fetch landed");
        assert!(
            app.conversation.pinned.fetched(9).is_some(),
            "the message is there for a row the window does not hold"
        );
        assert!(
            app.conversation.conversation.is_pinned(9),
            "and the marker follows: the answer is the pinned set as well as the rows"
        );
        assert_eq!(app.ui.status, "televim", "a fetch that landed says nothing");
    }

    /// A pin whose message is older than the window is a row, and the fetch is
    /// what makes it one: the id alone would have no text to draw.
    #[test]
    fn a_pin_the_window_never_held_still_has_a_row() {
        let (mut app, mut state) = listing();

        apply(
            &mut app,
            &mut state,
            answer(CHAT, vec![message(1, CHAT), message(900, CHAT)]),
        );

        assert!(
            app.conversation.conversation.is_pinned(900),
            "the id is known as pinned"
        );
        assert_eq!(
            app.conversation.pinned.fetched(900).map(|m| m.id),
            Some(900)
        );
    }

    /// An answer about a chat that is not the one the list was opened in is
    /// dropped: the rows would otherwise be drawn under another chat's title.
    #[test]
    fn another_chats_answer_is_refused() {
        let (mut app, mut state) = listing();

        apply(&mut app, &mut state, answer(OTHER, vec![message(9, OTHER)]));

        assert!(app.conversation.pinned.is_fetching(), "still waiting");
        assert!(app.conversation.pinned.fetched(9).is_none());
        assert!(!app.conversation.conversation.is_pinned(9));
    }

    /// A list the reader has closed wants nothing, even if the chat is the same.
    #[test]
    fn an_answer_for_a_closed_list_is_refused() {
        let (mut app, mut state) = listing();
        app.conversation.pinned.close();

        apply(&mut app, &mut state, answer(CHAT, vec![message(9, CHAT)]));

        assert!(app.conversation.pinned.fetched(9).is_none());
        assert!(!app.conversation.conversation.is_pinned(9));
    }

    /// A failure is said once, leaves the rows the reader had, and is not
    /// retried.
    #[test]
    fn a_refused_fetch_says_why_and_keeps_the_rows() {
        let (mut app, mut state) = listing();
        apply(&mut app, &mut state, answer(CHAT, vec![message(9, CHAT)]));

        app.conversation.pinned.begin(CHAT);
        apply(
            &mut app,
            &mut state,
            Event::PinnedList {
                chat_id: CHAT,
                result: Err(ProtoError::Framework(
                    telegram_framework::FrameworkError::UnknownPeer(CHAT),
                )),
            },
        );

        assert!(
            app.ui.status.starts_with("pinned: "),
            "the refusal is named: {:?}",
            app.ui.status
        );
        assert!(
            app.conversation.pinned.fetched(9).is_some(),
            "and the rows the reader already had are not taken away"
        );
        assert!(!app.conversation.pinned.is_fetching());
    }

    /// A refusal for a list that is not on show says nothing: it is about another
    /// screen, and a flash would be read as an answer about this one.
    #[test]
    fn a_refusal_for_another_chat_says_nothing() {
        let (mut app, mut state) = listing();

        apply(
            &mut app,
            &mut state,
            Event::PinnedList {
                chat_id: OTHER,
                result: Err(ProtoError::Framework(
                    telegram_framework::FrameworkError::UnknownPeer(CHAT),
                )),
            },
        );

        assert_eq!(app.ui.status, "televim");
        assert!(app.conversation.pinned.is_fetching());
    }
}
