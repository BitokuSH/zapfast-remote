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

#### Step 5.3 outcome

Done in `src/archive/feed.rs` (server builds), `src/remote/server/hub/replication.rs`,
`src/remote/server/snapshots.rs` and `src/remote/wire/replica.rs`. What 5.2 kept in
`capture.rs` and both sides need (`REPLICATED`, `LOCAL`, `LogState`, `schema_epoch`)
moved to `src/archive/replicated.rs`, built for `server` and `remote`.

- Protocol: pull, not push. `RequestBody::Replica` carries
  `ReplicaRequest::Changes { after, offset }`, `Snapshot` and
  `Release { snapshot }`; `BlobRequest::Snapshot { snapshot, offset }` streams
  a snapshot's file like any blob; `ReplyBody::Changes(ChangeBatch)` and
  `ReplyBody::SnapshotReady` answer; `Frame::Changed { account, last }` goes
  to every connection on the replication channel whenever an account's
  change clock moves on (the clock now calls a listener that wakes the hub),
  so a client pulls even when no notice follows a change. Every addition is
  a new variant, but an older peer would refuse them, so `PROTOCOL_VERSION`
  is 2 (ADR-012: bumped on any incompatible wire change; client and server
  ship together).
- Changes: `Feed` reads the log on a connection of its own (one per account,
  kept by the hub between requests, `busy_timeout` 5 s), in one short read
  transaction per request, `CHANGES_BUDGET` (512 KiB) of changeset bytes per
  reply, so a reply stays under `MAX_FRAME`. A change larger than what is
  left is cut (`substr` in SQL, never read whole) and the client asks again
  from the byte it reached. A marker ends a reply as a piece without bytes;
  a missing number, or `LogState::must_snapshot`, sets `must_snapshot`.
- Snapshot: `feed::snapshot` attaches a working file under a random 32-byte
  transport key, then in one read transaction reads the newest `seq` (from
  `sqlite_sequence`, so it is right after retention) and the schema epoch
  and runs `sqlcipher_export` (ATTACH cannot run inside a transaction, so it
  comes first). In the working copy the change log tables are dropped and
  the other local tables emptied, then `VACUUM INTO` writes the staging
  file without their pages, so no server path or old changeset reaches a
  client; the working copy is deleted. The transport key is made on the
  blocking thread, handed back with the result, put in the reply as a
  `Secret` (hidden from `Debug`) and dropped; it is never logged or written.
- Snapshot files live in the server's `cache/server/snapshots/` (0700, 0600
  files), at most `MAX_SNAPSHOTS` (8), one per device and account (a newer
  request replaces the device's older one). Only the device that asked may
  fetch it. They are deleted on `Release`, ten minutes unused
  (`SNAPSHOT_EXPIRY`, at the hub's sweep), with their account, on failure,
  and every file there at startup.
- Read path, measured (`the_worker_writes_on_while_a_snapshot_is_made`, 5,000
  messages with 1 KiB raw each, a writer committing 5 messages a turn in a
  loop): a 7.5 MiB snapshot held its read transaction 160 ms of 386 ms; the
  writer committed 170 turns meanwhile, the slowest 8 ms, never refused;
  the WAL reached 5.3 MiB. The copy reflects exactly the changes up to its
  number, whatever the writer committed meanwhile (asserted).
- Logging: snapshot sizes, timings and the `seq` it reflects; account,
  connection and snapshot numbers; never a key, path or row.
- Tests: `archive::feed::tests` (order, budget cuts and resuming by offset,
  an offset past the change refused; a replica before the first marker,
  inside and past retention; a schema change's marker ends the reply and a
  replica at the marker follows the new epoch; a snapshot holds every
  replicated table, no log tables, empty local tables, the same versions,
  and opens with neither the archive key nor as plain SQLite; a snapshot
  stopped after its export, strip or vacuum leaves no file; the writer goes
  on during a snapshot), `remote::server::snapshots::tests`,
  `remote::server::tests::each_new_change_is_announced_to_every_connection`,
  wire round trips and `Debug` redaction of the transport key.
- Deviations: the export copies the change log into the working copy before
  it is dropped, which costs a write of the log's size per snapshot; ATTACH
  of a filtered schema is not offered by `sqlcipher_export`, and exporting
  table by table would lose the single-call consistency. The snapshot is
  not compressed (encrypted pages do not compress).

### 5.4 Apply on the client

- `remote::replica`: opens the client's SQLCipher archive with a keyring key
  of its own, applies changesets in order inside one transaction each, and
  stores the last change number in the same transaction.
- A gap, a failed apply, or a schema mismatch triggers a new snapshot. The
  old replica stays readable until the new one is verified.
- Broadcasts wait for their change number before reaching the window.

#### Step 5.4 outcome

Done in `src/archive/replica.rs` (the file), `src/remote/replica.rs` (path,
key, thread) and `src/remote/client/replication.rs` (the protocol on the
connection), with small hooks in `src/remote/client.rs`.

- File and key: `state/accounts/<id>/replica.db`, in the remote account's own
  folder, which has no `archive.db`. Its key is random and kept in the OS
  keyring under the archive keys' service as `replica-<sha256 of the
  account folder's canonical path>`, never `archive-…`, so it cannot be
  mixed with a local account's key (tests use a mock keyring). The key is
  read once, by the replica's thread. A missing key or an unreadable file
  deletes the replica and takes a snapshot (the server holds everything);
  a locked or missing keyring leaves the account without a replica for the
  session, deleting nothing. `ServerLinks::with_replica_keys` turns
  replicas on; `Remotes::load` does so outside tests.
- Install: the download goes to `replica.db.download` (0600) beside the
  replica; the thread opens it with the transport key, checks
  `integrity_check`, the announced epoch and that it has no change log,
  exports it with `sqlcipher_export` into `replica.db.installing` under the
  replica's key, writes `replica_state` (`applied`, `epoch`), carries this
  computer's own file records (`media_files` and the like) over for rows
  the snapshot still has, opens the new file again and checks integrity,
  epoch and `applied`, fsyncs it, then checkpoints and closes the old
  replica, removes its `-wal`/`-shm` and renames, as the plaintext
  migration does. Until the rename the old replica is untouched and readable;
  staging files are removed on failure and at the thread's start.
- Apply: each change in its own transaction with `applied` in the same
  transaction, through `apply_strm` filtered to `REPLICATED`. A delete of a
  row the replica's own triggers already removed is omitted; any other
  conflict aborts (the change is not applied). Out of order, another epoch,
  a conflict or a database error each fail with nothing changed. The
  replica is opened without `Archive::prepare`, so no migration or fixup
  makes it differ from the server.
- On the connection: each attached account with a replica has a follower
  and a `zapfast-replica` thread. It pulls once a connection is up, when
  `Changed` or a notice names a newer change, and again while a reply
  leaves it behind; pieces of a large change are joined in memory (up to
  `MAX_CHANGE`, 256 MiB, beyond which a snapshot is cheaper) and resumed by
  offset after a reconnect. A gap, a marker, `must_snapshot`, a failed
  apply or install, no replica, or an expired snapshot (`UnknownBlob`) take
  a snapshot; a download resumes from the byte it reached while the server
  keeps the file (the transport key stays in memory only). Failures back
  off from 1 s to 60 s. A server without a log for the account answers
  `Unsupported` and is not asked again on that connection.
- Broadcasts wait for their change: a notice tagged with a change the
  replica has not applied is held, with every notice after it so the order
  stays, until the replica reaches the tag ("at least": the tag may be the
  change before its own turn's). `Timing::replica_hold` (3 s) bounds the
  wait; then the notices go anyway, and if nothing arrived or applied in
  that time and nothing is in flight, the replica takes a snapshot. While
  there is nothing to wait for (no replica yet, a snapshot under way, no
  key, no log on the server, or the link is down) notices pass at once,
  since queries still go to the server until 5.5. Queries were not moved.
- Logging: counts, sizes, change numbers and remote account numbers only.
- Tests: `archive::replica::tests` (follows the log table by table and
  persists; out of order, another epoch and a conflict change nothing; a
  stop before the commit leaves the old state; an install stopped after
  its checks, after its export or after its verification leaves the old
  replica readable and no staging file, as does a wrong epoch; it opens
  with neither the server's key nor the transport key nor as plain SQLite;
  a schema change forces a snapshot; local file records are carried over
  only for rows the snapshot has), `backend::worker::replica_sync`
  (the server's worker files half of `write_batching`'s first sync, 30
  chats and 900 messages; the desktop takes a snapshot, then follows the
  rest, a replay, 200 deletions, a 600-message `catch_up_bench` backlog and
  read state, equal table by table after each; a second desktop's snapshot
  is equal too), `remote::client::replication::tests` (notices wait in
  order and pass once applied; a stuck replica lets them go and takes a
  snapshot; gaps, markers, `must_snapshot`, an oversized change, a failed
  apply and no replica take a snapshot; a change in pieces and a download
  resume after a reconnect; a broken download is cancelled; no log holds
  nothing back), `remote::client::tests::replica` over the real TLS link
  (events arrive only after their change is in the replica; a desktop
  away inside retention catches up without a snapshot and one away past it
  gets a new file; a schema change gives a new snapshot; a desktop without
  a replica hears events at once) and `remote::replica::tests` (one key per
  account, a lost key deletes the replica).
- Bandwidth (NFR-5), `replica_bandwidth_bench` (ignored), release build,
  `write_batching`'s first sync of 2,000 chats and 40,000 messages, then
  `catch_up_bench`'s 15,000 messages in 60 chats as a week away, 60 chats
  read:

  | What | Bytes on the wire |
  | --- | --- |
  | First sync, a snapshot (archive with its log: 162.4 MiB) | 81.5 MiB, made and installed in 5.2 s |
  | A week's catch-up, 21 changes in 28 replies | 14.0 MiB (0.96 KiB a message), applied in 1.1 s |
  | The same desktop by a new snapshot instead | 97.2 MiB |

  The fixtures' thumbnails are random bytes; real ones are smaller. The
  wire adds under 0.1% to the changesets.
- Deviations: pull with an announcement rather than pushed changesets, so
  the hub never queues a client's backlog and a slow desktop costs the
  server nothing. A stuck replica's notices are delivered after the hold
  rather than dropped. The download is resumed only within the server's
  ten minutes and this process: the transport key is never written down,
  so after a restart the client asks for a new snapshot.
- Open points for 5.5 and later: queries still go to the server; the
  replica is complete enough to answer them (5.5). An install needs the
  old replica to itself: while another connection has it open, switching
  it out of WAL fails, the install is refused and retried after the
  back-off (the end-to-end tests poll the file, and some of their runs
  take a few seconds longer, as this would make them), so 5.5's
  readers should go through the replica's thread or close for an install
  (5.5: they go through the thread). A replica is never
  deleted with its account yet (5.7 handles removal; forgetting an account
  removes its folder, and with it the file, but not the keyring entry).

### 5.5 Queries move to the client

- Split the worker's read-only command handlers (load chat, pins, media,
  search, starred, shared, call log, statuses, storage stats) into a module
  that depends on the archive but not on whatsapp-rust, used by both the
  local worker and the replica.
- `RemoteLink` routes class Query to it. The server keeps answering queries
  only for the snapshot bootstrap window, then that path is removed.
- `FetchOlder` stays an Action: the archive is paged locally first, the server
  asks the phone only when the replica is exhausted.

#### Step 5.5 outcome

Done in `src/backend/queries.rs` (the answers), `src/backend/queries/lens.rs`
(finishing rows from the archive alone), `src/remote/replica.rs` (answering
on the replica's thread) and `src/remote/client/replication.rs` with small
hooks in `src/remote/client.rs` (routing). The worker's edits are mechanical:
its handlers call the shared functions, and `src/backend/worker/lens.rs`
gives them the worker's own view of people and polls.

- The module: `backend::queries` reads the archive only and builds without
  whatsapp-rust (`gui,remote` compiles it). Each answer is a function of the
  archive and a `Lens`, which finishes a row (ids filed as their chats,
  names, a poll's state). The local worker passes itself, so its events,
  their order and their content are what they were; the replica passes an
  `ArchiveLens`, which reads our ids, the privacy ids' numbers and the
  contacts from the same archive tables the worker loads them from, once
  per query. `queries::answer` is the list of commands it answers.
- Queries the replica answers: `LoadChat`, `LoadUntil`, `LoadPins`,
  `LoadChatMedia`, `ListChatShared`, `SearchMessages`,
  `SearchChatMessages`, `LoadStarred`, `LoadCallLog`, `LoadStatuses`.
  `LoadStorageStats` was already Local. The rest of the old Query class
  needs the server and became Actions, with the reason in the
  classification table: `ForwardLimit` (the forwarding score is in the raw
  protobuf, which only the engine decodes), `WatchReceipts` (the server
  pushes receipts per connection), `RecentStickers` (the picker's files are
  on the server) and `ReplayState` (the server's runtime state). Opening a
  chat also asked WhatsApp for a group's details and a person's presence:
  that half of `LoadChat` is the new Action `ChatOpened`, which the worker
  runs after a newest page as before, and which a remote window sends when
  its replica answered the page. The wire changed, so the protocol is 3.
- Routing: a remote account sends a Query to its replica once the replica
  is installed (it may still be catching up; notices wait for their change
  as in 5.4), the server keeps a log for the account, and the replica holds
  the server's confirmation that the archive's privacy state is complete
  (`chat_privacy_ready_v1`, which the worker writes before it shows any
  chat). Before that, the bootstrap window, queries go to the server as
  before; there is no other path to remove, since an old server and a
  first link both need it. A query the replica cannot answer (its thread
  ended, the file was lost) goes to the server instead of failing. In
  steady state no query crosses the wire.
- Readers and installs: every read goes through the replica's thread, on
  its one connection, queued with applies and installs in order. A query
  sent during an install waits for it and is answered from the new file;
  the install never waits for a reader, since there is no other
  connection. A search that a newer search of the same kind replaces
  before its turn is skipped, as typing replaces it. The answers return on
  the same channel as the thread's other results, so a page never
  overtakes a change applied before it was asked. The replica's connection
  registers the archive's `search_key` SQL function, as the archive's own
  does, so searches fold text the same way; it writes nothing.
- Media: a replica's rows carry no paths. The client fills them from its
  own cache (`ClientMedia`), never from the server's files, and a file the
  server holds and the cache lacks is fetched as a server reply's would be
  (`Wiring::RowBlob`), within the automatic download rule.
- `FetchOlder` stays an Action. The window pages `LoadChat` from the
  replica until it reports the chat complete, then sends `FetchOlder`; the
  server asks the phone, files what comes, the change reaches the replica,
  and the window's next page reads it from there. User-visible behaviour is
  unchanged.
- Polls: the wire never carried voters by name, and a replica has no
  protobuf to tell whether a poll hides them, so its answers leave the list
  empty. A poll's recovery from the phone is the server's: a replica
  reports a poll without its complete history as needing a refresh, the
  window sends `RefreshPoll`, and the server's answer replaces the row.
  A poll filed before its option limit was stored reads it from the
  protobuf on the server and falls back to all options on the replica.
- Statuses: the server's worker prunes expired posts before answering; a
  replica cannot write, so it leaves them out of its answer, and the
  server's pruning reaches it as a change.
- Tests: `backend::worker::query_equivalence` (the server's worker files a
  first sync and a chat's stars, pins, polls and votes, a quote and a
  mention by privacy id, contacts, calls and statuses; a desktop takes a
  snapshot; 19 queries are answered by both sides and compared as the wire
  carries them, event by event; a replica resolves ids, names and votes
  from the archive), `remote::client::tests::queries` over the real TLS
  link (with a ready replica every query is answered and none reaches the
  server, and a chat's newest page sends `ChatOpened`; queries go to the
  server until the privacy state is confirmed; older history pages from
  the replica, then `FetchOlder` reaches the server and what it brings is
  read from the replica; queries sent before, during and after an install
  are all answered, from the replica, and the install finishes) and
  `remote::replica::tests` (a search replaced by a newer one is skipped).
- Deviations: the server still answers queries for a desktop without a
  usable replica (none kept, no key, a server without a log), not only in
  the bootstrap window: such a desktop would otherwise read nothing. The
  pins' and stars' tie-breaks noted in 5.1 are unchanged. Queries while
  the server is unreachable are 5.6's.

### 5.6 Offline mode

- When the server is unreachable a remote account opens from its replica.
  `Backend::remote` reports "read-only"; the composer, reactions, edits,
  deletions, group management and calls are disabled under one banner
  (ADR-009). Class Action commands are refused locally with one toast kind,
  never queued.
- Media already in the cache plays; missing media says it needs the server.
- On reconnect: catch up, then enable.

#### Step 5.6 outcome

Done in `src/remote/client/offline.rs` (what an offline link does with each
command, and the account's read-only flag), `src/app/read_only.rs` (the
window's gate), `src/backend/queries.rs` (`startup`, the account's opening
state from an archive alone) and hooks in `src/remote/client.rs`,
`src/remote/client/replication.rs` and `src/remote/replica.rs`. The edits to
upstream files are one-liners: `Backend` holds the remote handle and
answers `read_only()`, `App::apply` calls the gate, the banner and the
composer's note ask the fork's helpers.

- Opening offline: the replica's thread opens the file at start, whether
  or not the server answers. Once it is open, the link asks it for
  `ReplayState`, which the replica answers with `queries::startup`: who we
  are, contacts, the chat list (with labels, unread mentions and drafts),
  labels and communities, as the worker's `replay_state` builds them minus
  the server's runtime state (the WhatsApp link, link previews, sync and
  the blocklist), which the window shows as the server being unreachable.
  A test compares the two on the same archive. Every Query then goes to
  the replica as in 5.5, so chats, search, starred, media lists, the call
  log and statuses all work. A desktop that never made a replica shows
  nothing until the server is back.
- Read-only: `Backend::remote` starts read-only and stays so until the link
  has the server's state and the replica has caught up (below).
  `App::server_down` is true while the server is out of reach or the
  account is read-only; the window then shows one banner (the existing
  server banner, now saying the account is read-only, or "Catching up with
  your server…" once it answers) and the composer's note. What a person
  can still reach that would send (a menu's Star, Pin or Delete, a call
  button, the group's settings, a reaction) is refused in `App::apply`
  before the window changes anything, with `Words::ServerReadOnly`, the
  one toast kind (identical toasts are already merged). The link refuses
  the same way any Action a person started that gets past the window, and
  drops what the window asks by itself (marking read, presence, avatars,
  drafts) without a word; nothing is queued, and what was remembered per
  connection (`SetOnline`, `WatchReceipts`) is sent again on reconnect as
  before. Local commands keep working.
- Media: a download is answered from the client's cache when the copy is
  there; a click on one that is not answers "Your server is needed to get
  this file", which the bubble shows with its click to retry; an automatic
  download that misses says nothing, so a long chat makes no storm.
- Reconnect: the link marks the account read-only again before it asks the
  server for its state, and lets it send once the state arrived and the
  replica holds the newest change the server announced (a pull answered,
  nothing partial or held back, applied at least the server's last
  sequence). A replica that cannot catch up does not hold the account
  forever: after `Timing::catch_up` (ten seconds) it is let go with a log
  line. The server's state replay is applied only once, so the window does
  not get the replica's state and then the server's in an order that would
  flash. Losing the link sets it read-only again at once.
- Tests: `remote::client::tests::offline` over the real TLS link (with the
  server stopped and the desktop started again on its replica, the chat
  list arrives, every chat opens with all its messages, search finds each
  chat's rows and only them, in-chat search, starred, call log and statuses
  answer; a send, a reaction and a call each give the one message, the
  window's own requests say nothing, a cached file opens and a missing one
  needs the server; back online, the account sends only after the replica
  has what changed while it was away, and stays so),
  `remote::client::offline::tests` (the routing table),
  `remote::client::replication::tests` (caught up means the newest
  change), `backend::worker::query_equivalence` (the replica's opening
  state is the worker's), and the demo's `remote-offline` and
  `remote-offline-search` pages with layout tests in both themes, wide and
  narrow (banner, no composer, one refusal, search from the replica).
- Deviations: the refusal is checked in the window as well as the link,
  since most of what sends changes the window first (an optimistic star or
  pin), and a refusal at the link alone would leave it changed. The open
  conversation is not reloaded after a reconnect, as before Phase 5; what
  changed arrives as changes.

### 5.7 Storage and cleanup
- Storage stats count the replica and the client's media cache.
- Forgetting a server or account deletes its replica, cache and keyring
  entries, in the order account removal uses today.

#### Step 5.7 outcome

- Storage: `StorageStats::replica_bytes` counts the replica, its SQLite
  side files and any download or install under way
  (`remote::replica::footprint`); Settings shows it as its own row and in
  the total. Clearing empties the media cache only: the replica is not a
  cache of files the window can fetch again one by one.
- Cleanup, in account removal's order: `Backend::shutdown` stops the link's
  worker and now waits (up to five seconds) for the account's replica
  thread to close its file; the replica key's keyring name is read while
  the folder still exists (`ReplicaKeys::identity_of`, which does not
  create it); the state folder (replica, `-wal`, `-shm`, staging files) and
  the cache folder (media, avatars, stickers) are deleted; then the key,
  and only if the replica is gone. Forgetting a server does this for each
  of its accounts, also those this window had not opened, then deletes
  the server's credentials as before.
- Tests: `app::servers::tests::removing_a_server_account_or_its_server_leaves_nothing_behind`
  (files and mock keyring entries, for one account removed and then its
  server forgotten, an unopened account included) and
  `remote::client::tests::the_media_cache_is_measured_and_emptied_here`
  (the replica counted, and kept by clearing).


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

## Phase 5 outcome

Exit criteria:

- Success criterion 3 (unplug the network, open and search every chat):
  met in process, automated. `remote::client::tests::offline::with_the_server_unplugged_every_chat_opens_and_search_finds_its_rows`
  has a desktop make its replica from a real server over TLS on
  127.0.0.1, stops the server, starts the desktop again on its replica
  alone, and opens every chat with all its messages and finds each chat's
  rows by search; the demo's `remote-offline` pages show the same window.
  A desktop on a real network with its cable pulled was not run.
- Queries no longer cross the wire in steady state: since 5.5 every Query
  is answered by the replica once it is installed and the privacy state
  is confirmed, which `remote::client::tests::queries` checks by counting
  what reaches the server's worker (none). The server still answers a
  desktop without a usable replica (see 5.5's deviations).
- The replica is unreadable without the client's keyring key:
  `archive::replica_tests::a_replica_reads_only_with_its_own_key` (since
  5.4) opens it with neither the server's key nor the transport key nor as
  plain SQLite, and `remote::replica::tests` delete a replica whose key is
  lost rather than read it.

The Tests list above: replica equality after the `write_batching` and
`catch_up_bench` fixtures, an interrupted apply or install, retention and a
schema bump are 5.4's (`backend::worker::replica_sync`,
`archive::replica_tests`, `remote::client::tests::replica`); the offline
layout tests are 5.6's; the bandwidth measurement is 5.4's
`replica_bandwidth_bench`.

For the maintainer:

- Run the 5.1 migration on a copy of a real, long-used archive (Linux, and
  ideally Windows and macOS) and compare the album, recent stickers,
  saved-download folders and a chat's order before and after.
- Decide whether 30 days and 1 GiB stand as the change log's release
  defaults (Q2), and whether `prune_receipts`' deletions at open should log
  a snapshot marker rather than move into a turn (5.2).
- Build with `session` on Windows and macOS (libclang there); only Linux
  was built and run in this phase.
- Try offline reading with a real account: pull the network on a desktop
  that has caught up, restart it, read and search, then plug it back and
  check the banner goes from read-only to catching up to gone without the
  composer flashing on.
- Decide whether ten seconds (`Timing::catch_up`) is right for letting a
  replica that cannot catch up stop holding the account read-only.
