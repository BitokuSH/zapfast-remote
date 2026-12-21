# Phase 5: Replica and offline reading

Goal: every client holds a full encrypted copy of each account's archive,
answers queries from it, and stays readable without the server (ADR-007,
ADR-009, FR-D1 to D3).

The capture method comes from spike 0.4; the steps assume the session
extension and note where the fallback differs.

## Steps

### 5.1 Local paths out of replicated rows

- Move every machine-local path out of replicated rows into client-local
  tables that are never replicated (`media_files`, `sticker_files`,
  download-folder names), as spike 0.4 recommends: today they sit in
  `messages.content`, `statuses.content`, `stickers.path` and `meta`.
- Give `messages` an explicit arrival-order column and stop using rowid to
  break timestamp ties, since rowids are not replicated.
- A test checks that every archive table has a primary key.
- This is an archive migration and applies to local mode too, so it gets its
  own tests with fixtures of the old layout.

#### Step 5.1 outcome

Done in `src/archive/local_files.rs`, with small edits to the archive's
readers and writers. Paths and the arrival order move in one migration,
version 1 of `meta` key `local_files`.

- Moved out of shared rows:
  - `messages.content`: `$.media.path` and `$.card.image.path` (slot
    `media`), `$.motion.path` (`motion`), `$.audio.path` (`audio`) and
    `$.card.carousel[i].image.path` (`card:i`) go to
    `media_files (chat, id, slot, path)`.
  - `statuses.content` `$.media.path` goes to `status_files (id, path)`.
  - `stickers.path` goes to `sticker_files (hash, path)`. The column stays,
    always NULL, so an older build still opens the archive.
  - `meta` keys `download_folder:*` and `download_folder_owner:*` go to
    `local_meta (key, value)`; `download_folders.rs` reads and writes there.
  - Nothing else holds a path: avatars are files only, `quoted`, `reactions`
    and `mentions` carry none, and the other tables were checked.
- Triggers delete a message's, a status's and a sticker's files with their
  row, so a replica's own files follow the rows `apply` deletes. `clear`
  empties the new tables except `sticker_files`, as it leaves `stickers`.
- Readers put the paths back (`fill_files` after each query that returns
  messages, a join for statuses and stickers), so the interface and the
  wire see the same `Message` as before. A write of a message's content
  replaces its recorded files with the paths that content holds, which is
  what writing a path inside the content did; files already recorded as
  they are are not written again. A download (`put_media_path_at`) now
  writes only its `media_files` row and no longer rewrites the message.
  Path listings (`media_paths`, `motion_paths`, `carousel_media_paths`,
  `files_only_in`, `file_in_use`, a removed chat's files, recent stickers)
  read `media_files` instead of `json_extract` over every message.
- Merges (privacy id into phone number, broadcast list into a person's
  chat) copy the moved messages' files as their upsert settles content, and
  `settle_duplicates` compares and restores files along with content.
- Arrival order: `messages.arrival` (`MIGRATIONS`), indexed. A new row takes
  `MAX(arrival) + 1` in `insert_message`, and a trigger numbers any other
  insert the same way, so the merges and tests' raw inserts need no change.
  Existing rows take their rowid, which is exactly today's order. Every
  `ORDER BY`, cursor and position that broke ties with `rowid` uses
  `arrival`: the chat list's last message, the unread boundary and unread
  mention window, paging (`messages`, `messages_range`), search, the info
  panel's media, the album and its anchor, `oldest`, `latest_id_from`,
  `unread_incoming`, the call log, broadcast-list adoption and the chat
  export's cursor and ceiling. The chat list still joins its last message
  by rowid, which is only a row's handle inside one file.
- Migration: each 2,000 messages without an arrival number are numbered and
  stripped in one `Batch`, so the write-ahead log stays small and a stopped
  migration resumes; statuses, stickers, folder names and the version mark
  then move in one more. Readable content is rewritten exactly as this
  build writes it when it reads back unchanged; anything else (content of a
  newer build) loses only its paths, every other field kept. Edited rows
  keep their stored (edited) content: only the path leaves it. The
  derived-content backfills (`backfill`, interactive v4, albums, view once,
  round videos) still read the message with its paths, carry them with
  `keep_local_paths` and write them back through `set_derived` or
  `set_content`, which records them again; their existing tests pass
  unchanged. One info line gives counts only.
- Tests (`archive::local_files::tests`): every table has a primary key
  (all did; no table needed one); stored content carries no path and reads
  back whole, including a carousel, an audio sticker and a motion photo; a
  download records its file without rewriting the message; an old-layout
  SQLCipher archive (paths in content, `stickers.path`, folder names in
  `meta`, an edited row, a newer build's content, ties within one second)
  migrates with every path, the edit and the order kept, a message filed
  afterwards comes last, and opening again or rerunning the migration
  changes no row; an interrupted migration resumes; `split_paths` takes
  only paths. Existing tests that wrote paths into content JSON or made
  content writes fail now do the same to `media_files`
  (`a_revoked_message_lets_go_of_its_protobuf_and_its_own_files`,
  `media_path_updates_must_actually_write_the_row` and the
  `set_derived_update_failure` fixture).
- Benchmarks, release build, the same machine, old and new binaries run
  alternately twice:

  | Bench | Before | After |
  | --- | --- | --- |
  | `history_write_bench` first sync (38,840 messages) | 14.0 s, 14.2 s; 185.7 MiB written; archive 83.9 MiB | 9.6 s, 10.5 s; 187.9 MiB written; archive 84.5 MiB |
  | same, replay | 11.6 s, 11.9 s; 0.5 MiB | 8.2 s, 9.1 s; 0.5 MiB |
  | same, 5,000 deletions | 1.58 s, 1.57 s; 1.2 MiB | 1.66 s, 0.96 s; 1.2 MiB |
  | `catch_up_bench` (15,000 messages) | 8.05 s, 9.33 s | 8.12 s, 7.74 s |

  Writes grow 1.2% (the arrival index). The history speed-up comes from
  `Archive::message` now caching its statement, which history filing calls
  for every message; the rest is noise. The new ignored
  `local_files::tests::migration_bench` migrates 40,000 old-layout messages
  (4,000 with a file) in 0.55 s, with a 5.4 MiB write-ahead log.
- Deviations: `status_files` is a table of its own rather than a slot in
  `media_files`, since statuses have no chat. The rowid tie-breaks of
  `message_pins`, `stars` and `local_labels` (`pinned_at`, `starred_at`,
  `created_at`) are left as they are: their ties are rare and their order
  is not this step's; 5.4 should break them by primary key before replicas
  show them.
- Downgrades: an older build still opens a migrated archive, but it writes
  paths into content again and its downloads are not in `media_files`.
  Readers keep a path still in content when nothing is recorded, but the
  path listings do not see it.
- Needs the maintainer: run the migration once on a copy of a real,
  long-used archive (Linux, and ideally Windows and macOS) and compare the
  album, recent stickers, saved-download folders and a chat's order before
  and after; only synthetic fixtures were used here.

### 5.2 Change capture on the server

- Enable rusqlite's `session` feature for `remote` and `server` only.
- In the server build, run each turn of the worker loop, and its startup
  work, in one outer archive batch: today most commands, tick pumps and
  backfills commit on their own (spike 0.4, "Writes outside a batch").
- Attach a session to every replicated table; just before the outermost
  batch commits, insert its changeset into `change_log (seq, epoch,
  changeset)` in the same `archive.db` and transaction, then restart the
  session.
- The schema epoch is a hash of `sqlite_master`. Schema changes,
  derived-content backfills and `clear` mark the log "snapshot required".
- Retention and compaction (Q2).
- The hub tags each broadcast with the change number it follows.

#### Step 5.2 outcome

Done in `src/archive/capture.rs` (server builds only) and
`src/backend/worker/turns.rs`, with hooks in `Archive::begin_batch`,
`end_batch` and `clear`, and a few lines in the worker's `run`.

- Build: `remote` and `server` enable `rusqlite/session`; `default` resolves
  exactly the same features as before (`cargo tree -e features` compared
  before and after). The lockfile gains `bindgen` 0.73.2 from crates.io, which
  `libsqlite3-sys`'s `session` needs (its `buildtime_bindgen`), as spike 0.4
  found; nothing else changes. A test reads `PRAGMA compile_options` and finds
  `ENABLE_SESSION`, `ENABLE_PREUPDATE_HOOK` and `HAS_CODEC` in the bundled
  SQLCipher, so the trigger-fed fallback is not needed.
- Who captures: the server's engine calls `capture::enable(archive.db)`
  before it starts a worker; the worker, once its archive opens, starts a
  session only for an enabled archive (`turns::first`). A desktop, even one
  built with every feature, enables nothing, opens no batch it did not open
  before, and creates no `change_log`.
- Turns: on a capturing archive the worker opens one outer batch around
  each pass of its `select!` loop (`begin_turn`/`end_turn`, through the
  existing `open_batch`/`close_batch`, so cache files still drop after the
  commit), around the startup work before the backfills, around
  `start_bot`, and around the shutdown after the loop. `runtime_events` and
  `apply_history` nest inside as savepoints. Writes made outside any batch
  are still recorded and ship with the next outermost commit.
- Capture: one session on the archive's connection, filtered to
  `capture::REPLICATED` (27 tables). `capture::LOCAL` lists `media_files`,
  `status_files`, `sticker_files`, `local_meta`, `change_log` and
  `change_log_state`; a test fails on a table in neither list, or in both,
  or without a primary key. `end_batch`, when it closes the outermost batch
  (a depth count kept by `begin_batch`/`end_batch`), takes the changeset,
  inserts it into `change_log (seq INTEGER PRIMARY KEY AUTOINCREMENT, epoch,
  at, changeset)` and restarts the session, all before `RELEASE`. An empty
  changeset writes nothing. If the log insert or the commit fails, the
  batch rolls back with its entry. The session is a rusqlite `Session` whose
  lifetime is erased; it lives in a field declared before the connection,
  so it is deleted first (two small `unsafe` blocks, documented).
- Schema epoch: SHA-256 of `type`, `name` and `sql` of every table, index
  and trigger in `sqlite_master` whose table is replicated, sorted by type
  and name. Local tables do not count.
- Snapshot required: a marker is a `change_log` row with no changeset, and
  `change_log_state.snapshot_from` holds the newest marker's `seq`. Markers
  are written when the epoch differs from the one recorded (including the
  first start), when the connection wrote data before capture started
  (`prepare`'s fixups, such as `prune_receipts` deleting old orphaned
  receipts), at `clear` (the session stops recording until the commit, so
  the deletions are never held), and after the derived-content backfills
  if they wrote anything. The backfills, `adopt_broadcast_lists` and
  `relocate_media` run outside any turn with the session off, keeping their
  own commit sizes; `derived_pending` in `change_log_state` marks them as
  running, so a backfill the process never finished is marked at the next
  start. A restart with nothing to backfill writes nothing (tested).
- Retention: `RETENTION_SECONDS` (30 days) and `RETENTION_BYTES` (1 GiB)
  per account, Q2's default, applied at each logged commit. The oldest
  entries go first; the newest stays even when it alone is over the limit.
  `change_log_state.low_water` records the oldest entry kept, and
  `AUTOINCREMENT` keeps numbers growing after every entry is dropped.
  `LogState::must_snapshot(applied)` says whether a replica at `applied`
  can catch up from the log.
- Broadcast tags: `Notice::after_change` already existed in the wire types
  (Phase 1), so the protocol and `PROTOCOL_VERSION` do not change. Each
  account's `ChangeClock` holds the newest committed `seq`; the hub tags
  every notice it relays (broadcasts and link states) with it, `None` before
  the first change. The hub reads the clock when it relays an event, which
  is after the worker emitted it, so the tag is never older than the newest
  change committed before the event and never newer than what is in the log.
  Clients ignore it until 5.4.
- Logging: counts and sizes only (why a snapshot is required, how many
  entries retention dropped).
- Tests: `archive::capture::tests` (the extension is compiled in; every
  table is replicated or local; sends, a receipt, an edit and its edit id,
  a reaction, a star, a draft, a download and deletions in four turns give
  four entries whose changesets, applied to an encrypted replica under
  another key, make every replicated table equal while the download's
  `media_files` row stays on the server, and the replica does not open with
  the server's key; an empty turn and an inner batch ship nothing; writes
  outside a turn ship with the next; the epoch changes with a column and
  requires a snapshot, not with a local index; `clear` writes a marker;
  backfills mark only when they wrote, and an interrupted one is marked at
  the next start; retention by age and by bytes, the low-water mark and
  numbering after a restart; no log without capture; `enable`'s registry),
  `backend::worker::turns::tests` (120 queued messages in one turn are one
  entry, nothing ships before the turn ends; the startup backfills twice
  over the same archive change the log only the first time) and
  `remote::server::tests::broadcasts_carry_the_change_they_follow`.
- Benchmarks, release build of the `server` feature, the same machine,
  capture off and on run alternately twice (`ZAPFAST_BENCH_CAPTURE=1`):

  | Bench | Capture off | Capture on |
  | --- | --- | --- |
  | `history_write_bench` first sync (38,840 messages) | 9.7 s, 10.3 s; 187.9 MiB written; archive 84.5 MiB | 13.3 s, 12.8 s; 331.1 MiB written; archive 154.7 MiB (log 67.9 MiB in 51 entries) |
  | same, replay | 8.1 s, 9.8 s; 0.5 MiB | 12.3 s, 11.9 s; 0.5 MiB, nothing logged |
  | same, 5,000 deletions | 1.2 s, 1.4 s; 1.2 MiB | 1.2 s, 1.6 s; 1.6 MiB (0.3 MiB logged) |
  | `catch_up_bench` (15,000 messages) | 8.9 s, 7.8 s | 9.5 s, 8.5 s; 14.0 MiB logged in 19 to 21 entries, 0.96 KiB a message |

  A first sync costs about 30% more time and writes 76% more, nearly all of
  it the log itself (80% of the archive's size; the fixtures' thumbnails
  are random bytes, so a real one compresses better on the wire). A replay
  that changes nothing still costs about 35%: the session keeps a
  pre-image of every row an upsert touches and compares it at the commit.
  A catch-up costs about 8%.
- Deviations: the schema has an `at` column beside `seq`, `epoch` and
  `changeset`, for retention by age, and a `change_log_state` table for the
  epoch, `snapshot_from`, `low_water` and `derived_pending`. The startup
  work is three batches rather than one (before the backfills, the
  backfills uncaptured, then `start_bot`), so a backfill that rewrites the
  whole archive neither holds a session of the archive's size in memory nor
  one transaction of that size. A marker is written for any data `prepare`
  changed, since those writes happen before capture can start. The hub's
  tag is read at relay time rather than stamped at emission, which needs no
  change to the worker's event channel.
- Open points for later steps: a long command awaiting the network now
  holds the archive's write transaction for its turn on a server (readers
  are not blocked in WAL mode; 5.3's snapshot reads on its own connection).
  A deletion that drops cached files in a turn whose final commit then
  fails leaves the rows and loses the files, as an inner batch already
  could. Events emitted in a turn may be tagged with the change before the
  one that holds their rows, when the hub relays them before the turn
  commits; 5.4 should treat a notice as "apply at least this", and may
  want to wait for the next change when it needs the rows.
- Needs the maintainer: whether 30 days and 1 GiB stand as the release
  defaults (Q2), and whether the server should log a snapshot marker for
  `prune_receipts`' deletions at open rather than moving that pruning into
  a turn. Windows and macOS builds with `session` (libclang there) are
  still untried, as in spike 0.4.

### 5.3 Snapshot

- A consistent copy made with `sqlcipher_export` into a staging file under a
  transport key, inside one read transaction with the `seq` it reflects,
  streamed as a blob, resumable by offset.
- The client writes it to a staging file under its own key, verifies it, and
  replaces the replica atomically, as the plaintext migration does today.

### 5.4 Apply on the client

- `remote::replica`: opens the client's SQLCipher archive with a keyring key
  of its own, applies changesets in order inside one transaction each, and
  stores the last change number in the same transaction.
- A gap, a failed apply, or a schema mismatch triggers a new snapshot. The
  old replica stays readable until the new one is verified.
- Broadcasts wait for their change number before reaching the window.

### 5.5 Queries move to the client

- Split the worker's read-only command handlers (load chat, pins, media,
  search, starred, shared, call log, statuses, storage stats) into a module
  that depends on the archive but not on whatsapp-rust, used by both the
  local worker and the replica.
- `RemoteLink` routes class Query to it. The server keeps answering queries
  only for the snapshot bootstrap window, then that path is removed.
- `FetchOlder` stays an Action: the archive is paged locally first, the server
  asks the phone only when the replica is exhausted.

### 5.6 Offline mode

- When the server is unreachable a remote account opens from its replica.
  `Backend::remote` reports "read-only"; the composer, reactions, edits,
  deletions, group management and calls are disabled under one banner
  (ADR-009). Class Action commands are refused locally with one toast kind,
  never queued.
- Media already in the cache plays; missing media says it needs the server.
- On reconnect: catch up, then enable.

### 5.7 Storage and cleanup

- Storage stats count the replica and the client's media cache.
- Forgetting a server or account deletes its replica, cache and keyring
  entries, in the order account removal uses today.

## Tests

- Replica equality: after the `write_batching` and `catch_up_bench` fixtures,
  server archive and replica are equal table by table.
- Kill the client mid-apply and mid-snapshot; it recovers without a corrupt
  or half-applied replica.
- A client away past retention takes a snapshot; one inside retention does
  not.
- Schema bump on the server forces a snapshot.
- Offline layout tests in the demo: banner, disabled composer, search works.
- Bandwidth measurement for a first sync and a one-week catch-up (NFR-5).

## Exit criteria

- Success criterion 3 of the requirements: unplug the network, open and
  search every chat.
- Queries no longer cross the wire in steady state.
- The replica is unreadable without the client's keyring key.
