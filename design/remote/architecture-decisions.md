# Architecture decisions

Each record says what was decided, why, and what was turned down. "Proposed"
means the direction is set but a Phase 0 spike can still change it. "Accepted"
means the fork's maintainer chose it.

## Overview

```
┌──────────────── desktop ────────────────┐        ┌──────────── zapfast-server ────────────┐
│ ui  →  App/Account  →  Backend (handle) │        │  Hub (per account)                      │
│                         │               │        │   ├─ presence and read aggregation      │
│              ┌──────────┴─────────┐     │        │   ├─ change log (archive changesets)    │
│              │ local: Worker      │     │        │   ├─ blob store (media)                 │
│              │ remote: RemoteLink │◄────┼─ TLS ──┼─► ├─ call bridge                        │
│              │   ├─ replica (archive.db)│        │   └─ Worker (today's, headless)         │
│              │   ├─ media cache   │     │        │        └─ whatsapp-rust ── WhatsApp     │
│              │   └─ call media    │     │        │  accounts/<id>/session.db, archive.db   │
│              └────────────────────┘     │        └─────────────────────────────────────────┘
└─────────────────────────────────────────┘
```

The window keeps talking to `Backend` with `Command` and `Event`. What sits
behind `Backend` is either today's in-process `Worker` or a `RemoteLink` that
speaks to a server where the same `Worker` runs headless.

---

## ADR-001: The fork relaxes "no hosted backend" and keeps "no automation"

Status: Accepted (stated in `AGENTS.md`, "Fork: remote mode")

Upstream's `AGENTS.md` forbids a hosted backend and any API that reads or
sends messages for another program. This fork needs a server and a protocol.

Decision:

- A **self-hosted** server is in scope. A server operated by the project, an
  account system, and telemetry stay out.
- The protocol is **private to ZapFast's own desktop app**: authenticated by a
  paired device key, versioned with the app, undocumented as an integration
  surface, with no stability promise to third parties.
- The **automation ban is unchanged**. No bot, script, webhook, scheduler or
  server command reads or sends messages. Every outgoing message, receipt and
  presence change starts from a person at a window.
- Message content still never goes to a third party: the server is the user's
  own machine.

Phase 0 adds a "Fork: remote mode" section to `AGENTS.md` that states this and
takes precedence over the two upstream bullets it changes.

## ADR-002: Split at the existing `Command` / `Event` boundary

Status: Accepted

The window already reaches the runtime only through `Backend::send(Command)`
and a stream of `Event`s. The server runs the existing `Worker`; the client
replaces what is behind `Backend`.

Why: it is the one seam the code already respects, so views, `App` and
`Account` need almost no change, and upstream features arrive on both sides at
once.

Rejected: a new REST or RPC surface designed from scratch (a second model of
every feature, permanent drift from upstream); running the whole desktop app
on the server and streaming pixels (no offline use, no native feel).

## ADR-003: A wire type separate from `Command` and `Event`

Status: Proposed

`Command` and `Event` cannot go on the wire as they are:

- `Command` also carries the worker's messages to itself (`Sent`,
  `Downloaded`, `BlocklistFetched`, about half the variants).
- Both carry local things: about 56 `PathBuf`s, `oneshot::Sender`,
  `Arc<AtomicBool>` cancel flags, decoded `egui::ColorImage` frames.
- Some only make sense on one machine: file pickers, the clipboard, opening
  the log, app updates, audio device lists.

Decision: a `remote::wire` module with its own serde types (`Request`,
`Reply`, `Notice`), and one exhaustive `match` per direction that places every
variant in exactly one class:

| Class | Meaning | Examples |
| --- | --- | --- |
| Action | Goes to the server, changes WhatsApp or the archive | `SendText`, `MarkRead`, `React`, `SetOnline`, `Composing` |
| Query | Answered from the client's replica | `LoadChat`, `SearchMessages`, `LoadStarred` |
| Local | Stays in the client | `PickFiles`, `OpenLog`, `CheckForUpdates`, `RefreshCallDevices` |
| Internal | Worker to itself, never crosses | `Sent`, `Downloaded`, `GroupInfo` |
| Broadcast | Server to every client | `Incoming`, `ChatUpdated`, `Typing`, `Link` |
| Reply | Server to the client that asked | `PairCode`, `InvitePreview`, `Error` for an action |

The matches have no wildcard arm, so a variant added upstream does not compile
until it is classified. Paths become blob references (ADR-008), cancel flags
become cancel requests, senders become request ids.

Encoding: MessagePack with named fields (`rmp-serde`), framed in binary
WebSocket messages. Named fields tolerate added fields; ADR-012 handles the
rest.

Rejected: deriving serde on `Command`/`Event` directly (leaks internals,
breaks on every upstream change, cannot express paths); a positional format
such as postcard or bincode (silent corruption when an enum is reordered).

## ADR-004: Transport is WebSocket over TLS, built into the server

Status: Accepted

- The server listens on one TCP port and terminates TLS itself with a
  certificate it generates on first start (ECDSA P-256, long-lived).
- The client trusts exactly one certificate: the one whose SHA-256 fingerprint
  the pairing secret carried. No certificate authority, no hostname check.
- Inside TLS: WebSocket binary messages. One connection per client per server,
  multiplexing all accounts, with logical channels for control, replication
  and blobs. Call media runs beside it over QUIC on a UDP port with the same
  certificate (ADR-010), falling back to this WebSocket where UDP is blocked.
- `rustls` and `tokio-websockets` are already dependencies; the server adds
  the server side of the latter and `rcgen` for the certificate.

Why: works against a bare IP address, needs no domain or proxy, and reuses the
TLS stack already in the tree.

Rejected for now: plain WebSocket behind a reverse proxy (needs a domain and
setup; can be added later as an option); a custom Noise handshake (new crypto
to maintain for no gain over pinned TLS).

## ADR-005: Pairing secret and device keys

Status: Accepted in principle, format Proposed

```
zapfast-remote:1:<base64url( host:port | cert-sha256 | pairing-code )>
```

- `zapfast-server pair` creates a 128-bit pairing code, valid for 10 minutes
  and for one use, and prints the string above.
- The client connects, checks the fingerprint, presents the code, and receives
  a random 256-bit **device key** and a device id. It stores them, the address
  and the fingerprint in the OS keyring. The server stores only a hash of the
  key and a device name the client supplied.
- Every later connection authenticates with the device key.
- `zapfast-server devices` lists them; `devices revoke <id>` removes one and
  drops its connection.
- Failed codes and keys are rate limited per address.
- The layout inside the base64url part (step 2.4): one length byte, the
  address, the 32-byte fingerprint, the 16-byte code.

Why: the pasted text stops being a secret within minutes, and a lost laptop is
revoked without touching the others.

Rejected: one shared long-lived password (cannot revoke one device; the
clipboard copy stays dangerous forever).

## ADR-006: Presence, typing and read state belong to clients

Status: Accepted

- The server never announces presence on its own. `PresencePolicy::Manual`
  stays, and the server has no "always online" setting.
- Each client sends `SetOnline(bool)` as it does today. The hub keeps the last
  value per connection and gives the worker the logical OR. The worker's
  existing `PRESENCE_LINGER` then applies once.
- A connection that closes, or misses heartbeats for 30 seconds, counts as
  `false`. So a crashed or sleeping desktop cannot hold the account online.
- `MarkRead`, `MarkPlayed`, `MarkStatusViewed` and `Composing` are forwarded
  only from a client; a hidden or locked window does not send them, exactly as
  now. The resulting state change is broadcast, so the other clients clear
  their unread count and take back their notification.
- `Composing` is tracked per connection and cancelled when that connection
  goes away.
- Notifications are raised by each client for itself. A client whose window is
  in use on that chat does not notify; the others do until the read arrives.

Consequence: while no window is in use the account is unavailable and the
phone gets its own push notifications, which is the behaviour asked for.

## ADR-007: Full replica by shipping archive changesets

Status: Accepted (spike 0.4, see [the write-up](plan/spike-0.4-archive-replication.md))

Decision:

- The server's `archive.db` is the single source of truth. Only the server's
  worker writes it.
- In the server build, each turn of the worker's loop, and its startup work,
  runs in one outer archive batch. A SQLite session (rusqlite `session`,
  enabled only by the `remote` and `server` features) is attached to every
  table except `change_log` and the client-local tables. Just before the
  outermost batch commits, its changeset is inserted into `change_log (seq,
  epoch, changeset)` in the same `archive.db` and transaction, and the session
  is restarted. A separate log file is not used: it could not commit
  atomically with a WAL archive.
- A client holds the same schema in its own SQLCipher file, keyed from its
  own keyring, opened without `Archive::prepare`'s migrations or data fixups.
  It applies changesets in order, each in one transaction that also stores
  its `seq`. NOTFOUND on a delete (rows the replica's own triggers already
  removed) is omitted. Any other conflict, a gap in `seq`, or a schema epoch
  unlike its own aborts the apply and triggers a snapshot.
- The schema epoch is a hash of the archive's `sqlite_master` (tables,
  indexes, triggers). Schema changes, derived-content backfills and `clear`
  mark the log "snapshot required" instead of shipping their changes.
- A new client, or one that fell behind the retained log, takes a snapshot:
  `sqlcipher_export` into a staging file under a transport key, inside one
  read transaction with the `seq` it reflects, streamed as a blob. The client
  re-keys it to its own key, verifies it, and replaces the replica atomically.
- Columns that hold machine-local paths move to client-local tables that are
  never replicated (`media_files`, `sticker_files`, download-folder names).
  Replicated `content` carries no path.
- `messages` gains an explicit arrival order column. rowid is never a
  replicated value or a wire cursor.
- Broadcast events are tagged with the change number they follow. The client
  applies the changeset first and delivers the events after.
- Queries (ADR-003) run against the replica with the worker's existing read
  code, moved into a module that compiles without whatsapp-rust.
- The replica is read-only for everything but replication and its local
  tables. Raw protobufs, poll secrets and sticker actions are replicated; the
  replica is as sensitive as the server archive and is encrypted the same way.
- Every archive table must have a primary key; a test enforces it.

Fallback (not needed): a trigger-fed change table with the same numbering.

Rejected: replaying model-level events into a second writer (two archive
writers that drift); CRDTs or multi-writer sync (no offline writes are wanted,
see ADR-009); a thin client with no copy (rejected by the maintainer).

## ADR-008: Media travels as blobs

Status: Proposed

- A blob is named by account, message id, and kind (attachment, thumbnail,
  motion clip, avatar, sticker, status media).
- Download: the client asks for a blob; the server downloads from WhatsApp if
  it has not yet (its existing code and limits), then streams it in chunks
  with progress. The client stores it in its own media cache and reports the
  local path to the view as today.
- Upload: the client streams the file to the server and gets an upload id;
  the action (`SendFiles`, `SendImage`, `SendVoice`, `SetGroupPicture`, ...)
  names that id. Uploads expire if unused.
- Picking, editing, cropping and sticker making stay on the client, as they
  are local work on local files.
- A pasted picture becomes on the client the JPEG the worker would make of it
  and goes as a picked photo, so any server takes it. A voice message longer
  than four seconds goes as a file of samples that the server's worker
  encodes; `Welcome.voice_uploads` says whether the server takes one
  (step 7.2).
- A document is copied to a desktop only when a person there asks for it.
- Default: fetch on demand plus the existing automatic rule (pictures on
  arrival, 64 MiB limit).
- As built (step 2.5): a fetch serves only a file the server already has;
  for one it has not downloaded yet the client sends the existing
  `Download` action first, whose broadcast names the blob. Uploads expire
  after an hour unused.

Open: whether "full copy" should also mirror every attachment ahead of time
(Q1 below).

## ADR-009: Offline clients are read-only

Status: Accepted

Without the server a remote account opens from its replica with the composer
and every action disabled, under one clear banner. Nothing is queued.

Why: no conflict handling, no duplicate sends, no "sent" that is not.
An outbox can be added later without changing the replica design.

## ADR-010: Calls split between server and client

Status: Accepted (spike 0.5, see [the write-up](plan/spike-0.5-call-media.md))

- **Server:** `Client::voip()`, signaling, keys, relay, jitter handling and the
  call phase machine's protocol inputs.
- **Client:** microphone, speaker, camera, the echo canceller chain, H.264
  encode and decode, rate control decisions, tones, the call screen.
- **Audio:** the client sends its processed 16 kHz microphone frames and
  receives the mixed far-end frames. On the wire they are Opus (libopus is
  already built in) in 20 ms packets with sequence numbers.
- **Video:** the client sends H.264 access units for the library's
  `VideoSource` and receives the peer's access units to decode. The server
  does not transcode. Keyframe requests, RTCP loss, REMB and the FEC share
  flow from server to client, where `video_rate` runs.
- **Ringing:** an offer is broadcast. The first `AnswerCall` wins; the hub
  binds the call's media to that connection and tells the others it was
  answered elsewhere. If that connection drops while the call's media still
  arrives over QUIC, the hub keeps the call eight seconds for the same device
  to come back to; otherwise, and after that, it hangs up (step 6.5).
- **No client connected:** the server sends WhatsApp nothing for the offer, so
  the phone rings as usual, as `ring_on_phone_only` does for group offers.
- **Seam:** a `CallMedia` trait (spike 0.5, section 2). Local accounts use
  the in-process implementation, which is today's devices unchanged; remote
  accounts bridge the engine's four ports (microphone in, speaker out, video
  out, video in) and the control signals over the media channel. The RTCP
  round trip is computed on the server and forwarded.
- **Media channel:** call media uses QUIC on a UDP port of the server, with
  the same pinned certificate and device-key authentication as the control
  channel. Audio travels as QUIC datagrams, one 20 ms Opus packet each with a
  sequence number and capture time; the client keeps a small playout buffer
  with concealment, and the server feeds the engine at once, dropping frames
  older than a bound. Video travels as one QUIC stream per access unit, reset
  past a deadline, and a reset unit counts as a dropped frame that asks the
  encoder for a keyframe. The connection uses a congestion controller that
  does not treat random loss as congestion, and audio is sent before video.
  Where UDP is blocked, or gets through one way only, media uses the
  desktop's own control connection with drop-oldest queues, and what is large
  on it (pictures, file chunks) is held back so that sound is not stuck
  behind it (steps 6.3 and 6.4). The log says so; the window does not yet.
- **Evidence:** spike 0.5 measured TCP at 1% loss delivering 10 to 17% of
  audio more than 100 ms late with BBR, and shedding a fifth of it with Cubic,
  while QUIC datagrams with BBR delivered audio within 5 ms of the path delay
  at 1% and 3% loss. Real networks, bursty loss and NAT are still to be
  measured by the maintainer.

Group calls follow the same split and keep their experimental status.

## ADR-011: One crate, Cargo features, a second binary

Status: Accepted (the maintainer asked for feature flags)

| Feature | Brings | Used by |
| --- | --- | --- |
| `gui` | egui, windowing, tray, audio and video devices | desktop builds |
| `engine` (internal) | whatsapp-rust, `Worker`, the archive's write side | `local`, `server` |
| `local` | in-process accounts (today's behaviour), implies `engine` | desktop |
| `remote` | `RemoteLink`, replica, pairing UI | desktop |
| `server` | hub, TLS listener, admin commands, implies `engine` | `zapfast-server` |

- `default = ["gui", "local"]` builds the same app as upstream.
- Remote-only desktop: `--no-default-features --features gui,remote`. It links
  no WhatsApp protocol code.
- Both: `--features remote`.
- Server: `cargo build --bin zapfast-server --no-default-features --features server`
  (`required-features` on the binary). It links no egui.
- CI builds and tests each of the four combinations.

Why one crate: a workspace split would move most upstream files and make every
merge a conflict. Feature gates on modules keep diffs small.

Cost, measured by spike 0.3 ([write-up](plan/spike-0.3-headless-worker.md)):
41 dependencies become optional under `gui`, about 18 upstream files change by
400 to 550 lines, mostly `cfg` attributes and small moves. The server build
then needs 477 crates against 829 for the desktop and links no egui, winit,
audio or camera crates. Two seams need a trait: the archive key store
(keyring-core's `CredentialStoreApi` with a key-file store, ADR-013) and call
media (`CallMedia`, ADR-010). A general `Host` trait is not needed.

## ADR-012: Versioning

Status: Proposed

The handshake carries a protocol version (an integer bumped on any
incompatible wire or replica change) and the app version. Unequal protocol
versions refuse to connect, with a message naming the side to update. Server
and client are built from the same commit in normal use, so compatibility
across versions is not promised in the first release.

## ADR-013: Server storage and keys

Status: Proposed

- Layout mirrors the desktop: `state/accounts/<id>/` and `cache/accounts/<id>/`
  under a data directory (`/var/lib/zapfast` in the container).
- No OS keyring on a server. The archive's SQLCipher key comes from a key file
  (`0600`, path from `ZAPFAST_KEY_FILE`, created on first start) through a
  second implementation of the keyring interface. A missing or unreadable key
  stops the account; there is never a fallback to a disposable archive.
- The TLS private key and the device-key hashes live beside it with the same
  permissions.
- The docs state plainly that disk encryption of the server is the user's job
  and that the key file next to the data protects against a copied database
  file only when the key is kept elsewhere (a mounted secret).

## ADR-014: The hub

Status: Proposed

A new `remote::server::Hub` per account sits between connections and the
worker:

- Fans broadcasts out to every connection, each with a queue bounded by its
  bytes (32 MiB), not by its messages: a first history sync brings thousands
  of small events at once. A client too slow to keep up is disconnected and
  resyncs on reconnect (step 7.2).
- Routes replies by request id.
- Aggregates presence and typing (ADR-006), owns call arbitration (ADR-010),
  the change log (ADR-007) and the blob store (ADR-008).
- Handles server-wide requests: list accounts, add an account (starts a worker
  and relays `LinkStatus` with the QR code only to the asking client), remove
  an account.
- Process-wide desktop settings split: the WhatsApp proxy and the server's
  download cache are server settings; the client's own proxy is used only to
  reach the server.

## ADR-015: Logging and privacy on the server

Status: Accepted

The upstream logging rule applies unchanged to the server and the protocol.
Logs carry connection ids, device ids, account ids, counts, sizes and timings.
They never carry message content, phone numbers, JIDs, keys, QR payloads,
pairing codes or device keys. Wire types that hold secrets hide them from
`Debug`, as `group_admin::InviteLink` does.

---

## Open questions

| # | Question | Proposed default |
| --- | --- | --- |
| Q1 | Should each client mirror every attachment, or only text plus media on demand? | On demand plus the automatic rule; an opt-in "keep all media" later |
| Q2 | How long does the server keep the change log before forcing a snapshot? | Answered: the default, 30 days or 1 GiB per account, whichever comes first (step 5.2, `capture::RETENTION_SECONDS` and `RETENTION_BYTES`) |
| Q3 | Is a reverse-proxy mode wanted in the first release? | No |
| Q4 | Should drafts sync between clients live? | Yes, they are already in the archive |
| Q5 | May a remote account be converted from an existing local one (move the session to the server)? | Later; first release links fresh |
| Q6 | Which clients ring for a call: all, or only those with a window in use? | All connected, as a phone and a desktop both ring today |
| Q7 | Call media over TCP or QUIC | Answered: QUIC (datagrams for audio, a stream per video access unit), with a WebSocket fallback (spike 0.5) |
