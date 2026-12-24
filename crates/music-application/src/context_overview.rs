//! Analysis totals, one track's analysis and the state an analysis run plans
//! from, each read without loading every stored timeline.
//!
//! None of it reaches a model. Evidence for the models comes from
//! `LocalAnalysisService`, whose file belongs to the model certification.

use std::collections::BTreeMap;
use std::sync::Arc;

use music_domain::{IndexedTrack, TrackId};
use serde_json::{Map, Value};

use crate::assistant::{
    AssistantFuture, LOCAL_CONTEXT_ANALYZER_ID, LOCAL_CONTEXT_IMPLEMENTATION_ID,
    LocalAnalysisError, LocalAnalysisRepository, VoiceAnalyzerStatus, context_source_signature,
    parse_context_state,
};

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LibraryContextPassSummary {
    pub completed_tracks: usize,
    pub failed_tracks: usize,
    pub skipped_tracks: usize,
    pub total_tracks: usize,
    pub enabled: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LibraryContextSummary {
    pub analyzer: String,
    pub voice_analyzer: VoiceAnalyzerStatus,
    pub audio_context: LibraryContextPassSummary,
    pub voice_detection: LibraryContextPassSummary,
    pub library_tracks: usize,
    pub analyzed_tracks: usize,
    pub full_tracks: usize,
    pub partial_tracks: usize,
    pub missing_tracks: usize,
    pub failed_tracks: usize,
    pub stale_tracks: usize,
    pub last_updated_at_unix_seconds: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackContextDetail {
    pub track_id: TrackId,
    pub title: String,
    pub artist: String,
    pub status: String,
    pub analyzer_id: String,
    pub updated_at_unix_seconds: Option<i64>,
    pub summary: Option<Map<String, Value>>,
    pub timeline: Vec<Map<String, Value>>,
    pub sections: Vec<Map<String, Value>>,
    pub technical: Option<Map<String, Value>>,
    pub stages: Option<Map<String, Value>>,
    pub error: Option<String>,
}

/// What the totals and an analysis run need to know about one stored analysis.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ContextHeader {
    pub track_id: TrackId,
    pub source_signature: String,
    pub job_id: String,
    pub completeness: String,
    pub voice_status: Option<String>,
    pub updated_at_unix_seconds: i64,
}

pub trait ContextOverviewRepository: LocalAnalysisRepository {
    fn context_headers(&self) -> AssistantFuture<'_, Vec<ContextHeader>>;
}

#[derive(Debug, Clone)]
pub struct ContextOverviewService {
    repository: Arc<dyn ContextOverviewRepository>,
    voice_analyzer: VoiceAnalyzerStatus,
}

impl ContextOverviewService {
    #[must_use]
    pub fn new(
        repository: Arc<dyn ContextOverviewRepository>,
        voice_analyzer: VoiceAnalyzerStatus,
    ) -> Self {
        Self {
            repository,
            voice_analyzer,
        }
    }

    pub async fn summary(&self) -> Result<LibraryContextSummary, LocalAnalysisError> {
        let (tracks, headers, failures) = tokio::try_join!(
            self.repository.all_tracks(),
            self.repository.context_headers(),
            self.repository.analysis_failures(LOCAL_CONTEXT_ANALYZER_ID),
        )
        .map_err(LocalAnalysisError::Dependency)?;
        let headers = by_track(headers, |header| header.track_id);
        let failures = by_track(failures, |failure| failure.track_id);
        let (mut full, mut partial, mut stale, mut failed) = (0, 0, 0, 0);
        let (mut voice_complete, mut voice_failed) = (0, 0);
        let mut last_updated = None;
        for track in &tracks {
            let signature = self.signature(track)?;
            if let Some(header) = headers.get(&track.id) {
                if header.source_signature == signature {
                    if header.completeness == "full" {
                        full += 1;
                    } else {
                        partial += 1;
                    }
                    match header.voice_status.as_deref() {
                        None | Some("pending" | "not_configured") => {}
                        Some("unavailable") => voice_failed += 1,
                        Some(_) => voice_complete += 1,
                    }
                    last_updated = last_updated.max(Some(header.updated_at_unix_seconds));
                    continue;
                }
                stale += 1;
            }
            if let Some(failure) = failures
                .get(&track.id)
                .filter(|failure| failure.source_signature == signature)
            {
                failed += 1;
                last_updated = last_updated.max(Some(failure.updated_at_unix_seconds));
            }
        }
        let total = tracks.len();
        let analyzed = full + partial;
        let voice_enabled = self.voice_analyzer.is_ready();
        Ok(LibraryContextSummary {
            analyzer: LOCAL_CONTEXT_ANALYZER_ID.to_owned(),
            voice_analyzer: self.voice_analyzer.clone(),
            audio_context: LibraryContextPassSummary {
                completed_tracks: analyzed,
                failed_tracks: failed,
                skipped_tracks: 0,
                total_tracks: total,
                enabled: true,
            },
            voice_detection: LibraryContextPassSummary {
                completed_tracks: if voice_enabled { voice_complete } else { 0 },
                failed_tracks: if voice_enabled { voice_failed } else { 0 },
                skipped_tracks: if voice_enabled { 0 } else { total },
                total_tracks: total,
                enabled: voice_enabled,
            },
            library_tracks: total,
            analyzed_tracks: analyzed,
            full_tracks: full,
            partial_tracks: partial,
            missing_tracks: total - analyzed - failed,
            failed_tracks: failed,
            stale_tracks: stale,
            last_updated_at_unix_seconds: last_updated,
        })
    }

    pub async fn detail(
        &self,
        track_id: TrackId,
    ) -> Result<Option<TrackContextDetail>, LocalAnalysisError> {
        let (track, state, failures) = tokio::try_join!(
            self.repository.track(track_id),
            self.repository.context_state(track_id),
            self.repository.analysis_failures(LOCAL_CONTEXT_ANALYZER_ID),
        )
        .map_err(LocalAnalysisError::Dependency)?;
        let Some(track) = track else {
            return Ok(None);
        };
        let signature = self.signature(&track)?;
        let mut detail = TrackContextDetail {
            track_id,
            title: if track.display_title.is_empty() {
                track.metadata.title
            } else {
                track.display_title
            },
            artist: track.metadata.artist,
            status: "missing".to_owned(),
            analyzer_id: LOCAL_CONTEXT_ANALYZER_ID.to_owned(),
            updated_at_unix_seconds: None,
            summary: None,
            timeline: Vec::new(),
            sections: Vec::new(),
            technical: None,
            stages: None,
            error: None,
        };
        let current = state
            .as_ref()
            .filter(|state| state.source_signature == signature)
            .and_then(parse_context_state);
        let failure = failures
            .into_iter()
            .find(|failure| failure.track_id == track_id && failure.source_signature == signature);
        if let Some(current) = current {
            detail.status = current.completeness;
            detail.updated_at_unix_seconds = state.map(|state| state.updated_at_unix_seconds);
            detail.summary = Some(current.summary);
            detail.timeline = current.timeline;
            detail.sections = current.sections;
            detail.technical = Some(current.technical);
            detail.stages = Some(current.stages);
        } else if let Some(failure) = failure {
            "failed".clone_into(&mut detail.status);
            detail.updated_at_unix_seconds = Some(failure.updated_at_unix_seconds);
            detail.error = Some(failure.error);
        } else if let Some(state) = state {
            "stale".clone_into(&mut detail.status);
            detail.updated_at_unix_seconds = Some(state.updated_at_unix_seconds);
        }
        Ok(Some(detail))
    }

    fn signature(&self, track: &IndexedTrack) -> Result<String, LocalAnalysisError> {
        context_source_signature(
            track,
            LOCAL_CONTEXT_IMPLEMENTATION_ID,
            self.voice_analyzer.source_signature.as_deref(),
        )
        .map_err(|_| LocalAnalysisError::InvalidSourceSignature)
    }
}

fn by_track<T>(rows: Vec<T>, id: impl Fn(&T) -> TrackId) -> BTreeMap<TrackId, T> {
    rows.into_iter().map(|row| (id(&row), row)).collect()
}
