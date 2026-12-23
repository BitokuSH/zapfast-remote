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
- Interim behaviour (replaced in 6.3): `calls::REMOTE_CALLS_ENABLED` is
  `false` until 6.3. Off, the hub never tells a worker of a desktop, so every offer rings on the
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

#### Step 6.3 outcome

- Shared by both ends, `src/remote/media/`: a packet is a 9-byte header (kind,
  sequence number, capture time in milliseconds) and 20 ms of Opus, at most
  1,100 bytes. Opus runs at 16 kHz mono, 32 kbit/s, with in-band FEC prepared
  for 10% loss. Besides sound there are a keepalive every 500 ms of silence
  and an end. The spike's 12-byte header had a stream number, which QUIC does
  not need and the WebSocket frame carries itself.
- QUIC (`media/quic.rs`, quinn with the ring provider already in use) on the
  server's port over UDP, with the server's certificate and the pinned
  fingerprint. One connection per call, BBR, and 1 KiB of datagrams waiting to
  go at most. If UDP cannot be bound the server says so in its log and offers
  no QUIC.
- Admission (`server/media.rs`): the call's owner alone gets
  `Frame::CallMedia` on its control connection, with a stream number and a
  token of 32 random bytes, of which the server keeps the SHA-256. It is good
  for one use within 10 seconds, for that call and that device's id; whoever
  shows it first uses it up. The UDP port answers nobody while no call waits;
  otherwise an address must first pass a QUIC retry, at most 16 handshakes of
  5 seconds wait, and an address with too many wrong tokens is refused for a
  while, as on the TCP listener.
- Fallback: a desktop whose QUIC is not up within 1.5 seconds sends the same
  packets on its own connection (`Channel::Media`). At most five wait on each
  side and the oldest goes; control frames go first and files last. A call
  that began over QUIC moves to the connection after two seconds without a
  packet, and does not go back.
- Desktop (`client/voice.rs`): microphone, speaker and echo canceller are
  `calls::media`'s, unchanged. They open before `StartCall`, `JoinCallLink` or
  `AnswerCall` is sent, and a computer without them sends nothing and says so.
  The far end goes through `media/playout.rs`, which holds one to three
  packets by the jitter seen, conceals from the FEC copy or by Opus, and drops
  down to its target after a burst; the output is the local call's own queue,
  so the echo reference is still what is played. Device picks, the silenced
  speaker and lost devices are added to the server's updates before the window
  sees them. The microphone's mute goes to the engine. The tones follow the
  call's state, as before.
- Server: `media/uplink.rs` makes the engine's 60 ms frames as soon as three
  packets are in, waits 20 ms for a missing one, drops what comes more than
  150 ms later than the quickest, and `BridgeMedia`'s queue lets its oldest go;
  a standing queue is trimmed. The engine is told the devices are open only
  once the sound has a way.
- Lost sound: after five seconds of silence each side ends the call, the
  desktop with "connection lost" and a hang-up, the server by hanging up.
- `calls::REMOTE_CALLS_ENABLED` became `REMOTE_VOICE_CALLS_ENABLED` (on) and
  `REMOTE_VIDEO_CALLS_ENABLED` (off until 6.4). A video offer rings on the
  phone only: the library can answer one with sound alone, but how the
  caller's phone shows that was never tried. The hub refuses a video call, a
  video link and turning the camera on; the window hides all of them.
- A call's state no longer waits for the replica (`client/replication.rs`): it
  passes held notices, and the replica still pulls the change it names. The
  call's history entry waits as before.
- `PROTOCOL_VERSION` is 5.
- Measured on loopback through a forwarder that loses and delays datagrams
  (`client::tests::sound::call_sound_bench`, ignored), 20 s each. The delay is
  from a whole frame at one end to its being handed on at the other, so
  without the frames' own 20 and 60 ms and without the devices.

  | Way | Down, median (p95) | Up, median (p95) | On the wire, down / up | Server |
  | --- | --- | --- | --- | --- |
  | QUIC, clean | 48 (49) ms | 9 (10) ms | 25 / 22 kbit/s | 3.6% of a core |
  | QUIC, up to 30 ms jitter | 71 (74) ms | 21 (39) ms | 27 / 25 kbit/s | 3.8% |
  | QUIC, 1% loss | 30 (50) ms | 9 (11) ms | 26 / 23 kbit/s | 3.4% |
  | QUIC, 1% loss, 30 ms jitter | 51 (52) ms | 26 (39) ms | 27 / 25 kbit/s | 4.0% |
  | QUIC, 3% loss, 30 ms jitter | 70 (71) ms | 25 (39) ms | 28 / 25 kbit/s | 3.7% |
  | The connection, clean | 45 (46) ms | 8 (11) ms | not counted | 3.1% |

  The down figures move in the buffer's steps of 20 ms, so the differences
  between the clean rows are its phase. The bitrate is QUIC's payload,
  acknowledgements included and IP and UDP headers not. The voice is a test
  tone that is silent most of the time, so real speech sits nearer the
  encoder's 32 kbit/s. The server's share is of the test machine's core,
  with the kernel's part, and without the engine's own work.

- Tests: `media::*::tests`, `server::media::tests` (tokens),
  `client::tests::sound` (whole calls over QUIC and the connection, loss,
  reordering, a stall, UDP blocked and stopping, the fake devices), and the
  calls tests of 6.2, which now open the fake devices.

Never tried: a real call, a real network, real devices on a server account.

Open points:

- 6.4: video streams go on the same QUIC connection, whose limit of streams is
  one today (`quic::transport`). The bridge's requests about video are refused
  in `server/media.rs`.
- 6.5: a connection that drops ends the call at once, with no grace. A call
  on the fallback shares TCP with file transfers, whose chunks may hold sound
  up. UDP that stops from the
  desktop to the server alone ends the call rather than moving it. A network
  without UDP costs 1.5 seconds at every call.
- 6.6: the ends log counts only when a call is over, and nothing in the
  window says that a call is on the fallback.

### 6.4 Video

- Client: camera, `video_rate`, openh264 encode; access units go to the
  server with their timestamps. The peer's access units arrive and decode on
  the existing decode thread.
- Server: hands access units to the library's `VideoSource` and forwards the
  peer's. Forwards keyframe requests, loss, REMB and FEC byte counts to the
  client, where rate control runs.
- Group calls: frames keep their sender; the experimental status is
  unchanged.

#### Step 6.4 outcome

- A picture on the way (`media/video.rs`) is a 15-byte header (sequence
  number, which camera, the encoder's timestamp, its age, keyframe,
  orientation), a group member's id when it has one, and the access unit as
  the encoder or the peer made it. Neither end takes one over 512 KiB, nor an
  id over 96 bytes; an oversized one is counted, never sent on, and a keyframe
  is asked for.
- Over QUIC each picture is a stream of its own, at most 32 open at once
  (`quic::UNITS`), sent below the sound and the control messages, and reset
  when it is not through within 400 ms and two round trips, a keyframe twice
  that. The receiver puts them back in order per sender, waits 300 ms at most
  for one that is missing, then goes on from the next keyframe and asks for it.
- On the connection a picture goes in pieces of 4 KiB, two pictures waiting at
  most. TCP delivers in order, so what is under way at once is bounded by
  delay (`media/pace.rs`): marks in the stream are answered by the other end,
  and the window shrinks when they come back late. Sound and messages go in
  front of whatever still waits.
- Once a picture is let go, those that build on it are too, up to a keyframe,
  which is asked of the encoder or the peer, at most twice a second.
- Desktop (`client/video.rs`): the pipeline is a local call's, moved nowhere:
  camera, openh264, `video_rate`, decoder thread. A task of its own owns it,
  so a camera that opens slowly never holds up the sound. The server says what
  it wants of the camera as one numbered state (`Control::Want`), repeats it
  until it is answered, and gets the answer in `Control::Have`. No camera, or
  one unplugged, leaves the call receive-only.
- Rate control takes the engine's `EngineSignal`s as in a local call, and the
  way to the server besides (`VideoPipeline::on_way`): pictures let go there
  count as frames the engine did not take, and pictures standing in a queue
  there for 250 ms cut the rate as the same delay to the peer does, from
  100 ms on they keep it from rising. The two are judged apart, so neither
  hides in the other's floor. A picture's age, half the round trip included,
  goes to the engine with it.
- The desktop says `Control::Seen` when it has drawn a picture the server does
  not know of; the window shows the peer's video once the server's state says
  so, as before. In a group a sender's tile comes from the server
  (`EngineSignal::Tile`), and the ids are on no log.
- `REMOTE_VIDEO_CALLS_ENABLED` is on: video buttons, incoming video calls,
  the camera in the middle of a call and video call links. The refusing paths
  stay, tested with the switch off. `PROTOCOL_VERSION` is 6.
- Upstream's files: `calls.rs` lost the engine's own types to
  `calls/frames.rs` and `calls/signals.rs`, so that a desktop built without
  the engine has the same pipeline; `video_rate.rs` got `on_queue` out of
  `on_round_trip`. Local calls behave as before, and their tests are unchanged.
- Measured as in 6.3, with a camera of noise at 640x360 sent both ways, 28 s
  each (`client::tests::video::call_video_bench`, ignored). A picture's delay
  is over the quickest of its run. For the recovery three pictures of the peer
  (120 ms) are thrown away, eight times a run: it is the pause between two
  pictures drawn, those three included.

  | Way | Sound down, median (p95) | Sound up | Our pictures | Drawn again after | Server |
  | --- | --- | --- | --- | --- | --- |
  | QUIC, clean | 44 (45) ms | 9 (9) ms | 1 (3) ms | 201 ms, worst 203 | 3.8% of a core |
  | QUIC, 1% loss, 20 ms jitter | 51 (51) ms | 16 (28) ms | 15 (22) ms | 225 ms, worst 297 | 4.6% |
  | QUIC, 3% loss, 20 ms jitter | 54 (55) ms | 22 (28) ms | 14 (30) ms | 244 ms, worst 265 | 4.4% |
  | The connection, clean | 45 (46) ms | 7 (8) ms | 1 (2) ms | 202 ms, worst 203 | 2.6% |

  All 25 pictures a second arrive in each row, at 420 to 430 kbit/s each
  way.

  Against 6.3's table the sound is no later with video beside it. The server
  neither encodes nor decodes pictures; its share leaves the engine's own work
  out, as there.

### 6.5 Failure handling

- Media channel loss for more than a few seconds ends the call on the server
  and files it.
- Server restart during a call ends it; the client shows the call as dropped.
- Device selection, speaker mute and device changes stay entirely on the
  client.

#### Step 6.5 outcome

- Silence of five seconds ends the call at either end, whatever it carries.
- A lost control connection: when the desktop was heard over QUIC within the
  last two seconds, the hub keeps the call for eight (`media::GRACE`) and its
  media goes on. The desktop reconnects and sends `Rejoin` with the call's
  stream number before anything else; the hub gives the call to that
  connection if the device is the one it belongs to, answers `Rejoined`, and
  replays its state. Any other device gets `CallNotYours`. After the grace the
  server hangs up and files the call, and the desktop ends it by itself two
  seconds later at the latest. Hanging up meanwhile closes the media, which
  the server takes as the end. A call on the connection itself, and one that
  still opens or rings, has no grace; a revoked device's ends at once.
- A server that stops ends its calls and closes the media, so the desktop
  shows the call as dropped at once; one that is killed, after five seconds of
  silence. A new process knows no old stream number and refuses the `Rejoin`.
- UDP one way only: either end that hears nothing over QUIC for two seconds
  moves to the connection, and its first packet there tells the other to
  follow. A call does not go back.
- After a failed dial or such a move the desktop skips QUIC for that server's
  address for ten minutes, in memory only, so the next call has sound without
  the 1.5 seconds.
- Files beside a call: while a call is on the connection both ends send file
  chunks in pieces of 8 KiB under the same pacing as pictures, behind them. No
  call, or one over QUIC: files go as before. On a computer whose processor is
  full the pacing takes late answers for a full network, and files slow down
  (to about a sixth of an 8 Mbit/s link in a test); the sound does not.

### 6.6 Diagnostics

- The heartbeat log gains the hop's numbers (packets sent, received, late,
  dropped, queue depth, round trip) on both sides, with no audio content.
- `ZAPFAST_CALL_AUDIO_DUMP` and `ZAPFAST_CALL_VIDEO_DUMP` keep working on the
  client only.

#### Step 6.6 outcome

- Every five seconds, and once at the end, each side logs a line
  `[CALL] hop end=desktop` or `end=server`: the way (QUIC or the connection),
  round trip, sound and pictures sent, received and dropped, pictures late,
  missing, useless and oversized, and what waits to go. The desktop adds its
  playout's concealed, late and shed packets and its depth; the server its
  uplink's, and how often the engine's queues were behind (`Fed::Behind`).
  Counts, sizes and times only: no call id, no person, no address.
- The desktop also logs the video's own heartbeat, with an empty call id.
- The dumps are written by the devices' side, so a desktop has them for a
  server account's call. `server::media::tests::the_server_writes_no_dump`
  carries a call with sound and pictures in a process with both variables set
  and finds the folder empty.

## Phase 6 outcome

Exit criteria:

- **Success criterion 4 (comfortable voice and video calls on a desktop): not
  shown.** Everything in between is tested over loopback with scripted
  engines and measured with loss and jitter, but no real call was made on a
  server account: not voice, not video, not in a group.
- **Local-account calls unchanged: half met.** Their tests pass unchanged. The
  real call the criterion asks for was not made.
- **Known limits written down: met**, in `docs/_reference/remote-mode.md` and
  below.

What only a real call can show: that the engine accepts pictures that came
this way and the peer's phone draws them; the rate control against a real
peer's reports with the extra stretch; echo cancellation with real devices on
a server account; the delay a person notices; QUIC through home routers and
mobile networks, a change of network, bursty loss (FR-V3); a video call link
and a group's tiles; a real camera on Windows and macOS.

Known limits:

- The way to the server adds its delay to the call's, and the server's network
  carries the call twice.
- On the connection (no UDP) lost packets hold up all behind them. The window
  does not say that a call is on it; the log does.
- A call that moved to the connection stays there, and has no grace.
- The grace is for the control connection alone: when the network itself is
  gone, the call ends after five seconds.
- A server that restarts cannot resume a call.
- A window in a call on another account still declines a server account's
  offer for every desktop (6.2).
- The library does not say who speaks in a group, and group video sends no
  FEC, as on a local account.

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
