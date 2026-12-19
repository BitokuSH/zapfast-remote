# Phase 3: Remote client

Goal: paste a secret into the app and use a server's accounts like local
ones. In this phase the client is thin: queries are answered by the server,
and there is no offline use yet.

## Steps

### 3.1 `Backend` gains a second kind

- `Backend::spawn` stays for local accounts. Add `Backend::remote(link,
  account, waker)`, which has the same `send`/events surface, so `Account`,
  `App` and the views do not change.
- `RemoteLink` (`src/remote/client.rs`): one connection per server on the
  client's tokio runtime, shared by that server's accounts; reconnect with
  backoff; resubscribe on reconnect.
- Command routing by class: Actions go to the server, Local commands go to a
  small local worker (file pickers, clipboard, updates, picture editing,
  sticker making, voice encoding), Queries go to the server for now.
- With `engine` off, the modules only the worker needs are compiled out.

#### Step 3.1 outcome

`cargo check --no-default-features --features gui,remote --all-targets`
builds the window without the engine: whatsapp-rust becomes optional under
`engine`, and `cargo tree -e normal` for that build lists 677 lines with no
whatsapp-rust, wacore or waproto. The default build still lists 829 and the
server build 481, both as before this step (Phase 2's notes say 479 for the
server build; it was 481 when this step began); `Cargo.lock` is unchanged. Clippy passes with `-D warnings` for the
default, all-features, server and `gui,remote` builds, and the library's
tests pass in each (2,894, 3,067, 1,323 and 2,270 on Linux).

- Engine gating: the worker, `Backend::spawn`, `read_sync`, the call
  pipeline (`Call`, rosters, the video path), the proxy transport, the
  privacy wire mapping and `transport` are `cfg(engine)`. Pin limits move
  to `backend`; group name and description limits and the default FEC shape
  (`video_rate::DEFAULT_FEC`) are copied out, with engine tests holding them
  to the library's values. Helpers only the worker calls yet (sticker store
  and import, chat export) allow dead code without the engine, with a
  comment. A build with neither `local` nor `server` has no key store and
  refuses to open an archive. `sticker_failure` moves to `util`.
- `remote::client::RemoteLink`: one pinned-TLS connection per server on its
  own thread and runtime, shared by the server's accounts. Backoff doubles
  from 500 ms to a 60 s cap with jitter into the upper half; a rate limit's
  retry time is a floor. Ping every `HEARTBEAT`, dead after `IDLE_TIMEOUT`.
  Revoked or unknown device, version mismatch, wrong certificate or pairing
  code stop the link for good (`ServerState::Stopped`); it never redials.
  `ServerState` is a watch channel for step 3.5.
- `Backend::remote(link, account, waker)`: a router per account sends
  Actions and Queries as requests, runs Local commands in
  `remote::client::local` (pickers, clipboard and picture preparation,
  picture editing, sticker making, updates, the log, locale and proxy), and
  drops Internal ones. Replies are routed by request id (remembered ten
  minutes, at most 1,024); a cancelled flag or upload gate sends `Cancel`.
- Reconnect: requests are not queued while offline (ADR-009). An action the
  person took gets "Not connected to the server"; anything else is dropped.
  After a reconnect each account that was online sends `SetOnline(true)`
  again, so the hub's per-connection presence (ADR-006) is restored.
- Media: `AccountFiles { cache, uploads }` are the seams; until step 3.4
  they are `NoMedia`, and a command whose files cannot be mapped answers
  "This isn't available yet for accounts on a server."
- The client's words live in `util::words`, since the translation template
  reads only the sources it lists and `assets/i18n/` is left alone.
- CI's quality job checks, lints and tests `gui,remote` and fails if the
  engine enters its tree.

Deferred: accounts and the roster (`Account::open` in a remote-only build
still makes a detached backend) are 3.2; the server settings UI 3.3; media
fetch, upload and blob chunks 3.4; the connection state in the window 3.5.
There is no chat-list snapshot on connect until the Phase 5 replica, so a
remote account's window fills only from live events and queries. Local
commands whose helpers live in the worker (profile and group picture
pickers, sticker packs, chat export, link previews, GIFs, storage stats,
saving attachments, chat sounds, call devices) answer "not yet" or do
nothing. The client's proxy setting does not apply to the server link.
Server-wide list and add account requests are not used yet. Only Linux was
built and tested.

### 3.2 Accounts and the roster

- The roster (`src/account.rs`, `paths.rs`) records for each account whether
  it is local or remote, and for remote ones the server id and the server's
  account id. `AccountId` stays unique in the process.
- Client folders for a remote account hold only the media cache (and, from
  Phase 5, the replica).
- Removing a remote account from a client forgets it locally; removing it
  from the server is a separate, explicit action.

### 3.3 Server settings UI (FR-C1 to C3)

- Settings > Servers: paste a secret, name this device, see connection state,
  forget the server. This is one new settings page, not a per-preference
  setting.
- Device key, address and fingerprint go to the OS keyring.
- "Add account" in the account switcher offers "on this computer" or a paired
  server, depending on the build's features. Linking on a server shows the
  same QR and pairing-code screen as today.
- Clear, translated messages for: bad secret, expired code, fingerprint
  mismatch, version mismatch, revoked device, server unreachable.

### 3.4 Media

- Downloads go through blob requests into the client's media cache; progress
  events are produced locally from chunk arrival.
- Sends upload first, then send the action with the upload id; upload
  progress and cancel work as today.
- Avatars, stickers, status media and motion clips use the same path.

### 3.5 Connection state in the window

- The existing `LinkStatus` keeps meaning "server to WhatsApp". A second
  state, "this app to the server", is shown where the link banner is shown
  today. While the server is unreachable the account is disabled as a whole
  (Phase 5 turns this into read-only).

### 3.6 Demo and tests

- The `demo` feature gains a remote account backed by an in-process loopback
  server, so every screen's layout test covers the new states.
- Integration tests: two `Backend::remote` handles on one loopback server see
  each other's sends, edits, reactions and deletions.

## Exit criteria

- A remote-only build links no whatsapp-rust (checked with `cargo tree`).
- On a real server, the maintainer can link, read, send text and media,
  react, edit, delete, search, manage a group and post a status from two
  desktops.
- Every command class Action has been exercised by a test or is on a written
  list of known gaps.
- Linux, Windows and macOS: say which were run and which only compiled.
