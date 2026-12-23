# Threat model of the remote mode

What the remote mode protects, from whom, and where that ends. Written for
step 7.1 against the code, not the plan; where the two differ the code was
changed or the difference is listed here.

## The one thing to know first

**The server holds the WhatsApp session, the archive and the archive's key.
Whoever controls the server reads everything and can act as the account.**
That is the person who runs it, anyone with root on the machine, the hosting
provider of a virtual machine, and whoever breaks into it. No setting changes
this: the server is a WhatsApp device of its own and WhatsApp's end-to-end
encryption ends there. Run it on a machine you would trust with your unlocked
phone.

The same holds, for its own copy, for every paired desktop: each keeps a full
replica of the archive.

## What is worth protecting

| What | Where | How it is kept |
| --- | --- | --- |
| WhatsApp session keys | server, `state/accounts/<id>/session.db` | plain SQLite in a 0700 folder |
| Archive | server, `archive.db` | SQLCipher |
| Archive keys | server, the file `ZAPFAST_KEY_FILE` names | plain, 0600, refused if others can read it |
| Downloaded media | server and desktop caches | plain files in 0700 folders |
| TLS private key | server, `state/server/identity.pem` | plain, 0600 |
| Device keys | desktop, OS keyring | the server keeps a SHA-256 only |
| Pairing codes | the pasted text | the server keeps a SHA-256 only; ten minutes, one use |
| Replica | desktop, `replica.db` | SQLCipher, its key in the OS keyring |

## Who attacks, and what stops them

### A stranger on the network

Can reach TCP and UDP port 47130, and knows nothing.

Protects:

- TLS 1.3 only, and a `Hello` with a 128-bit pairing code or a 256-bit device
  key before anything is answered. Codes and keys are random, compared as
  digests in constant time, and one refusal does not say what was wrong.
- Five failures a minute from an address, then it is held back unheard. An
  IPv6 /64 counts as one address, and an IPv4 address written as an IPv6 one
  counts as itself.
- At most 64 handshakes wait at once, 16 from one address, 10 seconds each
  for all of it. Until the device is admitted a connection may send 16 KiB
  and its first message have 4 KiB.
- UDP answers nobody unless a call waits for its desktop, and then only an
  address that proved it is its own, 16 handshakes at a time and 4 from one
  address, with a token of 256 bits, good for one use within ten seconds.
- QUIC has no 0-RTT, so nothing said there can be replayed.

Does not protect:

- The port shows that a ZapFast server is there: the certificate names itself
  `zapfast-server`.
- Enough addresses, or enough traffic, keep new desktops from connecting.
  Those already connected stay.
- Behind a proxy that hides the callers' addresses everyone counts as one
  caller, and a stranger's wrong codes hold everyone back for a minute at a
  time. `contrib/server/compose.yaml` says how to avoid Docker's.

What to do: open the port only where desktops need it (a home network, a VPN)
if that is possible; keep the server updated.

### A stolen pairing secret

Someone has the text `zapfast-server pair` printed.

Protects: it works once and for ten minutes. If the thief is first, the
person's own desktop is refused, which is the sign; the thief shows up in
`zapfast-server devices`.

Does not protect: a thief who is first is a paired device like any other,
with everything that a stolen laptop has. The secret goes through the
clipboard and maybe a chat or mail, where it stays, worthless, afterwards.

What to do: carry it over a way you trust, paste it at once, and if the
desktop is told that the code was used, revoke the newest device.

### A stolen laptop

Protects: the replica's key and the device key are in the OS keyring, which a
locked session or an encrypted disk keeps shut. `zapfast-server devices revoke
<id>` ends the device: its key is refused from then on, its connections, calls
and downloads are cut within about two seconds, and its uploads and snapshots
are deleted. Other desktops notice nothing.

Does not protect: what is on the laptop stays there. Revoking does not wipe
the replica, and downloaded media lies unencrypted in the cache. Someone who
gets into the unlocked session has all of it, and until the revocation can
read and send as the person. The app lock is a screen, not encryption.

What to do: encrypt the laptop's disk; revoke the device as soon as it is
gone; unlink the server on the phone if messages may have been sent.

### A copied server disk

A backup, a snapshot of the virtual machine, a disk that was thrown away.

Protects: `archive.db` is useless without its key, if the key file was not
copied too. The compose file keeps the keys in a volume of their own for that
reason.

Does not protect: everything else on the data volume is readable. That is the
WhatsApp session (`session.db`), with which the copy's holder is that linked
device, the downloaded media, the TLS key, with which they can pose as the
server, and the names of the paired devices. The digests of device keys are of
no use to anyone. A copy of both volumes is the server.

What to do: encrypt the server's disk and its backups, keep the key file's
backup elsewhere, and after a loss unlink the device on the phone, delete the
server's `state/server` folder and pair every desktop again.

### A malicious or broken paired client

A modified build, a stolen device key, or a bug that loops.

What it may do is what a window may do: read every account of the server,
send, delete, add and remove accounts. All paired devices have the same
rights; people who should not see each other's messages need servers of their
own.

What it may not do:

- Name a file. Uploads are named by number under a folder of their own and
  under a cleaned file name; downloads only by a name the server gave out,
  resolved again on disk and refused outside the account's media folders. The
  session, the archives and the keys cannot be asked for.
- Use the server to reach other machines. The one address a client hands over
  is a GIF's, which must be GIPHY's over HTTPS.
- Use another device's uploads, snapshots or call. A call belongs to the
  device that took it.
- Take the server's memory or disk without a bound: frames are 1 MiB at most
  and 64 levels deep, a connection has 32 MiB of messages (each up to
  16 MiB), 4 file chunks and 5 sound packets waiting, a device 8 connections, the server 32 accounts, 8
  snapshots with one being made for a device and account, 2 GiB an upload and
  4 GiB of them in all, for an hour.

Does not protect: a device may fill those shares and keep the others' uploads
waiting, and may send the worker requests faster than it carries them out,
which wait in memory. Its name in `devices` is its own choice.

What to do: revoke it. `zapfast-server devices` shows when each was last seen.

### A malicious server

The person's own server, taken over by someone else.

It has the messages. What the desktop must not lose to it is the desktop.

Protects:

- The desktop accepts exactly the certificate it paired with, checks that the
  server holds its key in every handshake, and has no way around a mismatch.
- No path from the server is ever used. Copies of its files are kept under
  names made here, inside the account's cache; an extension is up to 16
  letters and digits, and only common document and media types are opened by a
  click, as for any attachment WhatsApp delivers.
- A snapshot is installed only if it holds the archive's own tables and
  exactly this build's triggers, with no view and nothing else; SQLite trusts
  none of its expressions; and its word on this computer's files is deleted.
  Changesets apply to the replicated tables only, whole or not at all.
- The microphone opens when the person takes or places a call and closes when
  they hang up; muted, its sound is not sent. The camera opens only in a call
  taken as a video call or after the camera button, and closes with it.
- What does not decode is dropped or ends the connection.

Does not protect: everything the server is trusted with. It can show false
messages, hide true ones, send as the person, and put a call through to
someone else. It hears and sees every call. It can fill the desktop's disk
with a snapshot or files as large as it likes, and hold a desktop back by
answering slowly. Pictures and videos it makes up are decoded on the desktop
in the same way as those a WhatsApp contact makes up, by the same decoders.

What to do: treat a break-in as a stolen phone. Unlink the server on the
phone first, then set up a new one.

### Someone on the way between desktop and server

The café's network, the internet provider, the hosting provider's network.

Protects: TLS 1.3 with the server's certificate pinned, for the connection
and for QUIC alike. Pretending to be the server needs its private key. No
certificate authority is asked, so none can be fooled. Older recorded traffic
stays closed even if the key is stolen later.

Does not protect: they see that the two talk, when, how much, and from the
pattern whether it is a call. They can cut or slow the connection; the desktop
then shows that it is read-only. The pairing secret is the root of it all: who
can change it before it is pasted can put a server of their own in its place.

What to do: copy the pairing secret over a way that cannot be changed on the
way, such as SSH.

## Logs, memory and other traces

Logs hold numbers of connections, devices, accounts and requests, kinds,
counts, sizes and times: no address of a caller, no name of a chat, person or
file, no key, code or content. `Debug` of every type that holds a secret hides
it. `pair` prints its secret on standard output, for the operator's terminal
and nowhere else; it is never an argument or a variable. The server marks its
memory as not to be dumped on Linux, so a crash leaves no core file with keys
in it, and SQLite keeps its temporary tables in memory. Uploads and snapshots
that a run leaves behind are deleted at the next start.

## Left as it is

The findings of the review that were not changed, with the reasons, are in
the step 7.1 outcome of
[the phase 7 plan](plan/phase-7-hardening-release.md).
