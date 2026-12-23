use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use music_domain::{
    IndexedTrack, LibraryGeneration, LibraryPath, TrackId, TrackMetadata, TrackOriginal,
};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cleanup::{
    CleanupApplyOperation, CleanupApplyResult, CleanupBatchAppend, CleanupInputValue,
    CleanupMutationRepository, CleanupMutationValidationError, CleanupOperationKind,
    CleanupRevertMutation, CleanupRevertResult, CleanupSkip, MAX_CLEANUP_APPLY_OPERATIONS,
    MAX_CLEANUP_REVERT_ITEMS, MAX_CLEANUP_SCOPE_LABEL_CHARS,
};
use crate::playback::PlaybackActorHandle;
use crate::recovery::{
    RecoveryDomain, RecoveryJournalDraft, RecoveryJournalEntry, RecoveryJournalRepository,
    RecoveryOperation, RecoveryState, RecoveryTransition,
};

mod cleanup;
mod metadata_patch;
mod mutation;

pub use metadata_patch::{
    TrackMetadataField, TrackMetadataPatch, TrackMetadataPatchError, TrackMetadataPatchValue,
};
pub use mutation::{
    FolderDeletionResult, FolderMutationResult, LibraryFileMutation, LibraryFileMutationOutcome,
    LibraryFileTagReadFuture, LibraryFileTagValue, LibraryIndexMutationCommit,
    LibraryMutationEffects, LibraryMutationFailure, LibraryMutationFailureKind,
    LibraryMutationFuture, LibraryMutationValidationError, LibraryTrackMutationCommit,
    LibraryUploadDiscardFuture, LibraryUploadMutationCommit, LibraryUploadResolution,
    LibraryUploadResolutionFuture, UploadConflictPolicy,
};

const LIBRARY_COMMAND_CAPACITY: usize = 4;

/// Extension of the streaming copies that conversion publishes in the library.
pub const CONVERTED_TRACK_EXTENSION: &str = "m4a";

pub type LibraryDependencyError = Box<dyn Error + Send + Sync>;
pub type LibraryFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, LibraryDependencyError>> + Send + 'a>>;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ReconciliationStatus {
    Pending,
    Reconciling,
    Current,
    Failed,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LibraryStatus {
    pub generation: LibraryGeneration,
    pub status: ReconciliationStatus,
    pub scan_started_at_unix_seconds: Option<i64>,
    pub last_scan_at_unix_seconds: Option<i64>,
    pub last_error_code: Option<String>,
    pub discovered_tracks: u64,
}

/// The compact, ordered library projection needed by playback scheduling.
/// Keeping this separate from `IndexedTrack` prevents catalog refreshes from
/// loading metadata that the playback actor cannot use.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LibraryCatalogTrack {
    pub id: TrackId,
    pub path: LibraryPath,
    pub duration: Duration,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum LibrarySortKey {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Year,
    LengthSeconds,
    TrackNumber,
    AddedAt,
    Path,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SortOrder {
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LibrarySearch {
    pub query: String,
    pub limit: u16,
    pub offset: u64,
    pub sort: LibrarySortKey,
    pub order: SortOrder,
}

impl LibrarySearch {
    pub fn new(
        query: impl Into<String>,
        limit: u16,
        offset: u64,
        sort: LibrarySortKey,
        order: SortOrder,
    ) -> Result<Self, LibraryQueryError> {
        if !(1..=500).contains(&limit) {
            return Err(LibraryQueryError::InvalidLimit);
        }
        Ok(Self {
            query: query.into(),
            limit,
            offset,
            sort,
            order,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LibrarySearchResult {
    pub tracks: Vec<IndexedTrack>,
    pub total: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DiscoveredTrack {
    pub path: LibraryPath,
    pub metadata: TrackMetadata,
    pub duration: Duration,
    pub size_bytes: u64,
    pub mtime_unix_seconds: i64,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct ReconciliationSummary {
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    pub unchanged: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ReconciliationCommit {
    Applied {
        status: LibraryStatus,
        summary: ReconciliationSummary,
        track_ids: BTreeSet<TrackId>,
    },
    Conflict {
        current_generation: LibraryGeneration,
    },
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum LibraryQueryError {
    InvalidLimit,
}

impl Display for LibraryQueryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidLimit => "library search limit must be between 1 and 500",
        })
    }
}

impl Error for LibraryQueryError {}

/// What tells a person whether two files hold the same recording. The text
/// comes from the file's own tags, never from names entered in Music.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingDetails {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub duration: Duration,
}

#[derive(Debug)]
pub struct MissingTrack {
    pub id: TrackId,
    pub recording: RecordingDetails,
    pub has_original: bool,
    pub candidates: Vec<RecordingDetails>,
}

#[derive(Debug)]
pub struct MissingDecision {
    pub id: TrackId,
    pub path: LibraryPath,
    pub generation: u64,
    pub replacement: Option<LibraryPath>,
}

pub trait LibraryRepository: std::fmt::Debug + Send + Sync {
    fn status(&self) -> LibraryFuture<'_, LibraryStatus>;

    fn missing_tracks(&self) -> LibraryFuture<'_, Vec<MissingTrack>>;

    fn all_tracks(&self) -> LibraryFuture<'_, Vec<IndexedTrack>>;

    fn catalog_track_ids(&self) -> LibraryFuture<'_, Vec<TrackId>>;

    fn playback_catalog(&self) -> LibraryFuture<'_, Vec<LibraryCatalogTrack>>;

    fn track(&self, track_id: TrackId) -> LibraryFuture<'_, Option<IndexedTrack>>;

    fn track_by_path<'a>(
        &'a self,
        path: &'a LibraryPath,
    ) -> LibraryFuture<'a, Option<IndexedTrack>>;

    fn tracks_by_ids<'a>(
        &'a self,
        track_ids: &'a [TrackId],
    ) -> LibraryFuture<'a, Vec<IndexedTrack>>;

    fn search<'a>(&'a self, request: &'a LibrarySearch) -> LibraryFuture<'a, LibrarySearchResult>;

    fn tracks_in_directory<'a>(
        &'a self,
        directory: Option<&'a LibraryPath>,
    ) -> LibraryFuture<'a, Vec<IndexedTrack>>;

    fn folder_track_counts(&self) -> LibraryFuture<'_, BTreeMap<LibraryPath, u64>>;
}

pub trait LibraryMutationRepository: LibraryRepository + RecoveryJournalRepository {
    fn resolve_missing(&self, decision: MissingDecision) -> LibraryFuture<'_, bool>;

    fn reserved_path<'a>(&'a self, path: &'a LibraryPath, folder: bool) -> LibraryFuture<'a, bool>;

    fn begin_reconciliation(&self) -> LibraryFuture<'_, LibraryStatus>;

    fn commit_reconciliation(
        &self,
        expected_generation: LibraryGeneration,
        discovered: Vec<DiscoveredTrack>,
    ) -> LibraryFuture<'_, ReconciliationCommit>;

    fn fail_reconciliation<'a>(
        &'a self,
        expected_generation: LibraryGeneration,
        error_code: &'a str,
    ) -> LibraryFuture<'a, LibraryStatus>;

    fn commit_folder_rename<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        source: &'a LibraryPath,
        destination: &'a LibraryPath,
    ) -> LibraryFuture<'a, LibraryIndexMutationCommit>;

    fn commit_folder_delete<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        path: &'a LibraryPath,
    ) -> LibraryFuture<'a, LibraryIndexMutationCommit>;

    fn commit_track_move<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        track_id: TrackId,
        source: &'a LibraryPath,
        discovered: &'a DiscoveredTrack,
    ) -> LibraryFuture<'a, LibraryTrackMutationCommit>;

    fn commit_track_delete<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        track_id: TrackId,
        path: &'a LibraryPath,
    ) -> LibraryFuture<'a, LibraryIndexMutationCommit>;

    fn commit_track_metadata<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        track_id: TrackId,
        path: &'a LibraryPath,
        patch: &'a TrackMetadataPatch,
        discovered: Option<&'a DiscoveredTrack>,
        original: Option<&'a TrackOriginal>,
    ) -> LibraryFuture<'a, LibraryTrackMutationCommit>;

    fn commit_track_conversion<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        track_id: TrackId,
        source: &'a LibraryPath,
        stage: (&'a LibraryPath, Option<[u8; 32]>),
        discovered: &'a DiscoveredTrack,
        original: &'a TrackOriginal,
    ) -> LibraryFuture<'a, LibraryTrackMutationCommit>;

    fn commit_track_restore<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        track_id: TrackId,
        path: &'a LibraryPath,
        discovered: &'a DiscoveredTrack,
    ) -> LibraryFuture<'a, LibraryTrackMutationCommit>;

    fn commit_upload<'a>(
        &'a self,
        journal_id: &'a crate::recovery::RecoveryJournalId,
        staged: &'a LibraryPath,
        destination: &'a LibraryPath,
        replace_existing: bool,
        discovered: Option<&'a DiscoveredTrack>,
    ) -> LibraryFuture<'a, LibraryUploadMutationCommit>;
}

#[derive(Debug)]
pub struct LibraryDiscoveryFailure {
    pub code: &'static str,
    pub source: LibraryDependencyError,
}

impl LibraryDiscoveryFailure {
    #[must_use]
    pub fn new(code: &'static str, source: LibraryDependencyError) -> Self {
        Self { code, source }
    }
}

impl Display for LibraryDiscoveryFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "library discovery failed ({})", self.code)
    }
}

impl Error for LibraryDiscoveryFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub type LibraryDiscoveryFuture<'a> = Pin<
    Box<dyn Future<Output = Result<Vec<DiscoveredTrack>, LibraryDiscoveryFailure>> + Send + 'a>,
>;

pub trait LibraryDiscovery: std::fmt::Debug + Send + Sync {
    fn discover(&self, cancellation: CancellationToken) -> LibraryDiscoveryFuture<'_>;
}

/// Receives each committed library generation before the coordinator
/// publishes it in its status. Catalog commands resolve against the published
/// generation, so playback must already hold it or they are rejected as stale.
pub trait LibraryCatalogSink: std::fmt::Debug + Send + Sync {
    fn publish(
        &self,
        generation: LibraryGeneration,
        tracks: Vec<LibraryCatalogTrack>,
    ) -> LibraryFuture<'_, ()>;
}

impl LibraryCatalogSink for PlaybackActorHandle {
    fn publish(
        &self,
        generation: LibraryGeneration,
        tracks: Vec<LibraryCatalogTrack>,
    ) -> LibraryFuture<'_, ()> {
        Box::pin(async move {
            self.replace_library_catalog(generation, tracks)
                .await
                .map(|_| ())
                .map_err(|source| -> LibraryDependencyError { Box::new(source) })
        })
    }
}

#[derive(Debug)]
pub enum LibraryCoordinatorError {
    Dependency {
        operation: &'static str,
        source: LibraryDependencyError,
    },
    Discovery(LibraryDiscoveryFailure),
    GenerationConflict {
        expected: LibraryGeneration,
        current: LibraryGeneration,
    },
    Mutation(LibraryMutationFailure),
    InvalidMutation(LibraryMutationValidationError),
    RecoveryConflict,
    InvalidMutationOutcome,
    TrackNotFound {
        track_id: TrackId,
    },
    TrackAlreadyConverted {
        track_id: TrackId,
    },
    TrackNotConverted {
        track_id: TrackId,
    },
    InvalidCleanupBatchSize,
    InvalidCleanupRevertSize,
    InvalidCleanupScopeLabel,
    CleanupBatchNotFound,
    CleanupBatchReverted,
    InvalidCleanupMutation(CleanupMutationValidationError),
    CommandQueueFull,
    Unavailable,
}

impl Display for LibraryCoordinatorError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dependency { operation, .. } => {
                write!(formatter, "library coordinator could not {operation}")
            }
            Self::Discovery(failure) => Display::fmt(failure, formatter),
            Self::GenerationConflict { expected, current } => write!(
                formatter,
                "library generation changed during reconciliation (expected {}, current {})",
                expected.get(),
                current.get()
            ),
            Self::Mutation(failure) => Display::fmt(failure, formatter),
            Self::InvalidMutation(failure) => Display::fmt(failure, formatter),
            Self::RecoveryConflict => {
                formatter.write_str("library recovery journal changed unexpectedly")
            }
            Self::InvalidMutationOutcome => {
                formatter.write_str("library mutation returned an unexpected outcome")
            }
            Self::TrackNotFound { track_id } => {
                write!(formatter, "library track {} was not found", track_id.get())
            }
            Self::TrackAlreadyConverted { track_id } => {
                write!(
                    formatter,
                    "library track {} is already converted",
                    track_id.get()
                )
            }
            Self::TrackNotConverted { track_id } => {
                write!(
                    formatter,
                    "library track {} has no kept original",
                    track_id.get()
                )
            }
            Self::InvalidCleanupBatchSize => write!(
                formatter,
                "cleanup apply requires between 1 and {MAX_CLEANUP_APPLY_OPERATIONS} operations"
            ),
            Self::InvalidCleanupRevertSize => write!(
                formatter,
                "cleanup revert requires between 1 and {MAX_CLEANUP_REVERT_ITEMS} journal items"
            ),
            Self::InvalidCleanupScopeLabel => {
                formatter.write_str("cleanup scope label is too long")
            }
            Self::CleanupBatchNotFound => formatter.write_str("cleanup batch was not found"),
            Self::CleanupBatchReverted => formatter.write_str("cleanup batch was already reverted"),
            Self::InvalidCleanupMutation(error) => Display::fmt(error, formatter),
            Self::CommandQueueFull => formatter.write_str("library command queue is full"),
            Self::Unavailable => formatter.write_str("library coordinator is unavailable"),
        }
    }
}

impl Error for LibraryCoordinatorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Dependency { source, .. } => Some(source.as_ref()),
            Self::Discovery(failure) => Some(failure),
            Self::Mutation(failure) => Some(failure),
            Self::InvalidMutation(failure) => Some(failure),
            Self::InvalidCleanupMutation(failure) => Some(failure),
            Self::GenerationConflict { .. }
            | Self::RecoveryConflict
            | Self::InvalidMutationOutcome
            | Self::TrackNotFound { .. }
            | Self::TrackAlreadyConverted { .. }
            | Self::TrackNotConverted { .. }
            | Self::InvalidCleanupBatchSize
            | Self::InvalidCleanupRevertSize
            | Self::InvalidCleanupScopeLabel
            | Self::CleanupBatchNotFound
            | Self::CleanupBatchReverted
            | Self::CommandQueueFull
            | Self::Unavailable => None,
        }
    }
}

pub type TrackMoveBatchResults = Vec<(TrackId, Result<IndexedTrack, LibraryCoordinatorError>)>;
pub type TrackDeleteBatchResults = Vec<(TrackId, Result<(), LibraryCoordinatorError>)>;
pub type TrackRestoreBatchResults = Vec<(TrackId, Result<IndexedTrack, LibraryCoordinatorError>)>;

#[derive(Debug)]
pub struct TrackMetadataBatchItem {
    pub track_id: TrackId,
    pub track: Option<IndexedTrack>,
    pub error: Option<LibraryCoordinatorError>,
}

pub type TrackMetadataBatchResults = Vec<TrackMetadataBatchItem>;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct StagedLibraryUpload {
    pub staged: LibraryPath,
    pub requested: LibraryPath,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LibraryUploadBatchItem {
    Published {
        destination: LibraryPath,
        track: Option<Box<IndexedTrack>>,
    },
    Skipped {
        requested: LibraryPath,
    },
}

#[derive(Debug, Clone)]
pub struct LibraryCoordinatorHandle {
    commands: mpsc::Sender<LibraryCommand>,
    cancellation: CancellationToken,
    status: watch::Receiver<LibraryStatus>,
}

impl LibraryCoordinatorHandle {
    #[must_use]
    pub fn status(&self) -> LibraryStatus {
        self.status.borrow().clone()
    }

    #[must_use]
    pub fn subscribe_status(&self) -> watch::Receiver<LibraryStatus> {
        self.status.clone()
    }

    pub async fn resolve_missing(
        &self,
        decision: MissingDecision,
    ) -> Result<bool, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::ResolveMissing { decision, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn reconcile(&self) -> Result<ReconciliationSummary, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::Reconcile { reply: Some(reply) })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub fn request_reconciliation(&self) -> Result<(), LibraryCoordinatorError> {
        self.commands
            .try_send(LibraryCommand::Reconcile { reply: None })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => LibraryCoordinatorError::CommandQueueFull,
                mpsc::error::TrySendError::Closed(_) => LibraryCoordinatorError::Unavailable,
            })
    }

    pub async fn create_folder(
        &self,
        path: LibraryPath,
    ) -> Result<FolderMutationResult, LibraryCoordinatorError> {
        let applied = self
            .mutate(LibraryFileMutation::CreateFolder { path })
            .await?;
        match applied.outcome {
            LibraryFileMutationOutcome::Folder { path, has_children } => {
                Ok(FolderMutationResult { path, has_children })
            }
            _ => Err(LibraryCoordinatorError::InvalidMutationOutcome),
        }
    }

    pub async fn rename_folder(
        &self,
        source: LibraryPath,
        destination: LibraryPath,
    ) -> Result<FolderMutationResult, LibraryCoordinatorError> {
        let applied = self
            .mutate(LibraryFileMutation::RenameFolder {
                source,
                destination,
            })
            .await?;
        match applied.outcome {
            LibraryFileMutationOutcome::Folder { path, has_children } => {
                Ok(FolderMutationResult { path, has_children })
            }
            _ => Err(LibraryCoordinatorError::InvalidMutationOutcome),
        }
    }

    pub async fn delete_folder(
        &self,
        path: LibraryPath,
        recursive: bool,
    ) -> Result<FolderDeletionResult, LibraryCoordinatorError> {
        let applied = self
            .mutate(LibraryFileMutation::DeleteFolder { path, recursive })
            .await?;
        match applied.outcome {
            LibraryFileMutationOutcome::Deleted => Ok(FolderDeletionResult {
                removed_tracks: applied.affected_tracks,
            }),
            _ => Err(LibraryCoordinatorError::InvalidMutationOutcome),
        }
    }

    pub async fn move_track(
        &self,
        track_id: TrackId,
        destination: LibraryPath,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::MoveTrack {
                track_id,
                destination,
                reply,
            })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn delete_track(&self, track_id: TrackId) -> Result<(), LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::DeleteTrack { track_id, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn move_tracks(
        &self,
        requests: Vec<(TrackId, LibraryPath)>,
    ) -> Result<TrackMoveBatchResults, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::MoveTracks { requests, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn delete_tracks(
        &self,
        track_ids: Vec<TrackId>,
    ) -> Result<TrackDeleteBatchResults, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::DeleteTracks { track_ids, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn update_track_metadata(
        &self,
        track_id: TrackId,
        patch: TrackMetadataPatch,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::UpdateTrackMetadata {
                track_id,
                patch,
                reply,
            })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn update_tracks_metadata(
        &self,
        track_ids: Vec<TrackId>,
        patch: TrackMetadataPatch,
    ) -> Result<TrackMetadataBatchResults, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::UpdateTracksMetadata {
                track_ids,
                patch,
                reply,
            })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn publish_uploads(
        &self,
        uploads: Vec<StagedLibraryUpload>,
        policy: UploadConflictPolicy,
    ) -> Result<Vec<LibraryUploadBatchItem>, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::PublishUploads {
                uploads,
                policy,
                reply,
            })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    /// Publishes `staged`, an encoded streaming copy beside the track's file, in
    /// place of the track and keeps the replaced file as its original. A staged
    /// file the conversion did not consume is removed unless recovery needs it.
    pub async fn convert_track(
        &self,
        track_id: TrackId,
        expected_source: LibraryPath,
        source_digest: [u8; 32],
        staged: LibraryPath,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::ConvertTrack {
                expected_source,
                source_digest,
                track_id,
                staged,
                reply,
            })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn restore_tracks(
        &self,
        track_ids: Vec<TrackId>,
    ) -> Result<TrackRestoreBatchResults, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::RestoreTracks { track_ids, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn apply_cleanup(
        &self,
        batch_id: Option<i64>,
        scope_label: String,
        operations: Vec<CleanupApplyOperation>,
    ) -> Result<CleanupApplyResult, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::ApplyCleanup {
                batch_id,
                scope_label,
                operations,
                reply,
            })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn revert_cleanup_batch(
        &self,
        batch_id: i64,
    ) -> Result<CleanupRevertResult, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::RevertCleanupBatch { batch_id, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub async fn revert_cleanup_journal(
        &self,
        items: Vec<Map<String, Value>>,
    ) -> Result<CleanupRevertResult, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::RevertCleanupJournal { items, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    async fn mutate(
        &self,
        mutation: LibraryFileMutation,
    ) -> Result<AppliedLibraryMutation, LibraryCoordinatorError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(LibraryCommand::Mutate { mutation, reply })
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?;
        response
            .await
            .map_err(|_| LibraryCoordinatorError::Unavailable)?
    }

    pub fn shutdown(&self) {
        self.cancellation.cancel();
    }
}

#[derive(Debug)]
pub struct SpawnedLibraryCoordinator {
    pub handle: LibraryCoordinatorHandle,
    pub task: JoinHandle<Result<(), LibraryCoordinatorError>>,
}

pub async fn start_library_coordinator(
    repository: Arc<dyn CleanupMutationRepository>,
    discovery: Arc<dyn LibraryDiscovery>,
    catalog: Arc<dyn LibraryCatalogSink>,
    effects: Arc<dyn LibraryMutationEffects>,
) -> Result<SpawnedLibraryCoordinator, LibraryCoordinatorError> {
    recover_library_mutations(repository.as_ref(), effects.as_ref()).await?;
    let mut status = repository
        .status()
        .await
        .map_err(|source| dependency("load durable library status", source))?;
    if status.status == ReconciliationStatus::Reconciling {
        status = repository
            .fail_reconciliation(status.generation, "scan_interrupted")
            .await
            .map_err(|source| dependency("recover an interrupted reconciliation", source))?;
    }
    let (status_sender, status_receiver) = watch::channel(status.clone());
    let (commands, receiver) = mpsc::channel(LIBRARY_COMMAND_CAPACITY);
    let cancellation = CancellationToken::new();
    let actor = LibraryCoordinator {
        repository: repository.clone(),
        discovery,
        catalog: catalog.clone(),
        effects: effects.clone(),
        status: status_sender,
    };
    actor.recover_cleanup_mutations().await?;
    status = repository
        .status()
        .await
        .map_err(|source| dependency("reload recovered library status", source))?;
    let tracks = repository
        .playback_catalog()
        .await
        .map_err(|source| dependency("load the durable track catalog", source))?;
    catalog
        .publish(status.generation, tracks)
        .await
        .map_err(|source| dependency("publish the durable track catalog", source))?;
    actor.status.send_replace(status.clone());

    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(actor.run(receiver, task_cancellation));
    Ok(SpawnedLibraryCoordinator {
        handle: LibraryCoordinatorHandle {
            commands,
            cancellation,
            status: status_receiver,
        },
        task,
    })
}

#[derive(Debug)]
enum LibraryCommand {
    ResolveMissing {
        decision: MissingDecision,
        reply: oneshot::Sender<Result<bool, LibraryCoordinatorError>>,
    },
    Reconcile {
        reply: Option<oneshot::Sender<Result<ReconciliationSummary, LibraryCoordinatorError>>>,
    },
    Mutate {
        mutation: LibraryFileMutation,
        reply: oneshot::Sender<Result<AppliedLibraryMutation, LibraryCoordinatorError>>,
    },
    MoveTrack {
        track_id: TrackId,
        destination: LibraryPath,
        reply: oneshot::Sender<Result<IndexedTrack, LibraryCoordinatorError>>,
    },
    DeleteTrack {
        track_id: TrackId,
        reply: oneshot::Sender<Result<(), LibraryCoordinatorError>>,
    },
    MoveTracks {
        requests: Vec<(TrackId, LibraryPath)>,
        reply: oneshot::Sender<Result<TrackMoveBatchResults, LibraryCoordinatorError>>,
    },
    DeleteTracks {
        track_ids: Vec<TrackId>,
        reply: oneshot::Sender<Result<TrackDeleteBatchResults, LibraryCoordinatorError>>,
    },
    UpdateTrackMetadata {
        track_id: TrackId,
        patch: TrackMetadataPatch,
        reply: oneshot::Sender<Result<IndexedTrack, LibraryCoordinatorError>>,
    },
    UpdateTracksMetadata {
        track_ids: Vec<TrackId>,
        patch: TrackMetadataPatch,
        reply: oneshot::Sender<Result<TrackMetadataBatchResults, LibraryCoordinatorError>>,
    },
    PublishUploads {
        uploads: Vec<StagedLibraryUpload>,
        policy: UploadConflictPolicy,
        reply: oneshot::Sender<Result<Vec<LibraryUploadBatchItem>, LibraryCoordinatorError>>,
    },
    ConvertTrack {
        track_id: TrackId,
        expected_source: LibraryPath,
        source_digest: [u8; 32],
        staged: LibraryPath,
        reply: oneshot::Sender<Result<IndexedTrack, LibraryCoordinatorError>>,
    },
    RestoreTracks {
        track_ids: Vec<TrackId>,
        reply: oneshot::Sender<Result<TrackRestoreBatchResults, LibraryCoordinatorError>>,
    },
    ApplyCleanup {
        batch_id: Option<i64>,
        scope_label: String,
        operations: Vec<CleanupApplyOperation>,
        reply: oneshot::Sender<Result<CleanupApplyResult, LibraryCoordinatorError>>,
    },
    RevertCleanupBatch {
        batch_id: i64,
        reply: oneshot::Sender<Result<CleanupRevertResult, LibraryCoordinatorError>>,
    },
    RevertCleanupJournal {
        items: Vec<Map<String, Value>>,
        reply: oneshot::Sender<Result<CleanupRevertResult, LibraryCoordinatorError>>,
    },
}

#[derive(Debug)]
struct AppliedLibraryMutation {
    outcome: LibraryFileMutationOutcome,
    affected_tracks: u64,
    track: Option<IndexedTrack>,
}

#[derive(Debug)]
struct LibraryCoordinator {
    repository: Arc<dyn CleanupMutationRepository>,
    discovery: Arc<dyn LibraryDiscovery>,
    catalog: Arc<dyn LibraryCatalogSink>,
    effects: Arc<dyn LibraryMutationEffects>,
    status: watch::Sender<LibraryStatus>,
}

impl LibraryCoordinator {
    async fn run(
        self,
        mut commands: mpsc::Receiver<LibraryCommand>,
        cancellation: CancellationToken,
    ) -> Result<(), LibraryCoordinatorError> {
        loop {
            tokio::select! {
                () = cancellation.cancelled() => return Ok(()),
                command = commands.recv() => {
                    let Some(command) = command else {
                        return Ok(());
                    };
                    match command {
                        LibraryCommand::ResolveMissing { decision, reply } => {
                            let result = async {
                                let changed = self.repository.resolve_missing(decision).await
                                    .map_err(|source| dependency("resolve a missing track", source))?;
                                if changed {
                                    self.publish_current_catalog().await?;
                                }
                                Ok(changed)
                            }.await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::Reconcile { reply } => {
                            let result = self.reconcile_once(cancellation.clone()).await;
                            if let Some(reply) = reply {
                                let _ = reply.send(result);
                            }
                        }
                        LibraryCommand::Mutate { mutation, reply } => {
                            let reconcile_metadata = mutation.needs_metadata_reconciliation();
                            let result = self.apply_mutation(mutation, true).await;
                            let applied = result.is_ok();
                            let _ = reply.send(result);
                            if applied && reconcile_metadata {
                                let _ = self.reconcile_once(cancellation.clone()).await;
                            }
                        }
                        LibraryCommand::MoveTrack {
                            track_id,
                            destination,
                            reply,
                        } => {
                            let result = self.move_track_once(track_id, destination, true).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::DeleteTrack { track_id, reply } => {
                            let result = self.delete_track_once(track_id, true).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::MoveTracks { requests, reply } => {
                            let result = self.move_tracks_once(requests).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::DeleteTracks { track_ids, reply } => {
                            let result = self.delete_tracks_once(track_ids).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::UpdateTrackMetadata {
                            track_id,
                            patch,
                            reply,
                        } => {
                            let result = self
                                .update_track_metadata_once(track_id, patch, true)
                                .await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::UpdateTracksMetadata {
                            track_ids,
                            patch,
                            reply,
                        } => {
                            let result = self.update_tracks_metadata_once(track_ids, patch).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::PublishUploads {
                            uploads,
                            policy,
                            reply,
                        } => {
                            let result = self.publish_uploads_once(uploads, policy).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::ConvertTrack {
                            expected_source, source_digest, track_id,
                            staged,
                            reply,
                        } => {
                            let result = self.convert_track_once(track_id, expected_source, source_digest, staged).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::RestoreTracks { track_ids, reply } => {
                            let result = self.restore_tracks_once(track_ids).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::ApplyCleanup {
                            batch_id,
                            scope_label,
                            operations,
                            reply,
                        } => {
                            let result = self
                                .apply_cleanup_once(batch_id, scope_label, operations)
                                .await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::RevertCleanupBatch { batch_id, reply } => {
                            let result = self.revert_cleanup_batch_once(batch_id).await;
                            let _ = reply.send(result);
                        }
                        LibraryCommand::RevertCleanupJournal { items, reply } => {
                            let result = self.revert_cleanup_journal_once(items).await;
                            let _ = reply.send(result);
                        }
                    }
                }
            }
        }
    }

    async fn apply_mutation(
        &self,
        mutation: LibraryFileMutation,
        publish_catalog: bool,
    ) -> Result<AppliedLibraryMutation, LibraryCoordinatorError> {
        let operation = mutation
            .operation()
            .map_err(LibraryCoordinatorError::InvalidMutation)?;
        let draft = RecoveryJournalDraft::new(RecoveryDomain::Library, operation, mutation.plan())
            .map_err(|source| {
                dependency("validate a library mutation journal", Box::new(source))
            })?;
        let planned = self
            .repository
            .create_recovery_journal(draft)
            .await
            .map_err(|source| dependency("create a library mutation journal", source))?;
        let applying = transition_applied(
            self.repository
                .transition_recovery_journal(
                    &planned.id,
                    RecoveryState::Planned,
                    RecoveryState::Applying,
                    json!({}),
                )
                .await
                .map_err(|source| dependency("start a library mutation journal", source))?,
        )?;
        let outcome = match apply_indexed(
            self.repository.as_ref(),
            self.effects.as_ref(),
            &applying.id,
            mutation.clone(),
            false,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(failure) => {
                if !failure.requires_recovery() {
                    transition_applied(
                        self.repository
                            .transition_recovery_journal(
                                &applying.id,
                                RecoveryState::Applying,
                                RecoveryState::Failed,
                                json!({"error_code": failure.code()}),
                            )
                            .await
                            .map_err(|source| {
                                dependency("record a failed library mutation", source)
                            })?,
                    )?;
                }
                return Err(LibraryCoordinatorError::Mutation(failure));
            }
        };
        let (applied, status) = commit_applied_library_mutation(
            self.repository.as_ref(),
            &applying,
            &mutation,
            outcome,
        )
        .await?;
        if let Some(status) = status {
            if publish_catalog {
                let tracks = self
                    .repository
                    .playback_catalog()
                    .await
                    .map_err(|source| dependency("load the mutated track catalog", source))?;
                self.catalog
                    .publish(status.generation, tracks)
                    .await
                    .map_err(|source| dependency("publish the mutated track catalog", source))?;
            }
            self.status.send_replace(status);
        }
        Ok(applied)
    }

    async fn move_track_once(
        &self,
        track_id: TrackId,
        destination: LibraryPath,
        publish_catalog: bool,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let track = self
            .repository
            .track(track_id)
            .await
            .map_err(|source| dependency("load a track for moving", source))?
            .ok_or(LibraryCoordinatorError::TrackNotFound { track_id })?;
        if track.path == destination {
            return Ok(track);
        }
        let mutation = LibraryFileMutation::MoveTrack {
            track_id,
            source: track.path,
            destination,
        };
        let applied = self.apply_mutation(mutation, publish_catalog).await?;
        if !matches!(
            applied.outcome,
            LibraryFileMutationOutcome::TrackMoved {
                track_id: moved_id,
                ..
            } if moved_id == track_id
        ) {
            return Err(LibraryCoordinatorError::InvalidMutationOutcome);
        }
        applied
            .track
            .ok_or(LibraryCoordinatorError::InvalidMutationOutcome)
    }

    async fn delete_track_once(
        &self,
        track_id: TrackId,
        publish_catalog: bool,
    ) -> Result<(), LibraryCoordinatorError> {
        let track = self
            .repository
            .track(track_id)
            .await
            .map_err(|source| dependency("load a track for deletion", source))?
            .ok_or(LibraryCoordinatorError::TrackNotFound { track_id })?;
        let mutation = LibraryFileMutation::DeleteTrack {
            track_id,
            path: track.path,
        };
        let applied = self.apply_mutation(mutation, publish_catalog).await?;
        if matches!(
            applied.outcome,
            LibraryFileMutationOutcome::TrackDeleted {
                track_id: deleted_id
            } if deleted_id == track_id
        ) {
            Ok(())
        } else {
            Err(LibraryCoordinatorError::InvalidMutationOutcome)
        }
    }

    async fn move_tracks_once(
        &self,
        requests: Vec<(TrackId, LibraryPath)>,
    ) -> Result<TrackMoveBatchResults, LibraryCoordinatorError> {
        let mut results = Vec::with_capacity(requests.len());
        let mut succeeded = false;
        let mut requests = requests.into_iter();
        while let Some((track_id, destination)) = requests.next() {
            let result = self.move_track_once(track_id, destination, false).await;
            succeeded |= result.is_ok();
            let stop = result.as_ref().is_err_and(mutation_error_requires_recovery);
            results.push((track_id, result));
            if stop {
                results.extend(requests.map(|(track_id, _)| {
                    (track_id, Err(LibraryCoordinatorError::RecoveryConflict))
                }));
                break;
            }
        }
        if succeeded {
            self.publish_current_catalog().await?;
        }
        Ok(results)
    }

    async fn delete_tracks_once(
        &self,
        track_ids: Vec<TrackId>,
    ) -> Result<TrackDeleteBatchResults, LibraryCoordinatorError> {
        let mut results = Vec::with_capacity(track_ids.len());
        let mut succeeded = false;
        let mut track_ids = track_ids.into_iter();
        while let Some(track_id) = track_ids.next() {
            let result = self.delete_track_once(track_id, false).await;
            succeeded |= result.is_ok();
            let stop = result.as_ref().is_err_and(mutation_error_requires_recovery);
            results.push((track_id, result));
            if stop {
                results
                    .extend(track_ids.map(|track_id| {
                        (track_id, Err(LibraryCoordinatorError::RecoveryConflict))
                    }));
                break;
            }
        }
        if succeeded {
            self.publish_current_catalog().await?;
        }
        Ok(results)
    }

    async fn update_track_metadata_once(
        &self,
        track_id: TrackId,
        patch: TrackMetadataPatch,
        publish_catalog: bool,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let track = self
            .repository
            .track(track_id)
            .await
            .map_err(|source| dependency("load a track for metadata editing", source))?
            .ok_or(LibraryCoordinatorError::TrackNotFound { track_id })?;
        if patch.is_empty() {
            return Ok(track);
        }
        let mutation = LibraryFileMutation::UpdateTrackMetadata {
            track_id,
            path: track.path,
            patch,
        };
        let applied = self.apply_mutation(mutation, publish_catalog).await?;
        if !matches!(
            applied.outcome,
            LibraryFileMutationOutcome::TrackMetadataUpdated {
                track_id: updated_id,
                ..
            } if updated_id == track_id
        ) {
            return Err(LibraryCoordinatorError::InvalidMutationOutcome);
        }
        applied
            .track
            .ok_or(LibraryCoordinatorError::InvalidMutationOutcome)
    }

    async fn update_tracks_metadata_once(
        &self,
        track_ids: Vec<TrackId>,
        patch: TrackMetadataPatch,
    ) -> Result<TrackMetadataBatchResults, LibraryCoordinatorError> {
        let database_only = patch.database_only();
        let mut results = Vec::with_capacity(track_ids.len());
        let mut mutated = false;
        let mut track_ids = track_ids.into_iter();
        while let Some(track_id) = track_ids.next() {
            match self
                .update_track_metadata_once(track_id, patch.clone(), false)
                .await
            {
                Ok(track) => {
                    mutated |= !patch.is_empty();
                    results.push(TrackMetadataBatchItem {
                        track_id,
                        track: Some(track),
                        error: None,
                    });
                }
                Err(error) if mutation_error_requires_recovery(&error) => {
                    results.push(TrackMetadataBatchItem {
                        track_id,
                        track: None,
                        error: Some(error),
                    });
                    results.extend(track_ids.map(|track_id| TrackMetadataBatchItem {
                        track_id,
                        track: None,
                        error: Some(LibraryCoordinatorError::RecoveryConflict),
                    }));
                    break;
                }
                Err(tag_error) if !database_only.is_empty() && patch.has_tag_changes() => {
                    match self
                        .update_track_metadata_once(track_id, database_only.clone(), false)
                        .await
                    {
                        Ok(track) => {
                            mutated = true;
                            results.push(TrackMetadataBatchItem {
                                track_id,
                                track: Some(track),
                                error: Some(tag_error),
                            });
                        }
                        Err(error) => {
                            let stop = mutation_error_requires_recovery(&error);
                            results.push(TrackMetadataBatchItem {
                                track_id,
                                track: None,
                                error: Some(error),
                            });
                            if stop {
                                results.extend(track_ids.map(|track_id| TrackMetadataBatchItem {
                                    track_id,
                                    track: None,
                                    error: Some(LibraryCoordinatorError::RecoveryConflict),
                                }));
                                break;
                            }
                        }
                    }
                }
                Err(error) => results.push(TrackMetadataBatchItem {
                    track_id,
                    track: None,
                    error: Some(error),
                }),
            }
        }
        if mutated {
            self.publish_current_catalog().await?;
        }
        Ok(results)
    }

    async fn publish_uploads_once(
        &self,
        uploads: Vec<StagedLibraryUpload>,
        policy: UploadConflictPolicy,
    ) -> Result<Vec<LibraryUploadBatchItem>, LibraryCoordinatorError> {
        let mut results = Vec::with_capacity(uploads.len());
        let mut catalog_changed = false;
        let mut uploads = uploads.into_iter();
        while let Some(upload) = uploads.next() {
            let resolution = match self.effects.resolve_upload(&upload.requested, policy).await {
                Ok(resolution) => resolution,
                Err(failure) => {
                    let _ = self.effects.discard_upload(&upload.staged).await;
                    self.discard_staged_uploads(uploads).await;
                    return Err(LibraryCoordinatorError::Mutation(failure));
                }
            };
            let LibraryUploadResolution::Publish {
                destination,
                replace_existing,
            } = resolution
            else {
                if let Err(failure) = self.effects.discard_upload(&upload.staged).await {
                    self.discard_staged_uploads(uploads).await;
                    return Err(LibraryCoordinatorError::Mutation(failure));
                }
                results.push(LibraryUploadBatchItem::Skipped {
                    requested: upload.requested,
                });
                continue;
            };
            let mutation = LibraryFileMutation::PublishUpload {
                staged: upload.staged.clone(),
                destination: destination.clone(),
                replace_existing,
            };
            let applied = match self.apply_mutation(mutation, false).await {
                Ok(applied) => applied,
                Err(error) => {
                    if !mutation_error_requires_recovery(&error) {
                        let _ = self.effects.discard_upload(&upload.staged).await;
                    }
                    self.discard_staged_uploads(uploads).await;
                    if catalog_changed {
                        self.publish_current_catalog().await?;
                    }
                    return Err(error);
                }
            };
            catalog_changed |= applied.affected_tracks > 0;
            let LibraryFileMutationOutcome::UploadPublished {
                destination: published,
                ..
            } = applied.outcome
            else {
                self.discard_staged_uploads(uploads).await;
                if catalog_changed {
                    self.publish_current_catalog().await?;
                }
                return Err(LibraryCoordinatorError::InvalidMutationOutcome);
            };
            if published != destination {
                self.discard_staged_uploads(uploads).await;
                if catalog_changed {
                    self.publish_current_catalog().await?;
                }
                return Err(LibraryCoordinatorError::InvalidMutationOutcome);
            }
            results.push(LibraryUploadBatchItem::Published {
                destination: published,
                track: applied.track.map(Box::new),
            });
        }
        if catalog_changed {
            self.publish_current_catalog().await?;
        }
        Ok(results)
    }

    async fn convert_track_once(
        &self,
        track_id: TrackId,
        expected_source: LibraryPath,
        source_digest: [u8; 32],
        staged: LibraryPath,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let result = self
            .convert_staged_track(track_id, expected_source, source_digest, &staged)
            .await;
        if result
            .as_ref()
            .is_err_and(|error| !mutation_error_requires_recovery(error))
        {
            let _ = self.effects.discard_upload(&staged).await;
        }
        result
    }

    async fn convert_staged_track(
        &self,
        track_id: TrackId,
        expected_source: LibraryPath,
        source_digest: [u8; 32],
        staged: &LibraryPath,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let track = self
            .repository
            .track(track_id)
            .await
            .map_err(|source| dependency("load a track for conversion", source))?
            .ok_or(LibraryCoordinatorError::TrackNotFound { track_id })?;
        if track.path != expected_source {
            return Err(LibraryCoordinatorError::TrackNotFound { track_id });
        }
        if track.original.is_some() {
            return Err(LibraryCoordinatorError::TrackAlreadyConverted { track_id });
        }
        let destination = track
            .path
            .with_extension(CONVERTED_TRACK_EXTENSION)
            .map_err(|source| dependency("derive the converted track path", Box::new(source)))?;
        let mutation = LibraryFileMutation::ConvertTrack {
            source_digest: Some(source_digest),
            track_id,
            source: track.path,
            staged: staged.clone(),
            destination,
        };
        let applied = self.apply_mutation(mutation, true).await?;
        if !matches!(
            applied.outcome,
            LibraryFileMutationOutcome::TrackConverted {
                track_id: converted_id,
                ..
            } if converted_id == track_id
        ) {
            return Err(LibraryCoordinatorError::InvalidMutationOutcome);
        }
        applied
            .track
            .ok_or(LibraryCoordinatorError::InvalidMutationOutcome)
    }

    async fn restore_track_once(
        &self,
        track_id: TrackId,
    ) -> Result<IndexedTrack, LibraryCoordinatorError> {
        let track = self
            .repository
            .track(track_id)
            .await
            .map_err(|source| dependency("load a track for restoring", source))?
            .ok_or(LibraryCoordinatorError::TrackNotFound { track_id })?;
        let destination = track
            .original_path()
            .ok_or(LibraryCoordinatorError::TrackNotConverted { track_id })?;
        let mutation = LibraryFileMutation::RestoreTrack {
            track_id,
            path: track.path,
            destination,
        };
        let applied = self.apply_mutation(mutation, false).await?;
        if !matches!(
            applied.outcome,
            LibraryFileMutationOutcome::TrackRestored {
                track_id: restored_id,
                ..
            } if restored_id == track_id
        ) {
            return Err(LibraryCoordinatorError::InvalidMutationOutcome);
        }
        applied
            .track
            .ok_or(LibraryCoordinatorError::InvalidMutationOutcome)
    }

    async fn restore_tracks_once(
        &self,
        track_ids: Vec<TrackId>,
    ) -> Result<TrackRestoreBatchResults, LibraryCoordinatorError> {
        let mut results = Vec::with_capacity(track_ids.len());
        let mut succeeded = false;
        let mut track_ids = track_ids.into_iter();
        while let Some(track_id) = track_ids.next() {
            let result = self.restore_track_once(track_id).await;
            succeeded |= result.is_ok();
            let stop = result.as_ref().is_err_and(mutation_error_requires_recovery);
            results.push((track_id, result));
            if stop {
                results
                    .extend(track_ids.map(|track_id| {
                        (track_id, Err(LibraryCoordinatorError::RecoveryConflict))
                    }));
                break;
            }
        }
        if succeeded {
            self.publish_current_catalog().await?;
        }
        Ok(results)
    }

    async fn discard_staged_uploads(&self, uploads: impl IntoIterator<Item = StagedLibraryUpload>) {
        for upload in uploads {
            let _ = self.effects.discard_upload(&upload.staged).await;
        }
    }

    async fn publish_current_catalog(&self) -> Result<(), LibraryCoordinatorError> {
        let status = self
            .repository
            .status()
            .await
            .map_err(|source| dependency("load the mutated library status", source))?;
        let tracks = self
            .repository
            .playback_catalog()
            .await
            .map_err(|source| dependency("load the mutated track catalog", source))?;
        self.catalog
            .publish(status.generation, tracks)
            .await
            .map_err(|source| dependency("publish the mutated track catalog", source))?;
        self.status.send_replace(status);
        Ok(())
    }

    async fn reconcile_once(
        &self,
        cancellation: CancellationToken,
    ) -> Result<ReconciliationSummary, LibraryCoordinatorError> {
        let started = self
            .repository
            .begin_reconciliation()
            .await
            .map_err(|source| dependency("begin library reconciliation", source))?;
        self.status.send_replace(started.clone());
        let discovered = match self.discovery.discover(cancellation).await {
            Ok(discovered) => discovered,
            Err(failure) => {
                let failed = self
                    .repository
                    .fail_reconciliation(started.generation, failure.code)
                    .await
                    .map_err(|source| dependency("record library discovery failure", source))?;
                self.status.send_replace(failed);
                return Err(LibraryCoordinatorError::Discovery(failure));
            }
        };
        let committed = match self
            .repository
            .commit_reconciliation(started.generation, discovered)
            .await
        {
            Ok(committed) => committed,
            Err(source) => {
                let failed = self
                    .repository
                    .fail_reconciliation(started.generation, "scan_commit_failed")
                    .await
                    .map_err(|failure| dependency("record library commit failure", failure))?;
                self.status.send_replace(failed);
                return Err(dependency("commit library reconciliation", source));
            }
        };
        match committed {
            ReconciliationCommit::Applied {
                status,
                summary,
                track_ids: _,
            } => {
                let tracks =
                    self.repository.playback_catalog().await.map_err(|source| {
                        dependency("load the reconciled track catalog", source)
                    })?;
                self.catalog
                    .publish(status.generation, tracks)
                    .await
                    .map_err(|source| dependency("publish reconciled track catalog", source))?;
                self.status.send_replace(status);
                Ok(summary)
            }
            ReconciliationCommit::Conflict { current_generation } => {
                let current = self
                    .repository
                    .status()
                    .await
                    .map_err(|source| dependency("reload conflicted library status", source))?;
                self.status.send_replace(current);
                Err(LibraryCoordinatorError::GenerationConflict {
                    expected: started.generation,
                    current: current_generation,
                })
            }
        }
    }
}

fn mutation_error_requires_recovery(error: &LibraryCoordinatorError) -> bool {
    match error {
        LibraryCoordinatorError::Dependency { .. }
        | LibraryCoordinatorError::RecoveryConflict
        | LibraryCoordinatorError::InvalidMutationOutcome => true,
        LibraryCoordinatorError::Mutation(failure) => failure.requires_recovery(),
        _ => false,
    }
}

// The journal identifies the track. Its old row and original link remain
// authoritative until the same transaction commits the journal and the index.
// Resolve through that row on both normal execution and crash recovery.
async fn apply_indexed<R: LibraryMutationRepository + ?Sized>(
    repo: &R,
    effects: &dyn LibraryMutationEffects,
    id: &crate::recovery::RecoveryJournalId,
    mutation: LibraryFileMutation,
    replay: bool,
) -> Result<LibraryFileMutationOutcome, LibraryMutationFailure> {
    let conflict = |code| {
        LibraryMutationFailure::without_recovery(
            LibraryMutationFailureKind::Conflict,
            code,
            "indexed file ownership conflict".into(),
        )
    };
    let read_error = |source| {
        LibraryMutationFailure::new(
            LibraryMutationFailureKind::Io,
            "library_lookup_failed",
            source,
        )
    };
    let reserved = async |path: &LibraryPath, folder| -> Result<(), LibraryMutationFailure> {
        if repo.reserved_path(path, folder).await.map_err(read_error)? {
            return Err(conflict("library_path_reserved"));
        }
        Ok(())
    };
    let original = match &mutation {
        LibraryFileMutation::MoveTrack {
            track_id,
            source: path,
            ..
        }
        | LibraryFileMutation::DeleteTrack { track_id, path }
        | LibraryFileMutation::UpdateTrackMetadata { track_id, path, .. } => {
            if let LibraryFileMutation::MoveTrack { destination, .. } = &mutation {
                reserved(destination, false).await?;
            }
            let track = repo
                .track(*track_id)
                .await
                .map_err(read_error)?
                .filter(|t| t.path == *path)
                .ok_or_else(|| conflict("library_track_changed"))?;
            match track.original {
                Some(_) => Some(
                    track
                        .original_path()
                        .ok_or_else(|| conflict("invalid_original_path"))?,
                ),
                None => None,
            }
        }
        LibraryFileMutation::PublishUpload { destination, .. } => {
            reserved(destination, false).await?;
            if repo
                .track_by_path(destination)
                .await
                .map_err(read_error)?
                .is_some_and(|t| t.original.is_some())
            {
                return Err(conflict("converted_upload_conflict"));
            }
            None
        }
        LibraryFileMutation::DeleteFolder { path, .. } => {
            reserved(path, true).await?;
            None
        }
        LibraryFileMutation::RenameFolder {
            source,
            destination,
        } => {
            reserved(source, true).await?;
            reserved(destination, true).await?;
            None
        }
        LibraryFileMutation::ConvertTrack { destination, .. }
        | LibraryFileMutation::RestoreTrack { destination, .. } => {
            reserved(destination, false).await?;
            None
        }
        LibraryFileMutation::CreateFolder { .. } => None,
    };
    effects.apply(id, mutation, original, replay).await
}

async fn recover_library_mutations<R>(
    repository: &R,
    effects: &dyn LibraryMutationEffects,
) -> Result<(), LibraryCoordinatorError>
where
    R: LibraryMutationRepository + ?Sized,
{
    let entries = repository
        .unfinished_recovery_journals(RecoveryDomain::Library)
        .await
        .map_err(|source| dependency("load unfinished library mutations", source))?;
    for entry in entries {
        let mutation = LibraryFileMutation::from_journal(&entry)
            .map_err(LibraryCoordinatorError::InvalidMutation)?;
        let applying = match entry.state {
            RecoveryState::Planned => transition_applied(
                repository
                    .transition_recovery_journal(
                        &entry.id,
                        RecoveryState::Planned,
                        RecoveryState::Applying,
                        json!({"recovered": true}),
                    )
                    .await
                    .map_err(|source| dependency("resume a planned library mutation", source))?,
            )?,
            RecoveryState::Applying => entry,
            RecoveryState::Committed
            | RecoveryState::RollingBack
            | RecoveryState::RolledBack
            | RecoveryState::Failed => return Err(LibraryCoordinatorError::RecoveryConflict),
        };
        let outcome =
            match apply_indexed(repository, effects, &applying.id, mutation.clone(), true).await {
                Ok(outcome) => outcome,
                Err(failure) if !failure.requires_recovery() => {
                    transition_applied(
                        repository
                            .transition_recovery_journal(
                                &applying.id,
                                RecoveryState::Applying,
                                RecoveryState::Failed,
                                json!({"error_code": failure.code()}),
                            )
                            .await
                            .map_err(|source| {
                                dependency("record a failed recovered library mutation", source)
                            })?,
                    )?;
                    continue;
                }
                Err(failure) => return Err(LibraryCoordinatorError::Mutation(failure)),
            };
        commit_applied_library_mutation(repository, &applying, &mutation, outcome).await?;
    }
    Ok(())
}

async fn commit_applied_library_mutation<R>(
    repository: &R,
    journal: &RecoveryJournalEntry,
    mutation: &LibraryFileMutation,
    outcome: LibraryFileMutationOutcome,
) -> Result<(AppliedLibraryMutation, Option<LibraryStatus>), LibraryCoordinatorError>
where
    R: LibraryMutationRepository + ?Sized,
{
    match (mutation, outcome) {
        (
            LibraryFileMutation::CreateFolder { path: expected },
            LibraryFileMutationOutcome::Folder { path, has_children },
        ) if &path == expected => {
            transition_applied(
                repository
                    .transition_recovery_journal(
                        &journal.id,
                        RecoveryState::Applying,
                        RecoveryState::Committed,
                        json!({"created": true}),
                    )
                    .await
                    .map_err(|source| dependency("commit a folder creation journal", source))?,
            )?;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::Folder { path, has_children },
                    affected_tracks: 0,
                    track: None,
                },
                None,
            ))
        }
        (
            LibraryFileMutation::RenameFolder {
                source,
                destination,
            },
            LibraryFileMutationOutcome::Folder { path, has_children },
        ) if &path == destination => {
            let commit = repository
                .commit_folder_rename(&journal.id, source, destination)
                .await
                .map_err(|source| dependency("commit a folder rename", source))?;
            let affected_tracks = commit.affected_tracks;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::Folder { path, has_children },
                    affected_tracks,
                    track: None,
                },
                Some(commit.status),
            ))
        }
        (LibraryFileMutation::DeleteFolder { path, .. }, LibraryFileMutationOutcome::Deleted) => {
            let commit = repository
                .commit_folder_delete(&journal.id, path)
                .await
                .map_err(|source| dependency("commit a folder deletion", source))?;
            let affected_tracks = commit.affected_tracks;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::Deleted,
                    affected_tracks,
                    track: None,
                },
                Some(commit.status),
            ))
        }
        (
            LibraryFileMutation::MoveTrack {
                track_id,
                source,
                destination,
            },
            LibraryFileMutationOutcome::TrackMoved {
                track_id: moved_id,
                track,
            },
        ) if track_id == &moved_id && destination == &track.path => {
            let commit = repository
                .commit_track_move(&journal.id, *track_id, source, &track)
                .await
                .map_err(|source| dependency("commit a track move", source))?;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::TrackMoved {
                        track_id: moved_id,
                        track,
                    },
                    affected_tracks: 1,
                    track: Some(commit.track),
                },
                Some(commit.status),
            ))
        }
        (
            LibraryFileMutation::DeleteTrack { track_id, path },
            LibraryFileMutationOutcome::TrackDeleted {
                track_id: deleted_id,
            },
        ) if track_id == &deleted_id => {
            let commit = repository
                .commit_track_delete(&journal.id, *track_id, path)
                .await
                .map_err(|source| dependency("commit a track deletion", source))?;
            let affected_tracks = commit.affected_tracks;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::TrackDeleted {
                        track_id: deleted_id,
                    },
                    affected_tracks,
                    track: None,
                },
                Some(commit.status),
            ))
        }
        (
            LibraryFileMutation::UpdateTrackMetadata {
                track_id,
                path,
                patch,
            },
            LibraryFileMutationOutcome::TrackMetadataUpdated {
                track_id: updated_id,
                discovered,
                original,
            },
        ) if track_id == &updated_id
            && discovered.as_ref().is_none_or(|track| &track.path == path) =>
        {
            let commit = repository
                .commit_track_metadata(
                    &journal.id,
                    *track_id,
                    path,
                    patch,
                    discovered.as_ref(),
                    original.as_ref(),
                )
                .await
                .map_err(|source| dependency("commit a track metadata update", source))?;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::TrackMetadataUpdated {
                        track_id: updated_id,
                        discovered,
                        original,
                    },
                    affected_tracks: 1,
                    track: Some(commit.track),
                },
                Some(commit.status),
            ))
        }
        (
            LibraryFileMutation::PublishUpload {
                staged,
                destination,
                replace_existing,
            },
            LibraryFileMutationOutcome::UploadPublished {
                destination: published,
                discovered,
            },
        ) if destination == &published
            && discovered
                .as_ref()
                .is_none_or(|track| track.path == published) =>
        {
            let commit = repository
                .commit_upload(
                    &journal.id,
                    staged,
                    destination,
                    *replace_existing,
                    discovered.as_ref(),
                )
                .await
                .map_err(|source| dependency("commit a library upload", source))?;
            let affected_tracks = commit.affected_tracks;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::UploadPublished {
                        destination: published,
                        discovered,
                    },
                    affected_tracks,
                    track: commit.track,
                },
                Some(commit.status),
            ))
        }
        (
            LibraryFileMutation::ConvertTrack {
                source_digest,
                track_id,
                source,
                staged,
                destination,
            },
            LibraryFileMutationOutcome::TrackConverted {
                track_id: converted_id,
                track,
                original,
            },
        ) if track_id == &converted_id && destination == &track.path => {
            let commit = repository
                .commit_track_conversion(
                    &journal.id,
                    *track_id,
                    source,
                    (staged, *source_digest),
                    &track,
                    &original,
                )
                .await
                .map_err(|source| dependency("commit a track conversion", source))?;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::TrackConverted {
                        track_id: converted_id,
                        track,
                        original,
                    },
                    affected_tracks: 1,
                    track: Some(commit.track),
                },
                Some(commit.status),
            ))
        }
        (
            LibraryFileMutation::RestoreTrack {
                track_id,
                path,
                destination,
            },
            LibraryFileMutationOutcome::TrackRestored {
                track_id: restored_id,
                track,
            },
        ) if track_id == &restored_id && destination == &track.path => {
            let commit = repository
                .commit_track_restore(&journal.id, *track_id, path, &track)
                .await
                .map_err(|source| dependency("commit a track restore", source))?;
            Ok((
                AppliedLibraryMutation {
                    outcome: LibraryFileMutationOutcome::TrackRestored {
                        track_id: restored_id,
                        track,
                    },
                    affected_tracks: 1,
                    track: Some(commit.track),
                },
                Some(commit.status),
            ))
        }
        _ => Err(LibraryCoordinatorError::InvalidMutationOutcome),
    }
}

fn transition_applied(
    transition: RecoveryTransition,
) -> Result<RecoveryJournalEntry, LibraryCoordinatorError> {
    match transition {
        RecoveryTransition::Applied(entry) => Ok(entry),
        RecoveryTransition::Conflict(_) => Err(LibraryCoordinatorError::RecoveryConflict),
    }
}

fn dependency(operation: &'static str, source: LibraryDependencyError) -> LibraryCoordinatorError {
    LibraryCoordinatorError::Dependency { operation, source }
}

#[derive(Debug, Clone)]
pub struct LibraryService {
    repository: Arc<dyn LibraryRepository>,
}

impl LibraryService {
    #[must_use]
    pub fn new(repository: Arc<dyn LibraryRepository>) -> Self {
        Self { repository }
    }

    pub async fn status(&self) -> Result<LibraryStatus, LibraryDependencyError> {
        self.repository.status().await
    }

    pub async fn catalog_track_ids(&self) -> Result<Vec<TrackId>, LibraryDependencyError> {
        self.repository.catalog_track_ids().await
    }

    pub async fn missing_tracks(&self) -> Result<Vec<MissingTrack>, LibraryDependencyError> {
        self.repository.missing_tracks().await
    }

    pub async fn all_tracks(&self) -> Result<Vec<IndexedTrack>, LibraryDependencyError> {
        self.repository.all_tracks().await
    }

    pub async fn track(
        &self,
        track_id: TrackId,
    ) -> Result<Option<IndexedTrack>, LibraryDependencyError> {
        self.repository.track(track_id).await
    }

    pub async fn track_by_path(
        &self,
        path: &LibraryPath,
    ) -> Result<Option<IndexedTrack>, LibraryDependencyError> {
        self.repository.track_by_path(path).await
    }

    pub async fn tracks_by_ids(
        &self,
        track_ids: &[TrackId],
    ) -> Result<Vec<IndexedTrack>, LibraryDependencyError> {
        self.repository.tracks_by_ids(track_ids).await
    }

    pub async fn search(
        &self,
        request: &LibrarySearch,
    ) -> Result<LibrarySearchResult, LibraryDependencyError> {
        self.repository.search(request).await
    }

    pub async fn tracks_in_directory(
        &self,
        directory: Option<&LibraryPath>,
    ) -> Result<Vec<IndexedTrack>, LibraryDependencyError> {
        self.repository.tracks_in_directory(directory).await
    }

    pub async fn folder_track_counts(
        &self,
    ) -> Result<BTreeMap<LibraryPath, u64>, LibraryDependencyError> {
        self.repository.folder_track_counts().await
    }
}

#[cfg(test)]
mod tests {
    use super::{LibraryQueryError, LibrarySearch, LibrarySortKey, SortOrder};

    #[test]
    fn search_bounds_match_the_public_contract() -> Result<(), LibraryQueryError> {
        let request = LibrarySearch::new(
            "underscore_% is literal",
            500,
            0,
            LibrarySortKey::Artist,
            SortOrder::Ascending,
        )?;
        assert_eq!(request.limit, 500);
        assert_eq!(
            LibrarySearch::new("", 0, 0, LibrarySortKey::Artist, SortOrder::Ascending,),
            Err(LibraryQueryError::InvalidLimit)
        );
        Ok(())
    }
}
