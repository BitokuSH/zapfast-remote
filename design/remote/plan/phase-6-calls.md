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
