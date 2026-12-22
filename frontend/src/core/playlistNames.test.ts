import { expect, it } from "vitest";

import { playlistsByName } from "./playlistNames";

it("resolves legacy names to the lowest id without conflating case", () => {
  const choices = [{ name: "Intro", id: 8 }, { name: "intro", id: 5 }, { name: "Intro", id: 2 }];
  expect(playlistsByName(choices)).toEqual([choices[2], choices[1]]);
  expect(playlistsByName([...choices].reverse())).toEqual([choices[2], choices[1]]);
});
