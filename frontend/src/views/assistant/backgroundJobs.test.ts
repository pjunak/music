import { describe, expect, it } from "vitest";

import type { BackgroundJob } from "@/core/api";

import {
  isBackgroundJobActive,
  readableBackgroundJobError,
  totalsAreCurrent,
} from "./backgroundJobs";

function run(id: string, status: BackgroundJob["status"]): BackgroundJob {
  return {
    id, kind: "fixture", status, parameters: {}, result: null, error: null,
    progress_current: 0, progress_total: null, progress_phase: "", progress_message: "",
    attempts: 1, retry_of_id: null, created_at: "2026-08-24T10:00:00Z",
    updated_at: "2026-08-24T10:00:00Z", started_at: null, finished_at: null,
  };
}

describe("background job UI helpers", () => {
  it.each(["queued", "running", "cancel_requested"] as const)(
    "treats %s as active",
    (status) => {
      expect(isBackgroundJobActive({ status })).toBe(true);
    },
  );

  it.each(["succeeded", "failed", "cancelled"] as const)(
    "treats %s as terminal",
    (status) => {
      expect(isBackgroundJobActive({ status })).toBe(false);
    },
  );

  it("keeps null job state inactive", () => {
    expect(isBackgroundJobActive(null)).toBe(false);
    expect(isBackgroundJobActive(undefined)).toBe(false);
  });

  it.each([
    ["nothing is loaded yet", undefined, run("a", "running"), false],
    ["no run exists", null, null, true],
    ["the same finished run is still the newest", run("a", "succeeded"), run("a", "succeeded"), true],
    ["a new run is still working", run("a", "succeeded"), run("b", "running"), true],
    ["the watched run ended", run("a", "running"), run("a", "succeeded"), false],
    ["a whole run passed between two polls", run("a", "succeeded"), run("b", "failed"), false],
    ["the first run ended", null, run("a", "succeeded"), false],
  ] as const)("decides whether totals are current when %s", (_case, loadedWith, latest, current) => {
    expect(totalsAreCurrent(loadedWith, latest)).toBe(current);
  });

  it("removes an exception type without hiding ordinary provider errors", () => {
    expect(readableBackgroundJobError("ValueError: invalid output", "Retry."))
      .toBe("invalid output");
    expect(readableBackgroundJobError("Provider rejected the call", "Retry."))
      .toBe("Provider rejected the call");
    expect(readableBackgroundJobError(null, "Retry.")).toBe("Retry.");
  });
});
