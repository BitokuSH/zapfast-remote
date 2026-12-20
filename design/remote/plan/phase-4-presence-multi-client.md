# Phase 4: Presence and multi-client behaviour

Goal: the account's online, typing and read state follow the people at the
windows, never the server (ADR-006, FR-R1 to R6).

## Steps

### 4.1 Presence aggregation

- The hub keeps `online: bool` per connection per account and passes the OR to
  the worker's `set_online`. The worker's linger and generation logic are
  untouched.
- Connection close and heartbeat timeout set that connection to `false`.
- A client sends its state again after every reconnect.
- The server has no flag, environment variable or admin command that sets
  presence.

#### Step 4.1 outcome

Most of 4.1 was already in place from Phases 2 and 3; this step moved it
into a module of its own, closed one gap in detecting a silent desktop and
added the tests.

- Already there: the hub kept each connection's last `SetOnline` per
  account and told the worker the OR only when it changed, a closed
  connection counted as `false`, the server's transport closed a
  connection silent for `IDLE_TIMEOUT` (30 seconds), which ends the
  connection's task as a close does, and the client sent each account's
  last `SetOnline` again after every reconnect
  (`client/tests.rs::the_link_reconnects_after_a_drop_and_events_continue`).
  The worker builds every bot with `PresencePolicy::Manual` and its linger
  and generation logic are untouched.
- Built: `remote::server::presence::Presence` holds one account's presence
  and typing per connection and hands the hub the command for the worker
  only on a change; the hub's `Slot` keeps one instead of its own map.
  Its module docs state the rule that the server has no flag, variable,
  setting or command that sets presence or typing, and
  `zapfast-server`'s `no_command_sets_presence_or_typing` checks the usage
  offers none.
- Gap closed: a WebSocket send now fails with `TransportError::Idle` when
  the other end does not take it within the idle timeout. Before, a desktop
  that froze or lost its network after a large frame filled its socket's
  buffers left the connection's task waiting in the send, where the
  receive and its timeout were never polled, until the operating system
  gave up on the connection many minutes later; the account stayed online
  that long. The same rule applies on the client, so a single message that
  takes over 30 seconds to go out (a 256 KiB blob chunk on a link slower
  than about 70 kbit/s) now drops the connection, which reconnects.
- No startup announcement: an account with no desktop hears neither
  `SetOnline` nor `Composing` from the hub
  (`with_no_desktop_the_account_is_never_online`). The worker may still
  announce *unavailable* once connected, as upstream does with the window
  closed, which keeps the phone's push notifications; it never announces
  available on its own.
- Focus moving between desktops: when B gains focus before A hears it lost
  it, the worker hears nothing. In the other order the hub passes on
  `SetOnline(false)` then `SetOnline(true)` as they came, and the worker's
  `PRESENCE_LINGER` absorbs it, as it absorbs one window's own quick focus
  changes. The hub deliberately adds no linger of its own, so the linger
  applies once.
- Tests: `server/presence.rs` (the rules, 10 tests), `server/tests/presence.rs`
  (the hub with recording workers: zero, one and two desktops, focus moving
  both ways, the last desktop going, a desktop dropped for a bad frame),
  `listener/tests.rs::a_desktop_that_falls_silent_lets_go_of_presence_and_typing`
  (real sockets, a 300 ms idle timeout, a client that keeps its socket open
  and says nothing), `websocket.rs::a_send_the_other_end_does_not_take_fails_after_the_idle_timeout`,
  and `client/tests.rs::two_desktops_typing_show_one_indicator_until_the_last_one_goes`
  (two `Backend::remote` desktops over TLS). The 24 hour soak on a real
  account is still the maintainer's.
- Checks, Linux only, all under the release profile (so debug assertions
  did not run): `cargo fmt`, clippy with `-D warnings` and the tests of the
  default, all-features, server and `gui,remote` builds (2,906, 3,167,
  1,349 and 2,316 library tests), `cargo doc` with `-D warnings`, the
  review-evidence and dependency-source checks, and no whatsapp-rust or
  wacore in the `gui,remote` tree. The new tests passed eight runs in a
  row. Windows and macOS were not built; nothing here is platform
  specific.

### 4.2 Read, played and viewed

- `MarkRead`, `MarkUnread`, `MarkPlayed`, `MarkStatusViewed` are accepted only
  as client actions. The client sends them under the same conditions as today
  (window focused, not locked, chat on screen).
- After the worker files the change, the broadcast carries the new unread
  state. Other clients clear the badge and take back the chat's notification.
- `WatchReceipts` becomes per connection: the hub tracks which message each
  client is watching and unions the interest.

#### Step 4.2 outcome

- Already there: `MarkRead`, `MarkUnread`, `MarkPlayed` and
  `MarkStatusViewed` are client Actions (`classify.rs`), and nothing on
  the server makes one: the hub passes a connection's request to the worker
  as it came and has no other path to these commands, the sample engine
  answers them, and the worker never sends them to itself. The window's
  gates are upstream's and do not look at where an account lives: a chat is
  marked read only with the window focused, not hidden, not locked
  (`window_focused` stays false behind the app lock) and the chat on
  screen, and events of an account out of sight are applied with
  `events_hidden`, which sends nothing. The broadcast part was already
  there too: the worker answers a read with `ChatUpdated` (unread 0),
  which every connection hears, and upstream's `handle_chat_updated`
  clears the notification of a chat whose update says it is read, the same
  path a read on the phone takes. Nothing in the window needed changing.
- Built: per-connection receipts. The worker followed one message
  (`receipts_watch`), so a second desktop opening "Message info" took the
  slot from the first, and replies went to whichever asked last. The worker
  now keeps a list (a minimal mechanical change: the field became a `Vec`,
  a filed receipt rereads only its own message, and the window's
  `WatchReceipts(Option<..>)` replaces the list with at most one entry, so
  upstream's behaviour is unchanged), and a new
  `Command::WatchReceiptsOf(Vec<..>)`, classified Internal, lets the hub
  hand it the union. `remote::server::receipts::ReceiptWatches` keeps each
  connection's watched message; a connection starting to watch always has
  the worker reread (so a second watcher of the same message hears the
  current receipts at once), stopping, closing or being dropped tells the
  worker only when the union changed, and each `Receipts` goes, as
  `Unrequested`, to the connections watching that message and no others.
  `Unrequested` rather than a reply to the `WatchReceipts` request: a
  "Message info" left open past the client's request memory (ten minutes)
  would otherwise stop updating. `routes.rs` no longer routes receipts.
- Built: the client remembers each account's watched message and sends it
  again after a reconnect, as it does `SetOnline`, since the hub drops the
  interest with the connection and the window does not ask twice.
- Tests: `server/receipts.rs` (the union, 2), `server/tests/receipts.rs`
  (the hub: each connection hears only its message, a stop and a close drop
  the interest, the hub makes no read, played or viewed mark and passes a
  desktop's own on), the worker's
  `a_servers_worker_follows_several_messages_receipts`,
  `client/tests.rs::each_desktop_follows_its_own_receipts_across_a_reconnect`
  (two `Backend::remote` desktops over TLS), and
  `app/remote_desktops.rs`: whole windows with their own links to one hub
  in process, whose sample engine now records the commands it handled and
  lets a test emit what WhatsApp would bring.
  `a_read_on_one_desktop_clears_the_others_badges_and_notifications` has
  three desktops away from a chat (one on the chat list, one on the chat
  with its window unfocused, one showing another account): all three
  notify, none marks the chat read; the first opens the chat, and the other
  two clear their unread count and take back their notification, with
  exactly one `MarkRead` reaching the worker.

### 4.3 Typing and recording

- `Composing` is tracked per connection; the hub sends "paused" for a chat
  when its last composing connection goes away.
- Two clients typing in the same chat produce one indicator.

#### Step 4.3 outcome

- Built: `Presence` keeps, per chat, the connections typing there in the
  order they started. The worker hears `Composing { composing: true }` when
  the first starts and `composing: false` ("paused") when the last stops,
  closes, falls silent past the idle timeout or is dropped; the stops go
  out before an accompanying `SetOnline(false)`. Two desktops typing in one
  chat give one start, and one desktop's paused never stops another's
  indicator. A paused from a connection that was not typing there is
  dropped.
- Refreshes: upstream's composer sends one start per burst of typing and a
  paused after `COMPOSING_TIMEOUT` (4 seconds) without a keystroke, and
  never repeats a start in between, so there is nothing to refresh today.
  Should a client repeat its start, the hub passes it on when it comes from
  the connection that started first (the one now first once that one
  stops), and drops repeats from the others, so it stays transparent to the
  typing client and never multiplies starts. The hub keeps no timer and
  sends nothing once the desktops are gone, except the paused that ends
  their typing.
- Recording: `Command::Composing` carries only a bool, and ZapFast sends no
  recording chat state, so there is no second kind to arbitrate. The module
  docs record the rule for one: a recording state would be kept per chat
  and kind in the same way, so one desktop recording and another typing
  each keep their own indicator.
- Not resent on reconnect: unlike presence, a typing state is not repeated
  after a reconnect. The connection's loss already sent the paused, and the
  window starts again with its next burst of typing, at most
  `COMPOSING_TIMEOUT` later.
- Docs: `docs/_reference/remote-mode.md` says a desktop that stops
  answering for 30 seconds no longer counts or shows you typing, and that
  several desktops typing in one chat show one indicator.
- Coverage: `Composing` is now covered end to end
  ([phase-3-action-coverage.md](phase-3-action-coverage.md), regenerated).

### 4.4 Notifications and focus

- Each client decides its own notifications from broadcasts. `Event::Incoming`
  carries what is needed already.
- Per-client-only state stays local and is listed here so it is deliberate:
  app lock, window and theme settings, device preferences, download folder,
  notification sounds, wallpaper image.
- Shared state, synced through the archive: drafts, stars, labels, mute,
  archive, pin, lock, favourites.

#### Step 4.4 outcome

- Notifications: nothing to build. `Event::Incoming` is a broadcast, and
  each window runs upstream's `maybe_notify` on it, which does not look at
  where the account lives. The tests above show a remote account's desktop
  notifying when its reader is away (on another chat or the list, window
  unfocused or hidden, or the account out of sight, which notifies as
  upstream does) and not while its window is in use on that chat.
- The deliberate list, checked against the code. "Shared" means the
  change is an Action the server's worker files, whose result reaches every
  desktop as a broadcast; "per client" means it never leaves the desktop.

| State | Where | How | Status |
| --- | --- | --- | --- |
| App lock | Per client | Settings, `app_lock` | As intended |
| Window, theme, wallpaper colour | Per client | Settings | As intended |
| Wallpaper image | Per client | `PickWallpaperImage` (Local), a local copy | As intended |
| Device preferences | Per client | `SetPreferredDevices` (Local) | As intended; calls are Phase 6 |
| Download folder | Per client | `SetDownloadFolder` (Local) | As intended |
| Notification sounds | Per client | Settings, `PickNotificationSound` (Local) | As intended |
| A chat's own sound | Per client | `SetChatSound` (Local) | Gap: not available yet on a server account (Phase 3 coverage) |
| Local sticker packs | Per client | `CreateStickerPack` and others (Local) | Gap: not available yet on a server account |
| Chat export | Per client | `ExportChat` (Local) | Gap: needs the replica (Phase 5) |
| Link previews | Per client | `FetchLinkPreview` (Local) | Gap: passed over on a server account |
| GIF search | Per client | `SearchGifs` (Local) | Gap: not available yet on a server account |
| Global voice speed | Per client | Settings `voice_speed` | As intended |
| Read receipts switch | Account | Settings, overridden by the account's privacy broadcast | As upstream |
| Drafts | Shared | `SaveDraft`, `Event::Drafts` | Shared, tested end to end |
| Stars | Shared | `SetStar`, `Event::StarChanged` | Shared (worker emits a broadcast); round trip tested only |
| Labels | Shared | `CreateLabel`, `UpdateLabel`, `DeleteLabel`, `SetChatLabels`; `Event::Labels`, `ChatUpdated` | Shared; round trip tested only |
| Mute | Shared | `SetMuted`, `ChatUpdated` | Shared; round trip tested only |
| Archive | Shared | `SetArchived`, `ChatUpdated` | Shared; round trip tested only |
| Pin | Shared | `SetPinned`, `ChatUpdated` | Shared; round trip tested only |
| Lock | Shared | `SetLocked`, `ChatUpdated` | Shared; round trip tested only |
| Favourites | Shared | `SetFavorite`, `ChatUpdated` | Shared; round trip tested only |
| A chat's voice speed | Shared | `SetChatVoiceSpeed`, an archive column, `ChatUpdated` | Shared; round trip tested only |
| Disappearing timer | Shared | `SetDisappearingTimer`, `TimerSaving`, `ChatUpdated` | Shared; round trip tested only |
| Keep chats archived | Split | `SetKeepChatsArchived` sets the server worker's flag; the switch is the desktop's process-wide `Settings` | Gap, below |
| Read state | Shared | `MarkRead`, `MarkUnread`, `ChatUpdated` | Shared, tested end to end (4.2) |

- Gap not fixed, too large for this step: **Keep chats archived**. The
  switch lives in each desktop's process-wide settings, and on a server
  account it only sends `SetKeepChatsArchived`, which sets a flag in the
  server worker's memory. The phone's own synced setting wins whenever
  the archive has it; without it, the last desktop to change the switch
  wins, other desktops' switches show their own last choice, and a
  restarted server falls back to the worker's default (on) until a desktop
  changes it again. Sharing it needs the value kept per account on the
  server and a broadcast the switch reads, which is a settings change for
  the maintainer. The docs say how it behaves today.
- No small gap needed a fix: every shared item already goes through an
  Action whose result is a broadcast. Most are covered only by the wire
  round trip; the sample engine answers drafts and read state, the two
  that matter most across desktops.

### 4.5 Active-chat hints (only if needed)

- If two clients fight over read state in practice (one focused, one hidden),
  add nothing: hidden clients already send no receipts. This step exists to
  record that the case was tested.

#### Step 4.5 outcome

Tested, and nothing was added.
`app/remote_desktops.rs::a_focused_desktop_reads_and_a_hidden_one_on_the_same_chat_follows`
runs two windows on the same chat of one server account, one focused and
one hidden, through three incoming messages: each time the focused one
reads at once (one `MarkRead` per message reaches the worker) and shows no
notification, and the hidden one notifies, sends nothing, and clears its
count and takes back its notification when the read arrives. There is no
fight to arbitrate: a hidden window never sends a read, so no hint about
the active chat is needed.

## Tests

- `tests/presence.rs` grows a hub level: zero clients, one, two; focus moves;
  one crashes without closing; the linger is applied once.
- A 24 hour soak on a real account with no client (done by the maintainer):
  the phone shows the linked device as never online, and push notifications
  reach the phone normally.
- Read on A clears B's badge and notification; hidden B never marks read.
- Typing stops when the typing client's connection is cut.

## Exit criteria

- Success criteria 1 and 2 of the requirements are demonstrated.
- The list of per-client and shared state above is confirmed by the
  maintainer.

## Phase 4 outcome

Exit criteria:

- Success criterion 1 (a message read on one desktop is read on the other
  within a second): demonstrated in process. A read on one window reaches
  the others as the chat's update, which clears their count and takes back
  their notification (`app/remote_desktops.rs`, the hub in process with the
  sample engine; the client tests over TLS on 127.0.0.1). Two desktops on
  different networks against a server on a VPS were not run.
- Success criterion 2 (with no desktop for a day the account showed as
  available for none of it): the hub never makes the account online,
  typing or read on its own, which the tests check at every level, but the
  24 hour soak on a real account with no client is the maintainer's.
- The per-client and shared list (4.4) is written down and checked against
  the code; it needs the maintainer's confirmation, with the one split
  item, Keep chats archived.

For the maintainer:

- Run the 24 hour soak: a real account on a server with no desktop
  attached; the phone should show the linked device never online, and push
  notifications should reach the phone normally.
- Confirm the per-client and shared table in step 4.4, and decide whether
  Keep chats archived becomes a per-account setting kept on the server.
- Decide on the client's send timeout on slow links (step 4.1): a single
  frame that takes more than the 30 second idle timeout to go out (a 256
  KiB blob chunk below about 70 kbit/s) drops the connection, which then
  reconnects. Smaller blob chunks or a longer timeout for blob sends would
  avoid it.
