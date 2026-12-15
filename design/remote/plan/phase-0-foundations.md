# Phase 0: Foundations and spikes

Goal: change the fork's rules, lay out the features, and prove the three
riskiest assumptions before committing to them.

## Steps

### 0.1 Fork rules

- Add a "Fork: remote mode" section to `AGENTS.md` that states ADR-001 and
  ADR-015 and takes precedence over the "no hosted backend" and "no API"
  bullets it narrows. The automation ban is restated, not weakened.
- Note the fork's branch policy (this fork develops on its own branch and
  follows upstream `main`).

### 0.2 Feature skeleton (ADR-011)

- Add `gui`, `engine`, `local`, `remote`, `server` to `Cargo.toml`, with
  `default = ["gui", "local"]`. At this step they gate nothing new.
- Add an empty `src/remote/mod.rs` behind `any(feature = "remote", feature =
  "server")` and a stub `src/bin/zapfast-server.rs` with
  `required-features = ["server"]`.
- Extend CI (and `takt`) to build the four combinations.

### 0.3 Spike: headless worker

Question: what stops `backend::worker` from compiling without `gui`?

- Build with `--no-default-features --features server` and list every error
  by cause: egui types in `Event`/`Command`, audio and camera devices, the
  keyring, file dialogs, notifications, updates.
- Write the list into this file with a proposed fix for each (neutral type,
  `cfg`, or trait).
- Outcome: a go/no-go on "one crate with features" (ADR-011). If the list is
  unmanageable, the alternative is a `Host` trait the worker calls for
  everything device-shaped.

### 0.4 Spike: archive replication

Question: can committed batches of a SQLCipher archive be captured and applied
elsewhere (ADR-007)?

- Enable rusqlite's `session` feature with the bundled SQLCipher build on all
  three platforms.
- In a test: open two encrypted archives with different keys, run the
  existing `write_batching` fixture on the first with a session attached to
  each batch, apply the changesets to the second, and compare every table.
- Check every table for a primary key; list columns that store local paths.
- Measure changeset size against the batch's row data and the time to apply.
- Outcome: session extension, or the trigger-fed change table fallback, with
  numbers.

### 0.5 Spike: call media path

Question: can call media run through one more hop without hurting (ADR-010)?

- Find where the worker hands frames to and takes frames from the library
  (`backend/worker/calls.rs`, `call_audio.rs`, the capture and decode
  threads) and describe the smallest interface that separates "engine side"
  from "device side".
- Prototype outside the app: Opus 20 ms frames over a TLS WebSocket between
  two machines, with a drop-oldest queue; measure added one-way delay and
  behaviour at 1%, 3% and 5% packet loss (`tc netem`). Repeat with QUIC
  datagrams.
- Outcome: the media channel for Phase 6 and an answer to Q7.

## Exit criteria

- `AGENTS.md` carries the fork section.
- All four feature combinations build in CI (the stub server prints its
  version and exits).
- The three spike write-ups are in this folder with a decision each, and the
  ADRs marked "Proposed" that depend on them are updated.
- Spike code that is not kept is deleted, not left in the tree.

## Outcome

| Step | Result |
| --- | --- |
| 0.1 | Done: "Fork: remote mode" section in `AGENTS.md` |
| 0.2 | Done: features `gui`, `engine`, `local`, `remote`, `server`; `src/remote/`; `zapfast-server` stub; CI checks `remote`, `server` and both |
| 0.3 | Go for one crate with features. [Write-up](spike-0.3-headless-worker.md) |
| 0.4 | Session changesets work with SQLCipher; no fallback needed. [Write-up](spike-0.4-archive-replication.md) |
| 0.5 | QUIC for call media, WebSocket fallback. [Write-up](spike-0.5-call-media.md) |

Exit criteria met, with one deferred: CI builds the `remote`, `server` and
`remote,server` combinations, but each still includes the default features.
The true `--no-default-features` builds (server without `gui`, client
without `engine`) arrive with Phase 2.1 and Phase 3, which make the features
gate code.

ADR-007, ADR-010 and ADR-011 were updated from these results. No spike code
remains in the tree. Not verified anywhere in Phase 0: Windows and macOS
builds, real networks, real accounts.
