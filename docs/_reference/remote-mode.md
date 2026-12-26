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

[Remote server](/remote-server/) shows how to set up a server, pair your
computers with it, and back it up and update it. [The zapfast-server
program](/zapfast-server/) lists its commands, files and ports. This page is
about how a server account behaves on your desktops.

Remote mode is in development. No release has it yet: you build the server and
the desktop from the source, as the guide says. Some features of a local
account are still missing on a server account, see [Known
limitations](#known-limitations).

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
and audio and video devices. **Keep chats archived** follows your phone's
setting once the phone has shared it; until then any desktop changes it for
the server, but each desktop's switch shows only what was last chosen on it,
and a server that restarts goes back to keeping them archived.

## Servers on this computer

The first start of a ZapFast without an account asks where WhatsApp should run:
**On my server** or **On this computer**. The QR code of this computer also has
**Use a server instead**. After that, **Settings > Servers** pairs with a
server.

The desktop keeps the server's address, its certificate's fingerprint and its
own device key in the operating system's keyring (the Secret Service on Linux,
the Keychain on macOS, the Credential Manager on Windows), never in a settings
file. **Settings > Servers** lists each paired server with its connection
state, and says why when the server refuses this computer, for instance after
it was revoked.

**Forget** removes the server from this computer: its key, and its accounts on
this computer only. The accounts stay on the server, linked, for your other
desktops. To use the server again, pair with a new secret. Do the same when the
server's address changed or it revoked this computer: pairing without
forgetting first lists the server a second time.

## Adding an account

Open the account switcher under your picture and choose **Add account**.
In a build that also runs WhatsApp itself, choose **On this computer** or
**On** a paired server.

On a server, ZapFast first offers the accounts the server already has that
this desktop does not, such as one another desktop linked. Pick one to use
it here. **Link a new account** shows the same QR code and pairing code
screen as for a local account; the codes reach only the desktop that asked.
Choosing **Cancel** before the phone has linked removes the new account from
the server again. If ZapFast is closed instead, the account stays on the server
and is offered as **Not linked**; pick it to go on.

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
server revoked this computer, it does not know this computer's key, or its
certificate is not the one this computer paired with. The banner says which,
and offers **Pair again**, which opens **Settings > Servers**: choose **Forget**
there, then pair with a new secret.

If the server and ZapFast run versions that do not match, the banner says which
side to update. ZapFast asks again every minute, so once a server that was
behind is updated the desktop goes on by itself.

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

**Settings > Files > Storage used** counts the copy with the account's files;
clearing the files leaves it. Removing a server account from this computer, or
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
status updates come by themselves. A file already copied is not copied again. A
file the server no longer has is downloaded from WhatsApp again. **Settings >
Files > Storage used** measures and empties this desktop's copies only; the
server keeps its own.

A file you send is first copied to the server, with its own progress strip
that you can cancel, and then sent to WhatsApp by the server. A file larger
than the server accepts (2 GiB) is not sent, and the window says so. A pasted picture and a voice message go the same way. A
send that does not get through, because the connection went or the server
refused it, puts what you were sending back in the message field.

## Known limitations

Not available on a server account yet, which ZapFast says for most of them:

- Searching and sending GIFs.
- Making, importing and sending sticker packs. Single stickers work, also ones
  you make from a picture.
- Choosing a new profile picture or group picture.
- Exporting a chat.
- Previews of the links you type. The link itself is sent.
- A chat's own notification sound.
- The download folder chosen in Settings: files of a server account go to its
  cache. **Save as…** works.

Setting up and updating:

- An account that is linked on a computer cannot be moved to a server, nor the
  other way round. It is linked anew, and brings the history the phone sends.
- The proxy in Settings is not used to reach the server. A computer that gets
  out only through a proxy cannot connect.
- The server and all desktops must run the same version, and nothing updates
  them or says that there is a new one.
- The words of remote mode are English in every language, and so are the
  server's own error messages.
- The programs are not signed. The server was built and run on Linux, x86_64
  and aarch64. The desktop with remote mode was developed on Linux and is also
  built for Windows; on macOS it has not been tried.

Security:

- Every paired desktop can do everything with every account on the server.
- Revoking a desktop does not delete the copy it has.
- The server's disk holds the WhatsApp session and downloaded files
  unencrypted.
- A server behind something that hides the callers' addresses holds everybody
  back for a minute when a stranger tries wrong secrets.

Calls:

- They are new, and have seen little use on real networks. Group calls are an
  experiment, as on a local account.
- Where UDP does not get through, a call uses the ordinary connection, where
  lost packets hold up everything behind them. The window does not say so; the
  log does.
- A call ends when the server restarts, and after a few seconds when the
  network is gone altogether.
- A desktop that is in a call on another account declines a call to a server
  account for all desktops.

Data:

- Nothing can be sent while the server is out of reach, and nothing waits to be
  sent later.
- A server put back by rolling back its disk or virtual machine cannot tell
  its desktops, which may then miss messages. Restore from a
  [backup](/remote-server/#restore) instead.
- A desktop's first copy is the whole archive, however large, and the desktop
  needs the room for it.
- How much memory one busy account takes on the server over weeks has not been
  measured.
