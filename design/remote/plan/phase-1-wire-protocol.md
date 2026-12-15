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

### 1.3 Conversion

- `impl TryFrom<Command> for wire::Action` and back, and the same for events.
  A variant of the wrong class returns an error that names it, never a panic.
- Round-trip property test: every Action and Broadcast built from the demo
  sample data survives encode, decode and conversion unchanged.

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
