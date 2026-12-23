import { useEffect, useState } from "react";

import { confirmDialog } from "@/components/confirmDialog";
import { Modal } from "@/components/Modal";
import { libraryApi } from "@/core/api";
import type { MissingTrackOut, MissingTracksOut, RecordingDetailsOut } from "@/generated/http";
import { formatDuration } from "./shared";

/** Title, artist and length from the file's own tags, to compare two files. */
function describe({ title, artist, length_s }: RecordingDetailsOut): string {
  return [title || "No title", artist || "No artist", formatDuration(length_s)].join(" · ");
}

export function MissingTracks({refreshKey, onChanged}: {refreshKey: number; onChanged: () => void}) {
  const [review, setReview] = useState<MissingTracksOut | null>(null);
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let current = true;
    setReview(null);
    setError(null);
    void libraryApi.missing().then((result) => {
      if (!current) return;
      setReview(result);
      if (result.tracks.length === 0) setOpen(false);
    }).catch(() => {
      if (current) setError("Could not check missing tracks. Rescan to retry.");
    });
    return () => { current = false; };
  }, [refreshKey]);

  async function resolve(track: MissingTrackOut, match?: RecordingDetailsOut) {
    if (!review || busy) return;
    const missing = track.recording;
    if (!await confirmDialog(match ? {
      title: "Relink this recording?",
      body: `Keep the tags and playlist positions of ${missing.path} (${describe(missing)}) and use the audio at ${match.path} (${describe(match)}). Check that these are the same recording.`,
      confirmLabel: "Relink",
    } : {
      title: "Forget " + missing.path + "?",
      body: "This removes the saved tags and playlist entries permanently. No audio files will be deleted.",
      confirmLabel: "Forget track", tone: "danger",
    })) return;
    setBusy(true);
    try {
      await libraryApi.resolveMissing({
        generation: review.generation, id: track.id, path: missing.path,
        action: match ? { relink: match.path } : "forget",
      });
      onChanged();
    } catch (e) {
      setError(e instanceof Error ? e.message : "The track could not be updated.");
    } finally {
      setBusy(false);
    }
  }

  if (!review?.tracks.length && !error) return null;
  return (
    <>
      <button type="button" className="btn-secondary" onClick={() => setOpen(true)}>
        {review ? review.tracks.length + " missing" : "Missing tracks unavailable"}
      </button>
      {open && (
        <Modal title="Missing tracks" ariaLabel="Missing tracks" closeButton onClose={() => setOpen(false)}>
          <p>Restore the file at its old path and rescan to recover the track. Possible matches have the same file size. Compare the title, artist and length before relinking.</p>
          {error && <p role="alert" className="error">{error}</p>}
          {review?.tracks.map((track) => (
            <section key={track.id} className="surface-card">
              <strong>{track.recording.path}</strong>
              <p className="muted">{describe(track.recording)}</p>
              {track.has_original ? (
                <p>A kept original is linked here. Return the streaming copy to this path and rescan before moving it in Music.</p>
              ) : (
                <>
                  {track.candidates.map((candidate) => (
                    <div key={candidate.path}>
                      <button type="button" disabled={busy} className="btn-secondary"
                        onClick={() => void resolve(track, candidate)}>
                        Relink to {candidate.path}
                      </button>
                      <p className="muted">{describe(candidate)}</p>
                    </div>
                  ))}
                  <p><button type="button" disabled={busy} className="btn-danger"
                    onClick={() => void resolve(track)}>Forget track</button></p>
                </>
              )}
            </section>
          ))}
        </Modal>
      )}
    </>
  );
}
