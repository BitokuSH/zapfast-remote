# Phase 7: Hardening and release

Goal: make the remote mode safe to run on the open internet, documented, and
packaged.

## Steps

### 7.1 Security review

- Threat model written down: a stranger on the network, a stolen pairing
  secret, a stolen laptop, a copied server disk, a malicious client build, a
  malicious server.
- Review of the handshake, rate limits, frame size limits, blob path
  handling (no client-supplied path ever reaches the filesystem), upload
  caps, and memory bounds per connection.
- Fuzz the handshake and codec for a fixed time in CI.
- Run `/security-review` on the whole remote diff and fix what it finds.

#### Step 7.1 outcome

The threat model is [threat-model.md](../threat-model.md). The remote code was
read against it from the socket inwards, without relying on the earlier
steps' notes, and then fuzzed. Everything of high or medium severity is fixed
and has a regression test; "server" and "desktop" say which side was at risk.

| Severity | What | Status |
| --- | --- | --- |
| High, server | One upgrade request with a path that is no URI made the WebSocket library panic, before any code or key was asked for. The release build aborts on a panic, so any stranger could stop the server and every account on it. Found by the handshake fuzz test. | Fixed: both ends open the WebSocket themselves (`upgrade.rs`) |
| Medium, server | Before a device was admitted, an endless upgrade request was gathered in memory without a limit, and a first frame of any kind was decoded up to 1 MiB | Fixed: 4 KiB for each, 16 KiB in all (`server/doorway.rs`) |
| Medium, server | One address could hold all 64 handshake places, each for two handshake times and longer, and keep every desktop out | Fixed: 16 for one address, one time for the whole handshake |
| Medium, server | Failures were counted by single IPv6 address, of which every caller has at least 2^64 | Fixed: by /64, and IPv4 inside IPv6 by the IPv4 address |
| Medium, server | A paired client could ask for snapshot after snapshot, each a copy of the whole archive at once; a file finished after its connection, account or device was gone stayed on disk | Fixed: one at a time for a device and account, and such files are deleted |
| Medium, server | `SendGif` made the server download any address and send the answer to a chat: a stolen device key could read the server's own network and a provider's metadata service | Fixed: GIPHY over HTTPS only (`convert/gif.rs`) |
| Medium, desktop | A server could turn on the camera in a voice call by asking for it | Fixed: only in a call taken as a video call or after the camera button, and off at once with it |
| Medium, desktop | After hanging up, the microphone stayed open until the server said the call was over, and a muted microphone was still sent to the server | Fixed: closed on hanging up, and muted on the desktop |
| Medium, desktop | A snapshot's schema was only compared with what the same server announced: it could bring triggers, views and further tables, and rows that name this computer's files | Fixed: only the archive's tables and this build's triggers, nothing in the schema trusted, the local tables emptied (`archive/replica_schema.rs`) |
| Medium, desktop | A chat's notification sound could be a path of the server's choice, opened with the next message; on Windows a path to another machine tells it who is asking | Fixed: dropped, as other paths are |
| Low, desktop | A `Sec-WebSocket-Accept` that is too long, a changeset with a table name that is no text, and a refused picture whose size is not the one it says, stopped the app; a sound packet with a far-off number held the speaker's task up for seconds to minutes. The changeset was found by the fuzz test | Fixed |
| Low, server | No bound on a device's connections, the accounts, the reads of a change log, or WebSocket-level pings | Fixed: 8, 32, 32 for a connection, 64 for a connection |
| Low, server | Requests waiting for replies kept whole message texts, up to 1 MiB each and 1,024 an account | Fixed: a digest |
| Low, server | A crash could write a core file with the archives' keys; the example container ran with more than it needs | Fixed: not dumpable on Linux; read-only, no capabilities, no core files, log size bounded |
| Low, server | Each dropped or held-back connection wrote a log line; a device's name could disguise the terminal line it is listed in; a revoked device's uploads and snapshots stayed until they expired | Fixed |
| Low, both | A cancel that came after a download's last chunk had no answer, so the desktop lost one of its eight downloads until it reconnected | Fixed |
| Low, server | Behind a proxy that hides addresses, a stranger's wrong codes hold back everyone for a minute at a time | Open: a valid key would have to be looked at in spite of the limit, which step 2.4 rules out. Written in the compose file and the threat model |
| Low, server | A paired client can send requests faster than the worker takes them, type in any number of chats, and use up the uploads' 4 GiB for an hour | Open: a device may act as the person, and revoking it ends it. A limit would have to be measured against a real history sync first |
| Low, server | `session.db`, the media and the TLS key are readable on a copied disk | Open: the library's store has no encryption; disk encryption is the user's (ADR-013), said in the docs |
| Low, desktop | A server can fill the desktop's disk with a snapshot or a file as large as it likes, and mix up which call the window shows | Open: the sizes are honest ones for a large archive, and the server runs the calls |

Read and found sound: pinning, with the handshake's signature checked, TLS 1.3
only and no 0-RTT; codes and keys (entropy, digests, constant-time comparison,
expiry, one use under the store's lock); frame, chunk and nesting limits, with
no allocation from a claimed length and no decompression on the wire; upload
names and blob paths on the server, copies' names on the desktop; the checks
of account, device and connection on every request; revocation of connections,
calls and downloads; the key files' and folders' modes; keys in `ATTACH`; what
the logs and `Debug` show.

Fuzzing (`remote/fuzz.rs`): ordinary tests on the stable toolchain that change
valid input at random, with no new dependency. They run a fixed number of
rounds with the other tests, and for as long as `ZAPFAST_FUZZ_SECONDS` says; CI
gives them two minutes each, from another seed on every run, and a failure
names the seed and round that repeat it. Run here, release build:

| Target | Rounds in 11 minutes, seed 1 | With assertions, 10 minutes, seed 2 |
| --- | --- | --- |
| `fuzz_handshake`, upgrade and hello | 33.8 million | 16.7 million |
| `fuzz_handshake`, before TLS, on a socket | 9.3 million | 8.5 million |
| `fuzz_codec`, frames and both ends' conversions | 348 million, 3.9 million decoded | 142 million, 1.6 million decoded |
| `fuzz_media`, 60 packets a round | 817 thousand | 373 thousand |
| `fuzz_changesets`, 20 changes a round | 72.7 thousand, 7,727 changes applied | 59.2 thousand, 6,202 applied |
| `fuzz_ticket` | 1,374 million | 628 million |
| `fuzz_pairing_secret` | 705 million | 307 million |

These runs, on the fixed code, found nothing more. The two findings of the
runs before them are in the table above: the upgrade request after 6,112
rounds, the table name within the first minutes.

The remote, archive and call tests also ran once in the release build with
debug assertions and overflow checks on, for the first time: 766 passed. What
that brought up was one test that dropped a window's textures, which egui's
assertions refuse; nothing in the remote code.

Not covered: SQLite's own reading of damaged pages inside a snapshot that is
encrypted correctly (only its schema and rows are checked, and
`integrity_check` runs before it is used); the decoders of pictures, video and
sound from a hostile server, which are those that WhatsApp's contacts reach
already; the WhatsApp library; the container, which was not built or started
here; Windows and macOS, which were not run. The plan's `/security-review` was not
run as such; this review took its place.

For the maintainer: the panic in tokio-websockets 0.13 (`client_request.rs`,
"httparse sees the request as valid", and `decode_slice_unchecked` in
`server_response.rs`) is worth reporting upstream. The library's client is
still what connects to WhatsApp, where only WhatsApp's servers could use the
second. rusqlite 0.43 expects a table name to be text in its changeset filter
(`session.rs`, "illegal table name"), which is worth a report too.

### 7.2 Robustness

- Soak: a week of server uptime with clients joining, sleeping and leaving;
  no growth in memory, file handles or change-log size beyond retention.
- Chaos: server restarts, network flaps, clock changes on the client.
- Backup and restore of the server data directory, documented and tried.
- Server upgrade path: stop, replace, start; clients reconnect and resync;
  a protocol bump gives the clear update message (NFR-3).

### 7.3 Packaging

- `zapfast-server`: a container image and a static Linux binary (x86_64 and
  aarch64) from the release workflow, with a systemd unit example.
- Desktop: decide with the maintainer which variant the release ships (both
  local and remote is proposed) and whether the fork publishes under another
  name and update channel, so it never updates itself to upstream builds.
- Dependency source check and review-evidence check still pass.

### 7.4 Documentation

- A "Remote server" guide in `docs/`: what it is, the trust model in plain
  words (NFR-2), install with Docker, pairing a desktop, revoking a device,
  backups, updates, the WhatsApp risk (see the requirements' risks), and what
  works offline.
- Reference pages for the server's commands, files, ports and environment
  variables.
- `AGENTS.md` architecture notes for the hub, the wire, the replica and the
  call split, in the style of the existing ones.
- Known limitations listed honestly.

### 7.5 Release

- Follow the release steps of `AGENTS.md` as they apply to the fork.
- Release notes with synthetic demo content only.

## Exit criteria

- All six success criteria of the requirements are demonstrated on a real
  server.
- The security review has no open finding of high severity.
- A person who has only the docs can set up a server and pair two desktops.
