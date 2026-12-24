/**
 * Playback engine driven by `PlayerState`.
 *
 * Channels:
 *
 *   ambient A  ┐                     ┌── effect chain ──┐
 *   ambient B  ┴── source nodes ─────┤                  ├── ambient master ── destination
 *                                     └── (passthrough) ─┘
 *
 *   interrupt  ── source ── interrupt master ── destination   (bypasses effects)
 *
 *   sfx        ── transient `<audio>` direct to default output (no AudioContext routing)
 *
 * Ambient audio is routed through a single `AudioContext` graph so active
 * preset effects can be applied. Interrupts and SFX bypass the chain — the
 * intent is "preset effects colour the background music; alerts and stings
 * play clean".
 *
 * The biggest risk with Web Audio is the autoplay-blocked failure mode: an
 * `AudioContext` starts `suspended` until a user gesture, and audio routed
 * through it is silently sunk until `ctx.resume()` resolves. We defend
 * against this by:
 *   1. Calling `unlock()` from every user-driven entry point (transport
 *      buttons, play actions, etc.) which `resume()`s the context.
 *   2. Calling `resume()` lazily inside `safePlay()` before each `play()`.
 *   3. Surfacing a one-time toast if the context is still suspended when
 *      we attempt playback.
 *
 * The effect chain is rebuilt whenever active presets change. Each effect
 * type maps to a small graph of native Web Audio nodes — see `buildEffect`.
 */

import { EQ_BAND_Q, normalizeEqBands } from "@/core/eq";
import { toast } from "@/core/toast";
import type { PlayerState, PresetEffect as EffectSpec, PresetManifest } from "@/core/types";

interface AmbientChannel {
  el: HTMLAudioElement;
  /** Per-channel gain node controlling crossfade. */
  gainNode: GainNode;
  /** MediaElementAudioSourceNode wrapping `el`. Browsers permit only one
   *  per element; we create it once and reuse. */
  source: MediaElementAudioSourceNode;
  /** Prevents old fade completions from pausing a reused element. */
  rampToken: number;
  /** Last URL the channel was loaded with. Tracked explicitly because
   *  `el.src` can be normalised by the browser (resolved against the
   *  document base, query params re-ordered, etc.), so an `endsWith`
   *  comparison is fragile. */
  loadedUrl: string | null;
}

interface InterruptChannel {
  el: HTMLAudioElement;
  gainNode: GainNode;
  source: MediaElementAudioSourceNode;
  rampToken: number;
  loadedUrl: string | null;
}

interface BuiltEffect {
  /** First node in the effect's graph — receives audio from upstream. */
  input: AudioNode;
  /** Last node in the effect's graph — feeds audio downstream. */
  output: AudioNode;
  /** Optional teardown (stop oscillators, etc.). */
  dispose?: () => void;
}

type Slot = "A" | "B";

const POSITION_REPORT_INTERVAL_MS = 1000;

/** Dead-band for APPLYING an epoch seek. Whether a seek happened is decided
 *  entirely by `position_epoch` (the server bumps it on every deliberate
 *  move); this only suppresses pointless micro-seeks when the element is
 *  already at the target — e.g. a duck-interrupt ending while ambient kept
 *  playing, where the server clock and the element agree to within ms. */
const SEEK_APPLY_EPSILON_MS = 300;

/** Minimum gap between two queue-advances. Stops a single track-end from
 *  being acted on twice when the `ended` event and the stall backstop race,
 *  and absorbs the round-trip before the next track's state arrives (during
 *  which the stalled element is still the current channel). Comfortably below
 *  the length of any real track so `loop: track` still re-advances. */
const ADVANCE_DEBOUNCE_MS = 2000;

/** How close to the end (seconds) the element must be before the stall
 *  backstop will consider advancing. Scoped tight so a mid-track buffer
 *  underrun is never mistaken for end-of-track. */
const END_STALL_WINDOW_S = 1.0;

/** Per-poll progress (seconds) below which playback counts as "not
 *  advancing". Generous enough to ignore sub-frame jitter. */
const END_STALL_EPSILON_S = 0.05;

function clamp01(v: number): number {
  return Math.max(0, Math.min(1, v));
}

/**
 * Decide whether a same-track state update should snap the locally-playing
 * element to the broadcast position.
 *
 * The server owns the playback clock and bumps `position_epoch` on every
 * deliberate move (seek / skip / loop restart / interrupt transition), so
 * "did a seek happen" is read straight off the protocol — no more inferring
 * it by comparing positions, which is what used to restart songs on
 * compatibility-mode devices whenever the volume changed. An unchanged epoch
 * NEVER seeks, no matter what the positions look like; a changed one seeks
 * unless the element already sits at the target (epsilon dead-band).
 *
 * `prevEpoch === null` means "first state this engine has seen since
 * (re)claiming the output role" — the track-change path positions the
 * element then, so it's not a seek.
 */
export function shouldApplyEpochSeek(args: {
  /** Epoch of the previous state this engine applied (null = none yet). */
  prevEpoch: number | null;
  /** Epoch of the incoming state. */
  epoch: number;
  /** The element's live `currentTime`, in ms. */
  elapsedMs: number;
  /** Server-broadcast position for the still-current track. */
  targetMs: number;
  epsilonMs: number;
}): boolean {
  const { prevEpoch, epoch, elapsedMs, targetMs, epsilonMs } = args;
  if (prevEpoch === null || epoch === prevEpoch) return false;
  if (Number.isFinite(elapsedMs) && Math.abs(targetMs - elapsedMs) <= epsilonMs) {
    return false; // already there — don't blip the audio for nothing
  }
  return true;
}

function numParam(
  effect: EffectSpec,
  key: string,
  fallback: number,
): number {
  const raw = effect[key];
  if (typeof raw === "number" && Number.isFinite(raw)) return raw;
  if (typeof raw === "string" && raw !== "") {
    const parsed = Number(raw);
    if (Number.isFinite(parsed)) return parsed;
  }
  return fallback;
}

function attachErrorLogger(label: string, el: HTMLAudioElement): void {
  el.addEventListener("error", () => {
    const err = el.error;
    if (err === null) return;
    const codeName = ["?", "ABORTED", "NETWORK", "DECODE", "SRC_NOT_SUPPORTED"][err.code] ?? "?";
    console.warn(`[playbackEngine] ${label} audio error`, {
      code: err.code,
      codeName,
      message: err.message,
      src: el.src,
    });
    toast.error(
      `Audio failed to load (${codeName})`,
      err.message || `${label} channel — check the file or the network`,
    );
  });
}

export class PlaybackEngine {
  private audioContext: AudioContext | null = null;

  private ambientA: AmbientChannel | null = null;
  private ambientB: AmbientChannel | null = null;
  private currentSlot: Slot = "A";

  private interrupt: InterruptChannel | null = null;

  /** Splitter feeding both ambient channels into the head of the effect
   *  chain. Created once when the AudioContext is built. */
  private effectChainHead: GainNode | null = null;
  /** Duck-control gain between the effect chain tail and `ambientMaster`.
   *  Stays at 1.0 in normal playback; ramps down to a partial level when
   *  an interrupt fires with `duck_to` set, so ambient music continues
   *  quietly under the interrupt instead of pausing. Device volume stays
   *  on `ambientMaster` so ducking and output level remain independent. */
  private ambientDuck: GainNode | null = null;
  /** Ambient output gain node, terminal before `destination`. */
  private ambientMaster: GainNode | null = null;
  /** Master interrupt gain node — bypasses the effect chain. */
  private interruptMaster: GainNode | null = null;

  /** Stable client_id used to select this output's canonical server volume. */
  private clientId = "";

  /** Currently inserted effect graphs. Disposed when presets change. */
  private installedEffects: BuiltEffect[] = [];

  // --- last-applied state, used to short-circuit no-op state changes -----
  private lastAmbientId: number | null = null;
  private lastInterruptId: number | null = null;
  private lastIsPlaying = false;
  private lastVolume = 1.0;
  private lastInterruptFadeOut = 0;
  private lastPresetSignature = "";
  /** One-shot guard for the autoplay-blocked guidance toast. Per-instance so
   *  a torn-down + re-created engine re-arms it; re-armed on each fresh user
   *  gesture in `unlock`. */
  private autoplayBlockedReported = false;
  /** `position_epoch` of the last state this engine applied while being the
   *  output, or null when it has none yet (fresh mount, just (re)claimed the
   *  output role). Seeks fire iff the incoming epoch differs — see
   *  `shouldApplyEpochSeek`. */
  private lastEpoch: number | null = null;
  /** `performance.now()` of the last queue-advance we triggered. Debounces
   *  the `ended` event against the stall backstop. */
  private lastAdvanceAt = -Infinity;
  /** `currentTime` (seconds) observed on the previous report tick while
   *  within the end-of-track window, or -1 when not armed. Lets the stall
   *  backstop require two consecutive no-progress polls before acting. */
  private endStallTime = -1;
  /** When non-null, an interrupt is currently ducking ambient (rather
   *  than pausing it). Records the target level so the un-duck path
   *  knows whether it has work to do on interrupt-end. */
  private currentDuckTo: number | null = null;
  private occurrence: {
    el: HTMLAudioElement;
    trackId: number;
    epoch: number;
    interrupt: boolean;
  } | null = null;

  /** Elements this engine has told to play. A pause or play that disagrees
   *  came from outside: a media key, a headset button, the system. */
  private readonly toldToPlay = new Set<HTMLAudioElement>();

  private isMyOutput = false;

  private crossfadeMs = 0;
  private crossfadeType: "linear" | "equal_power" | "cut" = "linear";

  private reportTimer: number | null = null;

  /** Automatic actions belong to the media occurrence that triggered them. */
  private onSkipNext: ((fromTrackId: number, epoch: number) => void) | null = null;
  private onInterruptSkipNext: ((fromTrackId: number, epoch: number) => void) | null = null;
  /** Reports the element position upstream, tagged with the track it belongs
   *  to so the server can drop a report that crossed a track change.
   *  Best-effort: the server clock ticks on its own, reports only correct drift. */
  private onPositionReport: ((ms: number, trackId: number, epoch: number) => void) | null = null;
  /** The browser paused or started the playing lane by itself. */
  private onOutsidePause: (() => void) | null = null;
  private onOutsidePlay: (() => void) | null = null;

  // ----- wiring -------------------------------------------------------

  setAmbientElements(a: HTMLAudioElement, b: HTMLAudioElement): void {
    const ctx = this.ensureAudioContext();
    if (ctx === null) {
      // Web Audio unavailable — bail; we can't drive ambient without a graph.
      console.warn("[playbackEngine] AudioContext unavailable; ambient muted");
      return;
    }
    // Idempotent re-entry. React StrictMode (dev) double-invokes the mounting
    // effect with the SAME <audio> elements; `createMediaElementSource` throws
    // if called twice on one element ("already connected"). Reuse the existing
    // source nodes. applyState binds the current media occurrence.
    if (this.ambientA?.el === a && this.ambientB?.el === b) {
      return;
    }
    // Browsers ignore `audio.volume` once a MediaElementAudioSourceNode is
    // attached on Firefox in some setups; we explicitly drive volume via
    // GainNodes from here on. Keep element volume at 1.0.
    a.volume = 1;
    b.volume = 1;
    const sourceA = ctx.createMediaElementSource(a);
    const sourceB = ctx.createMediaElementSource(b);
    const gainA = ctx.createGain();
    const gainB = ctx.createGain();
    gainA.gain.value = 1;
    gainB.gain.value = 0;
    sourceA.connect(gainA);
    sourceB.connect(gainB);
    if (this.effectChainHead !== null) {
      gainA.connect(this.effectChainHead);
      gainB.connect(this.effectChainHead);
    }
    this.ambientA = { el: a, gainNode: gainA, source: sourceA, rampToken: 0, loadedUrl: null };
    this.ambientB = { el: b, gainNode: gainB, source: sourceB, rampToken: 0, loadedUrl: null };
    attachErrorLogger("ambientA", a);
    attachErrorLogger("ambientB", b);
    this.watchOutsideControl(a);
    this.watchOutsideControl(b);
  }

  setInterruptElement(el: HTMLAudioElement): void {
    const ctx = this.ensureAudioContext();
    if (ctx === null) return;
    // Idempotent re-entry — see setAmbientElements. Inert in production.
    if (this.interrupt?.el === el) {
      return;
    }
    el.volume = 1;
    const source = ctx.createMediaElementSource(el);
    const gainNode = ctx.createGain();
    gainNode.gain.value = 0;
    source.connect(gainNode);
    if (this.interruptMaster !== null) {
      gainNode.connect(this.interruptMaster);
    }
    this.interrupt = { el, gainNode, source, rampToken: 0, loadedUrl: null };
    attachErrorLogger("interrupt", el);
    this.watchOutsideControl(el);
  }

  /** Pass on a pause or play that came from outside this engine. The element
   *  itself follows the room again once the server has answered. */
  private watchOutsideControl(el: HTMLAudioElement): void {
    el.addEventListener("pause", () => {
      if (!this.toldToPlay.has(el) || !el.paused) return;
      // The browser also pauses an element that ended or left the page.
      if (el.ended || !el.isConnected) return;
      this.toldToPlay.delete(el);
      if (this.occurrence?.el === el) this.onOutsidePause?.();
    });
    el.addEventListener("play", () => {
      if (this.toldToPlay.has(el) || el.paused) return;
      const isLane = this.occurrence?.el === el;
      // A paused room starts from its own state, on every output at once. The
      // browser can also restart a channel that has already faded out.
      if (isLane && this.lastIsPlaying) this.toldToPlay.add(el);
      else this.pauseElement(el);
      if (isLane) this.onOutsidePlay?.();
    });
  }

  /** The page is being left. A browser that keeps it for the Back button
   *  silences it and reports that pause on return; nobody asked for it. */
  leavePage(): void {
    this.toldToPlay.clear();
  }

  private pauseElement(el: HTMLAudioElement): void {
    this.toldToPlay.delete(el);
    el.pause();
  }

  setHandlers(handlers: {
    onSkipNext: (fromTrackId: number, epoch: number) => void;
    onInterruptSkipNext: (fromTrackId: number, epoch: number) => void;
    onPositionReport: (ms: number, trackId: number, epoch: number) => void;
    onOutsidePause: () => void;
    onOutsidePlay: () => void;
  }): void {
    this.onSkipNext = handlers.onSkipNext;
    this.onInterruptSkipNext = handlers.onInterruptSkipNext;
    this.onPositionReport = handlers.onPositionReport;
    this.onOutsidePause = handlers.onOutsidePause;
    this.onOutsidePlay = handlers.onOutsidePlay;
  }

  destroy(): void {
    if (this.reportTimer !== null) window.clearInterval(this.reportTimer);
    this.reportTimer = null;
    this.clearOccurrence();
    this.disposeEffects();
    // The engine survives destroy() under StrictMode (mount → destroy →
    // remount reuses this instance and its AudioContext). Restore the
    // passthrough and forget the preset fingerprint, or the remount's
    // setPresets() short-circuits on the unchanged signature and ambient
    // audio dead-ends into the disposed chain — silent playback.
    if (this.effectChainHead !== null && this.ambientDuck !== null) {
      this.effectChainHead.disconnect();
      this.effectChainHead.connect(this.ambientDuck);
    }
    this.lastPresetSignature = "";
  }

  /** Resume the AudioContext. Browsers require a user gesture before audio
   *  reaches the speakers; transport buttons / play actions should call
   *  this before their underlying state mutation. Idempotent. */
  unlock(): void {
    const ctx = this.audioContext;
    if (ctx === null || ctx.state === "running") return;
    void ctx
      .resume()
      .then(() => {
        // A fresh user gesture re-opened the audio path — re-arm the
        // autoplay-blocked guidance toast (the flag otherwise stays true for
        // the engine's lifetime, silencing every later block).
        this.autoplayBlockedReported = false;
      })
      .catch((err: unknown) => {
        console.warn("[playbackEngine] AudioContext resume failed", err);
      });
  }

  // ----- Web Audio graph construction --------------------------------

  private ensureAudioContext(): AudioContext | null {
    if (this.audioContext !== null) return this.audioContext;
    const Ctor = window.AudioContext ?? (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
    if (Ctor === undefined) return null;
    const ctx = new Ctor();
    this.audioContext = ctx;
    this.ambientMaster = ctx.createGain();
    this.interruptMaster = ctx.createGain();
    this.effectChainHead = ctx.createGain();
    this.ambientDuck = ctx.createGain();
    this.ambientMaster.gain.value = clamp01(this.lastVolume);
    this.interruptMaster.gain.value = clamp01(this.lastVolume);
    this.ambientDuck.gain.value = 1;
    this.ambientMaster.connect(ctx.destination);
    this.interruptMaster.connect(ctx.destination);
    this.ambientDuck.connect(this.ambientMaster);
    // No effects yet — passthrough head → duck → master.
    this.effectChainHead.connect(this.ambientDuck);
    ctx.addEventListener("statechange", () => {
      if (ctx.state === "suspended") {
        console.info("[playbackEngine] AudioContext suspended");
      }
    });
    return ctx;
  }

  // ----- preset / effect chain ---------------------------------------

  setPresets(presets: PresetManifest[]): void {
    const ctx = this.audioContext;
    if (
      ctx === null ||
      this.effectChainHead === null ||
      this.ambientDuck === null ||
      this.ambientMaster === null
    ) {
      return; // Web Audio not available or not wired yet — no-op.
    }
    // Cheap fingerprint so we can skip rebuilds when the active presets
    // didn't actually change. setPresets gets called on every state push.
    const signature = JSON.stringify(
      presets.map((p) => ({ id: p.id, effects: p.effects })),
    );
    if (signature === this.lastPresetSignature) return;
    this.lastPresetSignature = signature;

    // Tear down the current chain. We rebuild the head→…→duck path here;
    // duck→master and master→destination are stable, no need to touch.
    this.disposeEffects();
    this.effectChainHead.disconnect();

    // Flatten preset chains in declaration order — preset[0].effects then
    // preset[1].effects, etc. Skip unsupported effects; warn once per type.
    const flat: EffectSpec[] = [];
    for (const preset of presets) {
      for (const eff of preset.effects) {
        flat.push(eff);
      }
    }

    if (flat.length === 0) {
      // Empty chain — passthrough head → duck.
      this.effectChainHead.connect(this.ambientDuck);
      return;
    }

    let upstream: AudioNode = this.effectChainHead;
    for (const spec of flat) {
      const built = buildEffect(ctx, spec);
      if (built === null) continue;
      upstream.connect(built.input);
      upstream = built.output;
      this.installedEffects.push(built);
    }
    upstream.connect(this.ambientDuck);
  }

  private disposeEffects(): void {
    for (const eff of this.installedEffects) {
      try {
        eff.input.disconnect();
      } catch {
        /* already disconnected */
      }
      try {
        eff.output.disconnect();
      } catch {
        /* already disconnected */
      }
      eff.dispose?.();
    }
    this.installedEffects = [];
  }

  // ----- main state apply ---------------------------------------------

  applyState(state: PlayerState, isMyOutput: boolean): void {
    const wasMyOutput = this.isMyOutput;
    this.isMyOutput = isMyOutput;
    this.crossfadeMs = state.crossfade_ms;
    const t = state.crossfade_type;
    if (t === "linear" || t === "equal_power" || t === "cut") this.crossfadeType = t;

    // One absolute server-owned level per device; SFX read lastVolume and
    // scale with it too.
    const effective = clamp01(
      state.device_volumes[this.clientId] ?? state.default_device_volume,
    );
    if (effective !== this.lastVolume) {
      this.lastVolume = effective;
      this.applyMasterVolume();
    }

    if (!isMyOutput) {
      // Only do the heavy teardown on the actual ON → OFF transition.
      // (`silenceAll` is idempotent but `releaseOutput` calls `el.load()`
      // which is best avoided in the steady state.)
      if (wasMyOutput) {
        this.releaseOutput();
      }
      this.lastAmbientId = null;
      this.lastInterruptId = null;
      this.lastIsPlaying = false;
      this.lastEpoch = null;
      this.endStallTime = -1;
      return;
    }

    const newAmbientId = state.ambient.current_track_id ?? null;
    const newInterruptId = state.interrupt?.current_track_id ?? null;
    const newIsPlaying = state.is_playing;
    const prevAmbientId = this.lastAmbientId;
    const prevInterruptId = this.lastInterruptId;
    const epoch = state.position_epoch;
    const prevEpoch = this.lastEpoch;
    this.lastEpoch = epoch;
    if (prevEpoch !== epoch) {
      this.lastAdvanceAt = -Infinity;
      this.endStallTime = -1;
    }

    if (state.interrupt) {
      this.lastInterruptFadeOut = state.interrupt.fade_out_ms ?? 0;
    }

    if (newInterruptId !== this.lastInterruptId) {
      if (newInterruptId !== null) {
        const fadeIn = state.interrupt?.fade_in_ms ?? 0;
        const duckTo = state.interrupt?.duck_to ?? null;
        // position_ms is 0 on a fresh fire but real on a mid-interrupt
        // (re)join — a reconnected or re-claimed output starts where the
        // interrupt actually is.
        this.startInterrupt(newInterruptId, fadeIn, state.interrupt?.position_ms ?? 0);
        if (duckTo !== null) {
          // Cinematic mode: keep ambient playing, just lower its volume.
          this.duckAmbient(duckTo, fadeIn);
          this.currentDuckTo = duckTo;
        } else {
          // Legacy mode: ambient pauses for the duration of the interrupt.
          this.pauseAmbient();
          this.currentDuckTo = null;
        }
      } else if (this.lastInterruptFadeOut > 0) {
        this.fadeOutInterrupt(this.lastInterruptFadeOut);
        if (this.currentDuckTo !== null) {
          this.unduckAmbient(this.lastInterruptFadeOut);
          this.currentDuckTo = null;
        }
      } else {
        this.stopInterrupt();
        if (this.currentDuckTo !== null) {
          this.unduckAmbient(0);
          this.currentDuckTo = null;
        }
      }
      this.lastInterruptId = newInterruptId;
    }

    if (newInterruptId === null) {
      if (newAmbientId !== this.lastAmbientId) {
        if (newAmbientId === null) {
          this.stopAmbient();
        } else {
          // "cut" means an instantaneous switch — never take the crossfade
          // path (a cut with crossfade_ms>0 would otherwise hold the incoming
          // channel silent for the whole window and swallow the track's
          // lead-in, since ease() for "cut" stays at 0 until t===1).
          const useCrossfade =
            this.lastAmbientId !== null &&
            newIsPlaying &&
            this.crossfadeMs > 0 &&
            this.crossfadeType !== "cut";
          // position_ms is 0 on a natural advance but real on a mid-track
          // join (fresh page, output re-claim, reconnect) — start there.
          this.swapAmbient(
            newAmbientId,
            useCrossfade ? this.crossfadeMs : 0,
            state.ambient.position_ms,
          );
        }
        this.lastAmbientId = newAmbientId;
      }
    }
    // A ducking interrupt leaves ambient playing, so pause still reaches it.
    if (
      newIsPlaying !== this.lastIsPlaying &&
      (newInterruptId === null || this.currentDuckTo !== null)
    ) {
      if (newIsPlaying) this.resumeAmbient();
      else this.pauseAmbient();
    }

    // Same-track updates: seeks are protocol events now. The server bumps
    // position_epoch on every deliberate move and broadcasts materialized
    // (always-current) positions, so: epoch changed → snap the active lane;
    // epoch unchanged → never touch the element, whatever the numbers say.
    // This is what makes volume changes / queue edits / device joins
    // glitch-free (they don't bump the epoch), while scrub-bar seeks, cue
    // start offsets, loop restarts and interrupt ends (which do) land
    // everywhere at once.
    if (newInterruptId !== null && newInterruptId === prevInterruptId && state.interrupt) {
      const el = this.interrupt?.el;
      this.applyEpochSeek(el ?? null, prevEpoch, epoch, state.interrupt.position_ms);
      // Pausing the room does not stop an interrupt, but the browser can. Play
      // starts it again.
      const restart = prevEpoch !== epoch || (newIsPlaying && !this.lastIsPlaying);
      if (restart && el?.paused && !el.ended) this.safePlay("interrupt (restart)", el);
    } else if (
      newInterruptId === null &&
      newAmbientId !== null &&
      newAmbientId === prevAmbientId
    ) {
      const ch = this.currentChannel();
      this.applyEpochSeek(ch?.el ?? null, prevEpoch, epoch, state.ambient.position_ms);
      if (newIsPlaying && prevInterruptId === null && ch) {
        if (ch.el.ended) {
          // Our element finished this track but the server still shows it
          // playing — the `ended` skip never got through (dropped send,
          // reconnect). Re-fire the advance: it's idempotent server-side, so
          // a duplicate is harmless. NEVER call play() on an ended element
          // here — that would audibly restart the song from the top.
          if (prevEpoch === epoch) this.fireAmbientAdvance();
        } else if (ch.el.paused) {
          // Playing per the server, paused locally, and not ended: a loop
          // restart (the epoch seek above just rewound us) or a resume this
          // engine missed. Nudge playback.
          this.safePlay("ambient (resume nudge)", ch.el);
        }
      }
    }

    const trackId = newInterruptId ?? newAmbientId;
    const channel = newInterruptId !== null ? this.interrupt : this.currentChannel();
    if (trackId === null || !channel) {
      this.clearOccurrence();
    } else if (this.occurrence?.epoch !== epoch || this.occurrence.el !== channel.el ||
               this.occurrence.trackId !== trackId) {
      this.clearOccurrence();
      const occurrence = { el: channel.el, epoch, trackId, interrupt: newInterruptId !== null };
      this.occurrence = occurrence;
      channel.el.onended = () => {
        // A queued DOM event can also arrive on an element just reused for a seek.
        if (this.occurrence !== occurrence || !channel.el.ended || channel.el.seeking) return;
        if (occurrence.interrupt) this.onInterruptSkipNext?.(trackId, epoch);
        else if (this.lastIsPlaying) this.fireAmbientAdvance();
      };
    }
    this.lastIsPlaying = newIsPlaying;
    this.scheduleReports();
  }

  private applyEpochSeek(
    el: HTMLAudioElement | null,
    prevEpoch: number | null,
    epoch: number,
    targetMs: number,
  ): void {
    if (el === null) return;
    const elapsedMs = Number.isFinite(el.currentTime) ? el.currentTime * 1000 : NaN;
    if (
      !shouldApplyEpochSeek({
        prevEpoch,
        epoch,
        elapsedMs,
        targetMs,
        epsilonMs: SEEK_APPLY_EPSILON_MS,
      })
    ) {
      return;
    }
    el.currentTime = Math.max(0, targetMs / 1000);
  }

  /** Ramp the ambient duck gain to `toLevel` over `ms`. `toLevel` of 0.3
   * means ambient plays at 30% during an interrupt — combined with master
   * volume, you get a cinematic "background music" feel rather than a
   * hard pause. */
  private duckAmbient(toLevel: number, ms: number): void {
    this.rampDuck(clamp01(toLevel), ms);
  }

  /** Counterpart to `duckAmbient` — ramp back to 1.0 (no attenuation)
   * over `ms`. Called on interrupt-end if we were ducking. */
  private unduckAmbient(ms: number): void {
    this.rampDuck(1, ms);
  }

  private rampDuck(toLevel: number, ms: number): void {
    if (!this.ambientDuck) return;
    this.scheduleGain(this.ambientDuck, this.ambientDuck.gain.value, toLevel, ms);
  }

  // The audio clock runs independently of painting a visible tab. Use short
  // linear segments for the equal-power curve so a new ramp can interrupt it.
  private scheduleGain(node: GainNode, from: number, to: number, ms: number, equalPower = false): void {
    const gain = node.gain;
    const now = node.context.currentTime;
    gain.cancelScheduledValues(now);
    gain.setValueAtTime(clamp01(ms > 0 ? from : to), now);
    if (ms <= 0) return;
    const steps = equalPower ? 32 : 1;
    for (let i = 1; i <= steps; i++) {
      const t = i / steps;
      const angle = t * Math.PI / 2;
      const weight = equalPower ? (from > to ? 1 - Math.cos(angle) : Math.sin(angle)) : t;
      gain.linearRampToValueAtTime(clamp01(from + (to - from) * weight), now + t * ms / 1000);
    }
  }

  /** Surrender the active-output role: pause every channel and tear the
   * src off each <audio> so it stops audibly *and* so a subsequent re-claim
   * triggers a fresh load. Without the unload, a simple `pause()` would
   * leave the element with its old src — when we toggle back on, the
   * `loadInto` short-circuit (`src.endsWith(url)`) skips reload and
   * `safePlay` resumes from the same paused position, which manifests as
   * "toggle does nothing until refresh". */
  /** Tear the src off an <audio> channel so it stops audibly and a later
   *  re-claim triggers a fresh load (a bare `pause()` leaves the old src, and
   *  `loadInto`'s URL short-circuit would then skip the reload). */
  private unloadElement(ch: { el: HTMLAudioElement; loadedUrl: string | null }): void {
    this.pauseElement(ch.el);
    ch.el.removeAttribute("src");
    ch.el.load();
    ch.loadedUrl = null;
  }

  private clearOccurrence(): void {
    if (this.occurrence) this.occurrence.el.onended = null;
    this.occurrence = null;
  }

  private releaseOutput(): void {
    this.clearOccurrence();
    this.pauseAmbient();
    if (this.ambientA) this.unloadElement(this.ambientA);
    if (this.ambientB) this.unloadElement(this.ambientB);
    if (this.interrupt) {
      this.unloadElement(this.interrupt);
      this.setGainNow(this.interrupt, 0);
    }
    // Cancel any in-flight duck ramp and reset the duck gain so a
    // subsequent re-claim doesn't start with ambient at 30%.
    this.rampDuck(1, 0);
    this.currentDuckTo = null;
    this.lastEpoch = null;
    this.endStallTime = -1;
  }

  // ----- SFX ---------------------------------------------------------

  fireSfx(streamUrl: string, volume: number): void {
    if (!this.isMyOutput) return;
    // Transient one-shot: route directly via element.volume so a flood of
    // SFX events doesn't pollute the long-lived effect graph.
    const el = new Audio();
    el.src = streamUrl;
    el.volume = clamp01(volume) * clamp01(this.lastVolume);
    attachErrorLogger("sfx", el);
    el.addEventListener("ended", () => {
      el.removeAttribute("src");
    });
    void el.play().catch((err: DOMException) => {
      if (err.name === "AbortError") return;
      console.warn("[playbackEngine] sfx play rejected", err.message);
    });
  }

  // ----- volume / master gain -----------------------------------------

  /** Tell the engine this browser's client_id so it can apply this device's
   *  canonical per-device software volume. Idempotent; safe to call on every mount. */
  setClientId(id: string): void {
    this.clientId = id;
  }

  private applyMasterVolume(): void {
    const v = clamp01(this.lastVolume);
    if (this.ambientMaster) this.ambientMaster.gain.value = v;
    if (this.interruptMaster) this.interruptMaster.gain.value = v;
  }

  // ----- ambient ------------------------------------------------------

  private currentChannel(): AmbientChannel | null {
    return this.currentSlot === "A" ? this.ambientA : this.ambientB;
  }
  private otherChannel(): AmbientChannel | null {
    return this.currentSlot === "A" ? this.ambientB : this.ambientA;
  }

  private loadInto(ch: AmbientChannel, streamUrl: string): void {
    this.pauseElement(ch.el);
    if (ch.loadedUrl !== streamUrl) {
      ch.el.src = streamUrl;
      ch.el.load();
      ch.loadedUrl = streamUrl;
    }
  }

  /** Put an element at `startS`, tolerating the no-op case. Explicit even
   *  for 0 because `loadInto` short-circuits a same-URL reload (a repeat-
   *  queue A↔B wrap): the reused element still sits at its OLD position —
   *  near the end of the track — and would otherwise resume there and
   *  immediately re-fire `ended`. */
  private positionElement(el: HTMLAudioElement, startS: number): void {
    const cur = el.currentTime;
    if (Number.isFinite(cur) && Math.abs(cur - startS) * 1000 <= SEEK_APPLY_EPSILON_MS) {
      return;
    }
    el.currentTime = startS;
  }

  private swapAmbient(trackId: number, crossfadeMs: number, startAtMs = 0): void {
    const url = `/api/library/tracks/${trackId}/stream`;
    const current = this.currentChannel();
    const other = this.otherChannel();
    if (!current || !other) return;

    // Disarm the stall backstop for the incoming track.
    this.endStallTime = -1;

    // Where the incoming track starts: the server clock — 0 on a natural
    // advance, the real position on a mid-track join (fresh page, output
    // re-claim, reconnect). Setting currentTime before metadata is loaded is
    // spec'd as the default start position — applied once duration is known.
    const startS = startAtMs > SEEK_APPLY_EPSILON_MS ? startAtMs / 1000 : 0;

    if (crossfadeMs <= 0) {
      this.loadInto(current, url);
      this.positionElement(current.el, startS);
      this.setGainNow(current, 1);
      this.setGainNow(other, 0);
      if (this.lastIsPlaying) this.safePlay("ambient", current.el);
      return;
    }

    this.loadInto(other, url);
    this.positionElement(other.el, startS);
    this.safePlay("ambient (incoming)", other.el);
    this.rampGain(current, current.gainNode.gain.value, 0, crossfadeMs, () => {
      this.pauseElement(current.el);
    });
    this.rampGain(other, 0, 1, crossfadeMs);
    this.currentSlot = this.currentSlot === "A" ? "B" : "A";
  }

  private resumeAmbient(): void {
    const ch = this.currentChannel();
    if (ch) this.safePlay("ambient", ch.el);
  }

  private pauseAmbient(): void {
    if (this.ambientA) this.pauseElement(this.ambientA.el);
    if (this.ambientB) this.pauseElement(this.ambientB.el);
  }

  private stopAmbient(): void {
    this.pauseAmbient();
    if (this.ambientA) this.unloadElement(this.ambientA);
    if (this.ambientB) this.unloadElement(this.ambientB);
    this.endStallTime = -1;
  }

  private setGainNow(ch: AmbientChannel, value: number): void {
    ch.rampToken += 1;
    this.scheduleGain(ch.gainNode, value, value, 0);
  }

  private rampGain(
    ch: AmbientChannel,
    from: number,
    to: number,
    ms: number,
    onDone?: () => void,
  ): void {
    ch.rampToken += 1;
    const myToken = ch.rampToken;
    this.scheduleGain(ch.gainNode, from, to, ms, ch !== this.interrupt && this.crossfadeType === "equal_power");
    if (!onDone) return;
    if (ms <= 0) onDone();
    else window.setTimeout(() => {
      if (ch.rampToken === myToken) onDone();
    }, ms);
  }

  // ----- interrupt ----------------------------------------------------

  private startInterrupt(trackId: number, fadeInMs: number, startAtMs = 0): void {
    if (!this.interrupt) return;
    const url = `/api/library/tracks/${trackId}/stream`;
    if (this.interrupt.loadedUrl !== url) {
      this.interrupt.el.src = url;
      this.interrupt.el.load();
      this.interrupt.loadedUrl = url;
    }
    // 0 on a fresh fire (also covers re-firing the same still-loaded track
    // mid-fade-out — restart from the top), real on a mid-interrupt (re)join.
    this.positionElement(
      this.interrupt.el,
      startAtMs > SEEK_APPLY_EPSILON_MS ? startAtMs / 1000 : 0,
    );
    this.rampGain(this.interrupt, 0, 1, fadeInMs);
    this.safePlay("interrupt", this.interrupt.el);
  }

  private fadeOutInterrupt(ms: number): void {
    if (!this.interrupt) return;
    const from = this.interrupt.gainNode.gain.value;
    this.rampGain(this.interrupt, from, 0, ms, () => this.stopInterrupt());
  }

  private stopInterrupt(): void {
    if (this.interrupt) {
      this.unloadElement(this.interrupt);
      this.setGainNow(this.interrupt, 0);
    }
    if (this.lastIsPlaying) {
      const ch = this.currentChannel();
      if (ch) this.safePlay("ambient", ch.el);
    }
  }

  /** play() wrapper that ensures the AudioContext is running before
   *  attempting playback, surfaces autoplay errors via toast, and is safe
   *  to call repeatedly. */
  private safePlay(label: string, el: HTMLAudioElement): void {
    if (!el.src) return;
    const ctx = this.audioContext;
    const startPlay = () => {
      this.toldToPlay.add(el);
      void el
        .play()
        .then(() => {
          console.info(`[playbackEngine] ${label} play OK`, {
            src: el.src,
          });
        })
        .catch((err: DOMException) => {
          console.warn(`[playbackEngine] ${label} play rejected`, {
            name: err.name,
            message: err.message,
            ctxState: ctx?.state ?? "no-ctx",
          });
          if (err.name === "NotAllowedError") {
            if (!this.autoplayBlockedReported) {
              this.autoplayBlockedReported = true;
              toast.error(
                "Browser blocked playback",
                "Click anywhere on the page once, then press Play again.",
              );
            }
          } else if (err.name !== "AbortError") {
            toast.error(`Playback failed (${err.name})`, err.message);
          }
        });
    };
    if (ctx !== null && ctx.state !== "running") {
      void ctx
        .resume()
        .catch(() => undefined)
        .finally(startPlay);
    } else {
      startPlay();
    }
  }

  // ----- position reports --------------------------------------------

  private scheduleReports(): void {
    if (this.reportTimer !== null) return;
    this.reportTimer = window.setInterval(() => {
      if (!this.isMyOutput || (!this.lastIsPlaying && !this.occurrence?.interrupt)) return;
      // Backstop for browsers that don't reliably fire `ended` (older smart
      // TVs / WebViews): if playback has stalled at the tail, advance the
      // queue ourselves rather than waiting for an event that isn't coming.
      this.maybeAdvanceAtEnd();
      // Best-effort drift correction for the server clock; a send that gets
      // dropped mid-reconnect costs nothing (the clock ticks server-side).
      this.sendPositionReport();
    }, POSITION_REPORT_INTERVAL_MS);
  }

  private sendPositionReport(): void {
    if (!this.onPositionReport) return;
    const current = this.occurrence;
    if (!current || current.el.seeking || current.el.ended) return;
    const ms = current.el.currentTime * 1000;
    if (!Number.isFinite(ms) || ms < 0) return;
    this.onPositionReport(Math.floor(ms), current.trackId, current.epoch);
  }

  /** End backstop. Fires a queue-advance when the current ambient element is
   *  done but the queue hasn't moved: either the element says it ended and the
   *  event or its message got lost, or a flaky browser stops at the tail
   *  without ending. The tail case requires two consecutive no-progress polls
   *  inside the end window, so healthy playback (which is still advancing right
   *  up to the real `ended`) never trips it and never loses its final second. */
  private maybeAdvanceAtEnd(): void {
    if (this.lastInterruptId !== null) {
      this.endStallTime = -1;
      return; // interrupts run their own end handling
    }
    const ch = this.currentChannel();
    const el = ch?.el;
    if (el?.ended) {
      // Checked before `paused`: an element that played to its end is both.
      this.endStallTime = -1;
      this.fireAmbientAdvance();
      return;
    }
    if (!el || el.paused) {
      this.endStallTime = -1;
      return;
    }
    const dur = el.duration;
    const now = el.currentTime;
    if (!Number.isFinite(dur) || dur <= 0 || !Number.isFinite(now)) {
      this.endStallTime = -1;
      return; // unknown duration → can't tell the tail from the middle
    }
    if (dur - now > END_STALL_WINDOW_S) {
      this.endStallTime = -1;
      return; // not near the end
    }
    if (this.endStallTime >= 0 && now <= this.endStallTime + END_STALL_EPSILON_S) {
      // Near the end and not advancing since the previous poll → stalled.
      this.endStallTime = -1;
      this.fireAmbientAdvance();
      return;
    }
    this.endStallTime = now; // arm: re-check on the next poll
  }

  /** Single funnel for advancing the ambient queue. Debounced locally so the
   *  `ended` event and the stall backstop can't spam; carries the finished
   *  track's id so the server can drop it if the lane already advanced (a
   *  second output, the server-side advancer). */
  private fireAmbientAdvance(): void {
    const current = this.occurrence;
    if (!current || current.interrupt || current.el.seeking) return;
    const now = performance.now();
    if (now - this.lastAdvanceAt < ADVANCE_DEBOUNCE_MS) return;
    this.lastAdvanceAt = now;
    this.onSkipNext?.(current.trackId, current.epoch);
  }

  /** Send one immediate position report for whichever lane is playing, so the
   *  server's position_ms reflects where we truly were instead of the last 1s
   *  interval report. Called by the footer Speakers toggle the instant the
   *  operator turns THIS device's output off — while it's still an active
   *  output, before the element is torn down and before `set_active_outputs`
   *  drops it — so the next off→on reclaim resumes accurately instead of
   *  snapping back to the stale last report. Gated on active-output + playing
   *  so a stray call (guest, a device that isn't an output, a paused lane) is
   *  a silent no-op rather than a report the server would reject. */
  flushPositionReport(): void {
    if (!this.isMyOutput || (!this.lastIsPlaying && !this.occurrence?.interrupt)) return;
    this.sendPositionReport();
  }

  // ----- diagnostics -------------------------------------------------

  getDiagnostics(): {
    isMyOutput: boolean;
    masterVolume: number;
    currentSlot: Slot;
    lastIsPlaying: boolean;
    lastAmbientId: number | null;
    lastInterruptId: number | null;
    audioContextState: string;
    activeEffectCount: number;
    channels: {
      label: string;
      gain: number;
      paused: boolean;
      muted: boolean;
      volume: number;
      readyState: number;
      networkState: number;
      currentTime: number;
      duration: number;
      src: string;
      errorCode: number | null;
    }[];
  } {
    const snapAmbient = (label: string, ch: AmbientChannel | null) =>
      ch === null
        ? null
        : {
            label,
            gain: ch.gainNode.gain.value,
            paused: ch.el.paused,
            muted: ch.el.muted,
            volume: ch.el.volume,
            readyState: ch.el.readyState,
            networkState: ch.el.networkState,
            currentTime: ch.el.currentTime,
            duration: ch.el.duration,
            src: ch.el.src,
            errorCode: ch.el.error?.code ?? null,
          };
    const interrupt =
      this.interrupt === null
        ? null
        : {
            label: "interrupt",
            gain: this.interrupt.gainNode.gain.value,
            paused: this.interrupt.el.paused,
            muted: this.interrupt.el.muted,
            volume: this.interrupt.el.volume,
            readyState: this.interrupt.el.readyState,
            networkState: this.interrupt.el.networkState,
            currentTime: this.interrupt.el.currentTime,
            duration: this.interrupt.el.duration,
            src: this.interrupt.el.src,
            errorCode: this.interrupt.el.error?.code ?? null,
          };
    return {
      isMyOutput: this.isMyOutput,
      masterVolume: this.lastVolume,
      currentSlot: this.currentSlot,
      lastIsPlaying: this.lastIsPlaying,
      lastAmbientId: this.lastAmbientId,
      lastInterruptId: this.lastInterruptId,
      audioContextState: this.audioContext?.state ?? "none",
      activeEffectCount: this.installedEffects.length,
      channels: [
        snapAmbient("ambientA", this.ambientA),
        snapAmbient("ambientB", this.ambientB),
        interrupt,
      ].filter((x): x is NonNullable<typeof x> => x !== null),
    };
  }

}

// ----- effect builders -----------------------------------------------

const _warnedUnsupportedEffectTypes = new Set<string>();

function buildEffect(ctx: AudioContext, spec: EffectSpec): BuiltEffect | null {
  switch (spec.type) {
    case "eq":
      return buildGraphicEq(ctx, spec);
    case "lowpass":
    case "highpass":
    case "bandpass":
      return buildBiquad(ctx, spec, spec.type);
    case "delay":
      return buildDelay(ctx, spec);
    case "distortion":
      return buildDistortion(ctx, spec);
    case "tremolo":
      return buildTremolo(ctx, spec);
    case "reverb":
      return buildReverb(ctx, spec);
    case "pitch_shift":
      // Web Audio has no native pitch shifter and a third-party node would
      // double the bundle. Skip silently — the docs in PresetsView call
      // this out so users aren't surprised.
      return null;
    default:
      if (!_warnedUnsupportedEffectTypes.has(spec.type)) {
        _warnedUnsupportedEffectTypes.add(spec.type);
        console.warn(`[playbackEngine] unsupported effect type '${spec.type}' — skipped`);
      }
      return null;
  }
}

function buildGraphicEq(ctx: AudioContext, spec: EffectSpec): BuiltEffect {
  // A series of one-octave peaking filters at the canonical band frequencies.
  // The band gains come straight off the editor's faders; the same frequency +
  // Q live in `core/eq.ts` so the editor's response curve matches this graph.
  const bands = normalizeEqBands(spec.bands);
  const input = ctx.createGain();
  let node: AudioNode = input;
  for (const band of bands) {
    const filter = ctx.createBiquadFilter();
    filter.type = "peaking";
    filter.frequency.value = band.frequency;
    filter.Q.value = EQ_BAND_Q;
    filter.gain.value = band.gain;
    node.connect(filter);
    node = filter;
  }
  const output = ctx.createGain();
  node.connect(output);
  return { input, output };
}

function buildBiquad(
  ctx: AudioContext,
  spec: EffectSpec,
  kind: "lowpass" | "highpass" | "bandpass",
): BuiltEffect {
  const node = ctx.createBiquadFilter();
  node.type = kind;
  node.frequency.value = numParam(spec, "frequency", kind === "lowpass" ? 800 : kind === "highpass" ? 200 : 1000);
  node.Q.value = numParam(spec, "q", 0.7);
  return { input: node, output: node };
}

function buildDelay(ctx: AudioContext, spec: EffectSpec): BuiltEffect {
  const time = Math.max(0, Math.min(numParam(spec, "time", 0.25), 5));
  const feedback = clamp01(numParam(spec, "feedback", 0.3));
  const wet = clamp01(numParam(spec, "wet", 0.4));

  const inputNode = ctx.createGain();
  const outputNode = ctx.createGain();
  const delay = ctx.createDelay(5);
  const fb = ctx.createGain();
  const wetGain = ctx.createGain();
  const dryGain = ctx.createGain();

  delay.delayTime.value = time;
  fb.gain.value = feedback;
  wetGain.gain.value = wet;
  dryGain.gain.value = 1;

  inputNode.connect(dryGain);
  inputNode.connect(delay);
  delay.connect(fb);
  fb.connect(delay);
  delay.connect(wetGain);
  wetGain.connect(outputNode);
  dryGain.connect(outputNode);

  return { input: inputNode, output: outputNode };
}

function buildDistortion(ctx: AudioContext, spec: EffectSpec): BuiltEffect {
  const amount = Math.max(0, numParam(spec, "amount", 50));
  const node = ctx.createWaveShaper();
  // WaveShaperNode.curve narrowed to Float32Array<ArrayBuffer> in newer TS
  // libs. Constructing in-place from an ArrayBuffer keeps the type happy
  // without resorting to a cast.
  const n = 4096;
  const curve = new Float32Array(new ArrayBuffer(n * 4));
  const deg = Math.PI / 180;
  for (let i = 0; i < n; i++) {
    const x = (i * 2) / n - 1;
    curve[i] = ((3 + amount) * x * 20 * deg) / (Math.PI + amount * Math.abs(x));
  }
  node.curve = curve;
  node.oversample = "4x";
  return { input: node, output: node };
}

function buildTremolo(ctx: AudioContext, spec: EffectSpec): BuiltEffect {
  const rate = Math.max(0.01, numParam(spec, "rate", 5));
  const depth = clamp01(numParam(spec, "depth", 0.5));

  const gainNode = ctx.createGain();
  gainNode.gain.value = 1 - depth / 2;

  const lfo = ctx.createOscillator();
  lfo.frequency.value = rate;
  const lfoGain = ctx.createGain();
  lfoGain.gain.value = depth / 2;
  lfo.connect(lfoGain);
  lfoGain.connect(gainNode.gain);
  lfo.start();

  return {
    input: gainNode,
    output: gainNode,
    dispose: () => {
      try {
        lfo.stop();
      } catch {
        /* already stopped */
      }
    },
  };
}

function buildReverb(ctx: AudioContext, spec: EffectSpec): BuiltEffect {
  const decay = Math.max(0.05, numParam(spec, "decay", 2));
  const wet = clamp01(numParam(spec, "wet", 0.4));

  const inputNode = ctx.createGain();
  const outputNode = ctx.createGain();
  const convolver = ctx.createConvolver();
  convolver.buffer = makeReverbIR(ctx, decay);

  const wetGain = ctx.createGain();
  const dryGain = ctx.createGain();
  wetGain.gain.value = wet;
  dryGain.gain.value = 1;

  inputNode.connect(dryGain);
  dryGain.connect(outputNode);
  inputNode.connect(convolver);
  convolver.connect(wetGain);
  wetGain.connect(outputNode);

  return { input: inputNode, output: outputNode };
}

function makeReverbIR(ctx: AudioContext, decay: number): AudioBuffer {
  const sampleRate = ctx.sampleRate;
  const length = Math.max(1, Math.floor(sampleRate * decay));
  const buffer = ctx.createBuffer(2, length, sampleRate);
  for (let ch = 0; ch < 2; ch++) {
    const data = buffer.getChannelData(ch);
    for (let i = 0; i < length; i++) {
      const t = i / length;
      data[i] = (Math.random() * 2 - 1) * Math.pow(1 - t, 2);
    }
  }
  return buffer;
}

export const playbackEngine = new PlaybackEngine();
