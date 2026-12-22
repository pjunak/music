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
      { id: 2, path: "old.wav", candidates: ["new.wav"], has_original: false },
      { id: 3, path: "stream.m4a", candidates: [], has_original: true },
    ],
  });
  const resolve = vi.spyOn(libraryApi, "resolveMissing").mockResolvedValue(undefined);
  vi.mocked(confirmDialog).mockResolvedValueOnce(false).mockResolvedValueOnce(true);
  render(<MissingTracks refreshKey={1} onChanged={changed} />);
  await user.click(await screen.findByText("2 missing"));
  expect(screen.getAllByText("Forget track")).toHaveLength(1);
  expect(screen.getByText(/kept original/)).toBeVisible();
  const match = screen.getByText("Relink to new.wav");
  await user.click(match);
  expect(resolve).not.toHaveBeenCalled();
  await user.click(match);
  await waitFor(() => expect(changed).toHaveBeenCalledOnce());
  expect(resolve).toHaveBeenCalledWith({
    id: 2, path: "old.wav", generation: 4, action: { relink: "new.wav" },
  });
});
