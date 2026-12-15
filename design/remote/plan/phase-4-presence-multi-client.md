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
