import { act, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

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
    leavePage: vi.fn(),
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
    handlers?.onOutsidePause();
    handlers?.onOutsidePlay();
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
  expect(send).toHaveBeenCalledTimes(5);
  expect(send).toHaveBeenCalledWith({ type: "ambient_skip_next", from_track_id: 7, position_epoch: 42 });
  expect(send).toHaveBeenCalledWith({ type: "interrupt_skip_next", from_track_id: 7, position_epoch: 42 });
  expect(send).toHaveBeenCalledWith({ type: "pause" });
  expect(send).toHaveBeenCalledWith({ type: "resume" });
  window.dispatchEvent(new Event("pagehide"));
  expect(playbackEngine.leavePage).toHaveBeenCalledOnce();
  act(() => usePlayerStore.setState({ state: playerState(3) }));
  send.mockClear();
  fire();
  expect(send).not.toHaveBeenCalled();
  send.mockRestore();
});

/** Lets the stubbed audio deliver its pending events. */
const settle = () => act(() => Promise.resolve());

function duckedInterrupt(state: PlayerState): PlayerState {
  return {
    ...state, position_epoch: 1,
    interrupt: {
      current_track_id: 9, queue: [], position_ms: 0, position_anchored_at: null,
      return_to_ambient: true, fade_in_ms: 0, fade_out_ms: 0, duck_to: 0.25,
    },
  };
}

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
  // Like a browser: pausing or starting changes `paused` at once and fires its
  // event a moment later, whoever asked for it.
  const media = () => {
    const audio = new Audio();
    let paused = true;
    const change = (next: boolean) => {
      if (paused === next) return;
      paused = next;
      queueMicrotask(() => audio.dispatchEvent(new Event(next ? "pause" : "play")));
    };
    Object.defineProperty(audio, "paused", { configurable: true, get: () => paused });
    audio.pause = vi.fn(() => { change(true); });
    audio.load = vi.fn();
    audio.play = vi.fn(() => { change(false); return Promise.resolve(); });
    document.body.append(audio);
    return audio;
  };
  const first = media();
  const second = media();
  const interrupt = media();
  const ended = vi.fn();
  const report = vi.fn();
  const outsidePause = vi.fn();
  const outsidePlay = vi.fn();
  engine.setAmbientElements(first, second);
  engine.setInterruptElement(interrupt);
  engine.setHandlers({
    onSkipNext: ended, onPositionReport: report, onInterruptSkipNext: vi.fn(),
    onOutsidePause: outsidePause, onOutsidePlay: outsidePlay,
  });
  const state = playerState(0);
  engine.applyState(state, true);
  return { engine, state, first, second, interrupt, ended, report, outsidePause, outsidePlay, ramps, frame };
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
    const ducked = duckedInterrupt(state);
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

describe("a pause or play from outside the app", () => {
  afterEach(() => {
    document.body.replaceChildren();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("goes to the room, which then decides what this speaker does", async () => {
    const { engine, state, first, outsidePause, outsidePlay } = await playingEngine();
    await settle();
    first.pause();
    await settle();
    expect(outsidePause).toHaveBeenCalledOnce();

    engine.applyState({ ...state, is_playing: false }, true);
    void first.play();
    await settle();
    expect(outsidePlay).toHaveBeenCalledOnce();
    expect(first.paused).toBe(true); // the room has not started yet

    engine.applyState(state, true);
    await settle();
    expect(first.paused).toBe(false);
    expect(outsidePause).toHaveBeenCalledOnce();
    expect(outsidePlay).toHaveBeenCalledOnce();
    engine.destroy();
  });

  it("keeps the last press when a pause and a play follow each other quickly", async () => {
    const { engine, state, first, outsidePause, outsidePlay } = await playingEngine();
    await settle();
    first.pause();
    await settle();
    void first.play();
    await settle();
    expect([outsidePause.mock.calls.length, outsidePlay.mock.calls.length]).toEqual([1, 1]);
    engine.applyState({ ...state, is_playing: false }, true);
    engine.applyState(state, true);
    await settle();
    expect(first.paused).toBe(false);
    expect([outsidePause.mock.calls.length, outsidePlay.mock.calls.length]).toEqual([1, 1]);
    engine.destroy();
  });

  it("is not confused with what the app and the browser do on their own", async () => {
    vi.useFakeTimers();
    const { engine, state, first, second, outsidePause, outsidePlay } = await playingEngine();
    await settle();
    // Pause and Play in the app, also when both land before the events do.
    engine.applyState({ ...state, is_playing: false }, true);
    await settle();
    engine.applyState(state, true);
    await settle();
    engine.applyState({ ...state, is_playing: false }, true);
    engine.applyState(state, true);
    await settle();
    // A crossfade, whose old channel stops when the fade is over.
    const next = {
      ...state, position_epoch: 1, crossfade_ms: 500,
      ambient: { ...state.ambient, current_track_id: 2 },
    };
    engine.applyState(next, true);
    await act(() => vi.advanceTimersByTimeAsync(600));
    expect([first.paused, second.paused]).toEqual([true, false]);
    // The browser restarting that old channel must not be heard or passed on.
    void first.play();
    await settle();
    expect(first.paused).toBe(true);
    // The end of a track also pauses the element.
    const atEnd = vi.spyOn(second, "ended", "get").mockReturnValue(true);
    second.pause();
    await settle();
    atEnd.mockReturnValue(false);
    engine.applyState({ ...next, position_epoch: 2 }, true);
    await settle();
    expect(second.paused).toBe(false);
    // Going to another page and coming Back: the browser stops the audio.
    engine.leavePage();
    second.pause();
    await settle();
    engine.applyState({ ...next, position_epoch: 2 }, true);
    await settle();
    expect(second.paused).toBe(false);
    // Switching the speaker off, then unmounting the player.
    engine.applyState({ ...next, position_epoch: 2 }, false);
    await settle();
    engine.applyState({ ...next, position_epoch: 2 }, true);
    await settle();
    document.body.replaceChildren();
    first.pause();
    second.pause();
    await settle();
    expect(outsidePause).not.toHaveBeenCalled();
    expect(outsidePlay).not.toHaveBeenCalled();
    engine.destroy();
  });

  it("brings back an interrupt that the browser paused", async () => {
    const { engine, state, first, interrupt, outsidePause } = await playingEngine();
    const ducked = duckedInterrupt(state);
    engine.applyState(ducked, true);
    await settle();
    first.pause();
    interrupt.pause();
    await settle();
    expect(outsidePause).toHaveBeenCalledOnce();
    engine.applyState({ ...ducked, is_playing: false }, true);
    engine.applyState(ducked, true);
    await settle();
    expect([first.paused, interrupt.paused]).toEqual([false, false]);
    engine.destroy();
  });
});
