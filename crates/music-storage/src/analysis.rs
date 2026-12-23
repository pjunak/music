use music_application::assistant::{
    AnalysisFailureState, AnalysisFailureWrite, AnalysisState, AnalysisWrite, AssistantFuture,
    CATALOG_TAG_ANALYZER_ID, ContextState, ContextWrite, LOCAL_CONTEXT_ANALYZER_ID,
    LOCAL_CONTEXT_IMPLEMENTATION_ID, LocalAnalysisRepository, MAX_MODEL_EVIDENCE_ITEMS,
    MODEL_TAG_ANALYZER_ID, ModelAnalysisWrite, context_source_signature,
    model_tag_source_signature, parse_context_state,
};
use music_application::context_overview::{ContextHeader, ContextOverviewRepository};
use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, Row, Sqlite, Transaction};

use crate::library::{TRACK_COLUMNS, indexed_track_from_row};
use crate::sqlite::BEGIN_WRITE;
use crate::{SqliteStorage, StorageError};

impl ContextOverviewRepository for SqliteStorage {
    fn context_headers(&self) -> AssistantFuture<'_, Vec<ContextHeader>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT track_id, source_signature, completeness, \
                 json_extract(stages_json, '$.voice.status') AS voice_status, \
                 CAST(strftime('%s', updated_at) AS INTEGER) AS updated_at_unix_seconds \
                 FROM track_contexts WHERE analyzer_id = ?",
            )
            .bind(LOCAL_CONTEXT_ANALYZER_ID)
            .fetch_all(&self.pool)
            .await?;
            rows.iter()
                .map(|row| {
                    Ok(ContextHeader {
                        track_id: music_domain::TrackId::new(row.try_get("track_id")?)?,
                        source_signature: row.try_get("source_signature")?,
                        completeness: row.try_get("completeness")?,
                        voice_status: row.try_get("voice_status")?,
                        updated_at_unix_seconds: row.try_get("updated_at_unix_seconds")?,
                    })
                })
                .collect()
        })
    }

    fn context_state(
        &self,
        track_id: music_domain::TrackId,
    ) -> AssistantFuture<'_, Option<ContextState>> {
        Box::pin(async move {
            let row = sqlx::query(CONTEXT_OF_TRACK)
                .bind(track_id.get())
                .bind(LOCAL_CONTEXT_ANALYZER_ID)
                .fetch_optional(&self.pool)
                .await?;
            row.map(|row| context_state_from_row(track_id, &row).map_err(box_storage))
                .transpose()
        })
    }

    fn context_evidence(&self) -> AssistantFuture<'_, Vec<ContextState>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT track_id, source_signature, job_id, completeness, summary_json, \
                 '[]' AS timeline_json, sections_json, '{}' AS technical_json, stages_json, \
                 CAST(strftime('%s', updated_at) AS INTEGER) AS updated_at_unix_seconds \
                 FROM track_contexts WHERE analyzer_id = ?",
            )
            .bind(LOCAL_CONTEXT_ANALYZER_ID)
            .fetch_all(&self.pool)
            .await?;
            rows.iter()
                .map(|row| {
                    let track_id = music_domain::TrackId::new(row.try_get("track_id")?)?;
                    context_state_from_row(track_id, row).map_err(box_storage)
                })
                .collect()
        })
    }
}

impl LocalAnalysisRepository for SqliteStorage {
    fn analysis_states<'a>(
        &'a self,
        analyzer_id: &'a str,
    ) -> AssistantFuture<'a, Vec<AnalysisState>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT track_id, source_signature, job_id, \
                 CAST(strftime('%s', updated_at) AS INTEGER) AS updated_at_unix_seconds \
                 FROM track_analyses WHERE analyzer_id = ? ORDER BY track_id",
            )
            .bind(analyzer_id)
            .fetch_all(&self.pool)
            .await
            .map_err(box_storage)?;
            rows.iter()
                .map(|row| {
                    let raw_id: i64 = row.try_get("track_id").map_err(StorageError::from)?;
                    Ok(AnalysisState {
                        track_id: music_domain::TrackId::new(raw_id).map_err(|_| {
                            StorageError::InvalidAssistantRecord("analysis track id is invalid")
                        })?,
                        source_signature: row
                            .try_get("source_signature")
                            .map_err(StorageError::from)?,
                        job_id: row.try_get("job_id").map_err(StorageError::from)?,
                        updated_at_unix_seconds: row
                            .try_get::<Option<i64>, _>("updated_at_unix_seconds")
                            .map_err(StorageError::from)?
                            .ok_or(StorageError::InvalidAssistantRecord(
                                "analysis timestamp is invalid",
                            ))?,
                    })
                })
                .collect::<Result<Vec<_>, StorageError>>()
                .map_err(box_storage)
        })
    }

    fn analysis_failures<'a>(
        &'a self,
        analyzer_id: &'a str,
    ) -> AssistantFuture<'a, Vec<AnalysisFailureState>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT track_id, source_signature, job_id, error, \
                 CAST(strftime('%s', updated_at) AS INTEGER) AS updated_at_unix_seconds \
                 FROM track_analysis_failures WHERE analyzer_id = ? ORDER BY track_id",
            )
            .bind(analyzer_id)
            .fetch_all(&self.pool)
            .await
            .map_err(box_storage)?;
            rows.iter()
                .map(|row| {
                    let raw_id: i64 = row.try_get("track_id").map_err(StorageError::from)?;
                    Ok(AnalysisFailureState {
                        track_id: music_domain::TrackId::new(raw_id).map_err(|_| {
                            StorageError::InvalidAssistantRecord(
                                "analysis failure track id is invalid",
                            )
                        })?,
                        source_signature: row
                            .try_get("source_signature")
                            .map_err(StorageError::from)?,
                        job_id: row.try_get("job_id").map_err(StorageError::from)?,
                        error: row.try_get("error").map_err(StorageError::from)?,
                        updated_at_unix_seconds: row
                            .try_get::<Option<i64>, _>("updated_at_unix_seconds")
                            .map_err(StorageError::from)?
                            .ok_or(StorageError::InvalidAssistantRecord(
                                "analysis failure timestamp is invalid",
                            ))?,
                    })
                })
                .collect::<Result<Vec<_>, StorageError>>()
                .map_err(box_storage)
        })
    }

    fn store_catalog_analysis<'a>(
        &'a self,
        analyzer_id: &'a str,
        job_id: &'a str,
        profiles: &'a [AnalysisWrite],
    ) -> AssistantFuture<'a, usize> {
        Box::pin(async move {
            if analyzer_id != CATALOG_TAG_ANALYZER_ID {
                return Err(box_storage(StorageError::InvalidAssistantRecord(
                    "metadata analyzer id is invalid",
                )));
            }
            let _admission = self.write_gate.lock().await;
            let mut transaction = self
                .pool
                .begin_with(BEGIN_WRITE)
                .await
                .map_err(box_storage)?;
            if analyzer_id == CATALOG_TAG_ANALYZER_ID {
                let enabled = sqlx::query_scalar::<_, bool>(
                    "SELECT enabled FROM cleanup_source_policies WHERE source_id = 'lastfm'",
                )
                .fetch_optional(&mut *transaction)
                .await
                .map_err(box_storage)?
                .unwrap_or(false);
                if !enabled {
                    transaction.commit().await.map_err(box_storage)?;
                    return Ok(0);
                }
            }
            let mut stored = 0_usize;
            for profile in profiles {
                if analyzer_id == CATALOG_TAG_ANALYZER_ID
                    && profile
                        .metrics
                        .get("evidence_revision")
                        .and_then(serde_json::Value::as_i64)
                        != Some(
                            crate::catalog_evidence::revision(&mut transaction)
                                .await
                                .map_err(box_storage)?,
                        )
                {
                    continue;
                }
                if !valid_profile(profile) {
                    return Err(box_storage(StorageError::InvalidAssistantRecord(
                        "metadata analysis profile is invalid",
                    )));
                }
                let query =
                    format!("SELECT {TRACK_COLUMNS} FROM available_tracks AS tracks WHERE id = ?");
                let row = sqlx::query(AssertSqlSafe(query))
                    .bind(profile.track_id.get())
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(box_storage)?;
                let Some(row) = row else {
                    continue;
                };
                let track = indexed_track_from_row(&row).map_err(box_storage)?;
                let current_signature = {
                    music_application::assistant::catalog_tag_source_signature(
                        &track,
                        crate::catalog_evidence::revision(&mut transaction)
                            .await
                            .map_err(box_storage)?,
                    )
                }
                .map_err(|_| {
                    box_storage(StorageError::InvalidAssistantRecord(
                        "track metadata fingerprint is invalid",
                    ))
                })?;
                if current_signature != profile.source_signature {
                    continue;
                }
                let moods = serde_json::to_string(&profile.moods)
                    .map_err(StorageError::AssistantSerialization)
                    .map_err(box_storage)?;
                let evidence = serde_json::to_string(&profile.evidence)
                    .map_err(StorageError::AssistantSerialization)
                    .map_err(box_storage)?;
                let metrics = serde_json::to_string(&profile.metrics)
                    .map_err(StorageError::AssistantSerialization)
                    .map_err(box_storage)?;
                sqlx::query(
                    "INSERT INTO track_analyses \
                     (track_id, analyzer_id, source_signature, job_id, moods_json, evidence_json, metrics_json, decisions_json, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP) \
                     ON CONFLICT(track_id, analyzer_id) DO UPDATE SET \
                       source_signature = excluded.source_signature, job_id = excluded.job_id, \
                       moods_json = excluded.moods_json, \
                       evidence_json = excluded.evidence_json, metrics_json = excluded.metrics_json, \
                       decisions_json = excluded.decisions_json, \
                       updated_at = CURRENT_TIMESTAMP",
                )
                .bind(profile.track_id.get())
                .bind(analyzer_id)
                .bind(&profile.source_signature)
                .bind(job_id)
                .bind(moods)
                .bind(evidence)
                .bind(metrics)
                .bind(serde_json::to_string(&profile.decisions).map_err(StorageError::AssistantSerialization).map_err(box_storage)?)
                .execute(&mut *transaction)
                .await
                .map_err(box_storage)?;
                stored = stored.saturating_add(1);
            }
            transaction.commit().await.map_err(box_storage)?;
            Ok(stored)
        })
    }

    fn store_model_analysis<'a>(
        &'a self,
        analyzer_id: &'a str,
        job_id: &'a str,
        role_fingerprint: &'a str,
        vocabulary_fingerprint: &'a str,
        voice_signature: Option<&'a str>,
        profiles: &'a [ModelAnalysisWrite],
    ) -> AssistantFuture<'a, usize> {
        Box::pin(async move {
            if analyzer_id != MODEL_TAG_ANALYZER_ID
                || !valid_hex_digest(role_fingerprint)
                || !valid_hex_digest(vocabulary_fingerprint)
            {
                return Err(box_storage(StorageError::InvalidAssistantRecord(
                    "model analysis contract is invalid",
                )));
            }
            let _admission = self.write_gate.lock().await;
            let mut transaction = self
                .pool
                .begin_with(BEGIN_WRITE)
                .await
                .map_err(box_storage)?;
            let mut stored = 0_usize;
            for document in profiles {
                let profile = &document.profile;
                if !valid_model_profile(profile) {
                    return Err(box_storage(StorageError::InvalidAssistantRecord(
                        "model analysis profile is invalid",
                    )));
                }
                let Some(track) = load_track(&mut transaction, profile.track_id).await? else {
                    continue;
                };
                let current_context =
                    current_model_context(&mut transaction, &track, voice_signature).await?;
                let catalog =
                    crate::catalog_evidence::current_song_catalog(&mut transaction, &track)
                        .await
                        .map_err(box_storage)?;
                let current_signature = model_tag_source_signature(
                    &track,
                    role_fingerprint,
                    vocabulary_fingerprint,
                    current_context.as_ref(),
                    catalog.as_ref(),
                )
                .map_err(|_| {
                    box_storage(StorageError::InvalidAssistantRecord(
                        "model tag fingerprint is invalid",
                    ))
                })?;
                if current_signature != profile.source_signature {
                    continue;
                }
                let moods = serde_json::to_string(&profile.moods)
                    .map_err(StorageError::AssistantSerialization)
                    .map_err(box_storage)?;
                let evidence = serde_json::to_string(&profile.evidence)
                    .map_err(StorageError::AssistantSerialization)
                    .map_err(box_storage)?;
                let metrics = serde_json::to_string(&profile.metrics)
                    .map_err(StorageError::AssistantSerialization)
                    .map_err(box_storage)?;
                sqlx::query(
                    "INSERT INTO track_analyses \
                     (track_id, analyzer_id, source_signature, job_id, moods_json, evidence_json, metrics_json, decisions_json, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP) \
                     ON CONFLICT(track_id, analyzer_id) DO UPDATE SET \
                       source_signature = excluded.source_signature, job_id = excluded.job_id, \
                       moods_json = excluded.moods_json, \
                       evidence_json = excluded.evidence_json, metrics_json = excluded.metrics_json, \
                       decisions_json = excluded.decisions_json, updated_at = CURRENT_TIMESTAMP",
                )
                .bind(profile.track_id.get())
                .bind(analyzer_id)
                .bind(&profile.source_signature)
                .bind(job_id)
                .bind(moods)
                .bind(evidence)
                .bind(metrics)
                .bind(serde_json::to_string(&profile.decisions).map_err(StorageError::AssistantSerialization).map_err(box_storage)?)
                .execute(&mut *transaction)
                .await
                .map_err(box_storage)?;
                stored = stored.saturating_add(1);
            }
            transaction.commit().await.map_err(box_storage)?;
            Ok(stored)
        })
    }

    fn context_states<'a>(
        &'a self,
        analyzer_id: &'a str,
    ) -> AssistantFuture<'a, Vec<ContextState>> {
        Box::pin(async move {
            if analyzer_id != LOCAL_CONTEXT_ANALYZER_ID {
                return Err(box_storage(StorageError::InvalidAssistantRecord(
                    "context analyzer id is invalid",
                )));
            }
            let rows = sqlx::query(
                "SELECT track_id, source_signature, job_id, completeness, \
                 summary_json, timeline_json, sections_json, technical_json, stages_json, \
                 CAST(strftime('%s', updated_at) AS INTEGER) AS updated_at_unix_seconds \
                 FROM track_contexts WHERE analyzer_id = ? ORDER BY track_id",
            )
            .bind(analyzer_id)
            .fetch_all(&self.pool)
            .await
            .map_err(box_storage)?;
            rows.iter()
                .map(|row| {
                    let raw_id: i64 = row.try_get("track_id").map_err(StorageError::from)?;
                    Ok(ContextState {
                        track_id: music_domain::TrackId::new(raw_id).map_err(|_| {
                            StorageError::InvalidAssistantRecord("context track id is invalid")
                        })?,
                        source_signature: row
                            .try_get("source_signature")
                            .map_err(StorageError::from)?,
                        job_id: row.try_get("job_id").map_err(StorageError::from)?,
                        completeness: row.try_get("completeness").map_err(StorageError::from)?,
                        summary_json: row.try_get("summary_json").map_err(StorageError::from)?,
                        timeline_json: row.try_get("timeline_json").map_err(StorageError::from)?,
                        sections_json: row.try_get("sections_json").map_err(StorageError::from)?,
                        technical_json: row
                            .try_get("technical_json")
                            .map_err(StorageError::from)?,
                        stages_json: row.try_get("stages_json").map_err(StorageError::from)?,
                        updated_at_unix_seconds: row
                            .try_get::<Option<i64>, _>("updated_at_unix_seconds")
                            .map_err(StorageError::from)?
                            .ok_or(StorageError::InvalidAssistantRecord(
                                "context timestamp is invalid",
                            ))?,
                    })
                })
                .collect::<Result<Vec<_>, StorageError>>()
                .map_err(box_storage)
        })
    }

    fn store_context<'a>(
        &'a self,
        analyzer_id: &'a str,
        implementation_id: &'a str,
        voice_signature: Option<&'a str>,
        job_id: &'a str,
        document: &'a ContextWrite,
    ) -> AssistantFuture<'a, bool> {
        Box::pin(async move {
            if analyzer_id != LOCAL_CONTEXT_ANALYZER_ID
                || implementation_id != LOCAL_CONTEXT_IMPLEMENTATION_ID
                || !valid_context(document)
            {
                return Err(box_storage(StorageError::InvalidAssistantRecord(
                    "track context document is invalid",
                )));
            }
            let _admission = self.write_gate.lock().await;
            let mut transaction = self
                .pool
                .begin_with(BEGIN_WRITE)
                .await
                .map_err(box_storage)?;
            let Some(track) = load_track(&mut transaction, document.track_id).await? else {
                transaction.commit().await.map_err(box_storage)?;
                return Ok(false);
            };
            let current_signature =
                context_source_signature(&track, implementation_id, voice_signature).map_err(
                    |_| {
                        box_storage(StorageError::InvalidAssistantRecord(
                            "track context fingerprint is invalid",
                        ))
                    },
                )?;
            if current_signature != document.source_signature {
                transaction.commit().await.map_err(box_storage)?;
                return Ok(false);
            }
            let summary = context_json(&document.summary)?;
            let timeline = context_json(&document.timeline)?;
            let sections = context_json(&document.sections)?;
            let technical = context_json(&document.technical)?;
            let stages = context_json(&document.stages)?;
            sqlx::query(
                "INSERT INTO track_contexts \
                 (track_id, analyzer_id, source_signature, job_id, completeness, \
                  summary_json, timeline_json, sections_json, technical_json, stages_json, \
                  updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP) \
                 ON CONFLICT(track_id, analyzer_id) DO UPDATE SET \
                   source_signature = excluded.source_signature, job_id = excluded.job_id, \
                   completeness = excluded.completeness, \
                   summary_json = excluded.summary_json, timeline_json = excluded.timeline_json, \
                   sections_json = excluded.sections_json, technical_json = excluded.technical_json, \
                   stages_json = excluded.stages_json, updated_at = CURRENT_TIMESTAMP",
            )
            .bind(document.track_id.get())
            .bind(analyzer_id)
            .bind(&document.source_signature)
            .bind(job_id)
            .bind(&document.completeness)
            .bind(summary)
            .bind(timeline)
            .bind(sections)
            .bind(technical)
            .bind(stages)
            .execute(&mut *transaction)
            .await
            .map_err(box_storage)?;
            sqlx::query(
                "DELETE FROM track_analysis_failures WHERE track_id = ? AND analyzer_id = ?",
            )
            .bind(document.track_id.get())
            .bind(analyzer_id)
            .execute(&mut *transaction)
            .await
            .map_err(box_storage)?;
            transaction.commit().await.map_err(box_storage)?;
            Ok(true)
        })
    }

    fn store_context_failure<'a>(
        &'a self,
        analyzer_id: &'a str,
        implementation_id: &'a str,
        voice_signature: Option<&'a str>,
        job_id: &'a str,
        failure: &'a AnalysisFailureWrite,
    ) -> AssistantFuture<'a, bool> {
        Box::pin(async move {
            if analyzer_id != LOCAL_CONTEXT_ANALYZER_ID
                || implementation_id != LOCAL_CONTEXT_IMPLEMENTATION_ID
                || failure.source_signature.len() != 64
                || failure.error.is_empty()
            {
                return Err(box_storage(StorageError::InvalidAssistantRecord(
                    "track context failure is invalid",
                )));
            }
            let _admission = self.write_gate.lock().await;
            let mut transaction = self
                .pool
                .begin_with(BEGIN_WRITE)
                .await
                .map_err(box_storage)?;
            let Some(track) = load_track(&mut transaction, failure.track_id).await? else {
                transaction.commit().await.map_err(box_storage)?;
                return Ok(false);
            };
            let current_signature =
                context_source_signature(&track, implementation_id, voice_signature).map_err(
                    |_| {
                        box_storage(StorageError::InvalidAssistantRecord(
                            "track context fingerprint is invalid",
                        ))
                    },
                )?;
            if current_signature != failure.source_signature {
                transaction.commit().await.map_err(box_storage)?;
                return Ok(false);
            }
            sqlx::query(
                "INSERT INTO track_analysis_failures \
                 (track_id, analyzer_id, source_signature, job_id, error, updated_at) \
                 VALUES (?, ?, ?, ?, ?, CURRENT_TIMESTAMP) \
                 ON CONFLICT(track_id, analyzer_id) DO UPDATE SET \
                   source_signature = excluded.source_signature, job_id = excluded.job_id, \
                   error = excluded.error, updated_at = CURRENT_TIMESTAMP",
            )
            .bind(failure.track_id.get())
            .bind(analyzer_id)
            .bind(&failure.source_signature)
            .bind(job_id)
            .bind(truncate_utf8(&failure.error, 2_000))
            .execute(&mut *transaction)
            .await
            .map_err(box_storage)?;
            transaction.commit().await.map_err(box_storage)?;
            Ok(true)
        })
    }
}

fn valid_profile(profile: &AnalysisWrite) -> bool {
    valid_hex_digest(&profile.source_signature)
        && !profile.evidence.is_empty()
        && profile.moods.len() == profile.decisions.len()
        && profile
            .decisions
            .iter()
            .zip(&profile.moods)
            .all(|(decision, tag)| &decision.tag == tag && !decision.evidence.is_empty())
}

fn valid_model_profile(profile: &AnalysisWrite) -> bool {
    valid_profile(profile)
        && profile.evidence.len() <= MAX_MODEL_EVIDENCE_ITEMS
        && music_application::assistant::valid_tag_decisions(
            &profile.decisions,
            &profile.moods,
            profile
                .metrics
                .get("input_snapshot")
                .unwrap_or(&serde_json::Value::Null),
        )
        && profile
            .metrics
            .get("contract")
            .and_then(serde_json::Value::as_str)
            == Some(music_application::assistant::MODEL_TAGGER_OUTPUT_CONTRACT)
}

fn valid_hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

const CONTEXT_OF_TRACK: &str = "SELECT source_signature, job_id, completeness, summary_json, \
     timeline_json, sections_json, technical_json, stages_json, \
     CAST(strftime('%s', updated_at) AS INTEGER) AS updated_at_unix_seconds \
     FROM track_contexts WHERE track_id = ? AND analyzer_id = ?";

pub(crate) async fn current_model_context(
    transaction: &mut Transaction<'_, Sqlite>,
    track: &music_domain::IndexedTrack,
    voice_signature: Option<&str>,
) -> Result<
    Option<music_application::assistant::CurrentTrackContext>,
    music_application::assistant::AssistantDependencyError,
> {
    let expected =
        context_source_signature(track, LOCAL_CONTEXT_IMPLEMENTATION_ID, voice_signature).map_err(
            |_| {
                box_storage(StorageError::InvalidAssistantRecord(
                    "track context fingerprint is invalid",
                ))
            },
        )?;
    let row = sqlx::query(CONTEXT_OF_TRACK)
        .bind(track.id.get())
        .bind(LOCAL_CONTEXT_ANALYZER_ID)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(box_storage)?;
    Ok(row
        .as_ref()
        .filter(|row| {
            row.try_get::<String, _>("source_signature")
                .is_ok_and(|signature| signature == expected)
        })
        .and_then(|row| context_state_from_row(track.id, row).ok())
        .and_then(|state| parse_context_state(&state)))
}

fn context_state_from_row(
    track_id: music_domain::TrackId,
    row: &SqliteRow,
) -> Result<ContextState, StorageError> {
    Ok(ContextState {
        track_id,
        source_signature: row.try_get("source_signature")?,
        job_id: row.try_get("job_id")?,
        completeness: row.try_get("completeness")?,
        summary_json: row.try_get("summary_json")?,
        timeline_json: row.try_get("timeline_json")?,
        sections_json: row.try_get("sections_json")?,
        technical_json: row.try_get("technical_json")?,
        stages_json: row.try_get("stages_json")?,
        updated_at_unix_seconds: row
            .try_get::<Option<i64>, _>("updated_at_unix_seconds")?
            .ok_or(StorageError::InvalidAssistantRecord(
                "context timestamp is invalid",
            ))?,
    })
}

fn valid_context(document: &ContextWrite) -> bool {
    document.source_signature.len() == 64
        && matches!(document.completeness.as_str(), "full" | "partial")
        && document
            .summary
            .get("schema_version")
            .and_then(serde_json::Value::as_str)
            == Some(LOCAL_CONTEXT_ANALYZER_ID)
        && document.timeline.len() <= 43_200
        && document.sections.len() <= 10
        && document
            .timeline
            .iter()
            .flat_map(serde_json::Map::values)
            .all(serde_json::Value::is_number)
}

fn context_json(
    value: &impl serde::Serialize,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let encoded = serde_json::to_string(value)
        .map_err(StorageError::AssistantSerialization)
        .map_err(box_storage)?;
    if encoded.len() > 16 * 1_024 * 1_024 {
        return Err(box_storage(StorageError::InvalidAssistantRecord(
            "track context document is too large",
        )));
    }
    Ok(encoded)
}

async fn load_track(
    transaction: &mut Transaction<'_, Sqlite>,
    track_id: music_domain::TrackId,
) -> Result<Option<music_domain::IndexedTrack>, Box<dyn std::error::Error + Send + Sync>> {
    let query = format!("SELECT {TRACK_COLUMNS} FROM available_tracks AS tracks WHERE id = ?");
    let row = sqlx::query(AssertSqlSafe(query))
        .bind(track_id.get())
        .fetch_optional(&mut **transaction)
        .await
        .map_err(box_storage)?;
    row.as_ref()
        .map(indexed_track_from_row)
        .transpose()
        .map_err(box_storage)
}

fn truncate_utf8(value: &str, maximum_bytes: usize) -> &str {
    if value.len() <= maximum_bytes {
        return value;
    }
    let mut boundary = maximum_bytes;
    while boundary > 0 && !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &value[..boundary]
}

fn box_storage(error: impl Into<StorageError>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(error.into())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use music_application::assistant::{
        AnalysisFailureWrite, AnalysisWrite, CATALOG_TAG_ANALYZER_ID, ContextWrite,
        LOCAL_CONTEXT_ANALYZER_ID, LOCAL_CONTEXT_IMPLEMENTATION_ID, LocalAnalysisRepository,
        MODEL_TAG_ANALYZER_ID, ModelAnalysisWrite, context_source_signature,
        model_tag_source_signature, parse_context_state,
    };
    use music_application::cleanup_enrichment::CleanupEnrichmentRepository;
    use music_application::cleanup_sources::CleanupSourceRepository;
    use music_application::library::LibraryRepository;
    use tempfile::TempDir;

    use crate::{SqliteStorage, SqliteStorageOptions};

    fn fixture_decisions(tags: &[&str]) -> Vec<music_application::assistant::TagDecision> {
        tags.iter()
            .map(|tag| music_application::assistant::TagDecision {
                tag: (*tag).to_owned(),
                support: music_application::assistant::TagSupport::Tentative,
                evidence: vec!["Synthetic evidence".to_owned()],
                evidence_ids: vec!["metadata.genre".to_owned()],
                contradiction_ids: Vec::new(),
            })
            .collect()
    }

    async fn storage() -> Result<(TempDir, SqliteStorage), Box<dyn Error + Send + Sync>> {
        let directory = tempfile::tempdir()?;
        let storage =
            SqliteStorage::open(SqliteStorageOptions::new(directory.path().join("music.db")))
                .await?;
        sqlx::query("INSERT INTO tracks (path, title, artist, album_artist, album, track_no, disc_no, year, genre, length_s, bpm, display_title, origin, size_bytes, mtime, added_at) VALUES ('battle.flac', 'Battle', 'Composer', '', '', NULL, NULL, NULL, 'Cinematic', 60.0, 160, '', '', 10, 20, CURRENT_TIMESTAMP)")
            .execute(&storage.pool)
            .await?;
        Ok((directory, storage))
    }

    fn write(
        track: &music_domain::IndexedTrack,
        revision: i64,
    ) -> Result<AnalysisWrite, Box<dyn Error + Send + Sync>> {
        Ok(AnalysisWrite {
            track_id: track.id,
            source_signature: music_application::assistant::catalog_tag_source_signature(
                track, revision,
            )?,
            decisions: fixture_decisions(&["combat"]),
            moods: vec!["combat".to_owned()],
            evidence: vec!["Mood metadata: combat".to_owned()],
            metrics: serde_json::json!({"evidence_revision":revision})
                .as_object()
                .cloned()
                .ok_or("metrics")?,
        })
    }

    #[tokio::test]
    async fn catalog_analysis_rechecks_source_identity_inside_the_write_transaction()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let (_directory, storage) = storage().await?;
        CleanupSourceRepository::set_cleanup_source_enabled(&storage, "lastfm", true).await?;
        let original = LibraryRepository::all_tracks(&storage).await?.remove(0);
        let stale = write(&original, storage.catalog_evidence_revision().await?)?;
        sqlx::query("UPDATE tracks SET title = 'Changed' WHERE id = ?")
            .bind(original.id.get())
            .execute(&storage.pool)
            .await?;
        assert_eq!(
            LocalAnalysisRepository::store_catalog_analysis(
                &storage,
                CATALOG_TAG_ANALYZER_ID,
                "job-a",
                &[stale],
            )
            .await?,
            0
        );
        let current = LibraryRepository::all_tracks(&storage).await?.remove(0);
        assert_eq!(
            LocalAnalysisRepository::store_catalog_analysis(
                &storage,
                CATALOG_TAG_ANALYZER_ID,
                "job-b",
                &[write(&current, storage.catalog_evidence_revision().await?)?],
            )
            .await?,
            1
        );
        let states =
            LocalAnalysisRepository::analysis_states(&storage, CATALOG_TAG_ANALYZER_ID).await?;
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].job_id, "job-b");
        Ok(())
    }

    #[tokio::test]
    async fn catalog_tags_can_only_land_while_lastfm_is_enabled()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let (_directory, storage) = storage().await?;
        let track = LibraryRepository::all_tracks(&storage).await?.remove(0);
        let mut profile = write(&track, storage.catalog_evidence_revision().await?)?;
        assert_eq!(
            LocalAnalysisRepository::store_catalog_analysis(
                &storage,
                CATALOG_TAG_ANALYZER_ID,
                "catalog-job-disabled",
                std::slice::from_ref(&profile),
            )
            .await?,
            0
        );

        CleanupSourceRepository::set_cleanup_source_enabled(&storage, "lastfm", true).await?;
        use music_application::cleanup_enrichment::CleanupEnrichmentRepository;
        profile.metrics.insert(
            "evidence_revision".to_owned(),
            serde_json::json!(storage.catalog_evidence_revision().await?),
        );
        profile.source_signature = music_application::assistant::catalog_tag_source_signature(
            &track,
            storage.catalog_evidence_revision().await?,
        )?;
        assert_eq!(
            LocalAnalysisRepository::store_catalog_analysis(
                &storage,
                CATALOG_TAG_ANALYZER_ID,
                "catalog-job-enabled",
                std::slice::from_ref(&profile),
            )
            .await?,
            1
        );
        assert_eq!(
            LocalAnalysisRepository::analysis_states(&storage, CATALOG_TAG_ANALYZER_ID)
                .await?
                .len(),
            1
        );

        CleanupSourceRepository::set_cleanup_source_enabled(&storage, "lastfm", false).await?;
        assert!(
            LocalAnalysisRepository::analysis_states(&storage, CATALOG_TAG_ANALYZER_ID)
                .await?
                .is_empty()
        );
        CleanupSourceRepository::set_cleanup_source_enabled(&storage, "lastfm", true).await?;
        assert_eq!(
            LocalAnalysisRepository::store_catalog_analysis(
                &storage,
                CATALOG_TAG_ANALYZER_ID,
                "stale-worker",
                &[profile]
            )
            .await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn vocabulary_edit_expires_catalog_reviews_and_keeps_authored_tags()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        use music_application::assistant::{
            AnalysisReviewDecision, AnalysisReviewFailureCode, AnalysisReviewTarget,
            AssistantRepository, TagVocabularyRecord, catalog_tag_source_signature,
            default_vocabulary,
        };
        use music_application::cleanup_enrichment::CleanupEnrichmentRepository;
        let (_directory, storage) = storage().await?;
        let track = LibraryRepository::all_tracks(&storage).await?.remove(0);
        let vocabulary = storage
            .initialize_vocabulary(&TagVocabularyRecord {
                revision: 1,
                seed_version: 1,
                document: default_vocabulary()?,
            })
            .await?;
        storage
            .patch_tags(&[track.id], &["authored".to_owned()], &[])
            .await?;
        storage.set_cleanup_source_enabled("lastfm", true).await?;
        let revision = storage.catalog_evidence_revision().await?;
        let mut old = write(&track, storage.catalog_evidence_revision().await?)?;
        old.source_signature = catalog_tag_source_signature(&track, revision)?;
        old.metrics
            .insert("evidence_revision".to_owned(), serde_json::json!(revision));
        assert_eq!(
            storage
                .store_catalog_analysis(
                    CATALOG_TAG_ANALYZER_ID,
                    "first",
                    std::slice::from_ref(&old)
                )
                .await?,
            1
        );
        let review = AnalysisReviewTarget {
            track_id: track.id,
            tag: "combat".to_owned(),
            analyzer_id: CATALOG_TAG_ANALYZER_ID.to_owned(),
            source_signature: old.source_signature.clone(),
        };
        let mut document = vocabulary.document;
        document.groups[0].tags[0]
            .description
            .push_str(" Updated meaning.");
        storage
            .replace_vocabulary(vocabulary.revision, &document)
            .await?
            .ok_or("vocabulary not updated")?;
        assert_eq!(
            storage
                .store_catalog_analysis(
                    CATALOG_TAG_ANALYZER_ID,
                    "stale",
                    std::slice::from_ref(&old)
                )
                .await?,
            0
        );
        let revision = storage.catalog_evidence_revision().await?;
        let mut fresh = old;
        fresh.source_signature = catalog_tag_source_signature(&track, revision)?;
        fresh
            .metrics
            .insert("evidence_revision".to_owned(), serde_json::json!(revision));
        assert_eq!(
            storage
                .store_catalog_analysis(CATALOG_TAG_ANALYZER_ID, "fresh", &[fresh])
                .await?,
            1
        );
        let outcome = storage
            .review_analysis(&[review], AnalysisReviewDecision::Accepted, None)
            .await?;
        assert!(outcome.applied.is_empty());
        assert_eq!(outcome.failures[0].code, AnalysisReviewFailureCode::Stale);
        let tracks = AssistantRepository::tracks(&storage).await?;
        assert_eq!(tracks[0].manual_tags, vec!["authored"]);
        Ok(())
    }

    #[tokio::test]
    async fn context_success_rechecks_identity_and_replaces_failure_atomically()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let (_directory, storage) = storage().await?;
        let track = LibraryRepository::all_tracks(&storage).await?.remove(0);
        let signature = context_source_signature(&track, LOCAL_CONTEXT_IMPLEMENTATION_ID, None)?;
        let failure = AnalysisFailureWrite {
            track_id: track.id,
            source_signature: signature.clone(),
            error: "AudioContextError: decoder failed".to_owned(),
        };
        assert!(
            LocalAnalysisRepository::store_context_failure(
                &storage,
                LOCAL_CONTEXT_ANALYZER_ID,
                LOCAL_CONTEXT_IMPLEMENTATION_ID,
                None,
                "context-job",
                &failure,
            )
            .await?
        );
        let document = ContextWrite {
            track_id: track.id,
            source_signature: signature,
            completeness: "full".to_owned(),
            summary: serde_json::Map::from_iter([
                (
                    "schema_version".to_owned(),
                    serde_json::json!(LOCAL_CONTEXT_ANALYZER_ID),
                ),
                (
                    "voice".to_owned(),
                    serde_json::json!({"status": "not_classified"}),
                ),
            ]),
            timeline: vec![serde_json::Map::from_iter([
                ("start_s".to_owned(), serde_json::json!(0.0)),
                ("duration_s".to_owned(), serde_json::json!(1.0)),
            ])],
            sections: vec![serde_json::Map::from_iter([(
                "id".to_owned(),
                serde_json::json!("s1"),
            )])],
            technical: serde_json::Map::from_iter([(
                "probe_status".to_owned(),
                serde_json::json!("complete"),
            )]),
            stages: serde_json::Map::from_iter([(
                "voice".to_owned(),
                serde_json::json!({"status": "not_configured"}),
            )]),
        };
        assert!(
            LocalAnalysisRepository::store_context(
                &storage,
                LOCAL_CONTEXT_ANALYZER_ID,
                LOCAL_CONTEXT_IMPLEMENTATION_ID,
                None,
                "context-job",
                &document,
            )
            .await?
        );
        assert!(
            LocalAnalysisRepository::analysis_failures(&storage, LOCAL_CONTEXT_ANALYZER_ID)
                .await?
                .is_empty()
        );
        let states =
            LocalAnalysisRepository::context_states(&storage, LOCAL_CONTEXT_ANALYZER_ID).await?;
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].completeness, "full");
        sqlx::query("UPDATE tracks SET mtime = 21 WHERE id = ?")
            .bind(track.id.get())
            .execute(&storage.pool)
            .await?;
        assert!(
            !LocalAnalysisRepository::store_context(
                &storage,
                LOCAL_CONTEXT_ANALYZER_ID,
                LOCAL_CONTEXT_IMPLEMENTATION_ID,
                None,
                "stale-job",
                &document,
            )
            .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn model_analysis_rechecks_metadata_context_role_and_vocabulary_in_one_transaction()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        let (_directory, storage) = storage().await?;
        let track = LibraryRepository::all_tracks(&storage).await?.remove(0);
        let context_signature =
            context_source_signature(&track, LOCAL_CONTEXT_IMPLEMENTATION_ID, None)?;
        let context = ContextWrite {
            track_id: track.id,
            source_signature: context_signature,
            completeness: "full".to_owned(),
            summary: serde_json::Map::from_iter([(
                "schema_version".to_owned(),
                serde_json::json!(LOCAL_CONTEXT_ANALYZER_ID),
            )]),
            timeline: vec![serde_json::Map::from_iter([(
                "relative_level".to_owned(),
                serde_json::json!(0.5),
            )])],
            sections: vec![serde_json::Map::from_iter([(
                "id".to_owned(),
                serde_json::json!("s1"),
            )])],
            technical: serde_json::Map::new(),
            stages: serde_json::Map::new(),
        };
        assert!(
            LocalAnalysisRepository::store_context(
                &storage,
                LOCAL_CONTEXT_ANALYZER_ID,
                LOCAL_CONTEXT_IMPLEMENTATION_ID,
                None,
                "context-job",
                &context,
            )
            .await?
        );
        let context_state =
            LocalAnalysisRepository::context_states(&storage, LOCAL_CONTEXT_ANALYZER_ID)
                .await?
                .remove(0);
        let current_context = parse_context_state(&context_state).ok_or("context did not parse")?;
        let role_fingerprint = "a".repeat(64);
        let vocabulary_fingerprint = "b".repeat(64);
        let source_signature = model_tag_source_signature(
            &track,
            &role_fingerprint,
            &vocabulary_fingerprint,
            Some(&current_context),
            None,
        )?;
        let document = ModelAnalysisWrite {
            profile: AnalysisWrite {
                track_id: track.id,
                source_signature,
                decisions: fixture_decisions(&["tense"]),
                moods: vec!["tense".to_owned()],
                evidence: vec!["context section s1".to_owned()],
                metrics: serde_json::json!({
                    "contract": "assistant-music-tagger-output/v5",
                    "input_contract": music_application::assistant::MODEL_TAGGER_INPUT_CONTRACT,
                    "input_snapshot": music_application::assistant::model_tag_input_snapshot(&music_application::assistant::model_tag_track_input(&track, Some(&current_context), None)),
                })
                .as_object()
                .cloned()
                .ok_or("metrics were not an object")?,
            },
        };
        assert_eq!(
            LocalAnalysisRepository::store_model_analysis(
                &storage,
                MODEL_TAG_ANALYZER_ID,
                "model-job",
                &role_fingerprint,
                &vocabulary_fingerprint,
                None,
                std::slice::from_ref(&document),
            )
            .await?,
            1
        );
        sqlx::query(
            "UPDATE track_contexts SET source_signature = ? WHERE track_id = ? AND analyzer_id = ?",
        )
        .bind("c".repeat(64))
        .bind(track.id.get())
        .bind(LOCAL_CONTEXT_ANALYZER_ID)
        .execute(&storage.pool)
        .await?;
        assert_eq!(
            LocalAnalysisRepository::store_model_analysis(
                &storage,
                MODEL_TAG_ANALYZER_ID,
                "stale-model-job",
                &role_fingerprint,
                &vocabulary_fingerprint,
                None,
                &[document],
            )
            .await?,
            0
        );
        Ok(())
    }

    /// The narrow queries must agree with the service that reads complete
    /// documents, whatever state each track is in.
    #[tokio::test]
    async fn the_overview_agrees_with_complete_documents()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        use std::sync::Arc;

        use music_application::assistant::{LocalAnalysisService, VoiceAnalyzerStatus};
        use music_application::context_overview::ContextOverviewService;

        let (_directory, storage) = storage().await?;
        for id in 2..=12 {
            sqlx::query("INSERT INTO tracks (path, title, artist, album_artist, album, genre, length_s, display_title, origin, size_bytes, mtime, added_at) VALUES (?, 'Title', 'Artist', '', '', '', 60.0, ?, '', ?, 20, CURRENT_TIMESTAMP)")
                .bind(format!("{id}.flac"))
                .bind(if id % 2 == 0 { "Named" } else { "" })
                .bind(id)
                .execute(&storage.pool)
                .await?;
        }
        let voice = "c".repeat(64);
        let tracks = storage.all_tracks().await?;
        assert_eq!(tracks.len(), 12);
        let object = |value: serde_json::Value| value.as_object().cloned().ok_or("object");
        // Track 1 is never analyzed. Tracks 9 to 11 change after their analysis,
        // 10 to 12 also have a failure, and 12 was only ever a failure.
        for track in &tracks {
            let id = track.id.get();
            let signature =
                context_source_signature(track, LOCAL_CONTEXT_IMPLEMENTATION_ID, Some(&voice))?;
            let stages = match id {
                2 => serde_json::json!({"spectrum": {"status": "completed"}}),
                3 => serde_json::json!({"voice": {"status": "pending"}}),
                4 => serde_json::json!({"voice": {"status": "unavailable"}}),
                5 => serde_json::json!({"voice": {"status": "not_configured"}}),
                _ => serde_json::json!({"voice": {"status": "completed"}}),
            };
            if (2..=11).contains(&id) {
                let stored = LocalAnalysisRepository::store_context(
                    &storage,
                    LOCAL_CONTEXT_ANALYZER_ID,
                    LOCAL_CONTEXT_IMPLEMENTATION_ID,
                    Some(&voice),
                    "job",
                    &ContextWrite {
                        track_id: track.id,
                        source_signature: signature.clone(),
                        completeness: if id % 3 == 0 { "partial" } else { "full" }.to_owned(),
                        summary: object(
                            serde_json::json!({"schema_version": LOCAL_CONTEXT_ANALYZER_ID, "tempo": id}),
                        )?,
                        timeline: vec![object(serde_json::json!({"at_seconds": id}))?],
                        sections: vec![object(serde_json::json!({"start": id}))?],
                        technical: object(serde_json::json!({"rate": id}))?,
                        stages: object(stages)?,
                    },
                )
                .await?;
                assert!(stored);
            }
            if id >= 10 {
                sqlx::query("INSERT INTO track_analysis_failures (track_id, analyzer_id, source_signature, job_id, error, updated_at) VALUES (?, ?, ?, 'job', 'unreadable', '2030-01-01 00:00:00')")
                    .bind(id)
                    .bind(LOCAL_CONTEXT_ANALYZER_ID)
                    .bind(if id == 11 { "d".repeat(64) } else { signature })
                    .execute(&storage.pool)
                    .await?;
            }
        }
        sqlx::query("UPDATE track_contexts SET source_signature = ? WHERE track_id IN (9, 10, 11)")
            .bind("e".repeat(64))
            .execute(&storage.pool)
            .await?;

        let storage = Arc::new(storage);
        for analyzer in [
            VoiceAnalyzerStatus::ready(&voice),
            VoiceAnalyzerStatus::unavailable_with_signature("offline", &voice),
            VoiceAnalyzerStatus::not_configured(),
        ] {
            let complete =
                LocalAnalysisService::with_voice_analyzer(storage.clone(), analyzer.clone());
            let overview = ContextOverviewService::new(storage.clone(), analyzer.clone());
            let summary = overview.summary().await?;
            assert_eq!(summary, complete.context_summary().await?);
            if analyzer.is_ready() {
                assert_eq!((summary.full_tracks, summary.partial_tracks), (5, 2));
                assert_eq!((summary.stale_tracks, summary.failed_tracks), (3, 2));
                assert_eq!(summary.voice_detection.completed_tracks, 3);
                assert_eq!(summary.voice_detection.failed_tracks, 1);
            } else if analyzer.source_signature.is_none() {
                assert_eq!((summary.analyzed_tracks, summary.stale_tracks), (0, 10));
            }
            let mut statuses = std::collections::BTreeSet::new();
            for track in &tracks {
                let detail = overview.detail(track.id).await?;
                assert_eq!(detail, complete.context_detail(track.id).await?);
                statuses.insert(detail.ok_or("detail")?.status);
            }
            if analyzer.is_ready() {
                assert_eq!(statuses.len(), 5, "{statuses:?}");
            }
            let mut contexts = complete.current_contexts(&tracks).await?;
            for context in contexts.values_mut() {
                context.timeline.clear();
                context.technical.clear();
            }
            assert_eq!(overview.current_evidence(&tracks).await?, contexts);
        }
        let unknown = music_domain::TrackId::new(99)?;
        let overview = ContextOverviewService::new(storage, VoiceAnalyzerStatus::ready(&voice));
        assert_eq!(overview.detail(unknown).await?, None);
        Ok(())
    }
}
