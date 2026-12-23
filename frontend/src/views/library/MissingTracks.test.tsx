import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";

import { confirmDialog } from "@/components/confirmDialog";
import { libraryApi } from "@/core/api";
import { MissingTracks } from "./MissingTracks";

vi.mock("@/components/confirmDialog", () => ({ confirmDialog: vi.fn() }));

it("requires a reviewed match and keeps converted tracks protected", async () => {
  const user = userEvent.setup();
  const changed = vi.fn();
  vi.spyOn(libraryApi, "missing").mockResolvedValue({
    generation: 4,
    tracks: [
      {
        id: 2, has_original: false,
        recording: { path: "old.wav", title: "Dawn", artist: "Aria", length_s: 185 },
        candidates: [
          { path: "new.wav", title: "Dawn", artist: "Aria", length_s: 185.4 },
          { path: "other.wav", title: "", artist: "", length_s: 61 },
        ],
      },
      {
        id: 3, has_original: true, candidates: [],
        recording: { path: "stream.m4a", title: "Dusk", artist: "Aria", length_s: 90 },
      },
    ],
  });
  const resolve = vi.spyOn(libraryApi, "resolveMissing").mockResolvedValue(undefined);
  vi.mocked(confirmDialog).mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  render(<MissingTracks refreshKey={1} onChanged={changed} />);
  await user.click(await screen.findByText("2 missing"));
  expect(screen.getAllByText("Forget track")).toHaveLength(1);
  expect(screen.getByText(/kept original/)).toBeVisible();
  // The missing file and its match read the same; the other candidate differs.
  expect(screen.getAllByText("Dawn · Aria · 3:05")).toHaveLength(2);
  expect(screen.getByText("No title · No artist · 1:01")).toBeVisible();
  const match = screen.getByText("Relink to new.wav");
  await user.click(match);
  expect(resolve).not.toHaveBeenCalled();
  expect(vi.mocked(confirmDialog).mock.lastCall?.[0].body).toContain("new.wav (Dawn · Aria · 3:05)");
  await user.click(match);
  await waitFor(() => expect(changed).toHaveBeenCalledOnce());
  expect(resolve).toHaveBeenCalledWith({
    id: 2, path: "old.wav", generation: 4, action: { relink: "new.wav" },
  });
});
