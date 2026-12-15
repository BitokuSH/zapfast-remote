# Phase 5: Replica and offline reading

Goal: every client holds a full encrypted copy of each account's archive,
answers queries from it, and stays readable without the server (ADR-007,
ADR-009, FR-D1 to D3).

The capture method comes from spike 0.4; the steps assume the session
extension and note where the fallback differs.

## Steps

### 5.1 Local paths out of replicated rows

- Change the archive so no replicated column holds a machine-local absolute
  path (relative to the media root, or a client-local side table, as the
  spike chose). This is an archive migration and applies to local mode too,
  so it gets its own tests with fixtures of the old layout.

### 5.2 Change capture on the server

- Attach a session to each `Archive::begin_batch` commit; on commit, store
  the changeset with the next change number in a per-account log (a separate
  SQLite file, encrypted the same way).
- Retention and compaction (Q2). Schema `user_version` is stored with each
  entry.
- The hub tags each broadcast with the change number it follows.
- (Fallback: triggers write row images into a change table inside the same
  transaction.)

### 5.3 Snapshot

- A consistent copy (`VACUUM INTO`, re-keyed for transport) streamed as a
  blob with its change number, resumable by offset.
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
