# Phase 1: Wire protocol

Goal: a typed, versioned protocol in which every `Command` and `Event` has a
known place (ADR-003, ADR-012), exercised end to end in a test without any
network or WhatsApp.

## Steps

### 1.1 Classification

- `src/remote/classify.rs`: `fn command_class(&Command) -> CommandClass`
  (`Action`, `Query`, `Local`, `Internal`) and
  `fn event_class(&Event) -> EventClass` (`Broadcast`, `Reply`, `Local`),
  each an exhaustive `match` with no wildcard.
- A table in this folder generated from the code (a test prints it), reviewed
  with the maintainer, because the class of each variant is a product
  decision in places (drafts, labels, stars, mute, lock).

### 1.2 Wire types

- `src/remote/wire.rs`: `Hello`/`Welcome` (protocol version, app version,
  device auth), `Request { id, account, body }`, `Reply { id, body }`,
  `Notice { account, after_change, body }`, `Ping`/`Pong`, `Error`.
- Bodies mirror the Action and Broadcast/Reply variants with model types.
  Add `Serialize`/`Deserialize` to the model types that lack them.
- Replace on the wire: `PathBuf` with `BlobRef` or `UploadId`; cancel flags
  with `Cancel { id }`; `oneshot`/`mpsc` senders with request ids; decoded
  images with encoded bytes.
- Types that hold secrets (pair codes, invite links, device keys) do not
  print them in `Debug`.

#### Step 1.2 outcome

`src/remote/wire.rs` holds the handshake (`Hello`, `DeviceAuth`, `Welcome`,
`Refusal`), the envelopes (`Request`, `Reply`, `Unrequested`, `Notice`,
`Cancel`, `Ping`, `Pong`, `FrameError`, all wrapped in `Frame`), the
newtypes (`RequestId`, `RemoteAccountId`, `DeviceId`, `ChangeSeq`, `UploadId`,
`BlobRef` with `BlobKind`) and `Secret`. The bodies are in `wire/actions.rs`
(`Action`, `QueryBody`), `wire/notices.rs` (`Broadcast`) and
`wire/replies.rs` (`ReplyBody`), each with `NAMES`; a test holds them against
`classify::COMMANDS` and `EVENTS` both ways.

- Substituted on the wire: media paths in events (`Media`, `Motion`,
  `Avatar`, `Stickers`, `StickerPackPreview`) become `BlobRef`s; paths the
  client sends (`SendFiles`, `SendStatusImage`, `CreateGroup`'s picture,
  `SendStickerPack`'s files) become `UploadId`s, and `SendSticker` and
  `SaveSticker` take a known blob or an upload; `ForgetSticker` and
  `RemoveRecentSticker` name a blob. The cancel flags of `StartCall` and
  `JoinCallLink` and `UploadProgress`'s gate are dropped for `Cancel`.
  `CallUpdate` becomes `CallState`: `started` (an `Instant`) becomes
  `active_for_ms`, and the client's devices and silenced speaker stay out.
  `LinkStatus` becomes `LinkState`, `Gif` becomes `GifChoice`, `Unsent`'s
  paths become uploads, `Event::Stickers` drops the local packs.
- Secrets travel as `Secret` (`Debug` prints `<redacted>`): pairing codes,
  device keys, the QR payload, pair code and phone being paired, invite codes
  and links (`InviteLink` crosses as a `Secret` and is checked again on
  conversion), and call link tokens.
- Server-wide: `ListAccounts` and `AddAccount` name no account.
  `RemoveAccount` mirrors the account's own command, so its request names the
  account it removes. Queries cross as `RequestBody::Query` until Phase 5.
  An `Info` or `Error` with no request in flight goes as `Unrequested`.
- Serde added to model, archive, blocking, privacy, group_admin, new_group,
  calls and backend types that the bodies carry; nothing else changed in them.
- Deferred: paths nested in model rows (`Content`'s `Media::path` and
  `Motion::path`, `MediaItem::path`, `Chat::notification_sound`'s file) still
  serialize as they are; step 1.3 clears them on the server side and the
  client fills them from its own cache, until ADR-007 moves them out of
  replicated rows. Byte fields (`rgba`, JPEGs, thumbnails, voice samples)
  encode as plain sequences; step 1.4 picks a compact encoding with the codec.

### 1.3 Conversion

- `impl TryFrom<Command> for wire::Action` and back, and the same for events.
  A variant of the wrong class returns an error that names it, never a panic.
- Round-trip property test: every Action and Broadcast built from the demo
  sample data survives encode, decode and conversion unchanged.

#### Step 1.3 outcome

`src/remote/convert.rs` and `convert/` hold the four directions:
`request_body` (client, `Command` to `RequestBody`), `command` and
`command_for` (server, back), `outbound` (server, `Event` to a `Broadcast` or
`ReplyBody`), `event_from_broadcast` and `event_from_reply` (client, back),
plus `TryFrom` impls for all of them that run with no files. `classify` gains
`command_name` and `event_name` from the same macro; a Local or Internal
variant is refused as `ConvertError::WrongClass` with its name, and each
conversion checks the class of what it built against the wire body.
`ConvertError` prints variant names and counts only, never fields.

- Paths go through traits passed in: the server's `BlobResolver` (publish a
  path under a blob, name a sticker's path, resolve a blob an action names)
  and `UploadedFiles` (upload to stored path, path back to its upload, stage
  a pack folder); the client's `MediaCache` (blob to cached copy, cached copy
  back to its blob) and `Uploads` (picked path to upload, pack folder to
  uploads, upload back to its path). In-memory versions live in
  `convert/memory.rs` for tests.
- Paths nested in rows (`Content`'s attachment, motion clip and card images,
  `MediaItem::path`, a status's media) are cleared on the server and
  published under a blob derived from the row (account, chat, message or
  status id, kind), and filled on the client from its cache under the same
  blob, else left empty. A chat's custom notification sound becomes `None`;
  the client keeps its own. A path an event carries itself (`Avatar`,
  `Media`, `Motion`, `Stickers`, a pack preview, refused files) that the
  server cannot name is an error, and one the client has not cached yet is
  `NotCached` with the blobs to fetch before converting again.
- Cancel flags and upload gates are listed in `Converted::wiring`: on the
  client the window's flag or a fresh gate to watch, on the server a fresh
  flag (`command_for` names its `RequestId`) or the worker's gate to cancel.
  `CallUpdate` rebuilds `started` from `active_for_ms` and leaves the devices
  and silenced speaker for the client to merge. A GIF's tiles stay on the
  client. An invite link that fails `InviteLink::new` on arrival reads as
  `Failure::Failed`.
- Tests run every event the demo account's state gives across seventeen
  scenes, plus one of every other Broadcast and Reply variant, through
  `to wire, JSON, from wire` and compare it to the original after the same
  substitutions; one command of every Action and Query variant from the
  demo's chats does the same, and a test checks both lists against
  `COMMANDS` and `EVENTS`. The wire JSON is walked for any local path.
  Secrets cross without appearing in `Debug`. 118 of the 130 Local and
  Internal commands and 21 of the 25 Local events are built and refused;
  the rest carry window, picture, update or send-turn types.
- Deferred to 1.4 and 1.5: fetching blobs and streaming uploads, the hub's
  mapping of `Cancel` to the wiring, and merging the client's own packs,
  sounds and call devices (Phase 3 and 6).

### 1.4 Codec and framing

- MessagePack with named fields. Maximum frame size, chunked blob frames with
  offsets, and a channel tag per frame (control, replication, blob, media).
- Fuzz the decoder (truncated, oversized and random frames must fail cleanly).

#### Step 1.4 outcome

`src/remote/codec.rs` (with `bytes.rs`), built only with `remote` or `server`.

- Encoding: MessagePack with named fields through `rmp-serde` 1.3.1 (new
  optional dependency, with `rmp` 0.8.15; nothing else in `Cargo.lock`
  changes, and the default build does not contain it). A decoder skips a
  field it does not know (tested). Nesting is limited to 64 levels.
- Byte fields: `remote::bytes` (a small serde adapter, no `serde_bytes`) makes
  `rgba`, JPEGs, thumbnails and the voice waveform MessagePack `bin`. Wire
  types use it directly. The model's `thumbnail` and `waveform` fields use it
  through `cfg_attr(any(remote, server), ...)`, because the archive stores
  those types as JSON: in JSON the adapter still writes an array of numbers,
  so stored rows read and write as before (tested), and the default build is
  untouched. A decoder also reads a plain sequence where bytes are expected.
  Measured: a notice with one message and a 4 KiB thumbnail of every byte
  value is 4454 bytes encoded, against 6502 as a sequence (JPEG-like bytes
  above 127 cost two bytes each as a sequence, one as bin).
- Framing: one binary WebSocket message is one tag byte (`Control` 0,
  `Replication` 1, `Blob` 2) and a MessagePack body. Control and replication
  carry a `wire::Frame` (`Channel::of`: notices replicate, the rest control).
  Blob carries `BlobChunk { stream, offset, total: Option<u64>, bytes }`.
  Media is QUIC (ADR-010) and has no tag. `MAX_FRAME` is 1 MiB; a chunk holds
  at most `BLOB_CHUNK` (256 KiB) and its message `MAX_BLOB_MESSAGE`.
  `decode` checks length and tag before parsing, then refuses truncated and
  trailing data; `encode` refuses what `decode` would. `CodecError` holds
  sizes and tags only.
- `chunks` splits a file; `Reassembler` takes chunks in order and refuses a
  gap, an overlap, a chunk past the total, a changed or withdrawn total, a
  file over its limit, another stream and a chunk after the end.
- Tests: the frames of the wire and conversion tests (every demo scene's
  events and commands) are each encoded, decoded, compared as JSON and
  re-encoded to the same bytes, then truncated and bit-flipped; separate
  loops with a fixed xorshift seed feed random bytes under every tag, headers
  claiming huge lengths, 100 000 nested arrays and every truncation of the
  samples. The whole `remote::` suite runs in about 9 s. `cargo fuzz` would
  be the better long-term tool for coverage-guided input; not added.
- Version: `Hello::new` sets `PROTOCOL_VERSION` (still 1) and
  `Hello::version_check` gives the `VersionMismatch` refusal naming the older
  side. What breaks the encoding in ADR-012 terms, bumping the version:
  renaming or removing a field or variant, changing a field's type, or
  turning a required field optional the other way round. Adding an optional
  field (`#[serde(default)]`) does not.
- Known limit: a control frame over 1 MiB is refused, so a pasted image as
  `rgba` (8 MB at 1080p) and a very long page of messages cannot cross as one
  frame. Phase 2 and 3 must send images encoded or as an upload, and page
  history smaller; step 1.5 and the hub decide which.

### 1.5 In-memory link

- A `Transport` trait with a loopback implementation (two channels).
- A test "server" that feeds wire actions to a recording backend and a test
  "client" that turns wire notices back into `Event`s, proving the path
  `Command → wire → Command` and `Event → wire → Event` with the existing
  `Backend::recording_with_events` helpers.

#### Step 1.5 outcome

`src/remote/transport.rs` (remote or server builds): a `Transport` trait
(`send`, `receive`, `close`, async, one codec `Message` per call, encoded on
send and decoded on receive) and `Loopback`, two ends over bounded tokio
channels of encoded bytes (`LOOPBACK_CAPACITY` 32 per direction). A full
queue makes `send` wait; `Loopback::try_send` fails with `Full` instead,
without sending, as the hub will do to a slow client (ADR-014). A closed
or dropped end makes the other's receive return `Closed` once its queue is
drained, and sends from either end fail. `TransportError` holds no payload.
Phase 2 adds the WebSocket implementation behind the same trait.

`src/remote/loopback_tests.rs` (tests only) runs a test server (a recording
`Backend` as the worker; events injected through its event sender come out
of `poll` and are converted to notices, replies and unrequested frames) and
test clients (commands to requests with fresh ids, frames back to `Event`s
on the window's `std::sync::mpsc` channel, `Waker` woken). Thirteen tests:

- handshake: `Hello`/`Welcome`, and a version one above or below refused
  with `VersionMismatch` naming the side to update, surfaced by the client
  as an error, the link then closed. Device authentication is not checked
  (fixed test identity) until Phase 2.
- commands from every group (text, reaction, edit, mark read, online,
  composing, two group admin, answer and hang up, status, poll vote, a
  query, a picked file as an upload) reach the worker unchanged;
  `ListAccounts` is answered by the server alone; a window flag set on a
  `StartCall` sends `Cancel { id }`, which sets the worker's fresh flag
  from `Converted::wiring`.
- broadcasts (link, typing, chat removed, me, call state) and replies (poll
  vote, status posted, group permission, error) reach the window unchanged;
  an invite link crosses hidden from the frame's `Debug` and arrives whole;
  a media path crosses as a blob and arrives as the client's cached copy.
- two clients: a broadcast reaches both, a reply only the asker, an
  unrequested error both.
- a 1 MiB blob in four 256 KiB chunks reassembles byte for byte; a full link
  waits and drops nothing; closing and dropping close the other end; bytes
  that do not decode are a codec error and an oversized chunk never leaves.

## Exit criteria

- The classification table is reviewed and committed.
- Adding a made-up variant to `Command` or `Event` fails to compile until it
  is classified (shown once, not committed).
- Round-trip, fuzz and loopback tests pass for `remote`, `server` and both.
- No change in behaviour or dependencies for default features.

## Phase 1 outcome

Checked on 2026-12-15, Linux (x86_64) only. Windows and macOS were neither
built nor tested in this phase.

- Classification reviewed and committed: the maintainer accepted every
  recommendation (`phase-1-classification.md`, "Decisions for the
  maintainer"), and `remote::classify::tests::table_matches_the_design_folder`
  holds the table to the code.
- A made-up variant does not compile until classified. Adding
  `MadeUpForExitCheck` to `Command` (not committed) and running
  `cargo check --locked --features remote --lib` gave
  `error[E0004]: non-exhaustive patterns: &backend::Command::MadeUpForExitCheck not covered`
  at `src/remote/classify.rs:86` and `:95` (and the worker's own match);
  the same for `Event` gave
  `error[E0004]: non-exhaustive patterns: &backend::Event::MadeUpForExitCheck not covered`
  at the same two lines (and `app.rs`'s match).
- Round-trip, fuzz-style and loopback tests pass:
  `cargo test --locked --features remote --lib remote::`, the same with
  `server` and with `remote,server`, each
  `test result: ok. 64 passed; 0 failed`.
- Default features unchanged: `cargo tree --locked -e normal --prefix none |
  sort -u` lists the same 829 lines at the base commit `1926cd8` and now,
  except the checkout's own path. `cargo test --locked --lib` passes
  (2890 passed, 25 ignored).
- Full checks: `cargo fmt --all --check`, both `cargo clippy` runs, and
  `RUSTDOCFLAGS='-D warnings' cargo doc --locked --all-features --no-deps`
  pass (the doc run caught a broken link in `codec.rs`, fixed);
  `cargo test --locked --all-targets` (lib 2890 passed, 25 ignored) and
  `--all-features` (lib 2954 passed, 25 ignored) pass with every other test
  binary. `clippy --lib --tests` also passes with `remote` and `server`
  alone.

Left for Phase 2: the WebSocket transport over TLS, device authentication
and pairing in the handshake, the hub (fan-out queues, reply routing by
request id, cancels mapped to wiring, the blob store and uploads), and
sending large images encoded or as uploads rather than one control frame.
