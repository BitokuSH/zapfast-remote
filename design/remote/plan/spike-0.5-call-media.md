# Spike 0.5: call media path

Question (ADR-010, Q7): can call media run through one more hop, desktop to
the user's server, without hurting a call, and over which transport?

Short answer: yes for audio, with conditions; the seam already exists in the
library's port traits, so the split is mostly plumbing. TCP (a TLS WebSocket)
is not good enough for call audio on a lossy path, even with drop-oldest
queues: with BBR on both ends, at 1% loss 10 to 17% of audio packets arrived
more than 100 ms late and at 3% about 30%; with Cubic, the common default,
far worse. QUIC datagrams kept audio on time (p99 within 5 ms
of the path delay at 1% and 3% loss) **provided** the QUIC connection does not
use a loss-based congestion controller; with quinn's default Cubic the media
collapsed. Video needs more than raw datagrams (one lost fragment loses the
whole access unit). Recommendation in section 6.

All numbers below come from the code as read at the revisions named, or from
the prototype in section 5, run on one machine with an emulated link. Nothing
was measured on a real network.

## 1. Where frames cross today

Revisions read: this repository's working tree, and whatsapp-rust
`8d17998a49e08ffbc3d7ff24ba0df88819928572` (the pinned rev, under
`~/.cargo/git/checkouts/whatsapp-rust-*/8d17998/`). Library paths below are
relative to that checkout.

### 1.1 The engine's ports

The library already separates the engine from the devices with four port
traits, all of them `async_channel` factories:

| Port | Type | Format | Reference |
| --- | --- | --- | --- |
| `AudioSource` | `Receiver<Vec<i16>>` | exactly 960 samples, 16 kHz mono, 60 ms | `wacore/src/voip_control/ports.rs:15-22` |
| `AudioSink` | `Sender<Vec<i16>>` | 320 samples (20 ms) every 20 ms | `ports.rs:24-29`; `wacore/src/voip/engine.rs:101,106,2775` |
| `VideoSource` | `Receiver<TimedVideoFrame>` via `timed_frames()` | Annex-B access unit, 90 kHz RTP timestamp, `captured_at` (library `Instant`) | `ports.rs:65-112` |
| `VideoSink` | `Sender<VideoFrame>` | Annex-B AU, `keyframe`, `orientation`, `sender`, `device`, `pid`, `timestamp`, `generation` | `ports.rs:43-63,114-116` |

There is also an encoded audio mode (`EncodedAudioSource`/`EncodedAudioSink`,
`ports.rs:31-39`; `encoded_audio(format, ..)`, `src/voip/facade.rs:164`) that
takes complete codec packets and returns decrypted payloads with RTP metadata
(`MediaEncodedFrame`, `wacore/src/voip_control/mod.rs:309-320`). ZapFast does
not use it: all four call paths use PCM `.audio(mic_rx, output_tx)`, which
negotiates MLOW at 16 kHz / 60 ms (`facade.rs:76-80`): `src/calls.rs:2021`
(place), `2175` (call link), `2289` (group start), `2724` (accept).

### 1.2 Audio uplink (microphone to engine)

1. `AudioInput::spawn` (`src/call_audio.rs:602-632`) makes the engine's port,
   `async_channel::bounded::<Vec<i16>>(4)` (`:606`), and a tokio task
   `mic_pump` (`:647-719`) that rebinds devices behind it.
2. `MicReader::start` (`:731-771`) runs `read_microphone` (`:784-851`) on a
   thread named `call-microphone` (`:742-743`). It reads `f32` device samples
   from fastframe-audio, and `Converter::push` (`:173-200`) mixes to mono,
   resamples to 16 kHz, runs the echo chain in 10 ms chunks
   (`echo::Canceller`, `call_audio/chain.rs`: high-pass, AEC3, NS, AGC2) and
   packs 960-sample `i16` frames.
3. Each frame goes through `offer` (`:872-889`): `try_send`, and when full,
   the oldest frame is taken out through a second receiver of the same
   channel. The thread never waits (the reason is in `:863-871`).
4. The pump forwards into the engine port with `out.send(frame).await`
   (`:688`). The library wraps the port in `MuteFeed`
   (`src/voip_control/wacore_backend.rs:526-536,580-595`), which zeroes frames
   while muted and feeds `bounded(MIC_CHANNEL_CAPACITY = 3)` (`:30`).
5. The drive loop encodes each frame **on arrival**; there is no send timer
   for audio (`wacore/src/voip/driver.rs:1228-1242`).

Standing worst case before the engine: 4 + 3 frames, 420 ms, normally empty.

### 1.3 Audio downlink (engine to speaker)

1. The engine's jitter buffer primes to 1920 samples (120 ms,
   `engine.rs:130`), trims above 400 ms (`:118`), and emits one 320-sample
   slice every 20 ms tick (`:101,106,2745-2775`), silence included.
2. The driver `try_send`s each slice into the sink and counts drops
   (`driver.rs:993-999`).
3. `AudioOutput::spawn` (`call_audio.rs:923-963`) makes that sink,
   `bounded(SPEAKER_QUEUE = 5)` (`:50,927`), with `play_pump` (`:1040`) and a
   `call-speaker` thread (`:1209-1210`) running `write_speaker`
   (`:1278-1362`), which appends every slice it receives to the device sink
   and restarts a stalled stream.
4. The speaker has **no jitter buffer or pacing of its own**: it relies on
   the engine's 20 ms tick. (Aside: the comment at `:45-49` counts
   `SPEAKER_QUEUE` in 60 ms frames, but the items are 20 ms slices, so the
   queue holds 100 ms, not 300 ms. Not verified at run time.)
5. The far-end reference for the echo canceller is taken as played: the
   output's mixer hands every block to `echo::Tap` (`call_audio/echo.rs:100-129`),
   an `rtrb` ring the microphone thread drains through the shared `FarEnd`
   (`:48-97`). Both ends are device side.

### 1.4 Video uplink (camera to engine)

1. `VideoPipeline::start` (`src/calls.rs:823-876`) builds the call's
   `FrameLine` (`:689-761`, `bounded::<TimedVideoFrame>(4)` at `:722`), the
   `RateControl` plus its shared `RateShare` (`:841-842`), and starts
   `CameraCapture` (`:610-652`) on a thread named `zapfast-camera`
   (`:625-626`).
2. `capture_frames` (`:1214-1375`) reads YUV 4:2:0 from `camera::Source`,
   thins it to the rate control's tier, encodes with openh264 (Constrained
   Baseline, `video_encoder`, `:1167-1185`), and prefixes an access unit
   delimiter (`CameraEncoder::encode`, `:1132-1151`).
3. The frame is `TimedVideoFrame { data, timestamp: clock.stamp(captured)
   (90 kHz from the line's origin), captured_at: library Instant::now() -
   captured.elapsed() }` (`:1334-1340`), sent with `FrameLine::send`
   (`:748-760`). `Sent::Full` sets `resync` (the next frame sent after
   `RESYNC_GAP` 500 ms is a keyframe) and `RateShare::note_queue_drop`
   (`:1347-1350`).
4. `LocalVideoSource::timed_frames` (`:764-782`) hands the line's receiver to
   the engine, which packetizes, adds FEC (1:1 only) and sends.

### 1.5 Video downlink (engine to screen)

1. `RemoteVideoSink` (`:785-793`) is `bounded::<VideoFrame>(8)` (`:839`); the
   driver `try_send`s and counts `Full` as a shed unit
   (`driver.rs:1008-1016`).
2. `decode_remote` (`calls.rs:1414-1544`) runs on `zapfast-remote-video`: one
   openh264 decoder per `frame.sender` (at most 16), waits for a keyframe and
   asks again every second (`FirstKeyframe`, `:1586-1607`), converts to RGB
   and `try_send`s `VideoTick::{Remote, RemoteFrom, Lost}` into
   `bounded::<VideoTick>(8)` (`:838`) together with `VideoTick::Local`
   previews from the camera thread (`:1373`).
3. The worker's select loop reads that channel (`src/backend/worker.rs:1492-1558`)
   and `Worker::call_frame` (`src/backend/worker/calls.rs:727-780`) turns
   ticks into `Event::CallVideo`, gated by call state (`saw_remote_video`,
   `peer_video_visible`, `group_picture`), and turns `Lost` into
   `request_peer_keyframe(Coalesced)`.

### 1.6 Control that crosses between the two sides today

| From engine side | To device side | Where |
| --- | --- | --- |
| `CallEvent::VideoKeyframeNeeded` | `VideoPipeline::force_keyframe` | `calls.rs:3052-3057`, `:981-985` |
| `CallEvent::RtcpReceived` (report blocks, PLI/FIR/NACK/REMB feedback, profile extension) | `RateControl::{on_rtcp, on_round_trip, on_picture_lost, on_peer_receiving}`, `PeerFeedback::note`, jitter and extension for the log | `:3091-3164` |
| `CallEvent::OutboundMediaDropped { video_access_units > 0 }` | `RateControl::on_send_drops` | `:3166-3173` |
| `media_stats().video_fec_bytes_sent`, each heartbeat | `RateControl::on_fec_sent` | `:3200-3208`; heartbeat `worker/calls.rs:992-998`, every 5 s (`link_watch.rs:40`) |
| phase becomes Active | `RateShare::take_queue_drops` (forget ringing drops) | `:3405-3407` |
| camera on/off, upgrade | `resume_camera`/`pause_camera` then `resume_video`/`stop_video`/`start_video`/`accept_video`, with rollback | `:3499-3603` |
| any stream opened or closed | `AudioOutput::relink` | `:3480-3484` |

| From device side | To engine side | Where |
| --- | --- | --- |
| `VideoTick::Lost` | `request_peer_keyframe(Coalesced)` | `worker/calls.rs:729-733` |
| first decoded picture, per sender | `saw_remote_video`, `group_picture` (call state for `CallUpdate`) | `:741-780` |
| `RateShare` queue drops | `on_capture_drops` at the heartbeat | `calls.rs:3184-3195` |
| `fell_back` on microphone or speaker | `lost_devices` in the update | `:2584-2592` |
| device counters (opens, stalls, restarts; frames, keyframes, decoded) | heartbeat log | `:3222-3308` |

Not crossing: mute is the engine's (`handle.set_muted`, `:3453-3472`, the
`MuteFeed` zeroes frames); speaker silencing, device rebinding and device
discovery are device side (`:3624-3650`, `worker/calls.rs:982-1005`). The
relay request for an IDR on `RelayAllocated` is engine side only
(`worker/calls.rs:700-706`).

## 2. Proposed seam: `CallMedia`

Observation: the engine side only ever touches the four ports plus the
control in 1.6. So the seam is "the device side as the engine sees it". The
in-process implementation is today's `AudioInput`, `AudioOutput`, `FarEnd`
and `VideoPipeline` moved behind it unchanged. The remote one is a port
bridge: on the server it hands the engine channels of the same types and
capacities, on the client it runs **the same in-process implementation** and
pumps its ports over the media channel. Device code therefore runs unmodified
on the client.

```rust
/// The device side of one call, as the engine side (voip handle, signaling,
/// `Call`'s phase machine) sees it. One per call; the engine side never opens
/// a device itself.
pub trait CallMedia: Send + 'static {
    /// Opens microphone and speaker, plus camera and decoder when `video`,
    /// before anything is sent to WhatsApp. Fails where `place` and `accept`
    /// refuse today (missing device, a video call that cannot start video).
    fn open(&mut self, open: MediaOpen) -> BoxFuture<'_, anyhow::Result<MediaPorts>>;
    /// Video for a voice call, or the camera back on: capture is up before the
    /// ports come back, as `VideoPipeline::start`/`resume_camera` are today.
    fn video_on(&mut self, camera: Option<String>) -> BoxFuture<'_, anyhow::Result<VideoPorts>>;
    /// Releases the camera; the peer's decoder keeps running.
    fn video_off(&mut self);
    /// Gives the whole video direction back (an upgrade the peer refused).
    fn video_abandon(&mut self);
    /// Engine side to device side.
    fn signal(&mut self, signal: EngineSignal);
    /// Device side to engine side; polled by the worker beside `CallRuntime::events`.
    fn signals(&self) -> async_channel::Receiver<DeviceSignal>;
    /// Microphone, speaker or camera chosen, speaker silenced.
    fn choose(&mut self, choice: DeviceChoice);
    /// For `CallUpdate` and the heartbeat: camera running, speaker silenced,
    /// lost devices, the rate control's setting, audio path counters.
    fn state(&self) -> DeviceState;
    fn shutdown(&mut self);
}

pub struct MediaOpen {
    pub call_id: String,
    pub video: bool,
    pub microphone: Option<String>,
    pub speaker: Option<String>,
    pub camera: Option<String>,
}

/// Exactly what `.audio(..)` and `.video(..)` take today.
pub struct MediaPorts {
    pub mic: async_channel::Receiver<Vec<i16>>,   // 960 samples, 16 kHz mono
    pub speaker: async_channel::Sender<Vec<i16>>, // 320-sample slices, 20 ms tick
    pub video: Option<VideoPorts>,
}
pub struct VideoPorts {
    pub source: LocalVideoSource, // timed access units
    pub sink: RemoteVideoSink,
}

pub enum EngineSignal {
    KeyframeNeeded,                  // CallEvent::VideoKeyframeNeeded
    Rtcp(RtcpDigest),                // CallEvent::RtcpReceived, digested where it arrived
    SendDrops,                       // OutboundMediaDropped with video access units
    FecSent { bytes_total: u64 },    // media_stats().video_fec_bytes_sent, per heartbeat
    UplinkDropped { units: u32 },    // remote only: units lost on the hop or shed before the engine
    Active,                          // became_active: forget queue drops from ringing
    StreamChanged,                   // AudioOutput::relink
    Heartbeat,                       // check_video_queue, device-side log lines
}

pub struct RtcpDigest {
    pub reports_audio: bool,
    pub reports_video: bool,
    pub blocks: Vec<RtcpBlock>,          // ssrc, fraction_lost, jitter, profile_extension
    pub round_trip: Option<Duration>,    // from LSR/DLSR at arrival, never recomputed later
    pub feedback: Vec<RtcpFeedback>,     // packet type, fmt, FCI (PLI, FIR, NACK, REMB)
}

pub enum DeviceSignal {
    PeerKeyframeWanted,                  // VideoTick::Lost
    Picture(VideoTick),                  // in-process only, to Event::CallVideo
    FirstPicture { sender: Option<String> }, // remote: call state only, pictures stay on the client
    FellBack(DeviceKind),
    CameraStopped,
}
```

`Call` keeps its phase machine and handle and holds a `Box<dyn CallMedia>`
instead of `mic`, `speaker`, `video_pipe` and the device names. The body of
the `RtcpReceived` arm that feeds `RateControl` (`calls.rs:3098-3163`) moves
into a `VideoPipeline` method taking an `RtcpDigest`; the engine side builds
the digest. `BoxFuture` keeps the trait object safe; the engine side could
also be generic over it.

### What flows on the remote media channel

Media, each way, with a sequence number and timestamps:

- Uplink audio: Opus packets of the 16 kHz frames, capture time, sequence.
- Downlink audio: Opus packets of the engine's 20 ms slices, tick sequence.
- Uplink video: AU sequence, camera generation (`FrameLine` camera id), 90 kHz
  timestamp, capture age at send (to rebuild `captured_at`), keyframe flag.
- Downlink video: AU sequence, `keyframe`, `orientation`, sender as the
  server's canonical participant id (group only), `timestamp`, `generation`.

Control besides media (the enums above serialized, plus the hop's own):

| Server to client | Client to server |
| --- | --- |
| open, video on/off, abandon (with results back) | open result, video result |
| keyframe needed | peer keyframe wanted |
| RTCP digest (loss, REMB, PLI/FIR/NACK counts, peer receiving rate, round trip, jitter, extension) | first picture per sender |
| send drops, FEC bytes per heartbeat, uplink units dropped | device fell back, camera stopped |
| active, stream changed, heartbeat | device state for the call screen (or kept client local) |
| hop report: received, lost, late, queue depth, RTT | hop report: same |

Mute stays an engine command on the existing control path; speaker silencing,
device choices and device discovery never leave the client.

## 3. What makes the split hard, and how to handle each

1. **`Call` owns devices and engine together.** `place`, `accept`,
   `join_link` and the group start open the devices, check them, and start
   the call in one function (`calls.rs:1984-2080`, `2690-2760`). Handle: each
   constructor calls `media.open(..)` first and builds the library call from
   the returned ports; failure paths stay the same.
2. **RTCP round trip is computed from the wall clock at receipt**
   (`ntp_middle(SystemTime::now())`, `calls.rs:3122`). Computed on the client
   it would include the hop. Handle: compute `round_trip` on the engine side
   and forward the result. Other `Instant::now()` uses in the rate control
   only time holds, so a hop's delay shifts them harmlessly.
3. **Video drops imply a resync.** Today the only drop is `FrameLine` full,
   handled on the camera thread (`:1347-1350`). Remote adds three more places
   (client send queue, the hop, the server's engine queue). Each must count
   as a queue drop and make the next sent frame a keyframe. Handle:
   `EngineSignal::UplinkDropped` and AU sequence numbers; the server discards
   units after a gap until a keyframe.
4. **Camera switch drains queued frames** (`FrameLine::next_camera`,
   `:740-745`) and blocks the old camera (`Sent::Stopped`). Frames of the old
   camera can be in flight on the hop. Handle: carry the camera id; the server
   drops units of an older id. Timestamps stay continuous because the line's
   origin and `latest_us` stay on the client.
5. **`captured_at` is a library `Instant`** (`:1334-1335`). Handle: send the
   capture age at send time; the server sets
   `captured_at = arrival - age - one_way_estimate` (half the hop RTT).
6. **The speaker has no jitter buffer**; it plays whatever arrives
   (`call_audio.rs:1305-1317`) and relies on the engine's 20 ms tick. Over the
   hop, arrival jitter becomes underruns, and a burst becomes permanent extra
   delay. Handle: on the client, a small playout buffer that releases one
   20 ms slice per 20 ms, conceals a missing slice (Opus PLC, or in-band FEC
   if enabled), and drops the oldest above a cap (about 100 ms).
7. **Drop-oldest on the mic path assumes a local, real-time consumer**
   (`offer`, `:872-889`). Keep it on the client (the hop sender is the new
   consumer), and on the server feed the engine port the same way. Because
   the engine encodes on arrival (`driver.rs:1228-1242`), a burst after a
   stall would be sent to the peer as a burst: the server should also drop
   uplink frames older than a bound (about 150 ms) by capture time, not only
   by queue length.
8. **Heartbeat mixes both sides** (`log_media_stats_at`, `:3222-3308`).
   Handle: each side logs its own lines; the hop's counters join both.
9. **Device discovery and lost devices run on the worker**
   (`worker/calls.rs:982-1005`), which is the server in remote mode. Handle:
   the client runs them and merges its device state into the call screen; the
   server's `CallUpdate` carries the call, not the devices.
10. **UI frames are gated by engine-side call state** (`call_frame`,
    `worker/calls.rs:727-780`). Pictures stay on the client and are gated by
    the last `CallUpdate`; `FirstPicture` tells the server, so its update
    flips as today. Group senders are translated to canonical chat ids on the
    server before frames leave it.
11. **Codec choice.** The hop needs a codec for PCM (Opus, libopus is built
    in). This is tandem coding on the uplink (client Opus, then the engine's
    MLOW). At 24 to 32 kbit/s Opus wideband the extra loss should be small;
    not measured. The encoded mode (1.1) would avoid tandem coding and the
    server's jitter buffer, but it changes the negotiated codec for local
    behaviour too, fails when the peer insists on MLOW
    (`EncodedAudioCodecNotNegotiated`), and moves group mixing to the client.
    Not for the first version.

## 4. Bitrates, packet rates and delay budget

Estimates from the formats above. Header sizes: IPv4 20, UDP 8, TCP 32 with
timestamps, TLS 1.3 record 22 (5 header, 1 type, 16 tag), WebSocket 2 to 6,
QUIC short header about 12 plus 16 tag plus 2 for the DATAGRAM frame, a hop
header of 12 bytes.

| Stream | Packets/s | Payload | On the wire, each way |
| --- | --- | --- | --- |
| Audio, Opus 20 ms, 24 kbit/s (60 B) | 50 | 60 + 12 B | QUIC about 130 B, 52 kbit/s; TLS WS about 150 B, 60 kbit/s plus ACKs |
| Audio, Opus 60 ms (one per engine frame) | 16.7 | 180 + 12 B | QUIC about 23 kbit/s; fewer packets, but one loss is 60 ms |
| Video, 1:1, top tier 1.8 Mbit/s (`video_rate.rs:61`), 25 fps | about 200 (1200 B datagrams) | 9 KB per frame on average, keyframes several times that (every 5 s, `calls.rs:1160`) | up to about 1.9 Mbit/s |
| Video start (`START_BITRATE` 700 kbit/s, `video_rate.rs:70`) | about 80 | 3.5 KB per frame | about 0.75 Mbit/s |

FEC: the engine adds XOR repair packets towards the relay, on the server. The
hop carries only the encoder's output, which `encoder_bitrate` already holds
under the rate minus the FEC share (`video_rate.rs:221`), so FEC costs the hop
nothing; the FEC byte count crosses as one number per heartbeat. Downlink
video is whatever the peer sends (unknown; on a group, up to 16 senders).
The prototype's QUIC runs sent about 250 packets/s each way for 1.8 Mbit/s of
video plus audio (quinn's `sent_pkts`).

Delay budget, one way, what the hop adds to today's path:

| Stage | Uplink (my voice) | Downlink (peer's voice) |
| --- | --- | --- |
| Device, echo chain, 60 ms framing | unchanged | unchanged |
| Opus encode at the hop | about 3 to 7 ms (lookahead plus encode) | same |
| Hop network | one-way client to server: LAN 1 to 5 ms, same region 5 to 20 ms, far 40 ms and more | same |
| Loss recovery | QUIC datagram: none (lost); TCP: an RTT at best, 200 ms (minimum RTO) and more at worst | same |
| Queues | server feeds the engine at once; drop by age above 150 ms | client playout buffer 20 to 60 ms |
| Engine jitter buffer (120 ms prime) | not on this path | unchanged, before the hop |

So a voice call gains roughly hop + 5 ms on the way out and hop + 25 to 65 ms
on the way in, against ITU-T G.114's 150 ms mouth-to-ear comfort figure.
Whether the server to relay leg is shorter or longer than today's desktop to
relay leg depends on where the server is; unmeasured.

## 5. Prototype measurements

### Method

- Standalone cargo project outside the repository (tokio 1, tokio-websockets
  0.13 with rustls 0.23 and ring, quinn 0.11 with rustls-ring, rcgen 0.14),
  release build, deleted afterwards. Nothing of it is in the repository.
- Traffic, both directions at once on one connection: a 60-byte audio packet
  every 20 ms (sequence, send time), and video at 25 fps, 1.8 Mbit/s, a
  keyframe every 5 s at 8 times a delta frame (about 72 KB), delta frames
  about 8.5 KB. In WebSocket mode each audio packet and each video frame is
  one binary message; in QUIC mode each audio packet is one datagram and
  each frame is split into 1100-byte datagrams. Audio-only runs send no video.
- Sender queues: drop-oldest, 5 audio packets (100 ms) and 2 video frames,
  audio served first. TCP sockets with `TCP_NODELAY` and
  `TCP_NOTSENT_LOWAT` = 16 KiB (so the drop-oldest queue, not the kernel
  buffer, holds the backlog), except where marked. QUIC: datagram send buffer
  64 KiB (quinn drops the oldest datagram when it is full), Cubic (quinn's
  default) or BBR (quinn's experimental `BbrConfig`).
- Link: `tc netem` was not available (the kernel has no `sch_netem`, and no
  modules can be loaded). Instead, two network namespaces joined by TUN
  devices, with a user-space forwarder (Python) that delays every IP packet
  by 40 ms and drops it with independent probability p, both directions, as
  `netem delay 40ms loss p%` on loopback would. Real kernel TCP and real UDP
  see real loss and delay. Base RTT 80 ms; forwarder overhead measured at
  0.3 ms (QUIC p50 40.3 ms at 0% loss).
- Kernel TCP congestion control was BBR (this machine's default, which could
  not be changed per namespace); Cubic TCP runs set `TCP_CONGESTION` per
  socket.
- One-way latency from the sender's wall clock to the receiver's (same
  machine, same clock). Each run 60 s; the first 5 s (connection start, slow
  start, first keyframe) are excluded, leaving 2750 audio packets and 1375
  video frames per direction. "Lost" for TCP is what the drop-oldest sender
  queue discarded; for QUIC, datagrams that never arrived. "Late" is more than
  100 ms one way, that is 60 ms above the path delay.
- Ranges are the two directions of the same run. Rows marked "repeat" are a
  second run of the same configuration.

### Results

Audio, with 1.8 Mbit/s of video on the same connection:

| Transport | Loss | Audio lost | p50 ms | p95 ms | p99 ms | max ms | Late >100 ms | Video frames complete | Video p95 ms |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| WS/TLS/TCP (BBR) | 0% | 0% | 40.3 | 45.6-45.7 | 93-142 | 280-282 | 1.0-1.4% | 100% | 46 |
| repeat | 0% | 0% | 40.3 | 42.4 | 102-122 | 223-260 | 1.1% | 100% | 44-45 |
| WS/TLS/TCP (BBR) | 1% | 0.9-1.6% | 51-56 | 143-157 | 217-244 | 287-345 | 14-17% | 98.6-99.1% | 162-173 |
| repeat | 1% | 0.1-0.4% | 40.3-40.5 | 121-133 | 185-197 | 263-264 | 10-13% | 99.6-99.9% | 141-160 |
| WS/TLS/TCP (BBR) | 3% | 1.5-2.3% | 67-68 | 195-196 | 254-274 | 338-466 | 34% | 97.8-98.8% | 217-219 |
| repeat | 3% | 0.7-0.8% | 56-60 | 161-162 | 237-245 | 347 | 27-29% | 99.1-99.3% | 182-183 |
| WS/TLS/TCP (BBR), no `NOTSENT_LOWAT` | 3% | 0% | 52-54 | 171-208 | 245-277 | 350-412 | 29% | 100% | 202-237 |
| WS/TLS/TCP (BBR) | 5% | 1.4% | 83-84 | 198-201 | 264-270 | 351-416 | 41% | 98.4% | 222-227 |
| repeat | 5% | 1.6-2.5% | 96-99 | 211 | 272 | 350-389 | 47-48% | 97.7-98.5% | 226-229 |
| QUIC datagrams, Cubic | 0% | 0% | 40.3 | 41.9-42.3 | 42.9-43.3 | 69-79 | 0% | 99.2% (keyframes lost, see below) | 42 |
| QUIC datagrams, Cubic | 1% | 11-12% | 283-290 | 336-341 | 354-356 | 486-713 | 80-84% | 52-57% | 318 |
| QUIC datagrams, Cubic | 3% | 34-36% | 305 | 341 | 359-360 | 466-709 | 100% | 21-22% | 319-320 |
| QUIC datagrams, Cubic | 5% | 46-49% | 308 | 337-338 | 354-360 | 801-1044 | 100% | 6-9% | 319-320 |
| QUIC datagrams, BBR | 1% | 1.1-1.3% | 40.2-40.3 | 40.9-41.2 | 44.0-45.4 | 49-102 | 0-0.04% | 91-92% | 41 |
| QUIC datagrams, BBR | 3% | 3.2-3.3% | 40.3-40.4 | 42.5-42.9 | 43.6 | 47-303 | 0-0.4% | 76-80% | 43 |
| QUIC datagrams, BBR | 5% | 4.4-5.0% | 40.4 | 43-62 | 63-112 | 319-340 | 0.8-1.3% | 65% | 44-61 |
| WS/TLS/TCP (Cubic) | 1% | 19-23% | 149-181 | 435-474 | 560-612 | 718-981 | 55-60% | 76-80% | 494-536 |
| WS/TLS/TCP (Cubic) | 3% | 60% | 389-414 | 881-907 | 1219-1254 | 1422-1429 | 40% (every packet received) | 39% | 1055-1065 |
| WS/TLS/TCP (Cubic) | 5% | 68-73% | 339-467 | 782-1107 | 954-1296 | 1241-1455 | 27-32% (every packet received) | 26-31% | 985-1326 |

Audio alone on the connection (as a separate audio connection or stream would
see it):

| Transport | Loss | Audio lost | p50 ms | p95 ms | p99 ms | max ms | Late >100 ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| WS/TLS/TCP (BBR) | 3% | 0% | 40.4 | 120.5-120.7 | 141-146 | 171-263 | 7.9-9.9% |
| repeat | 3% | 0% | 40.2-40.3 | 120-127 | 145-201 | 242-324 | 8.3-10% |
| WS/TLS/TCP (BBR) | 5% | 0% | 40.2-40.3 | 141 | 167-202 | 263-313 | 15.6-15.8% |
| WS/TLS/TCP (Cubic) | 3% | 0% | 40.4-40.5 | 121-126 | 160-167 | 282-324 | 9.2-9.4% |
| QUIC datagrams, Cubic | 3% | 3.0-3.1% | 40.3-40.4 | 40.5-40.7 | 41.8-42.0 | 44-45 | 0% |

### What the numbers say

- **TCP turns loss into lateness.** With BBR almost nothing is lost (only
  what the drop-oldest queue sheds), but every lost segment holds everything
  behind it for at least a round trip. At 1% loss 10 to 17% of audio is late, at 3%
  about 30%, at 5% over 40%: for a jitter buffer that is a choice between
  200 ms more delay or that much concealment. Audio alone on its own TCP
  connection is better but still 8 to 10% late at 3% loss. The drop-oldest
  queue bounds the backlog as intended (`TCP_NOTSENT_LOWAT` made little
  difference at this rate) but cannot remove head-of-line blocking.
- **TCP with Cubic, the usual default of desktop systems and Linux servers,
  is far worse** once video shares the connection: at 1% loss a fifth of the
  audio was shed and the median was 150 to 180 ms; at 3% most of it was gone.
  Part of this is the synthetic video, which kept sending 1.8 Mbit/s where
  `video_rate` would have backed off, so the Cubic rows overstate a real
  call; the audio-alone rows (9% late at 3% loss) do not depend on it.
- **TCP stalls even without loss.** At 0% loss 1% of audio packets were over
  100 ms (max 280 ms), all around the 72 KB keyframes: a keyframe larger than
  the congestion window takes extra round trips, and audio in the same byte
  stream waits behind it.
- **QUIC datagrams keep audio on time**, and loss stays loss: with BBR, audio
  p99 was within 5 ms of the path delay at 1% and 3%, and 23 to 72 ms above
  it at 5%. Audio alone had no late packets at 3%.
- **A loss-based controller breaks it.** quinn's default Cubic reads random
  loss as congestion; its window fell to 7 to 27 KB, the 64 KiB datagram
  buffer filled, every packet waited about 300 ms and up to half were dropped.
  A smaller datagram buffer (8 KiB) bounded the delay but dropped even more
  (half of the audio at 1%, 81 to 83% at 3%). As with TCP Cubic, the fixed
  synthetic video rate makes this worse than a call that adapts would be. Media datagrams must not sit behind a
  loss-based window: use BBR, or a controller that only reacts to delay or
  real queueing, and keep audio ahead of video.
- **Raw datagram video loses whole frames.** Any lost fragment loses the
  access unit: with BBR 91% of frames completed at 1% loss, 76 to 80% at 3%,
  65% at 5%, and keyframes (about 65 fragments) fare worst. Also, with the
  64 KiB buffer every 72 KB keyframe was cut even at 0% loss: the buffer must
  exceed the largest keyframe. Video needs retransmission of the affected
  unit, not of the whole stream.

### Limits of this measurement

- One machine; emulated links with independent random loss and a fixed
  delay. No bursty loss, no jitter, no bandwidth limit, no Wi-Fi, no mobile
  network, no NAT or firewall.
- Synthetic traffic: no real Opus, no openh264, no engine. Keyframe size is
  a model.
- quinn's BBR is marked experimental upstream; its behaviour on a real
  bottleneck shared with other traffic was not tested.
- Python forwarder: adequate at these rates (about 250 packets/s each way),
  not a substitute for netem.
- Video in the prototype never adapts its rate; the real `video_rate` would
  lower it on drops and loss reports, which mostly matters for the
  loss-based controllers (TCP Cubic, quinn Cubic).
- One run failed on a setup race and was run again; the failed one is left
  out.

## 6. Recommendation

### Q7: TCP or QUIC

**QUIC.** Audio over TCP is not acceptable at the loss rates a home uplink
or a laptop on Wi-Fi sees; drop-oldest queues cannot fix head-of-line
blocking. Use QUIC (`quinn`, the same pinned certificate and device key as the
control channel) with:

1. **Audio as datagrams**, one 20 ms Opus packet each, sequence numbers and
   capture time; a client playout buffer of 20 to 60 ms with Opus PLC; Opus
   in-band FEC worth measuring at 3% and 5%.
2. **Video as one unidirectional QUIC stream per access unit**, with a
   deadline: the receiver reads a whole unit; a unit past its deadline (for
   example 200 ms) is reset by the sender and counted as a drop, which asks
   for a keyframe as `FrameLine` full does today. Loss then costs one unit a
   retransmission, never the audio.
3. **A congestion controller that does not collapse on random loss** (BBR,
   or a fixed window sized to the media rate with the media's own rate
   control, `video_rate`, doing the adapting, since it already reacts to the
   peer's loss, REMB and delay). Send audio before video.
4. **Fallback to the TLS WebSocket** where UDP is blocked, with drop-oldest
   queues and `TCP_NOTSENT_LOWAT`, audio first, video split into small
   messages; the call screen should say the call runs in a degraded mode.

### Proposed ADR-010 wording (media channel paragraph)

> **Media channel:** call media uses QUIC on a UDP port of the server, with
> the same pinned certificate and device-key authentication as the control
> channel. Audio travels as QUIC datagrams, one 20 ms Opus packet each with a
> sequence number and capture time; the client keeps a small playout buffer
> with concealment, and the server feeds the engine at once, dropping frames
> older than a bound. Video travels as one QUIC stream per access unit, reset
> past a deadline, and a reset unit counts as a dropped frame that asks the
> encoder for a keyframe. The connection uses a congestion controller that
> does not treat random loss as congestion, and audio is sent before video.
> Where UDP is blocked, media falls back to a WebSocket on the control
> listener with drop-oldest queues, and the call says it is degraded. Spike
> 0.5 measured TCP at 1% loss delivering 10 to 17% of audio more than 100 ms
> late with BBR, and shedding a fifth of it with Cubic, while QUIC datagrams
> with BBR delivered audio within 5 ms of the path delay at 1% and 3% loss.

And for the client/server split paragraph: "The seam is a `CallMedia` trait
(spike 0.5, section 2): local accounts use the in-process implementation,
which is today's devices unchanged; remote accounts bridge the same four
ports and the control signals in its table over the media channel."

Q7 row: "QUIC (datagrams for audio, a stream per video access unit), with a
WebSocket fallback; decided by spike 0.5."

### What remains unverified, for the maintainer to measure on real networks

1. Added one-way delay and late fraction on real paths: home server reached
   over the LAN, from another city, and from a mobile network; Wi-Fi with
   bursty loss.
2. UDP reachability of the server from the networks users call from (hotel,
   office, mobile carrier NAT), which decides how often the fallback runs.
3. quinn's BBR (experimental) or a fixed-window controller against real
   bottlenecks and competing traffic; datagram buffer size against real
   keyframe sizes (`largest_keyframe_kb` in the call log).
4. Audio quality of Opus at the hop followed by the engine's MLOW (tandem
   coding), and whether in-band FEC is worth its delay.
5. Echo cancellation and the client playout buffer working together on a
   real call (the reference stays as played, so it should not change).
6. Video over stream-per-unit at 1% and 3% loss (FR-V3), including keyframe
   recovery time.
7. Whether the `SPEAKER_QUEUE` comment (100 ms, not 300 ms) is a real
   discrepancy; it matters for choosing the client playout cap.
