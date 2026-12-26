//! Authenticated loopback bridge for BufferButler.
//!
//! Reads `<config_dir>/bufferbutler.json` (mode 0600, written by BufferButler),
//! sends local playback checkpoints (`loaded`, `progress`, `paused`, `ended`,
//! `closed`) to BufferButler's loopback listener, and applies returned intro/
//! credits skip markers, one-shot start positions, and catalog episode sequencing.
//!
//! When no valid pairing file is present, no background worker is started and
//! no network requests are made.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:37891/playback";
const POLL_INTERVAL: Duration = Duration::from_secs(4);
const CONFIG_CHECK_INTERVAL: Duration = Duration::from_secs(3);
const MAX_QUEUE_LENGTH: usize = 64;
const MAX_ATTEMPTS: u32 = 4;
const MAX_QUEUE_AGE: Duration = Duration::from_secs(10 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_millis(800);
const EOF_REPLY_TIMEOUT: Duration = Duration::from_millis(3250);
const SKIP_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);
const START_POSITION_MAX_AGE: Duration = Duration::from_secs(10);
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_TOKEN_LEN: usize = 512;
const MAX_PATH_LEN: usize = 16_384;
const MAX_INTRO_SPAN: f64 = 600.0;
const MAX_CREDITS_SPAN: f64 = 900.0;

#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedConfig {
    pub endpoint: String,
    pub pairing_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawConfigFile {
    endpoint: Option<String>,
    pairing_token: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Marker {
    pub start: f64,
    pub end: f64,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize)]
struct RawMarker {
    start: f64,
    end: f64,
    source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipKind {
    Intro,
    Credits,
}

impl SkipKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intro => "intro",
            Self::Credits => "credits",
        }
    }

    pub fn button_label(self) -> &'static str {
        match self {
            Self::Intro => "Intro überspringen",
            Self::Credits => "Abspann überspringen",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkipSegment {
    pub generation: u64,
    pub kind: SkipKind,
    pub marker: Marker,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QueuedEpisode {
    pub path: PathBuf,
    pub start: f64,
}

#[derive(Clone, Debug, Deserialize)]
struct RawQueuedEpisode {
    path: String,
    start: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct ChapterInfo<'a> {
    pub title: &'a str,
    pub time: f64,
}

#[derive(Clone, Debug)]
pub struct PlaybackState<'a> {
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub speed: f64,
    pub chapters: &'a [ChapterInfo<'a>],
}

#[derive(Clone, Debug, PartialEq)]
pub struct TickActions {
    pub seek_to: Option<f64>,
    pub eof_decision: Option<EofDecision>,
    pub ui_changed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EofDecision {
    /// BufferButler is unpaired or does not control episode sequencing for this item.
    Unmanaged,
    /// Waiting briefly for BufferButler's reply to `ended` before deciding.
    Pending,
    /// BufferButler controls sequencing and says playback should stop at EOF.
    Stop,
    /// BufferButler controls sequencing and queued this next episode with start time.
    Queue(QueuedEpisode),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackEventPayload {
    #[serde(rename = "sessionID")]
    pub session_id: String,
    pub sequence: u64,
    pub event: &'static str,
    pub player: &'static str,
    pub path: String,
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub timestamp: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seeking: Option<bool>,
    pub speed: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<&'static str>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PlaybackReplyPayload {
    #[serde(default)]
    ok: bool,
    intro: Option<RawMarker>,
    credits: Option<RawMarker>,
    next_episode: Option<RawQueuedEpisode>,
    #[serde(default)]
    controls_episode_sequence: bool,
    start_position: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSignature {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    mode: u32,
}

impl FileSignature {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            ino: std::os::unix::fs::MetadataExt::ino(meta),
            #[cfg(unix)]
            mode: std::os::unix::fs::MetadataExt::mode(meta),
        }
    }
}

/// Default location for BufferButler's Flick pairing file: beside Flick's `settings.json`.
pub fn default_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FLICK_BUFFERBUTLER_CONFIG")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    if let Some(settings) = std::env::var_os("FLICK_SETTINGS_PATH")
        && let Some(parent) = PathBuf::from(settings).parent()
    {
        return Some(parent.join("bufferbutler.json"));
    }
    directories::ProjectDirs::from("app", "Flick", "Flick")
        .map(|dirs| dirs.config_dir().join("bufferbutler.json"))
}

/// Parses and validates `bufferbutler.json`, rejecting non-loopback endpoints and invalid tokens.
pub fn parse_config(bytes: &[u8]) -> Option<ValidatedConfig> {
    let raw: RawConfigFile = serde_json::from_slice(bytes).ok()?;
    let token = raw.pairing_token.trim();
    if token.is_empty()
        || token.len() > MAX_TOKEN_LEN
        || token.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let endpoint_str = raw
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_ENDPOINT);
    let url = reqwest::Url::parse(endpoint_str).ok()?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/playback"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let port = url.port()?;
    if port == 0 {
        return None;
    }
    let host = url.host_str()?;
    if !matches!(host, "127.0.0.1" | "::1" | "[::1]") {
        return None;
    }
    Some(ValidatedConfig {
        endpoint: url.to_string(),
        pairing_token: token.to_owned(),
    })
}

fn validate_marker(raw: &RawMarker, allowed_sources: &[&str], kind: SkipKind) -> Option<Marker> {
    if !allowed_sources.contains(&raw.source.as_str()) {
        return None;
    }
    let max_span = match kind {
        SkipKind::Intro => MAX_INTRO_SPAN,
        SkipKind::Credits => MAX_CREDITS_SPAN,
    };
    if !raw.start.is_finite()
        || !raw.end.is_finite()
        || raw.start < 0.0
        || raw.end <= raw.start
        || raw.end - raw.start > max_span
    {
        return None;
    }
    Some(Marker {
        start: raw.start,
        end: raw.end,
        source: raw.source.clone(),
    })
}

fn bounded_marker(marker: Option<&Marker>, duration: f64, kind: SkipKind) -> Option<&Marker> {
    let marker = marker?;
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    match kind {
        SkipKind::Intro => (marker.end < duration).then_some(marker),
        SkipKind::Credits => {
            (marker.end <= duration && marker.start >= duration / 2.0).then_some(marker)
        }
    }
}

/// Detects an explicit intro/opening or credits/ending chapter using the same
/// word-boundary rules as BufferButler's IINA companion.
pub fn chapter_marker(
    chapters: &[ChapterInfo<'_>],
    duration: f64,
    kind: SkipKind,
) -> Option<Marker> {
    if chapters.is_empty() || !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    for (index, chapter) in chapters.iter().enumerate() {
        let next = chapters.get(index + 1);
        if is_post_credits_title(chapter.title) {
            continue;
        }
        if !matches_chapter_kind(chapter.title, kind) {
            continue;
        }
        if next.is_none() && kind != SkipKind::Credits {
            continue;
        }
        let end = next.map_or(duration, |n| n.time);
        let raw = RawMarker {
            start: chapter.time,
            end,
            source: "chapter".to_owned(),
        };
        if let Some(marker) = validate_marker(&raw, &["chapter"], kind)
            && bounded_marker(Some(&marker), duration, kind).is_some()
        {
            return Some(marker);
        }
    }
    None
}

fn ascii_tokens(title: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn is_post_credits_title(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace() && *ch != '-')
        .collect();
    compact.contains("postcredits") || compact.contains("aftercredits")
}

fn matches_chapter_kind(title: &str, kind: SkipKind) -> bool {
    let tokens = ascii_tokens(title);
    match kind {
        SkipKind::Intro => tokens
            .iter()
            .any(|t| matches!(t.as_str(), "intro" | "opening" | "op")),
        SkipKind::Credits => tokens.iter().any(|t| {
            matches!(
                t.as_str(),
                "credits" | "ending" | "outro" | "ed" | "abspann"
            )
        }),
    }
}

fn validate_next_episode(raw: &RawQueuedEpisode, current_path: &str) -> Option<QueuedEpisode> {
    if !raw.path.starts_with('/')
        || raw.path.len() >= MAX_PATH_LEN
        || raw.path.contains('\0')
        || raw.path == current_path
        || !raw.start.is_finite()
        || raw.start < 0.0
    {
        return None;
    }
    Some(QueuedEpisode {
        path: PathBuf::from(&raw.path),
        start: raw.start,
    })
}

fn generate_session_id() -> String {
    let a = getrandom::u64().unwrap_or(0x4275_6666_6572_4275);
    let b = getrandom::u64().unwrap_or(0x466c_6963_6b5f_4272);
    format!("flick-{a:016x}-{b:016x}")
}

fn unix_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

struct ActiveFile {
    path: String,
    generation: u64,
    position: f64,
    duration: f64,
    paused: bool,
    speed: f64,
    server_intro: Option<Marker>,
    chapter_intro: Option<Marker>,
    server_credits: Option<Marker>,
    chapter_credits: Option<Marker>,
    marker_sequence: u64,
    next_episode: Option<QueuedEpisode>,
    controls_episode_sequence: bool,
    applied_start_position: bool,
    manual_seek_seen: bool,
    loaded_at: Instant,
    skip_pending_end: Option<(f64, Instant)>,
    pending_eof_decision: Option<(u64, Instant)>,
    eof_unpaired_fallback: bool,
    last_progress_sent: Instant,
    chapter_count: usize,
    chapter_duration: f64,
}

impl ActiveFile {
    fn current_skip(&self) -> Option<SkipSegment> {
        if self.skip_pending_end.is_some() {
            return None;
        }
        let intro = bounded_marker(self.server_intro.as_ref(), self.duration, SkipKind::Intro)
            .or_else(|| {
                bounded_marker(self.chapter_intro.as_ref(), self.duration, SkipKind::Intro)
            });
        if let Some(marker) = intro
            && self.position >= marker.start
            && self.position < marker.end
        {
            return Some(SkipSegment {
                generation: self.generation,
                kind: SkipKind::Intro,
                marker: marker.clone(),
            });
        }
        let credits = bounded_marker(
            self.server_credits.as_ref(),
            self.duration,
            SkipKind::Credits,
        )
        .or_else(|| {
            bounded_marker(
                self.chapter_credits.as_ref(),
                self.duration,
                SkipKind::Credits,
            )
        });
        if let Some(marker) = credits
            && self.position >= marker.start
            && self.position < marker.end
        {
            return Some(SkipSegment {
                generation: self.generation,
                kind: SkipKind::Credits,
                marker: marker.clone(),
            });
        }
        None
    }
}

enum WorkerCommand {
    Send {
        config: ValidatedConfig,
        pairing_generation: u64,
        generation: u64,
        payload: PlaybackEventPayload,
    },
    Reset,
    Shutdown {
        final_event: Option<(ValidatedConfig, PlaybackEventPayload)>,
        ack: SyncSender<()>,
    },
}

struct BridgeReply {
    pairing_generation: u64,
    generation: u64,
    sequence: u64,
    path: String,
    event_name: &'static str,
    reply: PlaybackReplyPayload,
}

struct WorkerHandle {
    tx: tokio::sync::mpsc::UnboundedSender<WorkerCommand>,
    rx: Receiver<BridgeReply>,
    thread: Option<JoinHandle<()>>,
}

struct QueuedEvent {
    config: ValidatedConfig,
    pairing_generation: u64,
    generation: u64,
    payload: PlaybackEventPayload,
    attempts: u32,
    created_at: Instant,
}

impl QueuedEvent {
    fn priority(&self) -> u8 {
        if self.payload.event == "progress" && self.payload.seeking != Some(true) {
            0
        } else if matches!(self.payload.event, "loaded" | "paused") {
            1
        } else {
            2
        }
    }
}

impl WorkerHandle {
    fn start() -> Option<Self> {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (reply_tx, reply_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("bufferbutler-bridge".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(error) => {
                        tracing::warn!(%error, "Could not start BufferButler bridge runtime");
                        return;
                    }
                };
                runtime.block_on(run_worker(cmd_rx, reply_tx));
            })
            .ok()?;
        Some(Self {
            tx: cmd_tx,
            rx: reply_rx,
            thread: Some(thread),
        })
    }

    fn send(&self, command: WorkerCommand) {
        let _ = self.tx.send(command);
    }

    fn shutdown(&mut self, final_event: Option<(ValidatedConfig, PlaybackEventPayload)>) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let acked = self
            .tx
            .send(WorkerCommand::Shutdown {
                final_event,
                ack: ack_tx,
            })
            .is_ok()
            && ack_rx
                .recv_timeout(SHUTDOWN_FLUSH_TIMEOUT + Duration::from_millis(200))
                .is_ok();
        if let Some(handle) = self.thread.take()
            && acked
        {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shutdown(None);
        }
    }
}

fn trim_queue(queue: &mut VecDeque<QueuedEvent>) {
    let now = Instant::now();
    queue.retain(|item| now.saturating_duration_since(item.created_at) <= MAX_QUEUE_AGE);
    while queue.len() > MAX_QUEUE_LENGTH {
        let mut drop_index = 0usize;
        let mut lowest = u8::MAX;
        for (idx, item) in queue.iter().enumerate() {
            let prio = item.priority();
            if prio < lowest {
                lowest = prio;
                drop_index = idx;
                if prio == 0 {
                    break;
                }
            }
        }
        queue.remove(drop_index);
    }
}

fn enqueue_event(queue: &mut VecDeque<QueuedEvent>, item: QueuedEvent) {
    let coalescable = item.payload.event == "progress" && item.payload.seeking != Some(true);
    if coalescable
        && let Some(last) = queue.back_mut()
        && last.payload.event == "progress"
        && last.payload.seeking != Some(true)
        && last.payload.path == item.payload.path
        && last.generation == item.generation
        && last.attempts == 0
    {
        *last = item;
    } else {
        queue.push_back(item);
    }
    trim_queue(queue);
}

enum SendOutcome {
    Delivered(Option<PlaybackReplyPayload>),
    PermanentFailure,
    RetryableFailure,
}

async fn post_event(
    client: &reqwest::Client,
    config: &ValidatedConfig,
    payload: &PlaybackEventPayload,
    timeout: Duration,
) -> SendOutcome {
    let body = match serde_json::to_vec(payload) {
        Ok(bytes) => bytes,
        Err(_) => return SendOutcome::PermanentFailure,
    };
    let response = match client
        .post(&config.endpoint)
        .timeout(timeout)
        .header("Authorization", format!("Bearer {}", config.pairing_token))
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return SendOutcome::RetryableFailure,
    };
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(_) => return SendOutcome::RetryableFailure,
        };
        if bytes.is_empty() {
            return SendOutcome::RetryableFailure;
        }
        match serde_json::from_slice::<PlaybackReplyPayload>(&bytes) {
            Ok(reply) => SendOutcome::Delivered(Some(reply)),
            Err(_) => SendOutcome::RetryableFailure,
        }
    } else if (400..500).contains(&status) && status != 408 && status != 429 {
        SendOutcome::PermanentFailure
    } else {
        SendOutcome::RetryableFailure
    }
}

async fn run_worker(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<WorkerCommand>,
    reply_tx: mpsc::Sender<BridgeReply>,
) {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "Could not build BufferButler HTTP client");
            return;
        }
    };
    let mut queue: VecDeque<QueuedEvent> = VecDeque::new();
    let mut retry_at: Option<tokio::time::Instant> = None;
    let mut warned_unavailable = false;

    loop {
        if retry_at.is_none() && !queue.is_empty() {
            trim_queue(&mut queue);
            if let Some(mut item) = queue.pop_front() {
                item.attempts += 1;
                enum InFlightResult {
                    Outcome(SendOutcome),
                    Reset,
                    Shutdown {
                        final_event: Option<(ValidatedConfig, PlaybackEventPayload)>,
                        ack: SyncSender<()>,
                        deadline: Instant,
                        retry_in_flight: bool,
                    },
                    Closed,
                }
                let result = {
                    let send_fut =
                        post_event(&client, &item.config, &item.payload, REQUEST_TIMEOUT);
                    tokio::pin!(send_fut);
                    loop {
                        tokio::select! {
                            biased;
                            cmd = cmd_rx.recv() => {
                                match cmd {
                                    Some(WorkerCommand::Shutdown { final_event, ack }) => {
                                        let deadline = Instant::now() + SHUTDOWN_FLUSH_TIMEOUT;
                                        // Give an already-in-flight high-priority skip/ended checkpoint
                                        // a bounded slice of the shutdown budget to finish cleanly, while
                                        // immediately cancelling slow lower-priority requests.
                                        let high_priority = item.payload.skipped.is_some()
                                            || item.payload.event == "ended";
                                        let retry_in_flight = if high_priority {
                                            let wait = Duration::from_millis(400)
                                                .min(deadline.saturating_duration_since(Instant::now()));
                                            matches!(
                                                tokio::time::timeout(wait, &mut send_fut).await,
                                                Ok(SendOutcome::RetryableFailure)
                                            )
                                        } else {
                                            false
                                        };
                                        break InFlightResult::Shutdown {
                                            final_event,
                                            ack,
                                            deadline,
                                            retry_in_flight,
                                        };
                                    }
                                    Some(WorkerCommand::Reset) => {
                                        let _ = handle_command(
                                            WorkerCommand::Reset,
                                            &client,
                                            &mut queue,
                                            &mut retry_at,
                                            &mut warned_unavailable,
                                        )
                                        .await;
                                        break InFlightResult::Reset;
                                    }
                                    Some(other) => {
                                        let _ = handle_command(
                                            other,
                                            &client,
                                            &mut queue,
                                            &mut retry_at,
                                            &mut warned_unavailable,
                                        )
                                        .await;
                                    }
                                    None => break InFlightResult::Closed,
                                }
                            }
                            outcome = &mut send_fut => break InFlightResult::Outcome(outcome),
                        }
                    }
                };
                let outcome = match result {
                    InFlightResult::Outcome(outcome) => outcome,
                    InFlightResult::Reset => continue,
                    InFlightResult::Closed => return,
                    InFlightResult::Shutdown {
                        final_event,
                        ack,
                        deadline,
                        retry_in_flight,
                    } => {
                        if retry_in_flight {
                            queue.push_front(item);
                        }
                        flush_shutdown(&client, &mut queue, final_event, deadline, ack).await;
                        return;
                    }
                };
                match outcome {
                    SendOutcome::Delivered(reply) => {
                        warned_unavailable = false;
                        if let Some(reply) = reply {
                            let _ = reply_tx.send(BridgeReply {
                                pairing_generation: item.pairing_generation,
                                generation: item.generation,
                                sequence: item.payload.sequence,
                                path: item.payload.path,
                                event_name: item.payload.event,
                                reply,
                            });
                        }
                    }
                    SendOutcome::PermanentFailure => {
                        if !warned_unavailable {
                            warned_unavailable = true;
                            tracing::warn!(
                                "BufferButler rejected playback update; check Flick pairing"
                            );
                        }
                    }
                    SendOutcome::RetryableFailure => {
                        if !warned_unavailable {
                            warned_unavailable = true;
                            tracing::debug!(
                                "BufferButler is unavailable; playback updates will retry briefly"
                            );
                        }
                        if item.attempts < MAX_ATTEMPTS {
                            let backoff_secs = 1u64 << (item.attempts - 1);
                            retry_at = Some(
                                tokio::time::Instant::now() + Duration::from_secs(backoff_secs),
                            );
                            queue.push_front(item);
                        }
                    }
                }
            }
            // Drain any immediately queued commands before sending the next item.
            while let Ok(cmd) = cmd_rx.try_recv() {
                if handle_command(
                    cmd,
                    &client,
                    &mut queue,
                    &mut retry_at,
                    &mut warned_unavailable,
                )
                .await
                {
                    return;
                }
            }
            continue;
        }

        if let Some(deadline) = retry_at {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    retry_at = None;
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            if handle_command(cmd, &client, &mut queue, &mut retry_at, &mut warned_unavailable).await {
                                return;
                            }
                        }
                        None => return,
                    }
                }
            }
        } else {
            match cmd_rx.recv().await {
                Some(cmd) => {
                    if handle_command(
                        cmd,
                        &client,
                        &mut queue,
                        &mut retry_at,
                        &mut warned_unavailable,
                    )
                    .await
                    {
                        return;
                    }
                }
                None => return,
            }
        }
    }
}

/// Returns `true` when the worker should terminate.
async fn handle_command(
    cmd: WorkerCommand,
    client: &reqwest::Client,
    queue: &mut VecDeque<QueuedEvent>,
    retry_at: &mut Option<tokio::time::Instant>,
    warned_unavailable: &mut bool,
) -> bool {
    match cmd {
        WorkerCommand::Send {
            config,
            pairing_generation,
            generation,
            payload,
        } => {
            enqueue_event(
                queue,
                QueuedEvent {
                    config,
                    pairing_generation,
                    generation,
                    payload,
                    attempts: 0,
                    created_at: Instant::now(),
                },
            );
            false
        }
        WorkerCommand::Reset => {
            queue.clear();
            *retry_at = None;
            *warned_unavailable = false;
            false
        }
        WorkerCommand::Shutdown { final_event, ack } => {
            let deadline = Instant::now() + SHUTDOWN_FLUSH_TIMEOUT;
            flush_shutdown(client, queue, final_event, deadline, ack).await;
            true
        }
    }
}

async fn flush_shutdown(
    client: &reqwest::Client,
    queue: &mut VecDeque<QueuedEvent>,
    final_event: Option<(ValidatedConfig, PlaybackEventPayload)>,
    deadline: Instant,
    ack: SyncSender<()>,
) {
    if let Some((config, payload)) = final_event {
        enqueue_event(
            queue,
            QueuedEvent {
                config,
                pairing_generation: 0,
                generation: 0,
                payload,
                attempts: 0,
                created_at: Instant::now(),
            },
        );
    }
    while let Some(item) = queue.pop_front() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match post_event(client, &item.config, &item.payload, remaining).await {
            SendOutcome::Delivered(_) => {}
            SendOutcome::PermanentFailure => {}
            SendOutcome::RetryableFailure => break,
        }
    }
    let _ = ack.send(());
}

/// UI-owned BufferButler bridge coordinator.
///
/// All calls run on the UI thread; network I/O is isolated in a lazy background worker.
pub struct BufferButlerClient {
    config_path: Option<PathBuf>,
    config_signature: Option<FileSignature>,
    last_config_check: Instant,
    config: Option<ValidatedConfig>,
    pairing_generation: u64,
    session_id: String,
    sequence: u64,
    load_generation: u64,
    current: Option<ActiveFile>,
    worker: Option<WorkerHandle>,
}

impl BufferButlerClient {
    pub fn new(config_path: Option<PathBuf>) -> Self {
        let mut client = Self {
            config_path,
            config_signature: None,
            last_config_check: Instant::now() - CONFIG_CHECK_INTERVAL,
            config: None,
            pairing_generation: 0,
            session_id: generate_session_id(),
            sequence: 0,
            load_generation: 0,
            current: None,
            worker: None,
        };
        client.refresh_config(true);
        client
    }

    pub fn is_paired(&self) -> bool {
        self.config.is_some()
    }

    pub fn active_skip(&self) -> Option<SkipSegment> {
        self.config.as_ref()?;
        self.current.as_ref()?.current_skip()
    }

    /// Refreshes `bufferbutler.json` when its file signature changes.
    fn refresh_config(&mut self, force: bool) {
        if !force && self.last_config_check.elapsed() < CONFIG_CHECK_INTERVAL {
            return;
        }
        self.last_config_check = Instant::now();
        let Some(path) = &self.config_path else {
            return;
        };
        let meta = match fs::metadata(path) {
            Ok(meta) if meta.is_file() => meta,
            _ => {
                if self.config.is_some() || self.config_signature.is_some() {
                    self.config_signature = None;
                    self.apply_config(None, false);
                }
                return;
            }
        };
        let sig = FileSignature::from_metadata(&meta);
        if self.config_signature.as_ref() == Some(&sig) {
            return;
        }
        let had_previous_file = self.config_signature.is_some();
        self.config_signature = Some(sig);
        #[cfg(unix)]
        {
            let mode = std::os::unix::fs::MetadataExt::mode(&meta);
            if mode & 0o077 != 0 {
                tracing::warn!(
                    path = %path.display(),
                    mode = format_args!("{:o}", mode & 0o777),
                    "Ignoring BufferButler pairing file with overly broad permissions"
                );
                self.apply_config(None, false);
                return;
            }
        }
        if meta.len() == 0 || meta.len() > MAX_CONFIG_BYTES {
            self.apply_config(None, false);
            return;
        }
        let parsed = fs::read(path).ok().and_then(|bytes| parse_config(&bytes));
        // Treat an observed file replacement (new inode/mtime/size) as a fresh
        // pairing generation even if BufferButler rewrote the same token.
        self.apply_config(parsed, had_previous_file);
    }

    fn apply_config(&mut self, next: Option<ValidatedConfig>, file_replaced: bool) {
        if self.config == next && !(file_replaced && next.is_some()) {
            return;
        }
        self.config = next;
        self.pairing_generation = self.pairing_generation.wrapping_add(1);
        if let Some(worker) = &self.worker {
            worker.send(WorkerCommand::Reset);
        }
        let mut reissue_eof = false;
        if let Some(current) = &mut self.current {
            current.server_intro = None;
            current.server_credits = None;
            current.next_episode = None;
            current.controls_episode_sequence = false;
            current.skip_pending_end = None;
            if current.pending_eof_decision.take().is_some() {
                if self.config.is_none() {
                    current.eof_unpaired_fallback = true;
                } else {
                    reissue_eof = true;
                }
            }
        }
        if reissue_eof {
            if let Some(sequence) = self.emit("ended", false, None) {
                if let Some(current) = &mut self.current {
                    current.pending_eof_decision = Some((sequence, Instant::now()));
                }
            } else if let Some(current) = &mut self.current {
                current.eof_unpaired_fallback = true;
            }
        }
    }

    fn ensure_worker(&mut self) -> Option<&WorkerHandle> {
        if self.worker.is_none() {
            self.worker = WorkerHandle::start();
        }
        self.worker.as_ref()
    }

    fn emit(
        &mut self,
        event: &'static str,
        seeking: bool,
        skipped: Option<&'static str>,
    ) -> Option<u64> {
        let config = self.config.clone()?;
        let current = self.current.as_ref()?;
        self.sequence = self.sequence.wrapping_add(1);
        let sequence = self.sequence;
        let payload = PlaybackEventPayload {
            session_id: self.session_id.clone(),
            sequence,
            event,
            player: "flick",
            path: current.path.clone(),
            position: sanitize_non_negative(current.position),
            duration: sanitize_non_negative(current.duration),
            paused: current.paused,
            timestamp: unix_timestamp(),
            seeking: seeking.then_some(true),
            speed: sanitize_speed(current.speed),
            skipped,
        };
        let generation = current.generation;
        let pairing_generation = self.pairing_generation;
        let worker = self.ensure_worker()?;
        worker.send(WorkerCommand::Send {
            config,
            pairing_generation,
            generation,
            payload,
        });
        Some(sequence)
    }

    /// Whether this path already has a bridge session, including during an engine handover.
    pub fn is_tracking(&self, path: &Path) -> bool {
        self.current
            .as_ref()
            .is_some_and(|current| Path::new(&current.path) == path)
    }

    /// Called when Flick finishes loading a local file.
    pub fn on_file_loaded(&mut self, path: &Path, state: &PlaybackState<'_>) {
        self.refresh_config(true);
        if self.current.is_some() {
            self.emit("ended", false, None);
            self.current = None;
        }
        let Some(path_str) = path.to_str() else {
            return;
        };
        if !path_str.starts_with('/') || path_str.len() >= MAX_PATH_LEN || path_str.contains('\0') {
            return;
        }
        self.load_generation = self.load_generation.wrapping_add(1);
        let duration = sanitize_non_negative(state.duration);
        let chapter_intro = chapter_marker(state.chapters, duration, SkipKind::Intro);
        let chapter_credits = chapter_marker(state.chapters, duration, SkipKind::Credits);
        self.current = Some(ActiveFile {
            path: path_str.to_owned(),
            generation: self.load_generation,
            position: sanitize_non_negative(state.position),
            duration,
            paused: state.paused,
            speed: sanitize_speed(state.speed),
            server_intro: None,
            chapter_intro,
            server_credits: None,
            chapter_credits,
            marker_sequence: 0,
            next_episode: None,
            controls_episode_sequence: false,
            applied_start_position: false,
            manual_seek_seen: false,
            loaded_at: Instant::now(),
            skip_pending_end: None,
            pending_eof_decision: None,
            eof_unpaired_fallback: false,
            last_progress_sent: Instant::now(),
            chapter_count: state.chapters.len(),
            chapter_duration: duration,
        });
        self.emit("loaded", false, None);
    }

    /// Called before loading a new source so the previous active file closes cleanly.
    pub fn on_file_switching(&mut self, state: &PlaybackState<'_>) {
        if let Some(current) = &mut self.current {
            current.position = sanitize_non_negative(state.position);
            if state.duration.is_finite() && state.duration > 0.0 {
                current.duration = state.duration;
            }
            current.paused = state.paused;
            current.speed = sanitize_speed(state.speed);
        }
        if self.current.is_some() {
            self.emit("ended", false, None);
            self.current = None;
        }
    }

    /// Called when returning from the player view to the library.
    pub fn on_return_to_library(&mut self, state: &PlaybackState<'_>, in_pip: bool) {
        if in_pip {
            return;
        }
        if let Some(current) = &mut self.current {
            current.position = sanitize_non_negative(state.position);
            if state.duration.is_finite() && state.duration > 0.0 {
                current.duration = state.duration;
            }
            current.paused = true;
            current.speed = sanitize_speed(state.speed);
            self.emit("paused", false, None);
        }
    }

    /// Called on every UI tick to drain replies, detect pause transitions, and
    /// send periodic progress checkpoints.
    pub fn on_tick(
        &mut self,
        local_path: Option<&Path>,
        state: &PlaybackState<'_>,
        file_loaded: bool,
        watching: bool,
        scrubbing: bool,
    ) -> TickActions {
        self.refresh_config(false);
        let mut actions = TickActions {
            seek_to: None,
            eof_decision: None,
            ui_changed: false,
        };

        let previous_skip = self.active_skip();
        let mut paused_changed: Option<bool> = None;
        let mut should_poll_progress = false;

        if let Some(current) = &mut self.current {
            let path_matches = file_loaded
                && local_path
                    .and_then(Path::to_str)
                    .is_some_and(|p| p == current.path);
            if path_matches {
                let next_pos = sanitize_non_negative(state.position);
                let next_dur = sanitize_non_negative(state.duration);
                current.position = next_pos;
                if next_dur > 0.0 {
                    current.duration = next_dur;
                }
                current.speed = sanitize_speed(state.speed);

                if current.paused != state.paused {
                    current.paused = state.paused;
                    paused_changed = Some(state.paused);
                }

                if state.chapters.len() != current.chapter_count
                    || (current.duration - current.chapter_duration).abs() > 0.5
                {
                    current.chapter_count = state.chapters.len();
                    current.chapter_duration = current.duration;
                    current.chapter_intro =
                        chapter_marker(state.chapters, current.duration, SkipKind::Intro);
                    current.chapter_credits =
                        chapter_marker(state.chapters, current.duration, SkipKind::Credits);
                }

                if let Some((target_end, requested_at)) = current.skip_pending_end
                    && (current.position >= target_end - 0.25
                        || requested_at.elapsed() > SKIP_SETTLE_TIMEOUT)
                {
                    current.skip_pending_end = None;
                }

                if watching && !scrubbing && current.last_progress_sent.elapsed() >= POLL_INTERVAL {
                    current.last_progress_sent = Instant::now();
                    should_poll_progress = true;
                }
            }
        }

        // Drain all available replies from the background HTTP worker.
        let mut replies = Vec::new();
        if let Some(worker) = &self.worker {
            while let Ok(reply) = worker.rx.try_recv() {
                replies.push(reply);
            }
        }
        if !replies.is_empty() {
            // Re-validate the pairing file signature before applying any reply
            // so deletion or replacement is observed even inside CONFIG_CHECK_INTERVAL.
            self.refresh_config(true);
        }
        for msg in replies {
            let (seek, eof) = self.apply_reply(msg);
            if let Some(seek) = seek {
                actions.seek_to = Some(seek);
            }
            if let Some(eof) = eof {
                actions.eof_decision = Some(eof);
            }
        }

        if actions.eof_decision.is_none()
            && let Some(current) = &mut self.current
        {
            if std::mem::take(&mut current.eof_unpaired_fallback) {
                actions.eof_decision = Some(EofDecision::Unmanaged);
            } else if let Some((_, started)) = current.pending_eof_decision
                && started.elapsed() >= EOF_REPLY_TIMEOUT
            {
                current.pending_eof_decision = None;
                actions.eof_decision = Some(resolve_eof_decision(self.config.is_some(), current));
            }
        }

        if let Some(paused) = paused_changed {
            self.emit(if paused { "paused" } else { "progress" }, false, None);
            if let Some(current) = &mut self.current {
                current.last_progress_sent = Instant::now();
            }
        } else if should_poll_progress {
            self.emit("progress", false, None);
        }

        if self.active_skip() != previous_skip {
            actions.ui_changed = true;
        }
        actions
    }

    fn apply_reply(&mut self, msg: BridgeReply) -> (Option<f64>, Option<EofDecision>) {
        if self.config.is_none() || msg.pairing_generation != self.pairing_generation {
            return (None, None);
        }
        let Some(current) = self.current.as_mut() else {
            return (None, None);
        };
        if msg.generation != current.generation
            || msg.path != current.path
            || !msg.reply.ok
            || msg.sequence < current.marker_sequence
        {
            return (None, None);
        }
        current.marker_sequence = msg.sequence;
        current.server_intro = msg.reply.intro.as_ref().and_then(|m| {
            validate_marker(m, &["introdb", "theintrodb", "manual"], SkipKind::Intro)
        });
        current.server_credits = msg
            .reply
            .credits
            .as_ref()
            .and_then(|m| validate_marker(m, &["introdb", "theintrodb"], SkipKind::Credits));
        current.controls_episode_sequence = msg.reply.controls_episode_sequence;
        current.next_episode = msg
            .reply
            .next_episode
            .as_ref()
            .and_then(|n| validate_next_episode(n, &current.path));

        let mut seek_to = None;
        if msg.event_name == "loaded"
            && !current.applied_start_position
            && !current.manual_seek_seen
            && current.loaded_at.elapsed() <= START_POSITION_MAX_AGE
            && let Some(start) = msg.reply.start_position
            && start.is_finite()
            && start >= 0.0
        {
            current.applied_start_position = true;
            let target = if current.duration > 0.0 {
                start.min((current.duration - 1.0).max(0.0))
            } else {
                start
            };
            if (current.position - target).abs() > 1.0 {
                current.position = target;
                seek_to = Some(target);
            }
        }

        let eof_decision = if msg.event_name == "ended"
            && current
                .pending_eof_decision
                .is_some_and(|(seq, _)| seq == msg.sequence)
        {
            current.pending_eof_decision = None;
            Some(resolve_eof_decision(self.config.is_some(), current))
        } else {
            None
        };
        (seek_to, eof_decision)
    }

    /// Cancels a pending EOF decision when the user seeks back or replays.
    pub fn cancel_eof(&mut self) {
        if let Some(current) = &mut self.current {
            current.pending_eof_decision = None;
            current.eof_unpaired_fallback = false;
        }
    }

    /// Called right after a user-initiated or BufferButler-directed seek so
    /// BufferButler does not credit the jumped interval as watched playback.
    pub fn on_seek(
        &mut self,
        target_position: f64,
        state: &PlaybackState<'_>,
        user_initiated: bool,
    ) {
        if let Some(current) = &mut self.current {
            if user_initiated {
                current.manual_seek_seen = true;
                current.pending_eof_decision = None;
                current.eof_unpaired_fallback = false;
            }
            current.position = sanitize_non_negative(target_position);
            if state.duration.is_finite() && state.duration > 0.0 {
                current.duration = state.duration;
            }
            current.paused = state.paused;
            current.speed = sanitize_speed(state.speed);
            current.last_progress_sent = Instant::now();
            self.emit("progress", true, None);
        }
    }

    /// Validates a Skip Intro / Skip Credits click and returns the target position
    /// in seconds without emitting yet. Call [`Self::confirm_skip`] only after libmpv
    /// accepts the seek so a failed seek never credits a credits skip.
    pub fn prepare_skip(
        &mut self,
        generation: u64,
        kind: SkipKind,
        state: &PlaybackState<'_>,
    ) -> Option<f64> {
        self.config.as_ref()?;
        let current = self.current.as_mut()?;
        if current.generation != generation || current.skip_pending_end.is_some() {
            return None;
        }
        current.position = sanitize_non_negative(state.position);
        if state.duration.is_finite() && state.duration > 0.0 {
            current.duration = state.duration;
        }
        current.paused = state.paused;
        current.speed = sanitize_speed(state.speed);

        let segment = current.current_skip()?;
        if segment.kind != kind {
            return None;
        }
        Some(segment.marker.end)
    }

    /// Records a confirmed skip seek and reports it to BufferButler.
    pub fn confirm_skip(
        &mut self,
        generation: u64,
        kind: SkipKind,
        target: f64,
        state: &PlaybackState<'_>,
    ) {
        let Some(current) = &mut self.current else {
            return;
        };
        if current.generation != generation {
            return;
        }
        current.manual_seek_seen = true;
        current.position = sanitize_non_negative(target);
        if state.duration.is_finite() && state.duration > 0.0 {
            current.duration = state.duration;
        }
        current.paused = state.paused;
        current.speed = sanitize_speed(state.speed);
        current.skip_pending_end = Some((current.position, Instant::now()));
        current.last_progress_sent = Instant::now();
        self.emit("progress", true, Some(kind.as_str()));
    }

    /// Called when playback reaches EOF. Reports `ended` and, when paired, waits
    /// briefly for the reply to `ended` (which reflects finished readability probes)
    /// via [`TickActions::eof_decision`].
    pub fn on_eof(&mut self, state: &PlaybackState<'_>) -> EofDecision {
        let Some(current) = &mut self.current else {
            return EofDecision::Unmanaged;
        };
        current.position = sanitize_non_negative(state.position);
        if state.duration.is_finite() && state.duration > 0.0 {
            current.duration = state.duration;
        }
        current.paused = state.paused;
        current.speed = sanitize_speed(state.speed);
        if self.config.is_none() {
            return EofDecision::Unmanaged;
        }
        if let Some(sequence) = self.emit("ended", false, None) {
            if let Some(current) = &mut self.current {
                current.pending_eof_decision = Some((sequence, Instant::now()));
            }
            EofDecision::Pending
        } else {
            EofDecision::Unmanaged
        }
    }

    /// Flushes a final `closed` checkpoint (bounded to 800 ms) and stops the worker.
    pub fn shutdown(&mut self, state: &PlaybackState<'_>) {
        let final_event = match (&self.config, &mut self.current) {
            (Some(config), Some(current)) => {
                current.position = sanitize_non_negative(state.position);
                if state.duration.is_finite() && state.duration > 0.0 {
                    current.duration = state.duration;
                }
                current.paused = true;
                current.speed = sanitize_speed(state.speed);
                self.sequence = self.sequence.wrapping_add(1);
                Some((
                    config.clone(),
                    PlaybackEventPayload {
                        session_id: self.session_id.clone(),
                        sequence: self.sequence,
                        event: "closed",
                        player: "flick",
                        path: current.path.clone(),
                        position: current.position,
                        duration: current.duration,
                        paused: true,
                        timestamp: unix_timestamp(),
                        seeking: None,
                        speed: current.speed,
                        skipped: None,
                    },
                ))
            }
            _ => None,
        };
        self.current = None;
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown(final_event);
        }
    }
}

fn resolve_eof_decision(paired: bool, current: &ActiveFile) -> EofDecision {
    if paired && current.controls_episode_sequence {
        match current.next_episode.clone() {
            Some(next) => EofDecision::Queue(next),
            None => EofDecision::Stop,
        }
    } else {
        EofDecision::Unmanaged
    }
}

fn sanitize_non_negative(value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        0.0
    }
}

fn sanitize_speed(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config_accepts_loopback_and_rejects_remote_or_malformed() {
        let valid = br#"{"pairingToken":"  abc-123  "}"#;
        let parsed = parse_config(valid).expect("default endpoint should work");
        assert_eq!(parsed.endpoint, DEFAULT_ENDPOINT);
        assert_eq!(parsed.pairing_token, "abc-123");

        let custom = br#"{"endpoint":"http://127.0.0.1:41234/playback","pairingToken":"tok"}"#;
        assert_eq!(
            parse_config(custom).unwrap().endpoint,
            "http://127.0.0.1:41234/playback"
        );

        let rejected = [
            r#"{"pairingToken":""}"#,
            r#"{"pairingToken":"a\nb"}"#,
            r#"{"endpoint":"http://localhost:37891/playback","pairingToken":"tok"}"#,
            r#"{"endpoint":"http://192.168.1.5:37891/playback","pairingToken":"tok"}"#,
            r#"{"endpoint":"https://127.0.0.1:37891/playback","pairingToken":"tok"}"#,
            r#"{"endpoint":"http://127.0.0.1:37891/other","pairingToken":"tok"}"#,
            r#"{"endpoint":"http://user:pass@127.0.0.1:37891/playback","pairingToken":"tok"}"#,
            r#"{"endpoint":"http://127.0.0.1:37891/playback?x=1","pairingToken":"tok"}"#,
        ];
        for raw in rejected {
            assert!(parse_config(raw.as_bytes()).is_none(), "must reject {raw}");
        }
    }

    #[test]
    fn chapter_detection_matches_op_ed_and_skips_post_credits() {
        let chapters = [
            ChapterInfo {
                title: "Prologue",
                time: 0.0,
            },
            ChapterInfo {
                title: "OP",
                time: 90.0,
            },
            ChapterInfo {
                title: "Part A",
                time: 180.0,
            },
            ChapterInfo {
                title: "Episode Stop",
                time: 600.0,
            },
            ChapterInfo {
                title: "ED",
                time: 1290.0,
            },
            ChapterInfo {
                title: "Post-Credits Scene",
                time: 1380.0,
            },
        ];
        let intro = chapter_marker(&chapters, 1420.0, SkipKind::Intro).unwrap();
        assert_eq!(intro.start, 90.0);
        assert_eq!(intro.end, 180.0);
        assert_eq!(intro.source, "chapter");

        let credits = chapter_marker(&chapters, 1420.0, SkipKind::Credits).unwrap();
        assert_eq!(credits.start, 1290.0);
        assert_eq!(credits.end, 1380.0);
        assert_eq!(credits.source, "chapter");

        // Ending chapter that runs to EOF uses total duration.
        let to_eof = [
            ChapterInfo {
                title: "Main",
                time: 0.0,
            },
            ChapterInfo {
                title: "Abspann",
                time: 1320.0,
            },
        ];
        let eof_credits = chapter_marker(&to_eof, 1420.0, SkipKind::Credits).unwrap();
        assert_eq!(eof_credits.start, 1320.0);
        assert_eq!(eof_credits.end, 1420.0);

        // Early chapter named "Credits" before midpoint must not skip story content.
        let early = [
            ChapterInfo {
                title: "Credits",
                time: 30.0,
            },
            ChapterInfo {
                title: "Act 1",
                time: 120.0,
            },
        ];
        assert!(chapter_marker(&early, 1420.0, SkipKind::Credits).is_none());
    }
}
