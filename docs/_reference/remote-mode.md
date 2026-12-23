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
desktops is in use. A desktop that closes, crashes or stops answering for 30
seconds no longer counts, and stops showing you as typing. When several
desktops type in one chat, the other person sees one typing indicator.

## Calls

Voice and video calls work on a server account as on a local one, with the
microphone, speaker and camera of the computer you are at. The devices
picked in Settings and on the call screen, a silenced speaker and the echo
canceller are that computer's own. The call's sound and pictures go through
your server, which runs the call and stores none of it.

The microphone is open from when you answer or place a call until you hang
up, and nothing it hears leaves the computer while it is muted. The camera
opens only in a call you take as a video call, or once you turn it on.

A call rings on every connected desktop. The first one to answer has it and
the others stop ringing; declining on one declines it everywhere. If no
desktop is connected, or the call comes while another is up on the same
account, it rings on the phone only. A computer without a microphone or a
speaker cannot take a call, and says so. One without a camera can take a
video call, and only receives.

When the desktop in a call loses its connection to the server but the call's
sound still gets through, the call goes on, and the desktop has a few
seconds to connect again. No other desktop can take the call over. If it
does not come back in time, or the sound is gone for more than a few
seconds too, the call ends. It also ends when the server stops.

What to expect of calls on a server account:

- Everything travels one stretch further, between your desktop and the
  server. The farther away the server is, the longer the delay. One near
  you, or on your own network, is best for calls.
- The server passes video on as it is, so it needs about as much bandwidth
  in each direction as the call itself, and little processing power. On a
  slow link between desktop and server the picture gets coarser before the
  sound suffers.
- Calls use UDP between the desktop and the server. Where a network blocks
  it they use the desktop's ordinary connection instead, where a poor
  network is noticed sooner: lost packets hold up everything behind them.
- Group calls are as experimental as on a local account.

## Several desktops

Each desktop decides for itself whether to show a notification, as a
local account does: one whose window is in use on that chat shows none, and
the others do, including desktops showing another account. A desktop marks
a chat read only while its window is in use on that chat and not locked;
one that is hidden, unfocused or showing another account never does. Once
a chat is read on any desktop, or on your phone, every desktop clears its
unread count and takes back its notification for that chat.

Several desktops can have **Message info** open at once, on the same group
message or on different ones; each sees that message's receipts update as
they arrive.

Shared through the server, so every desktop sees the same: drafts, starred
messages, labels, muted, archived, pinned and locked chats, favourites, a
chat's voice message speed and its disappearing messages timer. Kept on each
desktop: the app lock, the window, theme and wallpaper, notification sounds,
audio and video devices and the download folder. A chat's own notification
sound, sticker packs you make, chat export, link previews and GIF search
will also stay on each desktop, but are not available yet for an account
on a server. **Keep chats archived** follows your phone's setting once the
phone has shared it; until then any desktop changes it for the server, but
each desktop's switch shows only what was last chosen on it.

## Running the server

The server is `zapfast-server`, built from this repository with
`Dockerfile.server`. The example in `contrib/server/compose.yaml` builds and
starts it, keeping its data and its archive keys in two volumes:

```sh
docker compose -f contrib/server/compose.yaml up --build -d
```

It listens on port 47130, over TCP and over UDP. Desktops must be able to
reach that port over TCP. Open it for UDP as well, under the same number:
calls send their sound and pictures that way. Without it calls still work,
but the first one takes a moment longer to connect, and all of them suffer
more from a poor network. The
connection is encrypted with a certificate the server makes on its first
start, which each desktop checks by its fingerprint, so no certificate
authority or domain name is needed.

The server holds your WhatsApp session, the archive and the archive's key,
so whoever controls the server can read everything on it and act as your
account. Run it on a machine you trust, with its disk encrypted. Every
paired desktop may use every account on the server, of which there can be
32.

Back up the `data` and `keys` volumes separately: the archives in `data`
cannot be opened without the keys. See
[Backing up and restoring](#backing-up-and-restoring).

Only one server may run on a data folder. A second one says so and stops.

Each account's archive on the server also keeps a log of its recent
changes, for the desktops that follow it: at most 30 days of changes and
at most 1 GB. Allow for up to that much more disk per account. A desktop
that first follows an account, or was away longer than the log reaches,
gets a copy of the whole archive instead: the server writes it under its
cache folder while the desktop downloads it, and deletes it once the
desktop has it, after ten minutes unused, or when the server starts.

Each desktop keeps that copy, encrypted with a key of its own in the
system's keyring, and follows the log to keep it current. Once it has the
copy, the desktop opens chats, scrolls back, searches and lists starred
messages, calls and status updates from it without asking the server.
Messages older than the copy holds still come from your phone, through the
server, as they do for a local account.

### Without Docker

On Linux the server also runs as a single program. This builds it for the
computer it runs on (x86_64 or aarch64) and writes `dist/zapfast-server`,
which needs no library of the system it is copied to:

```sh
docker build -f Dockerfile.server --target binary --output dist .
```

`contrib/server/zapfast-server.service` is an example for systemd. Its
first lines say how to install it. The data is then in `/var/lib/zapfast`
and the keys in `/var/lib/zapfast-keys`, and the commands below run as the
server's user:

```sh
sudo -u zapfast zapfast-server pair --address server.example.org \
    --data-dir /var/lib/zapfast
```

### Commands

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

## Backing up and restoring

The backup is two folders: the data folder and the one with the key file.
The two together are your server: whoever has both can read everything and
act as your account, so encrypt the backup and keep the two apart.

Stop the server first. A copy of a running server's files can be broken.
With the compose example:

```sh
docker compose -f contrib/server/compose.yaml stop
mkdir -p backup
docker run --rm --volumes-from "$(docker compose \
    -f contrib/server/compose.yaml ps -aq zapfast-server)" \
    -v "$PWD/backup:/backup" debian:bookworm-slim \
    sh -c 'tar -C /data -czpf /backup/data.tar.gz . &&
           tar -C /run/zapfast -czpf /backup/keys.tar.gz .'
docker compose -f contrib/server/compose.yaml start
```

`cache` in the data folder holds downloaded media and temporary copies. A
backup without it is smaller; the server then downloads media from WhatsApp
again when it is asked for, as far as WhatsApp still has it.

To restore, unpack both into empty folders or volumes, keeping owners and
modes (`tar -xzpf`; the container's user is 10001), and start the server.
Another computer or another folder is fine: the server finds each archive's
key even when the folder's path changed. The certificate and the paired
desktops are in the backup, so nobody pairs again as long as the address
stays the same. If the address changes, pair each desktop with a new secret.

- **Never run the old and the restored server at the same time.** Both are
  the same linked device to WhatsApp, which then closes one or both. Make
  sure the old one is stopped for good first.
- Restore the newest backup you have. The WhatsApp session goes on changing
  after the backup, so after an old one some messages of the time between
  may be missing or arrive late, and WhatsApp may unlink the server. Then
  link again with the QR code; the archive stays.
- Each desktop downloads its copy of the archive again after a restore, and
  shows what the restored server has. Messages the backup lacks disappear
  from the desktops too.
- Restore by copying the files. If you roll back a disk or virtual machine
  snapshot instead, the server cannot tell, and a desktop that was away
  during the rollback may miss messages; remove the account from that desktop
  and add it again.

Without the key file the archives cannot be opened: the accounts then do not
start, and nothing in them is changed.

## Updating

The server and the desktops run the same version, so update them together:

1. Stop the server, replace it, start it. With the compose example, get the
   new source and run `docker compose -f contrib/server/compose.yaml up
   --build -d`, which does all three. Stopping takes up to 25 seconds, and a
   call that is up ends.
2. Update ZapFast on each desktop.

A ZapFast with remote mode does not look for updates or install them itself,
and **Settings > System** has no switches for it: the releases that other
builds of ZapFast update to have no remote mode.

Desktops reconnect by themselves, usually within seconds, and fetch what
changed. Where the update changed the archive's layout they download their
copy again, and show the old one until it is there.

If the versions do not match, the desktop says which side to update and is
read-only from its own copy. It asks again every minute, so once a server that was behind is
updated the desktop goes on by itself.

Make a backup before an update. Going back to an older version on the data
of a newer one is not supported: restore that backup instead.

## The first start

A ZapFast with no account yet asks where WhatsApp should run, before any QR
code shows:

- **On my server**: paste the secret from `zapfast-server pair`. If the
  server has no account yet, its QR code follows; scan it once with your
  phone. If it has one already, its chats open straight away, with nothing
  to scan. WhatsApp sees one linked device, however many computers you pair.
- **On this computer**: this computer links to WhatsApp itself, with its own
  QR code, as ZapFast does without a server.

The QR code of this computer also has **Use a server instead**.

## Pairing a desktop

After the first start, pair from Settings:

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
on this computer only. **Settings > Account** also has **Unlink for all
computers**, which asks first and then removes the account from the server
for every desktop that uses it, along with its WhatsApp link. In a build
without local accounts, **Add account** there opens the same choice of
servers as the account switcher.

## When the server cannot be reached

The window shows two separate things for a server account. The usual
WhatsApp banner says whether the server is connected to WhatsApp. A banner
about the server itself, in the same place, says whether this computer
reaches the server.

While the server is not reachable the account is read-only, from this
computer's own copy (see below), and the banner says so. Every chat opens,
search finds messages, and starred messages, a chat's media and links, the
call history and status updates all show, even if ZapFast was started with
the network unplugged. Photos and other files this computer already copied
open; one it has not says it needs your server, and a click tries again.

Nothing is sent while read-only: the message field is replaced by a note,
and replying, reacting, editing, deleting, pinning, calls, group settings
and the other actions that would change something are refused with one
message saying so. Nothing is queued to go later. ZapFast keeps trying by
itself. Once the server answers, the banner says it is catching up, and the
account sends again only once this computer's copy has everything that
changed while it was away, so an action never runs against an old view.
An account whose copy was never made (a computer that has not reached its
server since pairing) shows nothing until the server is back.

Some refusals are not retried, because trying again cannot change them: the
server revoked this computer, it does not know this computer's key, its
certificate is not the one this computer paired with, or the server and
ZapFast run versions that do not match. The banner says which. For the
first three it offers **Pair again**, which opens **Settings > Servers**;
for a version mismatch it says which side to update.

## A copy on each desktop

Each desktop keeps its own copy of every server account it uses, in the
account's folder on this computer (see [Settings & Files](/settings-and-files/)).
The first time, it downloads a copy of the server's archive; after that it
downloads only what changed, as it happens and after being away. A desktop
that was away for longer than the server keeps its log, or that finds its
copy unreadable, downloads the whole archive again, and keeps showing the
old copy until the new one is ready.

The copy is encrypted with a key of this computer's own, in its keyring,
not the server's. It travels inside the same encrypted connection as
everything else, under a key made for that one download.

Opening a chat, scrolling back, searching and the other lists are read
from this copy, not asked of the server; a message or change that arrives
is shown once this computer's copy has it, so the two never disagree.
Older history that the copy does not have yet is asked of your phone
through the server, as before.

**Settings > Files > Storage used** counts the copy with the account's files; clearing
the files leaves it. Removing a server account from this computer, or
forgetting its server in **Settings > Servers**, deletes the copy, its
files and its key in the keyring, and with the server this computer's key
for it. The server keeps the account for other desktops.

## Photos, videos and other files

The server downloads attachments from WhatsApp as a local account would,
then each desktop copies the ones it shows from the server into its own
cache, under `server` in the account's media, picture and sticker caches.
With **Download files automatically** on, photos, videos and audio within the
64 MiB limit come as soon as their message shows; documents and larger files
come when you click them, also when another desktop had the server download
them already or you sent them from this one. With it off only stickers and
status updates come by themselves. A file already copied is not copied again. A file the server no longer has is downloaded from WhatsApp
again. **Settings > Storage** measures and empties this desktop's copies
only; the server keeps its own.

A file you send is first copied to the server, with its own progress strip
that you can cancel, and then sent to WhatsApp by the server. A file larger
than the server accepts (2 GiB) is not sent, and
the window says so. A pasted picture and a voice message go the same way. A
send that does not get through, because the connection went or the server
refused it, puts what you were sending back in the message field. Sending a whole sticker pack from a desktop is not
available yet.
