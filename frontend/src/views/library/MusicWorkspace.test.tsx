import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { libraryApi } from "@/core/api";
import type { Track } from "@/core/types";

import { MusicWorkspace } from "./MusicWorkspace";

function track(id: number): Track {
  return {
    id,
    path: `track-${id}.flac`,
    title: `Track ${id}`,
    display_title: "",
    artist: "",
    album_artist: "",
    album: "",
    track_no: null,
    disc_no: null,
    year: null,
    release_date: "",
    original_release_date: "",
    composer: "",
    genre: "",
    length_s: 60,
    bpm: null,
    size_bytes: 1000,
    added_at: "2026-08-24T10:00:00Z",
    origin: "",
    original_format: null,
  };
}

function Workspace({ query, path = "" }: { query: string; path?: string }) {
  const [checked, setChecked] = useState<Set<number>>(new Set());
  return (
    <MemoryRouter>
      <MusicWorkspace
        path={path}
        onPathChange={vi.fn()}
        query={query}
        refreshKey={0}
        onRefresh={vi.fn()}
        checked={checked}
        setChecked={setChecked}
        onRevealFolder={vi.fn()}
      />
    </MemoryRouter>
  );
}

function searchResult(tracks: Track[], total = tracks.length) {
  return { tracks, total, limit: 200, offset: 0, sort: "artist", order: "asc" } as const;
}

beforeEach(() => {
  vi.spyOn(libraryApi, "allFolders").mockResolvedValue({ folders: [] });
});

afterEach(() => {
  vi.restoreAllMocks();
});

describe("MusicWorkspace search count", () => {
  it("says when more tracks match than are listed", async () => {
    const user = userEvent.setup();
    const listed = Array.from({ length: 200 }, (_, index) => track(index + 1));
    vi.spyOn(libraryApi, "search").mockResolvedValue(searchResult(listed, 201));
    render(<Workspace query="forest" />);
    expect(await screen.findByText(/Showing 200 of 201 matches for “forest”/)).toBeInTheDocument();
    await user.click(screen.getByLabelText("Select all"));
    expect(screen.getByText("200 of 201 selected")).toBeInTheDocument();
  });

  it("gives a plain count when every match is listed", async () => {
    vi.spyOn(libraryApi, "search").mockResolvedValue(searchResult([track(1)]));
    render(<Workspace query="forest" />);
    expect(await screen.findByText("1 match for “forest”")).toBeInTheDocument();
  });

  it("does not report a failed search as no matches", async () => {
    vi.spyOn(libraryApi, "search").mockRejectedValue(new Error("Search is unavailable."));
    render(<Workspace query="forest" />);
    expect(await screen.findByText("Search for “forest” failed")).toBeInTheDocument();
  });
});

describe("MusicWorkspace selection", () => {
  it("offers no bulk action after a search fails", async () => {
    const user = userEvent.setup();
    const search = vi
      .spyOn(libraryApi, "search")
      .mockResolvedValueOnce(searchResult([track(1), track(2)]))
      .mockRejectedValueOnce(new Error("Search is unavailable."))
      .mockResolvedValueOnce(searchResult([track(1), track(2)]));
    const view = render(<Workspace query="first" />);
    await user.click(await screen.findByLabelText("Select Track 1"));
    await user.click(screen.getByLabelText("Select Track 2"));
    expect(screen.getByText("2 of 2 selected")).toBeInTheDocument();

    view.rerender(<Workspace query="second" />);
    expect(await screen.findByText("Search is unavailable.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Delete" })).not.toBeInTheDocument();

    // The dropped ticks must not come back with the rows.
    view.rerender(<Workspace query="first" />);
    expect(await screen.findByLabelText("Select Track 1")).not.toBeChecked();
    expect(search).toHaveBeenCalledTimes(3);
  });

  it("offers no bulk action after a folder fails to load", async () => {
    const user = userEvent.setup();
    vi.spyOn(libraryApi, "tree")
      .mockResolvedValueOnce({ path: "", tracks: [track(1)] })
      .mockRejectedValueOnce(new Error("Folder is unavailable."));
    const view = render(<Workspace query="" />);
    await user.click(await screen.findByLabelText("Select Track 1"));
    expect(screen.getByRole("button", { name: "Delete" })).toBeInTheDocument();

    view.rerender(<Workspace query="" path="other" />);
    expect(await screen.findByText("Folder is unavailable.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Delete" })).not.toBeInTheDocument();
  });

  it("keeps ticks on rows that are still listed after a successful load", async () => {
    const user = userEvent.setup();
    vi.spyOn(libraryApi, "search")
      .mockResolvedValueOnce(searchResult([track(1), track(2)]))
      .mockResolvedValueOnce(searchResult([track(2), track(3)]));
    const view = render(<Workspace query="first" />);
    await user.click(await screen.findByLabelText("Select all"));

    view.rerender(<Workspace query="second" />);
    await waitFor(() => expect(screen.getByText("1 of 2 selected")).toBeInTheDocument());
    expect(screen.getByLabelText("Select Track 2")).toBeChecked();
  });
});
