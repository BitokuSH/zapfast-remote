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
