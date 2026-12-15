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
