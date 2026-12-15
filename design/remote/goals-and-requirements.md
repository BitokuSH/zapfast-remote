# Goals and requirements

## Background

ZapFast today is one process: the window, the WhatsApp connection
(whatsapp-rust), the archive and the media all live on the desktop. The window
and the connection already talk only through `Command` and `Event`
(`src/backend.rs`), and the window already owns presence
(`host_owned_presence`, `Command::SetOnline`). This fork turns that boundary
into a network protocol.

## Goals

- **G1. One WhatsApp link, many desktops.** One linked-device session lives on
  a server. Any number of desktop apps show the same account, with the same
  history, at the same time.
- **G2. Connect by pasting one secret.** Setting up a desktop is: run a command
  on the server, copy what it prints, paste it into the app.
- **G3. The person decides presence, not the server.** The account is
  available only while a person has a ZapFast window in use. A server running
  day and night never makes the account look online, typing, or reading.
- **G4. Nothing is missed while every desktop is off.** The server receives
  and files messages, history and call records the whole time.
- **G5. A desktop stays useful without the server.** Each client holds a full
  copy of the archive and can read and search it offline.
- **G6. Same app, same behaviour.** A remote account looks and behaves like a
  local one, including calls.
- **G7. Stay close to upstream.** Changes are additive and behind Cargo
  features, so upstream ZapFast keeps merging.

## Non-goals

- **No public API and no automation.** The protocol serves ZapFast's own
  desktop app and nothing else. No bots, scripts, webhooks, scheduled or
  automatic replies, and no server command that reads or sends messages. This
  upstream boundary stays exactly as it is.
- **No hosted service.** There is no ZapFast-operated server and no account
  system. Every server belongs to the person who runs it.
- **No multi-tenant server.** Everyone holding a device key of a server sees
  all its accounts. Separating people means separate servers.
- **No web or mobile client** in this work.
- **No writing while offline** in the first release (no outbox).
- **No other networks or bridges.**

## Functional requirements

### Server

- **FR-S1.** A headless binary, `zapfast-server`, with no window, audio device
  or OS keyring requirement. Runs on Linux at least; ships as a container
  image and a static binary.
- **FR-S2.** Hosts several WhatsApp accounts, each in its own folder
  (`accounts/<id>/`), as the desktop does. Files, caches and keys never mix
  across accounts.
- **FR-S3.** Stays connected to WhatsApp with no client attached, filing
  messages, history, receipts, statuses and call records.
- **FR-S4.** Sends presence, typing, read receipts, played receipts and status
  views only on a client's request (see presence below).
- **FR-S5.** Serves any number of clients at once and keeps them consistent.
- **FR-S6.** Administration from the server's own command line only: create a
  pairing secret, list devices, revoke a device, show status. None of these
  touch message content.

### Pairing and security

- **FR-P1.** `zapfast-server pair` prints one string that carries the address,
  the server certificate's fingerprint and a single-use code that expires.
- **FR-P2.** Pasting it into the app is the whole setup. No domain name,
  reverse proxy or certificate authority is needed.
- **FR-P3.** Pairing gives the device a long-lived key of its own, kept in the
  OS keyring. The pasted secret is worthless afterwards.
- **FR-P4.** Each device can be revoked alone. A revoked device is
  disconnected at once.
- **FR-P5.** The client refuses a server whose certificate does not match the
  pinned fingerprint, with no "continue anyway".
- **FR-P6.** Repeated bad pairing codes or device keys are rate limited.

### Client

- **FR-C1.** A Settings entry to add a server by pasting a secret, see its
  state, and forget it.
- **FR-C2.** The accounts of a server appear in the account switcher beside
  local ones (when the build has local mode).
- **FR-C3.** Linking a new WhatsApp account on the server is done from the app:
  the QR code or pairing code travels to the client that asked.
- **FR-C4.** Every feature of a local account works on a remote one, or the
  gap is listed in the docs.
- **FR-C5.** Build variants by Cargo feature: local only (today's app), remote
  only (no WhatsApp library linked in), or both.

### Presence and read state

- **FR-R1.** The account is available if and only if at least one connected
  client reports its window in use. The existing 10 second linger applies
  once, on the server.
- **FR-R2.** A client that disconnects, crashes or stops answering counts as
  away within a bounded time (target: 30 seconds).
- **FR-R3.** A read receipt is sent only when a person saw the message on some
  client, under the account's existing read-receipt setting.
- **FR-R4.** Reading on one client clears the unread state and takes back the
  notification on the others.
- **FR-R5.** Typing and recording indicators come from the client where it
  happens and stop when that client goes away.
- **FR-R6.** The server has no setting that keeps the account online.

### Replication and offline use

- **FR-D1.** Each client keeps a full copy of each account's archive,
  encrypted with SQLCipher under a key of its own in the OS keyring.
- **FR-D2.** A new client gets a snapshot, then follows changes. A client that
  was away catches up from where it stopped, or takes a new snapshot if it
  fell too far behind.
- **FR-D3.** Without the server the client opens, scrolls and searches chats
  and plays media it already has. Composer, reactions and every other write
  are disabled, and the app says why.
- **FR-D4.** Media is fetched from the server on demand and under the existing
  automatic download rule, then cached locally. (Whether every attachment is
  mirrored ahead of time is an open question, see the decisions.)
- **FR-D5.** Sending a file uploads it to the server first; the server sends
  it to WhatsApp.

### Calls

- **FR-V1.** An incoming call rings on every client with its window allowed to
  ring. The first to answer takes the call; the others stop ringing and show
  that it was answered elsewhere.
- **FR-V2.** Microphone, speaker, camera, echo cancelling and the picture are
  on the answering client. Signaling, keys and the relay are on the server.
- **FR-V3.** Voice and video quality over a normal home connection is close to
  a local call (target: under 80 ms of added one-way delay).
- **FR-V4.** With no client attached, a call rings on the phone as usual and
  is filed as missed if unanswered.
- **FR-V5.** A client that loses the server during a call ends the call
  cleanly on the server within a few seconds.

## Non-functional requirements

- **NFR-1. Privacy.** Message contents, phone numbers, keys, QR payloads and
  pairing secrets never appear in server or client logs. The server archive is
  encrypted at rest. The protocol is encrypted and authenticated end to end
  between client and server.
- **NFR-2. Honest trust model.** The server holds the WhatsApp session keys and
  the plaintext archive key. The docs say so plainly: whoever controls the
  server can read the account.
- **NFR-3. Version safety.** Client and server check protocol versions at
  connect and refuse a mismatch with a message that says which side to update.
- **NFR-4. Resource use.** The server runs an account in under 200 MB of
  memory when idle and needs no GPU or sound hardware.
- **NFR-5. Bandwidth.** Following an account costs roughly what the changes
  weigh. Catching up after a week away does not resend the archive.
- **NFR-6. Reconnection.** A client survives sleep, network changes and server
  restarts without user action and without losing or duplicating data.
- **NFR-7. Platforms.** The client keeps working on Linux, Windows and macOS.
- **NFR-8. Upstream.** New code lives in new modules; edits to upstream files
  are small and mechanical. Default features build today's app unchanged.
- **NFR-9. Tests.** Each phase adds tests that run a real server and client in
  one process over loopback, with mock WhatsApp accounts.

## Risks

| Risk | Note |
| --- | --- |
| WhatsApp flags a session that lives in a datacenter | Presence stays human-driven and nothing is automated, but a linked device on a hosting provider's address may still look unusual. The server keeps the proxy setting, and the docs recommend a home server or a residential route. Account loss is possible and the docs must say so. |
| `worker.rs` (30,000 lines) is hard to run headless | Phase 0 measures this before anything is promised. |
| Replicating a SQLCipher archive | Phase 0 proves the change-capture method or picks the fallback. |
| Call latency over one more hop | Phase 0 prototypes the media path; the call phase has its own acceptance numbers. |
| Drift from upstream | A compile-time classification of every `Command` and `Event` makes each upstream addition a visible, small decision. |
| The upstream rules forbid a hosted backend | The fork states its own boundary (see ADR-001) and keeps the automation ban. |

## Success criteria for the first release

1. A server on a VPS and two desktops on different networks show the same
   account; a message read on one is read on the other within a second.
2. With both desktops closed for a day, the account showed as available for
   none of it, and every message is there on return.
3. A desktop with the network unplugged opens and searches every chat.
4. A voice call and a video call answered on a desktop are comfortable to hold.
5. A build with only the `remote` feature links no WhatsApp protocol code.
6. Default features produce the same app as upstream.
