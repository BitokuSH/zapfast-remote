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

#### Step 2.3 outcome

`zapfast-server run [--data-dir <folder>] [--listen <host:port>]` now
listens: TLS 1.3 with the server's own certificate, a WebSocket inside it,
the handshake, then the hub of step 2.2. The default address is every IPv4
interface on port 47130 (no ADR named one; 47119 is the desktop's own
single-instance port). Until the device store of step 2.4 the binary runs
with `NoDevices`, so it refuses every desktop.

- Certificate (`server/identity.rs`): on first start an ECDSA P-256
  self-signed certificate (rcgen's default validity, 1975 to 4096) and its
  key are written as one PEM file, `state/server/identity.pem` in the data
  directory, with mode 0600 in a 0700 folder, staged and renamed in one
  step. Later starts reuse it. A file open to others is refused, as the
  archive key file is, and a file without both a certificate and a key is
  refused and kept, never replaced: desktops pinned its fingerprint.
  `Identity::fingerprint` is the SHA-256 of the certificate's DER
  (`remote::tls::Fingerprint`, 64 lowercase hex digits), for the pairing
  secret of 2.4. `Debug` shows only the fingerprint.
- Transport (`remote/websocket.rs`, `remote` and `server`): `WebSocket<S>`
  implements Phase 1's `Transport` over tokio-websockets, one binary message
  per encoded message. Both sides cap a WebSocket message at
  `MAX_MESSAGE` (the codec's `MAX_FRAME`, 1 MiB), so a longer one closes
  the connection before it is read; a text message is malformed. A receive
  that hears no binary message for the idle timeout fails with the new
  `TransportError::Idle`, and the caller closes. The timeout is
  `IDLE_TIMEOUT`, 30 s, ADR-006's; a client sends a `Ping` every `HEARTBEAT`
  (10 s) when it has nothing else to say and the hub answers `Pong`.
  WebSocket-level pings do not count.
- Listener (`server/listener.rs`): each accepted connection has
  `HANDSHAKE_TIMEOUT` (10 s) for TLS, the upgrade and its `Hello`, and at
  most `PENDING_HANDSHAKES` (64) wait at once. The `Hello` is checked for the
  protocol version first (ADR-012), then handed with the peer address to a
  `DeviceVerifier` (`server/devices.rs`), the seam 2.4 fills with the device
  store; it returns `Admitted { device, issued_key }` or a `Refusal`. A
  refused connection gets its `Refused` frame and is closed; a first frame
  that is not a `Hello` gets `Error`. A welcomed one gets `Welcome` with the
  hub's account list, then goes to `HubHandle::attach` under its device id.
- Client (`remote/connector.rs`, `remote`, and server tests): `connect`
  dials `host:port`, accepts exactly the certificate whose fingerprint was
  pinned (a rustls `ServerCertVerifier` comparing the SHA-256; no CA, no
  host name, no dates, SNI off; the handshake signature is still verified),
  upgrades, sends the `Hello`, and returns the connection and `Welcome`, or
  a `ConnectError` that tells a wrong certificate, a refusal, a timeout
  (`CONNECT_TIMEOUT`, 15 s) and the network apart.
- Logs say what happened by kind: no address, key, code, certificate or
  frame content. The binary logs the port it listens on and whether it made
  a certificate.
- Dependencies, all from crates.io and already in the tree at these
  versions: `tokio-rustls` 0.26 and `futures-util` 0.3 (`sink`), optional
  under `remote` and `server`; `rcgen` 0.14 (`crypto`, `pem`, `ring`) and
  tokio-websockets' `server` feature under `server`. `cargo tree --locked -e
  normal --prefix none | sort -u` still lists 829 lines for the default
  build and 479 for the server build; `Cargo.lock` only gains the three
  names in ZapFast's own dependency list.

Tests (real sockets on `127.0.0.1:0`, the client's own connector, recording
workers, a temporary data directory, fixture device ids and keys): a paired
device is welcomed with the account list, then a `ListAccounts` reply and a
`Pong` come back through the hub; the client refuses a certificate it did
not pin (all zeros, or another server's) and still accepts its own; a newer
protocol is refused with `VersionMismatch` naming the server to update; a
wrong key, an unknown device and a revoked one are refused; `NoDevices`
refuses a device and a pairing code; with a 300 ms idle timeout a silent
connection is closed while one sending a `Ping` every 100 ms stays open; a
message one byte over `MAX_MESSAGE` closes its connection and the server
carries on; the fingerprint survives a restart over the same data
directory and the old pin still connects; the identity file is 0600 in a
0700 folder, one made 0644 or 0640 is refused and left untouched, one
without both halves is refused and kept; `--listen` parsing; fingerprint
hex round trip. The WebSocket transport alone, over memory: frames both
ways and a close, a message over the limit refused before it is read, and
silence past the idle timeout.

Checked on Linux (x86_64) only: `cargo fmt --all --check`; `cargo clippy
--locked --all-targets -- -D warnings`, with `--all-features`, with
`--no-default-features --features server`, and `--lib --features remote`;
`cargo test --locked --all-targets` (lib 2892 passed, 25 ignored), with
`--all-features` (lib 3003 passed, 25 ignored) and with
`--no-default-features --features server` (lib 1270 passed, 7 ignored);
`RUSTDOCFLAGS='-D warnings' cargo doc
--locked --all-features --no-deps`. `zapfast-server run --listen
127.0.0.1:0` was started against an empty data directory, made its
certificate file (0600) and listened until a timeout stopped it. A build
with `remote` alone still stops at the archive key store, as step 2.1
deferred.

Deferred: pairing, the device store, revocation and rate limiting (2.4;
the verifier receives the peer address for it). The client's heartbeat
loop and reconnecting are Phase 3; here a client sends its `Ping`s itself.
Between `Welcome` and `attach` a broadcast can be missed; the link states
that attach sends cover what matters now, and the replica's resync
(Phase 5) covers the rest. Only Linux was run.

### 2.4 Pairing and devices

- `zapfast-server pair [--address host:port]` prints the secret (ADR-005).
- Pairing exchange issues the device key; only its hash is stored.
- `zapfast-server devices`, `devices revoke <id>`, `status`.
- Rate limiting of failed codes and keys per address.

#### Step 2.4 outcome

`zapfast-server run` now admits paired desktops from a device store, and
the binary has `pair --address <host[:port]>`, `devices`, `devices revoke
<id>` and `status`, each taking `--data-dir` as `run` does.

- Pairing secret (`remote/pairing.rs`, `remote` and `server`):
  `zapfast-remote:1:` then base64url without padding of one length byte,
  the address `host:port` in UTF-8 (1 to 255 bytes), the 32 bytes of the
  certificate's SHA-256 and the 16 bytes of the code, the order ADR-005
  names. `PairingSecret::parse` names what is wrong by kind (not a secret,
  another layout version, encoding, length, address) without echoing the
  text; `to_text` is the only way to the text, and `Debug` hides the code
  and the address. `PairingSecret::hello` builds the desktop's pairing
  `Hello`, whose code travels as base64url in `DeviceAuth::Pairing`. An
  address given to `pair` without a port gets 47130.
- Device store (`server/device_store.rs`): `state/server/devices.json`
  beside the certificate, mode 0600 in a 0700 folder, JSON with a layout
  version, the next device number, each device (id, name, SHA-256 of its
  key, created, last seen, revoked, as Unix seconds) and each waiting code
  (SHA-256, expiry). Codes live 10 minutes (ADR-005), one use; at most 32
  wait, expired ones are dropped on every write. Pairing consumes the code
  and issues device id `1`, `2`, ... (never reused, safe to log) and a
  256-bit key from `getrandom`, returned once in `Welcome`; only digests
  are stored and compared byte by byte without stopping early. A name the
  desktop sent is trimmed, stripped of control characters and cut to 64
  characters. A wrong key for a known id is `UnknownDevice`; the right key
  of a revoked device is `Revoked`. Last seen is rewritten at most once a
  minute.
- Concurrency with a running server: every operation, in any process,
  takes an exclusive `File::lock` on `devices.lock`, reads the file afresh,
  and replaces it by writing, syncing and renaming a private staging file.
  So `pair` and `devices revoke` work while `run` serves, no write is lost
  and nobody reads half a file; the server reads the file on every
  handshake, so a new code works at once. The verifier runs on a blocking
  thread (`spawn_blocking`) since it touches files.
- Revocation: `watch_revocations` reads the revoked ids every 2 s and hands
  them to `HubHandle::disconnect_devices`, which drops every connection of
  those devices (it sends the whole set each time, so a device welcomed
  just before its revocation is dropped too). The next handshake is
  refused `Revoked`.
- Rate limit (`server/rate_limit.rs`, in memory): 5 failed codes or keys
  per IP address (any port) within 60 s, after which that address is
  refused `RateLimited { retry_after_secs }` without its code or key being
  looked at, until the oldest failure is a minute old. At most 4,096
  addresses are remembered, the quietest forgotten first.
- A store that cannot be read (open to others, damaged, I/O) stops `run`,
  `pair`, `devices` and `status` with a message, and at a handshake answers
  the new wire value `Refusal::Unavailable` so a desktop does not take its
  key for unknown. A store open to others is refused and never rewritten.
- `DeviceVerifier::verify` takes the whole `Hello` (for the device name).
  `Identity::load` reads the certificate without making one, for `status`.
- `status` prints the version, protocol, the listen address `run` would use
  (`--listen` or the default), the fingerprint, and the numbers of
  accounts, active and revoked devices and waiting codes; no secret.
  `pair` prints the secret alone on stdout (the operator's copy, not a
  log) and its lifetime on stderr; the subcommands start no logger.
- Logs: "device N paired", a connection closed because its device was
  revoked, a handshake held back, and store errors by kind; never a code,
  key, secret, address or device name.
- No new dependency: `base64`, `getrandom`, `sha2` and `serde_json` were
  already direct ones. `cargo tree --locked -e normal --prefix none | sort
  -u` lists 829 lines for the default build and 479 for the server build;
  `check-dependency-sources.py` passes.

Tests (fixture names and addresses; every code and key made by the store):
the secret round-trips, with IPv6 and a 255-byte address, and each parse
error by kind; the code survives `Hello`; `Debug` of the secret, code,
store, admission and hellos shows no code, key or secret text. Store: a
code pairs once and the key admits after, the file holds only digests;
two pairings get different ids and keys; an expired code, a wrong code, a
malformed one, a short or wrong key and an unknown id are refused; a
device revoked by a second store over the same folder is refused, and a
wrong key for it says `UnknownDevice`; failures are rate limited per
address, other addresses go on, and a window later it may try again; a
file made 0644, 0640 or 0606 is refused at open and at a handshake
(`Unavailable`) and left untouched; a new folder is 0700; a damaged file
is refused, not replaced; eight threads with their own stores pairing at
once lose none of 24 devices. Over real sockets on `127.0.0.1:0`: pair,
ping, reconnect with the issued key (no key the second time), reuse of the
code refused; an expired code refused; a secret naming another
certificate is refused by the client before the code is sent, and the code
still pairs; a connected device revoked from another store is
disconnected and then refused; three wrong keys then the right one is
`RateLimited`; and a scripted session (pair, reconnect, reused code, wrong
key, revoke, refused) whose captured log holds none of the secret text,
its payload, the code (base64 or hex), the key (base64, hex or bytes), the
address or the device name. The binary: dates, default port, arguments
around flags.

Checked on Linux (x86_64) only: `cargo fmt --all --check`; `cargo clippy
--locked --all-targets -- -D warnings`, with `--all-features` and with
`--no-default-features --features server`; `cargo test --locked
--all-targets` (lib 2892 passed, 25 ignored), with `--all-features` (lib
3028 passed, 25 ignored) and with `--no-default-features --features server`
(lib 1295 passed, 7 ignored); `RUSTDOCFLAGS='-D warnings' cargo doc
--locked --all-features --no-deps`. By hand: `status` and `devices` on an
empty data directory, `pair` without and with `--address`, `revoke` of an
unknown id, `run --listen 127.0.0.1:0` serving with the store, and `run`
and `devices` refusing a store made 0644.

Deferred: the desktop's pairing dialog, keeping the key, address and
fingerprint in the OS keyring, and reconnecting (Phase 3). The rate limit
is per process and forgotten on restart. Revocation reaches a running
server by polling, within about 2 s, not at once. `status` cannot tell
whether a server is running or the address it is reachable at, only the
listen address it would use; it creates the private server folder and
lock file if missing. Revoked devices stay listed; there is no command to
forget one. The secret's address is whatever the operator passes; nothing
checks it reaches the server. Only Linux was run; the file lock and
rename are std's on macOS and Windows, compiled for Linux only.

### 2.5 Blob store (ADR-008)

- Download blobs by reference with chunking and progress, backed by the
  worker's existing download and cache code.
- Upload store with expiry and a size cap.

#### Step 2.5 outcome

Desktops can now fetch the files the server's events name and upload the
files their actions send. Both are requests the hub answers itself; no
worker sees them.

- Wire: `RequestBody::Blob(BlobRequest)`, with `Fetch { blob }` (the
  request names the blob's account) and `Upload { name, size }`
  (server-wide). New replies `UploadReady { upload }` and `Uploaded {
  upload }`, and new `RequestFailure`s `BlobGone`, `TooLarge`, `StoreFull`,
  `UploadBroken` and `Busy`. Conversion refuses a blob request as
  server-wide, reply routing drops the hub's own answers, and the wire test
  lists the two replies as the wire's own.
- Downloads (`server/blobs.rs`): the hub resolves the blob in the account's
  table of published files (`files.rs`, filled only by the worker's
  events), so a client names a blob, never a path. A task of its own then
  resolves the path on disk (links and `..` included) and serves it only if
  it lies inside the account's cache folder or its saved stickers; the
  session, the archive, another account's files and folders are refused as
  `UnknownBlob`, a file gone from disk is `BlobGone`. It reads one
  `BLOB_CHUNK` (256 KiB) at a time into the connection's blob queue
  (`BLOB_QUEUE`, 4 chunks), whose chunks carry the request id as their
  stream and the file's length, so offset over total is the progress and
  the chunk reaching the total is the last; an empty file is one empty
  chunk. At most `MAX_FETCHES` (8) run per connection, else `Busy`. A
  `Cancel` aborts the task and answers `Cancelled`; chunks already queued
  may still arrive. Media not downloaded yet has no blob: the client sends
  the existing `Download` (or `DownloadMotion`, `FetchAvatar`,
  `FetchStatusMedia`) first, as ADR-008 now notes; nothing in the
  worker's download code changed.
- Slow consumers: the connection's task sends a chunk only after every
  control frame already waiting, so replies, notices and pongs overtake a
  download, and a download waits on its bounded queue instead of filling
  the control queue, so the file is read only as fast as the client takes
  it and at most one queue of chunks is in memory. The slow consumer policy
  stays: a client that reads nothing fills its control queue with what else
  it is sent and is disconnected, and a download whose chunk waits
  `BLOB_STALL` (60 s) disconnects its connection as too slow. Other
  connections are never held up, since the hub never waits on one.
- Uploads (`server/uploads.rs`): `cache/server/uploads/` in the data
  directory (`DataDir::uploads_dir`), emptied and made 0700 at every start,
  since no upload id outlives the process. `Upload` reserves its size up
  front: at most 2 GiB a file (`MAX_UPLOAD`, WhatsApp's document limit and
  the size `attachment_deadline` is reckoned for; the app has no other
  sending limit, the 64 MiB one is for automatic downloads), 4 GiB and 1,024
  uploads in all, else `TooLarge` or `StoreFull`. The connection's task
  writes the chunks, in order, from offset 0, each naming the size, into
  `<id>/<name>` (folder 0700, file 0600, created on the first chunk),
  flushing each and syncing the last, then the hub answers `Uploaded`. The
  name keeps only its last component, control characters become `_`, and
  it is cut to 200 bytes keeping the extension (`file` if nothing is left),
  since a document is sent under its file name. A chunk out of order, past
  the size or without it, or a failed write discards the upload with
  `UploadBroken`; a chunk naming no upload of the connection's is dropped.
  The table is shared by the hub and the connections' tasks behind a mutex
  held only to look up and update entries, never across file I/O, the one
  lock in the hub.
- Actions resolve an `UploadId` through the store (`UploadedFiles`) only
  for the device that uploaded it and only once whole; the uploading
  device's other connections may name it, another device gets
  `UnknownUpload`. A refused send's files map back to their uploads. An
  upload expires after an hour (`UPLOAD_EXPIRY`) with no chunk written and
  no action naming it; the hub sweeps every quarter of the expiry, at most
  once a minute. Closing a connection discards its unfinished uploads, and
  a `Cancel` of the `Upload` request discards it and answers `Cancelled`.
  `HubConfig` gained `uploads` (`UploadLimits`) and `blob_stall` for tests.
- Logs carry connection, upload and account numbers, sizes and failure
  kinds; never a file name, path, chat or message.
- No new dependency: tokio's `fs` and `io-util` were already enabled.
  `cargo tree --locked -e normal --prefix none | sort -u` lists 829 lines
  for the default build and 479 for the server build;
  `check-dependency-sources.py` passes.

Tests (fixture files in a temporary data directory, fixture names, no
media): in the hub over loopback, a blob streams in three chunks with
offsets 0, 256 KiB and 512 KiB and reassembles byte for byte to the asker
only, and an empty file is one empty chunk; an unpublished blob, a blob
asked under another account, no account and an unknown account are
refused, and a published file deleted from disk is `BlobGone`; the
archive, another account's media, a path climbing out with `..`, a link
out of the media folder and the media folder itself are each refused with
no chunk, while a link inside it is served; a cancel mid-download is
answered `Cancelled`, fewer than all 16 chunks come and the connection
carries on; while a client with a two-message link reads nothing during a
4 MiB download, another client gets its pong and a notice within a second,
and the slow client's notice overtakes every chunk not yet on its link; a
client that takes no chunk for the stall time is disconnected; an upload
of 260 KiB comes back as `SendFiles`' path under the upload folder with its
name and bytes, 0600 in 0700 folders, another device's action naming it
fails `UnknownUpload` and the same device's second connection may use it;
uploads over the file and total caps and one naming an account are
refused; a chunk with a gap breaks the upload; an upload unused past its
expiry has its folder removed and cannot be named; closing a connection
removes its partial upload and keeps its finished one; a cancel removes
an upload and a later chunk goes nowhere; leftovers are removed at start.
Over real sockets, a fetch and an upload of 512 KiB cross TLS whole. The
store alone: name cleaning, privacy of folders and files, per-device
naming, unfinished uploads, the empty file, caps by size, total and count,
chunks that do not fit, another connection's chunks, discarding on close,
expiry and naming that keeps an upload, startup cleanup. Wire: every new
request, reply and failure round-trips through JSON and the codec.

Checked on Linux (x86_64) only: `cargo fmt --all --check`; `cargo clippy
--locked --all-targets -- -D warnings`, with `--all-features` and with
`--no-default-features --features server`; `cargo test --locked
--all-targets` (lib 2892 passed, 25 ignored), with `--all-features` (lib
3053 passed, 25 ignored) and with `--no-default-features --features server`
(lib 1320 passed, 7 ignored); `RUSTDOCFLAGS='-D warnings' cargo doc
--locked --all-features --no-deps`.

Deferred: sending a sticker pack from a desktop (`SendStickerPack`): the
worker reads packs from its own pack folders, which uploads do not make
yet, so it still fails `UnknownUpload`. A fetch does not resume from an
offset, and an upload cannot continue on a new connection; both start
again. Chunks of a cancelled download already queued still arrive (at most
the blob queue and the link's buffer). A fetch of media not downloaded
does not start the download itself; the client sends `Download`. An
upload's space is reserved for its declared size until it is used up or
expires, and a file named by an action may be deleted by expiry an hour
after its last use even if the worker is still sending it (sends copy the
file into the media cache when they start, so only a send held up for an
hour is affected). Expired unfinished uploads leave their cancel entry
until the connection closes. The desktop's side (fetching, caching and
uploading) is Phase 3. Only Linux was run.

### 2.6 Packaging for development

- A multi-stage `Dockerfile.server` and a compose example with a named volume
  and the key file as a mounted secret. The existing `Dockerfile` (the checks
  image) is left alone.
- Graceful shutdown on SIGTERM: stop accepting, flush batches, close workers.

#### Step 2.6 outcome

`Dockerfile.server` builds the headless server and `contrib/server/compose.yaml`
runs it; `zapfast-server run` now stops cleanly on SIGTERM or SIGINT.

- Image: a build stage on `rust:1.98.0-slim-bookworm` (the toolchain of
  `rust-toolchain.toml`, Debian 12 as releases build on) with only
  `build-essential pkg-config cmake perl git ca-certificates`: cmake builds
  libopus, perl and a C compiler the vendored OpenSSL and SQLCipher, a C++
  compiler openh264, git the git dependencies. The server build pulls no
  bindgen, so there is no clang, ALSA, PipeWire or GL package. It runs
  `cargo build --locked --release --no-default-features --features server
  --bin zapfast-server`. The runtime stage is `debian:bookworm-slim` with
  `ca-certificates` and `libstdc++6` (the only library `ldd` shows beyond
  libc, libm and libgcc_s), user `zapfast` (uid 10001), `ZAPFAST_DATA_DIR=/data`
  as a volume, `ZAPFAST_KEY_FILE=/run/zapfast/archive-keys`, port 47130, and
  `zapfast-server run --listen 0.0.0.0:47130` as the default command, so the
  same image runs `pair`, `devices` and `status` through `exec`. The checks
  image `Dockerfile` and its `.dockerignore` (which sends no context) are
  untouched; `Dockerfile.server.dockerignore` gives this build its context
  without `target/` and `.git/`.
- Compose: `contrib/server/compose.yaml` with named volumes `data` and
  `keys`, the port, `init`, `restart` and `stop_grace_period: 30s`, with the
  `pair`, `devices` and `status` commands in its header. The key file is not a
  compose `secrets:` entry: those mount read-only, and adding an account
  writes its key (step 2.1), by renaming a staged copy over the file, which
  also rules out a single-file bind mount. So the file lives in a folder
  the server can write, here its own `keys` volume apart from `data`, so a
  copy of the data alone cannot open an archive; a host folder or, once every
  account is added, a read-only mount are the alternatives, explained in the
  file.
- Shutdown (`server/shutdown.rs`): `run` waits for SIGTERM or SIGINT
  (`tokio::signal`, the tokio `signal` feature; Ctrl+C on other platforms),
  stops the revocation watcher and the listener, then `HubHandle::shutdown`.
  The hub now forgets each connection instead of aborting it, which ends the
  connection's task and closes its WebSocket with the close handshake; a
  task still open after 2 s (`CONNECTION_GOODBYE`) is aborted. Then each
  account's worker is asked to stop, which finishes the archive batch it is
  writing, and waited for up to 10 s. The whole stop has `GRACE`, 25 s; if
  that runs out the process exits anyway (SQLite rolls back what was cut
  short). The exit code is 0 either way. No new dependency crate: `cargo tree
  --locked -e normal --prefix none | sort -u` still lists 829 lines for the
  default build.
- Test: `shutting_down_closes_connections_and_stops_accepting` (real TLS
  sockets, two paired clients): graceful stop returns true, both clients see
  the close and finish the handshake in under a second, so the server's tasks
  ended by themselves and not by the abort; a new connection is refused and
  the hub is gone. The signal itself is not tested in-process.
- By hand: the release server build was run on an empty data directory,
  listened, and exited 0 on SIGTERM after logging "stopping", "hub stopped"
  and "stopped". Idle memory with **no account**: 11.9 MB resident (VmRSS,
  release build, Linux x86_64, 5 s after start). That says nothing about
  NFR-4 for an account.
- Not verified: the image was not built and the compose file was not started,
  since this environment has the Docker client but no daemon. The Dockerfile
  was checked by reading and by running its build command and `ldd` locally,
  and `docker compose config` accepts the compose file.

## Phase 2 outcome

Steps 2.1 to 2.6 are done. The server runs headless, pairs desktops, serves
them over pinned TLS, streams blobs, runs in a container and stops cleanly.

Exit criteria:

- `docker compose up` gives a server, `pair` prints a secret: written and
  checked as far as possible without a Docker daemon; **the image build and
  `compose up` need running once by the maintainer**. A test client linking a
  real WhatsApp account by QR through it needs a real account and is the
  maintainer's. Not met until done.
- The server stays connected with no client and shows the account as
  unavailable throughout: the hub keeps each account's worker running with no
  connection and tests cover accounts listed with their link state, but no
  real account was connected here. **Needs the maintainer's real link.**
- Idle memory for one account against NFR-4 (200 MB): **not measured**, it
  needs a linked account. Only the no-account figure above (11.9 MB) exists.

Deferred to later phases: the desktop's client, pairing dialog and
reconnecting (Phase 3); presence, typing and multi-client behaviour (Phase 4);
the replica and offline use (Phase 5); call media (Phase 6). Everything in
Phase 2 was run on Linux x86_64 only.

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
