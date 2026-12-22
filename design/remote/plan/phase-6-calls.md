# Phase 6: Calls

Goal: voice and video calls on remote accounts, with devices on the client
and the call engine on the server (ADR-010, FR-V1 to V5). The media channel
is the one spike 0.5 chose.

## Steps

### 6.1 Split the call code

- In `backend/worker/calls.rs`, separate the **engine side** (voip session,
  signaling, the frame queues toward the library, stats) from the **device
  side** (`AudioInput`, `AudioOutput`, echo chain, camera, encoder, decoder)
  behind a `CallMedia` trait with two implementations: in-process (today's
  behaviour, used by local accounts) and remote.
- Local accounts must behave exactly as before; the existing call tests are
  the guard.

#### Step 6.1 outcome

- Shape: `calls::Call` keeps the engine side (the voip session, signaling,
  phases, roster, stats) and holds its devices as `Box<dyn CallMedia>`
  (`src/calls/ports.rs`). `src/calls/local.rs` (`LocalMedia`) is this
  computer's microphone, speaker, camera, encoder and decoder, moved out of
  `Call` in the same order of operations. `src/calls/bridge.rs`
  (`BridgeMedia`) stands on the engine side for devices on a desktop and
  opens nothing; its other end, `DesktopEnd`, is what 6.3 and 6.4 connect to
  a media channel.
- The four ports of spike 0.5 are the library's own types: microphone PCM
  and speaker PCM (`AudioPorts`), our camera's access units and the peer's
  (`VideoPorts`). The bridge's queues have the local devices' sizes, the
  microphone's lets its oldest frame go, and nothing waits on the desktop
  but a request with an answer (open, start video, camera on), for ten
  seconds at most and not at all once the desktop's end is gone.
- Control from the engine crosses as `EngineSignal`: keyframe needed, the
  peer's report (already read out of the RTCP event, with the round trip
  worked out on the engine's clock), send drops, FEC bytes, became active,
  heartbeat. From the devices, `VideoTick::Lost` asks the peer for a
  keyframe as before, and the new `VideoTick::Seen` tells the call that a
  desktop drew the peer's picture, which itself stays there.
- `CallDesk` on the worker says where a call finds its devices: `Here`, or
  `Desktops`, with or without one to take a call. It replaces the check of
  `calls::media::AVAILABLE`, so a headless build starts without a desktop
  and leaves every offer to the phone, as before.
- With `Desktops` the worker looks for no device and lists none, and it
  never speaks to WhatsApp about an offer by itself: a second offer while
  a call is up, an answer whose desktop could not open its devices, and a
  ring the server is stopped under are left to the phone, where a local
  account refuses them.
- Tests: the existing call tests run unchanged in the default and server
  builds (two helpers build a call with the new field, and a call in a test
  derefs to its `LocalMedia`, so the tests reach the devices they reached).
  New: `calls::bridge::tests` (each port both ways, a desktop that refuses,
  is silent or is gone, and a scripted peer whose events move a local and a
  bridged call alike, with the same camera rate at the end), and
  `backend::worker::calls::tests::on_a_server_a_call_rings_on_the_desktops_while_there_are_any`.
- Deviation: the library offers no fake session, so answering and placing
  through `BridgeMedia` with a live `CallHandle` is only compiled; what a
  handle is not needed for is tested.

### 6.2 Signaling over the control channel

- Call actions (`StartCall`, `AnswerCall`, `DeclineCall`, `HangupCall`,
  `JoinCallLink`, mute and camera state) and `Event::Call` updates use the
  normal request and broadcast path.
- Arbitration in the hub: an offer is broadcast to all connections; the first
  answer binds the call to that connection; the others receive "answered on
  another device" and stop ringing; a decline from any client declines.
- With no connection, the offer is left to the phone and filed like a
  phone-only call.
- One call per account, as now; a client already in a call on another account
  declines as now.

#### Step 6.2 outcome

- Arbitration is `src/remote/server/calls.rs`, one `Calls` per account, a
  plain state machine the hub's task drives. An offer rings on every
  connection. The first `AnswerCall` binds the call to its connection before
  the worker begins to answer; the others hear the call end as answered
  elsewhere at once, and nothing of it after. A decline from any connection
  declines for all. A placed call belongs to its connection from the
  request, its refusal included. A request about a call that is someone
  else's, over, or not named gets `RequestFailure::CallNotYours`, never
  reaches the worker, and says nothing in the window. The worker is told
  through `Command::OnCall`, which names the call, so a request that crossed
  the call's end does nothing to the next one.
- When the connection a call belongs to goes (closed, silent, too slow or
  revoked), the hub hangs the call up and the worker files it; a call still
  being placed also has its cancel flag set. A call that only rings stays
  ringing. There is no grace period yet (6.5).
- The hub sends every worker `CallDesk::Desktops(Some)` with the first
  connection and `Desktops(None)` after the last. With none, an offer is
  left to the phone and filed like a phone-only call, and nothing is sent to
  WhatsApp for it. One that began so stays the phone's when a desktop
  connects during it.
- Numbers: `calls::next_generation` counts within one process, so a bare
  generation never crosses. On the wire a call is a `CallName`: `Server(n)`,
  or `Desktop(n)` to and from the desktop that placed it. The hub gives a
  placed call a number of the server's process before the worker sees it.
  The client (`src/remote/client/calls.rs`) gives each server call a number
  of its own process as it first hears it, so the window's "newer call"
  comparison holds across local accounts and servers, and fills the name in
  on the way out. `PROTOCOL_VERSION` is 4.
- When the connection is lost the client ends the call it shows; a ringing
  one comes back with the next connection's `StateReplay`, which now carries
  the call, only to a connection it concerns. A placed call whose request is
  refused, or made while the server is out of reach, fails in the window
  instead of staying at "Connecting…".
- Interim behaviour: `calls::REMOTE_CALLS_ENABLED` is `false` until 6.3. Off,
  the hub never tells a worker of a desktop, so every offer rings on the
  phone only and each desktop's notification says to answer there; it
  refuses to place or join a call; the window hides the call buttons, New
  call and calling back on a server account, and a call link or anything
  else that asks for a call gets a short message. Tests turn it on through
  `HubConfig::calls` and `override_remote_calls`. Even on, a call fails at
  once today: the hub lets the desktop's end of its media go
  (`Hub::desk_call`), so it cannot run without sound.
- Group calls keep `GROUP_CALLS_ENABLED` and its rules on top of this.
- Tests: `server::calls::tests` (the rules), `server::tests::calls` (the hub
  with a played worker), `client::tests::calls` (two desktops over the TLS
  listener), `client::calls::tests` (numbers), the wire round trips, and
  `demo::remote::tests::a_server_account_offers_no_call_while_its_calls_are_the_phones`.

Open points:

- 6.3: `Hub::desk_call` receives each call's `DesktopEnd`, and
  `Calls::owner` says whose it is; the media channel starts there. The
  worker's turn waits for the desktop to open its devices, ten seconds at
  most, so a desktop should open them before it sends `AnswerCall`. The
  bridge tells the channel's end when it falls behind (`Fed::Behind`); that
  count belongs in 6.6's heartbeat. The device pickers and the silenced
  speaker are Local commands a server account does not handle yet. A call
  notice waits for the replica like any other, at most three seconds.
- 6.4: the desktop sends `VideoTick::Seen` once it drew the peer's picture,
  and runs the rate control from the `EngineSignal`s.
- A window in a call on another account declines a server account's offer as
  it does a local one's, which declines it for every desktop. That is the
  rule as written; before the switch goes on, consider only silencing that
  desktop.
- An error the worker words itself about a call (`Event::Error`) goes to
  every connection.

### 6.3 Audio

- Client: the echo chain is unchanged and stays next to the devices. Its
  16 kHz output is Opus encoded in 20 ms packets with sequence numbers and
  capture timestamps; far-end packets are decoded into the existing
  `MixOutput` path, with a small jitter buffer and loss concealment.
- Server: decode to the engine's frames and feed the existing queues with the
  same "let the oldest go" rule.
- Tones (ringback, ringtone) are synthesised on the client from call state.

### 6.4 Video

- Client: camera, `video_rate`, openh264 encode; access units go to the
  server with their timestamps. The peer's access units arrive and decode on
  the existing decode thread.
- Server: hands access units to the library's `VideoSource` and forwards the
  peer's. Forwards keyframe requests, loss, REMB and FEC byte counts to the
  client, where rate control runs.
- Group calls: frames keep their sender; the experimental status is
  unchanged.

### 6.5 Failure handling

- Media channel loss for more than a few seconds ends the call on the server
  and files it.
- Server restart during a call ends it; the client shows the call as dropped.
- Device selection, speaker mute and device changes stay entirely on the
  client.

### 6.6 Diagnostics

- The heartbeat log gains the hop's numbers (packets sent, received, late,
  dropped, queue depth, round trip) on both sides, with no audio content.
- `ZAPFAST_CALL_AUDIO_DUMP` and `ZAPFAST_CALL_VIDEO_DUMP` keep working on the
  client only.

## Tests

- The engine side against a scripted peer through a loopback media channel:
  frames in order, late frames dropped, no growing delay under stalls.
- Arbitration: two clients answer at once; one wins, one stops.
- Connection cut mid-call hangs up on the server.
- Measured on real networks by the maintainer: added one-way delay, and a
  video call at 1% and 3% loss (FR-V3).

## Exit criteria

- Success criterion 4 of the requirements: a voice call and a video call
  answered on a desktop are comfortable to hold.
- Local-account calls are unchanged (existing tests pass, one real call
  made).
- Known limits are written down for the docs.
