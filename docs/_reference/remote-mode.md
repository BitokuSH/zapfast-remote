---
title: Remote mode
description: Run your WhatsApp accounts on a server you host and use them from several ZapFast desktops.
nav_order: 6
---

Remote mode keeps the WhatsApp connection on a computer you run yourself,
such as a home server or a small VPS, and lets several ZapFast desktops use
its accounts. The server holds the link to WhatsApp and the archive; each
desktop draws the chats and sends what you type. Nothing goes through a
service run by the ZapFast project: message content travels only between
your desktops and your own server.

Remote mode is in development. It is built only with the `remote` Cargo
feature (`cargo build --features remote`), and release packages do not
include it yet. Some features of a local account are still missing on a
server account.

The connection between a desktop and the server is private to ZapFast. It
changes with each version, so the server and every desktop must run the
same version, and it is not an interface for other programs. The server has
no command that reads, exports or sends messages, and it never shows an
account as online by itself: an account is online only while one of your
desktops is in use.

## Running the server

The server is `zapfast-server`, built from this repository with
`Dockerfile.server`. The example in `contrib/server/compose.yaml` builds and
starts it, keeping its data and its archive keys in two volumes:

```sh
docker compose -f contrib/server/compose.yaml up --build -d
```

It listens on port 47130. Desktops must be able to reach that port; the
connection is encrypted with a certificate the server makes on its first
start, which each desktop checks by its fingerprint, so no certificate
authority or domain name is needed.

Back up the `data` and `keys` volumes separately: the archives in `data`
cannot be opened without the keys.

The commands below run inside the container. With the compose example,
start each with
`docker compose -f contrib/server/compose.yaml exec zapfast-server`.

| Command | What it does |
| --- | --- |
| `zapfast-server pair --address <host[:port]>` | Prints a pairing secret for one new desktop. `--address` is where desktops reach the server. |
| `zapfast-server devices` | Lists the paired desktops. |
| `zapfast-server devices revoke <id>` | Revokes a desktop and closes its connection within a few seconds. |
| `zapfast-server status` | Prints the certificate's fingerprint and how many accounts and desktops there are. |

A pairing secret works once, for ten minutes. Treat it like a password
until then. Repeated wrong secrets from one address are held back for a
while.

## Pairing a desktop

1. On the server, run `zapfast-server pair --address <host[:port]>`.
2. In ZapFast, open **Settings > Servers** and paste the secret.
3. Check the name this computer will have in the server's device list (it
   starts as the computer's name), then choose **Pair**.

The desktop keeps the server's address, its certificate's fingerprint and
its own device key in the operating system's keyring (the Secret Service on
Linux, the Keychain on macOS, the Credential Manager on Windows), never in a
settings file. **Settings > Servers** lists each paired server with its
connection state, and says why when the server refuses this computer, for
instance after it was revoked.

**Forget** removes the server from this computer: its key, and its accounts
on this computer only. The accounts stay on the server, linked, for your
other desktops. To use the server again, pair with a new secret.

## Adding an account

Open the account switcher under your picture and choose **Add account**.
In a build that also runs WhatsApp itself, choose **On this computer** or
**On** a paired server.

On a server, ZapFast first offers the accounts the server already has that
this desktop does not, such as one another desktop linked. Pick one to use
it here. **Link a new account** shows the same QR code and pairing code
screen as for a local account; the codes reach only the desktop that asked.
Choosing **Cancel** before the phone has linked removes the new account from
the server again.

Removing a server account from the account switcher or Settings forgets it
on this computer only.

## Photos, videos and other files

The server downloads attachments from WhatsApp as a local account would,
then each desktop copies the ones it shows from the server into its own
cache, under `server` in the account's media, picture and sticker caches.
Files within the automatic download limit come as soon as their message
shows; larger ones when you click them, and a file already copied is not
copied again. A file the server no longer has is downloaded from WhatsApp
again. **Settings > Storage** measures and empties this desktop's copies
only; the server keeps its own.

A file you send is first copied to the server, with its own progress strip
that you can cancel, and then sent to WhatsApp by the server. A file larger
than the server accepts (2 GiB) is not sent, and
the window says so. Sending a whole sticker pack from a desktop is not
available yet.
