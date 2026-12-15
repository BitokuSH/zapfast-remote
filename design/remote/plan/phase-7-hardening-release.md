# Phase 7: Hardening and release

Goal: make the remote mode safe to run on the open internet, documented, and
packaged.

## Steps

### 7.1 Security review

- Threat model written down: a stranger on the network, a stolen pairing
  secret, a stolen laptop, a copied server disk, a malicious client build, a
  malicious server.
- Review of the handshake, rate limits, frame size limits, blob path
  handling (no client-supplied path ever reaches the filesystem), upload
  caps, and memory bounds per connection.
- Fuzz the handshake and codec for a fixed time in CI.
- Run `/security-review` on the whole remote diff and fix what it finds.

### 7.2 Robustness

- Soak: a week of server uptime with clients joining, sleeping and leaving;
  no growth in memory, file handles or change-log size beyond retention.
- Chaos: server restarts, network flaps, clock changes on the client.
- Backup and restore of the server data directory, documented and tried.
- Server upgrade path: stop, replace, start; clients reconnect and resync;
  a protocol bump gives the clear update message (NFR-3).

### 7.3 Packaging

- `zapfast-server`: a container image and a static Linux binary (x86_64 and
  aarch64) from the release workflow, with a systemd unit example.
- Desktop: decide with the maintainer which variant the release ships (both
  local and remote is proposed) and whether the fork publishes under another
  name and update channel, so it never updates itself to upstream builds.
- Dependency source check and review-evidence check still pass.

### 7.4 Documentation

- A "Remote server" guide in `docs/`: what it is, the trust model in plain
  words (NFR-2), install with Docker, pairing a desktop, revoking a device,
  backups, updates, the WhatsApp risk (see the requirements' risks), and what
  works offline.
- Reference pages for the server's commands, files, ports and environment
  variables.
- `AGENTS.md` architecture notes for the hub, the wire, the replica and the
  call split, in the style of the existing ones.
- Known limitations listed honestly.

### 7.5 Release

- Follow the release steps of `AGENTS.md` as they apply to the fork.
- Release notes with synthetic demo content only.

## Exit criteria

- All six success criteria of the requirements are demonstrated on a real
  server.
- The security review has no open finding of high severity.
- A person who has only the docs can set up a server and pair two desktops.
