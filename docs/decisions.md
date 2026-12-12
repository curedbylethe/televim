# Key Decisions

## Default key file and legacy key migration

New profiles store the encrypted session and its random 32-byte key in files
under the profile directory. A configured passphrase or explicit key file still
takes precedence. When a derived key file is absent beside an existing session,
the app reads the legacy `televim` / `file-key` entry and copies it with
create-new semantics before opening the session. Missing or unreadable legacy
keys do not create a replacement file, so the old session remains recoverable.
The keychain entry remains in place. This avoids repeated macOS identity prompts
after a key has migrated while keeping first-launch migration bounded.

Each entry is a decision and the reasoning behind it. They move verbatim from
the file this repository used to keep them in, because a record of reasoning
loses its value the moment it is paraphrased. The rules that follow from them
are in [`../AGENTS.md`](../AGENTS.md).

- **Why `bring_up` does not sign in:** signing in needs a code Telegram has just
  sent and, when the account has one, a two-factor password only the reader has,
  and both are answered while the screen is up — so a bring-up that blocked on
  them would either hold the first frame until a datacenter answered a question
  nobody had been asked yet, or write a session its owner had no part in
  choosing. It builds the client, asks `is_authorized`, and reports either way:
  `Event::Ready` with no account is a machine with no session, and the panel opens
  the sign-in field for it. Two consequences are deliberate. `Ready` no longer
  implies an account, so every caller treats it as "you are in" and
  `account: Err(String::new())` is the one value that means "there is nothing to
  read yet" rather than "a read failed". And a bring-up failure narrowed: it is
  now only "the client could not be built" or "the chat list could not be
  fetched", because a missing phone is no longer something bring-up needs.
- **Why logging out rebuilds the client:** the update feed is single-shot. The
  framework's relay hands its receiver to a subscriber once (`UpdateRelay::take`)
  and nothing puts one back — not a sign-out, not dropping the subscription — so a
  second `subscribe_updates` on the same client refuses with
  `UpdatesAlreadySubscribed` before it touches the network. A sign-out that kept
  the client would leave a reader who signs back in with a live-looking window
  that never receives another message, and the fault would surface long after the
  act. So `Event::LoggedOut` drops the `Arc` — which is what ends the old pump,
  because the relay aborts with the client — and asks bring-up for a fresh one,
  whose `Ready` carries `Err(String::new())` and installs the signed-out screen and
  the sign-in field together. `State` holds the `Config` and the channel, so the
  respawn needed no change to `apply`'s signature. The same event drops a
  passphrase typed at the prompt: it unlocked the account that left.
- **Why the sign-in surface is an overlay and not a `Pane` variant:** `Pane` is
  `Copy`, and its lifecycle belongs to the layout — `set_focus` closes the
  profile, `Tab` and `Ctrl-w` walk out of the right-hand column — while a flow in
  progress holds `String`s and has to survive every one of those. So
  `App::signin: Option<SignIn>` is intercepted ahead of the pane walk, the same
  place `Mode::Confirm` and the `:` completion are intercepted, and neither `Pane`
  nor `AccountState` grew a case for it. `AccountState`'s fourth case would have
  been redundant besides: the account's card already says `not signed in` and
  names `:signin`.
- **Why the session file is written atomically:** a session file is a permanent
  authorisation key, and a plain `fs::write` over it is a window where the file on
  disk is the *new* session truncated to however many bytes reached the disk — a
  kill, a full disk or a closed terminal in that window leaves a 0-byte file that
  the next launch cannot tell from a real one. So `FileStore::save` writes to a
  sibling temp (`<file_name>.<pid>.tmp`), restricts it to `0600` *before* a byte is
  in it, and `fs::rename`s it over the target: the target only ever appears as a
  whole file, replaced by a finished one, so a kill mid-write leaves the previous
  session or no session and never a partial one. The temp is a sibling rather than
  a scratch directory because a cross-filesystem rename is not atomic and degrades
  to a copy, and it is tagged with the process id so two processes sharing a
  session path do not write the same temp. Renaming rather than writing in place is
  also what keeps the mode: the target inherits the temp's inode and the
  permissions it was restricted to instead of being a fresh file behind the umask.
  What is written is the sealed envelope (see the entries below), so this is now
  ciphertext being kept whole.
  A failed write removes the temp, since a half-written one is not a session file
  and nothing else would clean it up. It is `std` only — no temporary-file crate,
  no dependency, and nothing to audit beyond four calls.
- **Why a corrupt session is discarded at bring-up and the store is not asked to
  reset:** the store's contract is to *report* corruption rather than paper over it —
  `a_truncated_snapshot_is_reported_rather_than_reset` in `session.rs` is the test
  that holds it, and a store that silently dropped what it could not parse would be
  a store saying a session is gone when it is not, which is the one thing a
  credential store cannot afford to get wrong. So recovery is the app layer's
  decision: `bring_up` resolves `session_store(cfg)` *once*, probes it with
  `discard_corrupt_session`, and hands that same value to the client, so a reader
  cannot be told their session came from one store while a different file is the
  one being cleared. Only `SessionError::Corrupt` is recovered. `Load` and
  `Unavailable` stay fatal, because a store that could not be *reached* is a
  failure of the machine rather than bytes to throw away, and a sign-in prompt
  would be offering an answer that could not work — that reader is better served by
  the `offline:` line that names what happened. The answer they do get is a
  persistent status sentence, sent as `Event::SessionDiscarded` **after**
  `Event::Ready`: `Ready`'s sign-in path clears the status line, so a sentence sent
  first would be overwritten before it was ever drawn, and the one account of what
  happened to the session they were signed in with has to survive a minute.
- **Why the session file is an envelope, and why `VERSION` stays 1:** a session
  file holds a permanent authorisation key, and at `0600` it was still readable by
  anything running as the reader, any backup, and any disk image. So `FileStore`
  seals what it saves: `TVIM1 | salt(16) | nonce(12) | ciphertext | tag(16)`,
  AES-256-GCM-SIV, where the magic and the salt are bound as associated data so
  that editing either fails the tag instead of silently changing the key
  derivation. The salt is the Argon2id salt for a passphrase and is carried but
  unused for a keyring-held key, so the layout is one layout whichever key source
  made the file. The magic is how a legacy file is told apart *before* any parsing:
  plaintext is JSON and begins with `{`, which can never be `T`. That is the
  reason for an envelope rather than a version bump. `SessionData::VERSION`
  stays `1` — the JSON inside the envelope is byte-for-byte what it was — because
  a bump would make every reader's existing file fail the version check on the
  first launch after upgrading and log them all out, which is exactly the failure
  `VERSION`'s own docs exist to prevent. The `0600` and the atomic rename are kept:
  they now protect ciphertext, as defence in depth. `save` also opens what it just
  sealed before writing it, because a provider that sealed under a key it could
  not hand back would turn a good session into a file nothing can read. The
  Argon2id cost defaults to `m` = 19 MiB, `t` = 2, `p` = 1 (`KdfParams::default`);
  it is configurable, but the envelope does not record it, so a file opens only
  under the cost it was sealed with.
- **Why encryption at rest is not a toggle:** `FileStore` seals every write, and
  there is no `encrypt_session` switch and no `EncryptedFileStore` wrapper over it.
  A switch would be a second, plaintext write path, which is the exposure the
  envelope exists to close and which the next bullet rules out; a wrapper would be
  a second layer over behaviour the store already has. Plaintext is only ever
  *read*, once, from a file an older build wrote, and the reader is told so: the
  status row says `Event::SessionResealed` after `Ready`. What a reader can tune is
  the Argon2id cost (`session_kdf_memory_kib`, `session_kdf_passes`,
  `session_kdf_lanes`), bounded at load so a typo is neither trivial nor unbounded.
  The envelope does not carry the cost (`VERSION` and the magic stay as they are),
  so it applies to sealing only: a file sealed under one cost fails to open under
  another as a `Load` error, the same refusal as a wrong passphrase.
- **Why migration copies the snapshot and never touches the live session:**
  `:export-session <path>` and `:import-session <path>` move the stored
  `SessionData` between the configured store (`FileStore` or `KeyringStore`) and a
  sealed file, composed in `app` from the public `SessionStore` trait. The auth
  key lives inside that snapshot (`DcOption.auth_key`), so a copy preserves it and
  nothing extracts, rewrites or stores it separately. No framework API snapshots
  the *live* `StoreSession` (`session_handle` stays `pub(crate)`) and none is
  added: the stored copy is what the next launch reads, and a client that holds
  the live session is neither paused nor read. Import checks the account before it
  writes: a snapshot of another account, or one that does not say whose it is while
  an account is known, is refused with the destination untouched; signed out, any
  snapshot is taken. It asks `y/n` first because it overwrites the store, and
  then re-runs bring-up as `:retry` does. Neither command deletes anything — the
  keyring is delete-only — and the path is required, since the configured file is
  where the session already is.
- **Why accounts get slots and why the legacy names stay canonical:** a second
  account on the same machine would otherwise read, overwrite or delete the
  first's session, drafts, history and media — the four artefacts whose names
  took no account argument. So `accounts::slot_paths` resolves all four from one
  `AccountSlot`: `Legacy` is the layout every install already has, and `Id(id)`
  is an account added after the index existed. The split is the migration, and
  it moves nothing: **the first account never gets a `session-<id>` fork or a
  suffixed file** — its bytes stay under `session`,
  `televim.drafts.json`, `televim.history.json` and `televim.media`, which is
  what lets an existing install upgrade with no prompt, no rename and no
  sign-in. The tag is the other half of that: reading the existing
  `televim.media` directory under a new account's label would clear it, because
  `MediaCache::open` wipes a directory written for a different account, so the
  legacy slot keeps the phone the install already writes. An id slot's
  four names take the id — `<stem>.<id>.*` for the files and the media
  directory, `.<id>` before a configured session file's extension, and
  `session-<id>` in the credential store — and that is the only place the id
  enters a name. The tag rule is one sentence, in `AccountSlot::label`: the
  legacy slot keeps the configured phone, an id slot is its decimal id. The
  tags stay authoritative and the index does not: a missing, corrupt or
  unknown-version `accounts.json` means "no hint" and opens the legacy slot,
  and the index is written only after a `Ready` names an account, and only
  when a field changes — a hint is not proof of who is signed in, so a slot
  with no session still opens the sign-in surface. The keyring's `file-key`
  entry stays one entry shared by every slot, because it is the key source
  rather than an account's bytes; a reader who relied on it is asked at the
  next launch after `:passphrase`, as [`known-gaps.md`](./known-gaps.md)
  records.
- **Why adding an account detaches locally instead of logging out:** the update
  relay is single-shot, so a second account cannot share the client the first one
  is on — it needs a bring-up of its own — and `auth.logOut` would revoke the
  session the reader asked to keep. Detaching is therefore delete-nothing and
  re-point, not the destructive `Ready { account: Err(String::new()) }` path:
  `State::detach_account` flushes the drafts once, while the file still names the
  account, drops the client `Arc` and its relay, clears the screen's per-account
  state, keeps the typed passphrase, and sets `switching`. Every one of the first
  account's files stays where it is, and the forgetting a signed-out `Ready` does
  — the same forgetting `apply_logged_out` does — is guarded while `switching`,
  because the session that is missing is the new one that was never there and
  the files it would clear are the first account's. A history write already in
  flight when the detach happened finishes into the first account's own file,
  because the write holds its own `HistoryFile`. The new slot is minted from the
  snapshot's own account id, which is why a completed sign-in has to record the
  account in the session it stores: `Target::Fresh` writes that session at
  `Id(id)`'s target, then writes the accounts index with `active = id`, and an
  index write that fails takes the session back out, because a session no launch
  can find is a reader signed in to nothing. The index is a hint and the tags
  stay authoritative, so a slot with no session still opens the sign-in surface
  like any other. Cancel is the same store and paths restored rather than a
  recovery: `Action::LoginCancelled` hands the first slot back to `adopt_slot`
  and brings it up, and that is why `Esc` at the phone step now queues the cancel
  — before, only the code and password steps did, and a second sign-in abandoned
  at the phone left the side holding the client waiting for an answer that never
  came.
- **Why the picker reuses the detach instead of signing out, and why a row carries
  its id:** a switch has exactly the shape of adding an account — nothing is
  revoked or deleted, the client and its single-shot relay go, the screen forgets
  what belonged to the account, and the next `Ready` re-points — so signing out
  would revoke the session the reader asked to keep and delete the local one to
  reach an account that is already on disk. Keeping one `detach_account` over an
  `Opening` means the draft flush, the place capture, the `is_switching` guards
  against the signed-out `Ready`'s forgetting, and the cancel path exist once;
  `add account` passes `Fresh` and the picker passes the slot
  `AccountsIndex::slot_of(id)` resolved, refusing an id the index does not hold
  rather than inventing a slot from it. The row travels with its id rather than
  its position because the card is rebuilt from an index that can change underneath
  it, and the chat list's by-id rule applies to a row too. What is stored is the
  account the `Ready` names, resolved through the index (falling back to `Id(id)`
  only when the index has no entry), never the id the row requested, so a stale
  row cannot move the run onto an account it did not open.
- **Why the file key comes from the environment first, the keyring second, and
  nowhere else** (**superseded** by *Why the key source order is now configured
  passphrase, then a key file, then the keyring* below): the order is `TELEVIM_SESSION_PASSPHRASE` (or `session_passphrase`
  in the configuration, which the environment wins over), then a random 256-bit key
  kept in the OS credential store (`service "televim"`, `account "file-key"`, beside
  the `"session"` entry), created on the first save; with neither the session is
  not read or written. The passphrase is first because `FileStore`'s reason to exist
  is a machine with *no* credential store — a headless box, a container, CI — and a
  keyring-only design would strand exactly those readers; an environment variable
  works everywhere and needs no new surface. **There is no plaintext fallback.**
  A silent fallback would reintroduce the exposure this order exists to close, so a
  reader with no key gets the `offline:` sentence instead: `the session file is
  encrypted and no key is available: set TELEVIM_SESSION_PASSPHRASE or make the OS
  keyring available (…); the file was left as it was`. **A launch-time prompt
  now follows that sentence**: see *Why the passphrase may now be typed at launch*
  below, which supersedes the earlier decision not to have one. The second
  `offline:` sentence
  is for a key that exists but is wrong: `could not read the stored session: could
  not decrypt the session: wrong passphrase or key, or the file was modified; check
  TELEVIM_SESSION_PASSPHRASE or the OS keyring; the file was left as it was`. A
  third is for a file the operating system will not read at all — a permissions or
  I/O problem, no key involved: `could not read the session file: …; check the file
  and its permissions; the file was left as it was`. It names neither the
  passphrase nor the keyring, because neither is what the reader can fix. A blank
  passphrase is no
  passphrase — an empty `TELEVIM_SESSION_PASSPHRASE=` is what an unset template
  variable looks like, and deriving a key from it would encrypt the session under
  nothing. The environment variable is preferred to the configuration key because a
  file is a second place the secret rests. The store and its key source are
  resolved afresh at every bring-up (launch, `:retry`, auto-reconnect, sign-back-in)
  and cached nowhere (**superseded** by the new order below: the keyring and
  key-file providers cache their key for the process, and the app shares one
  provider between the session and history): a cached key is a longer-lived secret, and a passphrase
  changed in the environment is read on the next `:retry`. The profile card names
  the result as `encrypted file <path>`, so a path is never read as a plaintext
  one.
- **Why the key source order is now configured passphrase, then a key file, then
  the keyring** (supersedes the *environment first, keyring second, and nowhere
  else* order and its *cached nowhere* sentence above): the key file sits between
  them because it answers the case neither existing source did well — a reader
  whose macOS keychain prompts on every unsigned rebuild, and a headless reader
  who does not want a passphrase typed or stored. The source order is a configured
  passphrase, then `session_key_file` (`TELEVIM_SESSION_KEY_FILE`), then the
  keyring's `file-key` — but a configured passphrase and a key file together are
  refused at startup with one sentence naming both, so the order applies only
  when at most one of the two is configured. They are two answers to one
  question, and silently preferring one would leave the other looking effective.
  A blank passphrase is absent.
  `session_path` plus `session_key_file` makes zero OS credential-store calls;
  `session_key_file` alone only keys the history cache, because the session
  target still decides whether the session uses a key file and a keyring session
  must remain allowed. The key file is 32 raw bytes from the OS CSPRNG, created
  on first seal with `0600` on Unix, cached for the process, and never
  overwritten; a group- or other-readable file is repaired to `0600` or the
  launch refuses with `Unavailable`. Windows has no mode; the profile ACL is the
  protection. The keyring remains the default and the key file is opt-in.

  **The tradeoff:** the key rests beside the ciphertext, protected by `0600` and
  full-disk encryption instead of the OS credential store. A process running as
  the same user can read it, and so can a backup that captures the key file with
  the session files. The keyring is stronger against an attacker who copies
  files but cannot run as the reader; the key file is the practical answer to a
  keychain that prompts on every rebuild or a headless box with no Secret
  Service. Neither is universally safer, so the docs state the tradeoff rather
  than claim one.

  **Precedent:** Telegram Desktop keeps its local key in `tdata/key_data`, and
  Telegram for macOS keeps the Postbox key in `.tempkey`; neither uses the login
  keychain for the MTProto auth key. That is a precedent for a key beside the
  data, not a claim that either client is more secure. Both have a stable code
  identity; televim's unsigned ad-hoc cdhash changes per build, which is why the
  keychain asks again after a rebuild and a key file does not.

  **Migration and lifecycle:** a keyring-sealed session cannot open under a newly
  configured key file. First enable costs one sign-in, and there is no automatic
  re-seal. Move the key file and its session files as a pair; the key file alone
  opens nothing, and a session file without its key opens nothing. Sign-out
  leaves the key file, as it leaves the keyring's `file-key`, and `:passphrase`
  is not a supported combination with it. Rotation is manual: sign out, remove
  the session and key file, relaunch, sign in. A missing or short key file is
  `Load`; an unreadable one is `Unavailable`; neither is `Corrupt`, because
  `Corrupt` clears the store and stays reserved for a damaged session payload.
  Key-file trouble does not offer the passphrase box: `accepts_passphrase` is
  false for the provider, so a key file cannot silently fall back to a secret the
  reader did not configure.

  **Performance note:** the session file and history cache share one
  `KeyProvider` per process. A passphrase provider reuses one Argon2id salt and
  may re-derive when the two files' salts alternate; that is a performance cost,
  not a correctness change. The key file and keyring use the zero salt and do not
  re-derive.
- **Why the passphrase may now be typed at launch** (supersedes the earlier "there
  is no interactive prompt"): that was deferred for want of a prompt kind, a widget
  and a design pass, and all three now exist. When bring-up finds the session file
  without a key, or with one it refuses, it still ends at the `offline:` sentence
  and then opens a question over the right column (the chat list stays on the left,
  titled `· cached`); the bar below it is a concealed `Passphrase` line with no
  Normal mode. `Esc` leaves the session locked and the sentence stands; `:unlock`
  asks again. Four rules keep it from reopening what the file rules closed. **The
  typed passphrase is memory only:** it is held in a `Zeroizing` string in the
  network state, put ahead of the configured one for every later bring-up in that
  process, replaced on the next try and dropped with the process; it is written to
  no configuration, profile or file, and the `Action` that carries it prints as
  `Secret(<redacted>)`. **A wrong one writes nothing:** the file is opened by the
  same read-only bring-up as ever, so the refusal is the file's bytes unchanged and
  the question again. **Environment and configuration still win when they work:**
  the prompt is a fallback and a retry, never the default; a configured key that
  fails also asks (the refusal then reads `that passphrase did not open the session
  file; the file was left as it was`, the design's sentence). **The history cache
  follows the typed key**, since it is sealed under the session's own.
  `:passphrase` changes the passphrase of an open session file: a `y/n`, the new
  passphrase twice (a typo would lock the file; a mismatch changes nothing and
  restarts the entry), then the current file is opened with the current key, so a
  key that does not open it writes nothing at all. The session is written first,
  atomically, and the history cache is re-sealed in place after it: the cache can
  be rebuilt from the wire and the session cannot. The OS keyring entry is left
  alone, since the OS owns those bytes and other files may depend on it; a reader
  whose old passphrase was set in `TELEVIM_SESSION_PASSPHRASE` or
  `session_passphrase` is told to update it, and one on the keyring is asked at the
  next launch. The command is refused while the session is locked and where no
  session file is configured.
- **Why a file that will not open is `Load` and is never discarded:** an envelope
  that does not open — the wrong passphrase, an unreachable keyring, a modified or
  truncated file — is `SessionError::Load`, which is fatal to bring-up and ends at
  `offline:`; a key source that cannot be reached is `Unavailable`, the same way,
  and a file that exists but cannot be read (`fs::read` failing for any reason but
  not-found) is `SessionError::Read`, again ending at `offline:`. None is `Corrupt`. `discard_corrupt_session` answers `Corrupt` by clearing the
  store, so mapping a typo in a passphrase to `Corrupt` would delete a good session
  over a keystroke. Only a legacy plaintext file that fails the JSON or version
  checks is still `Corrupt`, as it always was. The cost of the rule is that a
  reader who has genuinely lost the passphrase must remove the file by hand and
  sign in again; the sentence says the file was left as it was, because the thing
  they will fear is that it was thrown away. `:retry` re-runs bring-up, so fixing
  the variable and typing it is enough.
- **Why the wipe is best effort and says so:** a plaintext file from an older build
  is encrypted on its first `load` (migrate-on-load). The ciphertext replaces it
  atomically, and only then is the old inode — opened *before* the replace, because
  the replace unlinks it — overwritten with zeros and synced, and any stale
  `<file_name>.<pid>.tmp` sibling wiped and removed; `clear` zero-fills before it
  unlinks. Wiping before replacing was rejected, since a crash between the two steps
  would leave neither a session nor anything to recover. The wipe is a best effort
  and not a guarantee of unrecoverability, and the docs do not claim one. SSD wear
  levelling remaps writes, so the overwrite can land in a different cell than the
  original; a journaling or copy-on-write filesystem can keep the earlier blocks; a
  snapshot or a backup holds the file as it was. The pre-migration wipe is
  Unix-only, because it depends on holding the old inode open across the rename,
  and a rename over an open file is not reliable elsewhere, so on Windows the legacy file is replaced and
  not overwritten. A migration that cannot finish (no key, a read-only directory)
  never fails the load: the legacy file stays as it was and the next load or save
  tries again. A session that was ever stored in plaintext should be treated as
  exposed to whoever could read that disk, and the reader should sign the device out
  of Telegram if that matters.
- **The expanded AES key schedule is zeroized.** `FileKey` and the passphrase are
  wiped when dropped (`Zeroizing`), the ciphertext's plaintext buffers are
  `Zeroizing`, and `Debug` for each is redacted. The cipher's own state is wiped
  too: `aes-gcm-siv`'s `zeroize` feature clears the intermediate keys it derives,
  and the `aes` crate's `zeroize` feature clears the expanded round keys when the
  cipher drops. `aes-gcm-siv` does not forward the second, so the workspace names
  `aes` to enable it. Measured cost on the stripped release binary: none at the
  byte level (6,455,248 B before and after on macOS arm64, where segments are
  page-aligned, so a few hundred bytes can vanish into padding). A residual
  remains: a key copied by value or spilled to a register or the stack before a
  `Drop` runs is out of reach. This protects against a log or a core dump read by
  accident, not against an attacker who can read this process's live memory, who
  could read the passphrase from the environment in any case.
- **Known limit: the keyring is delete-only from here.** `KeyringStore::clear`
  deletes the entry, and the store holds no key material of its own to wipe. The
  OS credential store owns the bytes it keeps, so what it does with them after a
  delete is outside this repo. The wrapper's own `AuthKey` values are zeroed on
  drop; the session mirror is grammers-owned and cannot be reached to wipe. What a
  sign-out does clear is checked by
  `clearing_a_used_session_resets_counters_peers_and_the_stored_copy`.
- **Why the chat-list fetch is retried three times, why the wait is the one
  history paging already uses, and why `:retry` is a command:** the launch fetch
  ran once, and one `?` turned a single transient refusal into a terminal
  `offline:` — while Telegram rate-limits a client that has been off for a while,
  so the first request after a launch is the one most likely to be refused for
  something that passes on its own. The loop is **bounded** at
  `CHAT_LIST_ATTEMPTS: u8 = 3` rather than open, because every attempt is another
  request against a session Telegram may have decided against, and a client that
  retries forever is a client that never says it is offline; three is the bound
  the two-factor password already gets, and it buys two waits. The wait is
  `backoff(&error)` — Telegram's own when it asked for one, the fixed `RETRY` = 5s
  otherwise — because a chat list refused for having been asked too often has
  exactly the same answer as a page that was, and a second schedule here would be
  one more constant nobody has measured. Both facts live in the pure function
  `chat_list_retry(attempts_used, &error) -> Option<Duration>`, so the bound is
  asserted without a client or a datacenter, in the same style as
  `a_fetch_that_failed_holds_every_direction_until_its_backoff_passes`. Automatic
  retry covers the launches the reader is not present for; the `:retry` command
  covers the ones they are, because a bound that can only be cleared by restarting
  the program is one a reader on a bad network pays on every launch. The two do
  not overlap — a `:retry` while a bring-up is in flight is refused with a
  transient status, so a manual attempt cannot double the budget into two loops —
  and only exhaustion still reaches `Event::Offline`. The retry is the **launch**
  fetch only: the same fetch after sign-in tolerates failure by design, because
  reporting it there would wipe the account the reader had just earned, so it is
  left exactly as it was. The sentence sits in the persistent `app.status`, the
  rank the `offline:` line holds and above a `flash`, rather than in one: a wait
  the reader was not watching is still a wait when they look back, and the
  sentence has to name the reason, the wait *and* the count for that to be
  something other than a silence — see the ranking decision below.
- **Why sign-in cannot report itself in flight without a client:** `waiting` is the
  panel's claim that a request is on its way, and it is a claim about something
  outside the screen: it puts `Checking… — the request is in flight` on the panel,
  makes a second `⏎` say so and send nothing, and leaves a reader no way to tell a
  slow answer from a request nobody is carrying. So it follows the *dispatch*, and
  `App::client_available` (default `false`) records whether there is a client to
  carry one — `net.rs` sets it on `Ready` and clears it on `Offline` and
  `LoggedOut`. Without a client, `submit_signin_field` flashes `not connected yet —
  the client is not up` and returns: the draft stays in the line, because a client
  coming up is not a reason to type it twice, and nothing is queued, because a
  queued login would fire on its own if a client appeared later and that is a
  sign-in attempt nobody asked for. Losing the client clears `waiting` for the same
  reason, and touches the draft not at all.
- **Why a first-party `telegram-framework` instead of `ferogram`:** The `ferogram` crate has a small contributor base and pins specific `grammers` revisions, which couples `televim` to an external maintainer's release cadence. By writing our own thin wrapper over `grammers-client`, we own the abstraction, keep the dependency surface minimal, and can tailor the API exactly to `televim`'s needs. The wrapper lives in `crates/telegram-framework` and is the only crate that touches `grammers`; `proto`, `domain`, and `tui` never see a `grammers` type.
- **Why `grammers` from crates.io rather than git:** this used to be the other way round, and the reason it changed is that upstream stopped tagging. The newest tag is `v0.8.0`; 0.8.1, 0.9.0 and 0.10.0 exist only on the registry, so a `tag =` pin cannot name the current version at all. The registry artefact is checksummed, is what upstream publishes, and a `rev` pin in place of it would make every consumer track `master` by hand to get a patch.
- **Why a peer with no bare identifier is skipped rather than given a number:** `grammers` reports none only for the account's own sentinel peer, and the account's real user identifier is only ever disclosed by asking Telegram for the account's own user. Substituting a constant would put a number in the chat list that addresses no conversation, so the conversation is dropped instead. It is unreachable for anything Telegram named — a received peer is a user, a group or a channel, and only `InputPeerSelf` yields the sentinel — and `every_real_user_keeps_its_identifier` in `updates.rs` is the test that would catch it becoming reachable, because the skip would then swallow real conversations in silence. `Client::fetch_account` is that call, and it does not change the skip: naming the account is not filing a conversation under it, and Saved Messages still has no bare peer to file it under.
- **Why the right-hand column is a `Pane` and not a third `Focus`:** `Focus` says where a keystroke lands, and being on the line is what makes it in insert mode — it is about the *line*. What the right-hand column holds is a different question, and a contact profile is the same question with a different answer, so folding it into `Focus` would make one enum mean both "which pane" and "what is in this one". Two axes means every existing `Focus` arm keeps working, the layout and the focus ring are untouched, and a contact profile is later a `ProfileId` and nothing else. The bill is four sites that read the focus and assumed the column held a conversation — the hint row, the mode label, the status bar's style, and each panel's border — and all four read the pane now. That is the argument for doing the split once: those are the four arms a third `Focus` variant would each have grown.
- **Why the profile has its own highlight:** `App::vim`'s total is the conversation window's length, and `VimState` is one value. Driving two lists from it means each one's row count stands in for the other's, and neither test fails on its own. `VimState` knows nothing about what an item is, which is what makes the second value free.
- **Why a `:` line never completes a shortcode:** the completion is for the reader's *own text*, and a command line is not that — `refresh_completion` requires a buffer, so a `:` line is out before the catalog is consulted. This is worth stating because the catalog would otherwise decide what a command does: it holds `seedling` and `seven` but no `settings`, so a `:settings` that reached it would work by the catalog running out. `a_command_line_never_completes_a_shortcode` is the test, and it is a test of a reason rather than of an output.
- **Why the update position is recorded by an explicit call:** `grammers` 0.10.0
  stopped writing it when the stream is dropped, because asking for it is `async`
  and a destructor cannot await. The position therefore moves to
  `UpdateSubscription::finish`, which the update pump calls once it has read the
  feed to its end. A feed dropped without it persists a position behind the one it
  reached, and the next launch resolves the gap by replaying updates the reader
  has already seen.
- **Why `VimState` and `char_motion` are two things:** `VimState` moves a cursor
  between the items of a list and knows nothing about what an item is;
  `char_motion` moves a position *within* one item's text and knows nothing about
  the list. A selection needs both at once, and a type that did both would be doing
  two things. For the same reason `domain::selection::Selection` answers only what
  is purely about a position — the character range, and which end is which — and
  `App::covered` answers "which messages" from the window's own order. The
  identifiers alone cannot: a placeholder for a send in flight is numbered below
  zero and sits at the *end* of the window, so a selection reaching one spans a
  different set of messages by number than by position, and acting on the wrong one
  deletes messages the reader did not select.
- **Why a status line ranks a confirmation above a selection above a search:** a
  confirmation is a question waiting for an answer and is over as soon as one is
  given; a selection is state the reader must not lose and is the one thing on
  screen whose extent is not otherwise visible; a search's label is state too, and
  a `flash` is not — so a refusal written while any of the three is up is a line
  the reader never sees. That is why an operation that finishes in Visual leaves
  Visual, and why a prompt carries the count of what it left out instead of
  flashing it.
- **Why a deletion of many messages is several requests:** Telegram caps
  `messages.deleteMessages` at 100 identifiers, and the pinned `grammers` passes
  `delete_messages` the whole vector rather than chunking it, so a longer
  selection is refused outright unless `telegram-framework` splits it. It does, in
  `delete_batches`, and waits `DELETE_BATCH_PAUSE` between the requests it makes:
  a burst of back-to-back bulk deletions is how a five-hundred-message selection
  becomes a `FLOOD_WAIT` and a half-deleted conversation. A batch that fails after
  an earlier one landed is `FrameworkError::PartialDelete`, carrying how much went
  through, because "deleted 200 of 250" and "failed" are different events and only
  one of them is actionable. Retrying the remainder is deliberately absent.
- **Why `r` in Visual mode is a refusal and not a reply:** two reasons, and they
  differ. A selection that is not inside one message has no quote to send —
  Telegram quotes a fragment of *one* message, and there is no wire representation
  for quoting five. And a quote of one message cannot be sent at all on the pinned
  `grammers`: `InputMessage` has no field for one, and the `input_reply_to` helper
  hard-codes `quote_text`/`quote_offset` to `None`. That is the upstream gap
  `~/.opencode/plan/pr-grammers-quote-support.md` is about. It is a refusal rather
  than a workaround because composing the quote as ordinary message text produces
  something that *looks* like a quote and is not, and the difference is visible to
  the person receiving it. It is not "reply to the cursor's message instead"
  either: a key that answered a different question than the one asked, while the
  screen said `-- VISUAL --`, would be worse than a refusal. The refusal is
  replaced in a follow-up once the upstream patch lands; the two wordings are
  distinct so a reader can tell which of the two applies. For the same reason
  `domain::utf16_len` — the UTF-16 offset conversion a quote needs — is **not**
  written yet: it would have no caller, and the whole point of having one is that
  there is exactly one thing to test.
- **Why an operation that finishes in Visual leaves Visual:** a selection's own
  note on the status line outranks a transient status, so a `flash` written while a
  selection is up is a line the reader never sees. `y`, `d` and `r` all return to
  Normal whether they worked or not, and a prompt carries its counts rather than
  flashing them.
- **Why a card is a `Paragraph` and not a `List`:** two things, and both are the
  same thing. A value wraps, and a wrapped value is **one row** the reader moves
  over with one `j` whose highlight covers all of its lines; a `List` selects one
  item, so it would need one item per drawn line — which makes `j` move a third of
  the way through a field. And a caret is a *cell within* a row, which
  `ListItem` cannot hold. So the reversed cursor row is patched onto the spans by
  hand, in the order `theme`'s module doc states, and the panel must not add
  `Wrap` on top: it wraps its own values with `wrap::wrap` and hands over finished
  lines, because the rows a value occupies are the geometry `j`, the highlight and
  the caret all count.
- **Why a caret is an overlay and not a cell of its own:** a cell inserted at the
  caret's position pushes the text after it along, and a card's values would jump a
  column every time the cursor landed on one of them — a column of a table that
  moves when you look at a cell in it. So the caret is a one-character *style
  range*: the character at its offset, re-styled. It matches the design's own
  stylesheet, where the caret is a `::after` pseudo-element drawn on the cell rather
  than a character in the stream. Only a position one past the end of a value has
  no character to mark, and that one takes a cell of its own, which is at the end
  of a value where a column of movement is invisible.
- **Why browsing shows a card and only confirming opens the conversation:** the
  highlight is a look, and opening a conversation is a fetch and a read marker, so a
  settle that opened the conversation would fetch and mark every chat the reader
  scrolled past. The card goes in the conversation's rectangle and the window is
  left as it was, which is also why browsing keeps focus on the chat list: `j` and
  `k` must keep moving the list. `Enter` on the list ends on the card's pane without
  going through `select_chat`, and clears the pending settle, so the settle cannot
  re-open the card and fire a second `FetchContact`. `Enter` on the card is the
  confirm, through the same path as choosing the chat from the list. A card for
  someone with no chat in the list lists the private chat and opens it, as
  `open_user` does, so the confirm always lands somewhere.
- **Why `h` does two jobs on a card:** it is a motion everywhere else, and the way
  back at a row's first cell. It is sound because a card is **one column of
  values**: there is no column to the left of the first one, so at that edge the
  motion is finished rather than the key having been repurposed mid-word. A reader
  with no way back has a stuck screen, which is worse than a key with a second
  meaning at its own edge. Pane navigation moved to `Ctrl-w h`/`Ctrl-w l` for the
  same reason `h` cannot be both a motion and a pane: one key in two places is a key
  a reader learns twice.
- **Why the design model is vendored into the repository:** it is the most faithful
  model of every screen — 20 drivable scenes and 123 frames, each verified at
  exactly 24 rows by 80 columns, with a generator that rebuilds the specimen from
  them — and it was living in an application data directory that is not a git
  repository.
  OpenDesign keeps its own store of UUID-named files, which is an *undo* history
  rather than a reviewable one: no branches, no diff on a screen, no pull request.
  So the repo is the versioned record and OpenDesign is the working surface, and
  `scripts/design-sync.sh` holds the two together with an explicit path map.
  The two hand-written frame sets it replaced had **3 commits against 129**,
  nothing referenced them, nothing measured them, and three of the eight already
  described a panel the code no longer shipped — a record nobody maintains is not a
  record.
- **Why the design model is not a reference implementation:** `televim-engine.js` is
  a third answer to "how tall is this message", beside `rows.rs` and `wrap.rs`, and
  nothing keeps the three in step. **When the engine and the Rust disagree the Rust
  is right.** A green engine run proves nothing about the binary: the behavioural
  source of truth is the Rust's own `TestBackend` assertions, and the engine is the
  *visual* one. `design/README.md` says so at the point of use, because the failure
  mode is somebody "fixing" the engine when the program is what moved.
- **Why the specimen is tracked even though its frames are generated:** it is a
  document, not a generated file. Its headings, ledes and notes are hand-written and
  the frame *bodies* inside it are written by `build-specimen.js`, so the prose is
  the reason it is in git and the generator is what keeps the frames honest. It is
  idempotent: run it and get no diff, and the committed specimen is already what the
  engine produces.
- **Why `anyhow` + `thiserror`:** `thiserror` for typed errors in `telegram-framework`, `proto`, and `domain`. `anyhow` at the `app` boundary.
- **Why `ratatui` + `crossterm`:** `ratatui` is the UI layer; `crossterm` is the terminal I/O backend. They are complementary.
- **Why `panic = "abort"`:** Reduces binary size and eliminates unwinding machinery. Requires explicit error handling throughout.
- **Why the message window is capped:** `domain::history::ConversationWindow` keeps a flat, bounded window of the messages the client has seen — a `VecDeque` capped at `CONVERSATION_WINDOW` — rather than one list per conversation or an unbounded buffer. The window exists so that an edit or a deletion can be matched to a message; capping it is what stops that from becoming the largest allocation in the process under a live feed. An event for a message that has scrolled out is not applied, which is the same answer the window already gives for a conversation it does not hold.
- **Why dropping a client stops the network:** the framework's `Client` owns the connection pool's runner task and the update relay, and aborts both when it is dropped. A detached task would leave the socket open until the process ended, and the relay would keep draining an unbounded channel nothing can read.
- **Why `gg` and `G` are the wrapper's and not the library's:** `vim-line` 7.7's
  motion table is `h l j k 0 ^ $ w b e W B E %`, and its normal mode answers
  everything else by switching mode, taking an operator, or deleting — so `g`
  and `G` fall out of the end of it. An unhandled key there is *dropped*, not
  refused, which is why they arrived as silence rather than as a message. They
  are two motions over the whole draft, which is the one thing the library has
  no notion of: its `0` and `$` are scoped to the caret's **row**, and nothing
  addresses the buffer. Both are kept, because they are not the same answer —
  a reader who has just pressed `gg` and then `0` means "and now this row", not
  "back where I was", and `zero_and_dollar_stay_on_the_caret_row_and_gg_and_upper_g_do_not`
  is the test that says so. `G` lands **on** the last character rather than past
  it, which is the library's own normal-mode invariant (`clamp_to_last_char`,
  applied to every motion it dispatches) and what `move_line_end` does for `$`; a
  caret one past the end is one the next `h`, `x` or `dd` would act on wrongly.
  They run in the line's own normal mode only, because in insert mode they are
  letters, and the wrapper's `pending_g` is spent by every key — including the
  `Esc` that returns before any dispatch happens, which is the one key that could
  otherwise leave a prefix standing behind a mode the reader had left.
- **Why `o` is the wrapper's and not the library's:** `vim-line` 7.7's normal-mode `o` moves the caret with `move_line_end`, which stops **on** the row's last character, and then inserts its newline there. The result is that the last character moves onto the new line (`hello` becomes `hell` / `o`). The fix is the one `gg` and `G` already use: `goto` takes `o` in the line's own normal mode and calls the library's `A` for the end of the row, which leaves the caret past the last character, where the newline belongs. The wrapper splices the newline itself. `open_below` does this, and `spike` pins the library's edit so that a fixed `vim-line` fails loudly. Only the plain `o` is taken; `O`, operator-pending and visual `o` keep the library's answers. `o` is not in the normal-mode hint row. It was already answered before this fix and never listed there, and the row is at 67 of 71 columns, so ` o: open` does not fit.
- **Why the input line is a wrapper rather than the crate:** `vim-line` never stores the buffer, so somebody has to apply its edits — and that somebody is where the decisions live that the crate must not be asked about. `Enter` (send) and `Esc` (two stages, nothing lost) never reach it, because its own answers differ by mode; `:` and `/` get insert only, because a newline in either is a submission nobody asked for. The wrapper also snaps every position to a character boundary — the cursor around every key, and every index an edit carries on its way into the string — then widens a delete to the grapheme cluster that index falls in, and refuses the byte-counted motions *behind an operator* on non-ASCII text, because two of the crate's behaviours split multi-byte characters and this binary sets `panic = "abort"`. That is the only place a motion is refused: elsewhere a motion can only move a cursor, which is re-snapped before anything can slice on it.
- **Why a ZWNJ is a word break and a row break, and stays on the row:** U+200C separates the parts of a Persian or Urdu compound such as `کتاب‌ها`, which a reader hears as two words. `domain::vim::is_break_char` makes it a word boundary beside whitespace, and `tui::wrap` breaks a row after it, using the same predicate. It is kept on the row it ends rather than dropped as whitespace, because it is zero-width content, in both wrap modes. A break after a ZWNJ never falls inside a grapheme cluster: `a_row_is_never_cut_inside_a_cluster` runs with ZWNJ texts in its loop, and the whitespace scan steps over whole clusters, so a space glued to a ZWNJ is not split from it. The input line's own word motions are not changed, and that residual is recorded in [`known-gaps.md`](./known-gaps.md). No design artifact: the change makes no visual decision.
- **Why drafts are per conversation:** a draft belongs to the conversation it was
  typed in, so leaving one parks its `LineEditor` on `App` under the outgoing peer
  id and selecting a chat restores it — no words cross between readers, and
  re-entry finds the bar as it was left. It is a `tui` view-state map keyed by
  peer id, like `read_receipts`, not a `domain` history structure: `domain` keeps
  one flat message window and no per-conversation list, and a store that must
  reach disk would have to live in `app`, which owns the configuration path
  (AGENTS.md dependency rule) — so the map stays in `tui` and the file lives
  in `app`. It has no fixed cap, because evicting a live draft to
  satisfy one would lose the reader's words, the failure the feature exists to
  prevent; instead an entry is dropped when its draft becomes empty, so the map
  holds only peers with text in the bar. A parked line retains its reply or
  edit subject and restores it when its conversation opens. Across restarts the
  file keeps text as `(peer id, text)` pairs and subjects under a separate key
  in `televim.drafts.json` beside the configuration. Every loop pass snapshots
  the parked map plus the live line and rewrites changed data through an atomic sibling-temp
  rename at `0600`, so a kill loses at most one 250 ms tick (and a kill in
  the pass after a send resurrects the sent line, accepted). The file carries
  `cfg.phone` as its account tag and a launch for another account discards
  it; signing out removes it. The file carries a version: older files load and
  receive the current version on their next save, while newer files are not
  loaded, overwritten or removed. The same file carries the outbox read marks under
  a `read` key (omitted when empty): the 32 most recently moved peers, as an ordered
  array of pairs oldest first so a restart keeps their recency, restored
  only monotone (a stored figure never lowers one held), and forgotten in memory
  as well as on disk at sign-out, so a message sent last session flips to
  `[read]` on the next live receipt.
- **Why a read position is recovered from the chat list as well as from live receipts:** the live receipt is the only signal that moves a mark while the app is running, and Telegram sends it to one active session at random, so a session can be the one that never hears it. The chat list already carries each dialog's outgoing read position (`read_outbox_max_id`), which the server keeps regardless of which session was listening, so a fetch of the list is a second, authoritative route to the same figure. The two feed one record through the same monotone `note_read`: a stale list cannot take back a reading a live receipt has shown, and a fresh receipt cannot be undone by an older list. The list does not clear unread counts, because a position is a reading of this account's messages by the peer, not this account's own read marker, and the local clear stays tied to Telegram accepting a `ReadMarked`. The recovery runs on bring-up only, not on a timer, because the list is fetched only there and a poll would spend round trips on a figure that changes rarely. The rule is the same one drafts use, so the list's marks ride the same persisted window: a list refresh stamps a mark only when it moves it, and within a session it walks the list oldest first, so the newest conversation's mark is the one the 32-peer window keeps. The persisted window keeps that recency across a restart.
- **Why the measurement harness is an `[[example]]` and not a binary or a test:** `cargo build --release` does not build examples, so a harness that is one cannot reach the shipped artifact, and `app` is bin-only so its own event loop is unreachable from `app/tests` anyway. An example is also the only vehicle that needed no change to `[profile.release]`, which is load-bearing for the binary-size budget and out of bounds for measurement work. The fixture is built through `tui`'s public API rather than its `#[cfg(test)]` sample data because that data is invisible to every dependent crate: a harness that compiled only under `cfg(test)` could not be measured as a release build.
- **Why RSS is read in-process rather than by a profiler:** neither `valgrind`, `heaptrack`, nor `hyperfine` is installed on the development host, so a harness that required one could only be run in CI. Reading the process's own resident size — `proc_pidinfo` on macOS, `/proc/self/status` on Linux — is the kernel's number for this process rather than a profiler's estimate, needs no dependency, and makes the harness a build target rather than a machine with tools on it. `valgrind --tool=massif` is still used automatically where it exists, and the choice of source is recorded in the report so two hosts' figures are not silently compared. The cost is that the macOS figure carries the VM's page-in schedule with it — one run in fifteen lands near 1.5 MB rather than 3.4 MB, with all five samples inside a run agreeing exactly — so a threshold taken from it alone would report the OS rather than the program. The noise floor is recorded so that is visible before anyone draws one.
- **Why the harness records both a within-run and a cross-run spread:** the two answer different questions and only one of them is about this program. Within a run the samples measure the process settling; across runs they measure the machine the process started on. Quoting the first as the noise floor would understate it by a factor of two, and a threshold drawn from it would fire on the host.
- **Why the memory budget runs off ordinary pull requests:** the memory run was 119 s of a 4.8 min median across six recent successful runs, and what it would say on a shared runner is mostly about the runner: the latency bands are calibrated per host. On `ubuntu-latest` the check has never enforced anything — the only committed baseline is `darwin-arm64`, so `check.py` prints "not enforced" and exits zero — which makes the job a recording run until a `linux-x86_64` baseline is committed. The scripts therefore run in the `release` job, which is gated to a push to `main`, on the nightly `17 3 * * *` schedule, and on a pull request labelled `memory`, where it delays no one's review. The launch count stays at five: three would leave two warm samples against the band's calibration on four. Detail in `docs/memory.md` (*The CI invocation*) and `docs/testing.md` (*CI Pipeline*).
- **Why the release build left the pull-request path:** the two halves of the old job had no dependency between them — the lint five and the release build plus budget shared nothing but a runner — so serializing them made every pull request pay for both. Splitting them lets the lint half finish while the release half builds; the release job builds the binary and both measurement examples in one invocation, then runs the driver with the build skipped, so the second pass over the same sources is gone.
- **Why the idle RSS is reported as three figures and not one:** no candidate process is a connected session under load. The harness holds 60 chats and a fully drawn screen but none of the network half; the shipped binary is the whole program but with an empty chat list; and the same binary launched credential-free with a sealed seeded 60-chat cache draws the list offline, which is the loaded program without a client. Averaging them, or picking one and calling it the measurement, would produce a number that describes no process that exists. All three are recorded and each says what it leaves out; a connected session with fetched history has not been taken.
- **Why the timing probes are gated on an environment variable rather than a flag:** adding a flag would add a user-visible surface to satisfy a measurement, and the probes' cost in an ordinary run — one `var_os` per event and an `Option` that stays `None` — is smaller than the branch the loop already takes. They write to the log file beside the configuration, never the screen, because a `tracing` line written mid-frame lands on the display this program is in the middle of drawing.
- **Why no arena allocator is used:** measurement found no path where one pays. The render pass allocates per frame and every byte it takes is dropped at the end of that frame, so an arena would move allocation *within* a pass it cannot outlive — it cannot lower the 3.41 MB harness RSS or the 8.25 MB the shipped binary holds, because neither number is carried by the per-frame arena's contents but by the long-lived window, the chat list, and the terminal buffers. On time the margin is larger than the effect available: a frame costs 0.518 ms against the 16 ms input-latency budget, about thirty times over. And the plumbing does not close. `App::row_layout(&self) -> Vec<RowSpan>` (`tui/src/app.rs:2231`) is a public method on an immutable borrow, and `conversation::render(app, area, frame, layout: &[RowSpan])` (`tui/src/widgets/conversation.rs:52`) is public and takes its layout as a slice; giving either an arena means a lifetime reaching through both, into the widget API, for no measured return. That is the whole finding, and it is recorded rather than assumed: the candidate sites are the outer `Vec<RowSpan>` plus one `Vec<Range<usize>>` per windowed message (`tui/src/app.rs:2231-2295`), the per-frame `Vec<ListItem>` and title strings in `conversation::render`, `rows::reply_prefix`, called by the layout (`tui/src/rows.rs:680`) and again by the painter (`tui/src/widgets/conversation.rs:502`), and the fetch/translate triple `Vec<Message>` path (`telegram-framework/src/history.rs:172`, `proto/src/history.rs:151-164`, `domain/src/history.rs:182-192`). The arena owns none of them. MTProto decoding, the largest allocation anyone might name, happens inside `grammers` and is not this workspace's to change. An arena does not fix fragmentation or cache behaviour either, and the harness cannot see either — so a future profile that shows a fragmenting heap is the thing that would reopen this, not a preference for bump allocation.
- **Why the global allocator is the system allocator:** measurement left nothing to buy. The alternatives were `tikv-jemallocator` and `mimalloc`, and against the ceilings they are already inside with room: the stripped release binary is 5,610,320 bytes against < 15 MB, and RSS at idle is 3.41 MB for the harness and 8.25 MB for the shipped binary against < 50 MB — two to three times of margin on each, so a candidate would have to give some of it back to be chosen. Neither the runtime nor the workload is the one those allocators are for: the runtime is a single-threaded current-thread `tokio` plus one reader thread, and what they target is many threads allocating against a fragmenting heap, which this is not. And the choice could not be measured here: macOS RSS moves by roughly a factor of two between runs with no code change, so a candidate's delta on this host is inside the noise rather than a result. `std::alloc::System` is the one choice that is the same on macOS, Linux and Windows and needs no C toolchain on any of them, which keeps allocator selection consistent across targets (AC-16); the memory baseline still covers only darwin-arm64. A bundled-jemalloc build is a different story on each. The declaration that would have wired this — `tikv-jemallocator` in `[workspace.dependencies]` — had no dependents in any crate and no entry in `Cargo.lock`, so it was a name in a manifest for a decision nobody had made, and it is gone rather than left to imply one. Were a `#[global_allocator]` ever warranted it would live in the composition root (`app/src/main.rs`), because an allocator is a property of the binary and a library that chose one would choose it for every dependent: the arena and allocator decisions belong at the composition root, not in a crate others link.
- **Why the micro-benchmarks use criterion 0.8.2 as a dev-only runner, not divan:** the suite's job is to compare, and criterion's saved baselines (`--save-baseline` / `--baseline`) express "this revision against that one" natively, so the revision leg rests on the runner's own baseline store, and in-binary groups cover two bench ids in one run. The alternative was `divan`, which builds faster and has a smaller footprint, but gives no standing compare story, so every comparison would need a harness written here. criterion is named only in `[workspace.dependencies]` and inherited by `crates/domain` and `crates/tui` as dev-dependencies, so no crate's `[dependencies]` carries it and a release build does not. Revisit if its build cost moves the binary-size band, which is the one measured cost that would argue for `divan`. Pinned in `Cargo.lock` like any other dependency.
- **Why a bench report is one JSON plus Markdown, medians with a 95% interval, and deltas and never a winner:** `target/bench-compare.json` is the artifact a claim cites, and the Markdown is the same numbers for a reader. Each bench reports a criterion median with the 95% confidence interval on it, and each comparison reports the delta and whether the two intervals overlap, so the reader sees the noise band rather than a single number. The report carries no `winner` field and no pass/fail verdict: slowness does not fail `make bench`, only a harness fault does, because a threshold drawn from one host's timings would fire on the host, the same reason the memory budget is per host. The two legs (in-binary and saved-baseline revision) share this one shape, so a claim cites one artifact either way.
- **Why RTL word order follows terminal behavior and visual reordering stays opt-in:** no mainstream terminal applies the Unicode Bidirectional Algorithm to displayed cells by default — not xterm, not alacritty, not kitty; wezterm carries `bidi_enabled=false`, VTE waits for `CSI ? 2501 h`, and Windows Terminal needs AtlasEngine and a setting turned on. The hazard is not the algorithm but the **shaper**: every terminal that renders Arabic or Hebrew at all runs HarfBuzz, CoreText, DirectWrite or Pango, and shaping reverses RTL runs. Logical emission is therefore right for **one run**: a single word is reversed once by the shaper and reads correctly, while visual emission reverses a second time there and scrambles it. It is not right for a whole line. Checked on kitty 0.49.2 (`scripts/rtl/kitty_shots.py`), the shaper reverses **each RTL run separately and a space ends a run**, so a two-word Arabic draft emitted in `terminal` order reads with its first word on the left. That is why `BidiMode::Words` exists: it reverses the word order and leaves each word's letters to the shaper, which gives the right reading order on kitty. `auto` selects `Words` on kitty and `Terminal` elsewhere; explicit `terminal`, `visual` and `words` values win, while an unknown spelling falls back to `Terminal`. It remains wrong to use `Words` on a terminal that reverses a whole line, because that would flip the words twice. terminal-wg's "explicit mode", `CSI 8 l`, tells a UBA-aware terminal that the application did the bidi itself, and it does **not** disable the shaper, so it cannot make visual emission safe either. `Visual` is the explicit escape hatch for terminals that shape nothing (xterm, alacritty), where the application's own permutation is the only reordering that will happen. Whole-line bidi detection remains rejected: bidi is a terminal setting, not an identity, and no probe of the far end survives tmux or ssh. Kitty is the narrow exception because its per-run reversing is shaper behavior, not a bidi setting. If kitty starts applying bidi to whole lines or gains a whole-line setting, remove the kitty arm; `bidi = "terminal"` is the escape meanwhile. What remains wrong by default is named rather than claimed: xterm and alacritty render RTL wrong; `Visual` does not join Arabic or Persian letters, because `Words` also leaves joining to the shaper; Rule L4 glyph mirroring is absent, and the default's correctness rests on the terminal matrix above rather than on any assertion in this repository — `ratatui::TestBackend` has no bidi and no shaper, so it can prove that a permutation reached the cells and cannot prove how a terminal drew them.
- **Why the bidi mode is one configuration key rather than a per-terminal setting:** the escape hatch is reachable through the same key surface as everything else in `app/src/config.rs` — `bidi = "auto"`, `"terminal"`, `"visual"` or `"words"`, `TELEVIM_BIDI` from the environment — read once at composition and handed to `tui` as a plain `BidiMode`, so the `tui` crate names no configuration type and `make boundary` still holds. `auto` resolves from the launch environment; an explicit value is **per machine, not per terminal**. An ssh hop keeps that explicit value and `tmux` multiplexes one value over every pane it holds, so a reader whose terminals differ cannot have both answers at once. Per-`TERM` is the v2 hook. Only the exact words `terminal`, `visual` and `words` select those explicit modes; an unknown spelling falls back to `Terminal`. Whatever the mode, only the **display** changes: the text that is stored and sent is never reordered. The caret is a style laid on the emitted cell whose index is its visual column, because kitty keeps a cell's background where it was emitted while it moves the glyphs, and the emoji popup anchors on the same cell (`LaidOut::visual_column`, counted one cell per cluster, not the string's width — `سلام` is three columns as a string and four cells as drawn).
- **Why the focused input bar hands `Words` rows over as stored (amends the `Words` entry above for the bar only):** the bar stands a `·` for every space while the line has the focus, so the caret has a cell to be seen in. Observed on kitty 0.50.0 on macOS 27.0.1, 2026-11-17, through `scripts/rtl/kitty_shots.py draft_two_words messages_terminal draft_and_messages` with no `televim.toml` and no `TELEVIM_BIDI`: kitty still reverses each right-to-left run on its own and a space still ends one, so the conversation's rows and the `[you|draft]` row, which keep real spaces, read `سلام` rightmost. A `·` does not end a run. The focused bar emitted `خوبی·سلام` under `Words`, kitty took it as one run and reversed all of it, and `سلام` was drawn leftmost: the words had been put in reverse order twice. So `UiState::input_bidi` resolves `Words` to `Terminal` while the input has the focus, and the bar, its caret, the `h`/`l` stepping and the emoji popup's anchor all use it; the row goes out as `سلام·خوبی` and kitty's one reversal reads it correctly. Checked on kitty 0.50.0 on macOS 27.0.1, 2026-11-17, through `scripts/rtl/kitty_shots.py draft_two_words draft_and_messages draft_caret_start draft_caret_mid draft_caret_mid_words`: the emitted `.txt` carries `سلام·خوبی`, and a Persian reader confirmed the rendered `.png` reads correctly. Because the whole row is one reversed run, the caret and a selection cannot stay on the text's own byte offsets — kitty leaves a style on the emitted cell while the glyph moves. The focused bar mirrors both onto the emitted cells that carry their clusters, so `h`/`l` and Visual mode keep pointing at the letters the reader sees. A draft nobody is typing in keeps its spaces, so it keeps `Words`. Cost: the dot is the cell that joins the row, so a focused draft that mixes left-to-right words in an otherwise right-to-left row is laid out by kitty's run rules over the dots, and that case is not checked. The conversation panel is unchanged. This is an observation on one machine and one kitty, not a repository assertion.
- **Why a media kind is a plain `domain` DTO and the unknown case degrades:**
  `domain::MediaKind` is `Photo`, `Video`, `Gif`, `Voice`, `Sticker`,
  `AnimatedSticker`, `File` — seven `Copy` variants and nothing else. It is
  deliberately payload-free: no filename, no
  path, no access hash, no locator. A description is rebuilt on every history
  page, so anything cached on it goes stale, and a stale locator is worse than
  none: the bytes are re-derived from the message when something is actually
  fetched. That makes the field cost nothing per message beyond the byte it
  occupies, and it puts the vocabulary where the rendering lives — `domain`
  already names `ChatKind` and `MessageStatus`, and the interface is the only
  layer that can decide what a kind is *called*.

  The conversion in `proto` breaks the convention `chat_kind` sets. `chat_kind`
  matches the framework's peer taxonomy exhaustively, so a new peer kind stops the
  build; `media_kind` ends in a plain `_ => MediaKind::File`. The asymmetry is
  the requirement: a peer kind always has a consequence the client cannot avoid
  (a group must not be shown as a person), whereas an unmodelled media kind has
  none — the attachment is still a file somebody expects to open, so degrading is
  always safe and failing the build is not. Telegram adds media kinds faster than
  clients catch up, and an exhaustive match would turn every one of them into a
  release blocker for a cosmetic distinction. The framework's own classifiers
  already collapse anything unmodelled to `File` for the same reason; the
  catch-all at the `proto` boundary is what keeps that answer from being lost in
  translation.

  The visible token is the same decision applied to the screen: a media-only
  message shows `[image]`, `[video]`, `[gif]`, `[voice]`, `[sticker]`,
  `[animated sticker]` or `[file]` through
  `Message::display_body()`, and a caption always wins over it. Both halves are
  decided. The wording is final, and all seven tokens are drawn in
  `Theme::text_dim`: a placeholder stands in for something the peer sent rather
  than for something they wrote, so it does not carry the weight of their words.
  A caption is the peer's own text and keeps the body ink.

  **Refined by the media id (see the entry below):** the kind stays payload-free
  as described above. The Telegram media id is not added to the kind; it is a
  separate `media_id` field on `Message`, beside `media`.
- **Why the media id is a field on `Message`, and the cache is keyed by it too:**
  a file forwarded from one chat into another is the same file to Telegram, with
  the same media id, but a new `(chat, message)` key. Keyed only by message, the
  cache downloaded it again. The hash of the bytes cannot be the lookup key, because
  it is known only after the download. The media id is known before one, so it is
  the key that lets a forwarded copy be served from disk.

  The id travels as `media_id: Option<i64>` on `domain::Message`, through
  `telegram-framework` (`classify_raw` and `classify_typed` return it beside the
  kind) and `proto`. `domain::MediaKind` stays `Copy` and payload-free, so none of its
  match sites change; the id is an extra field, and the literals that do not know
  it take `None`. The reason it is not a payload on the kind is the same reason the
  kind is not a locator: the id is a value on the message, not a property of the
  vocabulary.

  Only the id is kept. The access hash and the file reference are never stored, in
  the message, the history file, or the cache. They belong to the message that
  carried them and go stale, which is why the framework re-derives them when a file
  is fetched. A cache hit does not need them, and a miss fetches as before.

  The cache keeps two kinds of pointer in one set. `<chat>-<message>.ref` is the
  `(chat, message)` index, as before; `m<id>.ref` is the media id. A download is
  stored under both when the id is known, both count as references to the blob,
  and both are evicted least recently used by their mtime. An open looks the id up
  first and the message second, so a message without an id is served exactly as it
  was before.

  The id is written to the history file too, so a message restored from it carries
  the id and a forwarded copy is served from disk across a restart, before any
  fetch; a file written before the key existed reads back without one, and its
  message falls back to its own key until it is fetched again. The cache is still
  cleared when the account changes, so no file is shared between accounts.
- **Why the download streams and what bounds it now:** `Client::download_media_to`
  hands each chunk to a sink as it arrives and `save_media` writes it to a temp
  file in the cache directory, so no whole attachment is ever held — the memory
  ceiling the old 16 MiB media cap imposed is gone. What bounds a download now
  is disk, not memory: the existing `media_cache_max_bytes` is the quota (no second
  cap), and a free-space check (`fs4::available_space`, plus a margin) refuses a
  declared size the cache's filesystem cannot hold before any chunk is stored. The
  temp file's sha256 and CRC32 are computed in the one pass over the bytes as they
  are written; on success it is renamed to `<sha256>.<suffix>`, on one filesystem
  and so atomic, and committed through the same reserve/commit path the buffered
  store used. A cancelled or failed download removes its temp file, and one a crash
  leaves behind is swept on the next open. `Client::download_media` stays as a
  buffered wrapper for the sticker path, which decodes in memory.
- **Why the media cache names blobs by content hash, with a pointer per key:** a blob
  is `<sha256 of its bytes>.<suffix>`, and each key is a pointer file holding that hash:
  `<chat>-<message>.ref` for a message and `m<id>.ref` for a Telegram media id. Two
  messages with the same bytes share one blob, and a blob goes when its last pointer
  does. The hash is taken after the download, so it cannot be the lookup key; the
  pointers are the lookup, and the media id stays what finds a forwarded copy before
  any download. A message's edit removes its pointer. A deletion from the feed names
  no chat, so it removes the pointer for that id in every chat: a kept file for
  another chat's message with the same id has its entry dropped too, which costs a
  download, never a wrong file. The media id pointer is content identity and survives a message's
  deletion. Supersedes the naming in the entry below, which is kept as history.
- **Why the media cache names files by message id (superseded by the content-hash entry above):** a file is `<chat>-<message>.<suffix>`
  from the ids the server assigned, so its name is the same after a restart. The old
  temp-dir name carried the process id, the one thing a restart changes. The cache
  stores whole downloads, because the return type is still `Vec<u8>`; streaming
  (CUR-9) would replace that boundary, and the cache is the seam it writes into. The
  cache is cleared with the account rather than kept per account: the history's
  stricter rule applies, since a stranger's media is worse to show than one more
  download.
- **Why download progress is the download's own sink:** `download_media_to` calls
  its sink `(chunk, downloaded, declared)` after each accepted chunk, and a `false`
  answer aborts the transfer as `FrameworkError::DownloadAborted`. The sink writes
  the chunk and reports progress in one place, rather than a separate callback with
  a separate buffer, so the seam stays std-only and `proto` and `tui` name no
  channel type. The app side hands each chunk to a blocking writer over its own
  channel, which never blocks the chunk loop; progress is one event per chunk, so
  the count is bounded by the chunk size, not by the tick.
- **Why the progress is decorated beside the placeholder rather than replacing it:**
  `Message::display_body` feeds selection, search, and bidi slicing as well as the
  drawn row, so substituting a token into it would move every byte range those keep.
  The token is drawn as the row's trailing note instead, from a bounded table kept
  beside the open conversation (`tui::download`).
- **Why the reply jump rides the first-unread pipeline, and why the key is `gd`:** a
  reply's quote is a message in the same conversation, and `gg` had already
  answered "a message the reader asked for by name, which the window does not
  hold": `pending_jump` → `net::wanted` → `request_jump` → `fetch_around` →
  `Event::Jumped` → `apply_jump`. A second fetch path would have been the same
  path twice, so `Jump` grew one field — a `JumpKind`, which exists so the status
  line can say where the reader is going — and nothing else in that chain moved.
  The in-window case is `gg`'s: a cursor move and `None`. The key is `gd`, Vim's
  *go to definition*: from a use to the place it refers to, which is what a quote
  is. `g` is already a prefix (`gg`), so `gd` costs no new pending state, and `d`
  after a `g` is not `dd` because the pending key decides. `gf` was the runner-up
  and lost for two reasons: a quote is a definition of context rather than a path,
  and `gd` reads as a pair with `Ctrl-o`, which is how Vim teaches it. `Enter` is
  bound and means "discard a draft" here, `'` and `` ` `` are marks this program
  does not have, and `K` would be expected to *show* a quote rather than move to
  it. The refusals are `flash`es because a refusal is the status line's to say,
  not the hint's, and the first one names the key as well as the refusal — a key
  that refuses in silence teaches nothing. `JUMP_LABEL` is reused for neither: it
  names a destination ("first unread"), and a reader who pressed `gd` and read
  "first unread" would have been told the program did something else. Hence
  `Jumping to the quoted message…`, `Jumping back…` and `Jumping forward…` at the
  same rank and the same ink.
- **Why the unloaded match jump got its own kind:** `n`/`N` onto a match the
  window does not hold rode `gg`'s fetch path and borrowed `JumpKind::Unread`, so
  the row thrown over the messages read `Jumping to first unread…` for a key that
  goes to a search hit. `JumpKind::Match` names it — the sentence is `Jumping to
  the match…` — and the loaded case is untouched: a match the window holds stays a
  cursor move, no fetch and no sentence. The unavailable flash follows the reply
  and search kinds, not `gg`: `apply_jump` keeps `Unread`'s silence because `gg`
  means "the unread" and not "message 19", while `n`/`N` names a message, so an
  empty page writes `That message is no longer available.`
- **Why the return is a bounded per-conversation jumplist, and why `Tab` still
  cycles panes:** the criterion asks for `Ctrl-o` or `Ctrl-i` to return to where
  the reader was; CUR-34 built the pair and CUR-35 made it the general thing.
  `jumplist::Jumplist` is two `VecDeque` stacks per conversation, capped at a
  configurable depth: `jumplist_depth` (100 by default, against Vim's own
  `'jumplist'` depth of 50; allowed 1 to 1000, read once before the first frame).
  The cap applies to **both** stacks — capping only the back one would leave the
  forward one free to grow the same way — because unbounded, a reader who keeps
  jumping keeps every message they have ever been at, in a program whose whole
  memory budget is a few megabytes. The stacks are keyed by peer id, which is
  what keeps one conversation's history from putting `Ctrl-o` in another; it is
  also what lets the marks **survive a conversation switch** — leaving one chat
  and returning finds them where they were, and only an empty list (a sign-out,
  or a list with no conversations left) forgets them, beside the drafts, since a
  peer id can be reused and there is nothing left to return into. A mark is a
  **message identifier**, not a row, which is the whole reason a return works at
  all after a jump replaced the window — a row means a different message on
  either side of that. Vim's move is kept as Vim has it: the entry walked off one
  stack is marked on the other, so a new jump discards what was ahead and the
  first `Ctrl-o` from the end of the list marks where the reader was standing.

  The precedence is the harder half. `Ctrl-i` and `Tab` are the same byte unless
  the terminal speaks the kitty keyboard protocol or `modifyOtherKeys`, and
  crossterm then delivers `KeyCode::Tab` — which is the pane switch here, answered
  globally and ahead of the conversation. `Tab` is therefore **not** rebound: a key
  that is a motion in one place and a pane in the next is a key a reader has to
  learn twice. Instead, forward navigation is bound to a second, unambiguous key
  beside the CONTROL-modified `i`: **`Ctrl-n`**, whose design entry and the reasoning
  behind the choice are in [`DESIGN.md`](../DESIGN.md). Both keys walk the jumplist
  forward, so on a terminal that cannot report `Ctrl-i` apart from `Tab`, `Ctrl-n`
  carries forward and `Ctrl-o` returns. This takes the decision the earlier text
  left open — that a second forward key would be a new decision with a new design
  entry — rather than working around the shared byte.
- **Why a date jump fetches with `offset_date` rather than paging older:** a day or
  date jump lands on the first message of a target day, which the loaded window may
  not hold, so the page has to be fetched. Paging older — `fetch_older` — until the
  day appeared was the alternative, and it is worse: one round trip per page
  crossed, whole stretches of the conversation walked to reach one day, and the
  same reading of the page at the end of it. `messages.getHistory` already carries
  an `offset_date` — a unix second meaning "only messages sent before this" — which
  `HistoryArgs` had pinned at zero since it was written, so the day costs one round
  trip and the page comes back centred on it. The seam is a fourth constructor,
  `HistoryArgs::around_date`, beside `latest`/`older`/`newer`/`around` and set over
  primitives so it is testable on CI without a datacenter; `ProtoClient::fetch_around_date`
  reaches it, and `JumpKind::Date` is what tells the driver's request path to use
  it. The day itself — its first instant in the reader's zone — is the caller's to
  compute, because only the caller has the clock, and the four message-anchored
  fetches leave `offset_date` zero, so none of them changes.
- **Why a day jump counts boundaries, and where its landing and its parser live:** a
  numeric prefix turns `gg`/`G` into day walks; bare `gg`/`G` keep their old meanings,
  because a reader who wants the top of the window should not have to know about days.
  `[N]gg` steps N *boundaries* up, where a boundary is a change of day in the window (the
  day separator nearest above the cursor is the first), and `[N]G` is the mirror; a day
  with no messages is not a boundary and is crossed rather than landed on, so the count
  is taken over the distinct days the window holds — what the reader sees — and not over
  the calendar. Only past the oldest or newest loaded day does the walk fall back on one
  calendar day at a time, because there is no separator left to count, and the day it
  reaches then has to be fetched. Every day or date jump lands on the *first message of
  the target day* — never on a separator row — so the landing is worked out from day
  keys rather than from message identifiers: `apply_jump`'s day case reads the page with
  `date::day_key` and lands on the first message at or after the day, because a date
  anchor is a unix second and comparing a message id to it names nothing.
  `:date <ISO>` is an exact day in the reader's current zone, and its parser lives in
  `tui::date` (`parse_iso_date`) as a pure function so `tui` names no time crate: it
  accepts `YYYY-MM-DD` only and refuses a month or day out of range, a leap day that is
  not one, and anything else, which the command line reports as `not a date: <argument>`
  and does not jump from. The day's first unix second — what the fetch and the jump
  anchor carry — is `date::day_start`, the inverse of `date::day_key` under the reader's
  offset, and the rank-6 label names that day in the day-separator vocabulary
  (`Jumping to Sep 26, 2026…`), falling back on `Jumping to a day…` only when no clock
  has been recorded and there is no "today" to be relative to. Day and date jumps record
  their origin as window-replacing jumps do (Q-04), except a non-positive placeholder
  origin, which has nothing for `Ctrl-o` to land on (G-10).
- **Why a return can find an unsent placeholder:** A replacement page keeps local
  placeholder rows. A missing non-positive target is refused locally without a
  fetch, and send confirmation moves jumplist marks to the real message id.
- **Why a jump keeps the search:** the design engine's `landJump` sets
  `s.search = null` — its hits were rows of the old window — and `DESIGN.md`
  records that. The Rust does the opposite on purpose. `apply_jump` does not touch
  `SearchState` because it is shared with `gg`, and two tests assert the match
  list survives both a jump and a jump page (`a_jump_keeps_the_match_list`,
  `a_search_survives_a_jump_page`); clearing it there would regress `gg` to
  satisfy a sentence about a reply jump. A match here is a message identifier
  rather than a position in the window that was on screen, so it survives the
  window being replaced for the same reason a jumplist mark does. Under this
  repository's own rule — when the engine and the Rust disagree the Rust is right
  — the divergence is recorded in prose rather than changed in code, and the
  design's sentence stands as a record of what the model does.
- **Why typing is a deadline in `tui`, not a message row:** the signal is not a
  message and has no place in the window. `domain` learns it —
  `UpdateEvent::PeerTyping { chat_id, typing }` — and both `ChatList::apply_update`
  and `ConversationWindow::apply_event` acknowledge it as a no-window change,
  because nothing arrived, changed or left and a reader scrolled back up must not
  be moved. What the event carries is a fact about the peer, not about the
  conversation's contents, so the window is the wrong home for it.

  The deadline is the interface's, and it is a deadline rather than a flag. A flag
  set by the event would have to be unset by another event, and the cancel is not
  sent reliably: a peer who sends instead of cancelling, or who stops without
  either, would be shown as typing forever. So `tui` holds `typing_until:
  Option<(i64, Instant)>` and re-arms it on every repeat (`TYPING_FOR`, six
  seconds) — the same deadline shape as `status_until` beside it. It is cleared
  three ways: a cancel, the peer's next message, and the deadline passing. The
  last is the only one that needs a clock, which is exactly why the field is a
  deadline and not a bool. `domain` never reads that clock: the event arrives
  clock-free and the crate stays free of `Instant`, so the whole time-dependent
  half lives in one layer.

  Expiry runs on the loop's existing tick, not on a repaint schedule. `net::drive`
  already calls `expire_status` every pass for the same reason — a frame is drawn
  from a shared reference and cannot expire anything itself — so `expire_typing`
  sits beside it and the note is gone by the tick after its deadline. A repaint
  timer would be a second clock the program schedules for one note, where the tick
  it already runs at 250 ms is finer than the six seconds the note lives for, and
  the draw reads no clock at all: liveness is the deadline being set, and the loop
  is what clears it. A `RowKind` was the other candidate and is worse for the same
  reason it is tempting: it would enter the window, the layout, the scroll
  arithmetic and the selection for transient state that can come and go between
  two frames. The note is drawn on the conversation title instead, so it cannot
  displace a message, and it is dropped whole rather than truncated when the title
  has no room — a half-written `· typ` is worse than no note.
- **Why the open draft is a layout span that counts nothing, and is reserved from the panel:** the draft is row-shaped. It wraps, it sits after the last message, and one wrap has to decide its height for both the layout and the paint, so it is a `RowKind::Draft` span from `App::row_layout` and `rows::draft_rows` is the one wrap, not a second paint pass that measures again. `rows::total_rows` stops before it, so typing a draft moves no scroll, no fetch trigger and no page target; `a_draft_is_in_no_count_while_it_is_on_screen` in `app/tests.rs` and the tests after it pin that. Its rows come out of the panel's budget before the messages get theirs (`Reserved::draft`), because a follow-mode slice fills every row it is given and the draft would otherwise be cut off. Those rows are reserved only while following the newest message: scrolled up, the draft is not drawn, since it would sit under an older message. The cap keeps one message row on screen, and the reservation changes how many rows the messages may fill, never a count. This cuts against "typing is a deadline, not a row" above, which argues that a row kind for transient state puts it into the window's arithmetic and the selection. The draft stays out of exactly the parts that entry protects: it has no message index, so the cursor stands on it only as one past the last message (`rows::cursor_row`, with the total counting it for the cursor alone), and the counts stop before it. It is also recomputed from the line on every frame and holds no state of its own, so it cannot go stale the way a status can. The rule it leaves: any count of the layout goes through `rows::total_rows`.
- **Why a reconnect rebuilds the client and preserves the reader's place:** the
  update feed is single-shot — the relay hands its receiver to a subscriber once
  (`UpdateRelay::take`), and a second `subscribe_updates` on the same client
  refuses with `UpdatesAlreadySubscribed` before it touches the network — so
  taking a new feed means building a new `Client`, exactly as signing out does.
  The rebuild reuses the stored session, so there is no re-login. The end of the
  feed is reported only after `UpdateSubscription::finish` has recorded the
  position, and the old `Arc<Client>` is left in `state.client` until the rebuilt
  one's `Ready` replaces it: dropping it first would sync a position behind the
  one the feed reached, and the next launch would replay updates the reader has
  already seen. A reconnect is also not the reader navigating — nothing they did
  moved them — so the `Ready` that lands must keep the place they were in. That is
  `App::refresh_chats`: it replaces the chat list but not the open conversation,
  restoring the highlight by the conversation's own id rather than by an index the
  re-fetch has reordered, and leaving the window, its cursor, the jumplist, the
  selection, the register and the draft untouched. The stale
  `state.history.{cursor,jump,retry_at}` anchors are cleared on that `Ready` so
  `wanted` re-anchors from the preserved window instead of wedging on a cursor
  whose page will never arrive. The automatic reconnect is bounded to one per
  working feed by `auto_reconnect` over `State` — an `Event::Update` clears the
  spent flag, so a rebuild that reaches a feed which immediately ends again becomes
  the reader-visible `offline:` rather than a loop — and it shares the
  `state.bringing_up` single-flight guard with `:retry`, so the two cannot start
  two clients. What it deliberately does **not** do is back off: a recoverable
  `Some(Err)` is logged and carried past exactly as before, and a schedule for
  those errors is CUR-98's decision, not this one's.
- **Why feed errors back off bounded and then rebuild:** CUR-98's recovery shape —
  "bounded backoff and re-subscribe, mirroring the chat-list retry, or an
  explicit reader-visible failure" — turned out to be all three at once. A
  recoverable `Some(Err)` is waited out in the pump's task up to
  `CHAT_LIST_ATTEMPTS` = 3 errors, sleeping `backoff(&error)`'s answer — Telegram's
  own flood wait when it gave one, the fixed `RETRY` = 5s otherwise — because a
  feed refused for being read too often has exactly the same answer as a page that
  was, and the sleep stays in the pump's task so the driver's 250 ms tick never
  waits on it. Each wait is reported as `Event::FeedRetrying`, naming the reason,
  the wait and the count, so the reader watching a live feed gets the same account
  a launch gets from `ChatListRetrying`. Past the bound the feed is ended the same
  way a dead one is: `finish()` records the position first and the old client
  stays in `state.client` until the rebuilt one's `Ready`, for the same replay
  reason as the reconnect above. The waits spend nothing of the one automatic
  reconnect — the retries run before any request, and only the rebuild the driver
  issues consumes it. The reader-visible failure is the existing `offline:` slot,
  recoverable with the existing `:retry`, which is not a budgeted attempt: no new
  command (CUR-49), no indicator (CUR-45), no queue (CUR-47). The persistent
  sentences — retrying, `reconnecting`, `offline:` — clear the flash deadline on
  the way in, because a sentence that ends in an event must not expire back to
  idle while what it reports is still true.
- **Why the sticker attribute is asked about first:** a document's `voice` flag
  is Telegram's word that the message is a voice note, and it stays first. The
  sticker attribute is asked next, because it is the most specific answer a
  document carries: it says what the document *is*, while animation and video say
  how it moves or what container it is in. A WebM carries the video attribute its
  container needs, and asked after it a WebM sticker would be answered as a
  video. So the sticker attribute decides the kind and the mime decides which
  sticker: Telegram names the format by it, `application/x-tgsticker` or
  `video/webm` is `AnimatedSticker`, anything else is `Sticker`. The animation
  bit is not that signal: Telegram's own client drops it from every sticker but a
  WebM, so a real TGS arrives with `Sticker` and an image size and no animation.
  A document with the animation and no sticker attribute is still a `Gif`. The
  typed path asks the same document classifier, so both paths agree on the same
  document — the defect this
  replaces was one path calling an animated sticker a GIF while the other called
  it a file. The order is stated in a code comment at the arm, because an arm
  order that silently changed would silently reclassify.
- **Why sticker decode is synchronous and the cache is bounded twice:** decode
  runs on the event loop — no `spawn_blocking`, no threads — because the runtime
  is a current-thread one and a sticker that misses its frame draws `[sticker]`
  that frame either way; a thread would buy latency nothing can see. The two
  bounds are different dangers: the decode ceiling (1 MiB, a 512-pixel square in
  RGBA) is checked with checked arithmetic on the header's dimensions *before*
  anything is allocated, because 16 MiB of WEBP is not 16 MiB of RGBA, and the
  cache cap (32 KiB, sixteen fit-box pictures and change) evicts oldest-first,
  because identifiers repeat across conversations and the whole cache is dropped
  on switch. Both ceilings carry `const assert!`s against the 50 MB budget: a
  number that can grow without failing the build is a suggestion.
- **Why the sticker painter is hand-rolled and not `ratatui-image`:** the job
  is 24 half-block cells by 8 rows — one `match` on two pixels — and the crate
  costs a stripped ~1.26 MB over an `image`-decode baseline (measured
  release-harness to release-harness), drags `ravif`/AVIF and friends even at
  `default-features = false`, drops alpha in its half-block encoder, resamples a
  4-by-3 picture through a Triangle filter so the fixture's red-over-black cell
  renders as `Rgb(75, 74, 82)`, and picks its protocol by probing the terminal —
  a capability probe this program is forbidden from running on a thread, and from
  running at all outside the loop. The hand-rolled painter maps exact pixels,
  keeps transparency as terminal-behind-the-picture, needs no dependency and no
  theme role, and is asserted cell by cell in `TestBackend`, which no graphics
  protocol reaches.
- **Why the stickers flag defaults to inline and unknown means inline:** the
  flag (`stickers`, `TELEVIM_STICKERS`, `off` to disable) copies the `bidi`
  pattern — a word in the file, read once, handed to `tui` as a plain
  `tui::state::ui::StickerMode` fixed at construction, because the layout counts
  different rows for a picture than for a token. Only the exact word `off` takes
  the pictures away; everything else, including a spelling the program does not
  know, draws them. The direction is deliberate: a value the program cannot read
  that guessed `off` would take the pictures away from precisely the reader who
  never asked for that, while a value that guesses `inline` on a terminal that
  cannot show pictures still shows `[sticker]` — the fallback the flag names. And
  `off` is zero traffic, not just token pixels: the drain drops the requests
  instead of downloading them, so the cache stays empty and geometry and draw
  take the token path on their own, with nothing left to gate.
- **Why stickers place kitty graphics over blank cells, detected from the
  environment, and sixel is deferred:** the kitty protocol sizes a picture by
  its cell columns and rows (`c=`, `r=`), so the 24-by-8 box needs no pixel
  knowledge. Sixel draws in pixels: fitting the box needs the cell's pixel size,
  which only a terminal query can give, and the program does not probe — see the
  capability rule above. So sixel waits for a decision about that query. The
  capability is a config key (`graphics`, `TELEVIM_GRAPHICS`) read once at launch,
  with `auto` consulting `KITTY_WINDOW_ID`, `TERM` and `TERM_PROGRAM` only to
  choose the default, never per frame. The encoder is hand-rolled, base64 and all,
  for the binary-size band: no dependency was added. The picture covers blank
  cells rather than replacing the half-block painter, which stays the fallback
  and keeps its exact-pixel tests. Measured with `make measure`: binary 6,189,712
  bytes against the stored 6,189,696, +16 bytes (+0.0%), inside the 1% band. The
  baseline is not re-recorded here; that is a maintainer's call.
- **Why the connection indicator is an always-visible dot beside the ranked
  sentence:** the sentences say what happened and the state says which of the
  four holds, and a rank-8 sentence is hidden under every selection,
  confirmation and search — exactly when the reader most needs the signal. So
  the indicator is not a rank at all: a `●` drawn beside the sentence in every
  state, green while the feed delivers, yellow while a bring-up or a rebuild is
  under way, red once the budget is spent. The connected form renders rather
  than vanishing, because absence is not a state a reader can tell from a
  sentence that outranks it. The detailed retry sentences stay byte-identical
  at rank 8 beside the dot. Two deliberate breaks follow. The dot ends the
  one-sentence invariant: `status_bar.rs` renders two spans now, the dot and
  whatever `status_text()` returns. And it adds three `Theme` roles
  (`conn_connected`, `conn_transient`, `conn_offline`) against the stage plan's
  "no new role" line — the maintainer explicitly asked for coloured dots, and
  the colours are proper roles rather than literals, in the mode labels' own
  hues as foregrounds. The state itself stays rendering-neutral in
  `state::connection`: wording and colour live with the draw, not the type.
- **Why a pin is the account's, synced through Telegram, and not a local file:**
  `p` on the chat list sends `messages.toggleDialogPin`, so the pin is the same
  on every client the account uses and survives a restart, with the flag re-read
  on every fetch. A local file would diverge from the other clients and would be
  one more store to keep in step. A pinned chat sorts first, and the pinned
  block keeps the order the fetch delivered it in, which is Telegram's own pin
  order: the order is positional in the response (`dialog` has no order field in
  any recent layer), `getDialogs` carries pinned chats first, and `grammers`
  excludes them only after the first page, so the order is trustworthy exactly
  where it is read. This is de facto rather than a written contract; the
  comparators compare two pinned chats equal and rely on `sort_by` being stable
  (never `sort_unstable_by`), so no rank field is carried. The rest of the list
  stays newest first. The list does not move until Telegram has agreed; a new
  pin goes to the front of the pinned block, where Telegram puts it, and the next
  fetch corrects it if the server placed it elsewhere. An unpin restores the
  chat's recency position. The caveats are in `known-gaps.md`. The list is not re-sorted on
  updates: a background re-sort would move the highlight under the reader.
- **Why presence carries a raw Unix time and `tui` does the formatting:** `domain`
  is clock-free, and "5 min ago" or "last seen today" is a function of the reader's
  clock. So `Presence::Offline` holds the `was_online` seconds as Telegram sent
  them, and `tui::presence::wording` takes `now` from the frame's clock. A formatted
  string in `domain` would freeze the reader's day into the value, and a
  `Presence` that held the words would be untestable without a clock.
- **Why presence is sticky and has no expiry tick:** Telegram's `Online` carries an
  `expires` deadline, but a deadline needs a clock, a tick on every `drive` pass and
  a new field beside `typing_until`. The failure of sticky presence is a title that
  reads "online" a little too long, which the next update for that peer corrects.
  That is milder than a new timer, so presence stays sticky until the next
  `PeerStatus`. Revisit only on a reader complaint.
- **Why `UserPresence` is a framework enum and not `domain::presence::Presence`:**
  the framework is the only crate that reads `grammers`, and it must not depend on
  `domain` to say what Telegram said. Two enums of six variants cost a translation
  function in `proto` (`to_presence`), and that function is where the mapping is
  tested against both sides. Sharing one type would make `telegram-framework` depend
  on `domain` for a single enum.
- **Why there is a local history cache, and why `app` owns it:** without one,
  every launch is an empty screen until a datacenter answers, and an offline
  launch is an empty screen for good. The acceptance criteria for it are three,
  quoted as written: "last N messages per peer persisted (sqlite/redb)",
  "startup renders from cache before network", and "GetHistory merges wire
  results into cache". The store is `app/src/history_store.rs`, for the drafts
  file's reason: a store that must reach disk has to live in the crate that owns
  the configuration path, and `domain` and `tui` own no filesystem. What crosses
  out of it is plain `domain` values, so `tui` seeds a window from a
  `Vec<Message>` and names neither the file nor `proto`. It does not reopen the
  flat-window decision above: the window it seeds is the same bounded window,
  and the cache is a store of what was read rather than a second history model.
- **Why the history cache is a JSON file and not sqlite or redb:** the criterion
  names "(sqlite/redb)" as the means, and the means was weighed rather than
  taken. The working set is small and bounded — at most 6,400 rows, 8 MiB of
  text and a 500-row list, about a megabyte typically — and it is read whole at launch and written
  whole behind the screen, so a database's strengths (indexed lookups, partial
  writes, transactions across tables) buy nothing a single atomic file does not
  already give. Both candidates are new dependencies: `rusqlite` brings a C
  library and a build-time C toolchain, `redb` an on-disk format of its own, and
  either would weigh more in the binary than the whole feature. `serde_json` is
  already a dependency of `app` for the drafts file, and the drafts file already
  has the discipline wanted here — sibling temp, `0600` before a byte is written,
  rename over the target, every failure a warning. So the history file copies
  that discipline and adds no dependency. The ceiling is the whole-file rewrite:
  a cache that grew past a working set, or one that needed to be queried rather
  than loaded, is what would reopen this.
- **Why the bounds are 200 per peer, 32 peers, 8 MiB of text and 500 chats:**
  `HISTORY_CACHE_DEPTH` is exactly one `CONVERSATION_WINDOW`, and a `const`
  assertion keeps the two equal: a cache hit fills the window a conversation
  opens into, and more would be rows the window drops on arrival. They are named
  apart because they are different promises, memory and disk. The depth alone
  bounded one conversation and not how many, so the worst case grew with every
  conversation the reader ever opened and could not be written down;
  `HISTORY_CACHE_PEERS` is 32, a working set rather than an archive — more than a
  reader moves between in a sitting, far fewer than an account holds — and the
  peer past it that goes is the one least recently *touched*: written from the
  wire by a page or an arrival. Seeding a window is not a touch, and peers loaded
  from a file are untouched until the wire writes them, the one whose newest
  message is oldest going first. `HISTORY_CACHE_CHATS` is 500 because a cap at
  all is what gives the file a worst case; the fetched list itself has none, and
  500 is more than a screen scrolls through before the fetched list replaces it.
  `HISTORY_CACHE_BYTES` is 8 MiB of summed, JSON-encoded message text: rows alone left every
  row at maximum length free to reach about 80 MB, past the 50 MB budget. It
  counts text only, and past it the least recently touched peers go whole, by the
  same order as the peer bound, so a load, a page and an arrival all meet it
  through `evict`. The sum is taken on each eviction, not kept as a counter, so it
  cannot drift; 8 MiB is chosen over 10 because JSON framing lands it near the
  ten megabytes on disk. The worst case these give is declared in
  [`memory.md`](./memory.md).
- **Why `HISTORY_CACHE_BYTES` counts JSON-encoded bytes and stays 8 MiB:** the
  budget summed `text.len()`, but the file holds what `serde_json` writes, and
  escaping only inflates: a control character is six bytes on disk for one in
  memory. A full cache of such text measured 8,384,000 B serialising to
  50,668,544 B (6.04x) with a 231.8 MB write peak, which the declared worst case
  had excluded rather than bounded. So the count now mirrors the encoder (`"` and
  `\` 2, the short escapes 2, other control characters below U+0020 6, anything
  else its UTF-8 length), and the text portion of the file is at most 8 MiB by
  construction. The same fill now serialises to 8,735,744 B (1.04x). Rejected:
  *shrinking the budget*, which taxes ordinary text, where escaping costs
  nothing, to cover a pathological case (usable history cut sixfold); *sealing in
  place to remove the encoder's clone*, a real second cut at the peak but a
  separate change, left as a follow-up in [`known-gaps.md`](./known-gaps.md)
  because the post-change write peak (60.4 MB) is still above 50 MB. Nothing
  re-sends cached text, so evicting by the encoded count changes what is
  displayed only for a reader whose history is made of such text.
- **Why the archive retains the encoder snapshot:** the per-account SQLite
  archive seals changed records individually, removing the whole-file envelope
  and the verification re-open from ordinary writes. Two worst-case runs at
  `37c74423236c534ca520b883baca95a23487ec86` measured a 48.0 MB write peak,
  below the 50 MB budget. This closes the earlier sealing-in-place follow-up.
  The encoder still clones the cache collections before serialising the owned
  payload sent to the writer. A borrowed serialisation view could remove those
  clones while retaining the owned bytes at the thread boundary. Its benefit and
  complexity remain to be evaluated in [#229](https://github.com/curedbylethe/televim/issues/229).
- **Why a fetched page is merged as the stretch it speaks for:** a cache that
  stored the last page fetched would hold one page; one that appended every page
  would keep messages the server has since deleted. So the cache holds one
  unbroken run of numbered messages per peer, ending at the newest the wire has
  shown, and every rule keeps that true. A page is the whole of the stretch it was
  fetched from, so inside that stretch it replaces every row it carries (which is
  how an edit lands) and deletes every row it does not. A latest page speaks from
  its oldest message up, and for the whole conversation when it came back short;
  an older or newer page from its anchor, exclusive, to its far end, and past it
  when short; an around page for its own two ends and nothing past them. A page
  joins only when that stretch overlaps the run or starts from an anchor inside
  it, because ids are not dense and cannot prove on their own that two stretches
  touch; a latest page that does not overlap *replaces* the run, because the
  newest end moved on past a gap nobody fetched; any other page that does not
  reach the run is ignored. An empty page changes nothing, because an empty
  answer is as likely a fetch that short-circuited as a conversation that was
  cleared. Whether a direction is exhausted is deliberately **not** cached: the
  file says nothing about how far back a conversation goes, and the cursor finds
  that out from the wire as it always has.
- **Why a new message joins only a run known to be current:** an edit and a
  deletion are always safe to apply to a run — an edit moves nothing, and a
  deletion, which names no peer, is applied to every peer because private
  conversations share one id sequence. An arrival is not safe: a run loaded from
  disk, or one the feed has been interrupted behind, may end well short of the
  conversation's newest message, and appending past that end would claim
  everything in between never existed. So a run is *current* only once a latest
  page has landed for it in this session, an arrival or a numbered send joins
  only a current run, and the feed ending, the feed reading past a failure, and
  every `Ready` forget every mark, so each run waits for its next latest page. The
  newest id the feed has shown per peer is remembered too, so that a latest page
  fetched just before an arrival — which does not carry it — cannot mark the run
  current while missing it. The marks are memory only: they are claims about a
  feed, and the next launch has a different one.
- **Why the history cache is tagged with the signed-in account and checked after
  `Ready`:** the configured phone is not who is signed in, so a tag made of it
  either throws away a valid cache or cannot tell two accounts apart. The file
  carries the signed-in user id (`account_id`), and `Ready` is the one point where
  that id is known for certain, so it is the check: a cache whose id differs is
  forgotten, in memory and on disk, and the open conversation is dropped rather
  than kept as the reader's place, all before the refreshed list draws. The rule is
  stricter than the drafts': for drafts a false clear loses the reader's words, so
  only a named mismatch discards, while for history a false clear costs one fetch
  the wire was going to make anyway and a false accept paints another account's
  conversation under a peer id that may be reused. The launch cannot know the id
  without reading the session store, which can block on the keyring and would delay
  the first draw the cache exists to serve, so a file with an id is accepted at
  launch and held for the `Ready` check. A file from before the id existed carries
  only the phone: it seeds a launch only when it equals the configured phone,
  unnamed matching unnamed, is compared with the account's phone at `Ready` when
  that is known, and is kept and re-tagged with the id by the next write when it is
  not — an absent phone is never a mismatch. A file that may not seed is removed
  rather than left for the first write to overwrite, and a `Ready` that says there
  is no session forgets the cache and removes the file too: the sign-in form it
  opens accepts any number, so the cache cannot know the account that signs in next
  is its own.
  The one exception is the explicit switch, and it carries an id, not a place:
  `:add-account` (or the self card's `add account`) fills `CarriedPlace` at the top
  of `detach_account` with the open conversation's peer id and whether the reader
  was at the newest message, and the first `Ready` after it spends that value
  whatever that `Ready` says, so a second one cannot move the reader again.
  If the new account's list holds the id, the conversation is reopened by id —
  the same lookup `:chat` does, never a row index, because the list is ordered by
  recency and a row names a different conversation on either side — with an
  empty window, and the loop asks for this account's newest page; if it does
  not, nothing is opened, the highlight falls to the first row, and the status
  line says `that account has no chat with this person`. The tag still governs
  *content*, which is why a mismatched cache is still forgotten at `Ready`:
  nothing but an id crosses, so the reopened window can only hold the new
  account's messages. The exception is sound only because the chat list holds
  private users and nothing else — `private_chats` in `crates/proto/src/client.rs`
  filters on `chat_kind(dialog.kind).is_private()` — and a Telegram user id is
  global, so the same id names the same person under either account, which a
  group or channel id would not promise.
  `client::tests::a_group_or_a_channel_never_becomes_a_chat` is the test that
  keeps that premise true; if it ever fails, this exception is no longer safe.
  The message cursor is deliberately not carried: message ids are a per-account
  sequence, so a cursor from one account names an unrelated message under the
  other. A reader who had scrolled away lands at the newest message, and the line
  says `newest` with no number and no position claim.
- **Why the chat list is in the history file:** "startup renders from cache
  before network" cannot be met by messages alone, because a conversation is
  opened from the list and the list came from the wire. So the head of the list
  is cached in the same file — one account tag guards both and one removal on
  sign-out takes both, where a second file would be a second place for another
  account's conversations to survive. It is read off the screen each pass rather
  than at each thing that moves it, because a landing, a pin, the feed, a send
  and the reader reading all move it and the screen is where they have already
  been folded together; only a change marks the file. Presence is not cached:
  read back from a file, it is a claim about a moment that has passed. Before the
  first frame the cached list is installed and its head (or the cached `--chat`
  id) seeded, and the `Ready` that follows takes the reconnect's place-preserving
  refresh, so nothing new decides where the reader lands. The draft resumed into
  that conversation used to be wiped by the `Ready`'s `login_complete`, because
  taking a finished sign-in flow down empties the line; with no flow open the line
  is the reader's draft, so it is kept. When bring-up fails, `offline:` still
  means what it meant: the cached rows are readable and switchable, and they are
  not an answer.
- **Why opening a conversation clears its count only once Telegram accepts the marker:** the
  count is the server's, and clearing it on the screen before the answer would let
  a refused marker persist as a false zero through the next cache write. So the
  marker goes up to the newest message the list knows of (`last_message_id`), not
  the window's end or the unread arithmetic, and the local count is cleared by the
  answer that says it was accepted. A failure is logged and dropped rather than
  retried, because the next open is the retry the reader already gets for free.
  A profile card on show is not an open, so `read_target` also refuses while
  `Pane::Profile` covers the window. The card covers the conversation without
  replacing it, so the window's chat can be one the reader is not looking at, and
  a marker sent for it would read a chat the reader has not confirmed. An arrival
  under a card is kept and marked on the pass after the card closes.
  Sending from the list's `Latest` open, rather than from a `tui` action, keeps the
  client out of the screen's hands and leaves the four-slot action queue for sends.
- **Why mute is an account-held per-peer setting and appears only after acceptance:** Telegram's
  `account.updateNotifySettings` owns this preference for one peer, so another device and televim
  share the same mute. The request changes only `mute_until`, leaving preview and sound settings
  untouched. The list marker follows the accepted result rather than the command, so a refused
  request cannot leave a false mute in the screen or history cache.
- **Why manual unread is a flag beside the count, and opening is its single-chat clear:** Telegram
  stores `unread_mark` separately from message count. `:mark-unread` changes only that flag after
  acceptance; opening the conversation clears both through the accepted read marker.
- **Why `:mark-all-read` is sequential, unconfirmed, and not optimistic:** Telegram has no bulk
  read request. One task walks visible counted chats at their newest known message id, then clears
  mark-only chats. Accepted per-chat events clear rows; failures leave rows unchanged and contribute
  to the completion sentence. No confirmation is needed for this reversible local reading state.
- **Why the history file is sealed with the session file's envelope:** message
  bodies and the chat list are as sensitive as the session, so the file is
  ciphertext, not `0600` JSON. `HistoryFile` seals the encoded JSON through
  `telegram-framework::sealed` — the same `TVIM1` envelope and AES-256-GCM-SIV the
  session file uses, no second crypto stack — under the same key: the provider is
  built from the same configuration (`net::file_key_provider`: the passphrase when
  set, else the OS keyring's `file-key` entry), so there is no per-file key and no
  new keyring name. A write seals, reopens the result and compares before any file
  is touched, as the session's does. A legacy plaintext file is read once (the
  envelope's `open` answers `Ok(None)` for it), and the same bytes are sealed in its
  place; the pre-migration inode is zero-filled through a handle opened before the
  replace and stale `<name>.<pid>.tmp` files are removed — the session file's
  migration, ported as module-private helpers because each store here carries its own
  copies. The wipe is best effort for the same reasons given there. The error policy
  differs from the session's because this is a cache: an envelope that will not open
  (the wrong key or a damaged file) and a key source that cannot be reached both warn
  and start empty, and the file is **left alone**, so a wrong passphrase today does
  not destroy a cache the right one reads tomorrow; the next successful save
  overwrites it. Writes were already best-effort, so an unreachable key source skips
  them and never fails a page. The cost is a key lookup on the first draw: with the
  keyring, a locked store shows an empty cache and the wire refills it.
- **Why the cached window's sentence ranks just above the hint:** a cached window
  has messages to show, so the `Loading…` row — which stands in for messages — is
  not drawn over it, and the wait is said on the status line instead:
  `Cached messages — loading the latest…`. It ranks below everything written to
  the status, so a cache never talks over a failure — a revalidation that fails
  says `history:`, and `offline:` keeps its line — and it is said only while the
  window came from the cache *and* its newest page is in flight, so an offline
  reader is not promised something that is not coming.
- **Why the viewer is set per media kind, with the platform opener as the default:**
  one global command cannot serve a photo and a voice note, and `xdg-open` cannot be
  waited on at all, since it returns once a handler is launched. `viewer_image`,
  `viewer_video` and `viewer_audio` each fall back to `viewer`, which falls back to the
  platform opener, so nothing needs configuring and the common case stays one line. The
  kind rides with the path from the download to the spawn (`MediaSaved`, the queue,
  `Viewers`), and `start_next` resolves the command when it pops an item, because only
  then is the next kind known. A value is split on whitespace and spawned directly: no
  `sh -c` and no `cmd /C` string, so a path or a setting is never re-parsed as shell
  and the spawn failure names one program. The cost is that quoting is unavailable, so
  a program path with a space needs a wrapper script. A configured program is
  waited on, so its exit sentence is the viewer's; the platform default keeps its own.
- **Why the version is bumped by merging a release PR, not by a feature:** the
  version is one line, `[workspace.package] version` in the root `Cargo.toml`,
  inherited by every crate, so a bump is a statement about what shipped. It
  carries an `x-release-please-version` annotation, and release-please rewrites
  it on a release PR, with `Cargo.lock`'s workspace entries following. Feature and
  fix commits never touch it. release-please keeps one release PR open on `main`,
  and merging that PR is the release act. The version is bumped on the merge, not
  on a schedule.
- **Why the changelog section is generated, and the tag is `vX.Y.Z`:** the
  section in [`CHANGELOG.md`](../CHANGELOG.md) is written by git-cliff from the
  conventional commits since the last tag, onto the release PR, so the notes a
  reviewer reads are the notes that ship. `feat`, `fix` and `perf` are listed;
  other types are not, because they are not user-visible (see
  [`cliff.toml`](../cliff.toml)). release-please creates the `vX.Y.Z` tag on merge
  and the GitHub release, and the `v` keeps the tag distinct from a version string
  in a lockfile or a `--version` line. The `0.1.5` baseline predates both tools and
  is hand-written; git-cliff starts from the last tag, or from the baseline commit
  `fa69be7` while no tag exists.
- **Why `0.x` minor bumps mean breaking or user-visible change, and patch means fixes
  only:** while the major version is `0`, the public surface (keybindings, commands,
  the session and history file formats, and the CLI) is still moving, so a minor bump
  is where a user would notice a change they must act on. A patch bump carries only
  fixes that change nothing a user sees except the bug going away. release-please
  is configured to match: `bump-minor-pre-major` makes a breaking change bump the
  minor while `0.x`, `feat` bumps the minor, and `fix` bumps the patch. The first
  `1.0.0` is the v1 public release; from there, full semver applies: major for a
  break, minor for an addition, patch for a fix.
- **Why release-please remains canonical and tag/manual builds share one workflow:**
  release-please keeps versioning and the release PR on `main`; tag pushes and
  manual dispatch use the same validated build, smoke, and publish path. This keeps
  direct release builds available without adding a second release implementation.
- **Why Linux release builds use an Ubuntu 22.04 container:** the runner image can
  change its glibc version over time. The pinned container holds the documented
  glibc floor at 2.35 for both Linux architectures.
- **Why releases stay drafts until every asset verifies:** release assets upload
  separately, so a failed upload can leave a partial set. Verification checks the
  full archive set and checksums before the workflow makes the release public.
- **Why pre-v1 installation uses POSIX and PowerShell scripts instead of Homebrew:**
  the project already publishes versioned release archives, and two small
  platform installers give users a one-command path without requiring another
  package manager.
- **Why installers use user-local directories and guarded PATH updates:** a
  default install should not need administrator rights or change a system-wide
  path. The profile marker and existing-entry check make repeated installs safe.
- **Why in-app updates stage and rename:** a verified binary is staged beside
  the executable, then renamed into place; managed paths are refused so the
  package manager remains the owner. Restart uses the existing confirmation
  flow and exits, avoiding a second process-launch mechanism.
- **Why installation has one detailed guide and a README quickstart:** the guide
  owns target requirements, runtime dependencies, manual setup, and data paths;
  the README keeps the common install command easy to find.
- **Why release binaries are unsigned and not notarized:** signing requires
  Apple Developer ID and Windows signing credentials this project does not have.
  The install guide states the resulting Gatekeeper and SmartScreen warnings;
  checksums verify bytes, not publisher identity.
- **Why global search is bound to `?` and `:search`, not a `g/` chord or the command line alone:**
  `?` is free on both panes, is the vim key for a backward search, and is one
  keystroke from the home row, which is the keyboard path this client promises.
  `/` stays what it is on each pane, because the conversation and the chat list
  already mean different searches by it, and a third meaning would make one of
  them the wrong one. A `g/` chord was rejected because `g` already starts the
  motions (`gg`, `gd`), so `g/` would wait on a second key and misfire on the
  first. The command alone satisfies the letter of the criterion but leaves a
  keyboard reader without a key; `:search` stays as the way to reach the same
  search from a line the reader is already typing in. `?` is recorded as a veto-able
  key: rebinding it touches one arm in each pane and the prompt's prefix.
- **Why message times and day breaks render in the reader's local zone:** a
  Telegram timestamp is zone-neutral unix seconds, and the reader reads the time
  on their own clock. Labelling it in UTC put every day break and `HH:MM` at the
  wrong hour for anyone not on UTC, which is the reader this client is for. The
  zone is resolved in `app`, the one crate that owns a clock, by `time`'s
  `local-offset` in `runtime.rs::local_offset`, and handed to `tui` as plain
  seconds beside `now`, the same way the other display settings reach it. `tui`
  never reads a zone, so its tests inject an offset and pass on any host, CI's UTC
  included. One offset is read per pass, not once at launch, so a DST change in a
  long session is corrected on the next frame, and the instant and its offset are
  read together so a frame never mixes two moments. What this leaves is one
  offset for every message on screen: a message from before a DST change is shown
  with the offset in force now. Per-message historical zones were not built,
  because the wire carries no zone to read them from, and a zone the reader's
  machine does not know is not something the program can name. When the platform
  will not say what the zone is, the offset is UTC, which is what every label
  showed before the zone was read at all.
- **Why the viewer's wait runs on a std thread while the loop keeps running:** the
  viewer holds the terminal until someone closes it, and waiting for that on the
  loop parked the one current-thread runtime, so network stopped, queued media
  stacked behind it, and ctrl+c was the only way back. The wait is a plain thread
  because `status()` blocks and the runtime must stay current-thread (AGENTS rule
  6). It reports one `AppEvent::Viewer` when it ends, and the terminal is resumed
  once for that report whichever way the wait ended. The keyboard reader is gated
  (`ReaderGate`) from the moment the terminal is given away until it is back, so
  keys typed into the viewer are not taken by the program; a key already read is
  held and delivered after the return, not dropped. Queued paths open one viewer at
  a time. What this does not settle is which process exits first on Linux and
  Windows, where the opener may return before the viewer: that is reported as the
  opener's exit, and the limits are in `docs/known-gaps.md`.
- **Why the macOS platform opener no longer waits:** `open -W` waits for the
  application to exit, not for the document to be closed, so a viewer already
  running (Preview or QuickTime) kept the terminal blocked long after its window
  was dismissed. The macOS arm is now plain `open`, matching `xdg-open` on Linux:
  it returns once a handler has the file, and the status line says the opener
  exited while the viewer may still be open rather than claiming the viewer's own
  exit. A configured viewer command is still spawned directly and waited on, so
  its sentence reports that command's exit. Polling for the document was rejected
  as more moving parts than the wait is worth; the file hold and its release are
  unchanged, and the limits are in `docs/known-gaps.md`.
- **Why the launch sweep trusts "our pid or old" and not a process-liveness check:** a
  download temp is named `.download-<pid>-<n>.tmp`, and the sweep removes it when the pid
  is this process's (a leftover of a crashed earlier run that reused the pid is ours to
  clear) or when its last write is over 24 hours old (a live download refreshes the mtime
  with every chunk, so only a dead writer leaves one that old). A name that does not parse
  is kept. Asking the OS whether the pid is alive would need platform code or a
  dependency, and pids are reused, so it would answer wrongly in both directions; the
  name and the mtime need only `metadata`. `clear` is unchanged: it is a wipe, not
  housekeeping.
- **Why the legacy temp files are swept at load, by name and mtime:** an earlier
  version wrote media to the system temp directory as
  `televim-<pid>-<chat>-<message>.<suffix>`, with a `.part` sibling from its atomic
  write, and nothing indexes those names now. Leaving them to the OS temp cleanup
  was a known gap, so `open` sweeps them at load, top level only, on the root
  injected into the private `open_in` so tests never walk the real temp directory;
  nothing is migrated, since the cache has no key to migrate them to. Ownership
  uses the rule the `.download-` sweep already trusts, shared as one predicate:
  the pid in the name, plus the 24-hour `DOWNLOAD_TEMP_MAX_AGE` mtime — a file this
  process wrote is ours whatever its mtime, one another pid last wrote over a day
  ago is abandoned, and a fresh one of another pid may still have a live writer
  and stays. Chat and message ids and the suffix are not parsed, so a half-written
  `.part` is swept too; a name that is not ours is left alone, and a failed removal
  warns and continues.
- **Why the media cache stores a fast checksum beside the content hash:** the blob's
  sha256 is its content address and its filename, but nothing re-read the bytes to
  check them, so a truncated or bit-rotted file was served as a hit. A lookup now
  reads the blob in 16 KiB chunks and compares a CRC32 the pointer recorded at
  commit; a mismatch evicts the file and the key's pointer and returns a miss, so the
  caller re-downloads. CRC32 (`crc32fast`) rather than the stored sha256, because the
  point is a cheap check on every lookup, not a second content address: re-hashing
  sha256 over a large blob costs more than CRC32, and the sha256 already does the
  addressing. The checksum lives in the pointer file rather than the blob name or a
  sidecar — the pointer is the index a restart already reads, so `scan()` recovers the
  checksum without a re-hash or an extra open, the blob name stays `<sha256>.<ext>` so
  no existing file is migrated, and streaming's `<hash>.<ext>` rename target is
  unchanged. Verification is lazy, only in `hit`, never in `scan`, to keep the startup
  budget; an unwritable fallback and the eviction order are unchanged.
- **Why a thumbnail is a cache entry of its own, keyed to its parent:** the preview a
  document or photo ships with rides on the message, so it costs no download and is read
  off the message the file's own fetch already returned; what it needs is somewhere to
  live between opens, and the media cache is already that somewhere — content-addressed,
  checksummed, and evicted by a bound. It is stored as its own blob under a
  `<chat>-<message>.thumb` pointer beside the file's `<chat>-<message>.ref`, so a file
  already downloaded and its preview are cached independently — either can be missing —
  and two messages whose previews are identical share one blob exactly as two files do.
  Keying it to the message rather than the media id is what "invalidated with its parent"
  means: the preview belongs to the message that was opened, and a media id has none of
  its own, so the entry is dropped whenever that message's key is — removed, edited,
  evicted — and its blob goes with the last entry that names it, the same refcount rule
  the whole cache turns on. Folding the preview into the file's blob or pointer was
  rejected: the file may never be downloaded — a refused or cancelled open — while the
  preview is already in hand, and a pointer that names two blobs is not a name at all.
- **Why the media cache stays plaintext for now, and is only recorded as a gap:** the
  cache holds the attachments a reader has opened and the previews their messages carry,
  restricted to their owner (`0600`) exactly as the history file is, and nothing there is
  sealed. Sealing it means the same envelope the session file uses — `TVIM1 | salt(16) |
  nonce(12) | ciphertext | tag(16)`, AES-256-GCM-SIV — and a key to open it with, and
  that key is the reader's passphrase or the OS keyring, both of which are already
  documented gaps for the session file itself (no prompt, no re-keying). The decision
  here is only to **record** the gap and defer the sealing, in [`known-gaps.md`](./known-gaps.md) (the history
  file is already sealed), and to say the media directory
  should be excluded from backups by default until then. A partial seal or a second
  format was not invented: the cache is read on every open, and a second envelope nothing
  else in the program reads buys little over the one the session file already has.
- **Why the status line carries no download percentage:** while a download runs the status
  line reads `downloading media…` for the whole transfer, and the percentage — with its
  byte-count fallback when the total is unknown — lives only on the message row, in the
  tokens `rows.rs` draws beside the placeholder. The row token is the progress authority:
  progress is the download's own decoration beside the placeholder, never the body, and the
  row is where the reader's eye already is when the file they opened is the one moving. Rank
  8 is a state sentence — it says that a transfer is under way, not how far along it is —
  and a live counter in it would be a second rendering of a number the row already shows,
  free to drift from it by a frame or a progress event. It yields to rank 7, a cursor
  message's failure reason, as any written status does, so a failure the reader is looking
  at is never hidden behind a transfer sentence. Mirroring the percentage into the status
  line was rejected for exactly that duplication, and a second status field for it was
  rejected as a new rank nothing asked for. The consequence is that the sentence is
  persistent while a download runs and is cleared on finish, failure and cancel, and the
  rank table gains no row: the sentence sits at rank 8 beside the cached-window sentence,
  and `DESIGN.md` records it there if the sheet enumerates examples.
- **Why the download commit is off the loop, and what stays:** the runtime is
  current-thread (`app/src/runtime.rs`), so a blocking `std::fs` call in a task stalls
  every key and every event. The streamed write was already on `spawn_blocking`; what was
  left on the loop was the commit after it, `MediaCache::store_from_path` — the rename
  into the blob, the stale-temp removal and the pointer-index rewrite. It now runs inside
  `spawn_blocking` on a cloned `Arc<Mutex<MediaCache>>` and is awaited before the path is
  handed to `Event::MediaSaved`, so the event still carries a stored file. The signature
  and the per-phase locking of `store_from_path` did not change, and neither did any cache
  format, blob name, pointer layout or capacity rule. A commit that panics counts as a
  commit that stored nothing and reports the usual "nothing was saved" failure. `tokio::fs`
  was not adopted: `spawn_blocking` is the shape this program already uses for the writer
  and for history writes. Three synchronous operations stay on the loop on purpose.
  (1) The `fs4::available_space` call in `media_sink` is one `statfs` per download. It is
  the free-space gate, and it must refuse before the stream starts; inside the writer the
  refusal would land after storage began. (2) The draft writes (`draft_store.rs`, reached
  from `runtime.rs`) are small JSON payloads written on edit, not the media path.
  (3) The session writes (`telegram-framework/src/session.rs`) are a small sealed file
  written rarely. Each is bounded by a payload that does not grow with the media, so a
  stall is bounded by that payload (not measured here) and does not scale with the size of a video. Moving them would add a
  thread hop and an ordering question (a draft or session write racing the next one) for
  no visible gain; they are accepted, not overlooked, and a measurement showing a stall
  is the reason to revisit them.
- **Why a viewer's file is held against eviction:** the viewer is a separate process
  that opens the path some time after it is queued, and the loop keeps running while it
  does (the opener's wait runs on its own thread, and on Linux and Windows the opener
  returns before the viewer does). Eviction and `clear` both remove files, so either
  could take a blob under it: on POSIX the unlink succeeds and the viewer may find
  nothing to open; on Windows the remove can fail or the open can. `MediaCache` therefore
  keeps a held-path map, `hold_for_viewer` / `release_viewer`. The runtime holds each
  path as `Viewers::queue` accepts it and releases it in `Viewers::finish` or when the
  spawn is refused. While held, `drop_ref` still unindexes a blob at zero references
  (the byte and entry caps stay true to what the cache tracks) but does not unlink it,
  and `clear` skips it; release removes a file that is no longer indexed or being written,
  and the orphan scan on the next open removes it if the program ended first. The hold is
  a count per path, not a flag, because the same blob can be queued twice. It is not a
  blob reference count: a reference is a pointer, and a viewer has none, so counting it
  there would pin the pointer and entry caps too. Sign-out and account change do not wait
  for the viewer. No blob name, pointer format or capacity rule changed.
- **Why a late store leaves a held file alone:** a store that reserved before a `clear`
  and commits (or abandons) after it finds its generation stale and would unlink its
  file unless a newer store owns it. If a viewer holds that path the unlink would take
  the file from under it, so `commit` and `abandon` check the hold first, the same as
  `clear` does. The file is not removed there: `release_viewer` removes it once nothing
  owns it, so the hold has one removal path. `owns` is unchanged; it answers whether a
  name is pending or indexed, not whether a viewer holds it.
- **Why a global-search page is anchored on its last message:** a continuation has
  to tell `messages.searchGlobal` where the previous page stopped, and the call
  names that with three values — `offset_rate`, `offset_peer` and `offset_id`. The
  rate is Telegram's `next_rate` when the slice carried one and the last message's
  date when it did not: `next_rate` is the server's own boundary score, and the
  date is the only other quantity both sides already agree on. The peer and the
  identifier come from the last message that actually names one, because an empty
  entry has neither and a `MessageEmpty` counted in the total would otherwise
  anchor the next page on nothing. The peer travels as an `InputPeer` with
  `access_hash: 0`: a global search wants the kind and the identifier, not a peer
  it could address. A later page is asked for when the cursor reaches the last hit
  and the server said there is more, which means a short page does **not** end the
  list and an empty page does — it yields no anchor, so it yields no cursor.
  Rejected: counting pages in the client and multiplying by the page size, and
  trusting `limit` to be honoured exactly. An answer that fits arrives unsliced
  with no `next_rate` at all, and a slice can come back short, so neither a page
  count nor a full page is a safe end-of-list signal.
- **Why a bot's hits are dropped, for now:** the request asks for
  `users_only: true`, Telegram's "one-to-one chats", which includes a bot's direct
  messages in the answer, and the chat list is people only
  (`ChatKind::is_private`), so a bot's hit is dropped as a chat the list does not
  hold and counted in `, N dropped`. Opening a hit selects its chat in the list;
  a bot is not there, so keeping the hit would draw a row that answers `Enter`
  with `that chat is not in the list`. Deciding that bots *belong* in a global
  search means deciding they belong in the list, which is a product change across
  the chat pane, the update filter and the history cache, and no acceptance
  criterion asks for it. Rejected: a predicate that keeps bot hits while the list
  omits bots, which counts them as results the reader cannot open; and a side set
  of bot ids, for the same reason. The decision to revisit is the list's, not the
  search's.
- **Why a flood wait pauses instead of failing:** message search has no daily
  quota — the `search_flood` field a slice can carry belongs to
  `channels.searchPosts`, and TDLib treats it as an error on every other method —
  so the only limit `messages.searchGlobal` reports is `420 FLOOD_WAIT_X`. A wait
  is not a verdict on the search: the rows already fetched are still good and the
  stored cursor still names the page that was withheld, so
  `GlobalSearchState::pause` records `paused_until` and keeps both. `drive` runs on
  every pass, the 250 ms tick included, and once the delay has run out it sends the
  withheld page again; beginning the same spec is a continuation, so the rows stay
  and the next pass cannot ask twice. The label reads `paused: retry in {s}s`
  beside the count, or alone when nothing was held. Rejected: the old
  `search failed (flood wait 30s)` label and a `:retry` command. The first threw
  away a list the reader already had over a wait, and the second asked for a second
  keystroke for a search they had already asked for. Only a non-flood failure on
  the first page clears the list.
- **Why the dropped hits say `dropped`:** the clause reports hits the server found
  and this client will not show, and the status names them after the result clause
  — `no matches, 4 dropped` when every hit was outside. `dropped` is the data's own
  word: those hits existed in the answer and were
  discarded before the list was built, which is why the count can be larger than
  zero while the list is short. It fits beside the result count in the artifact's
  70 cells, and the alternatives are worse. Rejected: `filtered`, which suggests a
  filter the reader set — no query token drops a group hit, and
  `media:`/`since:`/`until:` narrow the request rather than the drawn rows — and
  `hidden`, which sends a reader looking for the key that would show them.
- **Why the new-chat list ranks its candidates, and where a chosen chat lands:**
  the server's answer is ordered for a search box that knows nothing about this
  client's chat list, so the person the reader meant could sit under people they
  already talk to. The list is ranked locally instead: a candidate with no
  conversation first, because starting one is the only reason the list exists;
  then the closest match (a name prefix, a name that contains the query, a handle
  prefix, a handle that contains it; for a `@` query the handles alone, exact
  before prefix before substring); then the display name, case-insensitively; then
  the user identifier, so the order is total and a test can assert it. An empty
  query is the most-contacted list, not a ranking, so it keeps the server's order.
  A new conversation goes to the first unpinned index — the top of the unpinned
  block — rather than the end: the fetched order is Telegram's, and a later fetch
  re-sorts the list anyway, so what matters is that the chat the reader just chose
  is visible now. Rejected: the server's order and an append, which left the
  chosen chat below every pinned chat and every conversation fetched since, so the
  pick looked like it had done nothing.
- **Why the global-search prompt stays on the input bar:** the search artifact
  draws the query on the box's last interior row, because it also draws the box
  over the body and concludes that the screen's own bar cannot hold a prompt
  beneath it. The bar is a row of the frame beside the body, not a line inside the
  box, so that geometry does not apply here, and the search already has a prompt:
  `PromptKind::GlobalSearch` on the bar, with its `?` prefix, its line editor and
  the vocabulary sentence it shows while the reader types. Moving the query into
  the box would mean a second line editor inside the overlay and would replace the
  one every other search uses, for no acceptance criterion. Rejected: the
  artifact's placement. The box would own a line, the bar's prompt would have to be
  kept for a search whose overlay cannot show it, and the result is two edit paths
  for one line. The artifact's intent — the reader sees what a filter token can be
  while typing — is carried by the status sentence instead.

- **Why the six management actions share the `:` surface, and the contact card
  gains the only key:** the chat-list hint is already 69 of 71 columns, so a
  new key there would either be unnamed or take a column from a key that
  already exists. The `:` line already carries every operation that is not a
  motion, and the six actions are operations: `:archive`, `:archived`,
  `:block`/`:unblock`, `:rename`, `:delete-chat` and `:report`. The contact
  card is the one place that gains `d`, and only because rename, block and
  report have no other home for a person who is not in the chat list. `d` is
  already the card's action key for the account's own card, so the key is
  learned once.

- **Why only block, unblock, delete and report ask:** a confirmation is for an
  action the screen cannot undo. Block and report are visible to another
  account; a deletion removes local data and, for both sides, the peer's copy
  too. Archive is undone by `:archived`, and bare `:rename` restores the peer's
  name, so both report their result in a flash instead of interrupting the
  reader with a question. The confirmation captures its subject and its
  captured `both`/blocked direction when it is raised, so `y` cannot act on a
  row the reader moved to afterwards; `n` and `Esc` change nothing. Draft
  discard also asks first, because typed words are local data the reader may
  not be able to recover. The prompt
  is the status line, the hint row is empty, and the mode label is the one red
  `CONFIRM` role.

- **Why the subject is card first, then highlight:** a card is an explicit
  question about one person, so a command run while it is on show must act on
  that person rather than on whatever row the chat list happens to hold. With
  no card, the list highlight is the subject, and opening a conversation moves
  that highlight to it. `:archive` and `:delete-chat` need a chat; a card over
  a person with no conversation is refused rather than guessing at a row. The
  refusal names all three ways to give the command a subject.

- **Why a local name is stored with the history file rather than with the
  chat:** Telegram at layer 227 has no `contacts.updateContact`; the only
  contact writes are adding a contact and changing a note. A local name is
  therefore the reader's own label, not a claim about the peer, and it must
  survive a refetch that replaces the chat list wholesale. It lives in the
  history payload's `aliases` map, account-tagged and sealed with the rest of
  the history file, and is re-applied to every fetched `Chat` before the list
  is installed. Bare `:rename` clears the alias and restores the server title
  captured when the alias was set. Signing out removes the history file, so the
  names go with it — the same scope as the messages and drafts they describe.
  A write that fails leaves the name on screen and says
  `rename: could not save — {reason}`; the next launch is the authority.

- **Why archive is a separate list and not a flag on `Chat`:** a chat is in
  folder 0 or folder 1, and the visible list only ever holds folder 0. Keeping
  archived chats in `ChatListState::archived` means every existing `Chat`
  constructor, reducer and fixture keeps its shape, and the visible ordering
  rules cannot accidentally draw an archived row. The archive fetch is the raw
  `messages.getDialogs { folder_id: Some(1) }` because `grammers`' dialog
  iterator does not name the folder; the answer is mapped through the same
  title, kind and preview helpers as folder 0. `:archived` exists because an
  archive with no way back is a deletion with extra steps: it draws the
  archived rows over the list column, `Enter` sends `folder_id: 0`, and the
  chat returns to the list's own order. Archiving the open conversation closes
  it, because it has left the list that owns it.

- **Why block is a property of the profile, not a second list:** `userFull`
  already reports `blocked`, so opening a card answers the question without a
  paginated `contacts.getBlocked` fetch and without a new list surface. The
  chat row does not move and carries no badge; the card's action row reads
  `block` or `unblock` from the read, and the status sentence names the result.
  Blocking a person the account has never written to still works because the
  contact list and username resolution seed the peer cache with the
  `access_hash` the request needs.

- **Why delete cleans local state only after Telegram answers:** the local
  cleanup is destructive and the network request can fail. Applying it first
  would leave the row gone on screen while the conversation still existed on
  the server; applying it on `Ok` keeps the two in step. The cleanup removes
  the row, the open conversation, the cached messages and chat row, the local
  name, the draft and the per-chat media keys; shared media blobs keyed by
  media id are left for their other references. `:delete-chat both` changes the
  request to `revoke: true`; the status names the side. A failure changes
  nothing and says `delete chat: {reason}`.

- **Why report carries a reason token:** `account.reportPeer` requires a
  `ReportReason`, and the reasons are the reader's words rather than the
  wire's. The command accepts the ten tokens the design names, defaults to
  `other`, and refuses an unknown one before raising a confirmation. The
  prompt spells `child-abuse` as `child abuse`, because the hyphen is the
  wire's spelling. The reason is captured with the subject so the `y` sends
  exactly what the prompt named.

- **Why there is no optimistic update:** the tree applies pins on the answer,
  removes messages when the feed says so, and marks read only on
  `InboxRead`. The six actions follow that rule: archive, block, delete and
  report change after `Ok`, while a local rename is the one immediate change
  because it never leaves the process. The issue's shared "optimistic-update
  path" does not exist in this tree; inventing one for these actions would
  make them the only optimistic writes and would need a rollback story the
  other writes do not have. The consequence — a slow request leaves the row
  where it is until the answer — is the same one pins already have.

- **Why the decoded sticker cache evicts by size, not on scroll-out:** the cache is
  capped at `STICKER_CACHE_MAX_BYTES`, 32 KiB, oldest-first, and cleared on a
  conversation switch. The alternative — evicting a picture when its message leaves
  the visible slice — was rejected because it cannot lower a ceiling that already
  binds: the cache is smaller than one screen of blocks, so the cap, not the scroll
  position, is what decides what is resident. It would also make scroll-back refetch
  and re-decode pictures that never needed to leave, and the window has no hook for a
  message leaving it: `CONVERSATION_WINDOW` truncates a `VecDeque` in `domain`, and
  scrolling only rebuilds placements. A per-page cache would be a second structure
  with the same bound and worse reuse.
- **Why an animated sticker's file is named by its bytes:** `MediaKind` says the
  message is a sticker, not whether its file is a TGS or a WebM, and carrying the
  wire mime into `domain` would put a payload back on a `Copy` DTO (113 `Message`
  literals) for one extension. The cache already has the bytes at the first store, so
  it reads their magic — gzip `1f 8b` for `.tgs`, EBML `1a 45 df a3` for `.webm` — and
  falls back to `.bin`. Only the first store reads them: a hit returns the path the
  scan rebuilt from the filename, so no format is stored in the pointer. `.bin` for
  everything was rejected because the platform opener dispatches on the extension for
  both formats the ticket names. `tgs` and `webm` join `SUFFIXES` so the orphan scan
  keeps them.
- **Why the sticker send and recent lists wait for sending:** the original ticket
  covered sending only, and the tree has no upload, no `messages.sendMedia`, and no
  sticker-list read; only text `send_message` exists. A picker whose `Enter` cannot
  send is dead UI, so both lists are scoped rather than built: the sendable list is
  the account's installed sets (`messages.getAllStickers` / `messages.getStickerSet`),
  the recent list is Telegram's `messages.getRecentStickers`, and both surface through
  one `:stickers` picker once CUR-11's send-media work lands. No Normal-mode key is
  bound before that, and no list is cached locally: the server's answer is the
  account's, across devices.

- **Why the live media classifier reads the raw message:** the typed
  `Media::from_raw` decoder returns `None` for both empty media and variants this
  grammers build does not model. That erased an attachment before `domain` could
  render its `[file]` fallback. `classify_message` now delegates the raw envelope
  to `classify_raw`, where only absent or `Empty` media becomes `None`. The old
  typed classifier is removed; fetch and live paths now share one rule.
- **Why upload progress counts bytes read, and cancellation is cooperative:**
  `Client::upload_stream` accepts an `AsyncRead` but has no acknowledgement or
  abort callback. A wrapper reports each successful read, which gives useful
  byte progress without rebuilding grammers' part protocol. The count is not
  server-confirmed, and cancellation stops the next read but cannot recall a
  part already in flight.
- **Why attachment sending uses the design's extension allowlist:** `:attach`
  accepts the listed image and document suffixes before asking for confirmation.
  Images use `InputMessage::photo` so Telegram returns image media; documents use
  `InputMessage::file`. Voice recording, video and animated GIF remain outside
  this command. The earlier sticker-send decision's wait for a send path is now
  resolved for these supported kinds; sticker sending and its picker remain
  deferred because they need sticker-specific APIs and lists.
- **Why `:save` downloads through the cache and then copies:** a highlighted
  message may not be cached yet, so requiring `o` first would make the command
  fail in the ordinary case. `SaveMedia` reuses the existing download path,
  then copies over the exact destination the reader typed. The copy runs through
  `spawn_blocking`. `:attach` and `:save` expand a leading `~` or `~/`.
- **Why retry data stays in app session state:** the domain `Message` remains
  payload-free and carries no local path. `net::State` keeps the upload path and
  kind by negative placeholder id until success or dismissal, then `o` and
  `:open` can retry a failed upload. Failed placeholders are not persisted, so a
  relaunch requires the reader to run `:attach` again.
- **Why media sends are optimistic:** text sends already add a negative-id
  placeholder before the network answer. Attachment sends use the same contract:
  the placeholder appears as `[sending…]`, progress joins its row, and the
  existing `Sent` event confirms or fails it. The earlier “no optimistic update”
  decision applies to the six chat and contact management actions, not message
  sends.
- **Why upload buffers are declared but not measured:** grammers runs four upload
  workers, each with a 512 KiB part buffer. Peak upload storage is therefore
  about 2 MiB plus the reader and file handle. The idle memory measurement does
  not run an upload, so this is a declaration, not a measured budget.

- **Why draft discard is a confirmed command:** `:discard` removes the open
  conversation draft and its subject. Confirmation prevents accidental loss,
  and Enter remains unbound to discard.

- **Why update checks use the platform HTTP tool:** a TLS client would add a
  sizeable dependency to a binary with a fixed memory and size budget. `curl`
  on macOS and Linux and PowerShell on Windows are already required by the
  installers; the check runs off the event loop and fails quietly when a tool
  is missing or the reader is offline.
- **Why the update check reads GitHub's latest-release API:** the release
  workflow already publishes stable tags and versioned assets there. A separate
  manifest would duplicate release state and could drift from the assets the
  installer verifies.
- **Why the update offer is an overlay, and its indicator sits on the bar border:**
  a new `Mode` would make a release check compete with conversation navigation
  and require every mode reader to learn about installation. The overlay owns
  its keys only while open and leaves the draft and selection alone. The dim
  indicator uses the input bar's bottom border, so it does not compete with the
  status row's 69 key-hint cells.
- **Why verified update archives stream to disk:** the archive is capped at 32 MiB
  and never held in memory. SHA-256 reads it through a fixed 64 KiB buffer; the
  64 KiB checksum list is separately capped. This bounds memory while staging
  beside the executable for the later atomic replacement.
- **Why `web-demo` is a detached workspace:** browser-only dependencies and
  Trunk stay outside the root workspace, so native `make ci` and its dependency
  graph do not need browser tooling.
- **Why the browser demo does not add an `app` library target:** the demo
  composes `domain`, `tui` and `demo-support` directly; it does not import the
  native networking or runtime layers.
- **Why browser input uses `tui::key`:** `crossterm` is target-gated on native
  targets, while `tui::key` carries the shared portable key event. `web-time`
  supplies the browser-safe clock used by `domain` and `tui`; ratatui has default
  features disabled so the browser does not pull a native backend.
- **Why Ratzilla uses WebGL2 with a DOM fallback:** WebGL2 is the default grid
  renderer, and the DOM backend gives an accessible text renderer when WebGL2 is
  unavailable. Canvas was not added as a third backend.
- **Why the simulator stays beside production logic:** `DemoSimulator` returns
  effects which the browser driver applies through public `App` methods. The
  simulator does not replace or fork Televim input and rendering behavior.
- **Why demo state is not saved:** the offline fixture stays in memory; Reset
  restores its initial cast. No `localStorage` or browser session store is used.
- **Why the browser demo uses an iframe shell:** the shell loads WASM only after
  the visitor asks, and the same-origin frame isolates keyboard focus and reset
  controls. The portfolio consumes the Televim Pages URL through the documented
  embed contract.
- **Why browser rendering is not terminal-compatibility evidence:** the browser
  renderer draws terminal cells but does not shape Arabic across adjacent cells
  or reproduce native terminal behavior.
- **Why desktop notifications are best-effort and leave the event loop:** the
  `notify-rust` call runs on Tokio's existing blocking pool, so a platform
  notification service cannot stall input or network updates. Failures are
  debug-only and do not change the screen; macOS may silently drop a notice.
- **Why notification freshness is a 120-second window instead of a replay flag:**
  the update stream can replay stored updates after launch or reconnect, and it
  exposes no reliable replay marker. A timestamp cutoff skips old backlog while
  keeping recent arrivals eligible.
- **Why focus suppresses notices only after a reported focus event:** terminals
  that never send focus events must still support notifications. Once the
  terminal reports focus, only a reported unfocused state permits a notice.
  A profile card over the open conversation counts as not looking at its messages.
- **Why the session write is throttled to once every 30 seconds:** every request
  that cached a peer or advanced the update position wrote the whole session to
  the keychain, a password dialog each time on an unsigned macOS build. A skipped
  write leaves the session dirty, so the next one carries everything; feed end,
  logout and a clean exit write at once. A crash can lose up to 30 seconds: the
  update position replays through `getDifference` and the peer cache
  renegotiates. The automatic reconnect likewise re-arms only after the new feed
  has been up for ten minutes, so a flapping feed cannot re-read the keychain at
  every death.
- **Why the session file and its key file are the default, not the keyring**
  (supersedes *the keyring remains the default and the key file is opt-in*): the
  keyring prompts for a password on an unsigned macOS build, once per item and
  again after each upgrade, and the release binaries are unsigned. With no
  configuration, `Config::load` now sets `session_path` to `session` beside the
  config file and, unless a passphrase or key file is set, `session_key_file` to
  `session.key` beside that. A launch with no configuration makes zero keychain
  calls. A passphrase, or `session_path` alone, keeps its earlier meaning.
  **The tradeoff:** the key rests beside the ciphertext, so a process running as
  the same user, or a backup that captures both, can read the session. **Cost:**
  a session stored in the keyring by an earlier version is not read; the first
  launch asks for a sign-in once.
- **Why the default profile lives in the local data directory, and adoption uses a pointer:**
  a working-directory default changes with launch location and can split one
  account's session, drafts, history and media across directories. The OS local
  data directory gives every default launch one stable root. On first launch,
  Televim adopts an existing working-directory profile by writing its absolute
  config path to a small pointer file. It does not copy or move the profile, so
  every sibling remains together and no session bytes are lost. The cost is
  that a legacy profile outside the launch directory cannot be discovered
  automatically; the first launch must run there or use `--config`.

- **Why legacy keychain sessions migrate to files:** when the resolved file is absent, Televim reads the previous build account entry and saves through the configured file key provider. It clears the old entry only after save succeeds; empty or failed reads leave it untouched.

- **Why pending text uses a durable outbox** (supersedes the earlier no-queue
  boundary): the four-entry action queue cannot retain every offline send.
  `ConversationState::send_outbox` keeps queued and failed text in insertion order,
  while native app persistence writes an account-tagged, versioned JSON file
  beside the config with atomic replacement and `0600` permissions. Plaintext
  follows the drafts precedent and allows restore before session access. Success,
  dismissal and sign-out remove entries; account switching flushes the old queue
  and restores the target's. A failed flush refuses the switch rather than losing
  unsaved text. The simulator and browser drain the same public `App` API without
  adding another queue or native persistence. Media uploads remain in memory.
- **Why text sends time out after 15 seconds:** one shared in-flight gate needs
  a bounded outcome. The timeout starts when the client dispatches the request,
  marks the entry failed and leaves it on disk; a failed entry does not block
  later queued sends. Telegram may accept a request before its reply is lost,
  so sending timed-out text again can duplicate it. Failed sends are not retried
  automatically. Account generations guard text completions independently of
  feed generations, so switching accounts invalidates late results without
  discarding valid results during a reconnect.

- **Why `:retry` requeues failed text across all chats:** the outbox belongs to
  the account, so an unsent message remains the reader's work after a chat switch.
  Retry preserves insertion order and restores any failed row the bounded view
  trimmed. A connected client drains the requeued sends without rebuilding; an
  offline client, or a retry with no failed text, keeps the existing bring-up
  behavior. Retrying does not start a second send or retry media uploads, and a
  timeout remains a manual choice because the original may already be delivered.

- **Why `:reconnect` cancels a live feed without recording its position:**
  the position moves only through `UpdateStream::finish`, which the feed's own
  end runs under a five-second bound. A manual cancel drops the stream without
  it, so the session keeps the last position it recorded, and the rebuilt feed
  replays updates the old one had not delivered. Recording the position on a
  cancel could move it past updates that never reached the loop. A feed that
  ends on its own still records its position. A feed that is replaced or
  forgotten, as on sign-out or an account switch, reports nothing, because its
  sender is dropped and its pump exits quietly. A send on a dead cancel handle
  fails, which starts the bring-up directly. The command resets the automatic
  budget for its own rebuild, and it never starts a second feed while one is
  up: the window between `Ready` and the feed's start is refused with
  `already trying to connect`.

- **Why the legacy keychain migrations run per bring-up, not at launch:** the
  keychain read can raise a system prompt, and launch used to run it before the
  first frame, leaving the terminal blank until the prompt was answered. The
  migrations now run for the slot being opened, on a blocking thread, so the
  loop keeps drawing. A slot whose session file already exists makes no keychain
  read, so later bring-ups never prompt.

- **Why a message's reactions live beside the window instead of on `Message`:**
  a reaction changes without its message changing, and every path that rewrites
  messages — an edit, a page, a jump — would have to carry counts it does not
  own. Putting them on `Message` would also invite writing them into a message's
  text, which the derived-text rule forbids. Instead `ConversationView` keeps a
  side table keyed by message identifier, next to the read watermark and the
  failed reasons, bounded by `REACTION_ENTRIES` (`domain/src/history.rs`) with
  the oldest entry evicted first. The event carries the whole set, so a caller
  replaces rather than merges; an empty set and a deletion both remove the entry,
  and an identifier the window does not hold is a no-op, the same answer an edit
  for a scrolled-out message gives. The cost is that reactions are not persisted
  (`HistoryCache` ignores the event); a page's counts are seeded from the page
  itself and a later update replaces them, so a fresh page is not a page without
  chips. The alternative was a second per-message window that the memory budget
  would have to pay for twice.

- **Why a chat's pins are held as identifiers rather than as messages:**
  `updatePinnedMessages` names identifiers and nothing else — no message, no
  text, and no place in a window that may not even hold it — so
  `ConversationView` keeps `pinned_ids` beside the window, next to the read
  watermark, the failed reasons and the reactions table. The marker on a message
  is a membership test, which is also why `Message` gains no `pinned` field: a pin
  changes without the message changing, and a page that replaces the window must
  not take the pins with it. The list is Telegram's, so an id survives its
  message's deletion — the pinned list reports a pin whose message is gone rather
  than quietly forgetting it — and an id the window does not hold is kept for the
  same reason. The set is bounded by `PINNED_IDS`, oldest pin evicted first, so a
  repeated update cannot grow it; the reader-facing order (newest first, a later
  message winning a tie) is computed from the window's own times rather than
  stored, because a stored order would have to be rewritten on every arrival. A
  history page carries the pinned ids it saw, so a chat opened fresh is marked
  before any update arrives — an addition only, since a page cannot say a message
  is *not* pinned.

- **Why a message's revisions are a local journal rather than a protocol
  feature:** Telegram has no edit-history call to make. `messages.getEditHistory`
  does not exist in the schema, the live `updateEditMessage` carries the new text
  and nothing of the text it replaced, and `Message.edit_date` records only that
  an edit happened. A feature built on a call that does not exist would be one
  that never returns; a feature built on `edit_date` would have a timestamp for a
  revision it still could not show. So `ConversationView` journals what it
  actually saw: `apply_edit` copies the outgoing text before the window writes the
  new one, newest first, freed with its message and with the view. The caps are
  two named constants beside `FAILED_REASONS`, `REACTION_ENTRIES` and `PINNED_IDS`
  — `REVISIONS_PER_MESSAGE` (5) and `REVISION_JOURNALS` (50) — because a journal
  copies text and the memory budget counts only `Message.text`. `Message` gains no
  field, for the same reason it gains none for a reaction: an edit rewrites the
  message, and a revision is a fact about what it used to say. The cost is stated
  where the reader will meet it: nothing is persisted, so a chat switch or a
  relaunch loses the journal, and an edit that landed elsewhere — another device,
  a chat the reader was not looking at, a run that was closed — was never seen and
  so is not shown. The overlay is therefore the session's record of what changed
  in front of the reader, not "the message's history", and the copy says so.

- **Why translation is one raw `messages.translateText` call and not a wrapper we
  waited for:** `grammers` 0.10 has no translate at all, so the request is built
  in `telegram-framework/src/translate.rs` and its answer read out of
  `messages.TranslatedText` by a free function, the same shape `history` uses for
  `GetHistory`. `proto` calls the wrapper, so `tl` stays inside the framework. The
  premium gate is the one refusal the interface must recognise — a free account is
  told `PREMIUM_ACCOUNT_REQUIRED` and no retry can change that — so it is mapped
  once, in that module, to `FrameworkError::TranslationPremiumRequired` rather
  than matched by name at three call sites. The marker is the other decision the
  wire forced: the design asks for `translated from he`, but layer 227's answer
  carries the translated text and no source language, so `Translation` keeps a
  `source` for a later layer and carries the configured `target` — `translated to
  en` is what this build can honestly draw, and inventing the source would be a
  claim about the message the server never made. Nothing is written into
  `Message.text`, nothing is persisted, and nothing translates on arrival: the
  translation lives in a capped side table on `ConversationView`, next to the
  reactions and the revisions, and is dropped with its message, when its message
  is edited, and when the answer reads the same as the original.

- **Why the read marker waits when the terminal reports itself unfocused:**
  `focus_withholds_read` withholds the marker only when the terminal has
  reported a focus event and the last one was a loss; a terminal that never
  reports keeps sending, for the reason the notice entry already gives ("Why
  focus suppresses notices only after a reported focus event"). The marker is
  held, not dropped: `State::read_owed` is spent only by a pass that may send,
  the same short-circuit the profile card uses, so a blur delays the marker
  instead of losing it. The rule sits in `read_target`, the one function both
  an arrival and a `Latest` page pass through, so the read-policy modes (#112)
  add their condition there rather than bypassing it — ghost mode excepted,
  since it never marks. A minimized window is gated only where the terminal
  emits `FocusLost`, so this is not a "the window is hidden" test. A new
  `State` field or re-setting a flag after a refused send was rejected because
  the card's retention already costs nothing.

- **Why a voice note plays through `ogg`, `opus-rs` and `rodio`, with `rodio`
  held on its 0.22 series:** a voice note is Ogg/Opus, and the in-app player has
  three jobs that no single permissively licensed crate does together. `ogg`
  reads the container a packet at a time. `opus-rs` decodes each packet in pure
  Rust, so no CMake, C compiler or system libopus enters the build on any
  platform, which is what `symphonia` (no Opus decoder, MPL-2.0) and the libopus
  bindings (`opus`, `audiopus`) could not offer. `rodio` owns
  the output device, pause and position, which `cpal` alone would leave to be
  written. The decoder sits behind one type, `OpusSource`, because `opus-rs` is
  young: `opus-decoder` is the drop-in replacement, correct against the RFC 8251
  vectors but about seventy times slower, which is still ample for a voice note.
  A note's length is the last Ogg page's granule position less the stream's
  pre-skip, not the sum of the decoded packets, which overstates it by the
  pre-skip; the protocol carries a duration the framework discards, but reading
  it from the stream keeps `domain::Message` and the history cache untouched, at
  the cost that a note's length is unknown until it is first opened. `rodio` is
  held on 0.22 because 0.23 moves to `cpal` 0.18, which raises the macOS floor to
  14.2, and this program names no macOS floor today and ships both
  `aarch64-apple-darwin` and `x86_64-apple-darwin`; raising one is a decision
  someone should make on purpose, not a side effect of a dependency bump. Revisit
  when 0.23 settles. The cost on Linux is that `cpal` links ALSA, so the build
  needs `libasound2-dev` and the binary needs the ALSA runtime library to start,
  even on a machine with no sound card; macOS and Windows gain nothing. The
  device is opened when a note starts and released when it stops, so an idle
  client holds no audio stream. The three crates are named by `app` alone, and
  `make boundary` and `make wasm-boundary` keep them out of `tui`, `domain` and
  the browser demo.

- **Why the chat list hides with one flag, `Ctrl-b`, and no strip:** the issue
  asks for the conversation to take the full width on a narrow terminal, so
  `UiState::chat_list_hidden` hides the column entirely: the body split keeps its
  two rects with the first at `Length(0)`, so every later `horizontal[1]` stays
  valid under `panic = "abort"`. A narrow strip still costs columns and needs its
  own unread-mark design, and a new `Focus` or `Pane` variant would touch every
  match on both. The three overlays drawn over the list column (new chat,
  directory, archive) take the body rect while it is hidden, because a zero-width
  column would erase them. Focus is kept off the hidden pane at the choke point,
  `set_focus`, which turns a request for the list into the conversation, so `h`,
  `Ctrl-w h` and the sign-in surface need no case of their own, and `cycle_focus`
  leaves the pane out of its walk. The sign-in flow and its paused surface live on
  that column, so a flow shows the list again and
  `Ctrl-b` does nothing while one runs, rather than moving the surface. `Ctrl-b`
  is answered with the other pane keys, so it works from every pane, and it is the
  one free `Ctrl`-letter that does not collide with the `Ctrl-w` prefix or the
  second forward key. The choice is persisted as `chat_list = "shown" | "hidden"`,
  read once at construction like `bidi` and `stickers`, because the reader this is
  for is on a narrow terminal permanently and a toggle reset at every launch would
  fail exactly them; a session-only flag was rejected for that reason. An
  unknown word shows the list, because a value the program cannot read must not
  take the list away.

- **Why dependency updates are a scheduled report with a written rule, not a bot:** a nightly report leaves the decision with the maintainer and needs no bot service, no new configuration and no review queue. The `glass_pumpkin`, `grammers` and toolchain pins are exactly what a bot's `ignore` list cannot be trusted to encode, because the reason for each lives in a rule rather than in a version string. Applying patches in one monthly batch bounds the diff to what a single `make ci` run can check.

- **Why a key event is proof of focus:** a terminal that reports `FocusLost` may
  never send the `FocusGained` it owes, and without a gain it would withhold the
  read marker ("Why the read marker waits when the terminal reports itself
  unfocused") and stop suppressing notices ("Why focus suppresses notices only
  after a reported focus event") for the rest of the session. A key whose whole
  sequence is delivered to this window is evidence the window has focus, so it
  restores the focused state. The cost is that a terminal reporting a real blur and then
  sending keys is treated as focused; the terminal's own next focus report
  corrects it.

- **Why read receipts have three modes.** A boolean cannot express sending a
  receipt only after replying. The default `on-open` preserves existing
  behavior, and unknown values use the same default so a typo preserves it too.
  The configuration key works with the existing preference mechanism. The
  preferences interface tracked in #150 can expose the same three choices.

- **Why macOS posts notices through `osascript` rather than `notify-rust`:** the
  `NotificationHandle` already sent on drop, but notify-rust's
  `NSUserNotificationCenter` backend no longer delivers on macOS 27 for an
  unbundled process, which is what the tarball install is. `preview-macos-un` was
  rejected because it needs a bundle identifier that install does not have. So
  macOS builds pass the body and title to `osascript`'s `display notification` as
  arguments, and notify-rust is compiled for non-macOS targets only. The call
  stays on the blocking pool (see the desktop-notifications entry above), so a
  slow scripting host cannot stall input or network updates.

- **Why the history archive is SQLite, not a JSON payload:** this supersedes the
  "Why the history cache is a JSON file and not sqlite or redb" entry above. The
  offline promise became firm offline access to every message downloaded, which
  kills the two properties that entry was built on — one payload rewritten whole
  and one seal over one whole buffer. A store that must append, commit
  crash-safely and answer "which ranges does this chat hold" is a storage engine,
  so the options are a library or writing one. `rusqlite` with `bundled` was
  chosen over `redb` on time, not design: redb replaced its format in 2.0,
  dropped v2 in 3.0 and gained a table migration in 4.5, while SQLite commits to
  reading old files through 2050 and offers `ALTER TABLE` migrations. Measured
  binary cost on this host at stage 01 (Darwin `arm64`, pinned `rustc 1.98.1`):
  stripped release **7,632,640 B → 9,395,376 B, +1,762,736 B (+23.09%)**. The
  `bundled` feature is required, and on macOS it is the tree's first `cc` use;
  on Linux `libdbus-sys` and `alsa-sys` already link system C. MSRV stays
  `1.98.1`: a dependency that needs a newer compiler is refused unless the toolchain
  pin moves by decision. Each account gets one `.db` beside the config, created
  `0600`, opened `journal_mode=WAL`, `synchronous=FULL`, `cache_size=-256`,
  `mmap_size=0`, a bounded journal and `fullfsync` on macOS; schema version 1
  lives in `meta` with the sealed archive key and sealed state blob, and
  `messages`, `ranges`, `chips` carry the rest. A record's address is inside its
  own plaintext and checked on read, so `sealed`'s fixed AAD cannot be used to
  move or replay a row. The chat key is HMAC-SHA256 of the chat id under a key
  derived from the file key, not a clear id, because a clear id publishes the
  social graph to anyone who can read the file; `hmac` sits beside `sha2` in the
  workspace and rides a version already in `Cargo.lock`. Q-04's `fullfsync`
  commit latency was measured this stage on this host (system SQLite 3.54.1,
  200 single-row commits per run, two runs): median **4.020 ms per commit with
  it on** against **0.052 ms off**, mean 4.244 / 0.062 ms, p95 6.651 / 0.086 ms.
  `fsync` alone does not flush the drive cache on macOS, so `FULL` without
  `fullfsync` is weaker there, and 4 ms is paid once per coalesced batch rather
  than once per message — inside the 500 ms write window, so the setting stays.
  Sign-out removes the database and its WAL, shared-memory, journal and salt
  siblings. The legacy `history.json` is left untouched with one warning.

- **Why the archive is bounded by a limit, with no eviction:** this supersedes
  the "Why the bounds are 200 per peer, 32 peers, 8 MiB of text and 500 chats"
  entry above. Those were the bounds of a working set; the archive keeps every
  message of every conversation it is given, so a per-peer row cap would delete
  history the reader asked to keep. Q-02's answer is a configured
  `history_limit_bytes` — default `DEFAULT_HISTORY_LIMIT_BYTES` (1 GiB), `0`
  meaning no limit, `TELEVIM_HISTORY_LIMIT_BYTES` the environment form. A heavy
  account's text is roughly 150 MB, so 1 GiB holds it with room for media
  metadata and the reaction table; a smaller default would stop downloads on an
  ordinary account within a year, and `0` serves a reader who wants everything
  and accepts the disk. Evicting least-recently-read conversations was rejected:
  it contradicts the offline promise, and a reader whose history silently
  shrank would have no way to know which conversation lost it. Past the limit,
  older history stops downloading and the status line says `archive full —
  older history stops here`. Fullness is a latched `History::full` flag fed by
  `HistoryFile::full(limit)`, the SQL-backed `text_bytes()` against the configured
  limit; it is read only while an older page is wanted and only until it first
  says full, because bytes do not shrink until sign-out clears the flag. The
  in-memory `HISTORY_CACHE_DEPTH` window still bounds what the screen draws,
  not what the archive stores. No stored row is deleted to make room; the
  declared disk and resident worst cases are in [`memory.md`](./memory.md).

- **Why reactions and pins are persisted beside the messages:** this supersedes
  the "not persisted" claim in the "Why a message's reactions live beside the
  window instead of on `Message`" entry above and the matching pins entry,
  both written when `HistoryCache` ignored the events. `apply_update` now learns
  `ReactionsChanged` and `PinChanged` and writes them to one bounded, sealed
  per-chat `chips` table — 64 reaction entries and 100 pinned ids, the domain
  constants — so a reopen restores a conversation's chips with its messages.
  The cost named in the superseded entry, that chips came only from the page
  that seeded them so a page that stopped arriving took the chips with it, no
  longer holds. The window-side tables stay the view's own state; persistence
  is an addition, not a move. A chip row carries its own chat id in the sealed
  plaintext and is checked on read the way a message record is, so it cannot be
  replayed under another conversation.

- **Why the archive-full answer is read again after a write:** this supersedes
  the "latched `History::full` flag" in the archive-limit entry above, which
  held because bytes only grew. An edit can shorten a message and a deletion
  removes one, so a full archive can fall back under its limit and a latch would
  leave downloads stopped until a restart. `State::note_archive_full` still
  reads the store only while an older page is wanted, and once it says full it
  asks again only after a history write has landed since it was last read, so a
  reader parked at the top of a full archive costs no query per tick.

- **Why a bring-up resumes the stored window instead of asking for its newest
  page:** the window drawn from the store is the run the reader was in, not a
  placeholder a page will replace. Asking for a newest page threw away rows
  already on screen and re-downloaded history the store held, so a launch,
  `:reconnect`, an automatic reconnect and `:retry` over an open conversation now
  keep the window and anchor a fresh `HistoryCursor` at its newest stored id;
  the next pass asks only for messages after it. The newest page is no longer
  the answer to `Ready`, so a forward page that reaches the end is what confirms
  the run: `App::tail_confirmed` clears `cached` and ends the waiting label, and
  the page appends behind the stored rows rather than replacing them. The old
  rule of clearing stale anchors on bring-up is kept — a cursor, jump or retry
  from the feed that ended describes a run that is gone. A window the wire
  filled is not a resume and still follows the old path.

- **Why reaction completion uses a dated static set and refuses outside it:** `+` now
  opens the same `:shortcode` popup as the message bar, but its candidates come from
  a fixed list of the 73 reactions Telegram accepts on the free tier (Bot API 10.5,
  checked 2026-11-28) in `crates/tui/src/emoji.rs`, not from a
  `messages.getAvailableReactions` call or a chat's `available_reactions`. An
  autocomplete list does not warrant a network round trip or per-account state, and
  custom and paid reactions stay outside it. A glyph outside the set answers
  `That emoji is not a reaction.` in the bright status ink, keeps the typed text and
  sends nothing; a glyph typed with U+FE0F is sent as the set's own string (`❤️`
  sends `❤`), so the wire carries the glyph Telegram calls a reaction. The server
  stays the authority on whether a reaction lands — this is a local answer to a
  glyph that could never be one, not a prediction of the server's reply. The date
  travels with the set because the enumeration ages: a glyph added after
  2026-11-28 is refused locally until the list is updated. Nothing earlier here
  says what a `:` line may complete, so this adds the rule rather than superseding
  one. See [`product.md`](./product.md) and [`DESIGN.md`](../DESIGN.md).

- **Why recording uses the playback stack and an in-memory upload:** the earlier
  attachment decision excluded voice recording. The native client now opens
  the default CPAL input only after confirmation, converts it to mono at 48 kHz
  and encodes Ogg Opus on a worker. Reusing the installed codecs and device
  layer avoids a separate FFmpeg installation. A five-minute limit bounds
  capture. Cancellation discards the note without leaving a temporary file.
  A second confirmation authorizes upload. The app keeps failed recordings
  only in memory so retries cannot read a different file or outlive the account.
  An album similarly has one confirmation and one retry source because Telegram
  accepts the group in one request. The caption belongs to its first item.
