import type { BackgroundJob, BackgroundJobStatus } from "@/core/api";

const ACTIVE_STATUSES = new Set<BackgroundJobStatus>([
  "queued",
  "running",
  "cancel_requested",
]);

export function isBackgroundJobActive(
  job: Pick<BackgroundJob, "status"> | null | undefined,
): boolean {
  return job !== null && job !== undefined && ACTIVE_STATUSES.has(job.status);
}

/** Whether totals loaded alongside `loadedWith` still hold now that `latest` is
 *  the newest run. They only change when a run ends, so views reload expensive
 *  totals then instead of on every poll. `undefined` means nothing is loaded. */
export function totalsAreCurrent(
  loadedWith: BackgroundJob | null | undefined,
  latest: BackgroundJob | null,
): boolean {
  if (loadedWith === undefined) return false;
  if (latest === null || isBackgroundJobActive(latest)) return true;
  return loadedWith?.id === latest.id && !isBackgroundJobActive(loadedWith);
}

export function readableBackgroundJobError(
  error: string | null,
  fallback: string,
): string {
  if (error === null) return fallback;
  const match = /^[A-Za-z][A-Za-z0-9_]*Error: (.+)$/s.exec(error);
  return match?.[1] ?? error;
}
