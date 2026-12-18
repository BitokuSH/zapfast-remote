# Phase 2: Server

Goal: `zapfast-server` runs headless, hosts WhatsApp accounts, pairs devices
and serves several clients over pinned TLS (ADR-004, 005, 013, 014).

## Steps

### 2.1 Headless worker

- Apply the fixes listed by spike 0.3 so `backend::worker` compiles and runs
  under `server` without `gui`, as the ten ordered commits of its write-up
  ([spike 0.3](spike-0.3-headless-worker.md)). Until Phase 6 the null call
  media leaves every call ringing on the phone only.
- A `KeyStore` choice for the archive key: the OS keyring on desktops, the key
  file on the server (ADR-013). A missing key stops the account.
- Server paths: a data directory with the desktop's `accounts/<id>/` layout.

#### Step 2.1 outcome

`cargo check --no-default-features --features server --all-targets` builds
the library, `zapfast-server` (still a stub that prints its version) and the
tests without `gui`; clippy passes with `-D warnings` and the library's 1,229
tests pass there. The default build is unchanged: `cargo tree -e normal`
still lists 829 crates, the server build 479 on Linux (485 for macOS and
Windows targets), with no egui, eframe, winit, cpal, rodio, nokhwa,
linuxvideo, rfd, fastframe-audio, sonora or OS keyring store.

- Moved, re-exported from the old paths: `PAGE`, `AttachmentId`, `SPEEDS` and
  `supported_speed` to `model`, `fill` to `i18n`, the view-once check to
  `util`. A sent video's poster decodes in `mp4_poster`, with RGBA frames.
- `model::Rgba` (premultiplied, the layout egui uploads) replaces
  `egui::ColorImage` in `PicturePreviewReady`, `CallVideo` and `VideoTick`;
  the window takes the pixels without a copy.
- Without `gui` the `Waker` is `remote::waker::Waker`, which calls what its
  owner asked for (the hub, in step 2.2).
- `calls::media` is the call's devices: the real microphone, speaker, camera
  and picture conversion with `gui`, stand-ins otherwise. Without devices
  (`media::AVAILABLE` false) every offer rings on the phone only through
  `ring_on_phone_only`, as group offers do while group calls are off, and
  placing or joining a call is refused. Phase 6 replaces the stand-ins.
- Archive keys (ADR-013): `local` keeps the OS keyring; otherwise
  `remote::key_file::Store`, a keyring-core `CredentialStoreApi` over the file
  `ZAPFAST_KEY_FILE` names: one line per archive identity, created on first
  use with mode 0600, rewritten atomically, refused when open to others. A
  missing variable, file or key stops the archive exactly as a missing
  keyring entry does. Adding an account writes its key, so the file must be
  writable then; a read-only mounted secret works once every key is in it.
- `cfg(gui)` on the Local-class commands that open dialogs, the opener, the
  wallpaper and updates (21 commands, 2 events, their worker arms and
  helpers), on `Action`, the window's `Settings`, the logo raster and GNOME's
  clock, and on the tests that need the window or devices (the remote
  conversion tests build the demo app, so they run with `gui` only).
- `Cargo.toml`: 41 dependencies optional under `gui`, the 3 OS keyring stores
  under `local`, `demo` implies `gui`; the `zapfast` binary, `update_flags`,
  `packaging_macos`, `macos_menu` and the `aec_replay` example require `gui`.
- CI's quality job checks, lints and tests the server build.

Deferred: the remote-only client (`gui,remote` without the engine) is
Phase 3; a build with neither `local` nor `server` has no key store. macOS
and Windows were only resolved (`cargo tree --target`), not compiled. The
key file's entries follow the archive folder's path, as the keyring's do, so
moving the data directory needs its keys copied (`copy_archive_key`). The
server's data directory layout (ADR-013) comes with the hub in step 2.2.

### 2.2 Hub

- `remote::server::Hub`: owns one worker per account, a bounded queue per
  connection, reply routing by request id, and the list of accounts.
- Slow consumer policy: a full queue disconnects that client.
- Server-wide requests: list accounts, add account (relay `LinkStatus`, QR and
  pair code to the asking connection only), remove account.

#### Step 2.2 outcome

`src/remote/server/` (feature `server` only) holds the hub; nothing in it
listens on the network yet, so connections arrive through
`HubHandle::attach` as any `Transport` (the Phase 1 loopback in tests),
already authenticated. `zapfast-server run [--data-dir <folder>]` starts it
over the data directory with the headless worker for each account; anything
else prints the version.

- Data directory (`data.rs`): `--data-dir` or `ZAPFAST_DATA_DIR`, never
  guessed, laid out by `paths::AppDirs::under` as the desktop's
  `state/accounts/<id>/` and `cache/accounts/<id>/`. The accounts are the
  numbered folders under `state/accounts/`; a new one takes the next number.
  There is no roster file. Keys stay in `ZAPFAST_KEY_FILE`.
- The hub (`hub.rs`) is one task that owns every account's `Backend` and
  every connection, so nothing is locked. Each connection has a task that
  reads its frames in and writes its queue (`OUTGOING_QUEUE`, 256 messages)
  out. The hub only `try_send`s: a full queue disconnects that connection
  (its task is aborted and its transport closed), and the others carry on.
  Workers emit into their unbounded event channel and wake the hub through
  the headless `Waker`; a build with `gui` (only `--all-features`) has the
  window's waker, so there the hub polls every 50 ms instead.
- Every connection hears every account (one connection per desktop,
  ADR-004). A Broadcast goes to all of them as a `Notice`, a Local event to
  none, a Reply to the connection that asked.
- Reply routing (`routes.rs`): the worker's events carry no request id, so
  each request that expects a reply leaves an entry keyed by what the reply
  repeats (chat, message, query, privacy kind, invite code, permission) and
  the reply goes to the oldest entry with that key. Numbers a client chose
  (`CreateGroup` and `NewContact` `request`, `ListChatShared` `request`, a
  status post's `attempt`) are replaced by the hub's own before the worker
  sees them and put back in the reply, so two clients counting from one
  cannot collide. A refused send is matched by chat and what it carried,
  else by chat alone. An upload's first progress report is matched by chat
  to a `SendFiles` (one per file) or `SendImage`, then follows the worker's
  number to its end; a `Cancel` of the request cancels its upload gates,
  and a call's cancel flag as in Phase 1. `Receipts` goes to whoever asked
  last (the worker has one watched message). `Info` and `Error` with no key
  go to every connection as `Unrequested`; an invite link, code or preview
  nobody asked for, and a hub number with no request, are dropped. Entries
  expire after 10 minutes, at most 1,024 per account, and go with their
  connection.
- Server-wide requests: `ListAccounts` (in folder order, with the name from
  `Me` and whether the link is up) and `AddAccount` (creates the next folder,
  starts its worker, answers `AccountAdded`). A link state's QR code, pair
  code and phone being paired go only to the connection linking the account
  (the one that added it, or the last to send `PairWithPhone`); the others,
  and connections that attach later, hear `Unlinked` without them.
  `RemoveAccount` names its account: the hub stops offering it, the worker
  unlinks and emits `AccountRemoved` (broadcast), then on a blocking thread
  the hub stops the worker, deletes the state and cache folders, and only
  once the archive is gone forgets its key, the desktop's order. New wire
  value: `RequestFailure::Storage`, for folders that could not be made.
- Presence: the hub keeps each connection's last `SetOnline` and tells the
  worker the OR when it changes, so a connection closing takes the account
  offline if it was the last one online. `PresencePolicy::Manual` is
  untouched. Heartbeats, typing and the rest of ADR-006 are Phase 4.
- Blobs: events' files are published to an in-memory table per account
  (`files.rs`, at most 65,536) so a later action can name them; uploads are
  not known yet, so an action naming one answers `Failed(UnknownUpload)`.
- Logs carry connection, device and account numbers, variant names and
  error kinds only.

Tests (`server/tests.rs`, `routes.rs`, `data.rs`, `files.rs`; 19 in all,
fake engine of recording backends, a temporary data directory, fixture
strings only): a reply reaches only the asker; equal client numbers reach
their own client; broadcasts reach two connections and a Local event
neither; an `Error` with no request reaches both; a client that never reads
is disconnected while another receives all 16 notices and a `Pong`; the QR
code reaches only the connection that added the account, the pair code and
phone only the one that asked to pair, a later connection gets the state
without them, and `Debug` of the others' frames shows neither; accounts list
in order with their names; wrong scope and unknown accounts fail; removal
stops the worker, deletes both folders, then forgets the key, after which
the account is unknown; the account stays online while any connection says
so and goes offline when the last one leaves; routing of refused sends,
uploads, unrequested secrets, receipts and expiry.

Checked on Linux (x86_64) only: `cargo fmt --all --check`; `cargo clippy
--locked --all-targets -- -D warnings`, with `--all-features`, and with
`--no-default-features --features server`; `cargo test --locked
--all-targets` (lib 2892 passed, 25 ignored), with `--all-features` (lib
2981 passed, 25 ignored) and with `--no-default-features --features server`
(lib 1248 passed, 7 ignored); `RUSTDOCFLAGS='-D warnings' cargo doc --locked
--all-features --no-deps`. `cargo tree -e normal` for the default build
still lists 829 lines; no dependency was added. `zapfast-server run` was
started once against an empty data directory and stopped by a timeout.

Deferred: the listener, handshake and device authentication (2.3), uploads
and serving blobs (2.5), graceful shutdown on a signal (2.6; `run` stops
when killed, and SQLite rolls back what was cut short). Errors and infos
are not tied to their request, since the worker raises them without one;
the replies matched by key can reach the wrong connection when two clients
ask the same thing at once, which answers both the same way. The worker
words its replies in the default locale, not each client's. A connection
dropping does not yet cancel its call or typing (Phases 4 and 6).

### 2.3 Listener and TLS

- Generate and persist the certificate on first start; serve WebSocket over
  rustls on one port.
- Handshake: `Hello` with protocol version and device auth, `Welcome` or a
  typed refusal (version mismatch, unknown device, revoked).
- Heartbeats and idle timeout.

### 2.4 Pairing and devices

- `zapfast-server pair [--address host:port]` prints the secret (ADR-005).
- Pairing exchange issues the device key; only its hash is stored.
- `zapfast-server devices`, `devices revoke <id>`, `status`.
- Rate limiting of failed codes and keys per address.

### 2.5 Blob store (ADR-008)

- Download blobs by reference with chunking and progress, backed by the
  worker's existing download and cache code.
- Upload store with expiry and a size cap.

### 2.6 Packaging for development

- A multi-stage `Dockerfile.server` and a compose example with a named volume
  and the key file as a mounted secret. The existing `Dockerfile` (the checks
  image) is left alone.
- Graceful shutdown on SIGTERM: stop accepting, flush batches, close workers.

## Tests

- Loopback integration: start a server on `127.0.0.1:0` with a mock account,
  pair a test client, run actions, see broadcasts on two clients.
- Wrong fingerprint, expired code, reused code, revoked device, version
  mismatch, slow consumer.
- A log-scrubbing test: run a scripted session and assert the server log
  contains none of the fixture's message texts, numbers or secrets.

## Exit criteria

- `docker compose up` gives a server; `pair` prints a secret; a test client
  links a WhatsApp account by QR through it (done by the maintainer on a real
  account once).
- The server stays connected with no client and shows the account as
  unavailable throughout.
- Idle memory for one account measured and recorded against NFR-4.
