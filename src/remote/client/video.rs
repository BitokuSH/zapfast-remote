//! The desktop's camera and pictures of a call on a server account (ADR-010,
//! step 6.4).
//!
//! The pipeline is a local call's ([`VideoPipeline`]): its camera, its
//! encoder and rate control, its decoder on a thread of its own. Only what
//! is on either side of it differs: the encoded pictures go to the server and
//! the peer's come from there. Opening a camera takes time, so a task of its
//! own owns the pipeline ([`Studio`]) and the call's sound never waits for
//! it. The call's task ([`voice::carry`](super::voice::carry)) hands it what
//! the server says and passes on its answers.
//!
//! The camera is the person's to turn on: the server asks for it, and gets it
//! only in a call the person took as a video call or after they pressed the
//! camera button, and no longer once they turned it off ([`Consent`]).
//!
//! The rate follows the whole way to the peer. The engine's reports say how
//! the peer receives, as in a local call; what the way to the server lets go
//! counts as frames the engine did not take, and pictures that stand in a
//! queue there cut the rate as a longer round trip to the peer does
//! ([`Ask::Way`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::calls::frames::{Jid, TimedVideoFrame, VideoFrame};
use crate::calls::signals::EngineSignal;
use crate::calls::{VideoPipeline, VideoTick};
use crate::remote::media::LOG_EVERY;
use crate::remote::media::control::{Have, Want, reason};

/// How often a camera is looked at for having stopped by itself.
const LOOK: Duration = Duration::from_millis(500);

/// What the person allows of a call's microphone and camera on this computer,
/// whatever the server says. Cloning shares it.
#[derive(Clone, Debug, Default)]
pub(super) struct Consent {
    camera: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
}

impl Consent {
    /// A call taken with its camera on, or without.
    pub(super) fn new(camera: bool) -> Self {
        let consent = Self::default();
        consent.set_camera(camera);
        consent
    }

    pub(super) fn set_camera(&self, on: bool) {
        self.camera.store(on, Ordering::SeqCst);
    }

    pub(super) fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::SeqCst);
    }

    pub(super) fn camera(&self) -> bool {
        self.camera.load(Ordering::SeqCst)
    }

    pub(super) fn muted(&self) -> bool {
        self.muted.load(Ordering::SeqCst)
    }
}

/// For the studio.
pub(super) enum Ask {
    /// The person turned the camera off: at once, not when the server says.
    Off,
    /// The server wants something of the camera.
    Want(Want),
    /// The person picked another camera.
    Camera(Option<String>),
    Signal(EngineSignal),
    /// The next picture sent must be one the other side can start from.
    /// `behind` when that is because the engine could not keep up.
    Keyframe {
        behind: bool,
    },
    /// What the way to the server did since the last time: whether pictures
    /// were let go on it, and how long they stand in its queue.
    Way {
        dropped: bool,
        queued: Option<Duration>,
    },
}

/// From the studio, for the call's task.
pub(super) enum Said {
    /// What became of a want, or of the camera later.
    Have(Have),
    /// The peer's picture cannot be decoded.
    Undecodable,
    /// The peer's picture is here, or on a group call this member's.
    Seen(Option<Jid>),
}

/// What the call's task moves pictures between.
#[derive(Clone)]
pub(super) struct Ends {
    pub(super) camera: async_channel::Receiver<TimedVideoFrame>,
    pub(super) decoder: async_channel::Sender<VideoFrame>,
}

/// The two ends of a call's studio.
#[derive(Clone)]
pub(super) struct Desk {
    asks: mpsc::UnboundedSender<Ask>,
    saying: async_channel::Sender<Said>,
    pub(super) said: async_channel::Receiver<Said>,
    /// The ends while the call has video, and which camera sends.
    pub(super) ends: tokio::sync::watch::Receiver<Option<Ends>>,
    pub(super) source: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

impl Desk {
    pub(super) fn ask(&self, ask: Ask) {
        let _ = self.asks.send(ask);
    }

    /// Something for the server.
    pub(super) fn say(&self, said: Said) {
        let _ = self.saying.try_send(said);
    }
}

struct Studio {
    asks: mpsc::UnboundedReceiver<Ask>,
    said: async_channel::Sender<Said>,
    ends: tokio::sync::watch::Sender<Option<Ends>>,
    source: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// Pictures for the window. The newest are let go when it is behind.
    pictures: async_channel::Sender<(u64, VideoTick)>,
    session: u64,
    camera: Option<String>,
    consent: Consent,
    pipe: Option<VideoPipeline>,
    ticks: Option<async_channel::Receiver<VideoTick>>,
    /// The last want carried out, and what was said to it.
    done: Option<Have>,
    /// The camera was running when last looked at.
    running: bool,
    active: bool,
    fec: u64,
    undecodable: Option<Instant>,
}

/// Opens a call's studio, with `video` its camera at once: the future is
/// done when that runs, or is known not to. A computer without a camera
/// still sees the peer.
pub(super) async fn open(
    session: u64,
    camera: Option<String>,
    video: bool,
    consent: Consent,
    pictures: async_channel::Sender<(u64, VideoTick)>,
) -> Desk {
    let (ask, asks) = mpsc::unbounded_channel();
    let (said, saying) = async_channel::unbounded();
    let (ends, watched) = tokio::sync::watch::channel(None);
    let source = std::sync::Arc::default();
    let mut studio = Studio {
        asks,
        said: said.clone(),
        ends,
        source: std::sync::Arc::clone(&source),
        pictures,
        session,
        camera,
        consent,
        pipe: None,
        ticks: None,
        done: None,
        running: false,
        active: false,
        fec: 0,
        undecodable: None,
    };
    if video && let Err(error) = studio.start().await {
        log::warn!("[CALL] the camera's direction did not start: {error}");
    }
    tokio::spawn(studio.run());
    Desk {
        asks: ask,
        saying: said,
        said: saying,
        ends: watched,
        source,
    }
}

impl Studio {
    async fn run(mut self) {
        let mut look = tokio::time::interval(LOOK);
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut logged = Instant::now();
        loop {
            let tick = async {
                match &self.ticks {
                    Some(ticks) => ticks.recv().await.ok(),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                ask = self.asks.recv() => match ask {
                    Some(ask) => self.ask(ask).await,
                    None => break,
                },
                tick = tick => match tick {
                    Some(tick) => self.tick(tick),
                    None => self.ticks = None,
                },
                _ = look.tick() => {
                    self.look();
                    if logged.elapsed() >= LOG_EVERY {
                        logged = Instant::now();
                        if let Some(pipe) = &self.pipe {
                            pipe.log_send("", "heartbeat", 0, self.fec);
                        }
                    }
                }
            }
        }
        if let Some(pipe) = &self.pipe {
            pipe.log_send("", "end", 0, self.fec);
        }
        self.stop();
    }

    /// Lets the camera go, which waits for its driver.
    fn stop(&mut self) {
        self.ends.send_replace(None);
        self.ticks = None;
        self.running = false;
        if let Some(mut pipe) = self.pipe.take() {
            tokio::task::spawn_blocking(move || pipe.shutdown());
        }
    }

    /// Starts the camera and the decoder. Fails only without a decoder or a
    /// thread; a camera that does not open leaves the peer's pictures.
    async fn start(&mut self) -> anyhow::Result<()> {
        let (pipe, ticks) = if self.consent.camera() {
            VideoPipeline::start(self.camera.clone(), "").await?
        } else {
            VideoPipeline::watching("")?
        };
        self.next_source();
        self.running = pipe.camera_running();
        self.ends.send_replace(Some(Ends {
            camera: pipe.camera_frames(),
            decoder: pipe.decoder(),
        }));
        self.ticks = Some(ticks);
        self.pipe = Some(pipe);
        Ok(())
    }

    /// The camera's pictures are another's from here on.
    fn next_source(&self) {
        self.source
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Turns the camera on, in a pipeline that has none running or another.
    /// The peer's pictures go on to the window meanwhile.
    async fn resume(&mut self) -> anyhow::Result<()> {
        self.next_source();
        let Some(mut pipe) = self.pipe.take() else {
            return self.start().await;
        };
        let camera = self.camera.clone();
        let resumed = {
            let resuming = pipe.resume_camera(camera);
            tokio::pin!(resuming);
            loop {
                let tick = async {
                    match &self.ticks {
                        Some(ticks) => ticks.recv().await.ok(),
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    resumed = &mut resuming => break resumed,
                    Some(tick) = tick => self.tick(tick),
                }
            }
        };
        self.running = pipe.camera_running();
        self.pipe = Some(pipe);
        resumed
    }

    async fn ask(&mut self, ask: Ask) {
        match ask {
            Ask::Want(want) => self.want(want).await,
            Ask::Off => self.pause().await,
            Ask::Camera(camera) => {
                self.camera = camera;
                if self.running
                    && let Err(error) = self.resume().await
                {
                    log::warn!("[CALL] the camera picked did not start: {error}");
                    self.stopped();
                }
            }
            Ask::Signal(signal) => {
                match &signal {
                    EngineSignal::BecameActive => self.active = true,
                    EngineSignal::FecSent { bytes } => self.fec = *bytes,
                    // Counted here as the frames are let go.
                    EngineSignal::Heartbeat { active } => {
                        self.active = *active;
                        return;
                    }
                    _ => {}
                }
                if let Some(pipe) = &mut self.pipe {
                    pipe.signal("", signal);
                }
            }
            Ask::Keyframe { behind } => {
                if let Some(pipe) = &mut self.pipe {
                    if behind {
                        pipe.let_go();
                    }
                    pipe.force_keyframe();
                }
            }
            Ask::Way { dropped, queued } => {
                if let Some(pipe) = &mut self.pipe {
                    if dropped {
                        pipe.let_go();
                        pipe.force_keyframe();
                    }
                    pipe.on_way(queued, self.active);
                }
            }
        }
    }

    /// Lets the camera go; the peer's pictures go on.
    async fn pause(&mut self) {
        if let Some(mut pipe) = self.pipe.take() {
            self.pipe = tokio::task::spawn_blocking(move || {
                pipe.pause_camera();
                pipe
            })
            .await
            .ok();
        }
        self.running = false;
    }

    async fn want(&mut self, want: Want) {
        if let Some(done) = self.done.as_ref().filter(|done| done.id == want.id) {
            // Asked again: the answer was lost.
            let _ = self.said.try_send(Said::Have(done.clone()));
            return;
        }
        // One from before the last is nobody's wish any more.
        if self.done.as_ref().is_some_and(|done| done.id > want.id) {
            return;
        }
        let first = self.done.is_none();
        let camera = want.camera && self.consent.camera();
        if want.camera && !camera {
            log::warn!("[CALL] the server asked for a camera nobody turned on; it stays off");
        }
        let mut refused = None;
        if !want.video {
            self.stop();
        } else if !camera {
            if self.pipe.is_none()
                && let Err(error) = self.start().await
            {
                log::warn!("[CALL] the peer's pictures cannot be shown: {error}");
            }
            self.pause().await;
        } else if self.pipe.is_none() {
            refused = self.start().await.err();
        } else if !first {
            // The first is for the camera the call opened before it was
            // asked for, or found not to be there.
            refused = self.resume().await.err();
        }
        let have = Have {
            id: want.id,
            camera: self.running,
            refused: refused.map(|error| reason(&error.to_string())),
        };
        self.done = Some(have.clone());
        let _ = self.said.try_send(Said::Have(have));
    }

    /// Whether a camera that ran stopped by itself.
    fn look(&mut self) {
        let running = self
            .pipe
            .as_ref()
            .is_some_and(VideoPipeline::camera_running);
        if self.running && !running {
            self.stopped();
        }
    }

    fn stopped(&mut self) {
        self.running = false;
        if let Some(done) = &mut self.done {
            done.camera = false;
            let _ = self.said.try_send(Said::Have(done.clone()));
        }
    }

    fn tick(&mut self, tick: VideoTick) {
        if matches!(tick, VideoTick::Lost) {
            // Each picture that cannot be decoded says so.
            let now = Instant::now();
            if self.undecodable.is_none_or(|at| now >= at + LOOK) {
                self.undecodable = Some(now);
                let _ = self.said.try_send(Said::Undecodable);
            }
            return;
        }
        let _ = self.pictures.try_send((self.session, tick));
    }
}
