# Plan

Eight phases. Each ends in something that runs and can be checked, and none
starts before the one before it is approved.

| Phase | Result | Depends on |
| --- | --- | --- |
| [0. Foundations and spikes](phase-0-foundations.md) | Fork rules, feature flags, three proofs that de-risk the rest | none |
| [1. Wire protocol](phase-1-wire-protocol.md) | Every command and event classified; client and server talk in a test | 0 |
| [2. Server](phase-2-server.md) | `zapfast-server` hosts accounts, pairs devices, serves many clients | 1 |
| [3. Remote client](phase-3-remote-client.md) | Paste a secret, see and use the account (online only, no local copy yet) | 2 |
| [4. Presence and multi-client](phase-4-presence-multi-client.md) | Presence, read state, typing and notifications correct across clients | 3 |
| [5. Replica and offline](phase-5-replica-offline.md) | Full local copy, queries served locally, read-only offline | 3 |
| [6. Calls](phase-6-calls.md) | Voice and video calls on remote accounts | 3, spike from 0 |
| [7. Hardening and release](phase-7-hardening-release.md) | Security review, packaging, docs, first release | 4, 5, 6 |

Phases 4, 5 and 6 are independent of each other and can be reordered.
Phase 3 is deliberately a thin client first: it gives a working product early
and Phase 5 then moves reads to the local copy.

## How we work through it

1. **Open the phase.** Re-read its file, check it against what the earlier
   phases taught us, and update it. Questions for the maintainer are asked
   here, before code.
2. **Slice.** A phase is a list of steps. Each step is one commit that
   compiles and passes the checks for every feature combination.
3. **Build with tests.** Each step brings its tests. Protocol work is tested
   with a real server and client in one process over loopback and mock
   WhatsApp accounts; no real account is needed for CI.
4. **Check.** The full checks from `AGENTS.md`, run for the feature
   combinations of ADR-011.
5. **Demo and approve.** The phase's exit criteria are shown working. The
   maintainer approves, or the phase stays open.
6. **Record.** Decisions that changed go back into
   [architecture-decisions.md](../architecture-decisions.md); open questions
   answered are moved out of the table.

Rules that hold in every phase:

- Default features must keep building upstream's app unchanged.
- New code goes in new modules (`src/remote/`, `src/bin/`); edits to upstream
  files stay small.
- The privacy and logging rules of `AGENTS.md` apply to the server and the
  wire.
- No step adds automation: nothing sends, reads out or exports messages
  without a person at a window.
- Real-account testing is done by the maintainer on their own account; chat
  content is never read by an agent.

## Rough size

| Phase | Size |
| --- | --- |
| 0 | Small, but decides the rest |
| 1 | Medium (roughly 360 command and event variants to classify) |
| 2 | Medium |
| 3 | Large |
| 4 | Small |
| 5 | Large |
| 6 | Large |
| 7 | Medium |
