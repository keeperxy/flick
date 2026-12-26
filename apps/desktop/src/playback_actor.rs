//! UI-safe player control. The native !Send player is constructed, used and
//! destroyed on one owned worker; only owned messages cross that boundary.

use crate::playback::{
    EndReason, OperationId, OperationResult, PlaybackSnapshot, Player, PlayerEvent, RenderedFrames,
    StreamOpener, VideoLayer,
};
use crate::player_prefs::{AudioEffects, PlayerPreferences};
use crate::{bluray_nav, bluray_player, dvd_nav, dvd_player};
use anyhow::{Result, anyhow, ensure};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

const COMMAND_LIMIT: usize = 64;
const NO_GENERATION: u64 = u64::MAX;
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
// A recovery deadline, not a delay or evidence that a seek succeeded. Some
// demuxers silently reject a seek without producing PLAYBACK_RESTART.
pub(crate) const SEEK_RECOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const SEEK_POSITION_TOLERANCE: f64 = 0.05;
type StopReply = oneshot::Sender<std::result::Result<(), String>>;
type SeekReply = oneshot::Sender<SeekOutcome>;
pub type FramesReady = oneshot::Receiver<std::result::Result<RenderedFrames, String>>;

/// Result of a natively confirmed seek requested via [`PlayerProxy::seek_confirmed`].
#[derive(Clone, Debug, PartialEq)]
pub enum SeekOutcome {
    /// The playback engine confirmed arrival at this position.
    Confirmed(f64),
    /// The seek failed, timed out, was superseded, or the source changed before confirmation.
    Failed {
        error: String,
        position: Option<f64>,
    },
}

enum Work {
    Load(
        String,
        #[cfg(target_os = "macos")] Option<crate::capture_mac::Device>,
    ),
    LoadDvd(Arc<dvd_nav::Navigator>),
    LoadBluray(Arc<bluray_nav::Navigator>),
    /// The file to play after the loaded one without a gap, or none.
    Next(Option<String>),
    Command(Vec<String>),
    Property(String, String, bool),
    Seek(f64, bool, Option<SeekReply>),
    Stop(StopReply),
}

impl Work {
    fn load(source: String) -> Self {
        Self::Load(
            source,
            #[cfg(target_os = "macos")]
            None,
        )
    }
}

struct Job {
    request: u64,
    work: Work,
}

#[derive(Default)]
struct Queue {
    work: VecDeque<Job>,
    target: (u32, u32),
    stopped: bool,
}

impl Queue {
    fn push(&mut self, job: Job) -> Result<()> {
        ensure!(!self.stopped, "Playback is no longer running");
        let replace = self.work.back().is_some_and(|old| {
            match (&old.work, &job.work) {
                // Only adjacent loads may supersede one another. Never remove
                // a load across a property, command, seek or stop barrier.
                (
                    Work::Load(..) | Work::LoadDvd(_) | Work::LoadBluray(_),
                    Work::Load(..) | Work::LoadDvd(_) | Work::LoadBluray(_),
                )
                | (Work::Next(_), Work::Next(_)) => true,
                (Work::Seek(..), Work::Seek(..)) => old.request == job.request,
                (
                    Work::Property(old_name, _, old_optional),
                    Work::Property(new_name, _, new_optional),
                ) => {
                    old.request == job.request
                        && old_name == new_name
                        && old_optional == new_optional
                }
                _ => false,
            }
        });
        // Reserve one extra slot for a deletion barrier, even under saturation.
        let limit = COMMAND_LIMIT + usize::from(matches!(job.work, Work::Stop(_)));
        ensure!(
            replace || self.work.len() < limit,
            "Playback is busy; try again shortly"
        );
        if replace
            && let Some(old) = self.work.pop_back()
            && let Work::Seek(_, _, Some(reply)) = old.work
        {
            let _ = reply.send(SeekOutcome::Failed {
                error: "Seek superseded".into(),
                position: None,
            });
        }
        self.work.push_back(job);
        Ok(())
    }

    fn close(&mut self, reason: &str) {
        self.stopped = true;
        self.target = (0, 0);
        for job in self.work.drain(..) {
            match job.work {
                Work::Stop(reply) => {
                    let _ = reply.send(Err(reason.to_owned()));
                }
                Work::Seek(_, _, Some(reply)) => {
                    let _ = reply.send(SeekOutcome::Failed {
                        error: reason.to_owned(),
                        position: None,
                    });
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Facts {
    hardware_decoder: Option<String>,
    dropped_frames: Option<u64>,
    media: Vec<(&'static str, String)>,
    audio_devices: (Vec<crate::playback::AudioDevice>, String),
    display_size: Option<(u32, u32)>,
}

struct Event {
    // Startup/worker failures have no file generation and survive replacement.
    request: Option<u64>,
    event: PlayerEvent,
}

struct State {
    queue: Queue,
    snapshot: PlaybackSnapshot,
    facts: Facts,
    dvd: Option<dvd_player::View>,
    bluray: Option<bluray_player::View>,
    events: VecDeque<Event>,
    requested: u64,
    accepted_generation: u64,
    revision: u64,
    /// Video is presented on the GPU, where libmpv's own rotation and
    /// picture adjustments work.
    gpu: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            queue: Queue::default(),
            snapshot: PlaybackSnapshot::default(),
            facts: Facts::default(),
            dvd: None,
            bluray: None,
            events: VecDeque::new(),
            requested: 0,
            accepted_generation: NO_GENERATION,
            revision: 0,
            gpu: false,
        }
    }
}

impl State {
    fn reset_media(&mut self) {
        let (volume, muted, speed) = (
            self.snapshot.volume,
            self.snapshot.muted,
            self.snapshot.speed,
        );
        self.snapshot = PlaybackSnapshot {
            volume,
            muted,
            speed,
            ..PlaybackSnapshot::default()
        };
        self.facts = Facts {
            audio_devices: std::mem::take(&mut self.facts.audio_devices),
            ..Facts::default()
        };
        self.dvd = None;
        self.bluray = None;
        self.accepted_generation = NO_GENERATION;
    }

    fn transition(&mut self, work: Work) -> Result<()> {
        let request = self
            .requested
            .checked_add(1)
            .ok_or_else(|| anyhow!("Playback request limit reached"))?;
        self.queue.push(Job { request, work })?;
        self.requested = request;
        self.revision = self.revision.wrapping_add(1);
        self.queue.target = (0, 0);
        self.reset_media();
        self.events.retain(|event| event.request.is_none());
        Ok(())
    }

    fn send(&mut self, work: Work) -> Result<()> {
        self.queue.push(Job {
            request: self.requested,
            work,
        })?;
        // Admission and the optimistic UI cache update share one lock. The
        // worker cannot publish between them or overwrite a newer admission.
        match &self.queue.work.back().expect("admitted job").work {
            Work::Command(args) if args == &["cycle", "pause"] => {
                self.snapshot.paused = !self.snapshot.paused;
            }
            // Delay steps add to the shown value, so repeated keys before
            // the next native observation each count.
            Work::Command(args)
                if args.len() == 3
                    && args[0] == "add"
                    && matches!(args[1].as_str(), "audio-delay" | "sub-delay") =>
            {
                if let Ok(step) = args[2].parse::<f64>()
                    && step.is_finite()
                {
                    let delay = if args[1] == "audio-delay" {
                        &mut self.snapshot.audio_delay
                    } else {
                        &mut self.snapshot.sub_delay
                    };
                    *delay += step;
                }
            }
            Work::Property(name, value, _) => match name.as_str() {
                "audio-delay" | "sub-delay" => {
                    if let Ok(value) = value.parse::<f64>()
                        && value.is_finite()
                    {
                        if name == "audio-delay" {
                            self.snapshot.audio_delay = value;
                        } else {
                            self.snapshot.sub_delay = value;
                        }
                    }
                }
                "loop-file" => self.snapshot.loop_file = crate::playback::looping(Some(value)),
                "secondary-sid" => self.snapshot.secondary_sid = value.parse().ok(),
                "pause" if matches!(value.as_str(), "yes" | "no") => {
                    self.snapshot.paused = value == "yes"
                }
                "mute" if matches!(value.as_str(), "yes" | "no") => {
                    self.snapshot.muted = value == "yes"
                }
                "volume" | "speed" => {
                    if let Ok(value) = value.parse::<f64>()
                        && value.is_finite()
                    {
                        if name == "volume" {
                            self.snapshot.volume = value;
                        } else {
                            self.snapshot.speed = value;
                        }
                    }
                }
                _ => {}
            },
            Work::Seek(seconds, _, None) => self.snapshot.position = *seconds,
            _ => {}
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn event(&mut self, request: Option<u64>, event: PlayerEvent) {
        if request.is_some_and(|request| request != self.requested) {
            return;
        }
        if self.events.len() >= COMMAND_LIMIT {
            self.events.pop_front();
        }
        self.events.push_back(Event { request, event });
    }

    fn publish(&mut self, request: u64, revision: u64, snapshot: PlaybackSnapshot) -> bool {
        if !self.queue.stopped
            && request == self.requested
            && revision == self.revision
            && self.queue.work.is_empty()
        {
            self.snapshot = snapshot;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn finish(&self, error: Option<String>) {
        let mut state = self.lock();
        let reason = error.as_deref().unwrap_or("Playback is no longer running");
        state.queue.close(reason);
        state.reset_media();
        if let Some(error) = error {
            state.event(None, PlayerEvent::Failed(error));
        }
        self.wake.notify_all();
    }
}

pub struct PlayerProxy {
    shared: Arc<Shared>,
    worker: Option<thread::JoinHandle<()>>,
    /// AVFoundation, for videos it plays as they are; see `av_engine`.
    native: crate::av_engine::Native,
}

impl PlayerProxy {
    /// Starts the player. With a `layer`, video is presented on it by the
    /// GPU where the platform allows; see [`Player::render_in_background`].
    pub fn start(
        opener: Arc<StreamOpener>,
        layer: Option<Arc<VideoLayer>>,
    ) -> Result<(Self, FramesReady)> {
        let shared = Arc::new(Shared::default());
        let native = crate::av_engine::Native::new(layer.clone());
        let (ready, frames) = oneshot::channel();
        let worker_shared = shared.clone();
        let worker = thread::Builder::new()
            .name("flick-player-control".into())
            .spawn(move || {
                // Unwinding still destroys the native player on this worker and
                // closes queued deletion acknowledgements with an explicit error.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(worker_shared.clone(), opener, layer, ready)
                }));
                let error = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(format!("Playback is unavailable. {error:#}")),
                    Err(_) => Some("Playback worker failed unexpectedly".into()),
                };
                worker_shared.finish(error);
            })?;
        Ok((
            Self {
                shared,
                worker: Some(worker),
                native,
            },
            frames,
        ))
    }

    fn send(&self, work: Work) -> Result<()> {
        self.shared.lock().send(work)?;
        self.shared.wake.notify_one();
        Ok(())
    }

    pub fn load(&self, source: &str) -> Result<()> {
        ensure!(
            !source.is_empty() && !source.contains('\0'),
            "Invalid video source"
        );
        self.native.close();
        self.shared
            .lock()
            .transition(Work::load(source.to_owned()))?;
        self.shared.wake.notify_one();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn load_capture(&self, source: &str, device: crate::capture_mac::Device) -> Result<()> {
        self.native.close();
        self.shared
            .lock()
            .transition(Work::Load(source.to_owned(), Some(device)))?;
        self.shared.wake.notify_one();
        Ok(())
    }

    pub fn load_dvd(&self, disc: dvd_nav::Navigator) -> Result<()> {
        self.native.close();
        self.shared
            .lock()
            .transition(Work::LoadDvd(Arc::new(disc)))?;
        self.shared.wake.notify_one();
        Ok(())
    }

    pub fn dvd(&self) -> Option<dvd_player::View> {
        self.shared.lock().dvd.clone()
    }

    pub fn load_bluray(&self, disc: bluray_nav::Navigator) -> Result<()> {
        self.native.close();
        self.shared
            .lock()
            .transition(Work::LoadBluray(Arc::new(disc)))?;
        self.shared.wake.notify_one();
        Ok(())
    }

    pub fn bluray(&self) -> Option<bluray_player::View> {
        self.shared.lock().bluray.clone()
    }

    /// Whether AVFoundation can play `path` as Flick needs; see `av_engine`.
    pub fn native_can_play(&self, path: &std::path::Path) -> bool {
        self.native.can_play(path)
    }

    /// Plays `path` through AVFoundation, with libmpv's file unloaded and
    /// its volume, mute, and speed carried over.
    pub fn load_native(
        &self,
        path: &std::path::Path,
        preferences: &PlayerPreferences,
    ) -> Result<()> {
        let from = self.snapshot();
        {
            let mut state = self.shared.lock();
            state.transition(Work::Command(vec!["stop".into()]))?;
        }
        self.shared.wake.notify_one();
        self.native.open(path, &from, preferences)
    }

    /// Has AVFoundation draw the picture using layer geometry and Core Image.
    pub fn set_native_picture(
        &self,
        geometry: crate::video_geometry::Geometry,
        filters: Option<Vec<crate::video_adjust::LayerFilter>>,
    ) {
        self.native.set_picture(geometry, filters);
    }

    pub fn place_native_picture(&self, scale: f32) {
        self.native.place(scale);
    }

    pub fn native_video_geometry(
        &self,
    ) -> Option<(
        crate::video_geometry::VideoSize,
        crate::video_geometry::Geometry,
    )> {
        self.native.video_geometry()
    }

    /// Mirrors the full filter chain to libmpv, including when AVPlayer
    /// can apply the built-in filters itself.
    pub fn set_audio_filters(&self, chain: &str, effects: Option<AudioEffects>) -> Result<()> {
        ensure!(!chain.contains('\0'), "Invalid playback property");
        self.send(Work::Property("af".into(), chain.to_owned(), false))?;
        self.native.set_audio_effects(effects);
        Ok(())
    }

    /// AVFoundation's player object while it plays the file.
    #[cfg(target_os = "macos")]
    pub fn native_player_object(&self) -> Option<usize> {
        self.native.player_object()
    }

    /// True once, when AVFoundation's first picture is shown.
    pub fn take_native_picture(&self) -> bool {
        self.native.take_picture()
    }

    /// Whether AVFoundation's picture of the loaded file is on its layer.
    pub fn native_picture_shown(&self) -> bool {
        self.native.picture_shown()
    }

    /// Where libmpv must take over from AVFoundation, once.
    pub fn take_native_fallback(&self) -> Option<crate::av_engine::Fallback> {
        self.native.take_fallback()
    }

    /// Queues `source` to follow the loaded file gaplessly, or withdraws
    /// it; see [`crate::playback::Player::set_next`].
    pub fn set_next(&self, source: Option<&str>) -> Result<()> {
        ensure!(
            source.is_none_or(|source| !source.is_empty() && !source.contains('\0')),
            "Invalid audio source"
        );
        self.send(Work::Next(source.map(str::to_owned)))
    }

    pub fn command(&self, args: &[&str]) -> Result<()> {
        ensure!(
            !args.is_empty() && !args.iter().any(|value| value.contains('\0')),
            "Invalid playback command"
        );
        if let ["add", "volume", step] = args
            && let Some(volume) = self.native.volume_after_step(step)
        {
            return self.set_property("volume", &volume.to_string());
        }
        if let Some(result) = self.native.command(args) {
            return result;
        }
        // absolute-percent and relative seeks must keep their native units.
        // Bare absolute seeks are exact by default in mpv, too.
        if args.len() == 3 && args[0] == "seek" {
            let flags: Vec<_> = args[2].split('+').collect();
            if flags.contains(&"absolute")
                && flags
                    .iter()
                    .all(|flag| matches!(*flag, "absolute" | "exact" | "keyframes"))
            {
                let seconds = args[1].parse::<f64>()?;
                ensure!(seconds.is_finite(), "Invalid seek position");
                // Negative native absolute positions count from the end.
                // Keep those and conflicting flags for mpv to interpret.
                if seconds >= 0. && !(flags.contains(&"exact") && flags.contains(&"keyframes")) {
                    return self.seek(seconds, !flags.contains(&"keyframes"));
                }
            }
        }
        self.send(Work::Command(
            args.iter().map(|value| (*value).to_owned()).collect(),
        ))
    }

    pub fn set_property(&self, name: &str, value: &str) -> Result<()> {
        self.property(name, value, false, false)
    }

    pub fn set_picture_property(&self, name: &str, value: &str) -> Result<()> {
        self.property(name, value, false, true)
    }

    /// Best-effort styling/version compatibility. Native failures are logged
    /// with the property name; required user controls still use set_property.
    pub fn set_optional_property(&self, name: &str, value: &str) -> Result<()> {
        self.property(name, value, true, false)
    }

    fn property(&self, name: &str, value: &str, optional: bool, picture: bool) -> Result<()> {
        ensure!(
            !name.is_empty() && !name.contains('\0') && !value.contains('\0'),
            "Invalid playback property"
        );
        // Mirror shared properties to libmpv so it is ready on handover.
        if self.native.property(name, value, picture) {
            return Ok(());
        }
        self.send(Work::Property(name.to_owned(), value.to_owned(), optional))
    }

    pub fn seek(&self, seconds: f64, exact: bool) -> Result<()> {
        ensure!(seconds.is_finite(), "Invalid seek position");
        if self.native.seek(seconds.max(0.), exact) {
            return Ok(());
        }
        self.send(Work::Seek(seconds.max(0.), exact, None))
    }

    /// Queues a seek and resolves only after the playback engine confirms
    /// arrival at the target or confirms matching EOF.
    pub fn seek_confirmed(
        &self,
        seconds: f64,
        exact: bool,
    ) -> Result<oneshot::Receiver<SeekOutcome>> {
        ensure!(seconds.is_finite(), "Invalid seek position");
        if let Some(result) = self.native.seek_confirmed(seconds.max(0.), exact) {
            return result;
        }
        let (reply, receiver) = oneshot::channel();
        self.send(Work::Seek(seconds.max(0.), exact, Some(reply)))?;
        Ok(receiver)
    }

    pub fn subtitle_frame(
        &self,
        frame: crate::subtitles::Frame,
    ) -> (crate::subtitles::Display, Option<crate::subtitles::Wake>) {
        self.native.subtitle_frame(frame)
    }

    pub fn watch_subtitle_boundary(
        &self,
        boundary: Option<f64>,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        self.native.watch_subtitle_boundary(boundary)
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        if let Some(snapshot) = self.native.snapshot() {
            return snapshot;
        }
        self.shared.lock().snapshot.clone()
    }

    pub fn poll_events(&self) -> Vec<PlayerEvent> {
        let events = self
            .shared
            .lock()
            .events
            .drain(..)
            .map(|event| event.event)
            .collect();
        if self.native.active() {
            // libmpv's are of the file it unloaded.
            return self.native.poll_events();
        }
        events
    }

    pub fn frame_generation(&self) -> u64 {
        self.shared.lock().accepted_generation
    }

    pub fn set_render_target(&self, width: u32, height: u32) {
        let mut state = self.shared.lock();
        if !state.queue.stopped && state.queue.target != (width, height) {
            state.queue.target = (width, height);
            state.revision = state.revision.wrapping_add(1);
            self.shared.wake.notify_one();
        }
    }

    pub fn hardware_decoder(&self) -> Option<String> {
        if self.native.active() {
            return Some("AVFoundation".into());
        }
        self.shared.lock().facts.hardware_decoder.clone()
    }

    /// Whether video is presented on the GPU; known once frames are ready.
    pub fn gpu_presentation(&self) -> bool {
        self.shared.lock().gpu
    }

    pub fn dropped_frames(&self) -> Option<u64> {
        if let Some(dropped) = self.native.dropped_frames() {
            return dropped;
        }
        self.shared.lock().facts.dropped_frames
    }

    /// The media information panel's rows, read once a second.
    pub fn media_rows(&self) -> Vec<(&'static str, String)> {
        if let Some(rows) = self.native.media_rows() {
            return rows;
        }
        self.shared.lock().facts.media.clone()
    }

    /// The picture's size after filters, read once a second.
    pub fn display_size(&self) -> Option<(u32, u32)> {
        if let Some(size) = self.native.display_size() {
            return size;
        }
        self.shared.lock().facts.display_size
    }

    /// Audio outputs and the one in use, read once a second.
    pub fn audio_devices(&self) -> (Vec<crate::playback::AudioDevice>, String) {
        self.shared.lock().facts.audio_devices.clone()
    }

    /// An ordered barrier: acknowledge only once mpv has unloaded its file.
    /// Waiting and native property reads happen on the worker, never the UI.
    pub fn stop_and_release(&self) -> oneshot::Receiver<std::result::Result<(), String>> {
        self.native.close();
        let (reply, receiver) = oneshot::channel();
        let mut state = self.shared.lock();
        // Keep the sender here until admission succeeds so overload/closure
        // reports an explicit error, rather than silently canceling a receiver.
        let request = state.requested.checked_add(1);
        let error = if state.queue.stopped {
            Some("Playback is no longer running")
        } else if state.queue.work.len() > COMMAND_LIMIT {
            Some("Playback is busy; try again shortly")
        } else if request.is_none() {
            Some("Playback request limit reached")
        } else {
            None
        };
        if let Some(error) = error {
            let _ = reply.send(Err(error.into()));
        } else {
            // Do not clear commands or other stop replies. A stop cannot cross
            // preceding controls, nor can a later load cross this barrier.
            state
                .transition(Work::Stop(reply))
                .expect("checked stop admission");
            self.shared.wake.notify_one();
        }
        receiver
    }
}

impl Drop for PlayerProxy {
    fn drop(&mut self) {
        self.shared.finish(None);
        if let Some(worker) = self.worker.take() {
            crate::services::register_shutdown_worker(worker);
        }
    }
}

struct PendingStop {
    reply: StopReply,
    started: Instant,
}

struct ActiveOperation {
    id: OperationId,
    request: u64,
    optional_property: Option<String>,
}

struct PlayingSeek {
    position: f64,
    max_speed: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SeekFenceOutcome {
    Pending,
    Confirmed { position: f64, eof: bool },
    Expired,
}

struct SeekFence {
    id: OperationId,
    request: u64,
    restarts: u64,
    target: f64,
    duration: f64,
    no_op: bool,
    initial_eof: bool,
    frame_tolerance: f64,
    playing: Option<PlayingSeek>,
    started: Instant,
    command_completed: bool,
    eof_confirmed: Option<f64>,
    reply: Option<SeekReply>,
}

impl SeekFence {
    fn observe_speed(&mut self, player: &Player) {
        if let Some(playing) = &mut self.playing
            && let Some(speed) = native_speed(player)
        {
            playing.max_speed = playing.max_speed.max(speed);
        }
    }

    fn position_agrees(&self, position: f64, elapsed: Duration, restarted: bool) -> bool {
        if position >= self.target - SEEK_POSITION_TOLERANCE
            && position <= self.target + self.frame_tolerance
        {
            return true;
        }
        let Some(playing) = &self.playing else {
            return false;
        };
        if !restarted {
            return false;
        }
        // A running clock can pass the exact target before we observe its
        // restart. Bound that progress by time since submission at the highest
        // native rate observed while pending. A later speed change or pause
        // cannot erase progress already made. Seeks submitted while paused
        // retain strict target agreement because they have no playing clock.
        let advance = elapsed.as_secs_f64() * playing.max_speed;
        let reachable = |start| {
            position >= start - SEEK_POSITION_TOLERANCE
                && position <= start + advance + self.frame_tolerance
        };
        // The pre-seek clock can also keep running, or an older untagged
        // restart can arrive. An overlapping trajectory is ambiguous; retain
        // protection rather than accepting that old position as confirmation.
        reachable(self.target) && !reachable(playing.position)
    }

    fn evaluate(
        &self,
        position: Option<f64>,
        elapsed: Duration,
        restarted: bool,
        seeking_done: bool,
        eof_reached: bool,
        current_request: u64,
    ) -> SeekFenceOutcome {
        if let Some(eof_pos) = self.eof_confirmed {
            return SeekFenceOutcome::Confirmed {
                position: eof_pos,
                eof: true,
            };
        }
        let expired = elapsed >= SEEK_RECOVERY_TIMEOUT;
        // Under `keep-open=yes`, seeking to the end of a file holds the last
        // decoded frame and sets `eof-reached=yes` without emitting `EndFile`.
        // Confirm a completed near-end seek on the same request once fresh EOF
        // is observed and mpv is no longer seeking.
        let fresh_eof = eof_reached && (!self.initial_eof || restarted);
        if fresh_eof && seeking_done && self.matches_eof(true, current_request) {
            return SeekFenceOutcome::Confirmed {
                position: self.duration.max(position.unwrap_or(0.)),
                eof: true,
            };
        }
        // Confirmed skip seeks must wait for mpv's command acknowledgement so an
        // already-in-range no-op seek is not retired before `Completed`.
        let ready = self.reply.is_none() || self.command_completed;
        if ready
            && (self.no_op || restarted)
            && let Some(position) = position
            && self.position_agrees(position, elapsed, restarted)
            && seeking_done
        {
            return SeekFenceOutcome::Confirmed {
                position,
                eof: false,
            };
        }
        if expired {
            SeekFenceOutcome::Expired
        } else {
            SeekFenceOutcome::Pending
        }
    }

    fn poll(&self, player: &Player, current_request: u64) -> SeekFenceOutcome {
        if let Some(eof_pos) = self.eof_confirmed {
            return SeekFenceOutcome::Confirmed {
                position: eof_pos,
                eof: true,
            };
        }
        let elapsed = self.started.elapsed();
        let expired = elapsed >= SEEK_RECOVERY_TIMEOUT;
        let restarted = player.playback_restarts() != self.restarts;
        let eof_reached = player.diagnostic_property("eof-reached").as_deref() == Some("yes");
        let fresh_eof = eof_reached && (!self.initial_eof || restarted);
        if !(expired || self.no_op || restarted || fresh_eof) {
            return SeekFenceOutcome::Pending;
        }
        // A restart is untagged and can belong to an earlier scrub. Read
        // current native scalars; never treat the optimistic cache, a
        // command reply, or an unrelated restart as seek completion.
        let position = player.refresh_position();
        let seeking_done = player.diagnostic_property("seeking").as_deref() == Some("no");
        self.evaluate(
            position,
            elapsed,
            restarted,
            seeking_done,
            eof_reached,
            current_request,
        )
    }

    fn matches_eof(&self, natural_end: bool, current_request: u64) -> bool {
        self.command_completed
            && natural_end
            && self.request == current_request
            && self.duration > 0.
            && self.target >= (self.duration - 2.0).max(0.)
    }
}

fn fail_seek_fence(seek_fence: &mut Option<SeekFence>, reason: &str, position: Option<f64>) {
    if let Some(fence) = seek_fence.take()
        && let Some(reply) = fence.reply
    {
        let _ = reply.send(SeekOutcome::Failed {
            error: reason.to_owned(),
            position,
        });
    }
}

fn native_idle(player: &Player) -> bool {
    player.diagnostic_property("idle-active").as_deref() == Some("yes")
        && player.diagnostic_property("playlist-count").as_deref() == Some("0")
}

fn position_property(name: &str) -> bool {
    matches!(
        name,
        "chapter"
            | "time-pos"
            | "playback-time"
            | "percent-pos"
            | "playlist-pos"
            | "playlist-pos-1"
    )
}

fn command_changes_position(args: &[String]) -> bool {
    args.first().is_some_and(|name| {
        matches!(
            name.as_str(),
            "stop"
                | "seek"
                | "revert-seek"
                | "frame-step"
                | "frame-back-step"
                | "playlist-next"
                | "playlist-prev"
                | "playlist-play-index"
                | "loadfile"
                | "loadlist"
        ) || (matches!(name.as_str(), "set" | "add" | "cycle" | "multiply")
            && args
                .get(1)
                .is_some_and(|property| position_property(property)))
    })
}

fn native_speed(player: &Player) -> Option<f64> {
    player
        .diagnostic_property("speed")?
        .parse::<f64>()
        .ok()
        .filter(|speed| speed.is_finite() && *speed > 0.)
}

fn operation_failed(shared: &Shared, request: u64, optional_property: Option<&str>, error: String) {
    if let Some(property) = optional_property {
        tracing::debug!(property, %error, "Optional playback property is unavailable");
    } else {
        shared
            .lock()
            .event(Some(request), PlayerEvent::Error(error));
    }
}

fn run(
    shared: Arc<Shared>,
    opener: Arc<StreamOpener>,
    layer: Option<Arc<VideoLayer>>,
    ready: oneshot::Sender<std::result::Result<RenderedFrames, String>>,
) -> Result<()> {
    let mut player = match Player::new() {
        Ok(player) => player,
        Err(error) => {
            let _ = ready.send(Err(format!("{error:#}")));
            return Err(error);
        }
    };
    let protocol_error = player
        .register_protocol(crate::services::STREAM_PROTOCOL, opener)
        .err()
        .map(|error| format!("Watching while downloading is unavailable. {error:#}"));
    if let Some(error) = &protocol_error {
        tracing::warn!(%error);
    }
    let dvd_protocol = Arc::new(dvd_player::Protocol::default());
    let dvd_protocol_error = player
        .register_protocol(dvd_nav::PROTOCOL, dvd_protocol.opener())
        .err();
    let bluray_protocol = Arc::new(dvd_player::Protocol::default());
    let bluray_protocol_error = player
        .register_protocol(bluray_nav::PROTOCOL, bluray_protocol.opener())
        .err();
    #[cfg(target_os = "macos")]
    let capture_protocol_error = player
        .register_protocol(crate::capture_mac::PROTOCOL, crate::capture_mac::opener())
        .err();
    #[cfg(target_os = "macos")]
    let mut capture: Option<crate::capture_mac::Session> = None;
    let mut disc: Option<Disc> = None;
    let frames = match player.render_in_background(layer) {
        Ok(frames) => frames,
        Err(error) => {
            let _ = ready.send(Err(format!("{error:#}")));
            return Err(error);
        }
    };
    shared.lock().gpu = player.gpu_presentation();
    if shared.lock().queue.stopped {
        let _ = ready.send(Err("Playback was closed during startup".into()));
        return Ok(());
    }
    ensure!(
        ready.send(Ok(frames)).is_ok(),
        "Video output closed during startup"
    );
    let mut active_request = 0;
    let mut has_source = false;
    let mut file_loaded = false;
    let mut loaded_snapshot: Option<PlaybackSnapshot> = None;
    let mut final_snapshot: Option<PlaybackSnapshot> = None;
    let mut operation: Option<ActiveOperation> = None;
    let mut seek_fence: Option<SeekFence> = None;
    let mut stopping: Option<PendingStop> = None;
    let mut facts_at = Instant::now();
    loop {
        if shared.lock().queue.stopped {
            fail_seek_fence(&mut seek_fence, "Playback closed", None);
            if let Some(stop) = stopping.take() {
                let _ = stop
                    .reply
                    .send(Err("Playback closed before file release".into()));
            }
            break;
        }
        let events = player.poll_events();
        if let Some(fence) = &mut seek_fence {
            // Observe confirmed native rate changes even while later queued
            // controls prevent snapshot publication. Reading only at publish
            // could miss a temporary faster rate followed by a pause/slowdown.
            fence.observe_speed(&player);
        }
        let file_failed = events
            .iter()
            .any(|event| matches!(event, PlayerEvent::Error(_) | PlayerEvent::Failed(_)));
        if file_failed {
            fail_seek_fence(&mut seek_fence, "Playback failed", None);
        }
        let mut refresh_snapshot = false;
        for event in events {
            match event {
                PlayerEvent::OperationCompleted { id, result } => {
                    if operation
                        .as_ref()
                        .is_some_and(|operation| operation.id == id)
                    {
                        let operation = operation.take().expect("active operation");
                        match result {
                            OperationResult::Completed => {
                                let current = shared.lock().requested == operation.request;
                                if seek_fence.as_ref().is_some_and(|fence| fence.id == id) {
                                    if current {
                                        if let Some(fence) = &mut seek_fence {
                                            fence.command_completed = true;
                                        }
                                    } else {
                                        fail_seek_fence(
                                            &mut seek_fence,
                                            "Playback source changed",
                                            None,
                                        );
                                    }
                                }
                            }
                            OperationResult::Superseded => {
                                if seek_fence.as_ref().is_some_and(|fence| fence.id == id) {
                                    let native_pos = player.refresh_position();
                                    fail_seek_fence(&mut seek_fence, "Seek superseded", native_pos);
                                }
                            }
                            OperationResult::Failed(error) => {
                                if seek_fence.as_ref().is_some_and(|fence| fence.id == id) {
                                    let native_pos = player.refresh_position();
                                    let snapshot = player.cached_snapshot();
                                    {
                                        let mut state = shared.lock();
                                        if !state.queue.stopped
                                            && active_request == state.requested
                                            && state.queue.work.is_empty()
                                        {
                                            state.snapshot = snapshot;
                                        }
                                    }
                                    fail_seek_fence(&mut seek_fence, &error, native_pos);
                                }
                                operation_failed(
                                    &shared,
                                    operation.request,
                                    operation.optional_property.as_deref(),
                                    error,
                                );
                            }
                        }
                    }
                }
                PlayerEvent::EndFile(reason) => {
                    #[cfg(target_os = "macos")]
                    if let Some(session) = capture.take()
                        && let Some(error) = session.failure()
                    {
                        shared
                            .lock()
                            .event(Some(active_request), PlayerEvent::Failed(error));
                    }
                    let fence = seek_fence.take();
                    // Preserve the last observations even if native unload
                    // notifications cleared its cache.
                    let natural_end =
                        reason == EndReason::Eof && has_source && file_loaded && !file_failed;
                    has_source = false;
                    file_loaded = false;
                    let observed = player.cached_snapshot();
                    let mut state = shared.lock();
                    let current_request = state.requested;
                    let eof_position;
                    if natural_end {
                        let mut snapshot = if observed.duration > 0. {
                            observed
                        } else if active_request == state.requested && state.snapshot.duration > 0.
                        {
                            state.snapshot.clone()
                        } else {
                            loaded_snapshot.clone().unwrap_or_default()
                        };
                        snapshot.position = snapshot.duration.max(snapshot.position);
                        snapshot.eof = true;
                        snapshot.paused = true;
                        eof_position = snapshot.position;
                        final_snapshot = Some(snapshot.clone());
                        if active_request == state.requested && state.queue.work.is_empty() {
                            state.snapshot = snapshot;
                        }
                    } else {
                        eof_position = 0.;
                        if active_request == state.requested {
                            final_snapshot = None;
                            state.reset_media();
                        }
                    }
                    state.event(Some(active_request), PlayerEvent::EndFile(reason));
                    // Resolve any pending confirmed-seek reply before releasing
                    // the lock so the UI never observes EOF ahead of the reply.
                    if let Some(mut fence) = fence
                        && let Some(reply) = fence.reply.take()
                    {
                        let outcome = if fence.matches_eof(natural_end, current_request) {
                            SeekOutcome::Confirmed(eof_position)
                        } else {
                            SeekOutcome::Failed {
                                error: "Playback ended before seek confirmed".into(),
                                position: None,
                            }
                        };
                        let _ = reply.send(outcome);
                    }
                }
                PlayerEvent::FileLoaded => {
                    if has_source {
                        file_loaded = true;
                        refresh_snapshot = true;
                        shared
                            .lock()
                            .event(Some(active_request), PlayerEvent::FileLoaded);
                    }
                }
                event => shared.lock().event(Some(active_request), event),
            }
        }
        if refresh_snapshot {
            // Refresh once at the file boundary. Until FILE_LOADED, the native
            // cache may still contain the previous file's pause/EOF/metadata.
            loaded_snapshot = Some(player.snapshot());
        }
        if stopping.is_some() {
            // Every started file must end, even if idle/empty arrives before
            // descriptor closure. A failed load may already have ended; stop
            // clears its retained playlist entry without a second END_FILE.
            let released = player.files_ended() && native_idle(&player);
            if released
                || stopping
                    .as_ref()
                    .is_some_and(|stop| stop.started.elapsed() >= STOP_TIMEOUT)
            {
                let stop = stopping.take().expect("pending stop");
                let result = if released {
                    Ok(())
                } else {
                    Err("Playback did not acknowledge file release; your file was kept".into())
                };
                let _ = stop.reply.send(result);
            }
        }
        let job = {
            let mut state = shared.lock();
            if !state.queue.stopped && !player.operations_pending() && stopping.is_none() {
                state.queue.work.pop_front()
            } else {
                None
            }
        };
        if let Some(Job { request, work }) = job {
            // A load libmpv refuses never plays; a refused command leaves
            // playback as it was.
            let load = matches!(
                work,
                Work::Load(..) | Work::LoadDvd(_) | Work::LoadBluray(_)
            );
            let result = match work {
                work @ (Work::Load(..) | Work::LoadDvd(_) | Work::LoadBluray(_)) => {
                    #[cfg(target_os = "macos")]
                    drop(capture.take());
                    if let Some(mut previous) = disc.take() {
                        previous.clear(&player);
                    }
                    fail_seek_fence(&mut seek_fence, "Playback source changed", None);
                    active_request = request;
                    has_source = false;
                    file_loaded = false;
                    loaded_snapshot = None;
                    final_snapshot = None;
                    let result = match work {
                        #[cfg(target_os = "macos")]
                        Work::Load(source, Some(device)) => (|| {
                            if let Some(error) = &capture_protocol_error {
                                return Err(anyhow!("{error:#}"));
                            }
                            let session = crate::capture_mac::Session::start(&source, device)?;
                            player.load_capture(&source)?;
                            capture = Some(session);
                            Ok(())
                        })(),
                        Work::Load(source, ..) => {
                            if let Some(error) = &protocol_error
                                && source.starts_with(&format!(
                                    "{}://",
                                    crate::services::STREAM_PROTOCOL
                                ))
                            {
                                Err(anyhow!(error.clone()))
                            } else {
                                player.load(&source)
                            }
                        }
                        Work::LoadDvd(navigator) => {
                            if let Some(error) = &dvd_protocol_error {
                                Err(anyhow!(crate::i18n::trf("DVD navigation: {0}", &[error])))
                            } else {
                                let _ = player.command(&["stop"]);
                                disc = Some(Disc::Dvd(Box::new(dvd_player::Playback::new(
                                    navigator,
                                    dvd_protocol.clone(),
                                ))));
                                Ok(())
                            }
                        }
                        Work::LoadBluray(navigator) => {
                            if let Some(error) = &bluray_protocol_error {
                                Err(anyhow!(crate::i18n::trf(
                                    "Blu-ray navigation: {0}",
                                    &[error]
                                )))
                            } else {
                                let _ = player.command(&["stop"]);
                                disc = Some(Disc::Bluray(Box::new(bluray_player::Playback::new(
                                    navigator,
                                    bluray_protocol.clone(),
                                ))));
                                Ok(())
                            }
                        }
                        _ => unreachable!(),
                    };
                    if result.is_ok() && disc.is_none() {
                        has_source = true;
                        let mut state = shared.lock();
                        if !state.queue.stopped && state.requested == request {
                            state.accepted_generation = player.frame_generation();
                        }
                        facts_at = Instant::now()
                            .checked_sub(Duration::from_secs(1))
                            .unwrap_or_else(Instant::now);
                    }
                    result
                }
                Work::Next(_) if disc.is_some() => Ok(()),
                Work::Next(source) => player.set_next(source.as_deref()),
                Work::Command(args)
                    if args == ["cycle", "pause"]
                        && disc.as_ref().is_some_and(Disc::resume_still) =>
                {
                    Ok(())
                }
                Work::Command(args) => {
                    if command_changes_position(&args) {
                        fail_seek_fence(
                            &mut seek_fence,
                            "Seek superseded",
                            player.refresh_position(),
                        );
                    }
                    if args.first().is_some_and(|name| name == "stop") {
                        if let Some(mut previous) = disc.take() {
                            previous.clear(&player);
                        }
                        has_source = false;
                        file_loaded = false;
                        loaded_snapshot = None;
                        final_snapshot = None;
                        let mut state = shared.lock();
                        if active_request == state.requested {
                            state.reset_media();
                        }
                    }
                    player
                        .command_async(&args.iter().map(String::as_str).collect::<Vec<_>>())
                        .map(|id| {
                            operation = Some(ActiveOperation {
                                id,
                                request,
                                optional_property: None,
                            });
                        })
                }
                Work::Property(name, value, optional) => {
                    if position_property(&name) {
                        fail_seek_fence(
                            &mut seek_fence,
                            "Seek superseded",
                            player.refresh_position(),
                        );
                    }
                    let value = match &mut disc {
                        Some(disc) => disc.choose_track(&player, &name, &value),
                        None => value,
                    };
                    let optional_property = optional.then_some(name.as_str());
                    match player.set_property_async(&name, &value) {
                        Ok(id) => {
                            operation = Some(ActiveOperation {
                                id,
                                request,
                                optional_property: optional_property.map(str::to_owned),
                            })
                        }
                        Err(error) => operation_failed(
                            &shared,
                            request,
                            optional_property,
                            format!("{error:#}"),
                        ),
                    }
                    Ok(())
                }
                Work::Seek(seconds, _, reply) if disc.is_some() => {
                    if let Some(reply) = reply {
                        let _ = reply.send(SeekOutcome::Failed {
                            error: "Seek confirmation is unavailable for discs".into(),
                            position: None,
                        });
                    } else if let Some(disc) = &disc {
                        disc.seek(seconds);
                    }
                    Ok(())
                }
                Work::Seek(seconds, exact, mut reply) => {
                    // Replace the previous fence even for a keyframe seek. A
                    // new load/stop and native failures also retire it.
                    fail_seek_fence(
                        &mut seek_fence,
                        "Seek superseded",
                        player.refresh_position(),
                    );
                    let observed = player.cached_snapshot();
                    let fence = exact
                        && has_source
                        && file_loaded
                        && observed.duration > 0.
                        && player.diagnostic_property("seekable").as_deref() == Some("yes");
                    if !fence && let Some(reply) = reply.take() {
                        let _ = reply.send(SeekOutcome::Failed {
                            error: "Seek cannot be confirmed for this source".into(),
                            position: player.refresh_position(),
                        });
                    }
                    // Exact seeking lands on the next decoded frame, which
                    // can be >50ms away on low-frame-rate sources. Permit one
                    // native estimated frame, with a 1s upper bound.
                    let frame_tolerance = if fence {
                        player
                            .diagnostic_property("estimated-vf-fps")
                            .and_then(|fps| fps.parse::<f64>().ok())
                            .filter(|fps| fps.is_finite() && *fps > 0.)
                            .map_or(SEEK_POSITION_TOLERANCE, |fps| {
                                (1. / fps).clamp(SEEK_POSITION_TOLERANCE, 1.)
                            })
                    } else {
                        SEEK_POSITION_TOLERANCE
                    };
                    let playing =
                        if fence && player.diagnostic_property("pause").as_deref() == Some("no") {
                            player.refresh_position().zip(native_speed(&player)).map(
                                |(position, speed)| PlayingSeek {
                                    position,
                                    max_speed: speed,
                                },
                            )
                        } else {
                            None
                        };
                    let restarts = player.playback_restarts();
                    let initial_eof =
                        player.diagnostic_property("eof-reached").as_deref() == Some("yes");
                    let started = Instant::now();
                    match player.seek_async(seconds, exact) {
                        Ok(id) => {
                            operation = Some(ActiveOperation {
                                id,
                                request,
                                optional_property: None,
                            });
                            if fence {
                                let target = seconds.min(observed.duration);
                                seek_fence = Some(SeekFence {
                                    id,
                                    request,
                                    restarts,
                                    target,
                                    duration: observed.duration,
                                    no_op: observed.position >= target - SEEK_POSITION_TOLERANCE
                                        && observed.position <= target + frame_tolerance,
                                    initial_eof,
                                    frame_tolerance,
                                    playing,
                                    started,
                                    command_completed: false,
                                    eof_confirmed: None,
                                    reply: reply.take(),
                                });
                            }
                            Ok(())
                        }
                        Err(error) => {
                            let native_pos = player.refresh_position();
                            if let Some(reply) = reply.take() {
                                let _ = reply.send(SeekOutcome::Failed {
                                    error: format!("{error:#}"),
                                    position: native_pos,
                                });
                            }
                            Err(error)
                        }
                    }
                }
                Work::Stop(reply) => {
                    #[cfg(target_os = "macos")]
                    drop(capture.take());
                    if let Some(mut previous) = disc.take() {
                        previous.clear(&player);
                    }
                    fail_seek_fence(&mut seek_fence, "Playback stopped", None);
                    active_request = request;
                    has_source = false;
                    file_loaded = false;
                    loaded_snapshot = None;
                    final_snapshot = None;
                    player.set_render_target(0, 0);
                    match player.command(&["stop"]) {
                        Ok(()) => {
                            // Poll after the synchronous stop before deciding,
                            // including when the load has not emitted START_FILE.
                            stopping = Some(PendingStop {
                                reply,
                                started: Instant::now(),
                            })
                        }
                        Err(error) => {
                            let _ = reply.send(Err(format!("{error:#}")));
                        }
                    }
                    Ok(())
                }
            };
            if let Err(error) = result {
                let error = format!("{error:#}");
                shared.lock().event(
                    Some(request),
                    if load {
                        PlayerEvent::Failed(error)
                    } else {
                        PlayerEvent::Error(error)
                    },
                );
            }
        }
        let current_request = shared.lock().requested;
        if let Some(active) = &mut disc
            && active_request == current_request
        {
            let next = active.next_segment(&player);
            let failure = match next {
                Ok(true) => {
                    has_source = true;
                    file_loaded = false;
                    loaded_snapshot = None;
                    final_snapshot = None;
                    let mut state = shared.lock();
                    if active_request == state.requested {
                        // A Blu-ray's commands go to its navigator whatever
                        // the segment, so its view stays until the next one.
                        state.dvd = None;
                        state.accepted_generation = player.frame_generation();
                    }
                    None
                }
                Ok(false) => {
                    if file_loaded {
                        let snapshot = player.cached_snapshot();
                        let views = match active {
                            Disc::Dvd(dvd) => (dvd.present(&player, &snapshot), None),
                            Disc::Bluray(bluray) => (None, bluray.present(&player, &snapshot)),
                        };
                        let mut state = shared.lock();
                        if active_request == state.requested {
                            (state.dvd, state.bluray) = views;
                        }
                    }
                    active.error()
                }
                Err(error) => Some((true, format!("{error:#}"))),
            };
            if let Some((failed, error)) = failure {
                let message = active.message(&error);
                shared.lock().event(
                    Some(active_request),
                    if failed {
                        PlayerEvent::Failed(message)
                    } else {
                        PlayerEvent::Error(message)
                    },
                );
                if failed {
                    active.clear(&player);
                    disc = None;
                    let mut state = shared.lock();
                    state.dvd = None;
                    state.bluray = None;
                }
            }
        }
        let (request, revision, target, publish) = {
            let state = shared.lock();
            let current = has_source && active_request == state.requested && !state.queue.stopped;
            (
                state.requested,
                state.revision,
                if current { state.queue.target } else { (0, 0) },
                !state.queue.stopped
                    && active_request == state.requested
                    && (!has_source || file_loaded)
                    && state.queue.work.is_empty()
                    && !player.operations_pending()
                    && stopping.is_none(),
            )
        };
        player.set_render_target(target.0, target.1);
        if publish {
            let fence_outcome = seek_fence
                .as_ref()
                .map(|fence| fence.poll(&player, request));
            if let Some(SeekFenceOutcome::Confirmed {
                position,
                eof: true,
            }) = fence_outcome
                && let Some(fence) = &mut seek_fence
            {
                // Retain the native EOF observation until `State::publish` succeeds.
                fence.eof_confirmed = Some(position);
            }
            let expired_pos = if matches!(fence_outcome, Some(SeekFenceOutcome::Expired)) {
                player.refresh_position()
            } else {
                None
            };
            let mut snapshot = player.cached_snapshot();
            if let Some(final_snapshot) = &final_snapshot {
                snapshot = PlaybackSnapshot {
                    volume: snapshot.volume,
                    muted: snapshot.muted,
                    speed: snapshot.speed,
                    ..final_snapshot.clone()
                };
            } else if !has_source {
                snapshot = PlaybackSnapshot {
                    volume: snapshot.volume,
                    muted: snapshot.muted,
                    speed: snapshot.speed,
                    ..PlaybackSnapshot::default()
                };
            } else if let Some(SeekFenceOutcome::Confirmed {
                position,
                eof: true,
            }) = fence_outcome
            {
                // `mpv_get_property("eof-reached")` can flip before the async
                // property-change event updates `cached_snapshot()`.
                snapshot.eof = true;
                snapshot.position = snapshot.duration.max(position);
            } else if let Some(fence) = &seek_fence
                && fence.reply.is_none()
                && matches!(fence_outcome, Some(SeekFenceOutcome::Pending))
            {
                // Keep accepting other property observations while time-pos
                // still describes the state before the accepted exact seek.
                // Confirmed skip seeks keep the native position until verified.
                snapshot.position = fence.target;
            }
            if let Some(disc) = &disc {
                disc.augment(&mut snapshot);
            }
            let mut state = shared.lock();
            let published = state.publish(request, revision, snapshot);
            // Only retire the fence and deliver the seek confirmation when
            // `State::publish` actually published this snapshot for the same request.
            if published {
                match fence_outcome {
                    Some(SeekFenceOutcome::Confirmed { position, .. }) => {
                        if let Some(fence) = seek_fence.take()
                            && let Some(reply) = fence.reply
                        {
                            let outcome = if request == fence.request {
                                SeekOutcome::Confirmed(position)
                            } else {
                                SeekOutcome::Failed {
                                    error: "Playback source changed".into(),
                                    position: Some(position),
                                }
                            };
                            let _ = reply.send(outcome);
                        }
                    }
                    Some(SeekFenceOutcome::Expired) => {
                        fail_seek_fence(
                            &mut seek_fence,
                            "Seek did not confirm in time",
                            expired_pos,
                        );
                    }
                    Some(SeekFenceOutcome::Pending) | None => {}
                }
            } else if state.requested != request {
                fail_seek_fence(&mut seek_fence, "Playback source changed", None);
            }
            drop(state);
        }
        if facts_at.elapsed() >= Duration::from_secs(1) && has_source && active_request == request {
            let facts = Facts {
                hardware_decoder: player.hardware_decoder(),
                dropped_frames: player.dropped_frames(),
                media: player.media_rows(),
                audio_devices: player.audio_devices(),
                display_size: player.display_size(),
            };
            let mut state = shared.lock();
            if !state.queue.stopped && active_request == state.requested {
                state.facts = facts;
            }
            facts_at = Instant::now();
        } else if facts_at.elapsed() >= Duration::from_secs(1) {
            // Device discovery belongs to the player, even while AVPlayer
            // owns the current source and mpv has no loaded file.
            let devices = player.audio_devices();
            shared.lock().facts.audio_devices = devices;
            facts_at = Instant::now();
        }
        let state = shared.lock();
        let pending = player.operations_pending() || stopping.is_some();
        let confirming_seek = seek_fence
            .as_ref()
            .is_some_and(|fence| fence.reply.is_some());
        let delay = if pending || confirming_seek {
            Duration::from_millis(2)
        } else if disc.is_some() || (has_source && !state.snapshot.paused) {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(100)
        };
        if !state.queue.stopped
            && state.revision == revision
            && (state.queue.work.is_empty() || pending)
        {
            let _ = shared
                .wake
                .wait_timeout(state, delay)
                .map_err(|_| anyhow!("Playback queue poisoned"))?;
        }
    }
    Ok(())
}

/// The disc navigation that is playing: a DVD or a Blu-ray.
enum Disc {
    Dvd(Box<dvd_player::Playback>),
    Bluray(Box<bluray_player::Playback>),
}

impl Disc {
    fn clear(&mut self, player: &Player) {
        match self {
            Self::Dvd(dvd) => dvd.clear(player),
            Self::Bluray(bluray) => bluray.clear(player),
        }
    }

    fn error(&self) -> Option<(bool, String)> {
        match self {
            Self::Dvd(dvd) => dvd.error(),
            Self::Bluray(bluray) => bluray.error(),
        }
    }

    fn message(&self, error: &str) -> String {
        match self {
            Self::Dvd(_) => crate::i18n::trf("DVD navigation: {0}", &[&error]),
            Self::Bluray(_) => crate::i18n::trf("Blu-ray navigation: {0}", &[&error]),
        }
    }

    fn next_segment(&mut self, player: &Player) -> Result<bool> {
        match self {
            Self::Dvd(dvd) => dvd.next_segment(player),
            Self::Bluray(bluray) => bluray.next_segment(player),
        }
    }

    fn augment(&self, snapshot: &mut PlaybackSnapshot) {
        match self {
            Self::Dvd(dvd) => dvd.augment(snapshot),
            Self::Bluray(bluray) => bluray.augment(snapshot),
        }
    }

    /// Passes a track the viewer chose to the disc. Returns the value for
    /// libmpv's property.
    fn choose_track(&mut self, player: &Player, name: &str, value: &str) -> String {
        match self {
            Self::Dvd(dvd) => dvd.choose_track(player, name, value),
            Self::Bluray(bluray) => bluray.choose_track(player, name, value),
        }
    }

    fn seek(&self, seconds: f64) {
        match self {
            Self::Dvd(dvd) => dvd.seek(seconds),
            Self::Bluray(bluray) => bluray.seek(seconds),
        }
    }

    fn resume_still(&self) -> bool {
        match self {
            Self::Dvd(dvd) => dvd.resume_still(),
            Self::Bluray(bluray) => bluray.resume_still(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    #[test]
    fn shutdown_waits_for_a_dropped_player() {
        // Other tests share the shutdown registry. Exercise it in a process
        // where this worker is the only one registered.
        const CHILD: &str = "FLICK_TEST_PLAYBACK_SHUTDOWN_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "playback_actor::tests::shutdown_waits_for_a_dropped_player",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "playback shutdown child failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let (release, gate) = mpsc::channel();
        let worker_finished = Arc::new(AtomicBool::new(false));
        let worker_done = worker_finished.clone();
        let proxy = PlayerProxy {
            shared: Arc::new(Shared::default()),
            worker: Some(thread::spawn(move || {
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
                worker_done.store(true, Ordering::Relaxed);
            })),
            native: crate::av_engine::Native::new(None),
        };
        drop(proxy);

        let (started, starting) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let finalizer = thread::spawn(move || {
            started.send(()).unwrap();
            crate::services::finish_shutdown();
            done.send(worker_finished.load(Ordering::Relaxed)).unwrap();
        });
        starting.recv_timeout(Duration::from_secs(2)).unwrap();
        let before_release = finished.recv_timeout(Duration::from_millis(100));
        release.send(()).unwrap();
        assert_eq!(before_release, Err(mpsc::RecvTimeoutError::Timeout));
        assert!(finished.recv_timeout(Duration::from_secs(2)).unwrap());
        finalizer.join().unwrap();
    }

    fn job(work: Work) -> Job {
        Job { request: 1, work }
    }

    fn trajectory_fence(position: f64, speed: f64) -> SeekFence {
        SeekFence {
            id: 1,
            request: 1,
            restarts: 0,
            target: 8.,
            duration: 60.,
            no_op: false,
            initial_eof: false,
            frame_tolerance: SEEK_POSITION_TOLERANCE,
            playing: Some(PlayingSeek {
                position,
                max_speed: speed,
            }),
            started: Instant::now(),
            command_completed: true,
            eof_confirmed: None,
            reply: None,
        }
    }

    #[test]
    fn playing_seek_trajectory_bounds_progress_at_native_speed() {
        let elapsed = Duration::from_millis(250);
        let fence = trajectory_fence(1., 1.);
        assert!(fence.position_agrees(8.25, elapsed, true));
        assert!(!fence.position_agrees(8.31, elapsed, true));
        assert!(!fence.position_agrees(7.94, elapsed, true));
        assert!(!fence.position_agrees(8.25, elapsed, false));
        let mut fast = trajectory_fence(1., 4.);
        assert!(fast.position_agrees(9., elapsed, true));
        assert!(!fast.position_agrees(9.06, elapsed, true));
        fast.playing = None;
        assert!(!fast.position_agrees(9., elapsed, true));
        assert!(fast.position_agrees(8.02, elapsed, false));
    }

    #[test]
    fn playing_seek_rejects_overlapping_preseek_trajectory_in_both_directions() {
        let elapsed = Duration::from_millis(500);
        let backward = trajectory_fence(8.4, 1.);
        assert!(!backward.position_agrees(8.4, elapsed, true));
        assert!(!backward.position_agrees(8.5, elapsed, true));
        assert!(backward.position_agrees(8.25, elapsed, true));
        let forward = trajectory_fence(7.8, 1.);
        assert!(!forward.position_agrees(8.25, elapsed, true));
        assert!(forward.position_agrees(8.4, elapsed, true));
    }

    #[test]
    fn command_queue_coalesces_scrubbing_but_preserves_barriers() {
        let mut queue = Queue::default();
        for n in 0..10_000 {
            queue.push(job(Work::Seek(n as f64, false, None))).unwrap();
        }
        assert_eq!(queue.work.len(), 1);
        queue
            .push(job(Work::Property("pause".into(), "yes".into(), false)))
            .unwrap();
        queue.push(job(Work::Seek(9., true, None))).unwrap();
        assert_eq!(queue.work.len(), 3);
        assert!(matches!(
            queue.work.back().map(|job| &job.work),
            Some(Work::Seek(9., true, None))
        ));
    }

    #[test]
    fn command_queue_is_bounded_and_reserves_one_stop_slot() {
        let mut queue = Queue::default();
        for _ in 0..COMMAND_LIMIT {
            queue
                .push(job(Work::Command(vec!["frame-step".into()])))
                .unwrap();
        }
        assert!(
            queue
                .push(job(Work::Command(vec!["frame-step".into()])))
                .is_err()
        );
        let (sender, mut receiver) = oneshot::channel();
        queue.push(job(Work::Stop(sender))).unwrap();
        let (sender, _) = oneshot::channel();
        assert!(queue.push(job(Work::Stop(sender))).is_err());
        assert_eq!(queue.work.len(), COMMAND_LIMIT + 1);
        queue.close("test shutdown");
        assert_eq!(receiver.try_recv().unwrap(), Err("test shutdown".into()));
        assert!(queue.push(job(Work::Seek(1., true, None))).is_err());
    }

    #[test]
    fn latest_adjacent_load_wins_without_crossing_controls_or_stop() {
        let mut state = State::default();
        for n in 0..10_000 {
            state.transition(Work::load(n.to_string())).unwrap();
        }
        assert_eq!(state.queue.work.len(), 1);
        assert_eq!(state.requested, 10_000);
        state
            .send(Work::Property("pause".into(), "yes".into(), false))
            .unwrap();
        state.transition(Work::load("next".into())).unwrap();
        let (sender, mut receiver) = oneshot::channel();
        state.transition(Work::Stop(sender)).unwrap();
        state.transition(Work::load("last".into())).unwrap();
        assert_eq!(state.queue.work.len(), 5);
        assert_eq!(
            receiver.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        assert!(matches!(&state.queue.work[0].work, Work::Load(source, ..) if source == "9999"));
        assert!(matches!(&state.queue.work[1].work, Work::Property(..)));
        assert!(matches!(&state.queue.work[2].work, Work::Load(source, ..) if source == "next"));
        assert!(matches!(&state.queue.work[3].work, Work::Stop(_)));
        assert!(matches!(&state.queue.work[4].work, Work::Load(source, ..) if source == "last"));
    }

    #[test]
    fn replacement_rejects_stale_cache_events_and_native_publications() {
        let mut state = State::default();
        state.transition(Work::load("old".into())).unwrap();
        state.queue.work.clear();
        let old_request = state.requested;
        let old_revision = state.revision;
        state.accepted_generation = 7;
        state.snapshot.duration = 12.;
        state.snapshot.tracks.push(Default::default());
        state.facts.hardware_decoder = Some("old".into());
        state.event(Some(old_request), PlayerEvent::FileLoaded);
        state.transition(Work::load("latest".into())).unwrap();
        assert_eq!(state.accepted_generation, NO_GENERATION);
        assert_eq!(state.snapshot.duration, 0.);
        assert!(state.snapshot.tracks.is_empty());
        assert!(state.facts.hardware_decoder.is_none());
        state.event(Some(old_request), PlayerEvent::Error("stale".into()));
        state.event(
            Some(old_request),
            PlayerEvent::EndFile(crate::playback::EndReason::Eof),
        );
        state.publish(
            old_request,
            old_revision,
            PlaybackSnapshot {
                duration: 999.,
                ..Default::default()
            },
        );
        assert!(state.events.is_empty());
        assert_eq!(state.snapshot.duration, 0.);
        state.queue.work.clear();
        let revision = state.revision;
        state.send(Work::Seek(5., true, None)).unwrap();
        state.queue.work.clear();
        state.publish(state.requested, revision, PlaybackSnapshot::default());
        assert_eq!(state.snapshot.position, 5.);
    }

    #[test]
    fn delay_and_repeat_changes_show_before_native_observation() {
        let mut state = State::default();
        let command = |args: &[&str]| Work::Command(args.iter().map(|a| (*a).to_owned()).collect());
        // Two quick steps both count, as the native `add` commands do.
        state.send(command(&["add", "sub-delay", "0.1"])).unwrap();
        state.send(command(&["add", "sub-delay", "0.1"])).unwrap();
        state
            .send(command(&["add", "audio-delay", "-0.05"]))
            .unwrap();
        assert!((state.snapshot.sub_delay - 0.2).abs() < 1e-9);
        assert!((state.snapshot.audio_delay + 0.05).abs() < 1e-9);
        state
            .send(Work::Property("sub-delay".into(), "0".into(), false))
            .unwrap();
        assert_eq!(state.snapshot.sub_delay, 0.);
        // Invalid steps and other `add` targets change nothing here.
        state.send(command(&["add", "sub-delay", "NaN"])).unwrap();
        state.send(command(&["add", "volume", "5"])).unwrap();
        assert_eq!(state.snapshot.sub_delay, 0.);
        assert_eq!(state.snapshot.volume, 100.);
        state
            .send(Work::Property("loop-file".into(), "inf".into(), false))
            .unwrap();
        assert!(state.snapshot.loop_file);
        state
            .send(Work::Property("loop-file".into(), "no".into(), false))
            .unwrap();
        assert!(!state.snapshot.loop_file);
    }

    #[test]
    fn stop_replies_are_ordered_bounded_and_explicit_on_overload_and_drop() {
        let proxy = PlayerProxy {
            shared: Arc::new(Shared::default()),
            worker: None,
            native: crate::av_engine::Native::new(None),
        };
        proxy.load("one").unwrap();
        proxy.set_property("volume", "37").unwrap();
        let mut first = proxy.stop_and_release();
        proxy.load("two").unwrap();
        let mut second = proxy.stop_and_release();
        assert_eq!(proxy.shared.lock().queue.work.len(), 5);
        assert_eq!(first.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(second.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert_eq!(proxy.snapshot().volume, 37.);
        let mut replies: Vec<_> = (0..COMMAND_LIMIT)
            .map(|_| proxy.stop_and_release())
            .collect();
        assert_eq!(proxy.shared.lock().queue.work.len(), COMMAND_LIMIT + 1);
        assert!(replies.last_mut().unwrap().try_recv().unwrap().is_err());
        drop(proxy);
        assert!(first.try_recv().unwrap().is_err());
        assert!(second.try_recv().unwrap().is_err());
        for reply in &mut replies[..COMMAND_LIMIT - 4] {
            assert!(reply.try_recv().unwrap().is_err());
        }
    }

    #[test]
    fn absolute_seek_defaults_exact_and_preserves_other_native_units() {
        let proxy = PlayerProxy {
            shared: Arc::new(Shared::default()),
            worker: None,
            native: crate::av_engine::Native::new(None),
        };
        proxy.command(&["seek", "3", "absolute"]).unwrap();
        assert!(matches!(
            &proxy.shared.lock().queue.work[0].work,
            Work::Seek(3., true, None)
        ));
        proxy.command(&["seek", "4", "absolute+keyframes"]).unwrap();
        assert!(matches!(
            &proxy.shared.lock().queue.work[0].work,
            Work::Seek(4., false, None)
        ));
        proxy.command(&["seek", "50", "absolute-percent"]).unwrap();
        assert!(
            matches!(&proxy.shared.lock().queue.work[1].work, Work::Command(args) if args[2] == "absolute-percent")
        );
        proxy.command(&["seek", "-1", "absolute"]).unwrap();
        assert!(
            matches!(&proxy.shared.lock().queue.work[2].work, Work::Command(args) if args[1] == "-1")
        );
        assert!(proxy.seek(f64::NAN, true).is_err());
        assert!(proxy.set_property("", "yes").is_err());
    }

    #[test]
    fn event_backlog_is_bounded_and_worker_failure_closes_commands_and_replies() {
        let shared = Arc::new(Shared::default());
        let proxy = PlayerProxy {
            shared: shared.clone(),
            worker: None,
            native: crate::av_engine::Native::new(None),
        };
        for n in 0..10_000 {
            shared
                .lock()
                .event(Some(0), PlayerEvent::Error(n.to_string()));
        }
        assert_eq!(shared.lock().events.len(), COMMAND_LIMIT);
        let mut stopped = proxy.stop_and_release();
        shared.finish(Some("startup failed".into()));
        assert_eq!(stopped.try_recv().unwrap(), Err("startup failed".into()));
        assert!(proxy.load("x").is_err());
        assert!(proxy.seek(1., true).is_err());
        assert!(
            matches!(proxy.poll_events().last(), Some(PlayerEvent::Failed(error)) if error == "startup failed")
        );
    }

    #[test]
    fn optional_property_failures_are_quiet_without_suppressing_required_controls() {
        let proxy = PlayerProxy {
            shared: Arc::new(Shared::default()),
            worker: None,
            native: crate::av_engine::Native::new(None),
        };
        proxy
            .set_optional_property("sub-border-style", "3")
            .unwrap();
        proxy.set_property("sub-border-style", "3").unwrap();
        let state = proxy.shared.lock();
        assert_eq!(state.queue.work.len(), 2);
        assert!(matches!(
            &state.queue.work[0].work,
            Work::Property(_, _, true)
        ));
        assert!(matches!(
            &state.queue.work[1].work,
            Work::Property(_, _, false)
        ));
        drop(state);
        operation_failed(
            &proxy.shared,
            0,
            Some("sub-border-style"),
            "property not found".into(),
        );
        assert!(proxy.poll_events().is_empty());
        operation_failed(&proxy.shared, 0, None, "required control failed".into());
        assert!(
            matches!(proxy.poll_events().as_slice(), [PlayerEvent::Error(error)] if error == "required control failed")
        );
    }

    #[test]
    fn confirmed_seek_reports_supersede_shutdown_and_keeps_snapshot_unmodified() {
        let proxy = PlayerProxy {
            shared: Arc::new(Shared::default()),
            worker: None,
            native: crate::av_engine::Native::new(None),
        };
        proxy.shared.lock().snapshot.position = 42.;
        let mut first = proxy.seek_confirmed(120., true).unwrap();
        assert_eq!(proxy.snapshot().position, 42.);
        assert_eq!(first.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        let mut second = proxy.seek_confirmed(180., true).unwrap();
        assert!(matches!(
            first.try_recv().unwrap(),
            SeekOutcome::Failed { ref error, .. } if error == "Seek superseded"
        ));
        assert_eq!(second.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        drop(proxy);
        assert!(matches!(
            second.try_recv().unwrap(),
            SeekOutcome::Failed { .. }
        ));
    }

    #[test]
    fn seek_fence_requires_native_confirmation_or_matched_eof() {
        let mut fence = trajectory_fence(1., 1.);
        // Command reply alone without restart/position agreement stays pending.
        assert_eq!(
            fence.evaluate(Some(1.5), Duration::from_millis(50), false, true, false, 1),
            SeekFenceOutcome::Pending
        );
        // Restart while still seeking stays pending.
        assert_eq!(
            fence.evaluate(Some(8.02), Duration::from_millis(50), true, false, false, 1),
            SeekFenceOutcome::Pending
        );
        // Restart with matching position and seeking=no confirms native position.
        assert_eq!(
            fence.evaluate(Some(8.03), Duration::from_millis(50), true, true, false, 1),
            SeekFenceOutcome::Confirmed {
                position: 8.03,
                eof: false,
            }
        );
        // Deadline without restart and without no-op match must expire, never confirm.
        assert_eq!(
            fence.evaluate(Some(8.0), SEEK_RECOVERY_TIMEOUT, false, true, false, 1),
            SeekFenceOutcome::Expired
        );
        // Timeout without position agreement expires instead of confirming.
        assert_eq!(
            fence.evaluate(Some(2.0), SEEK_RECOVERY_TIMEOUT, true, true, false, 1),
            SeekFenceOutcome::Expired
        );
        // Mid-file target never counts as matched EOF even if eof-reached flips.
        assert!(!fence.matches_eof(true, 1));
        assert_eq!(
            fence.evaluate(Some(59.5), Duration::from_millis(50), false, true, true, 1),
            SeekFenceOutcome::Pending
        );
        // End-of-file target under keep-open=yes confirms full duration via fresh
        // eof-reached even when the last decoded frame sits >50ms before duration.
        fence.target = 60.0;
        assert!(fence.matches_eof(true, 1));
        assert_eq!(
            fence.evaluate(Some(59.5), Duration::from_millis(50), false, true, true, 1),
            SeekFenceOutcome::Confirmed {
                position: 60.0,
                eof: true,
            }
        );
        // Wrong request or incomplete command must not confirm via eof-reached.
        assert_eq!(
            fence.evaluate(Some(59.5), Duration::from_millis(50), false, true, true, 2),
            SeekFenceOutcome::Pending
        );
        assert!(!fence.matches_eof(false, 1));
        assert!(!fence.matches_eof(true, 2));
        fence.command_completed = false;
        assert!(!fence.matches_eof(true, 1));
        assert_eq!(
            fence.evaluate(Some(59.5), Duration::from_millis(50), false, true, true, 1),
            SeekFenceOutcome::Pending
        );
        // A confirmed no-op seek must wait for mpv command completion before retiring.
        let (reply_tx, _reply_rx) = oneshot::channel();
        let mut noop_fence = trajectory_fence(8.0, 1.);
        noop_fence.no_op = true;
        noop_fence.command_completed = false;
        noop_fence.reply = Some(reply_tx);
        assert_eq!(
            noop_fence.evaluate(Some(8.0), Duration::from_millis(10), false, true, false, 1),
            SeekFenceOutcome::Pending
        );
        noop_fence.command_completed = true;
        assert_eq!(
            noop_fence.evaluate(Some(8.0), Duration::from_millis(10), false, true, false, 1),
            SeekFenceOutcome::Confirmed {
                position: 8.0,
                eof: false,
            }
        );
        // Retained EOF confirmation stays confirmed across a retried publish.
        noop_fence.eof_confirmed = Some(60.0);
        assert_eq!(
            noop_fence.evaluate(
                Some(59.5),
                Duration::from_millis(20),
                false,
                false,
                false,
                1
            ),
            SeekFenceOutcome::Confirmed {
                position: 60.0,
                eof: true,
            }
        );
        // Concurrent revision bump (such as set_render_target) makes publish return false.
        let mut state = State::default();
        state.transition(Work::load("clip".into())).unwrap();
        state.queue.work.clear();
        let req = state.requested;
        let stale_rev = state.revision;
        state.revision = state.revision.wrapping_add(1);
        assert!(!state.publish(req, stale_rev, PlaybackSnapshot::default()));
        assert!(state.publish(req, state.revision, PlaybackSnapshot::default()));
    }

    #[test]
    #[ignore = "requires native libmpv"]
    fn keep_open_credits_seek_to_duration_confirms_via_eof_reached() {
        // 20 frames of 16x16 YUV420 at 2 fps => duration 10.0s, last decoded frame at 9.5s
        // (500ms before duration, outside SEEK_POSITION_TOLERANCE).
        let dir = tempfile::tempdir().unwrap();
        let video_path = dir.path().join("credits_eof.y4m");
        let mut bytes = Vec::from(&b"YUV4MPEG2 W16 H16 F2:1 Ip A1:1 C420jpeg\n"[..]);
        let frame = vec![0u8; 16 * 16 + 2 * 8 * 8];
        for _ in 0..20 {
            bytes.extend_from_slice(b"FRAME\n");
            bytes.extend_from_slice(&frame);
        }
        std::fs::write(&video_path, &bytes).unwrap();

        let opener: Arc<StreamOpener> = Arc::new(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "unused in local test",
            ))
        });
        let (proxy, frames) = PlayerProxy::start(opener, None).unwrap();
        let _frames = frames.blocking_recv().unwrap().unwrap();
        proxy.load(video_path.to_str().unwrap()).unwrap();
        proxy.set_render_target(32, 32);

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut loaded = false;
        while Instant::now() < deadline {
            for event in proxy.poll_events() {
                if matches!(event, PlayerEvent::FileLoaded) {
                    loaded = true;
                }
            }
            if loaded && proxy.snapshot().duration > 0. {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let duration = proxy.snapshot().duration;
        assert!(
            loaded && duration >= 9.0,
            "test video did not load cleanly: snap={:?}",
            proxy.snapshot()
        );
        assert!(
            !proxy.snapshot().eof,
            "video should not be at EOF before credits skip: snap={:?}",
            proxy.snapshot()
        );

        let mut rx = proxy.seek_confirmed(duration, true).unwrap();
        let seek_deadline = Instant::now() + Duration::from_secs(12);
        let outcome = loop {
            match rx.try_recv() {
                Ok(outcome) => break outcome,
                Err(oneshot::error::TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < seek_deadline,
                        "credits seek to exact duration timed out under keep-open=yes: snap={:?}",
                        proxy.snapshot()
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    panic!("seek confirmation channel closed unexpectedly");
                }
            }
        };
        assert!(
            matches!(outcome, SeekOutcome::Confirmed(pos) if (pos - duration).abs() < 1e-6),
            "expected Confirmed at full duration {duration}, got {outcome:?}; snap={:?}",
            proxy.snapshot()
        );
        assert!(
            proxy.snapshot().eof,
            "keep-open=yes credits skip to exact duration should report eof-reached: snap={:?}",
            proxy.snapshot()
        );
    }
}
