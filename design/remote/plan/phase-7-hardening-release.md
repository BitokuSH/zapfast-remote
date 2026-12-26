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

#### Step 7.1 outcome

The threat model is [threat-model.md](../threat-model.md). The remote code was
read against it from the socket inwards, without relying on the earlier
steps' notes, and then fuzzed. Everything of high or medium severity is fixed
and has a regression test; "server" and "desktop" say which side was at risk.

| Severity | What | Status |
| --- | --- | --- |
| High, server | One upgrade request with a path that is no URI made the WebSocket library panic, before any code or key was asked for. The release build aborts on a panic, so any stranger could stop the server and every account on it. Found by the handshake fuzz test. | Fixed: both ends open the WebSocket themselves (`upgrade.rs`) |
| Medium, server | Before a device was admitted, an endless upgrade request was gathered in memory without a limit, and a first frame of any kind was decoded up to 1 MiB | Fixed: 4 KiB for each, 16 KiB in all (`server/doorway.rs`) |
| Medium, server | One address could hold all 64 handshake places, each for two handshake times and longer, and keep every desktop out | Fixed: 16 for one address, one time for the whole handshake |
| Medium, server | Failures were counted by single IPv6 address, of which every caller has at least 2^64 | Fixed: by /64, and IPv4 inside IPv6 by the IPv4 address |
| Medium, server | A paired client could ask for snapshot after snapshot, each a copy of the whole archive at once; a file finished after its connection, account or device was gone stayed on disk | Fixed: one at a time for a device and account, and such files are deleted |
| Medium, server | `SendGif` made the server download any address and send the answer to a chat: a stolen device key could read the server's own network and a provider's metadata service | Fixed: GIPHY over HTTPS only (`convert/gif.rs`) |
| Medium, desktop | A server could turn on the camera in a voice call by asking for it | Fixed: only in a call taken as a video call or after the camera button, and off at once with it |
| Medium, desktop | After hanging up, the microphone stayed open until the server said the call was over, and a muted microphone was still sent to the server | Fixed: closed on hanging up, and muted on the desktop |
| Medium, desktop | A snapshot's schema was only compared with what the same server announced: it could bring triggers, views and further tables, and rows that name this computer's files | Fixed: only the archive's tables and this build's triggers, nothing in the schema trusted, the local tables emptied (`archive/replica_schema.rs`) |
| Medium, desktop | A chat's notification sound could be a path of the server's choice, opened with the next message; on Windows a path to another machine tells it who is asking | Fixed: dropped, as other paths are |
| Low, desktop | A `Sec-WebSocket-Accept` that is too long, a changeset with a table name that is no text, and a refused picture whose size is not the one it says, stopped the app; a sound packet with a far-off number held the speaker's task up for seconds to minutes. The changeset was found by the fuzz test | Fixed |
| Low, server | No bound on a device's connections, the accounts, the reads of a change log, or WebSocket-level pings | Fixed: 8, 32, 32 for a connection, 64 for a connection |
| Low, server | Requests waiting for replies kept whole message texts, up to 1 MiB each and 1,024 an account | Fixed: a digest |
| Low, server | A crash could write a core file with the archives' keys; the example container ran with more than it needs | Fixed: not dumpable on Linux; read-only, no capabilities, no core files, log size bounded |
| Low, server | Each dropped or held-back connection wrote a log line; a device's name could disguise the terminal line it is listed in; a revoked device's uploads and snapshots stayed until they expired | Fixed |
| Low, both | A cancel that came after a download's last chunk had no answer, so the desktop lost one of its eight downloads until it reconnected | Fixed |
| Low, server | Behind a proxy that hides addresses, a stranger's wrong codes hold back everyone for a minute at a time | Open: a valid key would have to be looked at in spite of the limit, which step 2.4 rules out. Written in the compose file and the threat model |
| Low, server | A paired client can send requests faster than the worker takes them, type in any number of chats, and use up the uploads' 4 GiB for an hour | Open: a device may act as the person, and revoking it ends it. A limit would have to be measured against a real history sync first |
| Low, server | `session.db`, the media and the TLS key are readable on a copied disk | Open: the library's store has no encryption; disk encryption is the user's (ADR-013), said in the docs |
| Low, desktop | A server can fill the desktop's disk with a snapshot or a file as large as it likes, and mix up which call the window shows | Open: the sizes are honest ones for a large archive, and the server runs the calls |

Read and found sound: pinning, with the handshake's signature checked, TLS 1.3
only and no 0-RTT; codes and keys (entropy, digests, constant-time comparison,
expiry, one use under the store's lock); frame, chunk and nesting limits, with
no allocation from a claimed length and no decompression on the wire; upload
names and blob paths on the server, copies' names on the desktop; the checks
of account, device and connection on every request; revocation of connections,
calls and downloads; the key files' and folders' modes; keys in `ATTACH`; what
the logs and `Debug` show.

Fuzzing (`remote/fuzz.rs`): ordinary tests on the stable toolchain that change
valid input at random, with no new dependency. They run a fixed number of
rounds with the other tests, and for as long as `ZAPFAST_FUZZ_SECONDS` says; CI
gives them two minutes each, from another seed on every run, and a failure
names the seed and round that repeat it. Run here, release build:

| Target | Rounds in 11 minutes, seed 1 | With assertions, 10 minutes, seed 2 |
| --- | --- | --- |
| `fuzz_handshake`, upgrade and hello | 33.8 million | 16.7 million |
| `fuzz_handshake`, before TLS, on a socket | 9.3 million | 8.5 million |
| `fuzz_codec`, frames and both ends' conversions | 348 million, 3.9 million decoded | 142 million, 1.6 million decoded |
| `fuzz_media`, 60 packets a round | 817 thousand | 373 thousand |
| `fuzz_changesets`, 20 changes a round | 72.7 thousand, 7,727 changes applied | 59.2 thousand, 6,202 applied |
| `fuzz_ticket` | 1,374 million | 628 million |
| `fuzz_pairing_secret` | 705 million | 307 million |

These runs, on the fixed code, found nothing more. The two findings of the
runs before them are in the table above: the upgrade request after 6,112
rounds, the table name within the first minutes.

The remote, archive and call tests also ran once in the release build with
debug assertions and overflow checks on, for the first time: 766 passed. What
that brought up was one test that dropped a window's textures, which egui's
assertions refuse; nothing in the remote code.

Not covered: SQLite's own reading of damaged pages inside a snapshot that is
encrypted correctly (only its schema and rows are checked, and
`integrity_check` runs before it is used); the decoders of pictures, video and
sound from a hostile server, which are those that WhatsApp's contacts reach
already; the WhatsApp library; the container, which was not built or started
here; Windows and macOS, which were not run. The plan's `/security-review` was not
run as such; this review took its place.

For the maintainer: the panic in tokio-websockets 0.13 (`client_request.rs`,
"httparse sees the request as valid", and `decode_slice_unchecked` in
`server_response.rs`) is worth reporting upstream. The library's client is
still what connects to WhatsApp, where only WhatsApp's servers could use the
second. rusqlite 0.43 expects a table name to be text in its changeset filter
(`session.rs`, "illegal table name"), which is worth a report too.

### 7.2 Robustness

- Soak: a week of server uptime with clients joining, sleeping and leaving;
  no growth in memory, file handles or change-log size beyond retention.
- Chaos: server restarts, network flaps, clock changes on the client.
- Backup and restore of the server data directory, documented and tried.
- Server upgrade path: stop, replace, start; clients reconnect and resync;
  a protocol bump gives the clear update message (NFR-3).

#### Step 7.2 outcome

A server on a Raspberry Pi 5 with two desktops was tried while this step was
worked on, and what went wrong there came first. Everything below was tried
in process, over the real TLS listener, with workers replaced by fixtures. No
WhatsApp account, and nothing on that server, was touched.

What was wrong and is fixed, each with a test unless noted. The tests of the
bursts, the long lists, the slow frames, the sends, the restored numbers and
the version mismatch were also run without their fix, and fail there:

| Side | What | Fix |
| --- | --- | --- |
| Server | Ten seconds after linking, both desktops were "too slow" in the same second. A connection's queue held 256 frames, and one turn of a first history sync brings thousands of small events, one for each contact, before any connection's task has run | The queue is bounded by bytes, 32 MiB (`server/outgoing.rs`). A frame is encoded once for all desktops, and one that is behind gets only the newest of the whole lists |
| Both | An account whose chat list is over 1 MiB (80 groups of 700 people are two) could not be sent at all: the connection ended, again after each reconnect | A server's frames may have 16 MiB. A desktop's stay at 1 MiB |
| Both | A frame that takes longer than 30 seconds on a slow way counted as silence | A send counts from when any of it was last taken, and a desktop hears a server while part of a frame arrives |
| Desktop | A pasted picture over 1 MiB of pixels or a voice message over about four seconds ended the connection, and was lost | Both go as uploads (ADR-008); a request that does not fit is a refused send; what a lost connection cuts short is handed back |
| Both | After the server was restored from a backup, a desktop that was ahead kept rows the server no longer had and skipped new ones, without an error where the rows did not conflict | A copied archive goes on far ahead with a marker, and a desktop ahead of the log takes a snapshot |
| Desktop | One that stayed open while its server was restored could ask forever for changes the server never had (seen in the code; the test looks at the traffic, but does not reach that state without the fix) | What the last connection said of the newest change is forgotten |
| Server | An archive restored to another folder did not open: its key is filed under a digest of the path | The key that opens it is looked for in the key file and filed under the new name |
| Server | A second server on the same data started its accounts before it noticed that the port was taken | One server for a data folder (`running.lock`) |
| Desktop | One updated before its server stopped for good and had to be started again | It still says which side to update, and asks again every minute |
| Desktop | Documents downloaded by themselves; on a server account so did whatever the server held, whatever the setting said (the user's request) | Documents wait for a click; server accounts follow **Download files automatically** |

The tests are `client/tests/robust.rs`, `burst.rs`, `sending.rs` and
`copying.rs`, and beside the archive's, the server's and the key file's own.
`a_week_in_small` puts two desktops and a server through cut, stalled and slow
networks, killed desktops, clean restarts and kills in the middle of a turn,
in an order that depends only on `ZAPFAST_SOAK_SEED`, and then compares every
replicated table of both desktops with the archive's, row for row. It runs a
few seconds with the other tests, for `ZAPFAST_SOAK_SECONDS` when that is set,
and two minutes in CI with another seed each time.

Measured here (release build, x86_64, four cores; clients and server share
the one process):

| What | Result |
| --- | --- |
| 18,000 events in three turns to two desktops | all arrive once and in the same connection, in under 0.2 s |
| Desktops coming and going for 25 minutes, each leaving in the middle of an upload, typing and online | 91,000 times at the last reading; memory 57.5 MiB after 9,600 and 59.9 MiB at the end, 21 to 24 open files throughout; presence and typing let go every time |
| `a_week_in_small` for 41 minutes, seed 2 | 4,956 steps, 44,527 messages, 510 cuts, 253 stalls, 251 restarts, 259 kills, 464 desktops started or killed; replicas equal, no message lost or double; 110 MiB after a minute, 129 MiB after 39 (the comparison at the end reads both archives into memory and takes 1 GiB) |
| A client that reads nothing | given up at 32 MiB waiting; the others notice nothing |

The real `zapfast-server`, without an account, was also killed and started
again, stopped by a signal, refused a second time on the same data, and
started from an unpacked `tar` of its data in another folder, with the same
certificate and devices.

Decisions taken with the design's default: a restored server's desktops all
take a snapshot rather than being told of a lineage on the wire, which would
have needed a new protocol; the first start of a server from this step on
does the same once, since an older log cannot say whether its file is a copy;
voice uploads are announced by a field of `Welcome` that older desktops skip,
so `PROTOCOL_VERSION` stays 6.

Left open:

- A server put back by rolling back a disk or virtual machine snapshot is not
  told from one that never stopped, since its file is the same one. Desktops
  that connect while they are ahead of it are helped; one that comes back
  after the numbers passed its own is not. The docs say to restore by copying.
- A frame of megabytes holds up a call's sound on the same connection while
  it crosses a slow way. Only calls without UDP are concerned.
- A desktop whose disk is full downloads the snapshot again every minute at
  most until there is room.
- A paired client can still fill its shares, as step 7.1 says.

Not run: a day or a week without a pause; real accounts; a real disk that is
full (SQLite's page limit and folders in the way stood in for it); a power
cut (kills were simulated by dropping an open transaction); Docker, so
neither the backup commands in the guide nor the image; ARM; Windows and
macOS. A clock that jumps was only read for: the link counts with a clock
that does not jump, pairing codes and the log's 30 days use the server's own.

For the user to try:

1. Update the server first, then both desktops, and see them come back.
2. Send a screenshot, a photo and a voice message of a minute from each.
3. Leave the server and both desktops on for a day, one laptop sleeping in
   between, and compare `docker stats` (or `ps`) at the start and the end.
4. A call and a large upload while the phone is still syncing.
5. A backup and a restore as the guide describes, the old server stopped.

### 7.3 Packaging

- `zapfast-server`: a container image and a static Linux binary (x86_64 and
  aarch64) from the release workflow, with a systemd unit example.
- Desktop: decide with the maintainer which variant the release ships (both
  local and remote is proposed) and whether the fork publishes under another
  name and update channel, so it never updates itself to upstream builds.
- Dependency source check and review-evidence check still pass.

#### Step 7.3 outcome

One workflow of the fork's own, `remote-release.yml`, builds a release. It has
not run: it was linted, and its steps were run here one by one as far as the
table below says. Nothing was tagged, pushed to a registry or released.

What it makes, on a tag `remote-v<version>` or `remote-v<version>-<suffix>`:

| What | How |
| --- | --- |
| `zapfast-server`, x86_64 and aarch64, `.tar.gz` | One static file (musl), with the systemd unit and the licences. Built by `Dockerfile.server --target binary`, each on a runner of its own processor |
| `ghcr.io/<owner>/zapfast-server:<version>` | The image of `Dockerfile.server`, for both processors under one tag. No `latest`, since server and desktops run the same version |
| Desktop for Linux (both), Windows (both), macOS (universal) | One build with local and remote mode (`--features remote`), named `zapfast-remote-v<version>-<target>`. Unsigned |
| `checksums.txt` and a draft release | A person writes the notes and publishes it (step 7.5) |

Run by hand, the workflow keeps the files as artifacts and publishes nothing.

What was wrong and is fixed:

| What | Fix |
| --- | --- |
| The image could not be built since step 5.2: SQLite's session extension needs bindgen, and `Dockerfile.server` had no libclang. Nobody had built it | libclang added; the image is built and started by the workflow |
| A build with remote mode asked GitHub for upstream's releases and said "ZapFast ... is available", with a link to a build without remote mode. Only the missing `zapfast-portable.txt` kept it from installing one: a copy in the Windows installer's folder, in place of an upstream copy, or in a macOS bundle would have replaced itself | A build with the `remote` feature has no updater (`updates::ENABLED`): it does not ask, and Settings shows no switches for it. Both workflows that build a desktop check the file (`packaging/test-no-updater.sh`) |
| An upstream tag pushed to the fork would have started upstream's release: builds in its name, its signing steps, its package recipes. `docs.yml` would have published the site with upstream's domain, analytics and search submissions, from a push to `main` too | `release.yml`, `docs.yml`, `released-fixes.yml` and the publishing step of `packaging.yml` run in `crmne/zapfast` only |

The other channels (winget, Flathub) are submitted by hand, and no workflow
reaches them. The fork's tags start with `remote-`, so that upstream's, which
come along when the fork follows it, start nothing here. Its files have other
names than upstream's updater looks for.

Verified here:

| What | Result |
| --- | --- |
| Static binary, x86_64, by the Dockerfile | `static-pie linked`, 46 MB; starts on Alpine 3.20 and Debian 11; `packaging/test-server.sh` passes (version, start, pair, status, clean stop) |
| Static binary, aarch64 | Built from the same source with clang on x86_64, not by the Dockerfile, which needs an ARM computer or a slow emulation. `statically linked`, 38 MB; the same script passes under qemu |
| Image, x86_64 | Built, and started by `packaging/test-server-image.sh` (ordinary user, read-only, no capabilities) and by `compose.yaml`. The server in it needs glibc 2.34, measured from its symbols, and libstdc++ |
| Pushing both processors under one tag | To a registry on this computer |
| systemd unit | Installed as its comment says in a Debian 12 container with systemd 252, with the static binary: starts, pairs, stops, starts again. `systemd-analyze verify` says nothing, `security` 1.5 |
| Desktop with remote mode, Linux x86_64 | Built, `--version` answers; `test-no-updater.sh` passes, and refuses a build with default features |
| Naming of versions and refused tags | Run with seven refs |
| Clippy | Default, `remote`, all features, `gui,remote` |
| Server tests on musl, x86_64 | All 1,489 of the library in the server build pass, linked statically as the binary is |
| Tests of what changed in the app | Settings, updates and every demo screen with all features (643), settings and updates with default features (98) and with `gui,remote` (13), the update flags with the first two |
| Dependency sources, review evidence | Pass |

Decisions taken with the plan's default:

- musl for the static binary: glibc linked statically loses name resolution
  without its own shared files. The image stays on glibc, as the server that
  runs already does.
- One desktop build with both modes. Default features still build upstream's
  app, updater included, so a person who builds those from this repository
  gets upstream's updates.
- The key file has a folder of its own in the unit (`/var/lib/zapfast-keys`),
  as in the compose example.

Not run: the workflow itself; the ARM image and the Dockerfile on ARM; the
Windows and macOS builds of it (`windows-remote.yml` builds the same Windows
x86_64 desktop on every push); a real account under the systemd unit's
restrictions or with the static binary; its speed against the glibc one; the
full test suites of the desktop builds, since only the updater and its two
switches changed there.

Open, for the maintainer of the fork:

- **The fork's name.** The desktop still calls itself ZapFast, with upstream's
  bundle id, icon, folders and links. It takes the place of an upstream copy
  and shares its accounts. Another name means moving people's data once.
- **An update channel.** It needs a signing key that only the maintainer
  holds, and `updates::CONFIG` pointed at the fork. Until then updating is by
  hand, and nothing in the app says that there is a new release.
- **A version of the fork's own.** `--version` gives upstream's number, so two
  fork releases on the same one differ only in their file names.
- **Signing.** Windows and macOS warn about unsigned programs.
- **Packages.** No DEB, RPM, AppImage, Flatpak or Windows installer.
- **The image's visibility.** GitHub makes a new package private; the owner
  has to make it public once.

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

#### Step 7.4 outcome

What was written:

| Where | What |
| --- | --- |
| `docs/_guide/remote-server.md` | New: from nothing to a server with two desktops, by Docker or by the static program and systemd. Who can read the messages, the risk to the account, reaching the server from outside, pairing, revoking, backup, restore, update, offline, and what to do when a step fails |
| `docs/_reference/zapfast-server.md` | New: commands, options, environment variables, ports, files, limits and the container image. Read from the code; the commands, options, files and ports were also tried, the proxy variables and the limits were not |
| `docs/_reference/remote-mode.md` | How a server account behaves. The set-up moved to the guide; a list of known limitations is new |
| `AGENTS.md` | Notes on the wire, the hub, the replica and the split of a call |
| `README.md`, `how-it-links.md`, `settings-and-files.md` | Pointers |

The limitations were collected from the outcomes of all phases and compared
with the code: `remote::coverage`'s table for what a server account cannot do,
the comments and tests for the rest. Two things the docs said were wrong: the
download folder is not used for a server account, and a mismatch of versions is
asked about again.

The walk through the guide, on one computer (x86_64), with the server in a
container and two desktops, each a real window with a home, a keyring and a
network address of its own:

| Step | Result |
| --- | --- |
| Clone, `docker compose up --build -d` | Works. 20 minutes with two compiler processes, 6.6 GB of memory at the worst, 7.4 GB of build files; the guide says so now |
| `pair`, first start, **On my server**, **Pair** | The first desktop is paired and makes the account on the server |
| Second desktop | Paired, offered the server's account, opens it and gets its copy |
| Revoke | The window says so within two seconds. **Forget** and a new secret bring the computer back |
| Server stopped | Both desktops read-only, and back by themselves |
| Backup, all volumes deleted, restore | Same certificate, devices and account; the desktops reconnect and take a new copy |
| Image saved, loaded, started from `compose.yaml` alone | Works, on the same computer and without SSH in between |
| Static program and unit in a Debian 12 container with systemd | Built, starts, prints a pairing secret, lists devices, backs up |
| Docker's backup restored under systemd, and systemd's under Docker | Works both ways: the keys are found though the folders have other paths, and a desktop paired with the one connects to the other |

What the walk found, all fixed in the docs unless noted:

- `pair --address https://...` printed a secret with which no desktop could
  connect. **Fixed in the program**: an address with a slash is refused
  (`pairing.rs`).
- The old backup commands wrote into the source folder, from which the next
  `docker compose up --build` would have copied the keys into the build. They
  were also readable by every user of the computer.
- Cloning the repository gives its default branch, which has no remote mode.
- There was no command for a restore, nor any for systemd.
- `zapfast-server pair` run as root under systemd leaves a device list that the
  server cannot read. The guide warns and says how to mend it.
- A desktop that meets another certificate stops for good, also when a server
  was only empty for a moment before its backup was restored. It goes on once
  ZapFast is started again; the guide says so.
- `clippy` and the tests did not compile with `remote` and `server` but without
  `demo`, a combination CI checks, since step 5.6. **Fixed**: one gate in
  `client.rs`.
- Pairing again after a revocation or a change of address, without **Forget**
  first, lists the server twice.
- `cargo build --all-features` makes a `zapfast-server` that looks for a
  desktop's keyring. The reference names the features to use.

This computer cannot reach WhatsApp, so the walk ends at **Connecting to
WhatsApp…**: no QR code was shown or scanned, and no chat was seen. To get
through this computer's proxy the Dockerfile was built with its certificate
added; everything else ran as the guide has it. The desktop was not built for
the walk: it was the one of step 7.3, with the same protocol.

Checks: the site builds with Jekyll and all internal links and anchors
resolve; dependency sources and review evidence pass; `fmt`; clippy with default
features, `remote,server`, `gui,remote`, `server` and all features; the pairing
tests with `server` and `gui,remote`; all remote tests with `server` (269) and,
with the demo's server pages, with `remote,server` (438). The full test suites
did not run, since two small places in remote mode changed.

Not run: a real account; the port forwarding, DNS and VPN parts, which were
only written; the commands under Update, since there was no newer version; IPv6, which this computer does not have; the server on ARM; the
desktop's build on Windows and macOS by the guide.

Open, for the maintainer:

- The fork has no site of its own. The pages read well on GitHub, but links
  between them (`/remote-mode/`) work only on a built site.
- The words of remote mode are not in the translation template, so they are
  English in every language.
- Pairing with a server that is listed already could replace its entry rather
  than add one.

Of the exit criteria, the security review has no open finding of high severity
(step 7.1). Setting up a server and pairing two desktops from the docs alone is
shown up to the QR code, by the author of the docs; somebody else should try
it, with a phone. The success criteria on a real server are the user's to show.

### 7.5 Release

- Follow the release steps of `AGENTS.md` as they apply to the fork.
- Release notes with synthetic demo content only.

## Exit criteria

- All six success criteria of the requirements are demonstrated on a real
  server.
- The security review has no open finding of high severity.
- A person who has only the docs can set up a server and pair two desktops.
