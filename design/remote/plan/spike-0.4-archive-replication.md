# Spike 0.4: archive replication

Question (ADR-007, Phase 0 step 0.4): can committed batches of the SQLCipher
archive be captured as SQLite session changesets and applied, in order, to a
second archive opened with a different key?

## Verdict

Yes. Use the session extension. The trigger-fed fallback is not needed and
was not prototyped.

On Linux, with rusqlite 0.43 (`session` beside
`bundled-sqlcipher-vendored-openssl`, SQLCipher 4.20.0 on SQLite 3.54.1), a
realistic synthetic workload captured as 54 changesets and applied to a
replica under another key left all 28 tables equal row for row (72,745 rows).
Capture and apply together took under a second for 76,513 row changes.

Five conditions come with the verdict. Phase 5 must meet them:

1. **Capture inside the transaction.** Take the changeset just before the
   outermost `RELEASE` and write it to a `change_log` table in the same
   `archive.db`. A separate log file cannot commit atomically with the archive
   in WAL mode, so a crash between the two would lose a change for good.
2. **Every write goes through an outer batch on the server.** Today only
   history chunks and runtime event turns are batched (see "Writes outside a
   batch"). The server's worker should wrap each turn of its loop in one batch.
3. **Gate apply on the schema.** A replica with fewer columns than a changeset
   skips that table without any error. The client must refuse a changeset
   whose schema epoch differs from its own and take a snapshot instead.
4. **Open the replica without `Archive::prepare`'s writes.** The migrations,
   `adopt_local_marks` and `prune_receipts` write data. Run on a replica, they
   would make it diverge from the server.
5. **Move machine-local paths out of replicated rows** (5.1). Use a
   non-replicated side table, as recommended below.

## Build and platforms

- Lockfile change: enabling `session` makes `libsqlite3-sys` 0.40 depend on
  `bindgen` 0.73.2 from crates.io, so the tree now has two bindgen versions
  (0.72.1 stays for `pipewire-sys`/`libspa-sys`). There are no new sources and
  no git dependencies. The spike also added `flate2` as a dev-dependency, only
  to measure compression; it is not needed.
- Linux x86_64: built and run, with libclang 18 from the image.
- Windows and macOS: **not tried.** Reading
  `libsqlite3-sys-0.40.0/build.rs`, the bundled-SQLCipher path is the same
  `build_bundled::main` on every target. `session` only adds
  `-DSQLITE_ENABLE_SESSION` and `-DSQLITE_ENABLE_PREUPDATE_HOOK` to the `cc`
  build of the SQLCipher amalgamation (build.rs:318-323) and the same defines
  to bindgen (build.rs:655-658). Nothing in it depends on the codec or the
  crypto backend (vendored OpenSSL on all three). The one real difference is
  that `session` implies `buildtime_bindgen` (Cargo.toml `session =
  ["preupdate_hook", "buildtime_bindgen"]`). **libclang becomes a build
  requirement on Windows and macOS.** Today only Linux needs it, for PipeWire.
  GitHub's runners ship LLVM, but the `windows-arm64` cross check
  (`--target aarch64-pc-windows-msvc`) and contributors' Windows machines need
  checking. That is a Phase 1 CI task.
- The client needs `session` too: `sqlite3changeset_apply` is part of the same
  extension. Both the `remote` and `server` builds need it. The `local` build
  does not, so the feature can be gated (`rusqlite/session` enabled only by
  `remote` and `server`) to keep upstream's build unchanged.

## Method

The test lived in a throwaway worktree (not committed), as
`src/backend/worker/replication_spike.rs`. It reused the project's own code
paths and fixtures:

- The server is `Archive::open_encrypted_for_test(server/archive.db, [7; 32])`
  and the replica `Archive::open_encrypted_for_test(client/archive.db, [9; 32])`.
  Both go through `encryption::open` and `Archive::prepare`. A check confirms
  the replica does not open with the server's key. All data is synthetic.
- One `rusqlite::session::Session` is attached to all tables on the worker's
  connection, with a table filter that leaves out `change_log`. Each workload
  step runs inside `archive.begin_batch()` / `end_batch()`. Just before
  `end_batch` the test calls `changeset_strm`, inserts the bytes into
  `change_log` in the same transaction, and replaces the session with a fresh
  one. This is the proposed production shape.
- Workload, in order:
  1. 20 history chunks from `write_batching::synthetic_history(400, 20_000,
     20)`, through `Worker::apply_history`.
  2. The same history replayed.
  3. 4,000 live messages from `catch_up_bench::backlog_message`, in batches of
     200 through `Worker::runtime_events`.
  4. 200 edits (`set_edited_content`, `record_edit_id`).
  5. 300 reactions.
  6. 99 group receipts plus status changes.
  7. Stars, pins, drafts, a label, favorites, a LID mapping.
  8. 20 polls with votes, 30 phone stickers with paths and favourites, 40
     statuses with media paths, views and a prune, and 100 media paths.
  9. 80 "delete for me" events through `runtime_events`.
  10. `delete_chat`.
  11. A history chunk in which `archive::tests::reject_message` makes one inner
      savepoint roll back.
  12. 20 autocommit reactions with no outer batch, captured by the same
      long-lived session.
- Apply: each changeset goes through `Connection::apply_strm` in its own
  transaction on the replica. The conflict handler records every conflict;
  it answers NOTFOUND with OMIT, DATA and CONFLICT with REPLACE, and anything
  else with ABORT.
- Compare: for every table in `sqlite_master`, `SELECT * ORDER BY` every
  column on both sides, value for value. The test also compares the chat list
  through `Archive::chats()` and checks the rowid order of `messages`.
- A second test (plain rusqlite on two SQLCipher files with different keys)
  covered FTS5, WITHOUT ROWID, a table with no primary key, AUTOINCREMENT,
  trigger cascades, diverged rows, rollback inside a savepoint, and schema
  drift in both directions.
- Timings come from a `test` profile build. Dependencies, the SQLCipher C code
  included, are built at `opt-level = 2` by `[profile.dev.package."*"]`; only
  the zapfast crate's glue is unoptimised. The machine was a 4-core Xeon at
  2.3 GHz with a tempdir on local disk. One run is shown; a repeat agreed
  within 2%.

## Measurements

End state: 23,849 messages and 72,745 rows in 28 tables.

| Measure | Value |
| --- | --- |
| Batches captured | 54 (34 non-empty) |
| Row changes | 76,513 |
| Changeset bytes, total | 38.48 MiB |
| Column values carried (text/blob length, 8 per number) | 37.08 MiB (changeset overhead 3.8%) |
| Archive plaintext growth over the run (`page_count * page_size`) | 86.81 MiB |
| Changesets deflated (zlib default, per changeset) | 12.81 MiB (33%; the fixtures' thumbnails and keys are random bytes) |
| History chunk (about 3,460 changes) | about 1.8 MB changeset, 14 ms capture |
| History replay (same data again) | 0 changes, empty changesets, 8 ms capture each |
| Live messages (4,000 in 5 `runtime_events` turns) | 3.87 MB, about 0.97 KB a message |
| 300 reactions / 200 edits / 80 deletions | 44 KB / 58 KB / 212 KB |
| Capture, all batches | 467 ms |
| Apply, all batches | 344 ms; slowest batch 36 ms (a history chunk) |
| `change_log` rows committed with their batches | 34 of 34 |

Notes:

- A changeset carries whole rows for inserts and deletes, and the primary key
  plus changed columns for updates. That is why a reaction or a receipt is a
  few hundred bytes, while a deleted message carries its full old row: raw
  protobuf, thumbnail and content. Deletions could be sent as patchsets,
  which carry only the key, but `apply` then cannot detect a diverged row.
  Keep changesets.
- Upserts that change nothing produce no change at all, so replays and
  repeated history cost nothing on the wire.
- Writes rolled back by an inner savepoint (`Batch` dropped without commit)
  do not appear in the changeset. In the rolled-back step, the 28 of 29
  messages that committed were captured and the rejected one was not; a scratch test showed the same for a
  `ROLLBACK TO`.

Snapshot (same end state):

| Measure | Value |
| --- | --- |
| `VACUUM INTO` | 612 ms, 84.4 MiB file |
| Output encryption | Encrypted with the source's key (page 1 is not plaintext); opens with the server key |
| `PRAGMA rekey` of that file to a transport key | 996 ms |
| `ATTACH ... KEY` plus `sqlcipher_export` straight to another key | 590 ms |
| Rows after either method | Equal to the server, rowid order of `messages` kept |

Recommendation: use `sqlcipher_export` into a staging file attached under the
target key. It is one step instead of two, and it is what
`encryption::open` already does for the plaintext migration (encryption.rs:309-322).
It does not copy `user_version` and `application_id`; copy them by hand as that
code does. Run it inside a read transaction, so the snapshot and its change
number agree: read `MAX(seq)` from `change_log` in the same transaction. Use a
second connection, so the worker keeps writing (WAL allows it). The spike ran
the export on the writer's connection with no transaction open; the second
connection was not tested.

## Table and primary key inventory

Every archive table has an explicit primary key, so the session extension
covers all of them. No archive table is WITHOUT ROWID, and the archive has no
FTS or other virtual tables (search is `LIKE` over `search_key(...)`;
archive.rs:501). References are to the original tree.

| Table | Primary key | Defined at |
| --- | --- | --- |
| chats | id | src/archive.rs:128 |
| messages | (chat, id), rowid table | src/archive.rs:139 |
| motion_clips | (chat, parent, sender) | src/archive.rs:155 |
| contacts | id | src/archive.rs:169 |
| statuses | id | src/archive.rs:177 |
| meta | key | src/archive.rs:190 |
| chat_removals | chat | src/archive.rs:194 |
| message_removals | (chat, id) | src/archive.rs:200 |
| pending_message_removals | (chat, id) | src/archive.rs:206 |
| lids | lid | src/archive.rs:213 |
| stickers | hash | src/archive.rs:217 |
| group_receipts | (chat, id, recipient) | src/archive.rs:224 |
| edit_ids | (chat, edit) | src/archive.rs:242 |
| communities | id | src/archive.rs:253 |
| community_subgroups | (community_id, subgroup_id) | src/archive.rs:259 |
| drafts | chat | src/archive/drafts.rs:10 |
| favorites | chat | src/archive/favorites.rs:20 |
| favorite_changes | seq INTEGER PRIMARY KEY AUTOINCREMENT | src/archive/favorites.rs:25 |
| local_labels | id | src/archive/labels.rs:14 |
| local_chat_labels | (chat, label) | src/archive/labels.rs:20 |
| message_pins | (chat, id) | src/archive/pins.rs:15 |
| polls | (chat, id) | src/archive/polls.rs:7 |
| poll_history | (chat, id) | src/archive/polls.rs:11 |
| poll_votes | (chat, poll, voter) | src/archive/polls.rs:14 |
| stars | (chat, id) | src/archive/stars.rs:25 |
| removed_recent_stickers | hash | src/archive/stickers.rs:18 |
| favorite_stickers | hash | src/archive/stickers.rs:22 |
| sqlite_sequence | none (SQLite's own) | created by AUTOINCREMENT |

Findings from the edge-case test:

- **Tables without a primary key** are ignored silently. That is only
  `sqlite_sequence` today. The replica keeps its own copy correct, because
  inserting an explicit `seq` into an AUTOINCREMENT table advances it. A
  future table without a primary key would not replicate and nothing would
  report it. Add a test that fails on any archive table without one.
- **WITHOUT ROWID** tables capture and apply normally.
- **FTS5 and other virtual tables**: the virtual table itself is not
  recorded, but its shadow tables (`*_content`, `*_data`, `*_docsize`, and
  `*_idx`, which is WITHOUT ROWID) are. Applying them gave a working index
  that passed `integrity-check`. If the archive ever gains FTS, leave the
  shadow tables out with the session's table filter and rebuild the index on
  the client. Do not rely on shipping index internals.
- **Triggers fire on apply.** The archive's cascades (`delete_motion_clips`,
  `delete_group_receipts`, `delete_edit_ids`, `delete_poll_history`,
  `delete_polls`) run on the replica. The changeset also carries the rows the
  server's triggers deleted, so they arrive as NOTFOUND. The workload saw
  1,034 for `group_receipts`, 40 for `edit_ids`, 20 for `polls` and 20 for
  `poll_votes`, and no other conflict. Policy: NOTFOUND on a DELETE is OMIT.
  Any DATA, CONFLICT, CONSTRAINT or FOREIGN_KEY means the replica has
  diverged: ABORT (the apply rolls back on its own) and take a snapshot.
  With REPLACE, the edge-case test showed that a diverged row is overwritten
  with the server's values, but a healthy replica never needs that.
- **rowid is not replicated.** `messages` is a rowid table with a composite
  key, so the replica assigns its own rowids in the session's hash order:
  only 27 of 23,849 messages kept their rowid position. Archive queries use
  `rowid` as the last tie-break, for example the chat list's last message
  (archive.rs:425-426), `UNREAD_MENTIONING` (archive.rs:302-307), and the
  unread boundary (archive.rs:1301). In this workload no row was ordered
  differently, and the chat list matched, because ties on (chat, timestamp,
  history_order) were rare (11 groups). Live messages have no
  `history_order`, though, so two arriving in the same second can show in a
  different order on a replica than on the server. Phase 5.1 should add an
  explicit arrival sequence column to `messages`, filled from a counter on
  insert, and use it in place of `rowid`. rowid must never cross the wire as
  a cursor. Snapshots keep rowid order with both methods tested.

## Columns with machine-local paths

All of them are absolute paths written by the server's downloads, and most
are nested inside JSON:

| Where | What | Written by |
| --- | --- | --- |
| `messages.content` `$.media.path` | Every attachment kind (`Media.path`, model.rs:2016) | `put_media_path_at` (archive.rs:1479), via `set_media_path` (1466) |
| `messages.content` `$.motion.path`, `$.audio.path` | Motion photo clip, audio sticker sound (`Motion.path`, model.rs:2038) | `put_motion_path` (archive.rs:1536) |
| `messages.content` `$.card.image.path`, `$.card.carousel[*].image.path` | Interactive card images | `put_media_path_at` with a card index |
| `statuses.content` `$.media.path` | Status picture or video | `set_status_media_path` (archive.rs:3509) |
| `stickers.path` | Phone recent sticker file | `set_sticker_path` (archive.rs:2413) |
| `meta` keys `download_folder_owner:*`, `chat_folder:*` | Folder names under the user's download folder (relative, but per machine) | download_folders.rs:112-116 |

Avatars are not in the archive (`AccountDirs::avatar_file`, paths.rs:280).
The paths can also point outside the cache, into the chosen download folder
(`Worker::download_dir`, worker.rs:3859).

**Recommendation: a non-replicated side table, not paths relative to the
media root.**

- Whether a file exists is per-machine state, not shared state. The server
  and each client download different subsets (Q1: on demand). A relative path
  would claim that a client has a file it never fetched.
- With paths relative to a root, every download on the server would rewrite
  the whole `content` JSON of a message and send it to every client. A
  download is the most frequent write after messages themselves.
- Paths into the download folder are not under any media root.

Shape: a `media_files (chat, id, slot, path, PRIMARY KEY (chat, id, slot))`
table, where `slot` names the main attachment, the motion or audio file, or a
card index. Add a `sticker_files (hash, path)` table (or a `slot` in the same
table), and move the download-folder `meta` keys into the same local store.
Leave them out with the session's table filter; on the client they live in
the replica file, untouched by `apply`. `content` keeps everything except
`path`. This is the archive migration of step 5.1 and applies to local mode
too. The readers that use `json_extract`
(`$.media.path`, `$.motion.path`, `$.audio.path`; archive.rs:1554,
2903-2936, and the media album and storage queries) join
the side table instead. `Content::keep_local_paths` and `fill_local_paths`
become side-table reads.

## Writes outside a batch

Batches are opened in only two places: `Worker::apply_history`
(worker.rs:7126, via `in_one_commit`) and `Worker::runtime_events`
(worker.rs:1606). Everything else commits statement by statement, or as its
own `Batch` (archive.rs:84) that becomes a transaction because no outer batch
is open:

- Every `Command` handled in the main loop (`handle_command`,
  worker.rs:1543, defined at 8090): sends, edits, reactions, deletions, read
  state, pins, stars, drafts, labels, favorites, group management, download
  results, and the rest.
- Call runtime events and call frames (worker.rs:1552 and after).
- The tick (worker.rs:1569 onward): `pump_read_sync`, `pump_favorite_chats`,
  `pump_poll_votes`, `pump_poll_history`, `pump_group_info`,
  `pump_favorite_stickers`, `prune_waiting_receipts`, and the rest.
- Startup backfills before the loop (worker.rs:1466-1475: `backfill`,
  `backfill_interactive`, `backfill_extended_polls`, `backfill_media_albums`,
  and the others) and the recovery markers written at open (worker.rs:1300-1345).
- `Archive::prepare` (archive.rs:702-728): schema creation, `ALTER TABLE`
  migrations (`MIGRATIONS`, archive.rs:310), `favorites::adopt_local_marks`
  (favorites.rs:45) and `prune_receipts` (receipts.rs:288).
- `Archive::clear` (archive.rs:3643) at unlinking: one multi-statement
  `execute_batch`.

None of these is lost by the session extension: a session belongs to the
connection, not to a transaction, and the autocommit step in the workload was
captured. What is lost is atomicity with the log. Writes made between two
captures share one changeset, and if the process dies after their commit but
before the capture, they never reach `change_log`. Fix: in the server build,
wrap each turn of the worker's `select!` loop (worker.rs:1496), and the
startup work, in `begin_batch`/`end_batch`, with capture and the log insert
inside `end_batch`. `runtime_events` and `apply_history` then nest as
savepoints, as they already do. One wrapper covers every path, and upstream
files only need a hook in `end_batch`. Long awaits inside a turn already hold
the write transaction today (`runtime_events`), so this adds no new kind of
lock.

Some data changes need a snapshot, not a changeset: `prepare`'s schema work,
a derived-content backfill (it rewrites every message's `content`, so the
changeset is about the size of the archive), and `clear`. Mark the log
"snapshot required" for these, instead of shipping them.

## Schema migrations

The archive does not use `PRAGMA user_version`; it is 0. The schema is
`CREATE ... IF NOT EXISTS` plus additive `ALTER TABLE ADD COLUMN` steps checked
by `PRAGMA table_info` (archive.rs:310-375, 713-724). Derived-content
versions live in `meta` (`derived`, `interactive_text`). So ADR-007's "a
change in `user_version` forces a new snapshot" has nothing to observe today.

What the extension does with drift (edge-case test):

- If the server has more columns than the replica, `apply` **skips that
  table's changes and returns success**. SQLite reports it only through
  `sqlite3_log`. This would lose data silently.
- If the replica has more columns than the changeset, the changes apply, and
  the trailing columns take their defaults.
- An `ALTER TABLE ADD COLUMN` while a session is attached does not break
  capture.

Proposal: a schema epoch, the SHA-256 of the sorted `sql` of every table,
index and trigger in `sqlite_master` except `change_log` and the side
tables. The server records it with every `change_log` entry and in the
snapshot header. The client compares it with its own replica's before each
apply; on any difference it stops and takes a snapshot. The epoch is computed
from the schema itself, so no developer has to remember to bump a number. It
also catches index and trigger changes, which matter because triggers fire on
apply. Optionally write the epoch's first 4 bytes to `user_version`, so a
snapshot file names its own schema.

## Proposed ADR-007 wording

> ## ADR-007: Full replica by shipping archive changesets
>
> Status: Accepted (spike 0.4)
>
> Decision:
>
> - The server's `archive.db` is the single source of truth. Only the server's
>   worker writes it.
> - In the server build, each turn of the worker's loop, and its startup work,
>   runs in one outer archive batch. A SQLite session (rusqlite `session`,
>   enabled only by the `remote` and `server` features) is attached to every
>   table except `change_log` and the client-local tables. Just before the
>   outermost batch commits, its changeset is inserted into `change_log (seq,
>   epoch, changeset)` in the same `archive.db` and transaction, and the session
>   is restarted. A separate log file is not used: it could not commit
>   atomically with a WAL archive.
> - A client holds the same schema in its own SQLCipher file, keyed from its
>   own keyring, opened without `Archive::prepare`'s migrations or data fixups.
>   It applies changesets in order, each in one transaction that also stores
>   its `seq`. NOTFOUND on a delete (rows the replica's own triggers already
>   removed) is omitted. Any other conflict, a gap in `seq`, or a schema epoch
>   unlike its own aborts the apply and triggers a snapshot.
> - The schema epoch is a hash of the archive's `sqlite_master` (tables,
>   indexes, triggers). Schema changes, derived-content backfills and `clear`
>   mark the log "snapshot required" instead of shipping their changes.
> - A new client, or one that fell behind the retained log, takes a snapshot:
>   `sqlcipher_export` into a staging file under a transport key, inside one
>   read transaction with the `seq` it reflects, streamed as a blob. The client
>   re-keys it to its own key, verifies it, and replaces the replica atomically.
> - Columns that hold machine-local paths move to client-local tables that are
>   never replicated (`media_files`, `sticker_files`, download-folder names).
>   Replicated `content` carries no path.
> - `messages` gains an explicit arrival order column. rowid is never a
>   replicated value or a wire cursor.
> - Broadcast events are tagged with the change number they follow. The client
>   applies the changeset first and delivers the events after.
> - Queries (ADR-003) run against the replica with the worker's existing read
>   code, moved into a module that compiles without whatsapp-rust.
> - The replica is read-only for everything but replication and its local
>   tables. Raw protobufs, poll secrets and sticker actions are replicated; the
>   replica is as sensitive as the server archive and is encrypted the same way.
> - Every archive table must have a primary key; a test enforces it.
>
> Fallback (not needed): a trigger-fed change table with the same numbering.

## Open risks

- Windows and macOS builds with `session` were not tried, nor was the
  `windows-arm64` cross check. libclang is a new build requirement there.
- Sizes are from synthetic data. The fixtures' thumbnails and keys are random
  bytes, so the compression figure is pessimistic for text and about right
  for JPEG thumbnails. A real first sync should be measured for NFR-5.
- Session memory: a session holds the pre-image of every row a turn touches
  until capture. A large history chunk captured at about 1.8 MB here; a
  first sync with large chunks could need tens of MB for a moment. Not
  measured beyond this workload.
- Deleted rows travel in full (old values), raw protobufs included. A mass
  deletion or `delete_chat` is as large as the data deleted. A snapshot
  threshold (for example, a change larger than a fraction of the archive)
  bounds it.
- Triggers on the replica make apply depend on the replica's triggers
  matching the server's. The schema epoch covers that, but only if triggers
  are in it.
- Apply ordering inside one changeset follows the session's table order, not
  statement order. It was correct for every case here (the cascades,
  savepoints, upserts). A future schema with foreign keys needs
  `SQLITE_CHANGESETAPPLY_FKNOACTION` or deferred keys; rusqlite 0.43 exposes
  only `sqlite3changeset_apply` (v1), without flags.
- `apply` can skip a table without reporting an error. The epoch gate is the
  only protection; route `sqlite3_log` to a counter in debug builds so a skip
  fails a test.
- The rowid tie-break difference is real but was not visible in this workload.
  It needs the arrival column before replicas show chats.
