# Output clients — make anything an audio output

This player is built so that **being an audio output is decoupled from running the
web app**. The server is the single source of truth for *what should be playing right
now* (current track, position, play/pause, volume); any client just **reconciles** to
that and renders the audio however it likes.

That means another project, a web page, or a tiny headless box plugged into a speaker
can act as an output **with no special server setup and no login** — the protocol below
already works today against an unmodified server.

- Want a ready-made appliance? Use the reference client in [`headless/`](headless/) — a
  small Rust binary you run on any Linux box (a Pi, an old x86 stick, the dnd-table
  machine) to turn a speaker into an output.
- Want to bake on/off + volume into your own project? Implement the ~30-line protocol
  below. A copy-paste browser example is included.

---

## The model in one paragraph

The authenticated Assistant provider-management API is separate from this output protocol.
Its September 2026 revision adds provider model profiles, reasoning effort values, and model-test
request/usage diagnostics. Legacy `enabled`/`disabled` thinking values remain readable; model
profiles can reject unsupported combinations before a request. Connection verification proves
access only, and its legacy `verified_capability_ids` array is empty. See
[Assistant setup](../ASSISTANT.md) and the [generated OpenAPI](../contracts/generated/rust/openapi.json).
The bundled output client and Baton do not consume these Assistant settings.

The September 24 song-analysis cutover removes the old metadata/audio-analysis jobs and
summary routes. Current tag suggestions expose per-tag `support`, reasons, `evidence_ids`
and `contradiction_ids`; old whole-track confidence and signal-axis fields are removed.
Automatic playlist rules accept `tag_sources: "manual"` only. Assistant clients must refresh
the generated schemas rather than adapt old analysis payloads. Accepted tags and ordinary
playback/output messages keep their existing ownership and behavior.

Library cleanup also exposes authenticated rejection-pool endpoints under
`/api/library/cleanup/rejections`: list/search, save, match, restore-to-review and delete.
Restoration returns a proposal for the ordinary cleanup apply/journal workflow; it never applies
metadata by itself. These additive authoring endpoints do not change playback, track models,
WebSocket messages or the output/Baton contract. See the generated OpenAPI for request shapes.

Cleanup enrichment's existing `imports` entries may also carry optional `source` text and
`propose: true`. The source reference is required for proposals; omitted `propose` retains the
existing evidence-only behavior. These add unchecked suggestions for existing writable fields,
not new playback metadata fields. See [the operator format](../ASSISTANT.md) and
[cleanup evidence contracts](../docs/ASSISTANT_ARCHITECTURE.md) for bounds and review semantics.

The server holds a canonical `PlayerState`. A client connects, learns the current state,
and on every change decides: *should I be producing sound, and if so, which track at what
position?* It then plays `GET /api/library/tracks/{id}/stream`. There is **no per-client
audio rendered on the server** — the server only streams raw track files and broadcasts
state. Effects/crossfade/EQ are a *browser-engine* feature; a simple client just plays the
current track.

## Two ways to follow state

| | Transport | Use when |
|---|---|---|
| **WebSocket** (recommended) | `ws(s)://<host>/api/ws` — server pushes on every change | You want instant reaction to play/pause/skip |
| **HTTP polling** | `GET /api/sync/state?client_id=<id>` every ~1–2s — returns the `PlayerState` | Your environment can't open a WebSocket (some old TV browsers, constrained MCUs) |

Both return the **same** `PlayerState` shape. Both are reachable **without authentication**
(guest access) — see [Auth](#auth). Guests receive a filtered projection: `connected_devices`
is empty, and `active_output_device_ids` and `device_volumes` contain only the caller's own
client ID (the registered socket, or the optional `client_id` query parameter of 1–64
characters for polling). A polling client never registers, so it cannot be activated from the
Console and should keep its own local on/off.

## The WebSocket handshake

1. Connect to `ws(s)://<host>/api/ws` (`wss` if the site is `https`).
2. The server immediately sends a **`state_snapshot`**:
   ```json
   { "type": "state_snapshot", "your_device_id": "", "state": { ...PlayerState } }
   ```
   `your_device_id` is empty by design (the snapshot precedes `register`). **You** own your
   identity: mint a stable `client_id` once and persist it (a UUID in a dotfile). That string
   is how you recognise yourself in `active_output_device_ids`.
3. Send a **`register`** with your stable `client_id` so you appear in the operator's device
   list and can be designated as an output:
   ```json
   { "type": "register", "name": "Living-room speaker", "client_id": "headless-7f3c…", "protocol_version": 2 }
   ```
   `protocol_version` is required and must be `2` (absolute per-device volumes);
   the server rejects any other value as an invalid action.
   Add `"local_output": true` while you play by your own local on/off without being an
   active output (see [Auth](#auth)), and register again when that changes, so the server
   knows someone is listening.
   Registration is enough to make the device available in the Console's **Outputs** picker;
   any connected device can be activated for the current session. Saving it in Settings →
   Devices is optional. The saved **output by default** flag auto-activates that stable
   `client_id` whenever it reconnects (while the active mode plays through one output, only
   when no other output is active). SFX events are broadcast to every connected socket;
   *you* still decide whether to play them using the same local/active gate as music (see
   [SFX events](#sfx-events)).
4. From then on the server pushes a **`state_changed`** on every change:
   ```json
   { "type": "state_changed", "state": { ...PlayerState } }
   ```

No application-level heartbeat is required, but DO enable your WS library's
protocol-level ping (e.g. websocket-client sends none unless `ping_interval`
is set) — without it a half-open connection (server power-loss, Wi-Fi drop
with no TCP FIN) blocks in recv forever and the client silently stops
following state. Reconnect on close and repeat from step 2.

The server also pings every socket about every 10 s and closes one from which
it has received nothing (no message, ping or pong) for 25 s, so a device that
lost power or network leaves `connected_devices` and the active outputs. WS
libraries answer pings on their own as long as you keep reading the socket.

## The fields you actually need

`PlayerState` is large; an output only cares about a handful (see
[`music-protocol`](../crates/music-protocol/src/messages.rs) or the generated
[TypeScript bindings](../frontend/src/generated/protocol.ts) for the full shape):

| Field | Meaning |
|---|---|
| `is_playing` | Whether the **ambient** lane should be playing. An interrupt plays regardless and does not change it |
| `default_device_volume` | Initial server-owned output level before this client has an explicit entry |
| `device_volumes[client_id]` | This output's canonical software volume `0.0–1.0` |
| `position_epoch` | Bumped **only** on deliberate position moves (play/seek/skip/loop restart/interrupt transitions) — your seek trigger |
| `ambient.current_track_id` | The track id to play (or `null` = nothing) |
| `ambient.position_ms` | Where in that track playback is **right now** (the server owns the clock and materializes this into every push) |
| `ambient.queue` / `ambient.history` | What's next / previous (only needed if you show a queue) |
| `interrupt` | `null`, or an object `{ current_track_id, position_ms, … }` that **takes over** while present (alerts/stingers) |
| `active_output_device_ids` | The device ids the operator has switched **on** |
| `multiple_outputs` | Whether the active mode lets several outputs play together (a per-mode setting, `false` without an active mode). When `false` the server keeps at most one id in `active_output_device_ids` |
| `active_preset_ids` | Ordered effect-preset ids applied to ambient music; simple `<audio>` outputs may ignore these |
| `preset_revision` | Bumped when stored preset content changes; effect-aware outputs must refetch active manifests even when their ids are unchanged |

### Deciding what to play

```
active track  = interrupt ? interrupt.current_track_id : ambient.current_track_id
playing       = interrupt ? true : is_playing
position      = interrupt ? interrupt.position_ms : ambient.position_ms
am I "on"?    = (your client_id is in active_output_device_ids)   ← server/Console-driven
                 OR a local on/off you control yourself             ← see "On/off" below
volume        = device_volumes[your client_id] ?? default_device_volume
```

If you're "on" and `playing` and `active track` isn't `null`: ensure your player is loaded
to `stream_url(active track)`, starting at `position` (it's the live server clock — real on
a mid-track join, 0 on a natural advance). Otherwise pause.

**The seek rule — `position_epoch` is the whole contract:**

- Track id changed → (re)load and start at `position`.
- Same track and `position_epoch` **changed** → seek to `position` (the operator scrubbed,
  a cue started mid-song, a loop restarted, an interrupt began/ended).
- Same track and `position_epoch` **unchanged** → do **nothing**, no matter how different
  the broadcast position looks from your player's clock. Never infer seeks by comparing
  positions — that heuristic is what used to restart songs on volume changes.

The server also advances the queue itself when a track runs past its known length, so your
client doesn't need (and shouldn't implement) end-of-track skip logic — just keep following
state. `position_ms` stays current in every push because the server dead-reckons its own
clock; position reports from outputs are optional drift corrections on top.

## Media URLs

| What | URL | Auth |
|---|---|---|
| Audio stream | `GET /api/library/tracks/{id}/stream` | guest OK |
| Cover art | `GET /api/library/tracks/{id}/cover` | guest OK |
| Track metadata (title/artist/length…) | `GET /api/library/tracks/{id}` | guest OK |
| EQ preset manifests | `GET /api/modes/{mode_id}/presets` | guest OK (needed by effect-aware outputs) |
| SFX clip | `GET /api/sfx/file?path=<rel>` | guest OK (must be a path referenced by a loaded soundboard) |

Library track responses add optional `release_date`, `original_release_date` and `composer`
strings. Unknown values are empty; clients should tolerate their absence on older servers.
Dates retain source precision (YYYY, YYYY-MM or YYYY-MM-DD), with no timezone conversion.

A track may be a converted streaming copy: 192 kbps AAC in MP4 (`.m4a`), which browsers,
smart TVs, Android and mpv all decode. Its `original_format` names the kept original's
extension (for example `flac`) and is `null` otherwise; clients should tolerate its absence on
older servers. The stream URL serves the copy. Add `?variant=original` to receive the kept
original instead, for example on a local network; for a track without one it serves the
library file. Both variants support HTTP Range requests, and the track's path and length follow
the copy.
The numeric `year` remains the release-year compatibility projection. Composer is a separate
credit, not a replacement for artist or album artist. Metadata PATCH and bulk metadata PATCH
accept these strings; omission preserves the value, while empty/null clears it. Editing `year`
alone cannot discard a known month/day: use `release_date` to explicitly change that date.
These additive HTTP fields do not change playback messages or protocol version 2.

## SFX events

The server broadcasts fire-and-forget sound effects to **every** connected socket — play them
only when you're "on" (the same gate you use for the music, above), so a connected-but-off
client stays silent:
```json
{ "type": "sfx_fired", "soundboard_id": "tavern", "item_path": "dnd/door.ogg", "volume": 0.8 }
```
Play `GET /api/sfx/file?path=<item_path>` once, at event `volume ×` this device's canonical
server volume, optionally followed by a hardware-local gain. These are **not** part of
`PlayerState` — they're transient, so just play and forget.

## Auth

The whole output protocol works **as a guest** — no cookie, no token. A guest socket can:

- receive `state_snapshot` / `state_changed` / `sfx_fired`,
- `register` with a stable `client_id` (so it shows up in the operator's device list and can
  be designated + toggled from the Console),
- stream tracks, covers, metadata, and referenced SFX.

A guest **cannot** mutate server state; a mutating action is answered with
`{"type": "error", "detail": "…", "code": null}`. Authenticated sockets may also receive
`code: "session_expired"` or `"session_revoked"`. Clients should tolerate `error` messages.

A dead session cookie does not fail the upgrade: the socket is a guest and no message says so.
A registered client that finds its own `client_id` in `connected_devices` is signed in. One that
does not should ask `GET /api/auth/me` and treat only a 401 as signed out. Examples:
[`session-frames.examples.json`](../contracts/fixtures/session-frames.examples.json).

For an output, following without driving is exactly right. The narrow consequences:

- **Identity and default-on survive reconnects; live membership does not.** The server removes a
  disconnected socket from `active_output_device_ids`. Playback that runs with nobody
  listening for 30 s is paused (`is_playing: false`); an output that returns sooner finds it
  still playing. Switching the last output off pauses at once. A listener is an active
  output, a registered device with `local_output: true`, or a polling client that passed
  its `client_id` within the last 10 s. On reconnect, a remembered **output by
  default** device is auto-activated (unless the active mode plays through one output and
  another is already on); any other connected device can be enabled from the Console.
  An appliance may instead keep a local on/off (the reference client's default) and ignore live
  membership unless `--respect-console` is set.
- **Position reporting is optional.** An active output, including a guest, may send
  `{"type":"position_report","position_ms":1500,"track_id":7,"position_epoch":42}` once a
  second. Capture the epoch with the media when loading or seeking. The server
  ignores stale reports. Guest reports need a track and a unique live registration
  for that device. The guest projection hides the last reporter. Registration
  alone never creates a persistent volume override.
- **Volume is server-owned per device.** Read `device_volumes[client_id]`; a separate local
  control is only a hardware/appliance gain that controllers cannot observe.

Transport and other canonical state mutations still require an authenticated operator session.
Automatic ends send `{"type":"ambient_skip_next","from_track_id":7,"position_epoch":42}`
or the equivalent `interrupt_skip_next`. Only authenticated controllers can send them.
Manual Next omits both guards. Legacy v2 events without an epoch still use their
track check and can be ambiguous across repeated tracks and seeks. A first fresh
snapshot on reconnect should correct the local position once even in the same epoch.

For edits based on displayed queue slots, pass the ordered list of track IDs as
`expected_queue` on `ambient_set_queue` and `ambient_jump_queue`. The actor rejects the
action if that queue has changed. Unconditional requests remain supported.
Authenticated controllers that let an operator choose a queued slot should send
`{"type":"ambient_jump_queue","position":N}`. The server performs that jump atomically: the
selected zero-based slot becomes current, earlier unplayed slots are discarded, and the queue tail
is preserved. Do not synthesize the jump from separate play and queue actions.

Controllers choose outputs with `{"type":"set_active_outputs","device_ids":[…]}`, sending the
whole desired list. Whether several may play together belongs to the active mode and is
mirrored in `multiple_outputs`; offer a single choice when it is `false`. The server enforces
it either way: a list of several ids keeps only the newest selection (the last id not already
active), and switching to a one-output mode keeps the longest-running output. Operators edit
the setting with an authenticated `PATCH /api/modes/{mode_id}` body such as
`{"multiple_outputs": true}`; omitted fields, including `name`, keep their current value.

---

## Recipe A — embed into another web project (≈30 lines)

Drop this into any page. It plays the current track through a plain `<audio>` element and
gives you an on/off button + a volume slider. (Plain `<audio>` means no effects/crossfade —
that's the browser *engine* feature; this is the simple output.)

```html
<button id="toggle">Music: OFF</button>
<input id="vol" type="range" min="0" max="1" step="0.01" value="1" />
<audio id="out" hidden></audio>
<script>
  const SERVER = "https://music.example";              // ← the player's origin
  const el = document.getElementById("out");
  const btn = document.getElementById("toggle");
  const vol = document.getElementById("vol");
  let on = false, state = null, loadedId = null, localVolume = 1;
  const clientId = localStorage.getItem("embed-client-id")
    ?? (localStorage.setItem("embed-client-id", crypto.randomUUID()),
        localStorage.getItem("embed-client-id"));

  const host = new URL(SERVER).host;
  const wsProto = SERVER.startsWith("https") ? "wss" : "ws";
  const streamUrl = (id) => `${SERVER}/api/library/tracks/${id}/stream`;
  const activeTrack = (s) =>
    s.interrupt?.current_track_id ?? s.ambient.current_track_id ?? null;

  function apply() {
    if (!state) return;
    const id = activeTrack(state);
    const playing = state.interrupt ? true : state.is_playing;
    const serverVolume = state.device_volumes[clientId] ?? state.default_device_volume;
    el.volume = Math.max(0, Math.min(1, serverVolume * localVolume));
    if (!on || id === null || !playing) { el.pause(); return; }
    if (id !== loadedId) { el.src = streamUrl(id); loadedId = id; }
    el.play().catch(() => {});   // first play needs a user gesture — the button click is it
  }

  const ws = new WebSocket(`${wsProto}://${host}/api/ws`);
  ws.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.type === "state_snapshot") {
      state = m.state;
      ws.send(JSON.stringify(
        { type: "register", name: "Web embed", client_id: clientId,
          protocol_version: 2 }));
      apply();
    } else if (m.type === "state_changed") { state = m.state; apply(); }
  };
  btn.onclick = () => { on = !on; btn.textContent = `Music: ${on ? "ON" : "OFF"}`; apply(); };
  vol.oninput = () => { localVolume = Number(vol.value); apply(); };
</script>
```

Cross-origin media playback remains supported. Browser WebSocket handshakes are
checked separately from CORS: the page must use the server's own origin or an exact
origin configured in `ALLOWED_ORIGINS`. List a separate controller page's HTTP(S)
origin there. Same-origin matching uses Host and the public scheme declared by
`SESSION_COOKIE_SECURE`; a proxy which rewrites Host must list the public origin
explicitly. Forwarded headers do not establish trust. Opaque/null origins, including
local `file:` pages, are rejected; serve controller pages from an allowed HTTP(S)
origin. Native clients may omit Origin; session and mutation permissions still apply.

Server schema 11 revokes legacy sessions once. Authenticated clients sign in again
and keep handling the configured session cookie as an opaque value. Using it extends the
session; `/api/auth/me` and the WebSocket upgrade may return the same cookie again. Guest outputs
need no login. No WebSocket message or playback DTO changes are required.
Deployments may still enforce an explicit WebSocket `Origin` allowlist. The browser autoplay
policy remains the practical gotcha: audio will not start until a user gesture, which the
on/off button provides.

## Recipe B — any language, no WebSocket

Poll the snapshot and drive any media player:

```sh
# what should be playing right now?
curl -s https://music.example/api/sync/state | jq '{playing:.is_playing, track:.ambient.current_track_id, pos:.ambient.position_ms}'

# stream that track (e.g. into mpv / ffmpeg / vlc)
mpv "https://music.example/api/library/tracks/42/stream"
```

Or watch the live socket with [`websocat`](https://github.com/vi/websocat):

```sh
websocat wss://music.example/api/ws
# → {"type":"state_snapshot","your_device_id":"","state":{…}}
# then paste:  {"type":"register","name":"cli","client_id":"cli-pick-a-stable-string","protocol_version":2}
```

The [reference Rust client](headless/) is Recipe B done properly (reconnect, seek
handling, SFX, local on/off + volume, optional LAN control endpoint).

---

## dnd-table integration

The [dnd-table](https://github.com/pjunak/dnd-table) rig's TV display is a native
GStreamer/pyglet kiosk (not a browser), so the audio output there is the **headless client**
on that same machine, and the on/off + volume control lives in the existing `control.html`:

1. **Audio:** run the [`music-output` Rust appliance](headless/) on the dnd-table box as a systemd
   service (see its README), with `MUSIC_CONTROL_PORT`, `MUSIC_CONTROL_BIND=0.0.0.0` and
   `MUSIC_CONTROL_TOKEN` set so it exposes a small LAN control endpoint (it binds to loopback
   by default).
2. **Control:** add a "Music" card to `templates/control.html` (vanilla JS) that talks to the
   appliance's `/control` endpoint on the LAN with the control token; no player credential is
   needed. See the [example card](headless/README.md#local-control-surface-for-the-dnd-table-panel-or-anything-on-the-lan).

This keeps the player server untouched and the dnd-table repo's only change a small card in
its own control panel. For full-fidelity effects/crossfade on that box (rather than plain
ambient playback), the alternative is to run a kiosk browser pointed at the player's web app
instead of the headless client — heavier, and not required for music to come out of the
speakers.

### Cleanup metadata evidence and optional AI review

Authenticated library administration adds optional `imports` to
`POST /api/library/cleanup/enrichment-jobs`: an array of `{track_id, fields}` typed text
observations; `force: true` refreshes complete and unmatched results. Existing requests remain
valid. Results use the existing job JSON envelope and add local evidence, candidates, full dates,
release choices and field provenance. Playback/WS track DTOs are unchanged.

`GET /api/library/cleanup/model` reports the central role/quality gate and versioned disclosure.
`POST /api/library/cleanup/model/jobs` takes `track_id`, `catalog_job_id`, `disclosure_version` and
`consent: true`, with optional `edition_review: true` for album edition advice (omission defaults
to the existing recording review). Edition advice uses the referenced track's retained release
comparisons, returns `mode: "edition"`, `recommended_release_id` or null and an empty `ops` list.
The client must explicitly request an edition change after displaying the advice. Disclosure v2
adds up to five release descriptions and eight distinguishing titles per release, plus folder
comparison counts; paths, filenames, audio and internal IDs remain excluded. Release choices
may now include `edition_review` comparison evidence; tolerate its absence in old job results.
The default recording mode reviews one unresolved track from a successful catalog job and returns only
unchecked title/artist proposals or abstention. It checks source/track/role freshness and never
applies changes. Neither new API is needed by output clients or Baton playback.
