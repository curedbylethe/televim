# Architecture

`televim`'s crate layout, the rule that holds it together, and the per-crate
design. The rules themselves are in [`../AGENTS.md`](../AGENTS.md).

## Workspace Layout

```
televim/
├── Cargo.toml                  # Workspace root, [workspace.dependencies]
├── Cargo.lock                  # Tracked: a binary's lockfile is its reproducibility
├── rust-toolchain.toml         # Pin the toolchain (1.98.1)
├── rustfmt.toml                # Formatting rules
├── clippy.toml                 # Linting rules
├── Makefile                    # fmt / lint / boundary / test / ci / build-release
├── AGENTS.md                   # The hard constraints, and pointers to everything else
├── README.md                   # Getting started: install, first run, controls
├── docs/                       # Product definition and project reasoning:
│                               #   decisions, testing, memory, known gaps
│   └── product.md              # Goals, acceptance criteria, shipped features
├── .cargo/
│   └── config.toml             # Aliases (`cargo t`, `l`, `f`); no build flags set
├── .github/
│   └── workflows/
│       ├── ci.yml              # Hosted: lint on every push/PR
│       │                       #   release build + memory when code changes, on
│       │                       #   main, nightly, or a PR labelled `memory`
│       ├── pages.yml           # Static browser demo deploy on main/manual dispatch
│       └── desktop.yml         # Self-hosted: keyring round trip, real datacenter
│
└── crates/
    ├── telegram-framework/     # OUR wrapper over grammers
    │   ├── src/                # lib, error, session, client, auth, raw, dialogs,
    │   │                       #   account, history, messages, search, users,
    │   │                       #   updates, testing
    │   └── tests/auth_integration.rs
    ├── proto/                  # Thin adapter: telegram-framework -> domain types
    │   ├── src/                # lib, error, client, account, auth, types, stream,
    │   │                       #   history, messages, search, users
    │   └── Cargo.toml
    ├── domain/                 # Pure business logic (no async, no UI)
    │   └── src/                # lib, account, chat, message, history, search,
    │                           #   session, updates, user, vim
    ├── tui/                    # ratatui widgets & input handling
    │   └── src/                # lib, app, bidi, card, date, emoji, event,
    │                           #   grapheme, jumplist, line, rows, state,
    │                           #   text_row, theme, widgets, wrap
    ├── demo-support/           # Fictional, deterministic offline demo fixtures
    ├── app/                    # Composition root & CLI binary
│   ├── src/                # main, accounts, config, profile, draft_store,
    │   │                       #   outbox_store, history_store, media_cache, net, notify, runtime
    │   └── tests/              # proto_integration.rs, tui_e2e.rs
    └── web-demo/               # Detached browser workspace; own Cargo.lock
        ├── src/                # Ratzilla backend, browser bridge, offline driver
        └── e2e/                # Locked Playwright shell tests
```

There is no workspace-level `tests/` or `benches/`. Integration tests live in the
crate that owns the seam they exercise: `app`'s because it is the only crate that
can hold a framework `Client` and a `ProtoClient` at once, `telegram-framework`'s
for the login flow. `app/tests/tui_e2e.rs` runs the binary in a pty through
`termlens` and asserts on the screen; its nine tests run in the normal gate. The
three cases only the network can produce — an arrival moving a pinned view, an
arrival leaving a scrolled-back view alone, and a fetch in flight at its edge —
are replayed through a debug-only scenario file, so the gate covers them and a
release-profile test run skips them with a reason. Benchmarks follow the same rule:
the micro-benches on pure functions live beside the code they measure, in
`crates/domain/benches` (`history_window`, `search`, `vim`) and
`crates/tui/benches` (`wrap_rows`). `domain` owns the window, search and motion
logic and `tui` owns the wrap and row layout, so each bench sits in the crate that
owns its subject and needs nothing from a crate above it. The suite is a
dependency-rule-clean home for them, not a new layer. There is still no
workspace-level `benches/`.

**Dependency rule (strict):** `domain` knows nothing of `telegram-framework` or
`tui`; `app` orchestrates them. `tui` depends on `domain` but **not** on `proto`
or `telegram-framework`. Only `telegram-framework` may reference `grammers`
types. `make boundary` checks the root workspace, including `demo-support`;
`make wasm-boundary` checks detached `web-demo` for protocol crates.
The browser shell is a separate `televim-web-demo` OpenDesign artifact; the
terminal design system and `make design-check` remain scoped to `televim-app`.

Per-crate dependencies, which are narrower than the crate diagrams below suggest
in one direction and wider in another:

| Crate | Depends on |
| :---- | :--------- |
| `domain` | `thiserror` |
| `tui` | `domain`, `ratatui`, `crossterm`, `vim-line`, `unicode-width`, `unicode-segmentation`, `unicode-bidi`, `emojis`, `image-webp`, `tracing` |
| `demo-support` | `domain`, `tui` |
| `web-demo` (detached) | `domain`, `tui`, `demo-support`, Ratzilla and browser bindings; no `app`, `proto`, or `telegram-framework` |
| `telegram-framework` | `thiserror`, `tracing`, `tokio`, `serde`, `serde_json`, `keyring`, `aes-gcm-siv`, `argon2`, `getrandom`, `zeroize`, and behind `live` the `grammers-*` crates. The four after `keyring` are `sealed`'s, and they are always compiled. |
| `proto` | `domain`, `telegram-framework`, `thiserror`, `tracing` |
| `app` | `proto`, `telegram-framework`, `domain`, `tui`, `tokio`, `anyhow`, `clap`, `config`, `dotenvy`, `serde`, `serde_json`, `tracing`, `tracing-subscriber`, `crossterm`, `ratatui`, `base64`, `time`, `thiserror`, and for voice playback `ogg`, `opus-rs`, `rodio` |

`tui` uses `ratatui` with default features disabled. `crossterm` is a native-only
target dependency; `tui::key` is the backend-neutral key event type shared with
the browser. `web-time` supplies `Instant` and `Duration` to `domain` and `tui`
on WASM, while native targets use the standard library.

`demo-support` owns the offline simulator and fictional world. It maps every
`tui::Action` to effects or an explicit status, mutates only in-memory fixtures,
and advances scheduled updates only when its driver advances simulated time.

`web-demo` lives under `crates/` but owns a separate Cargo workspace and
lockfile, so native `make ci` and its `--all-features` graph stay free of
browser-only tooling. Its Ratzilla backend renders the real `tui::App` through
WebGL2, with the DOM renderer as an accessible fallback. `Driver` joins that App
to `DemoSimulator`; simulator effects return through public App methods.
`BrowserBridge` handles browser clipboard, file-picker and media actions. A
static shell in `index.html` loads `demo.html` in a same-origin iframe on demand
and owns focus release and reset.

## Config that lives on disk, not here

Four things this document used to reproduce are canonical in a file beside it,
and are deliberately **not** copied here — a copy would drift:

| What | Canonical in |
| :--- | :----------- |
| `[workspace]` members | `Cargo.toml` |
| `[workspace.package]` (`version`, `edition`, `rust-version`, `license`) | `Cargo.toml` |
| `[workspace.dependencies]` (every version) | `Cargo.toml` — the *reasons* are in [`dependencies.md`](./dependencies.md) |
| `[profile.release]` (`lto = "fat"`, `codegen-units = 1`, `strip`, `panic = "abort"`) | `Cargo.toml` |
| `[workspace.lints.clippy]` (`all` denied, `pedantic` warned) | `Cargo.toml`; individual crates opt in with `[lints] workspace = true` |
| `rustfmt.toml` | `rustfmt.toml` |
| `clippy.toml` (`msrv`, the `unwrap` ban) | `clippy.toml` |

`panic = "abort"` means no unwinding — error recovery must be explicit. This is
consistent with the `clippy.toml` ban on `unwrap()` in production code.

`profile.rs` resolves the config path before `Config::load`: an explicit
`--config` path wins; otherwise an adopted-profile pointer wins, then an
existing local-data profile, then a legacy profile in the current directory.
The default lives under the OS local data directory. Adoption writes only the
absolute path pointer; it does not move or copy profile files. Every sibling
file then derives from the resolved config path.

## Rust Edition Notes

The workspace uses `edition = "2024"`. When writing code, assume:

- Latest edition idioms are available (e.g., `let`-chains, edition-2024+ scoping rules).
- Do **not** introduce `extern crate` or other pre-2018 idioms.
- `rustfmt.toml` declares `edition = "2024"` so formatting matches the compiler edition.

## Architecture

### `telegram-framework` (First-Party `grammers` Wrapper)

A **first-party crate** that wraps `grammers-client` and provides:

- `ClientBuilder` with ergonomic user-account login (phone → code → 2FA).
- `SessionStore` trait with pluggable backends (keyring, encrypted file, memory).
- Typed event stream: `Updates` filtered to messages in private conversations with people — groups, channels and bots never reach the caller.
- Peer presence: `UpdateKind::PeerStatus` from `updateUserStatus`, and the `status` a profile read already carries, both classified into `UserPresence` (`Online`, `Offline { was_online }`, `Recently`, `LastWeek`, `LastMonth`, `Hidden`). An empty status is `Hidden`.
- Chat listing with automatic `InputPeer` resolution and caching, including the
  archive folder that `grammers`' own iterator cannot request.
- The account's own profile, which is the only call that discloses the account's
  own user identifier: `grammers` reports none for a peer that is the account
  itself, so a client that has not made it cannot name its own user.
- Chat actions: archive/unarchive, block/unblock, delete a conversation's history
  (locally or for both sides), report a person, and list the account's contacts.
- Message send/edit/delete builders, plus `Client::send_attachment` for streaming
  an image or document upload with byte progress and cooperative cancellation.
- Live media classification reads the raw message envelope. Unmodelled media is
  retained as `File`, including variants the typed `grammers` decoder declines.
- An **escape hatch**: `Client::invoke()` that forwards directly to `grammers`.

`sealed` is the session file's encryption, and it needs no `grammers`. `seal`
wraps the bytes `SessionData::to_bytes` produced in a `TVIM1` envelope
(`TVIM1 | salt(16) | nonce(12) | ciphertext | tag(16)`, AES-256-GCM-SIV, the
magic and the salt bound as associated data); `open` undoes it, and returns
`Ok(None)` for bytes that are not an envelope so a legacy plaintext file is still
read. A `KeyProvider` supplies the 256-bit `FileKey`: `PassphraseProvider`
stretches a passphrase with Argon2id, `KeyFileProvider` reads a 32-byte file
created `0600` on first seal and never overwritten, `KeyringKeyProvider` keeps a
random key in the OS credential store (`service "televim"`, `account "file-key"`).
The source order is a configured passphrase, then a key file, then the keyring,
but a passphrase and a key file together are refused at startup, so the order
applies only when at most one of the two is configured. The keyring is the
default. `FileStore`
holds an `Arc<dyn KeyProvider>`, seals on every save, opens on every load, and
migrates a plaintext file on its first load. An envelope that will not open is
`SessionError::Load`, never `Corrupt`. The reasoning is in
[`decisions.md`](./decisions.md).

The modules beyond the three above are the ones with a rule in them: `dialogs`,
`account`, `contacts`, `history`, `messages`, `search`, `upload`, `users` and
`updates`. Each keeps every decision that can
be wrong in a free function over primitives, so it is testable on CI without a
datacenter, and keeps the `grammers`-reading code as thin as it can be made. That
is the same rule `app/src/net.rs` follows.

`users` is the one that reaches a person the reader has never talked to: it
resolves a `@username`, or searches the account's contacts by display name, and
seeds the returned peer's `access_hash` into the session's peer cache so the
person is addressable by every other call afterwards — without that seed, every
typed path (`send_message`, `fetch_history`) would refuse the stranger as an
unknown peer.

`UserPresence` is the framework's own enum, not `domain::presence::Presence`: the
framework does not depend on `domain`, so `proto` translates it. The classifier
`presence_from_status` is a free function over `tl::enums::UserStatus`, and its
mapping of a restricted status to `Recently`/`LastWeek`/`LastMonth` is an assumed
wire behaviour, not one confirmed against a live account (see
[`known-gaps.md`](./known-gaps.md)).

This is the only crate permitted to depend on `grammers-*`.

The `grammers` dependency is optional, behind the crate's `live` feature, and is
**off by default**. That makes the boundary above mechanically checkable —
`cargo tree -p proto` and `cargo tree -p domain` show no `grammers` crate — so
build and test with `--all-features` whenever you touch this crate. Session
storage needs no `grammers` at all and is always compiled; the client half is
what `live` gates.

`media.rs` classifies both fetched history and live updates from the raw
`tl::enums::Message` envelope. Present-but-unmodelled media is `File`; the live
path shares that classifier, so `None` means Telegram sent no media. `upload.rs`
opens local files with `tokio::fs`, wraps each reader with byte progress and a
cooperative cancellation flag, then calls `Client::upload_stream`. The framework
sends the result as a photo or document and returns the ordinary `MessageInfo`.

### `proto`

A **thin translation layer**. Consumes `telegram-framework` and maps its types into `domain` types. It must not expose any `grammers` or `telegram-framework` types to `domain` or `tui`.

`to_presence` (`types.rs`) maps each `UserPresence` to its `domain::presence::Presence` twin. `account.rs` also maps a reported person's block flag into `domain::account::UserProfile`, and `domain::report::ReportReason` into the framework's own reason enum; the contact and archive calls stay typed through `telegram-framework::contacts` and `dialogs`. `media.rs` calls the `types.rs` mapping from `domain::MediaKind` to the framework upload kind, then passes file paths and caption to `send_media_group` or encoded bytes and duration to `send_voice`. Both report progress, accept cancellation and return messages through the existing conversion. The `Offline` timestamp passes through unchanged, so what the time means and how it reads stays in `tui`. `account.rs` carries the presence into the domain `Account`, and `stream.rs` maps `UpdateKind::PeerStatus` to `UpdateEvent::PeerStatus`.

```
crates/proto/
├── src/
│   ├── lib.rs          # The `tl` re-export rule, and why app is exempt
│   ├── error.rs        # ProtoError, and the framework-error mapping
│   ├── client.rs       # Wraps telegram-framework::Client
│   ├── account.rs      # The account's own profile -> a domain Account; block state -> UserProfile
│   ├── auth.rs         # Login, 2FA, session management
│   ├── types.rs        # Internal DTOs (never expose grammers types); to_presence
│   ├── stream.rs       # Update subscription & event mapping
│   ├── history.rs      # History page -> domain window
│   ├── messages.rs     # Text send/edit/delete, and identifier widening
│   ├── media.rs        # Attachment upload passthrough
│   ├── search.rs       # Per-conversation search, and the global DTOs:
│   │                   #   GlobalSearchRequest/Results, GlobalCursor, GlobalPeer
│   └── users.rs        # Resolve a @username, or search people -> candidates
└── Cargo.toml          # deps: domain, telegram-framework, thiserror, tracing
```

### `domain`

Pure business logic. **No `tokio`, no `ratatui`, no `grammers`.** Only `thiserror`.

The entities are `Chat`, `Message` and `Session`; the parts with real rules in
them are the conversation window, search, the update vocabulary, and a person the
reader might start a conversation with.

```
crates/domain/
├── src/
│   ├── lib.rs
│   ├── account.rs      # The signed-in account, its two display questions, its presence, UserProfile
│   ├── report.rs       # The ten report reasons, their command tokens and sentence labels
│   ├── presence.rs     # Presence: online, or the raw Unix time last online. No clock, no formatting
│   ├── chat.rs         # Chat entity, filtering rules, the peer's last presence
│   ├── message.rs      # Message entity
│   ├── history.rs      # ConversationWindow, and the page/anchor rules
│   ├── search.rs       # Query parsing, match scoring, local scanning
│   ├── global_search.rs # SearchSpec, GlobalSearchState: every conversation at
│   │                   #   once, paged, paused, and dropped
│   ├── selection.rs    # Mark, Selection: the two ends of a selection
│   ├── session.rs      # Session state
│   ├── updates.rs      # UpdateEvent vocabulary, including PeerStatus
│   ├── user.rs         # UserCandidate, UserSearchState: finding a person
│   └── vim.rs          # Pure Vim motion calculator (no UI): VimState between
│                       #   items, char_motion within one item's text
└── Cargo.toml          # deps: thiserror
```

`domain::user` is plain data, like the rest of the crate: `UserCandidate` is one
person the server offered (their identifier, display name and optional
`@username`), and `UserSearchState` holds the query, the candidates and the
reader's place among them — with `adopt` refusing an answer whose query the
reader has already replaced, the same stale-answer discipline `SearchState`
keeps. `rank_candidates` orders the list rather than taking the server's order: a
candidate with no conversation before one that has a conversation, then the
closest match (for a name query, a name prefix, then a name that contains it, then
a handle prefix, then a handle that contains it; for a `@handle` query the handles
alone, exact before prefix before substring), then the display name
case-insensitively, then the user identifier so the order is total. An empty
query asks for the most-contacted list rather than a ranking, so that one keeps
the server's order.

`domain::global_search` is the other search: `SearchSpec` is what the reader asked
for — the words sent, the words the status echoes, the media kind and the two day
bounds — and `GlobalSearchState` holds every page the server answered, newest
first, with the selection, the server's total, the count of hits the loop dropped
and whether another page exists. Paging is a round-trip bound, not a memory one:
`adopt` and `append` keep every page and take only one that was asked for, `needs_more` guards the next request, and a
flood wait becomes `paused_until` rather than a failure. `label` owns the whole
status sentence, so the count (of distinct chats), the filters (as days in the
reader's zone), the dropped clause and the pause countdown are written in one place.

`domain::presence::Presence` is a peer's standing as reported: `Online`, `Offline`
with the raw Unix seconds it was last online, the three restricted buckets, or
`Hidden`. It carries no clock and no wording. `Chat` and `Account` hold it as
`presence: Option<Presence>`, and `UpdateEvent::PeerStatus` sets it on the private
chat only and stays until the next update for that peer.

`domain::history::ConversationWindow` is a flat, bounded `VecDeque` capped at
`CONVERSATION_WINDOW` (200). It is a window over the messages the client has
seen, not one list per conversation, because a single flat cap is what stops an
edit or a deletion from needing to find the conversation it belongs to, and what
stops that from becoming the largest allocation in the process under a live feed.
The per-peer draft map is a different thing one layer up: `tui` view state keyed
by peer id, like `read_receipts`, not a `domain` history structure, so it does
not reopen this decision.

### `tui`

`ratatui` widgets and portable key handling through `tui::key`. Depends on `domain` but **not**
on `proto` or `telegram-framework`.

```
crates/tui/
├── src/
│   ├── lib.rs
│   ├── app.rs          # Nine fields, thin delegates, layout, paging
│   ├── app/
│   │   └── tests.rs    # The suite, extracted from app.rs
│   ├── state/
│   │   ├── mod.rs
│   │   ├── coordinate.rs   # The seam: multi-owner mutations as free fns
│   │   ├── session.rs      # SessionState: the session and the sign-in surface
│   │   ├── profile.rs      # ProfileCard: the card's buffer and its keystrokes
│   │   ├── chat_list.rs    # ChatListState: the chat list and its selection cursor
│   │   ├── outbox.rs       # Outbox: queued actions, fetches in flight, the clipboard
│   │   ├── send_outbox.rs  # SendOutbox: pending text sends, across conversations
│   │   ├── pending.rs      # Pending: half-typed keys and deferred requests
│   │   ├── conversation.rs # ConversationState: the open view, registers, searches
│   │   ├── search_query.rs # The typed filters (media:/since:/until:) -> SearchSpec
│   │   ├── input.rs        # InputState: the live line and the emoji popup
│   │   ├── drafts.rs       # DraftStore: per-peer parked drafts and read receipts
│   │   ├── playback.rs     # PlaybackState: the voice note being played, as plain data
│   │   ├── ui.rs           # UiState, FrameMetrics: mode, focus, the frame's cells, each peer's presence
│   │   └── update.rs       # Stable release offer and its consent state
│   ├── card.rs         # One profile panel over two subjects: the row model, the
│                      #   drawing, and which rows exist
│   ├── date.rs         # Civil dates: day keys, labels and `HH:MM`. Pure; no clock
│   ├── emoji.rs        # The `:query` under the caret, and its candidates
│   ├── presence.rs     # Presence -> the words on screen ("online", "last seen today"). Pure; the caller passes now
│   ├── event.rs        # portable KeyEvent -> AppAction (context-free keys only)
│   ├── bidi.rs         # Which way a message reads, and the logical ranges one
│                      #   wrapped row is drawn in, already permuted
│   ├── grapheme.rs     # Cluster edges: what a delete removes, where a row may break
│   ├── jumplist.rs     # Where the reader has been, so a jump can be taken back
│   ├── line.rs         # The input line: owns the text, wraps vim-line; the
│                      #   value `App` parks under a peer id
│   ├── rows.rs         # One owner for the panel's geometry
│   ├── sticker.rs      # Static stickers: decode to fitted RGBA, a bounded
│                      #   per-conversation cache, and the fetch request queue
│   ├── text_row.rs     # A run of text the reader can put a cursor in: the
│                      #   text, a match on it, a selection split out of it, and
│                      #   a caret cut into it. Shared by the conversation, the
│                      #   input bar and a card row
│   ├── wrap.rs         # Text + width -> the rows it occupies. `wrap` for a
│                      #   message; `wrap_keeping_whitespace` for the input bar;
│                      #   `columns` for how wide any of it is, as one string
│   ├── widgets/
│   │   ├── chat_list.rs
│   │   ├── conversation.rs
│   │   ├── emoji_popup.rs  # The `:shortcode` completion above the bar
│   │   ├── global_list.rs  # The every-conversation search overlay, grouped by chat
│   │   ├── input_bar.rs
│   │   ├── update.rs       # Stable release offer overlay
│   │   ├── profile.rs   # The card, in the conversation's rectangle
│   │   ├── status_bar.rs
│   │   └── user_list.rs # The new-chat results overlay, over the chat list
│   └── theme.rs        # Color schemes
└── Cargo.toml          # deps: domain, ratatui, crossterm, vim-line,
                       #        unicode-width, unicode-segmentation, unicode-bidi, emojis,
                       #        image-webp, tracing
```

Peer presence is held in `UiState::peer_presence`, a map from peer id to the last
`Presence` reported, and `set_presence` says whether it changed what is shown. A
`PeerStatus` is routed there by `coordinate.rs` and touches neither the cursor, the
selection nor the search. Presence is read in two places only: the conversation
title (`widgets/conversation.rs`, `presence_note`, which yields to the typing note
and is dropped whole when it does not fit) and one `status` row on a contact's
card (`card.rs`, where the live report wins over the profile read's). The chat
list draws none. The wording is `presence.rs`'s, so `tui` alone decides how a
timestamp reads.

A highlight settle shows the profile card through `App::open_settled_card`, called
from `net::drive`. It puts the card in the conversation's rectangle and restores the
focus and mode it found, so the window is left as it was. A card's `Enter` confirms
through `coordinate::confirm_card`: `select_chat_by_id` when the list holds the chat,
otherwise `coordinate::open_private_chat`, the helper `open_user` also uses.

`App` is nine fields — `ui`, `session`, `profile`, `list`, `outbox`, `pending`,
`conversation`, `input` and `drafts` — one sub-struct per concern, each owning
the mutations that touch only it. The mutations no single state type owns —
key dispatch, chat selection, jumps, feed events, sign-in, card opening — live
in `state/coordinate.rs` as free functions taking exactly the substructs they
touch, never `&mut App`; `App` keeps one thin delegate per seam function,
precomputing the rows, layout and yanked lines the seam cannot take because
they render from `&App`. `impl App` is 1,356 lines of those delegates plus
layout, paging and rendering. Key dispatch is `coordinate::handle_key`,
`Focus` first and `Mode` second. Both fields live on
`UiState` in `state/ui.rs`, and the frame-measurement cells live on that
type's `FrameMetrics`. The conversation owns a mode (Normal, Visual, Confirm)
and the input line owns a mode of its own inside `tui::line` — having the line
at all used to be its insert mode, until the line grew a normal mode and a
visual one, and one enum could no longer describe a conversation being
selected in *and* a half-written line waiting. `Tab` and `BackTab` walk the
panes in the order they are drawn, `h`/`l` step between the two panes,
and `Ctrl+b` hides the chat list (`UiState::chat_list_hidden`): the body split
keeps two rects with the first at zero width, `cycle_focus` leaves the pane
out of its walk, and `set_focus` turns a request for it into the conversation,
`Ctrl+w` leaves the line from any of its modes without throwing anything away,
and the focused pane's block is drawn in `Theme::border_focused`. The per-peer
draft map and the read receipts live on `DraftStore` (`state/drafts.rs`): each
conversation's `LineEditor` is parked under its outgoing peer id when the
reader leaves and restored when they return. Across restarts `app` persists
the snapshot beside the configuration (`televim.drafts.json`: atomic rename,
account-tagged, versioned with reply/edit subjects; newer versions are left
untouched, including on sign-out); `tui` itself names no file. `event.rs` is the
context-free key map: `App::handle_key` answers its `Quit` (`Ctrl-C`) before the
precompute, and `coordinate::handle_key` keeps the focus and mode dispatch.

The update offer is an overlay rather than a `Mode`: it owns its keys while
open, without changing the conversation mode, input line or draft. Its dim
availability indicator sits on the input bar's bottom border, leaving the
status row for the current mode and its 69 key-hint cells. `:update` opens a
known offer even when an automatic offer was postponed by activity.

Text sends use `ConversationState::send_outbox` (`SendOutbox`), separately from
`Outbox`'s bounded action queue. `submit_message` inserts a placeholder and an
`OutboxSend`; opening a conversation restores its pending rows with their
persisted negative ids. Cache seeding accepts a window containing only local
placeholders, so cached history draws beneath them. Public `App` methods expose
snapshots, the next queued send, the shared in-flight gate and settlement without
exposing the queue's storage. The simulator's `drain_sends` uses that same API
and `dispatch_send` schedules its existing effects; the browser driver drains
once per tick and settles each effect against the queue. Neither demo adds
another text queue or writes the native outbox file.

The media commands use the action queue seam. `:attach <path>` checks the design's
image and document extension allowlist, raises a confirmation, and captures the
chat, path and media kind. Confirming queues a negative-id media placeholder
before `Action::SendAttachment`; its row shows `[sending…]`, then upload progress
beside it. A captioned file or album uses `Action::SendMediaGroup` and one
placeholder. The framework sends a single message for one file and calls
`send_album` for several. The first reply replaces the placeholder and the
others arrive as individual rows. Recording controls run before the client
gate so a reconnect cannot delay stopping the microphone. Only a confirmed
voice note enters the upload queue. `Esc` sets the upload's cancellation flag.
A failed row retains paths and caption or encoded voice bytes for `o` or
`:open` to retry. Dismissing the row releases the source. `:open` otherwise opens the highlighted message's cached or downloaded
attachment. `:save <path>` reuses that download path, then copies the cache file
to the reader's destination off the event loop. `tui` owns neither upload I/O nor
filesystem access.

`Space` on a selected voice message queues `Action::TogglePlayback`, the one media
action that plays inside the program. `net` answers it before the connection gate:
a cached file starts at once, and a miss reuses the `o` download and starts when the
file lands. The `Player` (`player.rs`) lives on the loop's thread, and the loop
writes the note's position into `PlaybackState` once a pass; `tui` holds that plain
record and draws it, and owns no audio.

The new-conversation search is the second prompt-driven surface. `/` on the chat
list opens it (the conversation's `/` still searches messages), `:new <query>`
opens it from anywhere `:` reaches, and `⏎` queues an `Action::ResolveUser` for
the composition root — `tui` never reaches the network. Its answer is drawn by
`widgets/user_list.rs`, a transient overlay over the chat list in the
`emoji_popup`'s shape, walked with `j`/`k`/`⏎`/`Esc` while it is up; the status
line carries the query and the count, ranked above the conversation's own search
label. It is a prompt and an overlay, not a third pane. A conversation the reader
chooses is inserted at the top of the unpinned block — below the pinned chats,
above every unpinned one — so the chat they just picked is where their eye is;
the fetched list keeps Telegram's order and the next fetch reconciles it.

The every-conversation search is the third prompt-driven surface, and the only
overlay that covers the whole body rather than a column. `?` on either pane or
`:search` opens it, `state/search_query.rs` turns the typed line into a
`SearchSpec` — refusing a token the server cannot honour and reopening the prompt
with the line still in it — and `widgets/global_list.rs` draws one rule per
contiguous run of one chat's hits, then one or two rows per message. Paging is
demanded by the reader's motion: `coordinate::ask_for_more` asks for the next page
when the cursor reaches the last hit, and the answer is appended under the rows
already read rather than replacing them. The status sentence is the state's
`label`, not the widget's, so the count, the filters, the dropped clause and a
pause are all written once.

Forwarding is the other overlay that queues an action. `f` or `s` raises the
destination picker over the conversation, and `⏎` queues an `Action::Forward
{ chat_id, message_ids, dest_chat_id }` for the composition root, which sends it
in batches and answers with `Event::Forwarded { chat_id, dest_chat_id, requested,
result }`. That event sets the status line and nothing else: the open chat does not
change.

`line.rs` owns the composed text and wraps `vim-line`, which never stores a
buffer: the wrapper applies the edits the library calculates, decides `Enter`
(send) and `Esc` (two stages, nothing lost) itself without handing either over,
and refuses the keys the library cannot run — a newline in `:` or `/`, and a byte-
counted motion *behind an operator* on non-ASCII text. A delete is widened to
the grapheme cluster it touches, because the library removes one code point and
a family is several. `o` is answered there too: the library's newline lands in
front of the row's last character, so the wrapper takes the library's `A` to the
row's end and splices the newline. A `:` line and a `/` line
are prompts rather than buffers and get insert only. The bar draws the draft the
wrapper lays out with `wrap_keeping_whitespace` — the conversation's `wrap`,
except that a run of
spaces stays on the row it ends with rather than being given to neither, so that
a space the reader typed has a cell to be seen in — grown to six rows, with a
**painted** caret. The bar keeps one draft per conversation: leaving parks the
buffer's `LineEditor` under the outgoing peer id and selecting a chat resumes
that peer's, so another conversation starts with its own bar. While the
reader is composing, the bar stands a dim `·` in for every space in the draft:
a space is a cell that paints nothing, and a caret on a blank cell is a bar on a
blank cell, so the key that typed one looked like the key that did nothing. The
conversation gets no dots — a message is read as prose.

`text_row.rs` is the one place a run of text is painted, and it is three
surfaces sharing it: a message, a draft, and a row of a profile card. All three
need the same three things in the same order — the text, a search match patched
on, a selection split out of it — and the order is the rule rather than an
accident, because a match and a selection each set a foreground and the one
applied last wins. What it deliberately does **not** hold is everything around
the text: a message's `[you]` prefix, a card's label gutter and the line's `: `
prompt are drawn by the caller and spliced around the spans it returns, because a
conversation's sender participates in wrapping and a card's label is a fixed
gutter, and one component that grew a `label: Option<&str>` to hold both would be
two components wearing a trenchcoat. It never wraps anything either — a row is a
byte range into a string its caller owns, so a selection across a wrapped value
is arithmetic on two ranges (`rows::clip`) and never a text-layout problem.

**The caret is a marker at a position, not a span appended to a row**, which is
the one thing about it that is easy to get wrong: appending it puts the caret one
cell past wherever it belongs, which on a two-character draft is invisible and on
a message is a column out. It is cut into the row at its own offset, beside the
selection's two edges, by one walk over the row. Its offset is a **byte** offset
like every other field, because a caret is clipped and wrapped by the same
arithmetic as everything else; a motion that produces a character position
(`domain::vim::char_motion` does) is converted at the call site with
`rows::byte_span`, which is the one converter in the program.

`rows.rs` and `wrap.rs` are one answer to "how tall is this message", and the
panel asks them rather than working it out again: a message is as many rows as
its text needs at the width the panel gave it — plus, for a decoded sticker
with its bytes, the fit box's eight block rows — and the viewport, the scrollbar,
`Ctrl+d`/`Ctrl+u` and the fetch triggers all count those rows. `App` records the
panel's height and its width in `Cell`s on `UiState`'s `FrameMetrics` on the
way past, because a frame is drawn from a shared reference and only the panel
knows them. Nothing is cached:
the layout is rebuilt per frame, because a cache is a second thing to keep in
step with the window, and that is the failure this arrangement exists to
prevent.

The open draft is the last span of that same layout, and the only one that
counts for nothing. `App::row_layout` appends a `RowKind::Draft` span when the
open chat's line is a message buffer (`Message`, `Reply` or `Edit`) with words in
it and a chat is open; a `:` command or a `/` search never gets one. `rows::total_rows`
stops at the last entry that is not a draft, so the slice, the fetch margins
(`near_the_end`, `wants_newer`, `wants_older`, `cursor_extent`) and the page
targets are the same with or without it. `App::reserved` takes the draft's rows
from the panel below the messages, as `Reserved::draft` (`below()` is that plus a
newer page on its way), capped so that one message row stays. The panel paints the
draft in `widgets/conversation.rs` (`draft_items`, after the message loop): the
words through `text_row`, the `[you|draft] ` tag in `text_dim` on the first row
only, and no caret, selection, match, status or receipt. Page size is the raw panel
height, not the height less the reservation, so page targets do not move.

### `app`

Composition root. Wires the async runtime, the protocol client, the domain state,
and the TUI event loop together. Returns `anyhow::Result`. Binary only — there is
no library target.

```
crates/app/
├── src/
│   ├── main.rs         # Entry point, CLI parsing (clap: --config, --chat)
│   ├── accounts.rs     # One resolver for an account's five paths, the
│   │                   #   accounts index, and the session store over a slot
│   ├── config.rs       # Load TOML + env
│   ├── draft_store.rs  # The drafts file beside the config
│   ├── outbox_store.rs # The durable text-send queue beside the config
│   ├── history_store.rs # The history file beside the config: cached
│   │                   #   messages per peer, the chat list, the merge
│   ├── media_cache.rs  # The media directory beside the config: one file
│   │                   #   per content hash, bounded by bytes and by count
│   ├── update.rs       # Stable check, consent, bounded verified download and adjacent staging
│   ├── net.rs          # Client bring-up, the account's profile, history
│   │                   #   fetches, update pump
│   ├── notify.rs       # Best-effort desktop notification delivery (Notifier seam)
│   ├── player.rs       # In-app Ogg/Opus voice player: decode, device, pause, position
│   ├── recording.rs    # Microphone capture and in-memory Ogg/Opus encoding
│   └── runtime.rs      # Tokio runtime setup, channel wiring, event loop
├── tests/
│   ├── proto_integration.rs  # Opt-in, against a real datacenter
│   └── tui_e2e.rs            # PTY tests; arrivals/fetches via a debug seam
└── Cargo.toml
```

The updater uses curl or PowerShell for bounded downloads. It streams release
archives, capped at 32 MiB, to `.televim-update-<pid>` beside the executable,
then verifies `SHA256SUMS`, extracts only `televim`, and checks its version.
The archive is never held in memory; hashing uses a fixed 64 KiB buffer.

`accounts.rs` is the one resolver for the five artefacts that belong to an
account: `slot_paths` derives the drafts file, the history file, the text outbox,
the media directory and the session target from the configuration and its own
path, so a run's files, its credential-store entry and the profile panel's description
cannot disagree about whose they are. `AccountSlot::Legacy` is the slot every
install has, and reproduces today's bytes exactly: `televim.drafts.json`,
`televim.history.json` — the stem the active archive `televim.history.db`
derives from; a leftover stem file from an older install is never read —
`televim.outbox.json`, `televim.media` (or
`media_cache_dir`), and the `session` entry or the configured `session_path`. `AccountSlot::Id(id)` is an account added
later, and its five paths are the same names with `.<id>` — the files and the
media directory as `<stem>.<id>.*`, a configured session file with `.<id>` before
its extension — and the credential-store entry `session-<id>`. `SlotPaths` is
that set, `SessionTarget` is either `Keyring(name)` or `File(path)`, and
`SlotStore` is the `SessionStore` over one slot's target, so a session can only
be read, written or cleared where the resolver put it.

`AccountsIndex`, at `<config>.accounts.json`, is a **launch hint** and not a
record of who is signed in. Its `active` field names the account whose slot the
next launch opens; a missing, corrupt or unknown-version index is no hint at all,
and the launch then uses the legacy slot rather than failing on a file that is
only a convenience. It is written only after a `Ready` names an account —
`accounts::note_signed_in` from `net::apply_ready` — and only when a field
changes, so a run that adds no account writes it at most once. The session's own
tag stays authoritative, which is why a slot with no session opens onto the
sign-in surface like any other.

The index is also the self card's picker. `AccountsIndex::slot_of(id)` resolves
an id to the slot the index holds, and `Action::SwitchAccount { id }` — the row's
own id, never its position — is answered in `net::drive` before the client gate,
exactly where `Action::AddAccount` is: `State::switch_account` refuses an id the
index does not hold with a status line, and otherwise calls the same
`detach_account` the add-account path calls, passing `Opening::Slot(slot)`
instead of `Opening::Fresh`. The `Ready` that comes back adopts the slot the
index holds for the account *it* names (falling back to `Id(id)` only when the
index has no entry), `note_signed_in` records that slot, and `net` pushes the
card's rows — `tui::KnownAccount { id, label = phone or "account <id>", active }`
— with `App::set_known_accounts`: at launch from the index the launch already
read, and after any successful `Ready` that names an account. `tui` reads no
index and names no path.

`SlotStore`'s target is either the session already where the resolver put it or
`Target::Fresh`, the account being added: a fresh `load` answers `None` — there
is no session until the sign-in writes one — and its `save` takes the account id
from the snapshot, writes the session at `Id(id)`'s paths, then writes the index
with `active = id`; an index write that fails removes the session it just wrote,
because a session no launch can find is a reader signed in to nothing. A stored
slot's bytes are read and written only where the resolver put them, and export
and import use the same resolver for the slot in use rather than the legacy one.
What is still single-account is the process, not the disk: one client and one
account's state at a time, and the self card's picker moves between the slots
already stored by reusing that one detach.

`app` asks for `proto/live` and `telegram-framework/live` unconditionally, and
has no feature of its own. It is a Telegram client: the two crates that talk to
Telegram are no use to it without the client they gate, and a build of `app`
that cannot reach the network would be a build of something else. The feature
stays off inside those crates so that `make boundary` can prove *they* pull in
no `grammers` crate on their own; asking for it here is the composition root
saying what it wants.

`app` is the one crate that may name `telegram_framework::tl` (see
`crates/proto/src/lib.rs`), and it is deliberately not covered by `make boundary`
— it is the composition root, and it is allowed to see everything.

`net.rs` is the only module that knows both halves exist. It brings the client
up (build, fetch the chat list, take the feed — it does **not** sign in; see
[`decisions.md`](./decisions.md)), asks for a page whenever the conversation on
show is near one
of its ends, applies the configured read-receipt policy, drives the sign-in flow
the panel asks for, and folds in whatever
arrives. A live message for a chat missing from the list triggers an async list
refresh. A recoverable feed read failure is waited out in the pump's task up to
the same bound the launch fetch uses, reporting `Event::FeedRetrying` with the
reason, the wait and the count; past the bound the feed is ended the way a dead
one is. When the update feed ends mid-session, `pump` records the position with
`UpdateSubscription::finish` and reports `Event::FeedEnded`; `drive` then rebuilds
the client from the stored session and takes a new feed in-process, through the
same `state.bringing_up` single-flight guard `:retry` uses. `:reconnect`
sends on the live feed's cancel sender (`Event::FeedStarted`): the pump then drops
the stream without `finish` and reports `FeedEnded`, which takes the same rebuild;
with no live feed it starts a bring-up directly. The relay is
single-shot, so a rebuild is the only way to re-subscribe (see
[`decisions.md`](./decisions.md)). One automatic reconnect is allowed per working
feed, and the re-`Ready` is place-preserving — the open conversation and its
cursor, the chat-list highlight restored by id, the jumplist, the selection, the
register and the draft all survive — because the reader did not navigate. The
jumplist is the same per-conversation map a **conversation switch** preserves:
its marks are keyed by peer id, so leaving one chat and returning finds them
where they were, and only an empty list forgets them.
Everything with a rule in it is a function over the state — `wanted`,
`auto_reconnect`, `open_first_chat`, `backoff`, `chat_list_retry`,
`feed_error_retry` — so the part
that can be wrong is tested without a client or a datacenter; the rest is the
calls. A `HistoryCursor`
lives beside the loop rather than in `tui`, because `tui` may not name `proto`.

The default `on-open` read-receipt policy marks the open conversation on
confirmation and arrival. The `on-send` policy queues each successful send
destination, including attachments and forwards. Both policies defer while a
card covers the conversation or the terminal reports a loss of focus. The
`off` policy skips automatic markers. Both active policies use the chat list's
newest known id as the ceiling. `request_read` sends the marker and
`Event::ReadMarked` clears the count after Telegram accepts it. Send and
receipt completions carry an account generation for read-receipt scoping.

Adding an account is the one path that changes the slot under a running loop.
`Action::AddAccount` — the self card's `add account` row and `:add-account` — is
answered in `drive` before the client gate, because a switch is exactly when
there is no client. `State::detach_account` returns at once if one is already
switching; otherwise it flushes drafts and the text outbox while their files
still name the account. A failed outbox write refuses the switch so unsaved text
stays in memory. A successful switch drops the client `Arc` and with it the
single-shot update relay, stops in-flight downloads, empties the screen's chats and history bookkeeping, and sets
`switching`. Nothing is deleted: the first account's drafts, history, outbox, media,
session and paths stay where the resolver put them, and
`runtime::persist_for_slot` writes no account files while `switching` is
set — the file the sync would reach for is the account that just left, and the
words on screen are no longer its to keep. A history write already in flight at
the detach finishes into the first account's own file, because it holds its own
`HistoryFile`. The fresh bring-up opens through `Opening::Fresh`, whose
`Target::Fresh` has no slot until the sign-in stores one; `adopt_slot` at the
`Ready` that names the new account reopens that slot's drafts, history, outbox
and media and points the panel at its store. `Action::LoginCancelled` while switching is
answered before the client gate too: `cancel_switch` drops the fresh client and
login tokens, adopts the first slot again and brings it up, which is why `Esc` at
the phone step queues the cancel as the code and password steps already did.

`media_cache.rs` owns the media directory (`televim.media` beside the config, or
`media_cache_dir`). Each distinct content is one blob named `<sha256>.<suffix>`; a
pointer file per key names it, `<chat>-<message>.ref` for a message, `m<id>.ref`
for a Telegram media id, and `<chat>-<message>.thumb` for the embedded preview a
message's media already carries. `MediaCache` keeps an in-memory index that a scan rebuilds
at launch from the pointers, holds the byte cap (`media_cache_max_bytes`, default
`MEDIA_CACHE_MAX_BYTES`) and `MEDIA_CACHE_MAX_ENTRIES` by evicting the least recently
used pointer (a lookup moves its mtime to now), and removes a blob with its last
pointer. A message's embedded thumbnail is a blob of its own under
`<chat>-<message>.thumb`: `store_thumbnail` writes the bytes whole and commits them
through the same content-addressed path a streamed download uses, `lookup_thumbnail`
verifies and serves it, and it is removed with the message key it belongs to — or
kept while a parent another message shares still names the blob it previews. An
edit removes its message's pointer; a deletion removes the pointer for
each deleted id in any chat. Writes are atomic at `0600`, as the history file does. `runtime.rs` opens it at launch
with the slot's label, which clears the directory on a mismatch. If the configured
directory cannot be created or written (a probe file), `open` roots the fallback at
`dirs::cache_dir()/televim/televim.media-<account>` so cached media survives a
restart, with a `tracing::warn!`; the system temp directory is the root only when
`dirs::cache_dir()` is `None`, and its warning says the cache will not survive.
`open` also sweeps the `televim-<pid>-…` files an earlier version left in the system
temp directory, top level only: one written by this process or last written over 24
hours ago goes, a fresh one of another pid stays, and nothing is migrated. The root
is injected on the private `open_in`, so tests never walk the real temp directory.
`net::State`
holds the cache behind an `Arc<Mutex>`, cancels every download in flight and clears it at
sign-out, and `save_media` looks up and streams a download into it: the chunks go
to a temp file through a writer on `spawn_blocking`, hashed as they land, and the
finished file is renamed to its content-named place and committed, and that commit
runs on `spawn_blocking` too, awaited before the path reaches `Event::MediaSaved`, so
the loop never waits on the rename or the pointer-index rewrite. A store takes
the lock twice and writes between: it reserves a name under the lock, renames the
temp file with the lock released, and commits under the lock. A declared size over
the byte cap, or a filesystem with no room for it, is refused before any chunk is
stored. `clear` bumps a generation, so a store that reserved before a clear removes
its late file instead of indexing it, unless a newer reservation or entry holds its
name; a reservation holds its name until it commits or its write fails. Sign-out
never waits out a write.

`outbox_store.rs` writes a versioned, account-tagged, plaintext JSON file using
the drafts writer's atomic rename and `0600` permissions. It validates entries,
leaves a future-version file untouched, and removes the file when the queue is
empty. Runtime restores it before `open_from_cache`, then `persist_for_slot`
compares snapshots on each loop pass, including exit; only a successful save
advances the synced snapshot. Sign-out removes the file and clears pending sends.
`net::State` owns `outbox_file` and `outbox_in_flight`; `drive` drains after the
client gate only while connected and no text or media send is in flight. A
15-second request timeout settles a failed entry instead of wedging the gate.
Text completions carry a separate account generation, so a late reply from an
account left behind cannot settle a new account's send with the same local id.

Uploads and exports are orchestrated in `net::State`. A pending upload map holds
each negative placeholder's local path, kind and cancellation flag. Upload tasks
send `UploadProgress` events; `apply` folds those into the conversation's
download-status table and settles the existing `Sent` event on success, failure
or cancellation. The path remains available for retry until success or
dismissal. `SaveMedia` uses `media_job` and `save_media`, so a cache miss downloads
through the existing pipeline. After `MediaSaved`, `spawn_blocking` copies the
cached file to the requested path; tilde expansion happens in `app`, before the
copy. Neither upload reads nor file copies block the current-thread event loop.

`history_store.rs` owns the per-account history archive (`televim.toml` →
`televim.history.db`) and the in-memory window it seeds. That window is the newest
`HISTORY_CACHE_DEPTH` (200, once asserted equal to `CONVERSATION_WINDOW`) messages
of a private peer; it bounds what the screen draws, not what is stored. The
archive keeps every message it is given for every private peer — no peer cap, no
byte cap, no eviction — up to `history_limit_bytes` (default 1 GiB, `0` means no
limit), past which older history stops downloading rather than any stored row
being deleted. The head of the chat list is at most `HISTORY_CACHE_CHATS` (500)
rows with no presence. It lives in `app` for the drafts file's reason — `domain`
and `tui` own no filesystem — and what crosses out of it is plain
`domain::message::Message` and `domain::chat::Chat`, never its own rows. A stored
row keeps the message's text, direction, timestamp, reply-to id, media kind and
Telegram media id: the ids travel with the message, so a row restored from the
archive finds a forwarded copy in the media cache with no fetch. Every rule in
it is a pure function over `HistoryCache`: `merge` folds a fetched page in
(`PageKind::Latest`, `Older`, `Newer` or `Around`, the fetch's terms restated so
the module names no `proto` type), `apply_update` folds a feed event in and
persists reactions and pins, `arrive` adds an arrival or a numbered send, and
`feed_interrupted` forgets which runs are current. The disk is owned by
`HistoryFile` alone: one SQLite `.db` per account, created `0600` and opened with
`journal_mode=WAL`, `synchronous=FULL`, `cache_size=-256`, `mmap_size=0`, a bounded
journal and `fullfsync` on macOS. A `meta` table holds schema version 1, the
sealed archive key and the sealed state blob (account tag, chat-list head,
aliases); `messages` holds one sealed record per message, `ranges` the runs a
chat is known to hold, and `chips` the bounded reaction and pin state. Each
record carries its own address inside its sealed plaintext and checks it on
read; the chat key is HMAC-SHA256 of the chat id under a key derived from the
archive key, so the file names no conversation in the clear. Sign-out removes
the database and its WAL, shared-memory, journal and salt siblings; the legacy
`history.json` is left untouched with one warning. Every failure is a warning,
not an abort.

The data flows one way through three places. **`runtime.rs`** loads the file once
at launch and keeps it only when `history_acceptable` allows it — a file tagged
with an account id is kept until `Ready` names the account and compares, a legacy
phone-tagged one only if it equals the configured phone; otherwise it is removed —
then hands file and
cache to `net::State` and calls `net::open_from_cache` **before the first frame**:
a warm cache installs the cached list, opens its head (or the `--chat` id when the
cached list holds it) and seeds that conversation, so the screen is the reader's
conversations under `connecting…` rather than an empty one. The `Ready` that
follows finds a conversation open and resumes it: the stale wire anchors (cursor,
jump and retry) go, but the window stays on screen, and a window drawn from the
store gets a fresh cursor at its newest stored id so the next pass asks only for
newer messages rather than reloading rows the reader already holds. A window the
wire filled is not a resume and keeps the old path. Since the line is then the
open conversation's draft, the `Ready` keeps it rather
than clearing it as it does a finished sign-in flow. Every pass it calls
`State::persist_history` with the list on screen, and `finish_history` on the way
out. **`net.rs`** keeps the cache in `State::cached` (`CachedHistory`: the cache,
a dirty flag and the one write in flight). `apply_history` and `apply_jumped`
merge each page that lands (`remember_page`) — unless it was requested under an
older `State::feed_generation`, which `FeedEnded` and every `Ready` bump and
`Event::History` carries from the request, in which case the whole page is
dropped before the peer guard, so a page from a dead client cannot mark a run
current after a reconnect — the feed's events and a send's
numbered answer go through `remember_update` and `remember_sent`, and
`FeedEnded`, `FeedRetrying` and every `Ready` call `feed_interrupted`. A snapshot
is encoded on the loop thread and written by `spawn_blocking`, one write at a
time, so an older snapshot can never land over a newer one, and coalesced within
500 ms: the first write after idle starts at once, passes inside the window
leave the cache marked, and the loop's tick brings the pass that writes the lot
(`persist_history` takes `now`, so no timer is involved), while `finish_history`
flushes on exit regardless of the window; sign-out and a
`Ready` with no session call `forget_history`, which empties the cache and
removes the archive behind any write still going. `seed_opened` runs on every open
— from `begin_latest`, and from `drive` alone while there is no client, so a
reader switching chats offline still sees cached rows — and only for an empty
window the cursor does not yet name; it seeds the stored reactions and pins with
the rows, before any page lands. **`tui`** takes the seed through
`App::seed_from_cache` (`ConversationState::seed`, accepted only for the open
chat while its window has no numbered message) and marks the window `cached`
until a forward page that reaches the end calls `App::tail_confirmed`, which
clears the flag — that page appends behind the cached rows rather than replacing
them. `App::is_revalidating` is that flag together with a newer page in flight,
and it is what puts `REVALIDATING_LABEL` on the status line. `wants_older` and
`wants_newer` now read the cached window where they once read an empty one. `tui`
names no file and no `proto` type on the way.

The archive does not reopen the flat-window decision in `domain`: it is a store
of what was read, one layer up, and the window it seeds is the same single
bounded window as before.

Nothing about the account is required. `Config` reads `TELEVIM_API_ID`,
`TELEVIM_API_HASH`, `TELEVIM_PHONE`, `TELEVIM_CODE`, `TELEVIM_PASSWORD`,
`TELEVIM_SESSION_PATH` and `TELEVIM_SESSION_KEY_FILE`; with no credentials the
client is never built and the
sign-in surface names the pair that is missing rather than drawing a form, and
with no `session_path` the session is an encrypted file beside the config and,
unless a passphrase or key file is set, its key is `session.key` beside that.
With a `session_path` the session is an encrypted file, and the key to it is a configured
passphrase (`TELEVIM_SESSION_PASSPHRASE`, or `session_passphrase` in the file),
else `session_key_file`, else a random key kept in the OS credential store;
`Config::session_passphrase` is a `Secret`
whose `Debug` is redacted. `net.rs` resolves the store and its key source at
launch and shares one provider between the session and history; the keyring and
key-file providers cache the key for the process, while a typed passphrase is
dropped with the process. A pre-0.12.0 keychain session is read only when the resolved file is absent. The snapshot is saved through the same file store before Televim best-effort clears the old entry. Empty or failed reads leave it alone.
The client writes the session back at most every 30 seconds and once on exit. `phone`,
`code` and `password` are **pre-fills**, not the way in: a launch that finds no
session opens the sign-in field with the phone already in the bar, and the flow
asks for the code there, then for a two-factor password when Telegram says the
account has one.

`Config` also reads `TELEVIM_BIDI` — `auto` (the default), `terminal`, `visual` or
`words` — which says whether this program or the terminal arranges a right-to-left
row. `auto` resolves once in `runtime.rs` from `KITTY_WINDOW_ID` or
`TERM=xterm-kitty`: it selects `Words` on kitty and `Terminal` elsewhere. Explicit
values win. The focused input bar is the one exception: it draws a `·` for each
space, which joins the row into one right-to-left run for kitty, so even `words`
hands the focused row over as stored (`terminal`); the conversation keeps real
spaces and keeps `words`. In every mode `h`/`l` and the arrows step by painted
column through `tui::bidi::visual_step`:
on the input line, in the conversation's Visual mode and on the profile card. It is
read once in `runtime.rs` and handed to `tui` as a plain `tui::bidi::BidiMode`
through `App::with_bidi`, which is the only path a configuration value takes into
`App`; `tui` names no configuration type. The resolved default depends on the
launch environment; an explicit value is per machine, so an ssh hop keeps it —
see [`decisions.md`](./decisions.md).

`Config` also reads `TELEVIM_STICKERS` — `inline` (the default) or `off` — which
says whether a decoded sticker draws its picture or its token. It is read once
in `runtime.rs` and handed to `tui` as a plain `tui::state::ui::StickerMode`
through `App::with_stickers`, by the same construction and for the same reason:
the layout counts block rows for a picture and token rows for a token, so the
mode is fixed before the first frame. `off` draws `[sticker]` for a static sticker
message and `[animated sticker]` for an animated one, and never downloads — the
fetch drain is gated on the same value, so flag off means zero fetch traffic. An
unknown spelling falls back to `inline`,
because a value the program cannot read that guessed `off` would take the
pictures away from precisely the reader who never asked for that.

`Config` also reads `TELEVIM_GRAPHICS` — `auto` (the default), `kitty`, or `off` —
which says how a picture reaches the terminal. `auto` asks the environment once
(`KITTY_WINDOW_ID`, `TERM=xterm-kitty`, or `TERM_PROGRAM` naming ghostty or
WezTerm) and is `kitty` only where one of them is named. It is resolved in
`runtime.rs` and handed to `tui` as `tui::state::ui::GraphicsMode` through
`App::with_graphics`, fixed before the first frame like the other two.

`Config` also reads `TELEVIM_UPDATES` and `updates` — `auto` by default, `off`
to disable the check. After the first frame, `runtime.rs` checks GitHub's latest
stable release once per 24 hours using `curl` or PowerShell on a blocking task.
The API body is capped at 1 MiB, and the check time, the latest release found
and the dismissed version live in `<config stem>.updates.json`. A launch inside
the 24 hours offers the stored release again, without the network. `TELEVIM_UPDATE_URL` is a test-only endpoint
override.

`Config` also reads `TELEVIM_JUMPLIST_DEPTH` — 100 by default, allowed 1 to 1000 —
which is how many back/forward marks each conversation's jumplist keeps. It is
read once in `runtime.rs` and handed to `tui` as a plain `usize` through
`ConversationState::with_jumplist_depth`, by the same construction as the three
above, so `tui` still names no configuration type. The `tui` type's own default
is `tui::jumplist::DEFAULT_DEPTH`, which the configuration's default reuses, and
`Config::jumplist_depth` resolves the unset case to it. The cap applies to both
stacks, fixed before the first frame.

In `kitty` mode the conversation panel paints the block's cells blank and records
each picture it drew in `UiState::placements`, with its screen cell and size, once
the list has scrolled. `runtime.rs` writes `tui::graphics::frame(app)` after each
draw: a clear of last frame's placements, then the transmit and placement escapes
for each picture still in the cache. `tui::graphics` is pure — base64, the
protocol's chunked escapes, and the placement — and writes nothing itself.

`bidi.rs` is the authority and both consumers go through it: the conversation
panel and the input bar each ask `base_direction` for the direction of the text
as a whole, then `visual_row_in` for the pieces of one row of it — in the
**text's** coordinates, which is what `text_row::spans_permuted` slices the text
with, and the difference between a wrapped row drawn right-to-left and a row that
paints nothing. Under `Visual` a row is drawn through `spans_permuted` with its
caret and selection clipped to the piece that owns them; under `Terminal` the
whole row goes through `spans`, which is the same paint over one piece. Nothing
about a row's **geometry** reads the mode: the wrap, the bar's height and the
panel's layout are pure functions of the text and the width, so the same draft is
as tall in both modes. `LaidOut::visual_column` is the one place a column
depends on it — the cell the caret is *painted* on, for the emoji popup to anchor
on. It counts drawn cells, one per cluster, in every mode.

The log goes to a file beside the configuration (`televim.toml` → `televim.log`)
and **never the terminal**: this program draws on the terminal, and `grammers`
logs at `info` as a matter of course, so a logger that shares the screen with
the interface takes it apart on the first connection. A directory that cannot be
written leaves the run with no log rather than an unreadable screen.

`runtime.rs` is the other half of that rule, in the opposite direction: it is the
only module holding the terminal, so it is where the OSC 52 clipboard sequence is
written after `net::drive` on every pass. `tui` records the text a yank asked to
copy and never writes it — a widget that writes to the terminal behind the
renderer's back is a race. It is also where the kitty keyboard protocol's
`DISAMBIGUATE_ESCAPE_CODES` is pushed before the loop and popped by a guard on
the way out: the push is what makes `Shift+Enter` arrive shifted (a newline)
rather than bare (a send), and the pop is a `Drop` because leaving the terminal
enhanced would change how the user's shell reads their keyboard after exit.

## Core Library Rationale

Which library answers which concern, and why. The per-dependency detail — what
each crate is pinned against, and what breaks when it moves — is in
[`dependencies.md`](./dependencies.md); versions are canonical in `Cargo.toml`.

