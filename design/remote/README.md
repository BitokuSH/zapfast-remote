# ZapFast Remote: design documents

This folder describes the fork's one goal: move the WhatsApp connection of
ZapFast onto a server the user runs, and let several desktop apps share that
one connection.

| Document | What it answers |
| --- | --- |
| [Goals and requirements](goals-and-requirements.md) | What we are building, for whom, and what we are not building |
| [Architecture decisions](architecture-decisions.md) | The decisions taken, the alternatives rejected, and the questions still open |
| [Threat model](threat-model.md) | What is protected, from whom, and where that ends |
| [Plan](plan/README.md) | The phases, their order, and how we work through them |

Status: design only. No source code has changed yet.

## The idea in one picture

```
 Desktop app A ─┐                        ┌─ WhatsApp account 1 (session, archive, media)
 Desktop app B ─┼─ TLS, pinned cert ─ zapfast-server ─┼─ WhatsApp account 2
 Desktop app C ─┘   (one pasted secret)  └─ ...
```

- The server holds the linked-device session and stays connected to WhatsApp.
- Each desktop app keeps a full, encrypted copy of the archive and stays
  readable without the server.
- Being online, typing and reading are decided by the apps, never by the
  server. A server with no active app shows the account as unavailable.

## Decisions taken with the maintainer of this fork

| Topic | Decision |
| --- | --- |
| Where data lives | On the server, plus a full copy in each client |
| Local mode | Kept, selectable with Cargo features at build time |
| Calls | In the first release |
| Connection security | TLS built into the server, certificate pinned by the pasted secret |
| Accounts per server | Several |
| Client without the server | Reads and searches its copy; cannot send |
| Document language | English |
| How we work | Documents first, then one phase at a time with approval |
