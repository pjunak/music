use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use music_domain::{
    ClockSample, DomainEvent, LibraryGeneration, LoopMode, LoopingSfx, PersistenceIntent,
    PlaybackCommand, PlaybackError, PlaybackState, ReductionContext, ShuffleMode, TrackId,
    materialize_positions, reduce,
};
use rand::RngExt;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::library::LibraryCatalogTrack;
use crate::modes::ModeCatalogPublication;

use super::persistence::{
    PlaybackStateStore, StoreCompareAndSwap, decode_persisted_state, encode_persisted_state,
};

const MAX_CLIENT_ID_LENGTH: usize = 64;
const MAX_CLIENT_NAME_LENGTH: usize = 128;
const DEFAULT_TRACK_END_GRACE: Duration = Duration::from_millis(750);
const DEFAULT_INTERRUPT_UNKNOWN_DURATION: Duration = Duration::from_secs(300);
const DEFAULT_OUTPUT_LOSS_GRACE: Duration = Duration::from_secs(30);
const DEFAULT_POLLING_OUTPUT_WINDOW: Duration = Duration::from_secs(10);
const MAX_EFFECT_SLEEP: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct CatalogGeneration {
    pub library: u64,
    pub modes: u64,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct CatalogMode {
    pub soundboard_items: BTreeMap<String, BTreeSet<String>>,
    pub cue_ids: BTreeSet<String>,
    pub preset_ids: BTreeSet<String>,
    pub multiple_outputs: bool,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct CatalogTrack {
    pub duration_ms: Option<u64>,
    pub follow_next_id: Option<TrackId>,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct CatalogSnapshot {
    pub generation: CatalogGeneration,
    /// `None` means the catalog is not loaded yet. `Some(empty)` is a loaded,
    /// valid empty catalog and therefore prunes all track references.
    pub tracks: Option<BTreeMap<TrackId, CatalogTrack>>,
    pub modes: Option<BTreeMap<String, CatalogMode>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedPlaybackCommand {
    pub command: PlaybackCommand,
    pub catalog_generation: Option<CatalogGeneration>,
    expected_epoch: Option<u64>,
    guest_reporter: Option<ConnectionId>,
}

impl ResolvedPlaybackCommand {
    #[must_use]
    pub const fn direct(command: PlaybackCommand) -> Self {
        Self {
            expected_epoch: None,
            guest_reporter: None,
            command,
            catalog_generation: None,
        }
    }

    #[must_use]
    pub const fn at_generation(
        command: PlaybackCommand,
        catalog_generation: CatalogGeneration,
    ) -> Self {
        Self {
            command,
            catalog_generation: Some(catalog_generation),
            expected_epoch: None,
            guest_reporter: None,
        }
    }

    #[must_use]
    pub const fn for_epoch(mut self, epoch: Option<u64>) -> Self {
        self.expected_epoch = epoch;
        self
    }

    #[must_use]
    pub const fn from_guest(mut self, connection: ConnectionId) -> Self {
        self.guest_reporter = Some(connection);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedClient {
    pub client_id: String,
    pub name: String,
    pub is_default_output: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackPublication {
    pub state: Arc<PlaybackState>,
    pub connected_clients: Arc<[ConnectedClient]>,
    pub sampled_at: ClockSample,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ConnectionId(u64);

impl ConnectionId {
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientRegistration {
    pub client_id: String,
    /// Name announced by the live client. An operator-owned remembered name
    /// may override only the public projection and can later be removed.
    pub name: String,
    pub remembered_name: Option<String>,
    pub is_default_output: bool,
    /// The device plays by its own local switch, without being an active
    /// output. It counts as a listener when deciding whether anyone hears
    /// the room.
    pub local_output: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PlaybackCommandResult {
    pub changed: bool,
    pub publication_revision: u64,
}

#[derive(Debug, Clone)]
pub struct PlaybackActorConfig {
    pub state_id: i64,
    pub mailbox_capacity: usize,
    pub event_capacity: usize,
    pub position_flush_interval: Duration,
    pub track_end_grace: Duration,
    pub interrupt_unknown_duration: Duration,
    /// How long playback keeps running with nobody listening before it
    /// pauses, so a reconnecting output resumes instead of finding the room
    /// paused.
    pub output_loss_grace: Duration,
    /// How long after its last poll a polling output still counts as
    /// listening.
    pub polling_output_window: Duration,
}

impl Default for PlaybackActorConfig {
    fn default() -> Self {
        Self {
            state_id: 1,
            mailbox_capacity: 128,
            event_capacity: 128,
            position_flush_interval: Duration::from_secs(5),
            track_end_grace: DEFAULT_TRACK_END_GRACE,
            interrupt_unknown_duration: DEFAULT_INTERRUPT_UNKNOWN_DURATION,
            output_loss_grace: DEFAULT_OUTPUT_LOSS_GRACE,
            polling_output_window: DEFAULT_POLLING_OUTPUT_WINDOW,
        }
    }
}

pub trait PlaybackClock: Send + Sync + 'static {
    fn sample(&self) -> Result<ClockSample, PlaybackActorError>;
}

#[derive(Debug, Clone)]
pub struct SystemPlaybackClock {
    started: Instant,
    unix_seconds_at_start: f64,
}

impl SystemPlaybackClock {
    pub fn try_new() -> Result<Self, PlaybackActorError> {
        let unix_seconds_at_start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| PlaybackActorError::ClockUnavailable)?
            .as_secs_f64();
        Ok(Self {
            started: Instant::now(),
            unix_seconds_at_start,
        })
    }
}

impl PlaybackClock for SystemPlaybackClock {
    fn sample(&self) -> Result<ClockSample, PlaybackActorError> {
        let elapsed = self.started.elapsed();
        let monotonic_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        ClockSample::new(
            monotonic_ms,
            self.unix_seconds_at_start + elapsed.as_secs_f64(),
        )
        .map_err(PlaybackActorError::Domain)
    }
}

pub trait QueueRandom: Send + 'static {
    fn index(&mut self, upper_exclusive: usize) -> usize;
}

#[derive(Debug, Default)]
pub struct SystemQueueRandom;

impl QueueRandom for SystemQueueRandom {
    fn index(&mut self, upper_exclusive: usize) -> usize {
        rand::rng().random_range(0..upper_exclusive)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackActorError {
    InvalidConfiguration(&'static str),
    InvalidRegistration(&'static str),
    UnknownConnection(ConnectionId),
    MissingCatalogResolution,
    StaleCatalog {
        resolved: CatalogGeneration,
        current: CatalogGeneration,
    },
    InvalidCatalogReference,
    QueueChanged,
    CatalogGenerationRegressed,
    DisconnectedOutput(Vec<String>),
    InactivePositionReporter(String),
    PublicationRevisionOverflow,
    ConnectionIdOverflow,
    Persistence(String),
    PersistenceConflict,
    ClockUnavailable,
    Domain(PlaybackError),
    Stopped,
}

impl Display for PlaybackActorError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfiguration(detail) => {
                write!(formatter, "invalid actor configuration: {detail}")
            }
            Self::InvalidRegistration(detail) => {
                write!(formatter, "invalid client registration: {detail}")
            }
            Self::UnknownConnection(connection_id) => {
                write!(formatter, "unknown connection {}", connection_id.get())
            }
            Self::MissingCatalogResolution => {
                formatter.write_str("command requires a catalog generation")
            }
            Self::StaleCatalog { resolved, current } => write!(
                formatter,
                "command resolved at stale catalog generation {resolved:?}; current is {current:?}"
            ),
            Self::QueueChanged => formatter.write_str("queue changed during edit"),
            Self::InvalidCatalogReference => {
                formatter.write_str("command references a missing catalog resource")
            }
            Self::CatalogGenerationRegressed => {
                formatter.write_str("catalog generation cannot move backwards")
            }
            Self::DisconnectedOutput(device_ids) => {
                write!(formatter, "output device is not connected: {device_ids:?}")
            }
            Self::InactivePositionReporter(device_id) => write!(
                formatter,
                "only an active output may report position: {device_id}"
            ),
            Self::PublicationRevisionOverflow => {
                formatter.write_str("publication revision overflowed")
            }
            Self::ConnectionIdOverflow => formatter.write_str("connection id overflowed"),
            Self::Persistence(detail) => write!(formatter, "playback persistence failed: {detail}"),
            Self::PersistenceConflict => {
                formatter.write_str("playback persistence compare-and-swap conflict")
            }
            Self::ClockUnavailable => formatter.write_str("system clock is unavailable"),
            Self::Domain(error) => Display::fmt(error, formatter),
            Self::Stopped => formatter.write_str("playback actor is stopped"),
        }
    }
}

impl Error for PlaybackActorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Domain(source) => Some(source),
            _ => None,
        }
    }
}

impl From<PlaybackError> for PlaybackActorError {
    fn from(error: PlaybackError) -> Self {
        match error {
            PlaybackError::QueueChanged => Self::QueueChanged,
            _ => Self::Domain(error),
        }
    }
}

#[derive(Clone)]
pub struct PlaybackActorHandle {
    commands: mpsc::Sender<ActorMessage>,
    publications: watch::Receiver<PlaybackPublication>,
    events: broadcast::Sender<DomainEvent>,
    cancellation: CancellationToken,
}

impl fmt::Debug for PlaybackActorHandle {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlaybackActorHandle")
            .field("closed", &self.commands.is_closed())
            .finish_non_exhaustive()
    }
}

impl PlaybackActorHandle {
    pub async fn execute(
        &self,
        command: ResolvedPlaybackCommand,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::Execute { command, reply })
            .await
    }

    pub async fn snapshot(&self) -> Result<PlaybackPublication, PlaybackActorError> {
        self.request(|reply| ActorMessage::Snapshot {
            polling_output: false,
            reply,
        })
        .await
    }

    /// A snapshot for an output that follows by polling. Such an output
    /// never registers, so its polls are the only sign that it is listening.
    pub async fn snapshot_for_polling_output(
        &self,
    ) -> Result<PlaybackPublication, PlaybackActorError> {
        self.request(|reply| ActorMessage::Snapshot {
            polling_output: true,
            reply,
        })
        .await
    }

    /// Advance using the actor-owned state and catalog as one serialized
    /// decision. This keeps follow-mode successor resolution from racing a
    /// concurrent queue, track, or catalog change.
    pub async fn ambient_skip_next(
        &self,
        expected_track_id: Option<TrackId>,
        expected_epoch: Option<u64>,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::AmbientSkipNext {
            expected_track_id,
            expected_epoch,
            reply,
        })
        .await
    }

    pub async fn open_connection(&self) -> Result<ConnectionId, PlaybackActorError> {
        self.request(|reply| ActorMessage::OpenConnection { reply })
            .await
    }

    pub async fn register_connection(
        &self,
        connection_id: ConnectionId,
        registration: ClientRegistration,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::RegisterConnection {
            connection_id,
            registration,
            reply,
        })
        .await
    }

    pub async fn refresh_client_metadata(
        &self,
        client_id: String,
        remembered_name: Option<String>,
        is_default_output: bool,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::RefreshClientMetadata {
            client_id,
            remembered_name,
            is_default_output,
            reply,
        })
        .await
    }

    pub async fn disconnect(
        &self,
        connection_id: ConnectionId,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::Disconnect {
            connection_id,
            reply,
        })
        .await
    }

    pub async fn replace_catalog(
        &self,
        catalog: CatalogSnapshot,
        active_preset_content_changed: bool,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::ReplaceCatalog {
            catalog,
            active_preset_content_changed,
            reply,
        })
        .await
    }

    pub async fn replace_library_catalog(
        &self,
        generation: LibraryGeneration,
        tracks: Vec<LibraryCatalogTrack>,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        let tracks = playback_catalog_tracks(tracks);
        self.request(|reply| ActorMessage::ReplaceLibraryCatalog {
            generation,
            tracks,
            reply,
        })
        .await
    }

    pub async fn replace_mode_catalog(
        &self,
        publication: ModeCatalogPublication,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        self.request(|reply| ActorMessage::ReplaceModeCatalog { publication, reply })
            .await
    }

    #[must_use]
    pub fn subscribe_state(&self) -> watch::Receiver<PlaybackPublication> {
        self.publications.clone()
    }

    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<DomainEvent> {
        self.events.subscribe()
    }

    pub fn shutdown(&self) {
        self.cancellation.cancel();
    }

    async fn request<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, PlaybackActorError>>) -> ActorMessage,
    ) -> Result<T, PlaybackActorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(build(reply))
            .await
            .map_err(|_| PlaybackActorError::Stopped)?;
        response.await.map_err(|_| PlaybackActorError::Stopped)?
    }
}

#[derive(Debug)]
pub struct SpawnedPlaybackActor {
    pub handle: PlaybackActorHandle,
    pub task: JoinHandle<Result<(), PlaybackActorError>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ConnectionRecord {
    registration: Option<ClientRegistration>,
}

enum ActorMessage {
    Execute {
        command: ResolvedPlaybackCommand,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    Snapshot {
        polling_output: bool,
        reply: oneshot::Sender<Result<PlaybackPublication, PlaybackActorError>>,
    },
    AmbientSkipNext {
        expected_track_id: Option<TrackId>,
        expected_epoch: Option<u64>,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    OpenConnection {
        reply: oneshot::Sender<Result<ConnectionId, PlaybackActorError>>,
    },
    RegisterConnection {
        connection_id: ConnectionId,
        registration: ClientRegistration,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    RefreshClientMetadata {
        client_id: String,
        remembered_name: Option<String>,
        is_default_output: bool,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    Disconnect {
        connection_id: ConnectionId,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    ReplaceCatalog {
        catalog: CatalogSnapshot,
        active_preset_content_changed: bool,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    ReplaceLibraryCatalog {
        generation: LibraryGeneration,
        tracks: BTreeMap<TrackId, CatalogTrack>,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
    ReplaceModeCatalog {
        publication: ModeCatalogPublication,
        reply: oneshot::Sender<Result<PlaybackCommandResult, PlaybackActorError>>,
    },
}

struct PlaybackActor<S, C, R> {
    store: Arc<S>,
    clock: C,
    random: R,
    config: PlaybackActorConfig,
    state: PlaybackState,
    storage_revision: i64,
    dirty_position: bool,
    loop_deadlines_ms: BTreeMap<String, u64>,
    /// Set while playback runs without an active output; when it passes with
    /// nobody listening, playback pauses.
    output_loss_deadline_ms: Option<u64>,
    /// When a polling output last asked for the state.
    last_output_poll_ms: Option<u64>,
    catalog: CatalogSnapshot,
    connections: BTreeMap<ConnectionId, ConnectionRecord>,
    next_connection_id: u64,
    commands: mpsc::Receiver<ActorMessage>,
    publications: watch::Sender<PlaybackPublication>,
    events: broadcast::Sender<DomainEvent>,
    cancellation: CancellationToken,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum TrackLane {
    Interrupt,
    Ambient,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct TrackEffectPlan {
    remaining_ms: i128,
    lane: TrackLane,
    track_id: TrackId,
}

pub async fn start_playback_actor<S, C, R>(
    store: Arc<S>,
    clock: C,
    random: R,
    config: PlaybackActorConfig,
    catalog: CatalogSnapshot,
) -> Result<SpawnedPlaybackActor, PlaybackActorError>
where
    S: PlaybackStateStore,
    C: PlaybackClock,
    R: QueueRandom,
{
    validate_config(&config)?;
    let sample = clock.sample()?;
    let (mut state, storage_revision) =
        load_or_initialize(store.as_ref(), config.state_id, sample.monotonic_ms).await?;
    let pruned = prune_for_catalog(&mut state, &catalog, sample.monotonic_ms, false)?;
    let storage_revision = if pruned {
        persist_candidate(
            store.as_ref(),
            config.state_id,
            storage_revision,
            &state,
            sample.monotonic_ms,
        )
        .await?
    } else {
        storage_revision
    };

    let initial = publication(&state, &BTreeMap::new(), sample);
    let (publication_tx, publication_rx) = watch::channel(initial);
    let (event_tx, _) = broadcast::channel(config.event_capacity);
    let (command_tx, command_rx) = mpsc::channel(config.mailbox_capacity);
    let cancellation = CancellationToken::new();
    let handle = PlaybackActorHandle {
        commands: command_tx,
        publications: publication_rx,
        events: event_tx.clone(),
        cancellation: cancellation.clone(),
    };
    let loop_deadlines_ms = initial_loop_deadlines(&state.looping_sfx, sample.monotonic_ms);
    let actor = PlaybackActor {
        store,
        clock,
        random,
        config,
        state,
        storage_revision,
        dirty_position: false,
        loop_deadlines_ms,
        output_loss_deadline_ms: None,
        last_output_poll_ms: None,
        catalog,
        connections: BTreeMap::new(),
        next_connection_id: 1,
        commands: command_rx,
        publications: publication_tx,
        events: event_tx,
        cancellation,
    };
    let task = tokio::spawn(actor.run());
    Ok(SpawnedPlaybackActor { handle, task })
}

impl<S, C, R> PlaybackActor<S, C, R>
where
    S: PlaybackStateStore,
    C: PlaybackClock,
    R: QueueRandom,
{
    async fn run(mut self) -> Result<(), PlaybackActorError> {
        let mut flush = tokio::time::interval(self.config.position_flush_interval);
        flush.set_missed_tick_behavior(MissedTickBehavior::Skip);
        flush.tick().await;

        loop {
            self.track_output_loss()?;
            let effect_delay = self.next_effect_delay()?;
            tokio::select! {
                _ = self.cancellation.cancelled() => break,
                message = self.commands.recv() => {
                    let Some(message) = message else { break; };
                    self.handle_message(message).await?;
                }
                () = wait_for_effect(effect_delay) => self.run_due_effects().await?,
                _ = flush.tick() => self.flush_position().await?,
            }
        }

        self.flush_position().await
    }

    fn next_effect_delay(&self) -> Result<Option<Duration>, PlaybackActorError> {
        let sample = self.clock.sample()?;
        let track_remaining = self.track_effect_plan(sample).map(|plan| plan.remaining_ms);
        let loop_remaining = self
            .loop_deadlines_ms
            .values()
            .map(|deadline| i128::from(*deadline) - i128::from(sample.monotonic_ms))
            .min();
        let output_loss_remaining = self
            .output_loss_deadline_ms
            .map(|deadline| i128::from(deadline) - i128::from(sample.monotonic_ms));
        Ok([track_remaining, loop_remaining, output_loss_remaining]
            .into_iter()
            .flatten()
            .min()
            .map(effect_delay))
    }

    fn playing_without_active_output(&self) -> bool {
        self.state.is_playing && self.state.active_output_device_ids.is_empty()
    }

    /// Whether a device that is not an active output is playing anyway: one
    /// registered as playing by its local switch, or a polling output.
    fn has_local_listener(&self, now_monotonic_ms: u64) -> bool {
        self.connections.values().any(|record| {
            record
                .registration
                .as_ref()
                .is_some_and(|registration| registration.local_output)
        }) || self.last_output_poll_ms.is_some_and(|polled| {
            now_monotonic_ms.saturating_sub(polled)
                <= duration_ms(self.config.polling_output_window)
        })
    }

    /// Start the grace period whenever playback runs without an active
    /// output, however it got there, and drop it once that ends.
    fn track_output_loss(&mut self) -> Result<(), PlaybackActorError> {
        if !self.playing_without_active_output() {
            self.output_loss_deadline_ms = None;
        } else if self.output_loss_deadline_ms.is_none() {
            self.output_loss_deadline_ms = Some(self.output_loss_deadline(self.clock.sample()?));
        }
        Ok(())
    }

    fn output_loss_deadline(&self, sample: ClockSample) -> u64 {
        sample
            .monotonic_ms
            .saturating_add(duration_ms(self.config.output_loss_grace))
    }

    fn track_effect_plan(&self, sample: ClockSample) -> Option<TrackEffectPlan> {
        let materialized = materialize_positions(&self.state, sample.monotonic_ms);
        let grace_ms = duration_ms(self.config.track_end_grace);
        let mut candidates = Vec::with_capacity(2);

        if let Some(interrupt) = materialized
            .interrupt
            .as_ref()
            .filter(|interrupt| interrupt.position_anchor_ms.is_some())
        {
            let duration = self
                .catalog
                .tracks
                .as_ref()
                .and_then(|tracks| tracks.get(&interrupt.current_track_id))
                .and_then(|track| track.duration_ms)
                .filter(|duration| *duration > 0)
                .unwrap_or_else(|| duration_ms(self.config.interrupt_unknown_duration));
            candidates.push(TrackEffectPlan {
                remaining_ms: remaining_track_ms(duration, grace_ms, interrupt.position_ms),
                lane: TrackLane::Interrupt,
                track_id: interrupt.current_track_id,
            });
        }

        if let Some(track_id) = materialized
            .ambient
            .current_track_id
            .filter(|_| materialized.ambient.position_anchor_ms.is_some())
            && let Some(duration) = self
                .catalog
                .tracks
                .as_ref()
                .and_then(|tracks| tracks.get(&track_id))
                .and_then(|track| track.duration_ms)
                .filter(|duration| *duration > 0)
        {
            candidates.push(TrackEffectPlan {
                remaining_ms: remaining_track_ms(
                    duration,
                    grace_ms,
                    materialized.ambient.position_ms,
                ),
                lane: TrackLane::Ambient,
                track_id,
            });
        }

        candidates
            .into_iter()
            .min_by_key(|candidate| candidate.remaining_ms)
    }

    async fn run_due_effects(&mut self) -> Result<(), PlaybackActorError> {
        let sample = self.clock.sample()?;
        let due_loop_ids = self
            .loop_deadlines_ms
            .iter()
            .filter(|(_, deadline)| **deadline <= sample.monotonic_ms)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in due_loop_ids {
            let Some(looping_sfx) = self
                .state
                .looping_sfx
                .iter()
                .find(|looping_sfx| looping_sfx.id == id)
                .cloned()
            else {
                self.loop_deadlines_ms.remove(&id);
                continue;
            };
            self.loop_deadlines_ms.insert(
                id,
                sample
                    .monotonic_ms
                    .saturating_add(loop_interval_ms(&looping_sfx)),
            );
            emit_events(
                &self.events,
                vec![DomainEvent::SfxFired {
                    soundboard_id: looping_sfx.soundboard_id,
                    item_path: looping_sfx.item_path,
                    volume: looping_sfx.volume,
                }],
            );
        }

        if self
            .output_loss_deadline_ms
            .is_some_and(|deadline| deadline <= sample.monotonic_ms)
        {
            if self.has_local_listener(sample.monotonic_ms) {
                // Someone the server cannot see as an output is playing;
                // look again after another grace period.
                self.output_loss_deadline_ms = Some(self.output_loss_deadline(sample));
            } else {
                self.output_loss_deadline_ms = None;
                if self.playing_without_active_output() {
                    self.execute(ResolvedPlaybackCommand::direct(
                        PlaybackCommand::SetPlaying(false),
                    ))
                    .await?;
                }
            }
        }

        let Some(plan) = self
            .track_effect_plan(sample)
            .filter(|plan| plan.remaining_ms <= 0)
        else {
            return Ok(());
        };
        let command = match plan.lane {
            TrackLane::Interrupt => {
                ResolvedPlaybackCommand::direct(PlaybackCommand::InterruptSkipNext {
                    expected_track_id: Some(plan.track_id),
                })
            }
            TrackLane::Ambient => {
                let follow_next_id = (self.state.ambient.loop_mode == LoopMode::Follow
                    && self.state.ambient.queue.is_empty())
                .then(|| {
                    self.catalog
                        .tracks
                        .as_ref()?
                        .get(&plan.track_id)?
                        .follow_next_id
                })
                .flatten();
                ResolvedPlaybackCommand::at_generation(
                    PlaybackCommand::AmbientSkipNext {
                        follow_next_id,
                        expected_track_id: Some(plan.track_id),
                    },
                    self.catalog.generation,
                )
            }
        };
        self.execute(command).await?;
        Ok(())
    }

    fn reconcile_loop_deadlines(
        &mut self,
        previous: &[LoopingSfx],
        restarted_ids: &BTreeSet<String>,
        now_monotonic_ms: u64,
    ) {
        self.loop_deadlines_ms.retain(|id, _| {
            !restarted_ids.contains(id)
                && self
                    .state
                    .looping_sfx
                    .iter()
                    .find(|looping_sfx| looping_sfx.id == *id)
                    .is_some_and(|current| {
                        previous.iter().find(|looping_sfx| looping_sfx.id == *id) == Some(current)
                    })
        });
        for looping_sfx in &self.state.looping_sfx {
            self.loop_deadlines_ms
                .entry(looping_sfx.id.clone())
                .or_insert_with(|| now_monotonic_ms.saturating_add(loop_interval_ms(looping_sfx)));
        }
    }

    async fn handle_message(&mut self, message: ActorMessage) -> Result<(), PlaybackActorError> {
        match message {
            ActorMessage::Execute { command, reply } => {
                let result = self.execute(command).await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
            ActorMessage::Snapshot {
                polling_output,
                reply,
            } => {
                let result = self.clock.sample().map(|sample| {
                    if polling_output {
                        self.last_output_poll_ms = Some(sample.monotonic_ms);
                    }
                    publication(&self.state, &self.connections, sample)
                });
                let _ = reply.send(result);
            }
            ActorMessage::AmbientSkipNext {
                expected_track_id,
                expected_epoch,
                reply,
            } => {
                let result = self
                    .execute_ambient_skip_next(expected_track_id, expected_epoch)
                    .await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
            ActorMessage::OpenConnection { reply } => {
                let result = self.open_connection();
                let _ = reply.send(result);
            }
            ActorMessage::RegisterConnection {
                connection_id,
                registration,
                reply,
            } => {
                let result = self.register_connection(connection_id, registration).await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
            ActorMessage::RefreshClientMetadata {
                client_id,
                remembered_name,
                is_default_output,
                reply,
            } => {
                let result =
                    self.refresh_client_metadata(&client_id, remembered_name, is_default_output);
                let _ = reply.send(result);
            }
            ActorMessage::Disconnect {
                connection_id,
                reply,
            } => {
                let result = self.disconnect(connection_id).await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
            ActorMessage::ReplaceCatalog {
                catalog,
                active_preset_content_changed,
                reply,
            } => {
                let result = self
                    .replace_catalog(catalog, active_preset_content_changed)
                    .await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
            ActorMessage::ReplaceLibraryCatalog {
                generation,
                tracks,
                reply,
            } => {
                let mut catalog = self.catalog.clone();
                catalog.generation.library = generation.get();
                catalog.tracks = Some(tracks);
                let result = self.replace_catalog(catalog, false).await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
            ActorMessage::ReplaceModeCatalog { publication, reply } => {
                let active_preset_content_changed =
                    self.state
                        .active_mode_id
                        .as_ref()
                        .is_some_and(|active_mode_id| {
                            publication.changed_presets.iter().any(|key| {
                                key.mode_id == *active_mode_id
                                    && self.state.active_preset_ids.contains(&key.preset_id)
                            })
                        });
                let mut catalog = self.catalog.clone();
                catalog.generation.modes = publication.generation;
                catalog.modes = Some(
                    publication
                        .modes
                        .into_iter()
                        .map(|(mode_id, mode)| {
                            (
                                mode_id,
                                CatalogMode {
                                    soundboard_items: mode.soundboard_items,
                                    cue_ids: mode.cue_ids,
                                    preset_ids: mode.preset_ids,
                                    multiple_outputs: mode.multiple_outputs,
                                },
                            )
                        })
                        .collect(),
                );
                let result = self
                    .replace_catalog(catalog, active_preset_content_changed)
                    .await;
                let fatal = result.as_ref().err().is_some_and(is_fatal);
                let fatal_error = result.as_ref().err().cloned();
                let _ = reply.send(result);
                if fatal && let Some(error) = fatal_error {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    async fn execute(
        &mut self,
        resolved: ResolvedPlaybackCommand,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        // Check before sampling randomness, writing the clock or publishing. A second
        // end for A in [A, A, B] must not become an end for the next A.
        if resolved
            .expected_epoch
            .is_some_and(|epoch| epoch != self.state.position_epoch)
        {
            return Ok(self.result(false));
        }
        if let Some(connection) = resolved.guest_reporter
            && let PlaybackCommand::ReportPosition {
                device_id,
                track_id,
                ..
            } = &resolved.command
        {
            // A guest's device ID alone cannot distinguish simultaneous sessions.
            // Keep playback available but use the server clock while ambiguous.
            if track_id.is_none()
                || has_registered_sibling(&self.connections, connection, device_id)
                || self
                    .connections
                    .get(&connection)
                    .and_then(|r| r.registration.as_ref())
                    .is_none_or(|registration| &registration.client_id != device_id)
            {
                return Ok(self.result(false));
            }
        }
        self.validate_resolved_command(&resolved)?;
        self.validate_live_references(&resolved.command)?;
        let sample = self.clock.sample()?;
        let random_queue_index =
            random_queue_index(&self.state, &resolved.command, &mut self.random);
        let deselects_outputs = matches!(
            &resolved.command,
            PlaybackCommand::SetActiveOutputs(device_ids) if device_ids.is_empty()
        );
        let mut reduction = reduce(
            &self.state,
            resolved.command,
            ReductionContext {
                clock: sample,
                random_queue_index,
            },
        )?;
        // Switching the last output off stops the room at once, unless a
        // device the server cannot see as an output is still playing.
        if deselects_outputs
            && reduction.changed
            && reduction.next_state.is_playing
            && !self.has_local_listener(sample.monotonic_ms)
        {
            reduction.next_state = reduce(
                &reduction.next_state,
                PlaybackCommand::SetPlaying(false),
                direct_context(sample),
            )?
            .next_state;
        }
        // A mode switch also switches the output policy, in the same commit.
        if let Some(modes) = &self.catalog.modes {
            let multiple_outputs =
                active_mode_allows_multiple_outputs(&reduction.next_state, modes);
            reduction.changed |= reduction.next_state.apply_output_policy(multiple_outputs);
        }
        let restarted_loop_ids = reduction
            .events
            .iter()
            .filter_map(|event| match event {
                DomainEvent::LoopStarted(looping_sfx) => Some(looping_sfx.id.clone()),
                _ => None,
            })
            .collect::<BTreeSet<_>>();

        match reduction.persistence {
            PersistenceIntent::None => {
                emit_events(&self.events, reduction.events);
                Ok(self.result(reduction.changed))
            }
            PersistenceIntent::Throttled => {
                self.state = reduction.next_state;
                self.dirty_position = true;
                emit_events(&self.events, reduction.events);
                Ok(self.result(reduction.changed))
            }
            PersistenceIntent::Immediate => {
                if !reduction.changed {
                    emit_events(&self.events, reduction.events);
                    return Ok(self.result(false));
                }
                let mut candidate = reduction.next_state;
                if reduction.publish_state {
                    bump_publication_revision(&mut candidate, self.state.publication_revision)?;
                }
                self.storage_revision = persist_candidate(
                    self.store.as_ref(),
                    self.config.state_id,
                    self.storage_revision,
                    &candidate,
                    sample.monotonic_ms,
                )
                .await?;
                let previous_loops = self.state.looping_sfx.clone();
                self.state = candidate;
                self.reconcile_loop_deadlines(
                    &previous_loops,
                    &restarted_loop_ids,
                    sample.monotonic_ms,
                );
                self.dirty_position = false;
                if reduction.publish_state {
                    self.publish(sample);
                }
                emit_events(&self.events, reduction.events);
                Ok(self.result(true))
            }
        }
    }

    async fn execute_ambient_skip_next(
        &mut self,
        expected_track_id: Option<TrackId>,
        expected_epoch: Option<u64>,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        let follow_next_id = (self.state.ambient.loop_mode == LoopMode::Follow
            && self.state.ambient.queue.is_empty())
        .then(|| {
            let current_track_id = self.state.ambient.current_track_id?;
            self.catalog
                .tracks
                .as_ref()?
                .get(&current_track_id)?
                .follow_next_id
        })
        .flatten();
        self.execute(
            ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::AmbientSkipNext {
                    follow_next_id,
                    expected_track_id,
                },
                self.catalog.generation,
            )
            .for_epoch(expected_epoch),
        )
        .await
    }

    fn open_connection(&mut self) -> Result<ConnectionId, PlaybackActorError> {
        let connection_id = ConnectionId(self.next_connection_id);
        self.next_connection_id = self
            .next_connection_id
            .checked_add(1)
            .ok_or(PlaybackActorError::ConnectionIdOverflow)?;
        self.connections
            .insert(connection_id, ConnectionRecord::default());
        Ok(connection_id)
    }

    async fn register_connection(
        &mut self,
        connection_id: ConnectionId,
        registration: ClientRegistration,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        validate_registration(&registration)?;
        let Some(current_record) = self.connections.get(&connection_id) else {
            return Err(PlaybackActorError::UnknownConnection(connection_id));
        };
        if current_record.registration.as_ref() == Some(&registration) {
            return Ok(self.result(false));
        }

        let before_projection = connected_clients(&self.connections);
        let mut candidate_connections = self.connections.clone();
        let previous_registration = candidate_connections
            .get(&connection_id)
            .and_then(|record| record.registration.clone());
        if let Some(record) = candidate_connections.get_mut(&connection_id) {
            record.registration = Some(registration.clone());
        }

        let sample = self.clock.sample()?;
        let mut candidate_state = self.state.clone();
        let mut durable_changed = false;
        if let Some(previous) = previous_registration
            && previous.client_id != registration.client_id
            && !has_registered_sibling(&candidate_connections, connection_id, &previous.client_id)
        {
            let reduction = reduce(
                &candidate_state,
                PlaybackCommand::RemoveActiveOutput(previous.client_id),
                direct_context(sample),
            )?;
            durable_changed |= reduction.changed;
            candidate_state = reduction.next_state;
        }
        let reduction = reduce(
            &candidate_state,
            PlaybackCommand::RegisterDevice {
                device_id: registration.client_id,
                activate: registration.is_default_output,
            },
            direct_context(sample),
        )?;
        durable_changed |= reduction.changed;
        candidate_state = reduction.next_state;
        let presence_changed = before_projection != connected_clients(&candidate_connections);
        self.commit_external_change(
            candidate_state,
            candidate_connections,
            durable_changed,
            presence_changed,
            sample,
        )
        .await
    }

    async fn disconnect(
        &mut self,
        connection_id: ConnectionId,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        let Some(record) = self.connections.get(&connection_id).cloned() else {
            return Err(PlaybackActorError::UnknownConnection(connection_id));
        };
        let before_projection = connected_clients(&self.connections);
        let mut candidate_connections = self.connections.clone();
        candidate_connections.remove(&connection_id);
        let sample = self.clock.sample()?;
        let mut candidate_state = self.state.clone();
        let mut durable_changed = false;
        if let Some(registration) = record.registration
            && !candidate_connections.values().any(|candidate| {
                candidate
                    .registration
                    .as_ref()
                    .is_some_and(|other| other.client_id == registration.client_id)
            })
        {
            let reduction = reduce(
                &candidate_state,
                PlaybackCommand::RemoveActiveOutput(registration.client_id),
                direct_context(sample),
            )?;
            durable_changed = reduction.changed;
            candidate_state = reduction.next_state;
        }
        let presence_changed = before_projection != connected_clients(&candidate_connections);
        self.commit_external_change(
            candidate_state,
            candidate_connections,
            durable_changed,
            presence_changed,
            sample,
        )
        .await
    }

    fn refresh_client_metadata(
        &mut self,
        client_id: &str,
        remembered_name: Option<String>,
        is_default_output: bool,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        if !(1..=MAX_CLIENT_ID_LENGTH).contains(&client_id.chars().count()) {
            return Err(PlaybackActorError::InvalidRegistration(
                "client_id must contain 1 to 64 characters",
            ));
        }
        if remembered_name
            .as_ref()
            .is_some_and(|name| !(1..=MAX_CLIENT_NAME_LENGTH).contains(&name.chars().count()))
        {
            return Err(PlaybackActorError::InvalidRegistration(
                "remembered name must contain 1 to 128 characters",
            ));
        }
        let before = connected_clients(&self.connections);
        for record in self.connections.values_mut() {
            if let Some(registration) = record.registration.as_mut()
                && registration.client_id == client_id
            {
                registration.remembered_name.clone_from(&remembered_name);
                registration.is_default_output = is_default_output;
            }
        }
        let changed = before != connected_clients(&self.connections);
        if changed {
            self.publish(self.clock.sample()?);
        }
        Ok(self.result(changed))
    }

    async fn replace_catalog(
        &mut self,
        catalog: CatalogSnapshot,
        active_preset_content_changed: bool,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        if catalog.generation.library < self.catalog.generation.library
            || catalog.generation.modes < self.catalog.generation.modes
        {
            return Err(PlaybackActorError::CatalogGenerationRegressed);
        }
        if catalog == self.catalog && !active_preset_content_changed {
            return Ok(self.result(false));
        }
        let sample = self.clock.sample()?;
        let mut candidate = self.state.clone();
        let changed = prune_for_catalog(
            &mut candidate,
            &catalog,
            sample.monotonic_ms,
            active_preset_content_changed,
        )?;
        if !changed {
            self.catalog = catalog;
            return Ok(self.result(false));
        }
        bump_publication_revision(&mut candidate, self.state.publication_revision)?;
        self.storage_revision = persist_candidate(
            self.store.as_ref(),
            self.config.state_id,
            self.storage_revision,
            &candidate,
            sample.monotonic_ms,
        )
        .await?;
        let previous_loops = self.state.looping_sfx.clone();
        self.catalog = catalog;
        self.state = candidate;
        self.reconcile_loop_deadlines(&previous_loops, &BTreeSet::new(), sample.monotonic_ms);
        self.dirty_position = false;
        self.publish(sample);
        Ok(self.result(true))
    }

    async fn commit_external_change(
        &mut self,
        mut candidate_state: PlaybackState,
        candidate_connections: BTreeMap<ConnectionId, ConnectionRecord>,
        durable_changed: bool,
        presence_changed: bool,
        sample: ClockSample,
    ) -> Result<PlaybackCommandResult, PlaybackActorError> {
        if !durable_changed && !presence_changed {
            self.connections = candidate_connections;
            return Ok(self.result(false));
        }
        bump_publication_revision(&mut candidate_state, self.state.publication_revision)?;
        if durable_changed || self.dirty_position {
            self.storage_revision = persist_candidate(
                self.store.as_ref(),
                self.config.state_id,
                self.storage_revision,
                &candidate_state,
                sample.monotonic_ms,
            )
            .await?;
            self.dirty_position = false;
        }
        self.state = candidate_state;
        self.connections = candidate_connections;
        self.publish(sample);
        Ok(self.result(true))
    }

    async fn flush_position(&mut self) -> Result<(), PlaybackActorError> {
        if !self.dirty_position {
            return Ok(());
        }
        let sample = self.clock.sample()?;
        self.storage_revision = persist_candidate(
            self.store.as_ref(),
            self.config.state_id,
            self.storage_revision,
            &self.state,
            sample.monotonic_ms,
        )
        .await?;
        self.dirty_position = false;
        Ok(())
    }

    fn publish(&self, sample: ClockSample) {
        self.publications
            .send_replace(publication(&self.state, &self.connections, sample));
    }

    const fn result(&self, changed: bool) -> PlaybackCommandResult {
        PlaybackCommandResult {
            changed,
            publication_revision: self.state.publication_revision,
        }
    }

    fn validate_resolved_command(
        &self,
        resolved: &ResolvedPlaybackCommand,
    ) -> Result<(), PlaybackActorError> {
        if command_requires_catalog(&resolved.command) {
            let generation = resolved
                .catalog_generation
                .ok_or(PlaybackActorError::MissingCatalogResolution)?;
            if generation != self.catalog.generation {
                return Err(PlaybackActorError::StaleCatalog {
                    resolved: generation,
                    current: self.catalog.generation,
                });
            }
        }
        Ok(())
    }

    fn validate_live_references(
        &self,
        command: &PlaybackCommand,
    ) -> Result<(), PlaybackActorError> {
        if let PlaybackCommand::SetActiveOutputs(device_ids) = command {
            let connected = connected_client_ids(&self.connections);
            let already_active = self
                .state
                .active_output_device_ids
                .iter()
                .collect::<BTreeSet<_>>();
            let disconnected = device_ids
                .iter()
                .filter(|device_id| {
                    !already_active.contains(device_id) && !connected.contains(device_id.as_str())
                })
                .cloned()
                .collect::<Vec<_>>();
            if !disconnected.is_empty() {
                return Err(PlaybackActorError::DisconnectedOutput(disconnected));
            }
        }
        if let PlaybackCommand::ReportPosition { device_id, .. } = command
            && !self.state.active_output_device_ids.contains(device_id)
        {
            return Err(PlaybackActorError::InactivePositionReporter(
                device_id.clone(),
            ));
        }
        if !catalog_references_valid(command, &self.catalog, &self.state) {
            return Err(PlaybackActorError::InvalidCatalogReference);
        }
        Ok(())
    }
}

async fn wait_for_effect(delay: Option<Duration>) {
    match delay {
        Some(delay) => tokio::time::sleep(delay).await,
        None => std::future::pending::<()>().await,
    }
}

fn effect_delay(remaining_ms: i128) -> Duration {
    if remaining_ms <= 0 {
        Duration::ZERO
    } else {
        Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(u64::MAX)).min(MAX_EFFECT_SLEEP)
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn remaining_track_ms(duration_ms: u64, grace_ms: u64, position_ms: u64) -> i128 {
    i128::from(duration_ms.saturating_add(grace_ms)) - i128::from(position_ms)
}

fn loop_interval_ms(looping_sfx: &LoopingSfx) -> u64 {
    Duration::try_from_secs_f64(looping_sfx.interval_seconds)
        .map(duration_ms)
        .unwrap_or(u64::MAX)
        .max(1)
}

fn initial_loop_deadlines(
    looping_sfx: &[LoopingSfx],
    now_monotonic_ms: u64,
) -> BTreeMap<String, u64> {
    looping_sfx
        .iter()
        .map(|looping_sfx| {
            (
                looping_sfx.id.clone(),
                now_monotonic_ms.saturating_add(loop_interval_ms(looping_sfx)),
            )
        })
        .collect()
}

fn validate_config(config: &PlaybackActorConfig) -> Result<(), PlaybackActorError> {
    if config.state_id <= 0 {
        return Err(PlaybackActorError::InvalidConfiguration(
            "state_id must be positive",
        ));
    }
    if config.mailbox_capacity == 0 {
        return Err(PlaybackActorError::InvalidConfiguration(
            "mailbox_capacity must be positive",
        ));
    }
    if config.event_capacity == 0 {
        return Err(PlaybackActorError::InvalidConfiguration(
            "event_capacity must be positive",
        ));
    }
    if config.position_flush_interval.is_zero() {
        return Err(PlaybackActorError::InvalidConfiguration(
            "position_flush_interval must be positive",
        ));
    }
    if config.interrupt_unknown_duration.is_zero() {
        return Err(PlaybackActorError::InvalidConfiguration(
            "interrupt_unknown_duration must be positive",
        ));
    }
    Ok(())
}

fn validate_registration(registration: &ClientRegistration) -> Result<(), PlaybackActorError> {
    let client_length = registration.client_id.chars().count();
    if !(1..=MAX_CLIENT_ID_LENGTH).contains(&client_length) {
        return Err(PlaybackActorError::InvalidRegistration(
            "client_id must contain 1 to 64 characters",
        ));
    }
    let name_length = registration.name.chars().count();
    if !(1..=MAX_CLIENT_NAME_LENGTH).contains(&name_length) {
        return Err(PlaybackActorError::InvalidRegistration(
            "name must contain 1 to 128 characters",
        ));
    }
    if registration
        .remembered_name
        .as_ref()
        .is_some_and(|name| !(1..=MAX_CLIENT_NAME_LENGTH).contains(&name.chars().count()))
    {
        return Err(PlaybackActorError::InvalidRegistration(
            "remembered name must contain 1 to 128 characters",
        ));
    }
    Ok(())
}

async fn load_or_initialize<S: PlaybackStateStore>(
    store: &S,
    state_id: i64,
    now_monotonic_ms: u64,
) -> Result<(PlaybackState, i64), PlaybackActorError> {
    let loaded = store.load(state_id).await.map_err(persistence_failure)?;
    if let Some(snapshot) = loaded {
        let state = decode_persisted_state(&snapshot.state_json).map_err(persistence_failure)?;
        let encoded =
            encode_persisted_state(&state, now_monotonic_ms).map_err(persistence_failure)?;
        if json_equivalent(&snapshot.state_json, &encoded) {
            return Ok((state, snapshot.storage_revision));
        }
        let revision =
            compare_and_swap(store, state_id, snapshot.storage_revision, &encoded).await?;
        return Ok((state, revision));
    }

    let state = PlaybackState::default();
    let encoded = encode_persisted_state(&state, now_monotonic_ms).map_err(persistence_failure)?;
    let inserted = store
        .insert_if_missing(state_id, &encoded)
        .await
        .map_err(persistence_failure)?;
    if inserted {
        Ok((state, 0))
    } else {
        Err(PlaybackActorError::PersistenceConflict)
    }
}

async fn persist_candidate<S: PlaybackStateStore>(
    store: &S,
    state_id: i64,
    storage_revision: i64,
    state: &PlaybackState,
    now_monotonic_ms: u64,
) -> Result<i64, PlaybackActorError> {
    let encoded = encode_persisted_state(state, now_monotonic_ms).map_err(persistence_failure)?;
    compare_and_swap(store, state_id, storage_revision, &encoded).await
}

async fn compare_and_swap<S: PlaybackStateStore>(
    store: &S,
    state_id: i64,
    storage_revision: i64,
    encoded: &str,
) -> Result<i64, PlaybackActorError> {
    match store
        .compare_and_swap(state_id, storage_revision, encoded)
        .await
        .map_err(persistence_failure)?
    {
        StoreCompareAndSwap::Updated { storage_revision } => Ok(storage_revision),
        StoreCompareAndSwap::Conflict => Err(PlaybackActorError::PersistenceConflict),
    }
}

/// Keep the full cause: a failed save of canonical state must be diagnosable.
fn persistence_failure<E: Into<Box<dyn Error + Send + Sync>>>(error: E) -> PlaybackActorError {
    let error = error.into();
    PlaybackActorError::Persistence(crate::ErrorChain(error.as_ref()).to_string())
}

fn json_equivalent(left: &str, right: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(left),
        serde_json::from_str::<serde_json::Value>(right),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn bump_publication_revision(
    state: &mut PlaybackState,
    current_revision: u64,
) -> Result<(), PlaybackActorError> {
    state.publication_revision = current_revision
        .checked_add(1)
        .ok_or(PlaybackActorError::PublicationRevisionOverflow)?;
    Ok(())
}

fn publication(
    state: &PlaybackState,
    connections: &BTreeMap<ConnectionId, ConnectionRecord>,
    sample: ClockSample,
) -> PlaybackPublication {
    PlaybackPublication {
        state: Arc::new(materialize_positions(state, sample.monotonic_ms)),
        connected_clients: connected_clients(connections).into(),
        sampled_at: sample,
    }
}

fn playback_catalog_tracks(
    mut tracks: Vec<LibraryCatalogTrack>,
) -> BTreeMap<TrackId, CatalogTrack> {
    tracks.sort_by(|left, right| left.path.cmp(&right.path).then(left.id.cmp(&right.id)));
    let ordered_ids = tracks.iter().map(|track| track.id).collect::<Vec<_>>();
    let first_id = ordered_ids.first().copied();
    tracks
        .into_iter()
        .enumerate()
        .map(|(index, track)| {
            let duration_ms = (!track.duration.is_zero())
                .then(|| u64::try_from(track.duration.as_millis()).unwrap_or(u64::MAX));
            let follow_next_id = ordered_ids.get(index + 1).copied().or(first_id);
            (
                track.id,
                CatalogTrack {
                    duration_ms,
                    follow_next_id,
                },
            )
        })
        .collect()
}

fn connected_clients(
    connections: &BTreeMap<ConnectionId, ConnectionRecord>,
) -> Vec<ConnectedClient> {
    let mut clients = BTreeMap::new();
    for record in connections.values() {
        if let Some(registration) = &record.registration {
            clients.insert(
                registration.client_id.clone(),
                ConnectedClient {
                    client_id: registration.client_id.clone(),
                    name: registration
                        .remembered_name
                        .clone()
                        .unwrap_or_else(|| registration.name.clone()),
                    is_default_output: registration.is_default_output,
                },
            );
        }
    }
    clients.into_values().collect()
}

fn connected_client_ids(connections: &BTreeMap<ConnectionId, ConnectionRecord>) -> BTreeSet<&str> {
    connections
        .values()
        .filter_map(|record| {
            record
                .registration
                .as_ref()
                .map(|registration| registration.client_id.as_str())
        })
        .collect()
}

fn has_registered_sibling(
    connections: &BTreeMap<ConnectionId, ConnectionRecord>,
    connection_id: ConnectionId,
    client_id: &str,
) -> bool {
    connections.iter().any(|(candidate_id, record)| {
        *candidate_id != connection_id
            && record
                .registration
                .as_ref()
                .is_some_and(|registration| registration.client_id == client_id)
    })
}

const fn direct_context(clock: ClockSample) -> ReductionContext {
    ReductionContext {
        clock,
        random_queue_index: None,
    }
}

fn random_queue_index<R: QueueRandom>(
    state: &PlaybackState,
    command: &PlaybackCommand,
    random: &mut R,
) -> Option<usize> {
    let needs_choice = matches!(command, PlaybackCommand::AmbientSkipNext { .. })
        && state.ambient.shuffle == ShuffleMode::Random
        && !state.ambient.queue.is_empty();
    needs_choice.then(|| random.index(state.ambient.queue.len()))
}

fn command_requires_catalog(command: &PlaybackCommand) -> bool {
    matches!(
        command,
        PlaybackCommand::SetActiveMode(_)
            | PlaybackCommand::SetActiveSoundboard(_)
            | PlaybackCommand::SetActivePresets { .. }
            | PlaybackCommand::PresetsChanged { .. }
            | PlaybackCommand::AmbientPlayTrack(_)
            | PlaybackCommand::AmbientSetQueue { .. }
            | PlaybackCommand::AmbientEnqueue { .. }
            | PlaybackCommand::AmbientPlaySequence { .. }
            | PlaybackCommand::FireInterruptSequence { .. }
            | PlaybackCommand::FireCue(_)
            | PlaybackCommand::FireSfx { .. }
            | PlaybackCommand::StartLoop(_)
    ) || matches!(
        command,
        PlaybackCommand::AmbientSkipNext {
            follow_next_id: Some(_),
            ..
        }
    )
}

fn catalog_references_valid(
    command: &PlaybackCommand,
    catalog: &CatalogSnapshot,
    state: &PlaybackState,
) -> bool {
    let tracks_valid = |track_ids: &[TrackId]| {
        track_ids.is_empty()
            || catalog.tracks.as_ref().is_some_and(|known| {
                track_ids
                    .iter()
                    .all(|track_id| known.contains_key(track_id))
            })
    };
    let mode = state
        .active_mode_id
        .as_ref()
        .and_then(|mode_id| catalog.modes.as_ref()?.get(mode_id));
    match command {
        PlaybackCommand::SetActiveMode(None) | PlaybackCommand::SetActiveSoundboard(None) => true,
        PlaybackCommand::SetActiveMode(Some(mode_id)) => catalog
            .modes
            .as_ref()
            .is_some_and(|modes| modes.contains_key(mode_id)),
        PlaybackCommand::SetActiveSoundboard(Some(soundboard_id)) => {
            mode.is_some_and(|mode| mode.soundboard_items.contains_key(soundboard_id))
        }
        PlaybackCommand::FireCue(cue) => {
            let mode = catalog
                .modes
                .as_ref()
                .and_then(|modes| modes.get(&cue.mode_id));
            state.active_mode_id.as_deref() == Some(cue.mode_id.as_str())
                && mode.is_some_and(|mode| {
                    let item_valid = |soundboard_id: &str, item_path: &str| {
                        mode.soundboard_items
                            .get(soundboard_id)
                            .is_some_and(|items| items.contains(item_path))
                    };
                    mode.cue_ids.contains(&cue.cue_id)
                        && cue
                            .preset
                            .as_ref()
                            .is_none_or(|preset| mode.preset_ids.contains(&preset.preset_id))
                        && cue.playlist.as_ref().is_none_or(|playlist| {
                            !playlist.track_ids.is_empty() && tracks_valid(&playlist.track_ids)
                        })
                        && cue.loops.iter().all(|looping_sfx| {
                            item_valid(&looping_sfx.soundboard_id, &looping_sfx.item_path)
                        })
                        && cue
                            .sfx
                            .iter()
                            .all(|sfx| item_valid(&sfx.soundboard_id, &sfx.item_path))
                })
        }
        PlaybackCommand::FireSfx {
            soundboard_id,
            item_path,
            ..
        } => mode.is_some_and(|mode| {
            mode.soundboard_items
                .get(soundboard_id)
                .is_some_and(|items| items.contains(item_path))
        }),
        PlaybackCommand::SetActivePresets { preset_ids, .. } => {
            preset_ids.is_empty()
                || mode.is_some_and(|mode| preset_ids.iter().all(|id| mode.preset_ids.contains(id)))
        }
        PlaybackCommand::PresetsChanged {
            active_preset_ids: Some(preset_ids),
            ..
        } => {
            preset_ids.is_empty()
                || mode.is_some_and(|mode| preset_ids.iter().all(|id| mode.preset_ids.contains(id)))
        }
        PlaybackCommand::AmbientPlayTrack(track_id)
        | PlaybackCommand::AmbientEnqueue { track_id, .. } => tracks_valid(&[*track_id]),
        PlaybackCommand::AmbientSetQueue { track_ids, .. }
        | PlaybackCommand::AmbientPlaySequence { track_ids, .. }
        | PlaybackCommand::FireInterruptSequence { track_ids, .. } => tracks_valid(track_ids),
        PlaybackCommand::AmbientSkipNext {
            follow_next_id: Some(track_id),
            ..
        } => tracks_valid(&[*track_id]),
        PlaybackCommand::StartLoop(looping_sfx) => mode.is_some_and(|mode| {
            mode.soundboard_items
                .get(&looping_sfx.soundboard_id)
                .is_some_and(|items| items.contains(&looping_sfx.item_path))
        }),
        _ => true,
    }
}

fn prune_for_catalog(
    state: &mut PlaybackState,
    catalog: &CatalogSnapshot,
    now_monotonic_ms: u64,
    active_preset_content_changed: bool,
) -> Result<bool, PlaybackActorError> {
    let mut changed = false;
    if let Some(tracks) = &catalog.tracks {
        let previous_queue = state.ambient.queue.len();
        let previous_history = state.ambient.history.len();
        state.ambient.queue.retain(|id| tracks.contains_key(id));
        state.ambient.history.retain(|id| tracks.contains_key(id));
        changed |= previous_queue != state.ambient.queue.len()
            || previous_history != state.ambient.history.len();
        if state
            .ambient
            .current_track_id
            .is_some_and(|id| !tracks.contains_key(&id))
        {
            state.ambient.current_track_id = None;
            state.ambient.position_ms = 0;
            state.ambient.position_anchor_ms = None;
            state.is_playing = false;
            changed = true;
        }
        if let Some(interrupt) = state.interrupt.as_mut() {
            let previous = interrupt.queue.len();
            interrupt.queue.retain(|id| tracks.contains_key(id));
            changed |= previous != interrupt.queue.len();
            if !tracks.contains_key(&interrupt.current_track_id) {
                state.interrupt = None;
                if state.is_playing && state.ambient.current_track_id.is_some() {
                    state.ambient.position_anchor_ms = Some(now_monotonic_ms);
                }
                changed = true;
            }
        }
    }

    if let Some(modes) = &catalog.modes {
        if state
            .active_mode_id
            .as_ref()
            .is_some_and(|mode_id| !modes.contains_key(mode_id))
        {
            state.active_mode_id = None;
            state.active_soundboard_id = None;
            state.active_preset_ids.clear();
            state.looping_sfx.clear();
            changed = true;
        }
        let active_mode = state
            .active_mode_id
            .as_ref()
            .and_then(|mode_id| modes.get(mode_id));
        if state
            .active_soundboard_id
            .as_ref()
            .is_some_and(|soundboard_id| {
                active_mode.is_none_or(|mode| !mode.soundboard_items.contains_key(soundboard_id))
            })
        {
            state.active_soundboard_id = None;
            changed = true;
        }
        let previous_presets = state.active_preset_ids.len();
        state.active_preset_ids.retain(|preset_id| {
            active_mode.is_some_and(|mode| mode.preset_ids.contains(preset_id))
        });
        changed |= previous_presets != state.active_preset_ids.len();
        let previous_loops = state.looping_sfx.len();
        state.looping_sfx.retain(|looping_sfx| {
            active_mode.is_some_and(|mode| {
                mode.soundboard_items
                    .get(&looping_sfx.soundboard_id)
                    .is_some_and(|items| items.contains(&looping_sfx.item_path))
            })
        });
        changed |= previous_loops != state.looping_sfx.len();
        let multiple_outputs = active_mode_allows_multiple_outputs(state, modes);
        changed |= state.apply_output_policy(multiple_outputs);
    }

    if active_preset_content_changed {
        state.preset_revision = state
            .preset_revision
            .checked_add(1)
            .ok_or(PlaybackError::PresetRevisionOverflow)?;
        changed = true;
    }
    Ok(changed)
}

/// Without an active mode the room plays through one output.
fn active_mode_allows_multiple_outputs(
    state: &PlaybackState,
    modes: &BTreeMap<String, CatalogMode>,
) -> bool {
    state
        .active_mode_id
        .as_ref()
        .and_then(|mode_id| modes.get(mode_id))
        .is_some_and(|mode| mode.multiple_outputs)
}

fn emit_events(sender: &broadcast::Sender<DomainEvent>, events: Vec<DomainEvent>) {
    for event in events {
        let _ = sender.send(event);
    }
}

fn is_fatal(error: &PlaybackActorError) -> bool {
    matches!(
        error,
        PlaybackActorError::Persistence(_)
            | PlaybackActorError::PersistenceConflict
            | PlaybackActorError::PublicationRevisionOverflow
            | PlaybackActorError::ConnectionIdOverflow
            | PlaybackActorError::ClockUnavailable
    )
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::error::Error;
    use std::fmt::{self, Display, Formatter};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;

    use music_domain::{
        CuePlayback, CuePlaylist, CuePreset, CueSfx, DomainEvent, LibraryPath, LoopMode,
        LoopingSfx, PlaybackCommand, TrackId, UnitInterval,
    };
    use serde_json::Value;

    use super::{
        CatalogGeneration, CatalogMode, CatalogSnapshot, CatalogTrack, ClientRegistration,
        PlaybackActorConfig, PlaybackActorError, PlaybackClock, QueueRandom,
        ResolvedPlaybackCommand, playback_catalog_tracks, start_playback_actor,
    };
    use crate::library::LibraryCatalogTrack;
    use crate::modes::{ModeCatalogPublication, ModePlaybackReferences, ModePresetKey};
    use crate::playback::{
        PlaybackStateStore, StoreCompareAndSwap, StoreFuture, StoredPlaybackSnapshot,
    };

    #[derive(Debug, Clone, Copy)]
    struct FakeStoreError;

    impl Display for FakeStoreError {
        fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
            formatter.write_str("injected storage error")
        }
    }

    impl Error for FakeStoreError {}

    #[derive(Debug, Default)]
    struct FakeStoreState {
        snapshot: Option<StoredPlaybackSnapshot>,
        fail_compare_and_swap: bool,
        writes: usize,
    }

    #[derive(Debug, Default)]
    struct FakeStore {
        state: Mutex<FakeStoreState>,
    }

    impl FakeStore {
        fn guard(&self) -> MutexGuard<'_, FakeStoreState> {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        fn set_compare_and_swap_failure(&self, value: bool) {
            self.guard().fail_compare_and_swap = value;
        }

        fn snapshot_json(&self) -> Option<String> {
            self.guard()
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.state_json.clone())
        }

        fn writes(&self) -> usize {
            self.guard().writes
        }
    }

    impl PlaybackStateStore for FakeStore {
        type Error = FakeStoreError;

        fn load(&self, _id: i64) -> StoreFuture<'_, Option<StoredPlaybackSnapshot>, Self::Error> {
            let snapshot = self.guard().snapshot.clone();
            Box::pin(async move { Ok(snapshot) })
        }

        fn insert_if_missing<'a>(
            &'a self,
            _id: i64,
            state_json: &'a str,
        ) -> StoreFuture<'a, bool, Self::Error> {
            Box::pin(async move {
                let mut state = self.guard();
                if state.snapshot.is_some() {
                    return Ok(false);
                }
                state.snapshot = Some(StoredPlaybackSnapshot {
                    state_json: state_json.to_owned(),
                    storage_revision: 0,
                });
                state.writes += 1;
                Ok(true)
            })
        }

        fn compare_and_swap<'a>(
            &'a self,
            _id: i64,
            expected_storage_revision: i64,
            state_json: &'a str,
        ) -> StoreFuture<'a, StoreCompareAndSwap, Self::Error> {
            Box::pin(async move {
                let mut state = self.guard();
                if state.fail_compare_and_swap {
                    return Err(FakeStoreError);
                }
                let Some(snapshot) = state.snapshot.as_mut() else {
                    return Ok(StoreCompareAndSwap::Conflict);
                };
                if snapshot.storage_revision != expected_storage_revision {
                    return Ok(StoreCompareAndSwap::Conflict);
                }
                let next_revision = expected_storage_revision + 1;
                snapshot.storage_revision = next_revision;
                snapshot.state_json = state_json.to_owned();
                state.writes += 1;
                Ok(StoreCompareAndSwap::Updated {
                    storage_revision: next_revision,
                })
            })
        }
    }

    #[derive(Debug, Clone, Default)]
    struct TestClock {
        monotonic_ms: Arc<AtomicU64>,
    }

    impl TestClock {
        fn set(&self, monotonic_ms: u64) {
            self.monotonic_ms.store(monotonic_ms, Ordering::SeqCst);
        }
    }

    impl PlaybackClock for TestClock {
        fn sample(&self) -> Result<music_domain::ClockSample, PlaybackActorError> {
            let monotonic_ms = self.monotonic_ms.load(Ordering::SeqCst);
            music_domain::ClockSample::new(
                monotonic_ms,
                1_800_000_000.0 + monotonic_ms as f64 / 1_000.0,
            )
            .map_err(PlaybackActorError::Domain)
        }
    }

    #[derive(Debug, Default)]
    struct FirstRandom;

    impl QueueRandom for FirstRandom {
        fn index(&mut self, _upper_exclusive: usize) -> usize {
            0
        }
    }

    fn test_config() -> PlaybackActorConfig {
        PlaybackActorConfig {
            position_flush_interval: Duration::from_secs(3_600),
            // Most tests play without an output; keep the pause out of them.
            output_loss_grace: Duration::from_secs(86_400),
            ..PlaybackActorConfig::default()
        }
    }

    fn registration(client_id: &str, default_output: bool) -> ClientRegistration {
        ClientRegistration {
            client_id: client_id.to_owned(),
            name: format!("{client_id} player"),
            remembered_name: None,
            is_default_output: default_output,
            local_output: false,
        }
    }

    #[test]
    fn compact_playback_catalog_preserves_duration_and_wrap_order() -> Result<(), Box<dyn Error>> {
        let first = TrackId::new(1)?;
        let second = TrackId::new(2)?;
        let catalog = playback_catalog_tracks(vec![
            LibraryCatalogTrack {
                id: second,
                path: LibraryPath::parse("Zulu/second.mp3")?,
                duration: Duration::ZERO,
            },
            LibraryCatalogTrack {
                id: first,
                path: LibraryPath::parse("Alpha/first.mp3")?,
                duration: Duration::from_millis(1_500),
            },
        ]);

        assert_eq!(catalog[&first].duration_ms, Some(1_500));
        assert_eq!(catalog[&first].follow_next_id, Some(second));
        assert_eq!(catalog[&second].duration_ms, None);
        assert_eq!(catalog[&second].follow_next_id, Some(first));
        Ok(())
    }

    #[tokio::test]
    async fn persists_before_publishing_a_durable_mutation() -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let spawned = start_playback_actor(
            Arc::clone(&store),
            TestClock::default(),
            FirstRandom,
            test_config(),
            CatalogSnapshot::default(),
        )
        .await?;
        let mut states = spawned.handle.subscribe_state();

        let result = spawned
            .handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetPlaying(true),
            ))
            .await?;

        assert!(result.changed);
        assert_eq!(result.publication_revision, 1);
        states.changed().await?;
        assert!(states.borrow().state.is_playing);
        let stored: Value =
            serde_json::from_str(&store.snapshot_json().ok_or("missing snapshot")?)?;
        assert_eq!(stored["revision"], 1);
        assert_eq!(stored["is_playing"], true);
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn persistence_failure_keeps_publication_and_terminates_owner()
    -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let spawned = start_playback_actor(
            Arc::clone(&store),
            TestClock::default(),
            FirstRandom,
            test_config(),
            CatalogSnapshot::default(),
        )
        .await?;
        let states = spawned.handle.subscribe_state();
        store.set_compare_and_swap_failure(true);

        let result = spawned
            .handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetPlaying(true),
            ))
            .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => {
                return Err(
                    std::io::Error::other("injected persistence failure did not surface").into(),
                );
            }
        };

        assert!(matches!(error, PlaybackActorError::Persistence(_)));
        assert!(!states.borrow().state.is_playing);
        assert_eq!(states.borrow().state.publication_revision, 0);
        assert!(matches!(
            spawned.task.await?,
            Err(PlaybackActorError::Persistence(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn cue_transients_wait_for_the_atomic_state_persistence() -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let generation = CatalogGeneration {
            library: 2,
            modes: 3,
        };
        let spawned = start_playback_actor(
            Arc::clone(&store),
            TestClock::default(),
            FirstRandom,
            test_config(),
            CatalogSnapshot {
                generation,
                tracks: Some(BTreeMap::from([(
                    TrackId::new(1)?,
                    CatalogTrack::default(),
                )])),
                modes: Some(BTreeMap::from([(
                    "table".to_owned(),
                    CatalogMode {
                        soundboard_items: BTreeMap::from([(
                            "main".to_owned(),
                            BTreeSet::from(["door.wav".to_owned()]),
                        )]),
                        cue_ids: BTreeSet::from(["arrival".to_owned()]),
                        preset_ids: BTreeSet::from(["cinematic".to_owned()]),
                        multiple_outputs: false,
                    },
                )])),
            },
        )
        .await?;
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::SetActiveMode(Some("table".to_owned())),
                generation,
            ))
            .await?;
        let states = spawned.handle.subscribe_state();
        let mut events = spawned.handle.subscribe_events();
        store.set_compare_and_swap_failure(true);

        let result = spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::FireCue(CuePlayback {
                    mode_id: "table".to_owned(),
                    cue_id: "arrival".to_owned(),
                    preset: Some(CuePreset {
                        preset_id: "cinematic".to_owned(),
                        crossfade_ms: Some(1_500),
                    }),
                    playlist: Some(CuePlaylist {
                        track_ids: vec![TrackId::new(1)?],
                        start_index: 0,
                        start_ms: 2_500,
                        source_playlist_id: 9,
                    }),
                    loops: Vec::new(),
                    sfx: vec![CueSfx {
                        soundboard_id: "main".to_owned(),
                        item_path: "door.wav".to_owned(),
                        volume: UnitInterval::new(0.7)?,
                    }],
                }),
                generation,
            ))
            .await;

        assert!(matches!(result, Err(PlaybackActorError::Persistence(_))));
        assert_eq!(
            states.borrow().state.active_mode_id.as_deref(),
            Some("table")
        );
        assert!(states.borrow().state.active_preset_ids.is_empty());
        assert!(states.borrow().state.ambient.current_track_id.is_none());
        assert!(events.try_recv().is_err());
        assert!(matches!(
            spawned.task.await?,
            Err(PlaybackActorError::Persistence(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn position_report_is_silent_and_flushes_on_shutdown() -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let clock = TestClock::default();
        let spawned = start_playback_actor(
            Arc::clone(&store),
            clock.clone(),
            FirstRandom,
            test_config(),
            CatalogSnapshot::default(),
        )
        .await?;
        let connection = spawned.handle.open_connection().await?;
        spawned
            .handle
            .register_connection(connection, registration("output", true))
            .await?;
        let writes_before_report = store.writes();
        clock.set(2_000);

        let result = spawned
            .handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::ReportPosition {
                    device_id: "output".to_owned(),
                    position_ms: 1_750,
                    track_id: None,
                },
            ))
            .await?;

        assert!(result.changed);
        assert_eq!(store.writes(), writes_before_report);
        spawned.handle.shutdown();
        spawned.task.await??;
        assert_eq!(store.writes(), writes_before_report + 1);
        let stored: Value =
            serde_json::from_str(&store.snapshot_json().ok_or("missing snapshot")?)?;
        assert_eq!(stored["last_position_report"]["position_ms"], 1_750);
        Ok(())
    }

    #[tokio::test]
    async fn disconnecting_one_sibling_does_not_deactivate_the_other() -> Result<(), Box<dyn Error>>
    {
        let store = Arc::new(FakeStore::default());
        let spawned = start_playback_actor(
            store,
            TestClock::default(),
            FirstRandom,
            test_config(),
            CatalogSnapshot::default(),
        )
        .await?;
        let first = spawned.handle.open_connection().await?;
        let second = spawned.handle.open_connection().await?;
        spawned
            .handle
            .register_connection(first, registration("shared", true))
            .await?;
        spawned
            .handle
            .register_connection(second, registration("shared", true))
            .await?;

        assert!(!spawned.handle.disconnect(first).await?.changed);
        assert_eq!(
            spawned
                .handle
                .snapshot()
                .await?
                .state
                .active_output_device_ids,
            ["shared"]
        );
        assert!(spawned.handle.disconnect(second).await?.changed);
        assert!(
            spawned
                .handle
                .snapshot()
                .await?
                .state
                .active_output_device_ids
                .is_empty()
        );
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn losing_the_last_output_pauses_after_the_grace_unless_one_returns()
    -> Result<(), Box<dyn Error>> {
        let clock = TestClock::default();
        let config = PlaybackActorConfig {
            output_loss_grace: Duration::from_millis(100),
            ..test_config()
        };
        let spawned = start_playback_actor(
            Arc::new(FakeStore::default()),
            clock.clone(),
            FirstRandom,
            config,
            CatalogSnapshot::default(),
        )
        .await?;
        let handle = &spawned.handle;
        handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetPlaying(true),
            ))
            .await?;

        // A reconnect inside the grace keeps playing.
        let tv = handle.open_connection().await?;
        handle
            .register_connection(tv, registration("tv", true))
            .await?;
        handle.disconnect(tv).await?;
        let tv = handle.open_connection().await?;
        handle
            .register_connection(tv, registration("tv", true))
            .await?;
        clock.set(150);
        let resumed = handle.snapshot().await?;
        assert!(resumed.state.is_playing);
        assert_eq!(resumed.state.active_output_device_ids, ["tv"]);

        // A remote that is not an output does not keep playback alive.
        let phone = handle.open_connection().await?;
        handle
            .register_connection(phone, registration("phone", false))
            .await?;
        handle.disconnect(tv).await?;
        assert!(handle.snapshot().await?.state.is_playing);
        let mut states = handle.subscribe_state();
        clock.set(250);
        let _ = handle.snapshot().await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while states.borrow_and_update().state.is_playing {
                states.changed().await?;
            }
            Ok::<(), tokio::sync::watch::error::RecvError>(())
        })
        .await??;

        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    async fn wait_until_paused(handle: &super::PlaybackActorHandle) -> Result<(), Box<dyn Error>> {
        let mut states = handle.subscribe_state();
        // Wake the owner so it notices the clock the test just moved.
        let _ = handle.snapshot().await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while states.borrow_and_update().state.is_playing {
                states.changed().await?;
            }
            Ok::<(), tokio::sync::watch::error::RecvError>(())
        })
        .await??;
        Ok(())
    }

    async fn still_playing(handle: &super::PlaybackActorHandle) -> Result<bool, Box<dyn Error>> {
        let _ = handle.snapshot().await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(handle.snapshot().await?.state.is_playing)
    }

    #[tokio::test]
    async fn local_listeners_keep_playback_alive_and_deselecting_pauses_at_once()
    -> Result<(), Box<dyn Error>> {
        let clock = TestClock::default();
        let config = PlaybackActorConfig {
            output_loss_grace: Duration::from_millis(100),
            polling_output_window: Duration::from_millis(50),
            ..test_config()
        };
        let spawned = start_playback_actor(
            Arc::new(FakeStore::default()),
            clock.clone(),
            FirstRandom,
            config,
            CatalogSnapshot::default(),
        )
        .await?;
        let handle = &spawned.handle;
        let play = || {
            handle.execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetPlaying(true),
            ))
        };
        let deselect = || {
            handle.execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetActiveOutputs(Vec::new()),
            ))
        };

        // A device playing by its own switch is a listener: neither the
        // grace period nor switching the last output off pauses the room.
        let table = handle.open_connection().await?;
        handle
            .register_connection(
                table,
                ClientRegistration {
                    local_output: true,
                    ..registration("table", false)
                },
            )
            .await?;
        let phone = handle.open_connection().await?;
        handle
            .register_connection(phone, registration("phone", true))
            .await?;
        play().await?;
        deselect().await?;
        clock.set(150);
        assert!(still_playing(handle).await?);

        // Once it leaves, nobody is listening.
        handle.disconnect(table).await?;
        clock.set(400);
        wait_until_paused(handle).await?;

        // A polling output counts only while it keeps polling.
        play().await?;
        clock.set(480);
        let _ = handle.snapshot_for_polling_output().await?;
        clock.set(510);
        assert!(still_playing(handle).await?);
        clock.set(700);
        wait_until_paused(handle).await?;

        // With no listener, switching the last output off pauses at once.
        handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetActiveOutputs(vec!["phone".to_owned()]),
            ))
            .await?;
        play().await?;
        deselect().await?;
        let deselected = handle.snapshot().await?.state;
        assert!(!deselected.is_playing);
        assert!(deselected.active_output_device_ids.is_empty());

        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn active_mode_owns_the_output_policy() -> Result<(), Box<dyn Error>> {
        let generation = CatalogGeneration {
            library: 0,
            modes: 1,
        };
        let mode = |multiple_outputs| ModePlaybackReferences {
            multiple_outputs,
            ..ModePlaybackReferences::default()
        };
        let catalog = CatalogSnapshot {
            generation,
            tracks: None,
            modes: Some(BTreeMap::from([
                (
                    "party".to_owned(),
                    CatalogMode {
                        multiple_outputs: true,
                        ..CatalogMode::default()
                    },
                ),
                ("table".to_owned(), CatalogMode::default()),
            ])),
        };
        let spawned = start_playback_actor(
            Arc::new(FakeStore::default()),
            TestClock::default(),
            FirstRandom,
            test_config(),
            catalog,
        )
        .await?;
        let handle = &spawned.handle;
        for (client_id, default_output) in [("tv", true), ("phone", true)] {
            let connection = handle.open_connection().await?;
            handle
                .register_connection(connection, registration(client_id, default_output))
                .await?;
        }
        let outputs = || vec!["tv".to_owned(), "phone".to_owned()];
        let set_mode = |mode_id: &str| {
            ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::SetActiveMode(Some(mode_id.to_owned())),
                generation,
            )
        };
        let state = handle.snapshot().await?.state;
        assert!(!state.multiple_outputs);
        assert_eq!(state.active_output_device_ids, ["tv"]);

        handle.execute(set_mode("party")).await?;
        handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetActiveOutputs(outputs()),
            ))
            .await?;
        let state = handle.snapshot().await?.state;
        assert!(state.multiple_outputs);
        assert_eq!(state.active_output_device_ids, ["tv", "phone"]);

        handle.execute(set_mode("table")).await?;
        let state = handle.snapshot().await?.state;
        assert!(!state.multiple_outputs);
        assert_eq!(state.active_output_device_ids, ["tv"]);

        handle.execute(set_mode("party")).await?;
        handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::SetActiveOutputs(outputs()),
            ))
            .await?;
        handle
            .replace_mode_catalog(ModeCatalogPublication {
                generation: 2,
                modes: BTreeMap::from([
                    ("party".to_owned(), mode(false)),
                    ("table".to_owned(), mode(false)),
                ]),
                changed_presets: BTreeSet::new(),
            })
            .await?;
        let state = handle.snapshot().await?.state;
        assert!(!state.multiple_outputs);
        assert_eq!(state.active_output_device_ids, ["tv"]);
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn remembered_metadata_changes_projection_without_changing_live_activation()
    -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let spawned = start_playback_actor(
            store,
            TestClock::default(),
            FirstRandom,
            test_config(),
            CatalogSnapshot::default(),
        )
        .await?;
        let connection = spawned.handle.open_connection().await?;
        spawned
            .handle
            .register_connection(connection, registration("screen", false))
            .await?;

        assert!(
            spawned
                .handle
                .refresh_client_metadata(
                    "screen".to_owned(),
                    Some("Living Room TV".to_owned()),
                    true,
                )
                .await?
                .changed
        );
        let remembered = spawned.handle.snapshot().await?;
        assert_eq!(remembered.connected_clients[0].name, "Living Room TV");
        assert!(remembered.connected_clients[0].is_default_output);
        assert!(remembered.state.active_output_device_ids.is_empty());

        spawned
            .handle
            .refresh_client_metadata("screen".to_owned(), None, false)
            .await?;
        let forgotten = spawned.handle.snapshot().await?;
        assert_eq!(forgotten.connected_clients[0].name, "screen player");
        assert!(!forgotten.connected_clients[0].is_default_output);
        assert!(forgotten.state.active_output_device_ids.is_empty());
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn rejects_stale_or_missing_catalog_references_and_emits_transients()
    -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let generation = CatalogGeneration {
            library: 4,
            modes: 7,
        };
        let catalog = CatalogSnapshot {
            generation,
            tracks: Some(BTreeMap::from([(
                TrackId::new(1)?,
                CatalogTrack::default(),
            )])),
            modes: Some(BTreeMap::from([(
                "tabletop".to_owned(),
                CatalogMode {
                    soundboard_items: BTreeMap::from([(
                        "storm".to_owned(),
                        BTreeSet::from(["thunder.mp3".to_owned()]),
                    )]),
                    cue_ids: BTreeSet::new(),
                    preset_ids: BTreeSet::new(),
                    multiple_outputs: false,
                },
            )])),
        };
        let spawned = start_playback_actor(
            store,
            TestClock::default(),
            FirstRandom,
            test_config(),
            catalog,
        )
        .await?;

        let stale = spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::AmbientPlayTrack(TrackId::new(1)?),
                CatalogGeneration::default(),
            ))
            .await;
        assert!(matches!(
            stale,
            Err(PlaybackActorError::StaleCatalog { .. })
        ));
        let missing = spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::AmbientPlayTrack(TrackId::new(2)?),
                generation,
            ))
            .await;
        assert!(matches!(
            missing,
            Err(PlaybackActorError::InvalidCatalogReference)
        ));

        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::SetActiveMode(Some("tabletop".to_owned())),
                generation,
            ))
            .await?;
        let unknown_item = spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::FireSfx {
                    soundboard_id: "storm".to_owned(),
                    item_path: "missing.mp3".to_owned(),
                    volume: UnitInterval::new(0.75)?,
                },
                generation,
            ))
            .await;
        assert!(matches!(
            unknown_item,
            Err(PlaybackActorError::InvalidCatalogReference)
        ));
        let mut events = spawned.handle.subscribe_events();
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::FireSfx {
                    soundboard_id: "storm".to_owned(),
                    item_path: "thunder.mp3".to_owned(),
                    volume: UnitInterval::new(0.75)?,
                },
                generation,
            ))
            .await?;
        assert!(matches!(
            events.recv().await?,
            DomainEvent::SfxFired { soundboard_id, .. } if soundboard_id == "storm"
        ));
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn mode_publication_revises_changed_active_presets_and_prunes_deleted_ones()
    -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let initial_generation = CatalogGeneration {
            library: 0,
            modes: 1,
        };
        let mode = || ModePlaybackReferences {
            soundboard_items: BTreeMap::new(),
            cue_ids: BTreeSet::new(),
            preset_ids: BTreeSet::from(["calm".to_owned()]),
            multiple_outputs: false,
        };
        let catalog = CatalogSnapshot {
            generation: initial_generation,
            tracks: None,
            modes: Some(BTreeMap::from([(
                "tabletop".to_owned(),
                CatalogMode {
                    soundboard_items: BTreeMap::new(),
                    cue_ids: BTreeSet::new(),
                    preset_ids: BTreeSet::from(["calm".to_owned()]),
                    multiple_outputs: false,
                },
            )])),
        };
        let spawned = start_playback_actor(
            store,
            TestClock::default(),
            FirstRandom,
            test_config(),
            catalog,
        )
        .await?;
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::SetActiveMode(Some("tabletop".to_owned())),
                initial_generation,
            ))
            .await?;
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::SetActivePresets {
                    preset_ids: vec!["calm".to_owned()],
                    crossfade_ms: None,
                },
                initial_generation,
            ))
            .await?;
        let before = spawned.handle.snapshot().await?.state.preset_revision;
        let changed = BTreeSet::from([ModePresetKey {
            mode_id: "tabletop".to_owned(),
            preset_id: "calm".to_owned(),
        }]);

        spawned
            .handle
            .replace_mode_catalog(ModeCatalogPublication {
                generation: 2,
                modes: BTreeMap::from([("tabletop".to_owned(), mode())]),
                changed_presets: changed.clone(),
            })
            .await?;
        let revised = spawned.handle.snapshot().await?;
        assert_eq!(revised.state.preset_revision, before + 1);
        assert_eq!(revised.state.active_preset_ids, ["calm"]);

        spawned
            .handle
            .replace_mode_catalog(ModeCatalogPublication {
                generation: 3,
                modes: BTreeMap::from([("tabletop".to_owned(), ModePlaybackReferences::default())]),
                changed_presets: changed,
            })
            .await?;
        let pruned = spawned.handle.snapshot().await?;
        assert_eq!(pruned.state.preset_revision, before + 2);
        assert!(pruned.state.active_preset_ids.is_empty());
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn occurrence_checks_precede_advancement_position_and_queue_writes()
    -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let generation = CatalogGeneration {
            library: 1,
            modes: 0,
        };
        let a = TrackId::new(1)?;
        let b = TrackId::new(2)?;
        let catalog = CatalogSnapshot {
            generation,
            tracks: Some(
                [a, b]
                    .into_iter()
                    .map(|id| {
                        (
                            id,
                            CatalogTrack {
                                duration_ms: None,
                                follow_next_id: None,
                            },
                        )
                    })
                    .collect(),
            ),
            modes: None,
        };
        let spawned = start_playback_actor(
            store.clone(),
            TestClock::default(),
            FirstRandom,
            test_config(),
            catalog,
        )
        .await?;
        let handle = &spawned.handle;
        let connection = handle.open_connection().await?;
        for i in 0..1000 {
            handle
                .register_connection(connection, registration(&format!("guest-{i}"), false))
                .await?;
        }
        assert!(handle.snapshot().await?.state.device_volumes.is_empty());
        handle
            .register_connection(connection, registration("speaker", true))
            .await?;
        handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::AmbientPlaySequence {
                    track_ids: vec![a, a, b],
                    start_index: 0,
                    source_playlist_id: None,
                },
                generation,
            ))
            .await?;
        let epoch = handle.snapshot().await?.state.position_epoch;
        assert!(
            handle
                .ambient_skip_next(Some(a), Some(epoch))
                .await?
                .changed
        );
        let second = handle.snapshot().await?.state;
        assert_eq!(second.ambient.current_track_id, Some(a));
        assert_eq!(second.ambient.queue, [b]);
        let writes = store.writes();
        assert!(
            !handle
                .ambient_skip_next(Some(a), Some(epoch))
                .await?
                .changed
        );
        let stale_edit = PlaybackCommand::AmbientSetQueue {
            track_ids: vec![a],
            expected_queue: Some(vec![a, b]),
        };
        assert_eq!(
            handle
                .execute(ResolvedPlaybackCommand::at_generation(
                    stale_edit, generation
                ))
                .await,
            Err(PlaybackActorError::QueueChanged)
        );
        assert_eq!(store.writes(), writes);
        let report = |epoch, client| {
            ResolvedPlaybackCommand::direct(PlaybackCommand::ReportPosition {
                device_id: "speaker".into(),
                position_ms: 8000,
                track_id: Some(a),
            })
            .for_epoch(Some(epoch))
            .from_guest(client)
        };
        assert!(
            handle
                .execute(report(second.position_epoch, connection))
                .await?
                .changed
        );
        handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::AmbientSeek(2000),
            ))
            .await?;
        let sought = handle.snapshot().await?.state;
        assert!(
            !handle
                .execute(report(second.position_epoch, connection))
                .await?
                .changed
        );
        let duplicate = handle.open_connection().await?;
        handle
            .register_connection(duplicate, registration("speaker", false))
            .await?;
        assert!(
            !handle
                .execute(report(sought.position_epoch, duplicate))
                .await?
                .changed
        );
        assert_eq!(handle.snapshot().await?.state.ambient.position_ms, 2000);
        assert!(handle.ambient_skip_next(None, None).await?.changed);
        assert_eq!(
            handle.snapshot().await?.state.ambient.current_track_id,
            Some(b)
        );
        handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn server_advancer_moves_once_when_client_and_deadline_race() -> Result<(), Box<dyn Error>>
    {
        let store = Arc::new(FakeStore::default());
        let clock = TestClock::default();
        let generation = CatalogGeneration {
            library: 1,
            modes: 0,
        };
        let first = TrackId::new(1)?;
        let second = TrackId::new(2)?;
        let catalog = CatalogSnapshot {
            generation,
            tracks: Some(BTreeMap::from([
                (
                    first,
                    CatalogTrack {
                        duration_ms: Some(100),
                        follow_next_id: Some(second),
                    },
                ),
                (
                    second,
                    CatalogTrack {
                        duration_ms: Some(100),
                        follow_next_id: Some(first),
                    },
                ),
            ])),
            modes: None,
        };
        let config = PlaybackActorConfig {
            track_end_grace: Duration::from_millis(10),
            ..test_config()
        };
        let spawned =
            start_playback_actor(store, clock.clone(), FirstRandom, config, catalog).await?;

        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::AmbientPlaySequence {
                    track_ids: vec![first, second],
                    start_index: 0,
                    source_playlist_id: None,
                },
                generation,
            ))
            .await?;
        clock.set(111);
        let _ = spawned.handle.snapshot().await?;
        let raced = spawned
            .handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::AmbientSkipNext {
                    follow_next_id: None,
                    expected_track_id: Some(first),
                },
            ))
            .await?;
        let snapshot = spawned.handle.snapshot().await?;

        assert_eq!(snapshot.state.ambient.current_track_id, Some(second));
        assert_eq!(snapshot.state.ambient.history, [first]);
        assert_eq!(snapshot.state.publication_revision, 2);
        assert_eq!(raced.publication_revision, 2);

        spawned
            .handle
            .execute(ResolvedPlaybackCommand::direct(
                PlaybackCommand::AmbientSetLoop(LoopMode::Follow),
            ))
            .await?;
        let mut states = spawned.handle.subscribe_state();
        clock.set(222);
        let _ = spawned.handle.snapshot().await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                states.changed().await?;
                if states.borrow().state.ambient.current_track_id == Some(first) {
                    return Ok::<(), tokio::sync::watch::error::RecvError>(());
                }
            }
        })
        .await??;
        assert!(states.borrow().state.ambient.queue.is_empty());
        assert_eq!(states.borrow().state.ambient.history, [first, second]);

        spawned.handle.ambient_skip_next(Some(first), None).await?;
        let manually_advanced = spawned.handle.snapshot().await?;
        assert_eq!(
            manually_advanced.state.ambient.current_track_id,
            Some(second)
        );
        assert!(manually_advanced.state.ambient.queue.is_empty());
        assert_eq!(
            manually_advanced.state.ambient.history,
            [first, second, first]
        );
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn unknown_ambient_waits_for_client_but_unknown_interrupt_is_bounded()
    -> Result<(), Box<dyn Error>> {
        let store = Arc::new(FakeStore::default());
        let clock = TestClock::default();
        let generation = CatalogGeneration {
            library: 1,
            modes: 0,
        };
        let track_id = TrackId::new(1)?;
        let catalog = CatalogSnapshot {
            generation,
            tracks: Some(BTreeMap::from([(
                track_id,
                CatalogTrack {
                    duration_ms: None,
                    follow_next_id: Some(track_id),
                },
            )])),
            modes: None,
        };
        let config = PlaybackActorConfig {
            track_end_grace: Duration::from_millis(10),
            interrupt_unknown_duration: Duration::from_millis(100),
            ..test_config()
        };
        let spawned =
            start_playback_actor(store, clock.clone(), FirstRandom, config, catalog).await?;

        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::AmbientPlayTrack(track_id),
                generation,
            ))
            .await?;
        clock.set(10_000);
        let _ = spawned.handle.snapshot().await?;
        assert_eq!(
            spawned
                .handle
                .snapshot()
                .await?
                .state
                .ambient
                .current_track_id,
            Some(track_id)
        );

        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::FireInterruptSequence {
                    track_ids: vec![track_id],
                    fade: music_domain::InterruptFade {
                        return_to_ambient: true,
                        fade_in_ms: 0,
                        fade_out_ms: 0,
                        duck_to: None,
                    },
                },
                generation,
            ))
            .await?;
        let mut states = spawned.handle.subscribe_state();
        clock.set(10_111);
        let _ = spawned.handle.snapshot().await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                states.changed().await?;
                if states.borrow().state.interrupt.is_none() {
                    return Ok::<(), tokio::sync::watch::error::RecvError>(());
                }
            }
        })
        .await??;
        assert_eq!(
            states.borrow().state.ambient.current_track_id,
            Some(track_id)
        );
        assert!(states.borrow().state.is_playing);
        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }

    #[tokio::test]
    async fn looping_sfx_restart_resets_deadline_and_stop_cancels_it() -> Result<(), Box<dyn Error>>
    {
        let store = Arc::new(FakeStore::default());
        let clock = TestClock::default();
        let generation = CatalogGeneration {
            library: 0,
            modes: 1,
        };
        let catalog = CatalogSnapshot {
            generation,
            tracks: None,
            modes: Some(BTreeMap::from([(
                "tabletop".to_owned(),
                CatalogMode {
                    soundboard_items: BTreeMap::from([(
                        "storm".to_owned(),
                        BTreeSet::from(["rain.mp3".to_owned()]),
                    )]),
                    cue_ids: BTreeSet::new(),
                    preset_ids: BTreeSet::new(),
                    multiple_outputs: false,
                },
            )])),
        };
        let spawned =
            start_playback_actor(store, clock.clone(), FirstRandom, test_config(), catalog).await?;
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::SetActiveMode(Some("tabletop".to_owned())),
                generation,
            ))
            .await?;
        let looping_sfx = LoopingSfx::new(
            "rain".to_owned(),
            "Rain".to_owned(),
            "storm".to_owned(),
            "rain.mp3".to_owned(),
            1.0,
            UnitInterval::new(0.6)?,
        )?;
        let mut events = spawned.handle.subscribe_events();
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::StartLoop(looping_sfx.clone()),
                generation,
            ))
            .await?;
        assert!(matches!(events.recv().await?, DomainEvent::LoopStarted(_)));

        clock.set(500);
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::at_generation(
                PlaybackCommand::StartLoop(looping_sfx),
                generation,
            ))
            .await?;
        assert!(matches!(events.recv().await?, DomainEvent::LoopStarted(_)));
        clock.set(1_000);
        let _ = spawned.handle.snapshot().await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(25), events.recv())
                .await
                .is_err()
        );

        clock.set(1_500);
        let _ = spawned.handle.snapshot().await?;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), events.recv()).await??,
            DomainEvent::SfxFired { soundboard_id, .. } if soundboard_id == "storm"
        ));
        spawned
            .handle
            .execute(ResolvedPlaybackCommand::direct(PlaybackCommand::StopLoop(
                "rain".to_owned(),
            )))
            .await?;
        assert!(matches!(
            events.recv().await?,
            DomainEvent::LoopStopped { .. }
        ));
        clock.set(10_000);
        let _ = spawned.handle.snapshot().await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(25), events.recv())
                .await
                .is_err()
        );

        spawned.handle.shutdown();
        spawned.task.await??;
        Ok(())
    }
}
