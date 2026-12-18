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
