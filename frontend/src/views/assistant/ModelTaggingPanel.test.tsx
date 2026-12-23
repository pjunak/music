import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type * as ApiModule from "@/core/api";
import type {
  BackgroundJob,
  ModelTaggingAvailability,
} from "@/core/api";

vi.mock("@/core/api", async (importActual) => {
  const actual = await importActual<typeof ApiModule>();
  return {
    ...actual,
    assistantApi: {
      ...actual.assistantApi,
      planModelTagging: vi.fn(),
      startModelTagging: vi.fn(),
      getModelBatch: vi.fn(),
    },
    jobsApi: {
      list: vi.fn(),
      get: vi.fn(),
      cancel: vi.fn(),
      retry: vi.fn(),
    },
  };
});

vi.mock("@/components/confirmDialog", () => ({ confirmDialog: vi.fn() }));

vi.mock("@/core/toast", () => ({
  toast: {
    success: vi.fn(),
    error: vi.fn(),
  },
}));

import { confirmDialog } from "@/components/confirmDialog";
import {
  MODEL_TAGGING_DISCLOSURE_VERSION,
  assistantApi,
  jobsApi,
} from "@/core/api";
import { toast } from "@/core/toast";

import { ModelTaggingPanel } from "./ModelTaggingPanel";

const availability: ModelTaggingAvailability = {
  execution_mode: "standard", batch_available: false, pending_batch_id: null,
  limits: { max_tracks: 20, max_requests: 10, max_token_reservation: 1_000_000, stop_on_empty_batch: true },
  run_tracks: 40, deferred_tracks: 0, token_reservation: 200_000,
  available: true,
  reason_code: null,
  role_id: "music_tagger",
  connection_name: "Hosted models",
  model_id: "tagger-small",
  quality_evaluation_id: "music-tagging-quality-v1",
  job_kind: "assistant.model-music-tagging",
  library_tracks: 45,
  scope_tracks: 45,
  planned_tracks: 45,
  tracks_with_full_context: 32,
  tracks_with_partial_context: 5,
  tracks_missing_context: 8,
  current_profiles: 5,
  tracks_needing_tags: 40,
  estimated_provider_requests: 2,
  disclosure: {
    version: MODEL_TAGGING_DISCLOSURE_VERSION,
    shared_with_provider: ["Indexed artist, album, origin, and genre metadata"],
    never_shared: ["Track titles and library paths", "Audio files", "Your manual tags"],
    allowed_tags: ["medieval", "tavern", "dancing"],
    tracks_per_request: 20,
    invalid_response_retry_limit: 2,
    may_incur_cost: true,
  },
};

function taggingJob(overrides: Partial<BackgroundJob> = {}): BackgroundJob {
  return {
    id: "tag-job-1",
    kind: "assistant.model-music-tagging",
    status: "running",
    parameters: {
      role_id: "music_tagger",
      disclosure_version: MODEL_TAGGING_DISCLOSURE_VERSION,
      force: false,
    },
    result: null,
    error: null,
    progress_current: 20,
    progress_total: 40,
    progress_phase: "Waiting for mood-tagging model",
    progress_message: "Processed 20 of 40 tracks",
    attempts: 1,
    retry_of_id: null,
    created_at: "2026-08-19T12:00:00Z",
    updated_at: "2026-08-19T12:01:00Z",
    started_at: "2026-08-19T12:00:01Z",
    finished_at: null,
    ...overrides,
  };
}

function renderPanel() {
  render(
    <MemoryRouter>
      <ModelTaggingPanel />
    </MemoryRouter>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(assistantApi.planModelTagging).mockResolvedValue(availability);
  vi.mocked(jobsApi.list).mockResolvedValue([]);
  vi.mocked(confirmDialog).mockResolvedValue(true);
});

afterEach(() => {
  vi.useRealTimers();
});

describe("ModelTaggingPanel", () => {
  it("plans on open and after a run ends, not on every poll", async () => {
    vi.useFakeTimers();
    let current = taggingJob();
    vi.mocked(jobsApi.list).mockImplementation(async () => [current]);
    renderPanel();
    await act(() => vi.advanceTimersByTimeAsync(5 * 60_000));
    expect(assistantApi.planModelTagging).toHaveBeenCalledOnce();

    current = taggingJob({ status: "succeeded" });
    await act(() => vi.advanceTimersByTimeAsync(5 * 60_000));
    expect(assistantApi.planModelTagging).toHaveBeenCalledTimes(2);
  });

  it("allows a new run once the pending batch is collected", async () => {
    vi.useFakeTimers();
    const batch = { id: "batch-run", input_file_id: null, remote_batch_id: null, result: null };
    vi.mocked(assistantApi.planModelTagging).mockResolvedValue({
      ...availability, available: false, reason_code: "model_batch_pending", pending_batch_id: "batch-run",
    });
    vi.mocked(assistantApi.getModelBatch).mockResolvedValue({ ...batch, state: "submitted" });
    renderPanel();
    await act(() => vi.advanceTimersByTimeAsync(60_000));
    expect(screen.getByText(/Collect or cancel the pending batch/)).toBeInTheDocument();
    expect(assistantApi.planModelTagging).toHaveBeenCalledOnce();

    vi.mocked(assistantApi.getModelBatch).mockResolvedValue({ ...batch, state: "completed" });
    vi.mocked(assistantApi.planModelTagging).mockResolvedValue(availability);
    await act(() => vi.advanceTimersByTimeAsync(60_000));
    expect(screen.getByRole("button", { name: "Suggest tags for 40 tracks" })).toBeInTheDocument();
    expect(assistantApi.planModelTagging).toHaveBeenCalledTimes(2);
  });

  it("explains an oversized vocabulary and prevents starting a paid run", async () => {
    vi.mocked(assistantApi.planModelTagging).mockResolvedValue({
      ...availability,
      available: false,
      reason_code: "request_too_large",
      estimated_provider_requests: 0,
    });
    renderPanel();
    expect(await screen.findByText(/Shorten vocabulary descriptions/)).toBeInTheDocument();
    expect(assistantApi.startModelTagging).not.toHaveBeenCalled();
  });
  it("shows the provider boundary and starts only after exact consent", async () => {
    const queued = taggingJob({
      status: "queued",
      progress_current: 0,
      progress_total: null,
      progress_phase: "Queued",
      progress_message: "",
      started_at: null,
    });
    vi.mocked(assistantApi.startModelTagging).mockResolvedValue(queued);
    const user = userEvent.setup();
    renderPanel();

    expect(
      await screen.findByRole("heading", {
        name: "Optional model suggestions",
      }),
    ).toBeInTheDocument();
    expect(screen.getByText("Track titles and library paths")).toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: "Suggest tags for 40 tracks" }),
    );

    expect(confirmDialog).toHaveBeenCalledWith(
      expect.objectContaining({
        title: "Send library evidence to your mood-tagging model?",
        confirmLabel: "Suggest tags",
      }),
    );
    await waitFor(() =>
      expect(assistantApi.startModelTagging).toHaveBeenCalledWith(
        false,
        MODEL_TAGGING_DISCLOSURE_VERSION,
        { type: "all" },
        "include",
        availability.limits,
        "standard",
      ),
    );
    expect(toast.success).toHaveBeenCalledWith(
      "Model tagging queued",
      "You can close this page; progress and completed suggestions are stored on the server.",
    );
  });

  it("restores server progress after reopen and can cancel", async () => {
    const running = taggingJob();
    vi.mocked(assistantApi.planModelTagging).mockRejectedValue(
      new Error("Model readiness is temporarily unavailable."),
    );
    vi.mocked(jobsApi.list).mockResolvedValue([running]);
    vi.mocked(jobsApi.cancel).mockResolvedValue({
      ...running,
      status: "cancel_requested",
      progress_phase: "Cancelling",
    });
    const user = userEvent.setup();
    renderPanel();

    expect(await screen.findByText("Processed 20 of 40 tracks")).toBeInTheDocument();
    expect(
      screen.getByText("Model readiness is temporarily unavailable."),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("progressbar", { name: "Model mood tagging progress" }),
    ).toHaveValue(20);
    expect(screen.getByText(/Safe to close/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Cancel run" }));
    expect(jobsApi.cancel).toHaveBeenCalledWith("tag-job-1");
  });

  it("makes a full-library rebuild explicit and updates its cost estimate", async () => {
    vi.mocked(assistantApi.planModelTagging)
      .mockResolvedValueOnce(availability)
      .mockResolvedValue({ ...availability, run_tracks: 45, estimated_provider_requests: 5 });
    const queued = taggingJob({
      status: "queued",
      progress_current: 0,
      progress_total: null,
      progress_phase: "Queued",
      progress_message: "",
      started_at: null,
      parameters: {
        role_id: "music_tagger",
        disclosure_version: MODEL_TAGGING_DISCLOSURE_VERSION,
        force: true,
      },
    });
    vi.mocked(assistantApi.startModelTagging).mockResolvedValue(queued);
    const user = userEvent.setup();
    renderPanel();

    await user.click(
      await screen.findByLabelText("Rebuild every model profile"),
    );
    expect(
      await screen.findByRole("button", { name: "Suggest tags for 45 tracks" }),
    ).toBeInTheDocument();
    expect(screen.getByText(/about 5 provider requests/)).toBeInTheDocument();
    expect(assistantApi.planModelTagging).toHaveBeenLastCalledWith({ type: "all" }, "include", true, availability.limits, "standard");
    await user.click(
      screen.getByRole("button", { name: "Suggest tags for 45 tracks" }),
    );

    await waitFor(() =>
      expect(assistantApi.startModelTagging).toHaveBeenCalledWith(
        true,
        MODEL_TAGGING_DISCLOSURE_VERSION,
        { type: "all" },
        "include",
        availability.limits,
        "standard",
      ),
    );
  });

  it("links a completed run to the standalone review workspace", async () => {
    const completed = taggingJob({
      status: "succeeded",
      progress_current: 40,
      result: {
        schema_version: "assistant-model-music-tagging-job-result/v6",
        analyzer_id: "model-context-tagger/v8",
        vocabulary_fingerprint: "b".repeat(64),
        library_tracks: 45,
        scope_tracks: 45,
        updated_profiles: 40,
        unchanged_profiles: 5,
        skipped_changed_tracks: 0,
        context_policy: "include",
        skipped_context_tracks: 0,
      },
      progress_phase: "Complete",
      progress_message: "Processed 40 of 40 tracks",
      finished_at: "2026-08-19T12:05:00Z",
    });
    vi.mocked(jobsApi.list).mockResolvedValue([completed]);
    renderPanel();

    expect(
      await screen.findByText("Model analysis completed"),
    ).toBeInTheDocument();
    expect(screen.getByText(/40 profiles saved/)).toBeInTheDocument();
    expect(screen.getByText(/older run did not record separate counts/)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "View saved results from this run" }).getAttribute("href")).toContain("model_job_id=");
    expect(screen.getByRole("link", { name: "Review AI results" })).toHaveAttribute(
      "href",
      "/assistant/moods/tags?model_status=processed&suggestion_source=model",
    );
  });
});
