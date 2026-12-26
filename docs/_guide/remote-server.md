---
title: Remote server
description: Set up your own ZapFast server with Docker or systemd, pair your computers with it, and look after it.
nav_order: 5
---

A ZapFast server is a program you run on a computer of your own. It holds the
link to WhatsApp and your message archive, and all your ZapFast desktops share
it. You scan one QR code for the server; every further computer only pairs
with it. Messages keep arriving while your computers are off, and what you
read on one is read on all of them.

This page takes you from nothing to a server with two desktops, and shows how
to look after it. How a server account behaves in the window, and what it
cannot do yet, is in [Remote mode](/remote-mode/). Commands, files, ports and
variables are in [The zapfast-server program](/zapfast-server/).

There is no release with remote mode yet: no ready container image, server
program or desktop download. You build all of it from the source, as described
below. The downloads on this site have no remote mode.

## Before you start

### Who can read your messages

- **The server can read everything.** It is a linked WhatsApp device of its
  own, so WhatsApp's end-to-end encryption ends there. It holds your session,
  your archive and the archive's key. Whoever controls it can read your
  account and send as you: you, anyone with root on it, the hosting provider
  of a rented machine, and whoever breaks in. No setting changes that.
- **Every paired computer can use every account on the server**, and keeps an
  encrypted copy of the chats it shows. People who should not read each
  other's messages need a server each.
- **Nobody else.** Nothing goes through a service of the ZapFast project. The
  way between desktop and server is encrypted, and each desktop accepts only
  the certificate of the server it paired with.

Run the server on a machine you would trust with your unlocked phone, and
encrypt its disk: the server encrypts the message archive, but not the
WhatsApp session and downloaded files.

### The risk to your account

ZapFast is an unofficial client, and WhatsApp may restrict or ban accounts
that use one ([Account safety](/what-is-zapfast/#account-safety)). A server adds to
that: a linked device that is connected day and night from a hosting
provider's address may look unusual to WhatsApp. The server automates nothing
and never shows you as online by itself, but nobody can promise that this is
enough. A computer at home, on your ordinary internet connection, is the
safer choice. Do not use an account you cannot afford to lose.

### What you need

- A Linux computer that stays on, with an x86_64 or aarch64 processor: a home
  server, a Raspberry Pi with a 64-bit system, or a rented machine.
- Docker with the Compose plugin, to build the server and, if you like, to
  run it.
- For the build, about 7 GB of free memory and 10 GB of free disk. It takes
  about twenty minutes on a fast computer and can take hours on a small one. If
  yours is too small, build on another one with the same kind of processor and
  [copy the result](#build-on-another-computer). The finished server needs far
  less.
- An address at which your desktops reach the server. On your home network its
  local address will do.
- Your phone, once, to link the server to WhatsApp.

## Get the source

On the server, clone the repository you are reading this in. Name the branch
that holds this page: the repository's default branch may be plain ZapFast,
without remote mode.

```sh
git clone --branch <branch> <repository address> zapfast-remote
cd zapfast-remote
```

You are in the right place if `contrib/server/compose.yaml` exists.

## Set up the server

Choose one of the two ways. Docker is the simpler one to update.

### With Docker

Every `docker compose` command on this page runs in the folder
`contrib/server`, where the example's `compose.yaml` is:

```sh
cd contrib/server
docker compose up --build -d
docker compose logs
```

The log ends with `listening on port 47130`. The server starts again by itself
after a crash or a restart of the computer. Its data and the archives' keys are
in two Docker volumes, `zapfast_data` and `zapfast_keys`.

### With systemd, without Docker

The server also runs as one static program that needs nothing else on the
system. This writes it to `dist/zapfast-server`:

```sh
docker build -f Dockerfile.server --target binary --output dist .
```

Copy that file and `contrib/server/zapfast-server.service` to the server if
you built elsewhere. Then, in the folder with the source:

```sh
sudo install -m 755 dist/zapfast-server /usr/local/bin/
sudo useradd --system --home-dir /var/lib/zapfast --shell /usr/sbin/nologin zapfast
sudo install -m 644 contrib/server/zapfast-server.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now zapfast-server
sudo journalctl -u zapfast-server
```

The log ends with `listening on port 47130`. The data is in `/var/lib/zapfast`
and the archives' keys are in `/var/lib/zapfast-keys`.

### Build on another computer

The container image can be built on one computer and copied to another with the
same kind of processor. Where you build, in the folder with the source:

```sh
docker build -f Dockerfile.server -t zapfast-server .
docker save zapfast-server | ssh server.example.com docker load
```

On the server, copy `contrib/server/compose.yaml` into a folder of its own and
start it there without `--build`:

```sh
docker compose up -d
```

To update later, do both again. The static program can be built elsewhere too:
it is one file to copy.

## Make it reachable

Desktops connect to port **47130** of the server, over **TCP and UDP**. TCP
carries everything; UDP carries the sound and pictures of calls. Without UDP
calls still work, but suffer more from a poor network.

If the computer has a firewall, open the port for both. With `ufw`:

```sh
sudo ufw allow 47130
```

Docker opens the ports it publishes by itself, past `ufw`.

On your home network this is all: use the server's local address, such as
`192.168.1.20`, and give it a fixed one in your router.

### From outside your home

Either way below, the desktops keep the address you pair them with. Pick one
that works wherever they are used.

**Through a VPN** such as WireGuard. The server is then visible only to your
own devices, which is the safest. Pair with the server's address inside the
VPN.

**Through your router:**

1. In the router, forward port 47130 to the server's local address, once for
   TCP and once for UDP, with the same number on both sides.
2. Get a name for your public address, for example `zapfast.example.com`. If
   your provider changes your address from time to time, use a dynamic DNS
   service, which many routers have built in.
3. The name must point straight at your own address. Turn off any proxy or
   CDN option of your DNS provider.

If your provider gives you no public IPv4 address of your own (carrier-grade
NAT, DS-Lite), forwarding does nothing. Use a VPN, or a rented machine if you
accept [what that means](#before-you-start).

On a rented machine, open port 47130 for TCP and UDP in the provider's
firewall too.

**Nothing in front of the server may end the encryption.** A desktop accepts
only the server's own certificate, which it learned when it paired. A reverse
proxy (nginx, Caddy, Traefik) or a CDN that answers with its own certificate
is refused, as an attacker would be. You need no certificate of your own and
no web server. A proxy that passes TCP on untouched works, but then all
callers look like one to the server, and one stranger's wrong attempts hold
everybody back for a minute at a time.

To check from a desktop that the port can be reached:

```sh
nc -vz zapfast.example.com 47130
```

On Windows, in PowerShell:
`Test-NetConnection zapfast.example.com -Port 47130`.

## Build ZapFast for your computers

Each computer needs ZapFast with remote mode, built from the same version of
the source as the server. Install the toolchain and libraries that
[Getting started](/getting-started/#install) lists. On Windows and macOS the
build also needs libclang: LLVM on Windows, with `LIBCLANG_PATH` set to its
`bin` folder; Xcode's command line tools bring it on macOS. Then, in the
folder with the source:

```sh
cargo build --release --locked --features remote
```

The program is `target/release/zapfast` (`zapfast.exe` on Windows). On Linux,
`packaging/install-user.sh` installs it with an icon and an entry in your
application launcher. It takes the place of a ZapFast installed there before,
and uses the same accounts.

A computer on Linux needs a running keyring (GNOME Keyring, KWallet or
KeePassXC with the Secret Service turned on). ZapFast keeps its key for the
server there.

## Pair the first computer

1. On the server, make a pairing secret. `--address` is where your desktops
   reach the server, without `https://`.

   With Docker, in `contrib/server`:

   ```sh
   docker compose exec zapfast-server zapfast-server pair --address zapfast.example.com
   ```

   With systemd:

   ```sh
   sudo -u zapfast zapfast-server pair --address zapfast.example.com --data-dir /var/lib/zapfast
   ```

   It prints one line that starts with `zapfast-remote:1:`. It works once, for
   ten minutes. Treat it like a password until then, and carry it over a way
   you trust.
2. Start ZapFast on the desktop. If it has no account yet, it asks **Where
   should WhatsApp run?** Choose **On my server**. If it has one already, open
   **Settings > Servers** instead.
3. Paste the whole line, check the name of this computer, and choose **Pair**.
4. The first time, ZapFast now shows a QR code under **Link WhatsApp to** and
   your server's name. On your phone, open WhatsApp, then **Settings**,
   **Linked devices**, **Link a device**, and scan it. **Link with phone
   number** works too. If you paired from Settings, choose **Add account**
   under your picture, then your server, to get to the code.

Your chats arrive from the phone on the server, and from there on the desktop.
The first copy can take a few minutes.

You can start fresh only: an account that is already linked on a computer
itself stays there, and cannot be moved to the server. Link the number to the
server as described, then remove it from the computer.

## Pair more computers

Make a new pairing secret for each computer: every one works once. Then do
steps 2 and 3 there. The server is linked already, so its chats open without a
QR code. (If the server has several accounts, or one that was never linked,
ZapFast lists them for you to pick from.)

`devices` lists what is paired:

```sh
docker compose exec zapfast-server zapfast-server devices
```

```
ID     NAME                     PAIRED (UTC)      LAST SEEN (UTC)   STATE
1      laptop                   2026-12-20 09:12  2026-12-23 18:40  active
2      desk                     2026-12-20 09:31  2026-12-23 18:41  active
```

With systemd, put `sudo -u zapfast` in front of `zapfast-server` and
`--data-dir /var/lib/zapfast` after it, here and below. Never run it as root:
the files it writes would then belong to root, and the server could not read
them.

## Revoke a computer

If a laptop is lost or sold, revoke it by its number in the list:

```sh
docker compose exec zapfast-server zapfast-server devices revoke 1
```

Its connection ends within a few seconds and it cannot come back. Your other
computers notice nothing. Revoking does not wipe the laptop: its encrypted
copy of the chats and the files it downloaded stay on its disk. If someone may
have used it unlocked, also unlink the server on your phone, under **Linked
devices**, and link it again.

To pair a revoked computer again, choose **Forget** for the server under
**Settings > Servers** there, then pair with a new secret.

## Back up

A backup is two archives: the data, and the keys without which the messages in
it cannot be opened. Together they are your server, and whoever has both can
read everything and act as your account. Encrypt them and keep them apart.

Stop the server first: a copy of a running server's files can be broken. Keep
the backup out of the folder with the source, or the next build copies it into
the build.

With Docker, in `contrib/server`:

```sh
docker compose stop
mkdir -p ~/zapfast-backup
docker run --rm --volumes-from "$(docker compose ps -aq zapfast-server)" \
    -v ~/zapfast-backup:/backup debian:bookworm-slim \
    sh -c 'umask 077
           tar -C /data -czpf /backup/data.tar.gz . &&
           tar -C /run/zapfast -czpf /backup/keys.tar.gz .'
docker compose start
```

With systemd:

```sh
sudo systemctl stop zapfast-server
sudo sh -c 'umask 077; mkdir -p /root/zapfast-backup
            tar -C /var/lib/zapfast -czpf /root/zapfast-backup/data.tar.gz . &&
            tar -C /var/lib/zapfast-keys -czpf /root/zapfast-backup/keys.tar.gz .'
sudo systemctl start zapfast-server
```

The files belong to root and only root can read them.

`cache` in the data holds downloaded photos and other files, and can be large.
To leave it out, add `--exclude=./cache` after the first `tar`. The server then
downloads files from WhatsApp again when they are asked for, as far as
WhatsApp still has them.

## Restore

**Never run the old and the restored server at the same time.** To WhatsApp
both are the same linked device, and it closes one or both. Make sure the old
one is stopped for good first.

With Docker, set up the source as above, then in `contrib/server`:

```sh
docker compose up --build --no-start
docker run --rm --volumes-from "$(docker compose ps -aq zapfast-server)" \
    -v ~/zapfast-backup:/backup:ro debian:bookworm-slim \
    sh -c 'tar -C /data -xzpf /backup/data.tar.gz &&
           tar -C /run/zapfast -xzpf /backup/keys.tar.gz &&
           chown -R 10001 /data /run/zapfast'
docker compose start
```

The volumes must be empty. On a computer where the server ran before,
`docker compose down --volumes` deletes the old ones for good; do that only
once you are sure of the backup.

With systemd, install the program, the user and the unit as above, but leave
out `--now` so that the server does not start yet. Then:

```sh
sudo install -d -o zapfast -g zapfast -m 700 /var/lib/zapfast /var/lib/zapfast-keys
sudo tar -C /var/lib/zapfast -xzpf /root/zapfast-backup/data.tar.gz
sudo tar -C /var/lib/zapfast-keys -xzpf /root/zapfast-backup/keys.tar.gz
sudo chown -R zapfast:zapfast /var/lib/zapfast /var/lib/zapfast-keys
sudo systemctl start zapfast-server
```

A backup made one way can be restored the other way.

The certificate and the list of paired computers are in the backup, so nobody
pairs again as long as the server's address stays the same. If the address
changes, choose **Forget** for the server on each desktop and pair it with a
new secret.

- Restore the newest backup you have. The WhatsApp session goes on changing
  after the backup, so after an old one some messages of the time between may
  be missing or arrive late, and WhatsApp may unlink the server. Then link
  again with the QR code; the archive stays.
- A desktop that meets a new, empty server at the address before the backup is
  in place says that the certificate is not the right one and stops trying.
  Start ZapFast there again once the restored server runs.
- Each desktop downloads its copy of the archive again and shows what the
  restored server has. Messages the backup lacks disappear from the desktops
  too.
- Restore by copying the files. If you roll back a disk or virtual machine
  snapshot instead, the server cannot tell, and a desktop that was away during
  the rollback may miss messages. Remove the account from that desktop and add
  it again.

Without the key file the archives cannot be opened: the accounts then do not
start, and nothing in them is changed.

## Update

The server and the desktops must be the same version, so update them together,
the server first. Make a backup before: going back to an older version on the
data of a newer one is not supported.

With Docker, in `contrib/server`:

```sh
git pull
docker compose up --build -d
```

With systemd, in the folder with the source:

```sh
git pull
docker build -f Dockerfile.server --target binary --output dist .
sudo install -m 755 dist/zapfast-server /usr/local/bin/
sudo systemctl restart zapfast-server
```

Then `git pull` on each desktop and build it again. ZapFast with remote mode
does not look for updates by itself.

Stopping the server takes up to 25 seconds and ends a call that is up. The
desktops reconnect by themselves, usually within seconds, and fetch what
changed. Where the update changed the archive's layout they download their
copy again, and show the old one until it is there. If the versions do not
match, the desktop says which side to update and is read-only until they do.

## When the server cannot be reached

Each desktop keeps its own copy of the chats, so with the server or the network
gone you can still open every chat, search, and see starred messages, the call
history and the photos and files this computer already has. Nothing can be
sent, and nothing is queued to go later: the message field is replaced by a
note. ZapFast keeps trying and goes on by itself. See
[When the server cannot be reached](/remote-mode/#when-the-server-cannot-be-reached).

## If something does not work

| What you see | What to do |
| --- | --- |
| **Could not reach the server** | Check that the server runs (`docker compose ps`, `systemctl status zapfast-server`), and the port from the desktop as [above](#make-it-reachable). If it works at home but not outside, look at the port forwarding. If it works outside but not at home, your router does not lead your own public address back in: let your local DNS give the name the server's local address. |
| **The server did not accept this pairing secret** | It is older than ten minutes or was used. Make a new one. If you did not use it, someone else may have: look at `devices` and revoke what you do not know. |
| **The server's certificate is not the one this pairing secret names** | Something in front of the server answers in its place, such as a proxy or CDN, or the address leads to another server. |
| **Too many failed attempts from this computer** | Wait a minute. |
| **Connecting to WhatsApp…** stays, and no QR code comes | The desktop reaches the server, but the server does not reach WhatsApp. Look at its log, and check that it can open connections to the internet. |
| **The OS keyring could not keep this server's key** | Unlock or start your keyring, then try again. |
| **The server runs a newer version**, or an older one | Update the side it names. |
| `the server identity file is open to others`, or the device list, or the key file | Something changed the file's mode, often a copy. Give it `chmod 600`. |
| `the device list: permission denied` | A command ran as root. With systemd: `sudo chown -R zapfast:zapfast /var/lib/zapfast`. |
| `another zapfast-server is running on this data directory` | Stop the other one. |

The log is `docker compose logs` or `journalctl -u zapfast-server`. It holds
counts, sizes and times, and no messages, numbers or keys.
