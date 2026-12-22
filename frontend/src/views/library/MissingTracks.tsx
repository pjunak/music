import { useEffect, useState } from "react";

import { confirmDialog } from "@/components/confirmDialog";
import { Modal } from "@/components/Modal";
import { libraryApi } from "@/core/api";
import type { MissingTrackOut, MissingTracksOut } from "@/generated/http";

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

  async function resolve(track: MissingTrackOut, path?: string) {
    if (!review || busy) return;
    if (!await confirmDialog(path ? {
      title: "Relink this recording?",
      body: "Keep the tags and playlist positions of " + track.path + " and use the audio at " + path + ". Check that these are the same recording.",
      confirmLabel: "Relink",
    } : {
      title: "Forget " + track.path + "?",
      body: "This removes the saved tags and playlist entries permanently. No audio files will be deleted.",
      confirmLabel: "Forget track", tone: "danger",
    })) return;
    setBusy(true);
    try {
      await libraryApi.resolveMissing({
        generation: review.generation, id: track.id, path: track.path,
        action: path ? { relink: path } : "forget",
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
          <p>Restore the file at its old path and rescan to recover the track. Possible matches have the same file size. Check the recording before relinking.</p>
          {error && <p role="alert" className="error">{error}</p>}
          {review?.tracks.map((track) => (
            <section key={track.id} className="surface-card">
              <strong>{track.path}</strong>
              {track.has_original ? (
                <p>A kept original is linked here. Return the streaming copy to this path and rescan before moving it in Music.</p>
              ) : (
                <>
                  {track.candidates.map((candidate) => (
                    <p key={candidate}>
                      <button type="button" disabled={busy} className="btn-secondary"
                        onClick={() => void resolve(track, candidate)}>
                        Relink to {candidate}
                      </button>
                    </p>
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
