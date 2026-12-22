//! The desktop's end of a call on a server account (ADR-010, step 6.3): its
//! microphone and speaker, and what carries their sound to the server.
//!
//! The devices, the echo canceller between them and everything about picking
//! them are the ones a local account's call uses (`calls::media`), side by
//! side on this computer; only the engine is on the server. They open when
//! the person answers or places a call and before the server hears of it, so
//! a computer without a microphone never takes a call, and the server never
//! waits for one. They close when the call is over, was refused, or the
//! connection to the server is gone.
//!
//! The server then says where the sound goes
//! ([`CallMedia`](crate::remote::wire::CallMedia)): over QUIC to the address
//! this computer reached the server at, or, when that is not up within
//! [`QUIC_PATIENCE`], on the connection itself. A call that began over QUIC
//! moves to the connection when QUIC stops working. The task that carries it
//! ([`carry`]) plays the far end through a [`Playout`] into the speaker's
//! ordinary queue, so the echo canceller's reference stays what is played.
//!
//! Which devices a call uses, a silenced speaker and a device that went away
//! are this computer's own: the server's word on a call is dressed in them
//! ([`Voice::dress`]) before the window sees it.
//!
//! Nothing is logged of whose call it is, its token or its sound.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::RequestId;
use crate::backend::Command;
use crate::calls::media::{AudioInput, AudioOutput, FarEnd};
use crate::calls::{CallUpdate, DeviceKind, DeviceList, LostDevice, device_name, resolve_devices};
use crate::remote::codec::MediaPacket;
use crate::remote::media::packet::Packet;
use crate::remote::media::playout::Playout;
use crate::remote::media::queue::MediaQueue;
use crate::remote::media::voice::{PACKET_MS, SAMPLES, Voice as Encoder};
use crate::remote::media::{KEEP, LOST_AFTER, QUIC_PATIENCE, quic};
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{CallMedia, CallName, CallState, DeviceId, RemoteAccountId};
use crate::settings::DevicePreferences;

/// How long nothing may arrive over QUIC before the sound moves to the
/// connection: long past any jitter, and before the call counts as lost.
const QUIC_SILENT: Duration = Duration::from_secs(2);
/// How often the devices are asked whether one went away.
const LOOK: Duration = Duration::from_secs(1);
/// Packets on the connection waiting for the call's task.
const ARRIVALS: usize = 16;

/// What the devices and the call's task tell the connection's task.
pub(super) enum Told {
    /// The devices for a call are open, or one is missing.
    Ready {
        session: u64,
        list: DeviceList,
        devices: Result<Box<Devices>, &'static str>,
    },
    /// The machine's devices, for the pickers.
    Listed {
        account: RemoteAccountId,
        list: DeviceList,
    },
    /// The server cannot be heard any more.
    Lost { session: u64 },
}

/// An open microphone and speaker.
pub(super) struct Devices {
    input: AudioInput,
    output: AudioOutput,
    /// The engine's frames of 60 ms, recorded.
    recorded: async_channel::Receiver<Vec<i16>>,
    /// Slices to play.
    played: async_channel::Sender<Vec<i16>>,
    picked: Picked,
}

/// The devices of one call, as its screen shows them.
#[derive(Clone, Debug, Default)]
struct Picked {
    microphone: Option<String>,
    speaker: Option<String>,
    camera: Option<String>,
    speaker_muted: bool,
    lost: Vec<LostDevice>,
}

/// A command that waits for the devices, ready to go on.
pub(super) struct Waiting {
    pub(super) account: RemoteAccountId,
    pub(super) command: Command,
    /// The devices are open; else which is missing.
    pub(super) devices: Result<(), &'static str>,
}

struct Session {
    id: u64,
    account: RemoteAccountId,
    /// The call, as the server names it to this desktop.
    call: CallName,
    /// What goes to the server once the devices are open.
    command: Option<Command>,
    /// The request that answered or placed it.
    request: Option<RequestId>,
    devices: Option<Box<Devices>>,
    /// The call as the window last heard of it.
    shown: Option<CallUpdate>,
    carrying: Option<Carrying>,
}

struct Carrying {
    stream: u32,
    arrivals: mpsc::Sender<Vec<u8>>,
    task: AbortHandle,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(carrying) = &self.carrying {
            carrying.task.abort();
        }
        if let Some(devices) = &mut self.devices {
            devices.input.stop();
            devices.output.stop();
        }
    }
}

/// The one call this computer's devices are in, on this link. There is one
/// microphone and the window has one call at a time.
pub(super) struct Voice {
    told: mpsc::UnboundedSender<Told>,
    device: DeviceId,
    pinned: Fingerprint,
    preferred: DevicePreferences,
    list: DeviceList,
    session: Option<Session>,
    next: u64,
    looked: Instant,
    /// Sound for the connection's task to send.
    pub(super) queue: Arc<MediaQueue>,
}

impl Voice {
    pub(super) fn new(
        told: mpsc::UnboundedSender<Told>,
        device: DeviceId,
        pinned: Fingerprint,
    ) -> Self {
        Self {
            told,
            device,
            pinned,
            preferred: DevicePreferences::default(),
            list: DeviceList::default(),
            session: None,
            next: 0,
            looked: Instant::now(),
            queue: Arc::default(),
        }
    }

    /// Opens the devices for the call `command` answers or places; it comes
    /// back from [`Self::ready`]. A call the devices were in before is over.
    pub(super) fn open(&mut self, account: RemoteAccountId, call: CallName, command: Command) {
        self.next += 1;
        let id = self.next;
        self.session = Some(Session {
            id,
            account,
            call,
            command: Some(command),
            request: None,
            devices: None,
            shown: None,
            carrying: None,
        });
        let (told, preferred) = (self.told.clone(), self.preferred.clone());
        // Listing and opening devices blocks, on some systems for seconds.
        tokio::task::spawn_blocking(move || {
            let (list, devices) = open_devices(&preferred);
            let _ = told.send(Told::Ready {
                session: id,
                list,
                devices,
            });
        });
    }

    /// The devices of a session are open, or not: the command that waited.
    /// `None` when its call went away meanwhile, which closes them again.
    pub(super) fn ready(
        &mut self,
        id: u64,
        list: DeviceList,
        devices: Result<Box<Devices>, &'static str>,
    ) -> Option<Waiting> {
        self.list = list;
        let session = self.session.as_mut().filter(|session| session.id == id)?;
        let command = session.command.take()?;
        let account = session.account.clone();
        let devices = match devices {
            Ok(devices) => {
                session.devices = Some(devices);
                Ok(())
            }
            Err(missing) => {
                self.session = None;
                Err(missing)
            }
        };
        Some(Waiting {
            account,
            command,
            devices,
        })
    }

    pub(super) fn listed(&mut self, list: DeviceList) {
        self.list = list;
    }

    pub(super) fn list(&self) -> DeviceList {
        self.list.clone()
    }

    /// Request `id` answers or places the call whose devices were just
    /// opened.
    pub(super) fn sent(&mut self, id: RequestId) {
        if let Some(session) = &mut self.session {
            session.request.get_or_insert(id);
        }
    }

    /// The server did not run request `id`.
    pub(super) fn refused(&mut self, id: RequestId) {
        self.session.take_if(|session| session.request == Some(id));
    }

    /// The call `call` of `account` is over.
    pub(super) fn over(&mut self, account: &RemoteAccountId, call: CallName) {
        self.session
            .take_if(|session| session.account == *account && session.call == call);
    }

    pub(super) fn forget(&mut self, account: &RemoteAccountId) {
        self.session.take_if(|session| session.account == *account);
    }

    /// The connection is gone. A call that still waited for its devices was
    /// never asked for: its command, for the window to be told.
    pub(super) fn lost(&mut self) -> Option<(RemoteAccountId, Command)> {
        let mut session = self.session.take()?;
        let command = session.command.take()?;
        Some((session.account.clone(), command))
    }

    /// Whether the call's task that ended was this computer's current one;
    /// its account then.
    pub(super) fn ended(&mut self, id: u64) -> Option<RemoteAccountId> {
        self.session
            .take_if(|session| session.id == id)
            .map(|session| session.account.clone())
    }

    /// The server is ready for a call's sound: a task takes it there.
    /// `server` is where this computer reached the server, if over a
    /// network.
    pub(super) fn begin(&mut self, media: CallMedia, server: Option<SocketAddr>) {
        let CallMedia {
            account,
            call,
            stream,
            token,
            quic,
        } = media;
        let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.account == account && session.call == call)
        else {
            log::debug!("the server asked for the sound of a call that is not here");
            return;
        };
        let Some(devices) = &session.devices else {
            return;
        };
        let (arrivals, arriving) = mpsc::channel(ARRIVALS);
        let line = Line {
            recorded: devices.recorded.clone(),
            played: devices.played.clone(),
            arriving,
            queue: self.queue.clone(),
            stream,
            quic: server.filter(|_| quic).map(|server| {
                (
                    server,
                    self.pinned,
                    quic::Ticket {
                        device: self.device.clone(),
                        token,
                    },
                )
            }),
        };
        let (told, id) = (self.told.clone(), session.id);
        let task = tokio::spawn(async move {
            if carry(line).await == Ending::Lost {
                let _ = told.send(Told::Lost { session: id });
            }
        });
        let before = session.carrying.replace(Carrying {
            stream,
            arrivals,
            task: task.abort_handle(),
        });
        if let Some(before) = before {
            before.task.abort();
        }
    }

    /// A packet of the call's on the connection. One of another call, or
    /// more than its task takes, is dropped.
    pub(super) fn packet(&self, packet: MediaPacket) {
        if let Some(carrying) = self
            .session
            .as_ref()
            .and_then(|session| session.carrying.as_ref())
            .filter(|carrying| carrying.stream == packet.stream)
        {
            let _ = carrying.arrivals.try_send(packet.packet);
        }
    }

    /// Adds what is this computer's own to the server's word on `call`.
    pub(super) fn dress(
        &mut self,
        account: &RemoteAccountId,
        call: CallName,
        update: &mut CallUpdate,
    ) {
        if let Some(session) = self
            .session
            .as_mut()
            .filter(|session| session.account == *account && session.call == call)
        {
            session.dress(update);
            session.shown = Some(update.clone());
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.session.is_some()
    }

    /// Whether a device went away or was moved by the system: the call as
    /// the window should see it now.
    pub(super) fn tick(&mut self) -> Option<(RemoteAccountId, CallUpdate)> {
        if self.looked.elapsed() < LOOK {
            return None;
        }
        self.looked = Instant::now();
        let session = self.session.as_mut()?;
        let devices = session.devices.as_mut()?;
        let mut moved = Vec::new();
        if devices.input.fell_back()
            && let Some(id) = devices.picked.microphone.take()
        {
            moved.push((DeviceKind::Microphone, id));
        }
        if devices.output.fell_back()
            && let Some(id) = devices.picked.speaker.take()
        {
            moved.push((DeviceKind::Speaker, id));
        }
        if moved.is_empty() {
            return None;
        }
        for (kind, id) in moved {
            log::warn!("[CALL] the {kind:?} in use is not available any more");
            let name = device_name(&self.list, kind, &id);
            devices.picked.lost.retain(|lost| lost.kind != kind);
            devices.picked.lost.push(LostDevice { kind, name });
        }
        session.redraw()
    }

    /// One of the window's commands about devices. Returns the call as the
    /// window should see it after it.
    pub(super) fn command(
        &mut self,
        account: &RemoteAccountId,
        command: Command,
    ) -> Option<(RemoteAccountId, CallUpdate)> {
        match command {
            Command::SetPreferredDevices(preferred) => {
                self.preferred = preferred;
                return None;
            }
            Command::RefreshCallDevices => {
                let (told, account) = (self.told.clone(), account.clone());
                tokio::task::spawn_blocking(move || {
                    let list = machine_devices();
                    let _ = told.send(Told::Listed { account, list });
                });
                return None;
            }
            _ => {}
        }
        let session = self
            .session
            .as_mut()
            .filter(|session| session.account == *account)?;
        let devices = session.devices.as_mut()?;
        let picked = &mut devices.picked;
        let settled = match command {
            Command::SetCallSpeakerMuted(muted) => {
                devices.output.set_muted(muted);
                picked.speaker_muted = muted;
                return session.redraw();
            }
            Command::SetCallMicrophone(device) => {
                devices.input.bind(device.clone());
                picked.microphone = device;
                DeviceKind::Microphone
            }
            Command::SetCallSpeaker(device) => {
                devices.output.bind(device.clone());
                picked.speaker = device;
                DeviceKind::Speaker
            }
            Command::SetCallCameraDevice(device) => {
                picked.camera = device;
                DeviceKind::Camera
            }
            _ => return None,
        };
        // The one picked is no longer the one that went away.
        picked.lost.retain(|lost| lost.kind != settled);
        session.redraw()
    }
}

impl Session {
    fn dress(&self, update: &mut CallUpdate) {
        let Some(devices) = &self.devices else {
            return;
        };
        let picked = devices.picked.clone();
        update.microphone = picked.microphone;
        update.speaker = picked.speaker;
        update.camera = picked.camera;
        update.speaker_muted = picked.speaker_muted;
        update.lost_devices = picked.lost;
    }

    fn redraw(&mut self) -> Option<(RemoteAccountId, CallUpdate)> {
        let mut update = self.shown.take()?;
        self.dress(&mut update);
        self.shown = Some(update.clone());
        Some((self.account.clone(), update))
    }
}

/// The microphones, speakers and cameras of this computer.
fn machine_devices() -> DeviceList {
    // A test's devices are the ones it installed, never the machine's.
    if cfg!(test) {
        return DeviceList::default();
    }
    crate::calls::devices()
}

/// What of a microphone and a speaker is missing, if anything.
fn missing(microphone: Option<&str>, speaker: Option<&str>) -> Option<&'static str> {
    #[cfg(test)]
    {
        let _ = (microphone, speaker);
        #[cfg(feature = "gui")]
        return (!crate::call_audio::fake::installed()).then_some("microphone");
        #[cfg(not(feature = "gui"))]
        return Some("microphone");
    }
    #[cfg(not(test))]
    crate::calls::media::unavailable(microphone, speaker)
}

/// Opens the devices picked in Settings, or the system's where one is not
/// there.
fn open_devices(preferred: &DevicePreferences) -> (DeviceList, Result<Box<Devices>, &'static str>) {
    let list = machine_devices();
    let mut resolved = resolve_devices(
        &list,
        preferred.microphone.clone(),
        preferred.speaker.clone(),
        None,
    );
    preferred.name_lost(&mut resolved.lost_devices);
    if let Some(missing) = missing(resolved.microphone.as_deref(), resolved.speaker.as_deref()) {
        return (list, Err(missing));
    }
    let far_end = FarEnd::new();
    let (input, recorded) = AudioInput::spawn(resolved.microphone.clone(), &far_end);
    let (output, played) = AudioOutput::spawn(resolved.speaker.clone(), &far_end);
    let devices = Devices {
        input,
        output,
        recorded,
        played,
        picked: Picked {
            microphone: resolved.microphone,
            speaker: resolved.speaker,
            camera: preferred.camera.clone(),
            speaker_muted: false,
            lost: resolved.lost_devices,
        },
    };
    (list, Ok(Box::new(devices)))
}

/// The call `command` answers or places, as this desktop's connection names
/// it to the server, with `ringing` the one the window shows. `None` for a
/// command that needs no devices.
pub(super) fn call_of(command: &Command, ringing: Option<CallName>) -> Option<CallName> {
    match command {
        Command::AnswerCall => ringing,
        // A video call needs a camera as well, which the server refuses.
        Command::StartCall {
            video: false,
            generation,
            ..
        }
        | Command::JoinCallLink {
            video: false,
            generation,
            ..
        } => Some(CallName::Desktop(*generation)),
        _ => None,
    }
}

/// The call `command` was to place, not placed; `None` for one that places
/// none.
pub(super) fn not_placed(command: &Command) -> Option<CallState> {
    match command {
        Command::StartCall {
            chat,
            video,
            generation,
            ..
        } => Some(super::calls::not_placed(
            chat.clone(),
            *video,
            *generation,
            false,
        )),
        Command::JoinCallLink {
            video, generation, ..
        } => Some(super::calls::not_placed(
            String::new(),
            *video,
            *generation,
            true,
        )),
        _ => None,
    }
}

/// What one call's sound goes between.
pub(super) struct Line {
    /// The microphone's frames, 60 ms each.
    pub(super) recorded: async_channel::Receiver<Vec<i16>>,
    /// The speaker's, 20 ms each.
    pub(super) played: async_channel::Sender<Vec<i16>>,
    /// Packets that came on the connection.
    pub(super) arriving: mpsc::Receiver<Vec<u8>>,
    /// Packets for the connection to send.
    pub(super) queue: Arc<MediaQueue>,
    pub(super) stream: u32,
    /// Where QUIC goes, and what it shows, if it is worth trying.
    pub(super) quic: Option<(SocketAddr, Fingerprint, quic::Ticket)>,
}

/// How a call's sound ended here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    /// The server is done with the call, or the devices closed.
    Over,
    /// The server went silent.
    Lost,
}

/// Carries one call's sound between this computer's devices and the server.
pub(super) async fn carry(mut line: Line) -> Ending {
    let (Ok(mut encoder), Ok(mut playout)) = (Encoder::new(), Playout::new()) else {
        log::warn!("Opus did not start; a call has no sound");
        return Ending::Lost;
    };
    let mut quic = match &line.quic {
        Some((server, pinned, ticket)) => {
            tokio::time::timeout(QUIC_PATIENCE, quic::dial(*server, *pinned, ticket))
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    log::info!(
        "a call's sound goes over {}",
        if quic.is_some() {
            "QUIC"
        } else {
            "the server's connection"
        }
    );
    let send = |quic: &Option<quinn::Connection>, packet: &Packet| match quic {
        Some(connection) => quic::send(connection, packet),
        None => {
            line.queue.push(MediaPacket {
                stream: line.stream,
                packet: packet.encode(),
            });
            true
        }
    };
    // Says which way the sound goes, before there is any.
    send(&quic, &Packet::Keep);
    let began = Instant::now();
    let mut heard = began;
    let mut said = began;
    let mut slice = tokio::time::interval(Duration::from_millis(u64::from(PACKET_MS)));
    slice.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keep = tokio::time::interval(KEEP);
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let ending = loop {
        let from_quic = async {
            match &quic {
                Some(connection) => quic::receive(connection).await,
                None => std::future::pending().await,
            }
        };
        let packet = tokio::select! {
            frame = line.recorded.recv() => {
                let Ok(frame) = frame else {
                    break Ending::Over;
                };
                let now = began.elapsed().as_millis() as u32;
                let count = frame.len() / SAMPLES;
                for (index, samples) in frame.as_chunks::<SAMPLES>().0.iter().enumerate() {
                    let behind = (count - 1 - index) as u32 * PACKET_MS;
                    if let Some(sound) = encoder.packet(samples, now.saturating_sub(behind)) {
                        send(&quic, &Packet::Sound(sound));
                        said = Instant::now();
                    }
                }
                continue;
            }
            _ = slice.tick() => {
                if let Some(samples) = playout.tick(Instant::now()) {
                    let _ = line.played.try_send(samples);
                }
                continue;
            }
            packet = from_quic => {
                if packet.is_none() {
                    log::info!("a call's QUIC connection was lost; its sound moves");
                    quic = None;
                    send(&quic, &Packet::Keep);
                    continue;
                }
                packet
            }
            arrived = line.arriving.recv() => match arrived {
                Some(bytes) => Packet::decode(&bytes),
                None => break Ending::Over,
            },
            _ = keep.tick() => {
                if heard.elapsed() >= LOST_AFTER {
                    break Ending::Lost;
                }
                if heard.elapsed() >= QUIC_SILENT
                    && let Some(connection) = quic.take()
                {
                    log::info!("nothing arrives over a call's QUIC; its sound moves");
                    connection.close(quic::MOVED, &[]);
                    send(&quic, &Packet::Keep);
                } else if said.elapsed() >= KEEP {
                    send(&quic, &Packet::Keep);
                }
                continue;
            }
        };
        heard = Instant::now();
        match packet {
            Some(Packet::Sound(sound)) => playout.push(sound, heard),
            Some(Packet::End) => break Ending::Over,
            Some(Packet::Keep) | None => {}
        }
    };
    log::info!(
        "a call's sound ended after {} s: {:?}, aiming to hold {} packets",
        began.elapsed().as_secs(),
        playout.counts(),
        playout.target()
    );
    ending
}
