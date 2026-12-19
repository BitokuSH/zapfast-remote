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

#### Step 3.1 outcome

`cargo check --no-default-features --features gui,remote --all-targets`
builds the window without the engine: whatsapp-rust becomes optional under
`engine`, and `cargo tree -e normal` for that build lists 677 lines with no
whatsapp-rust, wacore or waproto. The default build still lists 829 and the
server build 481, both as before this step (Phase 2's notes say 479 for the
server build; it was 481 when this step began); `Cargo.lock` is unchanged. Clippy passes with `-D warnings` for the
default, all-features, server and `gui,remote` builds, and the library's
tests pass in each (2,894, 3,067, 1,323 and 2,270 on Linux).

- Engine gating: the worker, `Backend::spawn`, `read_sync`, the call
  pipeline (`Call`, rosters, the video path), the proxy transport, the
  privacy wire mapping and `transport` are `cfg(engine)`. Pin limits move
  to `backend`; group name and description limits and the default FEC shape
  (`video_rate::DEFAULT_FEC`) are copied out, with engine tests holding them
  to the library's values. Helpers only the worker calls yet (sticker store
  and import, chat export) allow dead code without the engine, with a
  comment. A build with neither `local` nor `server` has no key store and
  refuses to open an archive. `sticker_failure` moves to `util`.
- `remote::client::RemoteLink`: one pinned-TLS connection per server on its
  own thread and runtime, shared by the server's accounts. Backoff doubles
  from 500 ms to a 60 s cap with jitter into the upper half; a rate limit's
  retry time is a floor. Ping every `HEARTBEAT`, dead after `IDLE_TIMEOUT`.
  Revoked or unknown device, version mismatch, wrong certificate or pairing
  code stop the link for good (`ServerState::Stopped`); it never redials.
  `ServerState` is a watch channel for step 3.5.
- `Backend::remote(link, account, waker)`: a router per account sends
  Actions and Queries as requests, runs Local commands in
  `remote::client::local` (pickers, clipboard and picture preparation,
  picture editing, sticker making, updates, the log, locale and proxy), and
  drops Internal ones. Replies are routed by request id (remembered ten
  minutes, at most 1,024); a cancelled flag or upload gate sends `Cancel`.
- Reconnect: requests are not queued while offline (ADR-009). An action the
  person took gets "Not connected to the server"; anything else is dropped.
  After a reconnect each account that was online sends `SetOnline(true)`
  again, so the hub's per-connection presence (ADR-006) is restored.
- Media: `AccountFiles { cache, uploads }` are the seams; until step 3.4
  they are `NoMedia`, and a command whose files cannot be mapped answers
  "This isn't available yet for accounts on a server."
- The client's words live in `util::words`, since the translation template
  reads only the sources it lists and `assets/i18n/` is left alone.
- CI's quality job checks, lints and tests `gui,remote` and fails if the
  engine enters its tree.

Deferred: accounts and the roster (`Account::open` in a remote-only build
still makes a detached backend) are 3.2; the server settings UI 3.3; media
fetch, upload and blob chunks 3.4; the connection state in the window 3.5.
There is no chat-list snapshot on connect until the Phase 5 replica, so a
remote account's window fills only from live events and queries. Local
commands whose helpers live in the worker (profile and group picture
pickers, sticker packs, chat export, link previews, GIFs, storage stats,
saving attachments, chat sounds, call devices) answer "not yet" or do
nothing. The client's proxy setting does not apply to the server link.
Server-wide list and add account requests are not used yet. Only Linux was
built and tested.

### 3.2 Accounts and the roster

- The roster (`src/account.rs`, `paths.rs`) records for each account whether
  it is local or remote, and for remote ones the server id and the server's
  account id. `AccountId` stays unique in the process.
- Client folders for a remote account hold only the media cache (and, from
  Phase 5, the replica).
- Removing a remote account from a client forgets it locally; removing it
  from the server is a separate, explicit action.

#### Step 3.2 outcome

The roster, the paired servers and the window's account actions are in
place; nothing new is drawn yet (step 3.3). Default, all-features, server
and `gui,remote` builds pass clippy with `-D warnings` and their tests on
Linux (2,905, 3,087, 1,325 and 2,284 library tests); `cargo doc` passes
with `-D warnings`; the default `cargo tree -e normal` still lists 829
lines and `Cargo.lock` is unchanged. Only Linux was built and tested.

- Roster: `accounts.json` gains `remote`, a map from account id to
  `RemoteAccountRef { server, account }` (this computer's id for the
  server, the server's number for the account). Both kinds share
  `next_id`, so an `AccountId` stays unique; a server account listed twice
  keeps its first entry. The map is skipped while empty, so an upstream
  roster loads as all-local and saves unchanged. `paths.rs` moves nothing
  into `accounts/1/` when account 1 is remote.
- Servers: `remote::client::servers` keeps a `ServerRegistry` (id `s1`,
  `s2`, ..., name, address, fingerprint) in `config/servers.json`, with no
  key in it, and a `CredentialStore` seam for each server's device id and
  key (`MemoryCredentials` for now). `ServerLinks` opens a server's
  `RemoteLink` with its first account and reuses it for the others.
  `Debug` shows no address or key.
- Opening: `Account::open` (`src/account/remote.rs`) opens an account as
  the roster places it. A remote account's folders get only this
  computer's files (its window settings now, the media cache from 3.4);
  no worker runs for it, so no `session.db` or `archive.db` is made. A
  build without `remote`, or a computer without the server's pairing,
  keeps the account listed but detached. Until the keyring store of 3.3
  no credentials exist at startup, so remote accounts open detached in
  the real app.
- Removing (`src/app/remote_accounts.rs`): `Action::RemoveAccount` on a
  remote account forgets it here only (roster entry and folders, no
  archive key lookup, nothing sent). `Action::UnlinkRemoteAccount` sends
  the account's `RemoveAccount` request; every desktop forgets the
  account on the `AccountRemoved` broadcast. A server's last account gives
  way to a new local one. `Action::AddRemoteAccount` adds a server
  account or shows it if listed. Startup no longer sends this computer's
  "Keep chats archived" to a server's account.
- Initial state: `Command::ReplayState` (Query) makes the worker emit its
  startup events (profile, link, link previews, contacts, chats, labels,
  communities, drafts, sync state, blocklist) through `emit`, so privacy
  recovery still withholds them, gathered into one `Event::StateReplay`
  (Reply). The hub routes it to the asking connection only, strips the QR
  code unless that connection is linking, and drops one nobody asked for.
  The link asks when an account attaches and after every reconnect. The
  window applies a replay's events in order.
- `LoadChat`, `LoadUntil` and `FetchOlder` work remotely as they are: the
  pages arrive as `Messages` broadcasts, so every desktop of the account
  receives pages one of them asked for and merges them; `Stars` goes to
  the asker. Left as it is until the replica.

Deferred: the keyring credential store, pairing and the server settings
page, and the "Add account" choice are 3.3; adding an account on a server
(`AddAccount`, `ListAccounts`, server-wide requests on the link) and
cleaning up a server account left unlinked when its adding is cancelled
come with them. Leaving the server from a desktop does not unpair it.
An older build that reads a roster with remote entries treats them as
local accounts.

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

#### Step 3.3 outcome

Settings > Servers, pairing, the keyring store and adding accounts on a
server are in place behind `remote`; the default build draws and saves
exactly as before. Default, all-features, server and `gui,remote` builds
pass clippy with `-D warnings` and their tests on Linux (2,906, 3,105,
1,325 and 2,296 library tests, the final run under the release profile, so
debug assertions ran only in an earlier debug run of the same tests and in
CI); `cargo doc` passes with `-D warnings`; the
default `cargo tree -e normal` still lists 829 lines and `Cargo.lock` is
unchanged. The `gui,remote` tree grows from 677 to 688 lines with the
keyring stores. Only Linux was built and tested; the macOS and Windows
keyring stores are the archive's, compiled there by CI only.

- Keyring: `servers.json` now holds each server's id and name only. The
  address, the certificate's fingerprint and the device id and key are
  `ServerSecrets` in one OS keyring entry per server
  (`KeyringCredentials`: service `rocks.zapfast.ZapFast`, the archive
  keys', user `server-<profile digest>-<id>`), read back after every save
  and cached for the session. The `remote` feature brings the same three
  keyring stores as `local`. A keyring that cannot open leaves `NoKeyring`,
  which makes a pairing fail rather than keep a key that would be lost.
  `Debug` shows neither address nor key.
- Pairing (`remote::client::pair`): the pasted secret is parsed in the
  window, then a thread dials with the pairing hello under this computer's
  name (default: its host name), saves the issued key under the id the
  server will get, and reports back as `ServerNews` on a channel the
  window drains each frame. Success lists the server (named by its host),
  writes `servers.json`, opens its link, wipes the secret field, and offers
  the server's existing accounts. `PairError` maps every refusal and
  failure to its own message in `util::words` (bad secret, other format,
  code refused as wrong, expired or used, wrong certificate, either side
  older, revoked or unknown device, unreachable, rate limited with the
  wait, server unavailable, keyring). A stopped link's state reads the
  same way in Settings.
- Link requests: `RemoteLink::request(account, action, answer)` sends a
  request of the link itself (server-wide `ListAccounts` and `AddAccount`,
  or one about an account no window shows), answered once by the reply or
  `RequestError::NotConnected`; nothing is queued while offline.
- Settings > Servers (`ui/servers.rs`, a section of the one settings page):
  each server with its connection state (from `ServerState`) and Forget,
  then the masked secret field, the device name and Pair. Forget asks
  first, then forgets the server's accounts here only (no `RemoveAccount`
  is sent), its link, its entry and, on a thread, its keyring entry.
- Account switcher: with a paired server, "Add account" becomes a heading
  over "On this computer" (builds with `local`) and "On <server>" for each
  server, enabled while it is connected; a remote-only build without a
  server offers "Pair a server", which opens Settings on the section; a
  local-only build is unchanged. A server first answers `ListAccounts`;
  accounts this desktop lacks are offered in a dialog beside "Link a new
  account" (`AddAccount`), and with none a new one is made directly. A new
  account shows the usual linking screen, its QR code and pair code reach
  only this desktop, and cancelling it before it links sends its
  `RemoveAccount`, so no half-made account is left on the server.
- Downgrade safety: `accounts.json` keeps only local accounts in `order`,
  which every build reads, and the whole order in `all` beside it while any
  account is remote. An older build therefore never starts WhatsApp in a
  remote account's folder; if it saves the roster it drops `all` and
  `remote`, so the remote accounts must be added again from the server
  (their folders here hold only settings and cache). A roster with no
  remote account reads and writes exactly as upstream's.
- Demo: `servers`, `servers-pairing`, `accounts-servers`, `server-accounts`
  and `forget-server` pages (with `remote`), laid out in both themes and a
  narrow window by `demo::servers`.
- Docs: a Remote mode reference page (running the server with
  `Dockerfile.server` and `contrib/server/compose.yaml`, `pair`, `devices`,
  `revoke`, `status`, pairing and adding accounts), described as
  self-hosted, not an interface, and not stable across versions.

Deferred: the Add account button under the profile in Settings still adds
a local account in a remote-only build; there is no rename of a server, no
re-pairing in place of a revoked one (forget, then pair), and no button for
unlinking a server account for every desktop (`Action::UnlinkRemoteAccount`
has none yet). A new account left unlinked when the app quits stays on the
server until removed. The proxy setting still does not apply to server
links or pairing.

### 3.4 Media

- Downloads go through blob requests into the client's media cache; progress
  events are produced locally from chunk arrival.
- Sends upload first, then send the action with the upload id; upload
  progress and cancel work as today.
- Avatars, stickers, status media and motion clips use the same path.

#### Step 3.4 outcome

Media of a server account reaches the window as files in this desktop's own
cache, and sends upload their files first. Default, all-features, server
and `gui,remote` builds pass clippy with `-D warnings` and their tests on
Linux (2,906, 3,125, 1,325 and 2,306 library tests), all under the release
profile, so debug assertions did not run; `cargo doc` passes with `-D
warnings`, and the default `cargo tree -e normal` still lists 829 lines
with `Cargo.lock` unchanged.

- Fetches (`remote::client::fetch`): a broadcast naming server blobs that
  are not cached here (avatars, stickers, status media, motion clips, a
  sticker pack's preview) is parked until they are fetched and then
  delivered with local paths; one that fails is delivered without it
  (a bubble's `Media` becomes its retryable failure, `Words::FetchFailed`,
  never a toast; a sticker or avatar is left out). Rows (`Messages`,
  replayed state) cross with an empty path for a file the server holds
  (`Wiring::RowBlob`): the page is shown at once, files within
  `ATTACHMENT_DOWNLOAD_LIMIT` are fetched on their own, larger ones on a
  `Download` click, and each arrives as `Event::Media`. Progress events are
  made here from chunk arrival. At most eight fetches run per connection
  (the server's `MAX_FETCHES`, checked by a test); the rest queue, and a
  `Busy` answer requeues with a growing delay. A deleted message or chat
  cancels its fetch, and a fetch cut by a disconnect starts again on the
  next connection.
- Cache (`remote::client::media`): `server/` under the account's media,
  avatar and sticker caches, one folder per blob named by its chat and id
  in hex (hashed when long), `f<length>.<ext>`, written to a `.part` file
  and renamed. A blob already cached is not fetched again; an avatar is
  checked against the server once a minute at most, and kept when the
  first chunk's length matches. The extension travels on a fetch's first
  chunk (`BlobChunk::extension`, plain ASCII, at most 16 bytes, never
  logged). A `Download` for a file whose server copy is gone, or an
  `AttachmentMissing` once the server's copy is gone too, goes to the
  server as a `Download` again.
- Uploads (`remote::client::upload`): `SendFiles`, a sticker not from the
  server, `SaveSticker`, a new group's picture and a status image upload
  each file (an `Upload` request, then 256 KiB chunks read from disk on a
  blocking thread, four ahead) before the command goes out with the
  uploads' server paths. Each attached file has a progress strip of its
  own, cancelled through the usual upload gate; the server's worker shows
  its own strip for the send to WhatsApp afterwards. `TooLarge` reads
  "too large for your server" (`Refusal::TooLargeForServer`);
  `UploadReady` failures, `StoreFull`, `UploadBroken` and a disconnect
  read as the send's usual refusal (`Refusal::NotUploaded`, the status
  and group dialogs' own failures).
- Local commands: Settings > Storage measures and empties the client
  cache (`backend::media_files`, moved out of the worker unchanged);
  saving an attachment, saving several, and showing one in its folder work
  from the cache; `AttachmentMissing` forgets the copy and fetches it
  again.
- Docs: the Remote mode page describes files.

Known gaps: sending a whole sticker pack (`SendStickerPack`) is refused
(`Uploads::upload_pack` returns `None`); chat sounds, link previews, GIF
animation, chat exports, call devices, the download folder and starting the
archive over stay "not yet" from a desktop; `FetchStatusMedia` is not
intercepted, so a status video is fetched only once the server has it;
thumbnails are not fetched as blobs; an avatar changed on the server within
a minute of its last check shows on the next notice; a row whose server copy
is unknown to this desktop is downloaded by the server again rather than
fetched. Only Linux was built and tested.

### 3.5 Connection state in the window

- The existing `LinkStatus` keeps meaning "server to WhatsApp". A second
  state, "this app to the server", is shown where the link banner is shown
  today. While the server is unreachable the account is disabled as a whole
  (Phase 5 turns this into read-only).

#### Step 3.5 outcome

The window shows this app's connection to the server beside the WhatsApp
link, and a server account is disabled as a whole while the server is out
of reach. Default, all-features, server and `gui,remote` builds pass
clippy with `-D warnings`, their tests, `cargo doc` with `-D warnings` and
the review-evidence check on Linux, all under the release profile (so debug
assertions did not run). Only Linux was built and tested.

- State: `ServerState::reach()` and `RemoteLink::reach()` give a small
  `Reach` (`Up`, `Reconnecting`, `Stopped(Stop)`, `NotPaired`) without
  copying the account list. `ServerLinks::reach(server)` answers
  `NotPaired` when no link is open (no pairing or no readable key).
  `LinkStatus` still means server to WhatsApp and is untouched.
- Repaints: `Connection::set_state` already wakes every attached account's
  waker, so a change reaches the window by the existing event path. No
  timer was added and no countdown is shown: the banner says "trying
  again", not a number of seconds, so nothing needs a repaint at a
  deadline. A client test counts the wakes across a drop and a revocation.
- Banner (`ui::banner`, now `banner_panel` plus one `BannerButton`): for
  a server account whose `Reach` is not `Up` it replaces the WhatsApp line
  (retrying, or the stop's reason in the Settings > Servers wording).
  Revoked, unknown device, wrong certificate and refused pairing code
  offer **Pair again** (`Action::ShowServers`, Settings on the Servers
  section); a version mismatch names the side to update and offers none.
  The line now wraps in the room its button leaves it, which also applies
  to the existing banners. An account not linked yet shows the same text
  on the linking card.
- Disabled: `App::is_connected()` now also needs the server, and the views
  that read `app.link.is_connected()` read it instead, so menus, dialogs
  and interactive buttons that wait for a connection do too. The
  composer is replaced by "Sending is off while your server is not
  reachable", and reply, reaction chips and the remove-reaction button
  are off (`View::server_down`). Other actions are not disabled one by
  one: the link still answers an action the person takes with "Not
  connected to the server" (3.1). Phase 5 turns this into read-only.
- Leftovers of 3.3: Settings > Account has **Unlink for all computers**
  on a server account, which opens `Dialog::ConfirmUnlinkRemote` and
  sends `Action::UnlinkRemoteAccount` only on the confirming button. In a
  build without `local`, **Add account** there opens the account switcher
  (`Action::ChooseAccountPlace`) instead of adding a local account.
  "Pair a server" uses `Action::ShowServers` too.
- Demo: `server-reconnecting`, `server-revoked`, `server-version` and
  `server-unlink` pages, laid out in both themes by `demo::servers`, with
  tests for the banner text, the missing composer, **Pair again** opening
  Settings > Servers, the unlink dialog (Cancel sends nothing, Unlink
  sends `RemoveAccount`) and the button showing on server accounts only.
- Docs: the Remote mode page describes the banner, the disabled state and
  the unlink button.

Deferred: the countdown to the next retry; a "Retry now" button for a
waiting link (`RemoteLink::reconnect_now` exists, no action reaches it);
disabling every sending action in the views one by one; per-server rather
than per-account banners in the account switcher.

### 3.6 Demo and tests

- The `demo` feature gains a remote account backed by an in-process loopback
  server, so every screen's layout test covers the new states.
- Integration tests: two `Backend::remote` handles on one loopback server see
  each other's sends, edits, reactions and deletions.

#### Step 3.6 outcome

The demo has a server account served through the Phase 2 hub in the same
process, and two desktops on one loopback server see each other's changes.
Every Action is either covered end to end, round-tripped through the wire,
or on the written list of known gaps
([phase-3-action-coverage.md](phase-3-action-coverage.md)). Default,
all-features, server and `gui,remote` builds pass clippy with `-D
warnings` and their tests on Linux (2,906, 3,146, 1,329 and 2,316 library
tests), all under the release profile, so debug assertions did not run;
`cargo doc` passes with `-D warnings`, as do the review-evidence and
dependency-source checks. The new two-desktop, demo and coverage tests
passed eight runs in a row.

- Sample engine (`remote::server::sample`, test and demo builds only): an
  `Engine` whose worker per account is a thread over a fixture account
  (chats, text messages, contacts, our name). It answers `ReplayState`,
  `LoadChat`, `FetchOlder` (nothing older), `SendText`, `EditText`,
  `React`, `Revoke`, `DeleteLocal`, `MarkRead`, `MarkUnread`, `SaveDraft`,
  `SetGroupName` and `ChangeGroupMember` with the events the worker emits
  for them, and ignores the rest. An account with no fixture is a new one, unlinked, with
  a fixture QR code. Nothing is logged.
- Demo (`demo::remote`, built with `remote` and `server`, since the hub
  needs the `server` feature and with it the engine): pages
  `remote-account`, `remote-reconnecting`, `remote-stopped` and
  `remote-linking`. The account on screen moves to a hub on a thread of its
  own, running the sample engine over the demo's own sample account (text
  messages only), and reaches it through `Backend::remote` over an
  in-memory link (`remote::client::in_process`, which attaches the
  transport to the hub as the listener would after the handshake; no TLS,
  socket or device check). The window is emptied first, so its chat list
  and open conversation are what the server replayed and paged. The hub
  stops once the window lets go of the link. Linking asks the hub for a new
  account (`AddAccount`), so the server's QR code reaches this desktop
  only, as in the real flow. The reconnecting and stopped pages show those
  states over the live link. `demo::remote` lays out each state alone, in
  the light theme, with Settings and with other screens, wide and narrow,
  and checks the chat list and conversation come from the server, a text
  sent goes out and comes back as the server's broadcast, the banners and
  the missing composer, and the QR code. A `gui,remote` build without
  `server` has no hub, so these pages are not in it; its server pages
  remain the fixtures of steps 3.3 and 3.5.
- Two desktops (`remote::client::tests::desktops`): two links and two
  `Backend::remote` handles for one account, against the hub behind its
  real TLS listener on 127.0.0.1 with the sample engine. A send, an edit, a
  reaction and its removal, a delete for everyone and a delete for me, read
  and unread state, drafts (shared, last write wins, and replayed to a
  third desktop that attaches later), a member removed from a group and a
  group renamed each reach both desktops as broadcasts; the answer to the
  member change reaches only the desktop that asked.
- Coverage (`remote::coverage`): generated from the code, so it cannot
  drift. An Action named in a test that drives `Backend::remote` against
  the hub is end to end; every Action must be in the conversion tests'
  `sample_commands`, which round-trips each one through the codec and JSON
  with the client's and the server's file tables (that test already
  iterated every Action of `classify::COMMANDS`, so no second one was
  written); the known gaps are a list with reasons, and a test fails if one
  of them becomes covered. The table also lists the Local commands a server
  account passes over or answers "not yet". Rewritten with
  `ZAPFAST_BLESS_COVERAGE=1`. Today: 16 Actions end to end, 58 round trip
  only, 12 known gaps (sticker packs, GIFs, the profile and group picture
  pickers, status media, and the seven call Actions of Phase 6), 86 in all.
- `cargo tree --no-default-features --features gui,remote -e normal
  --prefix none` lists no whatsapp-rust or wacore (688 unique lines; the
  default build 829, the server build 481, as before), which is CI's check
  in the quality job. `Cargo.lock` is unchanged.
- Small edits outside the new modules: `Backend::recording_with_events`
  is also built for the demo, `ServerLinks::insert_link` (test and demo)
  lists a server with a link already open, `RemoteLink::start` gains the
  in-process dialer beside the pinned one, the client tests' `Server`
  takes any engine, and two demo hooks on `App` (its waker, and applying
  the backends' events now).

Deferred: the sample engine answers only the actions above, so other
Actions stay round trip only until the maintainer's real-server pass; the
demo's server account has text messages only, since the sample's files are
the desktop's own.

### Phase 3 outcome

- A remote-only build links no whatsapp-rust: met. CI's quality job checks
  `cargo tree` for the `gui,remote` build and fails on whatsapp-rust or
  wacore; the same command passes locally.
- Every command class Action has been exercised by a test or is on a
  written list of known gaps: met, by the generated
  [coverage table](phase-3-action-coverage.md).
- On a real server, the maintainer can link, read, send text and media,
  react, edit, delete, search, manage a group and post a status from two
  desktops: needs the maintainer. Everything here runs against the hub with
  stand-in engines; nothing in this phase talked to WhatsApp. The pass to
  make: run `zapfast-server`, pair two desktops, add an account and link it
  from one, then on both read a chat, send a text and a picture, react,
  edit, delete for everyone and for me, search, rename a group and change a
  member, and post a text and a picture status, each showing on the other
  desktop.
- Platforms: only Linux was built and tested, under the release profile
  (so debug assertions did not run here). Windows and macOS were neither
  built nor run in this phase; CI's test matrix builds and tests them where
  it runs.

## Exit criteria

- A remote-only build links no whatsapp-rust (checked with `cargo tree`).
- On a real server, the maintainer can link, read, send text and media,
  react, edit, delete, search, manage a group and post a status from two
  desktops.
- Every command class Action has been exercised by a test or is on a written
  list of known gaps.
- Linux, Windows and macOS: say which were run and which only compiled.
