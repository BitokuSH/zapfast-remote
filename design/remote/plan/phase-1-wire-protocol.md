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

### 1.5 In-memory link

- A `Transport` trait with a loopback implementation (two channels).
- A test "server" that feeds wire actions to a recording backend and a test
  "client" that turns wire notices back into `Event`s, proving the path
  `Command → wire → Command` and `Event → wire → Event` with the existing
  `Backend::recording_with_events` helpers.

## Exit criteria

- The classification table is reviewed and committed.
- Adding a made-up variant to `Command` or `Event` fails to compile until it
  is classified (shown once, not committed).
- Round-trip, fuzz and loopback tests pass for `remote`, `server` and both.
- No change in behaviour or dependencies for default features.
