---
title: The zapfast-server program
description: Commands, environment variables, files, ports and limits of the ZapFast server.
nav_order: 7
---

`zapfast-server` is the server of [remote mode](/remote-mode/).
[Remote server](/remote-server/) shows how to set one up; this page lists what
the program takes, keeps and allows.

It has no command that reads, exports or sends messages, and none that shows
an account as online.

## Commands

| Command | What it does |
| --- | --- |
| `zapfast-server run` | Starts the server with every account in the data folder, and listens for desktops. Stop it with `SIGTERM` or `SIGINT` (Ctrl+C); it takes up to 25 seconds. |
| `zapfast-server pair --address <host[:port]>` | Prints a pairing secret for one new desktop. It works once, for ten minutes. |
| `zapfast-server devices` | Lists the paired desktops: number, name, when each was paired and last seen (UTC), and whether it is active or revoked. |
| `zapfast-server devices revoke <id>` | Revokes a desktop. A running server closes its connection within a few seconds. |
| `zapfast-server status` | Prints the version, the protocol, the certificate's fingerprint, and how many accounts, desktops and unused pairing secrets there are. It does not say whether the server is running or connected to WhatsApp. |

Anything else, `--help` and `--version` included, prints the version and the
usage.

`pair`, `devices` and `status` work while the server runs, and must run as the
same user: a file written by another one, root included, cannot be read by the
server afterwards. The server need not run for them, but a desktop can only pair
once it does. A command that fails says why and ends with exit code 1.

| Option | For | What it does |
| --- | --- | --- |
| `--data-dir <folder>` | every command | The data folder. It wins over `ZAPFAST_DATA_DIR`. There is no default: without either the command stops. |
| `--listen <host:port>` | `run` | Where to listen, `0.0.0.0:47130` if not given, which is every IPv4 address of the computer. `[::]:47130` is every IPv6 address and, as Linux is usually set up, every IPv4 one too. (`status` accepts it too, and only prints it.) |
| `--address <host[:port]>` | `pair` | Where desktops reach the server: a name or an address, without `https://`. The port is 47130 if not given. |

An option's value can also follow an equals sign, as in `--data-dir=/data`.

## Environment variables

| Variable | What it does |
| --- | --- |
| `ZAPFAST_DATA_DIR` | The data folder, when `--data-dir` is not given. `/data` in the container, `/var/lib/zapfast` in the systemd unit. The unit's value does not reach commands you run yourself, so they need `--data-dir`. |
| `ZAPFAST_KEY_FILE` | The file with the archives' keys, for `run`. Its folder must exist and be writable by the server, since the server replaces the file when it adds an account. Without the variable the server starts but no account does. `/run/zapfast/archive-keys` in the container, `/var/lib/zapfast-keys/archive-keys` in the unit. |
| `ALL_PROXY`, `HTTPS_PROXY`, `NO_PROXY` | A proxy for the server's own connections to WhatsApp (`http://`, `socks5://` or `socks5h://`, with an optional `user:password@`), and the hosts to reach without it. A call's sound and pictures do not go through it. The proxy in a desktop's Settings is not used by the server. |
| `RUST_LOG` | Changes what is logged. Leave it unset unless you are looking for a fault. |

There is no configuration file.

## Ports

| Port | Direction | What for |
| --- | --- | --- |
| 47130, TCP | desktops to the server | Everything: messages, files, the copies of the archive, and calls where UDP does not get through. TLS 1.3 with the server's own certificate. |
| 47130, UDP | desktops to the server | The sound and pictures of calls (QUIC). It answers only while a call waits for its desktop. |
| 443, TCP | server to WhatsApp | The link to WhatsApp, and its files. |
| UDP, various ports | server to WhatsApp | Calls. |

Desktops use the same port number for UDP as for TCP. If a router forwards
another outside port, forward that one for both, and name it in `--address`.

If the server cannot take the UDP port it says so in the log and goes on
without it.

## Files

In the data folder:

| Path | What it is |
| --- | --- |
| `state/accounts/<id>/archive.db` | The account's messages, encrypted. It also holds a log of recent changes for the desktops: at most 30 days and at most 1 GB. |
| `state/accounts/<id>/session.db` | The link to WhatsApp, not encrypted. Whoever has it is that linked device. |
| `state/accounts/<id>/stickers/` | Saved stickers |
| `state/server/identity.pem` | The server's certificate and its private key, made on the first start. Without it every desktop must pair again. |
| `state/server/devices.json` | The paired desktops and unused pairing secrets. Of keys and secrets it holds only digests. |
| `state/server/devices.lock`, `running.lock` | Locks. Only one server may run on a data folder. |
| `cache/accounts/<id>/` | Downloaded photos, files, profile pictures and stickers, not encrypted |
| `cache/server/` | Files on their way from desktops to WhatsApp, and copies of an archive on their way to a desktop. Emptied at every start. |

SQLite keeps files ending in `-wal` and `-shm` beside its databases while the
server runs. `config/` stays empty.

The key file is outside the data folder. It has one line for each account's
archive. A missing or wrong key stops the account; the server never starts an
empty archive in place of one it cannot open. If a restored archive's folder
has another path, the server finds the key that opens it.

The folders inside the data folder are open to the server's user only
(`0700`), and so are `identity.pem`, `devices.json`, `archive.db` and the key
file (`0600`). The server refuses the first two and the key file if others can
read them.

Allow, for each account, for the archive, its log, the downloaded files and,
while a desktop gets its first copy, the archive once more.

## Limits

| What | Limit |
| --- | --- |
| Accounts on a server | 32 |
| Connections of one desktop | 8 |
| A file sent from a desktop | 2 GiB |
| Files waiting to be sent, all desktops together | 4 GiB, each for an hour at most |
| Unused pairing secrets | 32; the oldest goes first |
| Wrong pairing secrets or keys from one address | 5 in a minute, then that address is held back. IPv6 addresses count by their /64 network. |
| A desktop that does not answer | Counts as gone after 30 seconds |
| A copy of an archive made for a desktop | Deleted after ten minutes unused |

## The container image

`Dockerfile.server` builds it, on Debian 12, for the processor it is built on.
The server runs as user 10001 (`zapfast`), with `/data` as its data folder and
its keys in `/run/zapfast`, and starts `zapfast-server run --listen
0.0.0.0:47130`. The example, `contrib/server/compose.yaml`, runs it on a
read-only system without privileges, and keeps both folders in volumes of their
own.

`/run/zapfast` must be a folder, not a single mounted file or a Compose
`secrets:` entry: the server replaces the key file by renaming a new one over
it. To keep the keys in a folder of the host, mount one that user 10001 owns.

Where Docker passes connections through a proxy of its own (IPv6 on some
setups, rootless Docker), all callers have one address to the server, and a
stranger's wrong attempts hold everybody back for a minute at a time.
`network_mode: host` in place of `ports` ends that.

To build the program with Cargo rather than Docker, use exactly these features;
a build with the desktop's features looks for a desktop's keyring:

```sh
cargo build --release --locked --no-default-features --features server --bin zapfast-server
```
