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

### 4.5 Active-chat hints (only if needed)

- If two clients fight over read state in practice (one focused, one hidden),
  add nothing: hidden clients already send no receipts. This step exists to
  record that the case was tested.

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
