//! The desktop's end of a call on a server account (ADR-010, steps 6.3 to
//! 6.5): its microphone, speaker and camera, and what carries their media to
//! the server.
//!
//! The devices, the echo canceller between them and everything about picking
//! them are the ones a local account's call uses (`calls::media`), side by
//! side on this computer; only the engine is on the server. They open when
//! the person answers or places a call and before the server hears of it, so
//! a computer without a microphone never takes a call, and the server never
//! waits for one. They close when the call is over or was refused. The
//! camera and the pictures are the [`video`](super::video) module's.
//!
//! The server then says where the media goes
//! ([`CallMedia`](crate::remote::wire::CallMedia)): over QUIC to the address
//! this computer reached the server at, or, when that is not up within
//! [`QUIC_PATIENCE`], on the connection itself, and then for the next calls
//! too for a while. A call that began over QUIC moves to the connection when
//! either end hears nothing over it. The task that carries it ([`carry`])
//! plays the far end through a [`Playout`] into the speaker's ordinary
//! queue, so the echo canceller's reference stays what is played.
//!
//! When the connection to the server is lost while a call's media still
//! comes over QUIC, the call goes on ([`Voice::lost`]) and is asked back on
//! the next connection. The server keeps it for this computer alone, and
//! only for [`GRACE`].
//!
//! The microphone and the camera are open for as long as the person is in a
//! call and no longer: hanging up closes them at once, a muted microphone's
//! sound never leaves this computer, and the camera waits for the person's
//! word ([`Consent`]), whatever the server says or leaves unsaid.
//!
//! Which devices a call uses, a silenced speaker and a device that went away
//! are this computer's own: the server's word on a call is dressed in them
//! ([`Voice::dress`]) before the window sees it.
//!
//! Nothing is logged of whose call it is, its token, its sound or its
//! pictures.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::video::{self, Ask, Consent, Ends, Said};
use super::{RequestId, calls};
use crate::backend::{Command, Event};
use crate::calls::frames::{self, Jid};
use crate::calls::media::{AudioInput, AudioOutput, FarEnd};
use crate::calls::signals::EngineSignal;
use crate::calls::{
    CallUpdate, DeviceKind, DeviceList, LostDevice, VideoTick, device_name, resolve_devices,
};
use crate::remote::codec::MediaPacket;
use crate::remote::media::control::Control;
use crate::remote::media::hop::{Heard, Hop, Message, Picture};
use crate::remote::media::playout::Playout;
use crate::remote::media::queue::MediaQueue;
use crate::remote::media::voice::{PACKET_MS, SAMPLES, Voice as Encoder};
use crate::remote::media::{GRACE, KEEP, LOG_EVERY, LOST_AFTER, QUIC_PATIENCE, QUIC_SILENT, quic};
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{CallMedia, CallName, CallState, DeviceId, RemoteAccountId};
use crate::settings::DevicePreferences;

/// How long a server that UDP did not reach is not tried again: the next
/// call then has sound without waiting for it. Networks change, so not for
/// ever, and only in memory.
const UDP_MEMORY: Duration = Duration::from_secs(10 * 60);
/// How long this computer waits for the server past its own word that the
/// call is over.
const GRACE_HERE: Duration = GRACE.saturating_add(Duration::from_secs(2));
/// How often the server is told of a picture that it does not know is shown.
const SEEN_EVERY: Duration = Duration::from_millis(500);
/// How long pictures still on their way are let go after the peer stopped
/// its video, so the last of them does not read as a new beginning.
const HUSH: Duration = Duration::from_secs(1);
/// How often a keyframe is made at most for pictures let go on the way.
const RESYNC: Duration = Duration::from_millis(500);
/// Pictures waiting for the connection's task, which hands them to the
/// window.
const PICTURES: usize = 8;
/// Members of a group call whose tiles are known.
const TILES: usize = 256;
/// How often the devices are asked whether one went away.
const LOOK: Duration = Duration::from_secs(1);
/// Packets on the connection waiting for the call's task.
const ARRIVALS: usize = 256;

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
    /// The server is done with the call's media.
    Over { session: u64 },
    /// UDP does not reach the server, or not back.
    NoUdp { server: SocketAddr },
    /// Whose tile a group call's sender has.
    Tile {
        session: u64,
        sender: Jid,
        id: String,
    },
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
    /// Set once the call's task may start, right after the devices opened.
    studio: Option<video::Desk>,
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
    consent: Consent,
    /// The call as the window last heard of it.
    shown: Option<CallUpdate>,
    carrying: Option<Carrying>,
    /// When the peer's video last stopped, and when the server was last told
    /// that a sender's picture is here.
    stopped: Option<Instant>,
    seen: HashMap<Option<Jid>, Instant>,
    /// Which member's tile a sender's picture goes to.
    tiles: HashMap<Jid, String>,
}

struct Carrying {
    stream: u32,
    /// Closing it ends the task, which tells the server.
    arrivals: mpsc::Sender<Vec<u8>>,
    /// The media comes over QUIC.
    flowing: Arc<AtomicBool>,
}

impl Drop for Session {
    fn drop(&mut self) {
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
    /// The server UDP did not reach, and since when.
    no_udp: Option<(SocketAddr, Instant)>,
    /// When the connection was lost under the call, and the request that
    /// asks for it back.
    adrift: Option<Instant>,
    asked_back: Option<RequestId>,
    pictures_in: async_channel::Sender<(u64, VideoTick)>,
    /// Pictures for the window, with the session they are of.
    pub(super) pictures: async_channel::Receiver<(u64, VideoTick)>,
    /// Sound for the connection's task to send.
    pub(super) queue: Arc<MediaQueue>,
}

impl Voice {
    pub(super) fn new(
        told: mpsc::UnboundedSender<Told>,
        device: DeviceId,
        pinned: Fingerprint,
    ) -> Self {
        let (pictures_in, pictures) = async_channel::bounded(PICTURES);
        Self {
            told,
            device,
            pinned,
            preferred: DevicePreferences::default(),
            list: DeviceList::default(),
            session: None,
            next: 0,
            looked: Instant::now(),
            no_udp: None,
            adrift: None,
            asked_back: None,
            pictures_in,
            pictures,
            queue: Arc::default(),
        }
    }

    /// Opens the devices for the call `command` answers or places; it comes
    /// back from [`Self::ready`]. With `video` the camera opens too, if there
    /// is one. A call the devices were in before is over.
    pub(super) fn open(
        &mut self,
        account: RemoteAccountId,
        call: CallName,
        video: bool,
        command: Command,
    ) {
        self.next += 1;
        let id = self.next;
        self.settled();
        let consent = Consent::new(video);
        self.session = Some(Session {
            id,
            account,
            call,
            command: Some(command),
            request: None,
            devices: None,
            consent: consent.clone(),
            shown: None,
            carrying: None,
            stopped: None,
            seen: HashMap::new(),
            tiles: HashMap::new(),
        });
        let (told, preferred) = (self.told.clone(), self.preferred.clone());
        let pictures = self.pictures_in.clone();
        tokio::spawn(async move {
            // Listing and opening devices blocks, on some systems for
            // seconds.
            let opening = tokio::task::spawn_blocking(move || open_devices(&preferred, video));
            let Ok((list, mut devices)) = opening.await else {
                return;
            };
            if let Ok(devices) = &mut devices {
                let camera = devices.picked.camera.clone();
                devices.studio = Some(video::open(id, camera, video, consent, pictures).await);
            }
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

    /// The person asks something of the call on `account` that is this
    /// computer's to do first, whether or not the server then does its part.
    pub(super) fn person(&mut self, account: &RemoteAccountId, command: &Command) {
        let Some(session) = self
            .session
            .as_ref()
            .filter(|session| session.account == *account)
        else {
            return;
        };
        match command {
            Command::SetCallMuted(muted) => session.consent.set_muted(*muted),
            Command::SetCallCamera(on) => {
                session.consent.set_camera(*on);
                if !on
                    && let Some(studio) = session
                        .devices
                        .as_ref()
                        .and_then(|devices| devices.studio.as_ref())
                {
                    studio.ask(Ask::Off);
                }
            }
            _ => {}
        }
    }

    /// The person hung up the call on `account`: its devices close now. One
    /// that still waits for them is left to its command.
    pub(super) fn hung_up(&mut self, account: &RemoteAccountId) {
        self.session
            .take_if(|session| session.account == *account && session.command.is_none());
    }

    pub(super) fn forget(&mut self, account: &RemoteAccountId) {
        self.session.take_if(|session| session.account == *account);
    }

    /// The connection is gone. A call whose media still comes over QUIC goes
    /// on, for [`Self::back`] to ask for on the next one; any other is over.
    /// One that still waited for its devices was never asked for: its
    /// command, for the window to be told.
    pub(super) fn lost(&mut self) -> Option<(RemoteAccountId, Command)> {
        self.asked_back = None;
        if self.adrift.is_some() && self.session.is_some() {
            // The connection that was to take it back went as well.
            return None;
        }
        let flows = self
            .session
            .as_ref()
            .and_then(|session| session.carrying.as_ref())
            .is_some_and(|carrying| carrying.flowing.load(Ordering::SeqCst));
        if flows {
            log::info!("the connection was lost under a call, whose media goes on");
            self.adrift = Some(Instant::now());
            return None;
        }
        let mut session = self.session.take()?;
        let command = session.command.take()?;
        Some((session.account.clone(), command))
    }

    /// The account whose call goes on without a connection.
    pub(super) fn holds(&self) -> Option<&RemoteAccountId> {
        self.adrift?;
        self.session.as_ref().map(|session| &session.account)
    }

    /// When the call that goes on without a connection is over, unless the
    /// server took it back.
    pub(super) fn gives_up(&self) -> Option<Instant> {
        self.session.as_ref()?;
        Some(self.adrift? + GRACE_HERE)
    }

    /// There is a connection again: the call to ask for on it, as request
    /// `id`.
    pub(super) fn back(&mut self, id: RequestId) -> Option<(RemoteAccountId, u32)> {
        self.queue.reset();
        self.adrift?;
        let session = self.session.as_ref()?;
        let stream = session.carrying.as_ref()?.stream;
        self.asked_back = Some(id);
        Some((session.account.clone(), stream))
    }

    /// The server spoke of the call: it is on this connection now.
    pub(super) fn settled(&mut self) {
        self.adrift = None;
        self.asked_back = None;
    }

    /// Ends the call that went on without a connection, if request `id` was
    /// to ask for it back, or with `None` in any case: its account.
    pub(super) fn give_up(&mut self, id: Option<RequestId>) -> Option<RemoteAccountId> {
        self.adrift?;
        if id.is_some() && id != self.asked_back {
            return None;
        }
        self.settled();
        self.session.take().map(|session| session.account.clone())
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
        let Some(studio) = devices.studio.clone() else {
            return;
        };
        let known = |server: SocketAddr| {
            self.no_udp
                .is_some_and(|(known, since)| known == server && since.elapsed() < UDP_MEMORY)
        };
        let (arrivals, arriving) = mpsc::channel(ARRIVALS);
        let flowing = Arc::new(AtomicBool::new(false));
        let line = Line {
            session: session.id,
            told: self.told.clone(),
            studio,
            flowing: flowing.clone(),
            recorded: devices.recorded.clone(),
            consent: session.consent.clone(),
            played: devices.played.clone(),
            arriving,
            queue: self.queue.clone(),
            stream,
            quic: server
                .filter(|server| quic && !known(*server))
                .map(|server| {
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
        tokio::spawn(async move {
            let _ = told.send(match carry(line).await {
                Ending::Lost => Told::Lost { session: id },
                Ending::Over => Told::Over { session: id },
            });
        });
        session.carrying = Some(Carrying {
            stream,
            arrivals,
            flowing,
        });
    }

    /// UDP does not reach `server`, or not back.
    pub(super) fn without_udp(&mut self, server: SocketAddr) {
        self.no_udp = Some((server, Instant::now()));
    }

    /// Whose tile `sender`'s pictures go to.
    pub(super) fn tile(&mut self, id: u64, sender: Jid, tile: String) {
        if let Some(session) = self.session.as_mut().filter(|session| session.id == id)
            && session.tiles.len() < TILES
        {
            session.tiles.insert(sender, tile);
        }
    }

    /// A picture of session `id`, as the window is to hear of it. The peer's
    /// is only shown once the server, told that it is here, says the peer
    /// sends video: a picture still on its way when they stopped is not.
    pub(super) fn picture(&mut self, id: u64, tick: VideoTick) -> Option<(RemoteAccountId, Event)> {
        let session = self.session.as_mut().filter(|session| session.id == id)?;
        let shown = session.shown.as_ref()?;
        let (sender, from, image, showing) = match tick {
            VideoTick::Local(image) => {
                let event = Event::CallVideo {
                    local: Some(image),
                    remote: None,
                    from: None,
                };
                return Some((session.account.clone(), event));
            }
            VideoTick::Remote(image) => (None, None, image, shown.remote_video),
            VideoTick::RemoteFrom { sender, image } => {
                let tile = session.tiles.get(&sender).cloned();
                let showing = shown
                    .group
                    .iter()
                    .flat_map(|group| &group.participants)
                    .any(|person| person.video && Some(&person.id) == tile.as_ref());
                (Some(sender), tile, image, showing)
            }
            VideoTick::Lost | VideoTick::Seen(_) => return None,
        };
        if showing {
            let event = Event::CallVideo {
                local: None,
                remote: Some(image),
                from,
            };
            return Some((session.account.clone(), event));
        }
        let now = Instant::now();
        let hushed = session.stopped.is_some_and(|at| now < at + HUSH);
        if !hushed
            && session
                .seen
                .get(&sender)
                .is_none_or(|at| now >= *at + SEEN_EVERY)
            && let Some(studio) = session
                .devices
                .as_ref()
                .and_then(|devices| devices.studio.as_ref())
        {
            if session.seen.len() >= TILES {
                session.seen.clear();
            }
            studio.say(Said::Seen(sender.clone()));
            session.seen.insert(sender, now);
        }
        None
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
            if session.sending_video() > sending(update) {
                session.stopped = Some(Instant::now());
            }
            session.shown = Some(update.clone());
            self.settled();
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
                picked.camera.clone_from(&device);
                if let Some(studio) = &devices.studio {
                    studio.ask(Ask::Camera(device));
                }
                DeviceKind::Camera
            }
            _ => return None,
        };
        // The one picked is no longer the one that went away.
        picked.lost.retain(|lost| lost.kind != settled);
        session.redraw()
    }
}

/// How many people send video, as `update` has it.
fn sending(update: &CallUpdate) -> usize {
    let members = update
        .group
        .iter()
        .flat_map(|group| &group.participants)
        .filter(|person| person.video)
        .count();
    members + usize::from(update.remote_video)
}

impl Session {
    fn sending_video(&self) -> usize {
        self.shown.as_ref().map_or(0, sending)
    }

    fn dress(&self, update: &mut CallUpdate) {
        update.muted |= self.consent.muted();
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
/// there. The camera is only looked for, and only for a call with `video`.
fn open_devices(
    preferred: &DevicePreferences,
    video: bool,
) -> (DeviceList, Result<Box<Devices>, &'static str>) {
    let list = machine_devices();
    let looked_for = preferred.camera.clone().filter(|_| video && !cfg!(test));
    let looked = looked_for.is_some();
    let mut resolved = resolve_devices(
        &list,
        preferred.microphone.clone(),
        preferred.speaker.clone(),
        looked_for,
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
            camera: if looked {
                resolved.camera
            } else {
                preferred.camera.clone()
            },
            speaker_muted: false,
            lost: resolved.lost_devices,
        },
        studio: None,
    };
    (list, Ok(Box::new(devices)))
}

/// The call `command` answers or places, as this desktop's connection names
/// it to the server, with `ringing` the one the window shows, and whether it
/// has video. `None` for a command that needs no devices.
pub(super) fn call_of(
    command: &Command,
    ringing: Option<(CallName, bool)>,
) -> Option<(CallName, bool)> {
    match command {
        Command::AnswerCall => ringing,
        Command::StartCall {
            video, generation, ..
        }
        | Command::JoinCallLink {
            video, generation, ..
        } => Some((CallName::Desktop(*generation), *video)),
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
        } => Some(calls::not_placed(chat.clone(), *video, *generation, false)),
        Command::JoinCallLink {
            video, generation, ..
        } => Some(calls::not_placed(String::new(), *video, *generation, true)),
        _ => None,
    }
}

/// What one call's media goes between.
pub(super) struct Line {
    pub(super) session: u64,
    pub(super) told: mpsc::UnboundedSender<Told>,
    /// The microphone's frames, 60 ms each.
    pub(super) recorded: async_channel::Receiver<Vec<i16>>,
    /// Whether they may leave this computer.
    pub(super) consent: Consent,
    /// The speaker's, 20 ms each.
    pub(super) played: async_channel::Sender<Vec<i16>>,
    /// The camera and the pictures.
    pub(super) studio: video::Desk,
    /// Whether the media comes over QUIC, for [`Voice::lost`].
    pub(super) flowing: Arc<AtomicBool>,
    /// Packets that came on the connection.
    pub(super) arriving: mpsc::Receiver<Vec<u8>>,
    /// Packets for the connection to send.
    pub(super) queue: Arc<MediaQueue>,
    pub(super) stream: u32,
    /// Where QUIC goes, and what it shows, if it is worth trying.
    pub(super) quic: Option<(SocketAddr, Fingerprint, quic::Ticket)>,
}

/// How a call's media ended here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ending {
    /// The server is done with the call, or this computer is.
    Over,
    /// The server went silent.
    Lost,
}

/// Carries one call's media between this computer's devices and the server.
pub(super) async fn carry(mut line: Line) -> Ending {
    let (Ok(mut encoder), Ok(mut playout)) = (Encoder::new(), Playout::new()) else {
        log::warn!("Opus did not start; a call has no sound");
        return Ending::Lost;
    };
    let mut hop = Hop::new(line.queue.clone(), line.stream);
    let server = line.quic.as_ref().map(|(server, _, _)| *server);
    if let Some((server, pinned, ticket)) = &line.quic {
        let dialing = tokio::time::timeout(QUIC_PATIENCE, quic::dial(*server, *pinned, ticket));
        tokio::pin!(dialing);
        let dialed = loop {
            tokio::select! {
                dialed = &mut dialing => break dialed.ok().flatten(),
                arrived = line.arriving.recv() => if arrived.is_none() {
                    return Ending::Over;
                }
            }
        };
        match dialed {
            Some(link) => hop.use_quic(link),
            None => {
                let _ = line.told.send(Told::NoUdp { server: *server });
            }
        }
    }
    if hop.is_quic() {
        log::info!("a call's media goes over QUIC");
    } else {
        log::info!("a call's media goes over the server's connection");
        hop.use_connection();
    }
    // Says which way the media goes, before there is any.
    hop.tick();
    let mut slice = tokio::time::interval(Duration::from_millis(u64::from(PACKET_MS)));
    slice.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keep = tokio::time::interval(KEEP);
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut logged = Instant::now();
    let mut resynced: Option<Instant> = None;
    let mut let_go = false;
    let ending = loop {
        line.flowing.store(
            hop.is_quic() && hop.silent() < QUIC_SILENT,
            Ordering::SeqCst,
        );
        let ends = line.studio.ends.borrow().clone();
        // What the camera makes is taken only while it can go: held up here
        // it holds up the camera's thread, which then sends afresh.
        let room = hop.room();
        let filmed = async {
            let frame = match ends.as_ref().filter(|_| room) {
                Some(ends) => ends.camera.recv().await.ok(),
                None => None,
            };
            match frame {
                Some(frame) => frame,
                None => std::future::pending().await,
            }
        };
        let heard = tokio::select! {
            frame = filmed => {
                hop.picture(Picture {
                    source: line.studio.source.load(Ordering::SeqCst),
                    timestamp: frame.timestamp,
                    age: frames::age(&frame),
                    keyframe: crate::call_diag::has_idr(&frame.data),
                    orientation: 0,
                    sender: None,
                    data: frame.data,
                });
                continue;
            }
            frame = line.recorded.recv() => {
                let Ok(frame) = frame else {
                    break Ending::Over;
                };
                if line.consent.muted() {
                    continue;
                }
                let now = hop.clock();
                let count = frame.len() / SAMPLES;
                for (index, samples) in frame.as_chunks::<SAMPLES>().0.iter().enumerate() {
                    let behind = (count - 1 - index) as u32 * PACKET_MS;
                    if let Some(sound) = encoder.packet(samples, now.saturating_sub(behind)) {
                        hop.sound(sound);
                    }
                }
                continue;
            }
            _ = slice.tick() => {
                if let Some(samples) = playout.tick(Instant::now()) {
                    let _ = line.played.try_send(samples);
                }
                let_go |= hop.take_dropped() > 0;
                if let_go && resynced.is_none_or(|at| at.elapsed() >= RESYNC) {
                    let_go = false;
                    resynced = Some(Instant::now());
                    line.studio.ask(Ask::Way { dropped: true, queued: None });
                }
                continue;
            }
            said = line.studio.said.recv() => {
                match said {
                    Ok(Said::Have(have)) => hop.tell(&Control::Have(have)),
                    Ok(Said::Undecodable) => hop.tell(&Control::Undecodable),
                    Ok(Said::Seen(sender)) => {
                        hop.tell(&Control::Seen(sender.as_ref().map(frames::sender_text)));
                    }
                    Err(_) => break Ending::Over,
                }
                continue;
            }
            heard = hop.next() => {
                match heard {
                    // Said here or by the first packet on the connection,
                    // whichever comes first.
                    Heard::Gone { moved: true } => {
                        log::info!("the server hears nothing over a call's QUIC; its media moves");
                        moved(&mut hop, server, &line.told);
                        continue;
                    }
                    Heard::Gone { moved: false } => {
                        log::info!("a call's QUIC connection was lost; its media moves");
                        hop.use_connection();
                        hop.tick();
                        continue;
                    }
                    _ => {}
                }
                heard
            }
            arrived = line.arriving.recv() => match arrived {
                Some(bytes) => {
                    if hop.is_quic() {
                        // The server would not send it here if it heard this
                        // end over QUIC.
                        log::info!("the server hears nothing over a call's QUIC; its media moves");
                        moved(&mut hop, server, &line.told);
                    }
                    hop.carried(&bytes)
                }
                None => break Ending::Over,
            },
            _ = keep.tick() => {
                if hop.silent() >= LOST_AFTER {
                    break Ending::Lost;
                }
                if hop.is_quic() && hop.silent() >= QUIC_SILENT {
                    log::info!("nothing arrives over a call's QUIC; its media moves");
                    moved(&mut hop, server, &line.told);
                }
                hop.tick();
                line.studio.ask(Ask::Way { dropped: false, queued: hop.take_queued() });
                if logged.elapsed() >= LOG_EVERY {
                    logged = Instant::now();
                    log::info!("[CALL] {}", describe(&hop, &playout));
                }
                continue;
            }
        };
        match heard {
            Heard::Sound(sound) => playout.push(sound, Instant::now()),
            Heard::Pictures(units) => {
                let Some(Ends { decoder, .. }) = &ends else {
                    continue;
                };
                for unit in units {
                    let sender = unit.sender.and_then(|sender| sender.parse().ok());
                    let _ = decoder.try_send(frames::peer_frame(
                        unit.data,
                        unit.timestamp,
                        unit.keyframe,
                        unit.orientation,
                        sender,
                    ));
                }
            }
            Heard::Message(message) => match *message {
                Message(Control::Want(want)) => line.studio.ask(Ask::Want(want)),
                Message(Control::Signal(EngineSignal::Tile { sender, id })) => {
                    if let Ok(sender) = sender.parse() {
                        let _ = line.told.send(Told::Tile {
                            session: line.session,
                            sender,
                            id,
                        });
                    }
                }
                Message(Control::Signal(signal)) => line.studio.ask(Ask::Signal(signal)),
                Message(Control::Keyframe { behind }) => {
                    line.studio.ask(Ask::Keyframe { behind });
                }
                // Not the server's to say.
                Message(Control::Have(_) | Control::Seen(_) | Control::Undecodable) => {}
            },
            Heard::End => break Ending::Over,
            Heard::Nothing | Heard::Gone { .. } => {}
        }
    };
    line.flowing.store(false, Ordering::SeqCst);
    let numbers = describe(&hop, &playout);
    hop.end();
    log::info!(
        "[CALL] a call's media ended after {} s: {numbers}",
        hop.age().as_secs()
    );
    ending
}

/// QUIC works one way at most: the call goes on over the connection, and the
/// next ones do not try it for a while.
fn moved(hop: &mut Hop, server: Option<SocketAddr>, told: &mpsc::UnboundedSender<Told>) {
    if let Some(server) = server {
        let _ = told.send(Told::NoUdp { server });
    }
    hop.use_connection();
    hop.tick();
}

/// A call's numbers for the log.
fn describe(hop: &Hop, playout: &Playout) -> String {
    let heard = playout.counts();
    format!(
        "hop end=desktop {} speaker_concealed={} speaker_late={} speaker_shed={} \
         speaker_holds={}",
        hop.describe(),
        heard.concealed,
        heard.late,
        heard.shed,
        playout.target()
    )
}
