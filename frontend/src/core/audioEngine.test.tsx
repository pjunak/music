import { act, render, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { presetsApi } from "@/core/api";
import type * as ApiModule from "@/core/api";
import { AudioEngine } from "@/core/audioEngine";
import { useAuthStore } from "@/core/auth";
import { playbackEngine } from "@/core/playbackEngine";
import type * as PlaybackModule from "@/core/playbackEngine";
import { wsClient } from "@/core/ws";
import { usePlayerStore } from "@/core/playerStore";
import type { PlayerState, PresetManifest } from "@/core/types";

vi.mock("@/core/api", async (importOriginal) => {
  const actual = await importOriginal<typeof ApiModule>();
  return {
    ...actual,
    presetsApi: { list: vi.fn() },
  };
});

vi.mock("@/core/playbackEngine", () => ({
  playbackEngine: {
    applyState: vi.fn(),
    destroy: vi.fn(),
    fireSfx: vi.fn(),
    setAmbientElements: vi.fn(),
    setClientId: vi.fn(),
    setHandlers: vi.fn(),
    setInterruptElement: vi.fn(),
    setPresets: vi.fn(),
    unlock: vi.fn(),
  },
}));

const preset: PresetManifest = {
  id: "cave",
  name: "Cave",
  description: null,
  crossfade_ms: null,
  effects: [{ type: "lowpass", frequency: 800 }],
};

function playerState(presetRevision: number): PlayerState {
  return {
    revision: presetRevision + 1,
    position_epoch: 0,
    is_playing: true,
    active_mode_id: "dnd",
    active_output_device_ids: [],
    multiple_outputs: false,
    default_device_volume: 1,
    device_volumes: {},
    active_soundboard_id: null,
    active_preset_ids: ["cave"],
    preset_revision: presetRevision,
    crossfade_ms: 0,
    crossfade_type: "linear",
    ambient: {
      current_track_id: 1,
      queue: [],
      history: [],
      position_ms: 0,
      position_anchored_at: null,
      loop: "off",
      shuffle: "off",
      source_playlist_id: null,
    },
    interrupt: null,
    looping_sfx: [],
    last_position_report: null,
    connected_devices: [],
  };
}

describe("AudioEngine preset cache", () => {
  beforeEach(() => {
    vi.mocked(presetsApi.list).mockReset().mockResolvedValue([preset]);
    usePlayerStore.setState({ state: null, myDeviceId: null });
  });

  it("refetches active manifests when preset_revision changes", async () => {
    render(<AudioEngine />);

    act(() => usePlayerStore.setState({ state: playerState(1) }));
    await waitFor(() => expect(presetsApi.list).toHaveBeenCalledTimes(1));

    act(() => usePlayerStore.setState({ state: playerState(2) }));
    await waitFor(() => expect(presetsApi.list).toHaveBeenCalledTimes(2));
  });
});

it("keeps local guest audio quiet on the wire and qualifies active output actions", () => {
  const send = vi.spyOn(wsClient, "send").mockReturnValue(true);
  render(<AudioEngine />);
  const handlers = vi.mocked(playbackEngine.setHandlers).mock.lastCall?.[0];
  if (!handlers) throw new Error("Missing audio callbacks");
  function fire() {
    handlers?.onPositionReport(321, 7, 42);
    handlers?.onSkipNext(7, 42);
    handlers?.onInterruptSkipNext(7, 42);
  }
  act(() => {
    useAuthStore.setState({ status: "anonymous" });
    usePlayerStore.setState({ myDeviceId: "tv", state: playerState(1) });
  });
  fire();
  expect(send).not.toHaveBeenCalled();
  act(() => usePlayerStore.setState({ state: { ...playerState(2), active_output_device_ids: ["tv"] } }));
  fire();
  expect(send).toHaveBeenCalledExactlyOnceWith({ type: "position_report", position_ms: 321, track_id: 7, position_epoch: 42 });
  act(() => useAuthStore.setState({ status: "authenticated" }));
  send.mockClear();
  fire();
  expect(send).toHaveBeenCalledTimes(3);
  expect(send).toHaveBeenCalledWith({ type: "ambient_skip_next", from_track_id: 7, position_epoch: 42 });
  expect(send).toHaveBeenCalledWith({ type: "interrupt_skip_next", from_track_id: 7, position_epoch: 42 });
  act(() => usePlayerStore.setState({ state: playerState(3) }));
  send.mockClear();
  fire();
  expect(send).not.toHaveBeenCalled();
  send.mockRestore();
});

/** The real engine on stubbed audio, playing track 1 as this device's output. */
async function playingEngine() {
  const { PlaybackEngine } = await vi.importActual<typeof PlaybackModule>("./playbackEngine");
  const engine = new PlaybackEngine();
  const ramps = vi.fn();
  const frame = vi.fn();
  class AudioGraph {
    state = "running";
    currentTime = 20;
    addEventListener = vi.fn();
    createMediaElementSource() { return { connect: vi.fn() }; }
    createGain() {
      return {
        context: this, connect: vi.fn(), disconnect: vi.fn(),
        gain: { value: 1, setValueAtTime: vi.fn(), cancelScheduledValues: vi.fn(), linearRampToValueAtTime: ramps },
      };
    }
  }
  vi.stubGlobal("AudioContext", AudioGraph);
  vi.stubGlobal("requestAnimationFrame", frame);
  const media = () => {
    const audio = new Audio();
    audio.pause = vi.fn();
    audio.load = vi.fn();
    audio.play = vi.fn().mockResolvedValue(undefined);
    return audio;
  };
  const first = media();
  const ended = vi.fn();
  const report = vi.fn();
  engine.setAmbientElements(first, media());
  engine.setInterruptElement(media());
  engine.setHandlers({ onSkipNext: ended, onPositionReport: report, onInterruptSkipNext: vi.fn() });
  const state = playerState(0);
  engine.applyState(state, true);
  return { engine, state, first, ended, report, ramps, frame };
}

it("discards a delayed end on a reused element and schedules audio without frames", async () => {
  const { engine, state, first, ended, report, ramps, frame } = await playingEngine();
  try {
    const stale = first.onended;
    engine.applyState({ ...state, position_epoch: 1 }, true);
    first.currentTime = 3;
    engine.flushPositionReport();
    expect(report).toHaveBeenCalledWith(3000, 1, 1);
    Object.defineProperty(first, "ended", { value: true });
    stale?.call(first, new Event("ended"));
    expect(ended).not.toHaveBeenCalled();
    first.dispatchEvent(new Event("ended"));
    expect(ended).toHaveBeenCalledExactlyOnceWith(1, 1);
    engine.applyState({
      ...state, position_epoch: 2, crossfade_ms: 500,
      ambient: { ...state.ambient, current_track_id: 2 },
    }, true);
    expect(ramps).toHaveBeenCalledWith(0, 20.5);
    expect(ramps).toHaveBeenCalledWith(1, 20.5);
    expect(frame).not.toHaveBeenCalled();
  } finally {
    engine.destroy();
    vi.unstubAllGlobals();
  }
});

it("advances an ended track whose end event never arrived", async () => {
  vi.useFakeTimers();
  const { engine, state, first, ended } = await playingEngine();
  const paused = vi.spyOn(first, "paused", "get").mockReturnValue(true);
  const atEnd = vi.spyOn(first, "ended", "get").mockReturnValue(false);
  try {
    // Paused mid-track is not the end.
    vi.advanceTimersByTime(20_000);
    expect(ended).not.toHaveBeenCalled();
    // At its end a browser reports the element as ended and paused alike.
    atEnd.mockReturnValue(true);
    vi.advanceTimersByTime(20_000);
    expect(ended).toHaveBeenCalledWith(1, 0);
    // The next track clears the element, so nothing skips it.
    paused.mockReturnValue(false);
    atEnd.mockReturnValue(false);
    engine.applyState({
      ...state, position_epoch: 1,
      ambient: { ...state.ambient, current_track_id: 2 },
    }, true);
    ended.mockClear();
    vi.advanceTimersByTime(20_000);
    expect(ended).not.toHaveBeenCalled();
  } finally {
    engine.destroy();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  }
});

it("pauses and resumes the music under a ducked interrupt", async () => {
  const { engine, state, first } = await playingEngine();
  try {
    const ducked: PlayerState = {
      ...state, position_epoch: 1,
      interrupt: {
        current_track_id: 9, queue: [], position_ms: 0, position_anchored_at: null,
        return_to_ambient: true, fade_in_ms: 0, fade_out_ms: 0, duck_to: 0.25,
      },
    };
    engine.applyState(ducked, true);
    vi.mocked(first.pause).mockClear();
    vi.mocked(first.play).mockClear();
    engine.applyState({ ...ducked, is_playing: false }, true);
    expect(first.pause).toHaveBeenCalled();
    expect(first.play).not.toHaveBeenCalled();
    engine.applyState(ducked, true);
    expect(first.play).toHaveBeenCalled();
  } finally {
    engine.destroy();
    vi.unstubAllGlobals();
  }
});
