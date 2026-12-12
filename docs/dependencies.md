# Dependencies

**The hold and deferred tables name the versions a decision depends on.**
Native versions, features and defaults are canonical in
`[workspace.dependencies]` in the root `Cargo.toml`; crate manifests inherit with
`workspace = true`. The detached browser demo has its own workspace dependencies
and lockfile under `crates/web-demo/`. This file records *why* a dependency is
there, what it is pinned against, and what breaks when it moves. The deferred
table is a work item; the hold table records what a bulk update must not move.

## Changing one

Edit only `[workspace.dependencies]` in the root `Cargo.toml`, then
`cargo update -p <crate>` if the lockfile needs to follow. If the crate is
`glass_pumpkin`, use `--precise 2.0.0-rc0` — see below for why.

## Keeping them current

### Cadence

A nightly report lists the updates pending in the native workspace and opens no
pull request. It covers the native workspace only: the detached `crates/web-demo`
workspace has its own lockfile and its own `make wasm-*` targets. The nightly run
measures major releases too, because it installs `cargo outdated` before running;
a local run without that tool is degraded and reports what it did not measure.
Patch updates are applied in one batch on the first working day of each month,
with `make outdated` before it and `make ci` green after it.

### Patch, minor and major

| class | who | evidence | outcome |
| :--- | :--- | :--- | :--- |
| patch | any maintainer | `make outdated`, then `make ci` green | taken in the monthly batch |
| minor | maintainer | the crate's changelog or release notes; its `rust-version` at or below `1.98.1`; `make ci` green | taken, or deferred with a row |
| major | maintainer | changelog read for breaking changes; MSRV check; `make ci` green; `make measure` then `make measure-check`; one `docs/decisions.md` entry naming what breaks and why now | taken, or refused, recorded in that entry |

A bump that needs a compiler newer than `1.98.1` is refused unless the toolchain
pin is bumped by that same decision.

### Never moved by a bulk update

| crate | hold | rule that owns it |
| :--- | :--- | :--- |
| `glass_pumpkin` | `2.0.0-rc0` in `Cargo.lock`; `make update` re-pins it after `cargo update` | AGENTS.md rule 10; "The grammers saga, and other pins" below |
| the `grammers` crates | crates.io source only — no `tag =`, no `rev =`; a build failure is suspected upstream first | AGENTS.md rule 9; "The grammers saga, and other pins" below |
| the toolchain and MSRV | `1.98.1` in `rust-toolchain.toml` and `rust-version` in `Cargo.toml`; a dependency whose MSRV exceeds it is refused or the pin is bumped by decision | AGENTS.md, "Toolchain"; `Cargo.toml:14-15` |
| `vim-line` | `7.7`, behind the `tui::line` wrapper; held by review, not by `make update` — check `tui::line` before taking `7.8` | AGENTS.md rule 8; "The rest of them" below |

### Deferred

Deferred bumps live here, not in a prose note a reader can miss:

| crate | locked version | version deferred to | why | revisit by |
| :--- | :--- | :--- | :--- | :--- |
| *(none yet)* | — | — | — | — |

The table is empty as of this writing. An entry is removed only when the bump is
taken or refused; the nightly report re-surfaces every entry.

## Why each dependency is here

### The `grammers` saga, and other pins

- The `grammers` crates are taken from crates.io, **not** from git. This reverses an earlier decision, and the reason is upstream's: `Lonami/grammers` stopped tagging releases after `v0.8.0`. 0.8.1, 0.9.0 and 0.10.0 are all published to the registry with no corresponding tag, so no `tag =` can name the version that is actually current, and a `rev` pin would mean tracking `master` by hand to receive patches. The published artefact is checksummed and is the one upstream supports.

  ```console
  $ git ls-remote --tags --refs https://codeberg.org/Lonami/grammers.git
  2d51ad1e…  refs/tags/mvp
  5f153640…  refs/tags/v0.2.0
  4c2e7fc3…  refs/tags/v0.3.0
  fcb9fe38…  refs/tags/v0.4.0
  a69198d4…  refs/tags/v0.8.0        ← the newest tag that exists
  ```

  There is no release automation upstream — `.forgejo/` holds only a PR template and the `Makefile` is `fmt` and `dev` — so the version is hand-bumped per manifest and published by hand. **If a `grammers` upgrade ever fails to build, check whether a published release is internally inconsistent before assuming the fault is ours.** That is not hypothetical: 0.10.0 requires `glass_pumpkin = "2.0.0-rc0"` while depending on `num-bigint 0.4`, and `glass_pumpkin 2.0.0-rc1` moved to `num-bigint 0.5`, so the published 0.10.0 does not compile. The fix is on `master` and is unpublished; until 0.10.1 ships, `Cargo.lock` holds `glass_pumpkin` at `2.0.0-rc0` **on purpose**, which is why the lockfile is tracked. A `cargo update` that drops the pin breaks the build inside `grammers-crypto`, with a `BigUint` type mismatch, and not inside this workspace. To restore it:

  ```console
  $ cargo update -p glass_pumpkin --precise 2.0.0-rc0
  ```

  `grammers-tl-types` generates from **TL layer 227**. That is the datum the next
  schema bump is diagnosed against.
- `grammers-mtsender` is what exposes `SenderPool`, which is the only way to construct a `grammers_client::Client`. `grammers-client` re-exports its `InvocationError` but not the pool itself, so the direct dependency is required.
- `grammers-client` is built with `default-features = false`, which drops only its `fs` feature. `grammers-tl-types` is pulled in by `grammers-client` with its default features, so `tl-api` is enabled through feature unification even though this workspace asks only for `tl-mtproto`.
- `tokio` enables the `full` feature set for flexibility across crates, but the application runtime is chosen explicitly at startup (see [`memory.md`](./memory.md)).
- `vim-line` is pinned to `7.7` and used by `tui` for the input line, behind the
  `tui::line` wrapper. Its API differs substantially from older major versions, so consult the current docs when writing motion logic — and consult the wrapper's module docs first, because four of its behaviours are defects this workspace routes around rather than depends on: `EditResult::edits` must be applied in reverse, the word motions index bytes rather than characters, a visual selection is `cursor + 1` — so a range can run past the end of a buffer, or inside a character, and every index an edit carries is snapped on its way into the string — and a delete removes one code point, so the wrapper widens it to the cluster it touched.
- `keyring` needs `libdbus-1-dev` and `pkg-config` on Linux to build the Secret Service backend; every CI job that builds installs them first.

### The rest of them

| Dependency | Why it is here |
| :--------- | :-------------- |
| `tokio` | The async runtime. One event loop, so the runtime is current-thread: `app/src/runtime.rs` chooses `new_current_thread()` explicitly at startup even though the `full` feature set is enabled — see [`memory.md`](./memory.md). |
| `notify-rust` | Best-effort desktop notifications on non-macOS targets only: macOS posts through the system `osascript`, so since `6894627` notify-rust is not compiled there at all. Linux uses its pure-Rust `zbus` backend. Its `mac-notification-sys` backend, which compiled `objc/notify.m` through `cc`, is not part of this tree — this entry makes no claim that the tree lacks a C toolchain: `rusqlite` (bundled SQLite through `cc`), `keyring` (`libdbus-sys`) and `rodio` (`alsa-sys`) are where C is in use today. |
| `anyhow` | Error handling at the `app` boundary, where there is nothing typed left to match on. |
| `thiserror` | Typed errors in `telegram-framework`, `proto` and `domain`. |
| `serde` / `serde_json` | Configuration and the config-adjacent data files: drafts, history, media cache, accounts index, session file, and log. See [`installing.md`](./installing.md#uninstalling) for paths. The archive no longer stores the history as one JSON file — see the `rusqlite` row — but `serde_json` still encodes the sealed state blob and each record inside the database. Sealing reuses the session file's envelope and key provider through `telegram-framework::sealed`, so it adds no crypto crate. |
| `grammers-client` / `grammers-tl-types` / `grammers-mtproto` / `grammers-mtsender` | The Telegram protocol, wrapped in a first-party `telegram-framework` crate. Optional behind that crate's `live` feature, off by default, which is what makes `make boundary` mechanically checkable. See the notes above for why they come from crates.io and why `glass_pumpkin` is pinned. |
| `ratatui` | The TUI framework. Immediate-mode, so a frame draws what changed. The native `app` crate selects its crossterm backend; `tui` stays backend-free for WASM. |
| `crossterm` | The native terminal backend used by `app`, and the source of native key events. `tui` keeps its dependency target-gated and exports a portable key type for WASM. |
| `web-time` | Portable `Instant` and `Duration` for browser-safe clocks in `domain` and `tui`; native builds use standard-library time. |
| `vim-line` | The input line's editor: a trait-based line editor with Normal/Insert modes and motions, behind the `tui::line` wrapper — the wrapper owns the text, decides `Enter`/`Esc` itself, and routes around four upstream defects. `7.7` is a caret range, so `tui::line`'s spike tests pin the behaviour the wrapper depends on against whatever resolves. |
| `unicode-width` | One use: how wide a string is on a terminal, in `tui::wrap::columns`. `ratatui` already resolves it, so the row layout and the caret column share one table. |
| `unicode-segmentation` | One use: grapheme cluster edges, in `tui::grapheme`. A delete removes one and a row is never cut inside one. Already in the lockfile via ratatui. |
| `unicode-bidi` | One use: which direction a message reads, in `tui::bidi`. A terminal that neither shapes nor applies UAX #9 (xterm, alacritty) reorders nothing, so in the opt-in `visual` mode a right-to-left row has to be permuted into visual order here; UAX #9 is the only thing that knows by what rule. `base_direction` uses `get_base_direction_full` so a leading all-neutral paragraph cannot decide the direction, and `visual_row` returns an ordered list of *logical* byte ranges rather than a reordered string, snapped to `tui::grapheme` cluster edges. Rule L4 (mirroring) and shaping are deliberately not taken: no terminal applies either, and both would mean two more crates. Unlike `unicode-segmentation` beside it, `ratatui` does not resolve this one, so it is a direct dependency with nothing else to share it with. |
| `emojis` | The GitHub gemoji set behind the input line's `:shortcode` completion: `&'static` `phf` tables, reached only while composing, costing ~0.5 MB of binary and ~2 MB of RSS and ~5 µs to scan. The whole catalog, not a curated subset — 1914 emoji, of which 1870 carry a shortcode — rather than a table this workspace otherwise maintains by hand for bytes it does not need. |
| `image-webp` | The static-sticker decoder, in `tui::sticker`. Pure Rust and dedicated: weighed against `image` with only its `webp` feature (+66 KB of `moxcms`/`pxfm` scaffolding) and `webp` (+50 KB plus vendored C compiled via `cc` and an FFI surface). Decode is clamped before allocating and a failure draws `[sticker]`, so hostile bytes are a fallback, not a panic. |
| `ratatui-image` | Deliberately **not** a dependency. The recommended half-block renderer, weighed for the sticker block and rejected: ~1.26 MB of stripped binary over an `image`-decode baseline (release-harness to release-harness), `ravif`/AVIF and friends even at `default-features = false`, alpha dropped in its half-block encoder, a Triangle resample that renders the 4-by-3 fixture's red-over-black cell as `Rgb(75, 74, 82)`, and protocol detection by probing the terminal — a probe this program will not run. The painter is ~100 lines of `Buffer` cells in the conversation widget instead, asserted cell by cell. |
| `rusqlite` | The archive's storage engine, with the `bundled` feature, which compiles `sqlite3.c` through `cc` — a C compiler is now part of the build. This is not new to the tree: on Linux `libdbus-sys` (`Cargo.lock:2088`) and `alsa-sys` already link system C and CI installs `build-essential` with their headers (`ci.yml:114-118`, `release.yml:206`); on macOS `rusqlite` bundled is the **first** `cc` use. Chosen over `redb` for the format commitment (SQLite promises to read old files through 2050) and in-place `ALTER TABLE` migrations. Measured binary cost at stage 01 on this host (Darwin `arm64`, pinned `rustc 1.98.1`): stripped release **7,632,640 B → 9,395,376 B, +1,762,736 B (+23.09%)**. Named `workspace = true` in `app` (AGENTS rule 1). MSRV stays `1.98.1`: a version whose MSRV exceeds the pin is refused unless the toolchain moves in the same decision. `bundled` is not optional — without it the build would depend on whichever system SQLite happens to be present. See [`decisions.md`](./decisions.md). |
| `redb` | Still deliberately **not** a dependency. Weighed beside `rusqlite` for the archive and rejected on time rather than design: its format was replaced in 2.0, v2 dropped in 3.0 and a table migration added in 4.5, where SQLite commits to old files and offers migrations. The cost of the crate that was taken was measured rather than assumed; see the `rusqlite` row. |
| `tracing` / `tracing-subscriber` | Structured logging, written to a file. **Never the terminal** — this program draws on the terminal, and `grammers` logs at `info` as a matter of course. |
| `clap` | CLI parsing in `app/src/main.rs`: `--config` plus `--chat <id>`, the latter carried `Cli`-only into launch state (`runtime::run`). |
| `config` | Layered TOML + env configuration. |
| `dotenvy` | One use: loading `.env` so the credentials it holds reach `Config`. A missing file is not an error. |
| `base64` | One use: base64 inside the OSC 52 clipboard sequence. `app/src/runtime.rs` writes that sequence because it is the only place holding the terminal; `tui` records the text and never writes it. |
| `time` | One use: the machine's UTC offset at an instant, with the `local-offset` feature. `app/src/runtime.rs::local_offset` reads it once per frame and hands `tui` plain seconds, so `tui` never reads a zone. Chosen over `chrono`, which is in the lockfile only through `grammers-client` behind the off-by-default `live` feature, so depending on it would widen the default tree, and over a hand-rolled `libc::localtime_r`, which means an `unsafe` call and TZif parsing in this workspace. `time` is already in the lockfile through `ratatui-widgets`, and `local-offset` pulls only `libc` and `num_threads`, which were there already: the tree gains no crate, and the lockfile change is the `app` edge. A `None` from the platform falls back to UTC. Why the offset is read per pass: [`decisions.md`](./decisions.md). |
| `keyring` | Cross-platform OS keyring for legacy sessions and one-time migration of `file-key` into the default profile key file. Normal sessions use a 32-byte key file beside the session. Never store session strings in plaintext. It ships no default backend, so every platform store is named explicitly. On macOS it uses Keychain; on Windows, Credential Manager and system libraries. Linux uses Secret Service over D-Bus: builds need `libdbus-1-dev` and `pkg-config`, while runtime needs `libdbus-1-3` (Debian/Ubuntu), `dbus-libs` (Fedora), or `dbus` (Arch), plus a D-Bus session and Secret Service provider. See [`installing.md`](./installing.md#linux). |
| `aes-gcm-siv` | The AEAD that seals the session file, in `telegram-framework::sealed`: AES-256-GCM-SIV (RFC 8452), built with `default-features = false` and only `aes`, `alloc` and `zeroize`. Chosen over XChaCha20-Poly1305 for two reasons. It reuses the `aes`/`cipher`/`ctr` stack already locked through `grammers-crypto` and `keyring`'s `crypto-rust`, so it adds a thin mode on top of a cipher the tree already builds rather than a second cipher. And it is nonce-misuse-resistant by construction: the nonce is random per save, and a repeat would leak only that two plaintexts were equal, not the authentication key. XChaCha20's 192-bit nonce makes a repeat negligible, but that is a property of the random source, where SIV's resistance is a property of the cipher. Pure Rust, so no C toolchain on any platform. New lockfile entries: `aead`, `polyval`, `universal-hash`. |
| `aes` 0.9 | Named in the workspace only to switch on its `zeroize` feature, which makes the expanded AES round keys wipe when the cipher drops. `aes-gcm-siv` has its own `zeroize` feature for the intermediate keys it derives but does not forward the feature to `aes`, so a direct entry is the only way to enable it; that is the cost of closing the key-schedule limit. The same `aes` 0.9.3 was already in the lockfile, and the feature adds only a `zeroize` edge to it. |
| `argon2` | One use: stretching the session passphrase into the 256-bit file key, as Argon2id with `m` = 19 MiB, `t` = 2, `p` = 1 (the OWASP minimum for Argon2id). Chosen over PBKDF2, which is not memory-hard — an attacker with GPUs or ASICs pays only for compute — and which is in the lockfile only transitively through `grammers`, so using it would mean depending directly on a crate this workspace does not otherwise ask for. Chosen over HKDF, which is the right tool for a key that is already uniformly random and the wrong one for a passphrase: it has no work factor, so guessing costs one hash. **The three constants are frozen.** They define what a passphrase derives to, so changing one orphans every file already written; a different cost needs a new envelope magic, not an edit. They are written out in `sealed.rs` rather than taken from the crate's defaults for that reason. The 19 MiB is transient — see [`memory.md`](./memory.md). New lockfile entries: `blake2`, `password-hash`, `phc`, `base64ct`. |
| `getrandom` | One use: the OS entropy behind every salt, nonce and the keyring-held file key. Already in the lockfile transitively. |
| `sha2` 0.10.9 | One use: the sha256 that names a cached media file after its bytes, in `app/src/media_cache.rs`, so two messages with the same bytes share one file. It also supplies the hash behind the archive's chat key — see the `hmac` row. Pinned to the version already in the lockfile (0.11.0 is also present, transitively); promoted to the workspace so the pin lives in one place. |
| `hmac` 0.12.1 | One use: HMAC-SHA256 of the chat id under a key derived from the archive key, so the chat key stored in the database names a conversation without publishing a clear id to anyone who can read the file. `sha2` alone gives the hash, not the MAC; hand-rolling the construction in the code that authenticates stored rows was rejected. It was already in `Cargo.lock` at 0.12.1 transitively **before this change**, so the lock gains nothing and the binary cost beyond the call site is nil; the workspace gains one line beside `sha2`, named `workspace = true` in `app`. See [`decisions.md`](./decisions.md). |
| `dirs` | Provides the default profile root through `data_local_dir()` in `app/src/profile.rs`, and the platform cache directory for media fallback in `app/src/media_cache.rs`. The profile lives under `~/Library/Application Support` on macOS, `%LOCALAPPDATA%` on Windows, or `$XDG_DATA_HOME` / `~/.local/share` on Linux. Media fallback uses `cache_dir()` so cached media survives a restart; the system temp directory stays the last resort when it is `None`. A general-purpose path crate, named `workspace = true` in `app`; `make boundary` keeps it out of `domain` and `tui`. |
| `crc32fast` 1.5.2 | One use: the CRC32 a cached media blob records in its pointer file at commit and verifies on lookup, in `app/src/media_cache.rs`, so a corrupt or truncated file is evicted and re-downloaded rather than served. CRC32 rather than the stored sha256: the sha256 names the blob (content address) and re-hashing it on every lookup is costlier, while the checksum travels in the pointer the restart already reads, so `scan()` stays I/O-light. SIMD-accelerated and pure Rust; named `workspace = true` in `app`; `make boundary` keeps it out of `domain` and `tui`. See [`decisions.md`](./decisions.md). |
| `fs4` 1.1.0 | One use: `available_space` on the media cache's filesystem, in `app/src/net.rs`, so a streamed download is refused before it fills the disk rather than failing partway through — `std` exposes no free-space query. A streamed download is bounded by the disk, not memory, since the 16 MiB media ceiling was removed, so this is the check that replaces it. Pure Rust; named `workspace = true` in `app`; `make boundary` keeps it out of `domain` and `tui`. See [`decisions.md`](./decisions.md). |
| `zeroize` | One use: wiping key material and the passphrase when they are dropped (`Zeroizing`), so a `FileKey` or a passphrase does not outlive its use in freed memory. Already in the lockfile transitively. The `zeroize` features on `aes-gcm-siv` and `aes` extend the same wiping to the cipher's intermediate keys and expanded round keys; see the `aes` row. |
| `ogg` | Reads cached notes in `app/src/player.rs` and writes recorded notes in `app/src/recording.rs`. A voice note is Ogg/Opus, and this pure-Rust (BSD-3-Clause) reader gives one packet per call and each page's absolute granule position, which is the only correct source of a note's length: summing decoded packets overstates it by the stream's pre-skip. |
| `opus-rs` | Decodes packets in `app/src/player.rs` and encodes microphone input in `app/src/recording.rs`. A pure-Rust (BSD-3-Clause) port of libopus, so no C toolchain or system libopus is needed on any platform; measured at several hundred times realtime on a voice-sized file. Its use is confined to those two modules. Rejected: `symphonia`, which ships no Opus decoder and is MPL-2.0, and its Opus adapter crates, which bundle libopus through CMake or are LGPL; `opus` and `audiopus`, which bind libopus through FFI and need CMake and a C compiler, or are unmaintained; `opus-decoder`, which is correct and MIT/Apache-2.0 but roughly seventy times slower, and stays the replacement if `opus-rs` disappoints; `lewton`, which decodes Vorbis, not Opus. |
| `rodio` | Provides playback in `app/src/player.rs`, plus sample rate conversion and access to CPAL input in `app/src/recording.rs`. MIT/Apache-2.0, built with `default-features = false` and `playback` only, so none of its bundled decoders are compiled. It wraps `cpal`, which needs the ALSA headers (`libasound2-dev`) to build on Linux and links `libasound` at run time; macOS and Windows need nothing extra. It is held on the 0.22 series because 0.23 moves to `cpal` 0.18, which raises the macOS floor to 14.2; see [`decisions.md`](./decisions.md). Rejected: `cpal` alone, which has the same device layer but no position, pause or source abstraction to reuse; `kira`, `soloud` and `creek`, none of which decodes Opus. |

| `criterion` 0.8.2 | Dev-only runner for the micro-benches in `crates/domain/benches` (`history_window`, `search`, `vim`) and `crates/tui/benches` (`wrap_rows`), driven by `make bench` through `scripts/bench/compare.py`. Chosen over `divan` because criterion's saved baselines (`--save-baseline` / `--baseline`) express "this revision against that one" natively, which is the compare the suite exists for; `divan` is lighter to build but has no standing compare story in this repo. No crate's `[dependencies]` names it, so a release build never carries it. See [`decisions.md`](./decisions.md) and [`testing.md`](./testing.md). |
| `proptest` 1 | Dev-only randomized property tests over the window, the dedup-by-id rule and the reader's anchor, inline in `domain/src/history.rs` and `tui/src/state/conversation.rs`. The generated cases are the combinations the deterministic tests cannot write out — a page straddling the cap, a replacement naming one message twice, a push at an arbitrary window size — and a failure shrinks to the smallest one. It writes `proptest-regressions/*.txt` on a failure, which is committed as the seed that reproduces it. No crate's `[dependencies]` names it, so a release build never carries it. |
| `tempfile` | Dev-only. |
| `static_assertions` | Dev-only. Compile-time assertions, used to lock the "a login token cannot be cloned or reused" guarantee with the compiler rather than with a convention. |
| `termlens` | Dev-only. Runs the `televim` binary in a pseudo-terminal for the PTY integration tests in `app/tests/tui_e2e.rs`. Default features, which pull `insta` for screen snapshots. |

### Detached browser demo

These dependencies live in `crates/web-demo`, which has its own lockfile and is
outside the native workspace and `make ci` gate.

| Dependency/tool | Why it is here | License |
| :--- | :--- | :--- |
| Ratzilla / ratatui | WebGL2 and DOM backends render the real `tui::App`; the browser uses `tui::key` and has no terminal backend. | MIT OR Apache-2.0 |
| wasm-bindgen / web-sys / js-sys | Browser entry point, same-origin shell bridge, clipboard and file picker APIs. | MIT / Apache-2.0 |
| gloo-timers / web-time | Browser-safe timer and portable clock used by the demo driver. | MIT / Apache-2.0 |
| wasm-bindgen-test | Rust tests that run in a browser through wasm-pack. | MIT / Apache-2.0 |
| Trunk / wasm-opt | Reproducible static asset generation and WebAssembly optimization. | MIT / Apache-2.0 |
| Playwright | Browser shell, mobile input and base-path checks; pinned by `pnpm-lock.yaml`. | Apache-2.0 |

The demo does not fetch fonts, scripts, analytics or media from a CDN. The
WebGL2 font atlas uses the browser's local font fallback. See
[`web-demo.md`](./web-demo.md) for the Pages CSP and artifact audit.

### Declared but not depended on

`bumpalo` and `ratatui-testlib` are **not** dependencies. Widget tests use
`ratatui`'s own `TestBackend`. Benchmarks do exist now, on `criterion` above; see
[`testing.md`](./testing.md).

`tikv-jemallocator` is in that state too, and was there until it was removed: it
had been declared in `[workspace.dependencies]` with no dependents and no entry in
`Cargo.lock`, which is a name in a manifest standing in for a decision nobody had
made. The global allocator is `std::alloc::System` — measured, not assumed; see
[`decisions.md`](./decisions.md) and [`memory.md`](./memory.md).
