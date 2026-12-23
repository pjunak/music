import { ModelTaggingRunControls } from "@/components/ModelTaggingRunControls";
import { TaggingRunOutcome } from "./TaggingRunOutcome";
import { TaggingRunExport } from "./TaggingRunExport";
import { ModelBatchStatusPanel } from "@/components/ModelBatchStatusPanel";
import { useCallback, useEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";

import { confirmDialog } from "@/components/confirmDialog";
import {
  type BackgroundJob,
  MODEL_TAGGING_DISCLOSURE_VERSION,
  DEFAULT_MODEL_TAGGING_LIMITS,
  type ModelTaggingAvailability,
  type ModelTaggingContextPolicy,
  assistantApi,
  jobsApi,
} from "@/core/api";
import { toast } from "@/core/toast";

import { readableBackgroundJobError, totalsAreCurrent } from "./backgroundJobs";
import { ProviderBoundaryPopover } from "./AssistantInfoPopover";
import {
  MODEL_TAGGING_JOB_KIND,
  isModelTaggingJobActive,
} from "./modelTaggingJobs";
import { ModelUsageSummary } from "./ModelUsageSummary";
import { modelRunReviewUrl } from "./tagProvenance";

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Model tagging is unavailable.";
}

function unavailableMessage(reasonCode: string | null): string {
  switch (reasonCode) {
    case "model_batch_pending":
      return "Collect or cancel the pending batch before starting another run.";
    case "tagging_budget_too_small":
      return "Reduce the track limit or raise the limits to cover the plan.";
    case "batch_pilot_required":
      return "Use a pilot of one request, or disable the no-tag stop after reviewing a pilot. Batch cannot stop already submitted work.";
    case "request_too_large":
      return "The vocabulary and track metadata exceed the provider request limit. Shorten vocabulary descriptions, aliases, or context cues before starting.";
    case "model_quality_not_passed":
      return "Run and pass the mood tagging quality check in AI setup first.";
    case "role_not_enabled":
    case "role_not_configured":
      return "Choose and make a mood tagging model available in AI setup first.";
    case "connection_not_verified":
    case "model_not_tested":
      return "Verify and test the assigned mood tagging model in AI setup first.";
    default:
      return "The connected mood tagging model is not ready yet.";
  }
}

export function ModelTaggingPanel({
  contextRevision = 0,
}: {
  /** Changes when a local analysis finishes, because the plan counts its context. */
  contextRevision?: number;
}) {
  const [availability, setAvailability] =
    useState<ModelTaggingAvailability | null>(null);
  const [job, setJob] = useState<BackgroundJob | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [actionBusy, setActionBusy] = useState(false);
  const [force, setForce] = useState(false);
  const [limits, setLimits] = useState(DEFAULT_MODEL_TAGGING_LIMITS);
  const [executionMode, setExecutionMode] = useState<"standard" | "batch">("standard");
  const [contextPolicy, setContextPolicy] =
    useState<ModelTaggingContextPolicy>("include");
  const [refreshKey, setRefreshKey] = useState(0);
  const jobRef = useRef<BackgroundJob | null>(null);
  const reload = useCallback(() => setRefreshKey((value) => value + 1), []);

  useEffect(() => {
    let disposed = false;
    let timer: number | undefined;
    // The newest run when the plan was loaded; undefined until it is.
    let planJob: BackgroundJob | null | undefined;

    async function poll(initial: boolean) {
      if (initial) setLoading(true);
      const errors: string[] = [];
      try {
        const history = await jobsApi.list({ kind: MODEL_TAGGING_JOB_KIND, limit: 1 });
        if (disposed) return;
        jobRef.current = history[0] ?? null;
        setJob(jobRef.current);
      } catch (error) {
        if (disposed) return;
        errors.push(errorMessage(error));
      }
      // Planning reads every stored analysis, so it is not polled.
      const latest = jobRef.current;
      if (!totalsAreCurrent(planJob, latest)) {
        try {
          const plan = await assistantApi.planModelTagging(
            { type: "all" }, contextPolicy, force, limits, executionMode,
          );
          if (disposed) return;
          setAvailability(plan);
          planJob = latest;
        } catch (error) {
          if (disposed) return;
          errors.push(errorMessage(error));
        }
      }
      setLoadError(errors.length > 0 ? [...new Set(errors)].join(" ") : null);
      setLoading(false);
      timer = window.setTimeout(
        () => void poll(false),
        isModelTaggingJobActive(latest) ? 1500 : 30_000,
      );
    }

    void poll(true);
    return () => {
      disposed = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [contextPolicy, contextRevision, executionMode, force, limits, refreshKey]);

  const active = isModelTaggingJobActive(job);
  const headingStatusClass = active && job !== null
    ? job.status
    : job?.status === "failed" || job?.status === "cancelled"
      ? job.status
      : availability?.available
        ? "succeeded"
        : "queued";
  const headingStatusLabel = active && job !== null
    ? job.status === "cancel_requested"
      ? "Cancelling"
      : "Running"
    : job?.status === "failed"
      ? "Last run failed"
      : job?.status === "cancelled"
        ? "Last run cancelled"
        : availability?.available
          ? "Ready"
          : "Optional";
  const requestPlan = { tracks: availability?.run_tracks ?? 0, requests: availability?.estimated_provider_requests ?? 0 };

  async function start() {
    if (availability === null || !availability.available) return;
    const confirmed = await confirmDialog({
      title: "Send library evidence to your mood-tagging model?",
      body:
        `${executionMode === "batch" ? "OpenAI Batch uploads a metadata/context file; input expires after 7 days, output after up to 30 days. Completion can take 24 hours; completed work is charged even after cancellation. " : ""}Limits: ${limits.max_tracks} tracks, ${limits.max_requests} model requests including corrections, ${limits.max_token_reservation.toLocaleString()} reservation units. ${availability.deferred_tracks} tracks deferred. ${requestPlan.tracks} track${requestPlan.tracks === 1 ? "" : "s"} will be ` +
        `processed in about ${requestPlan.requests} provider request${
          requestPlan.requests === 1 ? "" : "s"
        }. Artist, album, origin, and genre metadata plus durations and BPM may be sent ` +
        "with a numeric matching ID and your current controlled vocabulary. When current local context exists, bounded trajectories, tempo development, major sections, repetition, and analyzer confidence may also be sent. " +
        "Track titles, display titles, file and folder names, library paths, audio files, waveforms, full-resolution timelines, spectrograms, database mood tags, local tag suggestions, and review decisions stay on this server. Provider usage may incur cost.",
      confirmLabel: requestPlan.tracks === 0 ? "Check current tags" : "Suggest tags",
      tone: "primary",
    });
    if (!confirmed) return;
    setActionBusy(true);
    try {
      const nextJob = await assistantApi.startModelTagging(
        force,
        MODEL_TAGGING_DISCLOSURE_VERSION,
        { type: "all" },
        contextPolicy,
        limits,
        executionMode,
      );
      jobRef.current = nextJob;
      setJob(nextJob);
      toast.success(
        "Model tagging queued",
        "You can close this page; progress and completed suggestions are stored on the server.",
      );
      setRefreshKey((value) => value + 1);
    } catch (error) {
      toast.error("Model tagging could not start", errorMessage(error));
    } finally {
      setActionBusy(false);
    }
  }

  async function cancel() {
    if (job === null || !active) return;
    setActionBusy(true);
    try {
      const nextJob = await jobsApi.cancel(job.id);
      jobRef.current = nextJob;
      setJob(nextJob);
      setRefreshKey((value) => value + 1);
    } catch (error) {
      toast.error("Cancellation failed", errorMessage(error));
    } finally {
      setActionBusy(false);
    }
  }

  return (
    <section
      className="surface-card assistant-model-tagging"
      aria-label="Connected model tag suggestions"
    >
      <div className="assistant-model-tagging-heading">
        <div>
          <h2>Optional model suggestions</h2>
          <p>
            Suggest controlled mood tags from local track evidence. Nothing changes
            until you review it.
          </p>
        </div>
        <div className="assistant-model-tagging-heading-actions">
          <span className={`assistant-job-status is-${headingStatusClass}`}>
            {headingStatusLabel}
          </span>
          <Link to={modelRunReviewUrl()}>Review AI results</Link>
        </div>
      </div>

      {loadError !== null ? (
        <div className="assistant-analysis-error" role="alert">
          <span>{loadError}</span>
          <button type="button" onClick={() => setRefreshKey((value) => value + 1)}>
            Retry
          </button>
        </div>
      ) : null}
      <ModelTaggingRunControls limits={limits} onLimits={setLimits} mode={executionMode} onMode={setExecutionMode} batchAvailable={availability?.batch_available ?? false} />
      <ModelBatchStatusPanel
        id={availability?.pending_batch_id ?? (typeof job?.result?.batch_id === "string" ? job.result.batch_id : null)}
        // A pending batch blocks new runs, so plan again once it is collected.
        onFinished={availability?.pending_batch_id ? reload : undefined}
      />
      {loading && availability === null && job === null ? (
        <p className="muted">Checking the mood tagging model…</p>
      ) : null}
      {availability !== null && !availability.available && !active ? (
        <div className="assistant-model-tagging-unavailable">
          <strong>Model tagging is not ready</strong>
          <p>{unavailableMessage(availability.reason_code)}</p>
          <Link to="/assistant/ai">Open AI setup</Link>
        </div>
      ) : null}
      {availability !== null && (availability.available || active) ? (
        <>
          <div className="assistant-model-tagging-stats">
            <div>
              <strong>{availability.current_profiles}</strong>
              <span>Saved profiles</span>
            </div>
            <div>
              <strong>{availability.tracks_needing_tags}</strong>
              <span>Need suggestions</span>
            </div>
            <div>
              <strong>{availability.estimated_provider_requests}</strong>
              <span>Provider requests</span>
            </div>
            <div>
              <strong>{availability.tracks_with_full_context}</strong>
              <span>Full context</span>
            </div>
          </div>

          {availability.tracks_with_partial_context + availability.tracks_missing_context > 0 ? (
            <div className="mood-tagging-context-warning" role="alert">
              <strong>Context is incomplete for part of the library</strong>
              <p>
                {availability.tracks_with_partial_context} partial and{" "}
                {availability.tracks_missing_context} missing or stale.
              </p>
              <div className="cleanup-scope">
                <label className="cleanup-choice">
                  <input
                    type="radio"
                    name="analysis-model-context-policy"
                    checked={contextPolicy === "include"}
                    onChange={() => setContextPolicy("include")}
                  />
                  <span>Run anyway</span>
                </label>
                <label className="cleanup-choice">
                  <input
                    type="radio"
                    name="analysis-model-context-policy"
                    checked={contextPolicy === "skip"}
                    onChange={() => setContextPolicy("skip")}
                  />
                  <span>Skip incomplete tracks</span>
                </label>
              </div>
              <Link to="/assistant/moods/context">Build or inspect context</Link>
            </div>
          ) : null}

          <ProviderBoundaryPopover
            shared={availability.disclosure.shared_with_provider}
            neverShared={availability.disclosure.never_shared}
            footer={
              <>
                {availability.connection_name ?? "Provider"} ·{" "}
                {availability.model_id ?? "assigned model"} · up to{" "}
                {availability.disclosure.tracks_per_request} tracks per request · up
                to {availability.disclosure.invalid_response_retry_limit} additional
                contract-recovery requests per run.
              </>
            }
          >
            <details className="assistant-model-tagging-vocabulary">
              <summary>
                Review the {availability.disclosure.allowed_tags.length}-tag
                controlled vocabulary
              </summary>
              <p>{availability.disclosure.allowed_tags.join(" · ")}</p>
            </details>
          </ProviderBoundaryPopover>
        </>
      ) : null}

      {active && job !== null ? (
        <div className="assistant-job-progress assistant-model-tagging-progress">
          <div className="assistant-job-progress-label">
            <strong>{job.progress_phase || "Queued"}</strong>
            {job.progress_total !== null ? (
              <span>
                {job.progress_current} / {job.progress_total}
              </span>
            ) : null}
          </div>
          {job.progress_total === null ? (
            <progress aria-label="Model mood tagging progress" />
          ) : (
            <progress
              aria-label="Model mood tagging progress"
              value={job.progress_current}
              max={Math.max(1, job.progress_total)}
            />
          )}
          {job.progress_message ? <p>{job.progress_message}</p> : null}
          <p>Safe to close: this server-side run will keep going.</p>
        </div>
      ) : job?.status === "succeeded" ? (
        <div className="assistant-quality-result">
          <TaggingRunOutcome job={job} />
        </div>
      ) : job?.status === "failed" ? (
        <div className="assistant-quality-result is-failed">
          <strong>The model tagging run did not finish</strong>
          <TaggingRunOutcome job={job} />
          <p>
            {readableBackgroundJobError(
              job.error,
              "Start a new run when the provider is available.",
            )}
          </p>
        </div>
      ) : job?.status === "cancelled" ? (
        <div className="assistant-quality-result">
          <strong>The model tagging run was cancelled</strong>
          <TaggingRunOutcome job={job} />
          <p>Completed batches remain available for review.</p>
        </div>
      ) : null}

      {job && !active ? <Link to={modelRunReviewUrl(job.id)}>View saved results from this run</Link> : null}
      {job && !active ? <TaggingRunExport id={job.id} result={job.result} /> : null}
      <ModelUsageSummary job={job} />

      {active && job !== null ? (
        <div className="assistant-model-tagging-actions">
          <button
            type="button"
            className="btn-secondary"
            disabled={actionBusy || job.status === "cancel_requested"}
            onClick={() => void cancel()}
          >
            {job.status === "cancel_requested" ? "Cancelling…" : "Cancel run"}
          </button>
        </div>
      ) : availability?.available ? (
        <>
          <div className="assistant-model-tagging-actions">
            <label className="checkbox-row">
              <input
                type="checkbox"
                checked={force}
                disabled={actionBusy}
                onChange={(event) => setForce(event.target.checked)}
              />
              <span>Rebuild every model profile</span>
            </label>
            <button
              type="button"
              className="btn-primary"
              disabled={actionBusy}
              onClick={() => void start()}
            >
              {actionBusy
                ? "Starting…"
                : requestPlan.tracks === 0
                  ? "Check for metadata changes"
                  : `Suggest tags for ${requestPlan.tracks} tracks`}
            </button>
          </div>
          <p className="assistant-model-tagging-estimate">
            Planned run: about {requestPlan.requests} provider request
            {requestPlan.requests === 1 ? "" : "s"}. Nothing is sent until you
            confirm.
          </p>
        </>
      ) : null}
    </section>
  );
}
