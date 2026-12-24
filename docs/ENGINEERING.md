# Engineering contracts

Source paths in code spans are relative to the repository root.
Read only the section for the subsystem being changed. These are product
constraints shared by the owning crates and browser client. Assistant-specific
contracts live in [the Assistant map](ASSISTANT_ARCHITECTURE.md). Verification
is selected using [the validation matrix](VALIDATION.md).

## State and synchronization

- The playback actor (`PlaybackActorHandle`) in `music-application` is authoritative. Every state mutation is
  reduced, persisted, and only then published; HTTP and WebSocket actions use the same owner.
- `music-protocol` is the wire contract. Update Rust schemas, frontend types and
  guards, compatibility behavior, external-client docs, and tests together.
- HTTP response and request types are generated into `frontend/src/generated/http.ts`
  by `music-cli contracts export`; frontend code aliases them instead of copying
  shapes. Response-reachable nullable fields are always present (serde writes `null`).
  Refine only server-opaque JSON with a typed overlay on the generated type.
- Clients reconcile server snapshots. Do not create an independent frontend
  truth or optimistically invent lasting playback state.
- Registration uses a stable `client_id`. Reconnects register again and receive
  current state; never replay stale mutations automatically.
- The frontend validates every WS frame before stores/listeners consume it.
  Preserve machine-readable error codes for session loss and protocol errors.
- Boot pruning removes dangling tracks/modes/presets and clears live output IDs.
  The durable playback document never holds interrupts or looping effects,
  whose timers cannot survive restart.

## Authentication

- HTTP handlers require a session by taking the `Operator` extractor, which runs before the body
  is read; player/output read surfaces use the optional-session lookup where documented.
  `auth_surface_tests.rs` lists the only routes reachable without a session; adding a guest
  route means updating that list deliberately.
- Guest sockets may register and act as read-only outputs. Mutating actions
  require a valid session; active-output position reports follow the documented
  exception.
- Re-check long-lived WS sessions so expiry or revocation downgrades an open
  connection. Keep API 401s and WS session-loss errors on the same re-login
  path.
- The shell renders immediately. Protected route content owns its loading and
  login state; do not reintroduce redirect loops or a full-shell auth block.
- Use restarts a session's lifetime (`SESSION_TTL_DAYS`), at most once a minute:
  authenticated HTTP requests and opening a WebSocket count, the periodic WS re-check
  does not. `/api/auth/me` and the WebSocket upgrade send the cookie again because
  browsers drop their copy after its original `Max-Age`.
- Sessions are opaque, random, database-backed tokens. Do not add a signing
  secret or hard-code the cookie name.
- Store only domain-separated session hashes and independent random management
  IDs. Never authenticate a hash or management ID or reintroduce plaintext-token
  fallback. Schema 11 deliberately revokes legacy sessions after a verified backup.
  Revocation requires the exact `session_id`. Preserve configured cookies and logout scope.
- Check browser WebSocket Origin before every upgrade, including unavailable
  playback. Accept the Host origin using the public scheme declared by
  `SESSION_COOKIE_SECURE`, or an explicit `ALLOWED_ORIGINS` entry. Reject malformed
  or multiple Origin values; absent Origin remains valid for native clients.
  Do not infer a trusted proxy from forwarded headers.

## Library and filesystem safety

- `MUSIC_DIR` is the library. The `tracks` table is a materialized filesystem
  index keyed by normalized relative path.
- Every index write and app-owned filesystem mutation goes through the bounded
  `LibraryCoordinator`. Its recovery journal and catalog transaction must close the disk/database
  crash window before a new catalog generation is published.
- All paths under music or SFX roots pass through the existing normalization
  and containment helpers. Never use string-prefix or `..` substring checks.
- A missing or empty media directory is valid and must return coherent empty
  states. A scan hides absent tracks from playback, search and counts. Keep
  their IDs, playlist slots, user metadata and original associations. A rescan
  restores matching paths. In Library, review same-size candidates explicitly
  before relinking or forget an absent track. Never merge by size or mtime. Refuse
  to relink to a file that is playing or queued.
  Return a converted stream to its old path and rescan before moving it in Music.
- Moves, renames, deletes, uploads, and metadata edits happen only through
  explicit user actions. Conflict handling remains ask-first with `rename`,
  `overwrite`, and `skip` race-safe on the server.
- Tag-backed metadata round-trips through typed `TagPatch` values and the format-specific
  Lofty/FFmpeg adapters. Database-only fields stay independent. Preserve per-track
  partial-failure results for bulk operations.
- Track metadata includes release_date, original_release_date and composer strings in files and
  the library. Writable dates are calendar values at YYYY, YYYY-MM or YYYY-MM-DD precision;
  empty/null clears a field, and omission preserves it. The numeric year remains compatible:
  an unchanged year preserves a full date, while changing/clearing a precise date through year
  alone is rejected. If both are supplied, their years must agree. A release_date edit updates
  year on readback. Unrelated edits preserve existing dates, credits, artwork and unknown tags.
- Schema 14 adds these three columns after the normal verified migration backup. Existing
  indexed years backfill year-only dates; rescanning reads any richer file metadata. Artist,
  album artist and composer stay separate. The web library shows and searches these fields;
  the tag inspector edits only changed fields across a selection. See
  [rich metadata mappings](LIBRARY_RICH_METADATA.md) for format support and evidence semantics.
- Library cleanup is propose -> review -> journal -> execute. Detection must
  remain pure and must never mutate files while merely scanning.
- Conversion needs `MUSIC_ORIGINALS_DIR`, a separate root that neither contains nor
  sits inside `MUSIC_DIR`. Only sources above 208 kbps, the 192 kbps streaming rate
  plus a margin for measured averages (lossless files without a known rate count
  as above), with natively writable tags convert, to 192 kbps AAC
  in `.m4a` beside the track, and a copy that is not smaller is discarded. The
  `library_conversion` job encodes and verifies tags, cover and duration; the
  coordinator's journaled `convert_track` keeps the replaced file at the same
  relative path under the originals root and keeps the track ID. `track_originals`
  stores the original's extension, size and mtime; a missing row means the library
  file is the original. Only the indexed association authorizes changes to
  the kept file, including during recovery. Uploads cannot overwrite converted
  tracks. Use Rename or restore the original first. Check the conversion source
  against its pre-encode content digest before publishing the stream.
- The original is part of the track. Track and folder moves, renames, deletes and
  tag edits (including cleanup and its reverts) apply to it in the same journaled
  mutation, before the library file where a refusal must leave both untouched.
  `restore_track` puts it back. Uploads convert only through the background job,
  never inline; scans never convert or touch originals.
- Copies between roots on different filesystems are synced and keep the mtime.
  Context analysis reads the original and signs a converted track with the
  original's path, size and mtime, so conversion and restore keep stored analysis current.
- SFX paths are rooted under `SFX_LIBRARY_DIR`; serving remains gated by loaded
  soundboard references.

## Devices and volume

- Activation, output-by-default designation, and volume are separate:
  - `active_output_device_ids` is live session state.
  - SQLite stores operator-curated remembered devices and default-on.
  - `device_volumes` stores canonical absolute software levels by `client_id`.
- Any connected device may be activated. Designation only auto-activates a
  device when it connects and must not gate manual activation.
- The active mode's `multiple_outputs` manifest setting decides whether several
  outputs play together; without an active mode there is one output. The
  playback owner derives the policy from the mode catalog (never persisted) and
  enforces it: a single-output request keeps the newest selection, entering a
  single-output mode keeps the longest-running output, and default-on
  connections never displace a chosen output. Clients only mirror it.
- Per-device volume is the only volume model; there is no master volume. Do
  not let presets override device volume.
- Output clients apply their own level to all audio, including SFX. The server
  validates position reports against active membership. An explicit volume
  change creates an override. Registration alone uses the default. Automatic
  end and position events carry the occurrence's position epoch. See the
  [client protocol](../clients/README.md) for v2 compatibility and guest behavior.
- Disconnect cleanup must not silence another tab using the same stable client
  ID. Stale IDs are tolerated only as documented by the state machine.
- The WebSocket edge pings every socket and drops one that stays silent, so a
  powered-off device does not linger as a connected output.
- Playback does not run unheard. The playback owner pauses after a grace period
  with no active output, so a reconnecting output still resumes, and at once
  when the last output is switched off. A device that plays by its own switch
  (`local_output` registration, or a polling client) counts as a listener and
  holds both off.
- A signed-in browser that was a speaker when its socket dropped asks for the
  role back on reconnect, unless a one-output room has moved to another
  speaker. A fresh page load restores nothing.
- `is_playing` belongs to the ambient lane. An interrupt neither needs nor sets
  it, so paused music stays paused after a stinger.
- A pause or play that a signed-in browser output receives from outside the app
  (a media key, a headset button, the system) applies to the room, like the
  footer's buttons. The output then follows the room's state. On a guest speaker
  it stays local.
- A position report names its track; one for a track the lane has left is
  dropped rather than applied to the next track.

## Modes, authoring, and effects

- Playlists, soundboards, cues, and EQ presets belong to exactly one mode.
  Playlist names used by cues and interrupts are exact within the mode. Refuse
  new duplicates on create, rename and move. Existing duplicate references
  resolve to the lowest playlist ID until the operator renames them.
- Automatic playlists are a mode on the normal `Playlist` model, not a second playlist type. Keep
  `automatic-playlist/v1` local and deterministic, require an exact read-only preview before saving
  a rule, and materialize matches into ordinary ordered playlist items so existing playback clients
  remain unchanged. Refresh stale rules before reads and playback. Only accepted/manual tags may be rule evidence; generated
  suggestions become usable only after explicit acceptance. The forward analysis reset converts
  old rules to this source while preserving their filters and materialized tracks. Lock individual item edits while the rule
  is active, and preserve the materialized list when the operator switches back to manual. A
  malformed persisted rule must not break playlist listing or playback: expose its safe error state,
  keep the last materialized rows, and let the operator replace the rule or make the playlist manual.
- Authoring import is source adapter -> preview -> explicit selection -> atomic commit. Mode and
  versioned JSON sources share the same planner and transaction. It is create-only: conflicts are
  skipped, playlist tracks are re-resolved by canonical library-relative path, and a selected cue
  or interrupt cannot commit unless its source-side dependencies are also selected (or already
  exist in the target). Keep the v1 contract in `clients/authoring-import-v1.md` backward compatible.
- Authored IDs are derived with `uniqueSlug`; do not add manual ID fields.
- Preset effect types must stay aligned across Rust validation, editor UI,
  frontend types, and the playback-engine switch.
- Effect-aware outputs cache manifests by active mode/id and must invalidate
  them when `PlayerState.preset_revision` changes. The guest-readable preset
  list is an output surface; keep mutations authenticated.
- Graphic EQ band definitions and response math live in `frontend/src/core/eq.ts`
  and are shared by the engine and editor visualization.
- Presets may override crossfade; they do not override output volume.
- Server-side loops own and cancel their timers. Cleanup must be idempotent on
  stop, mode changes, disconnect, and shutdown.

## Frontend rules

- Authored browser, test, and Node tooling source is TypeScript. Keep the root
  source guard and type-aware Oxlint gate covering every maintained source area;
  generated JavaScript remains build output. See [validation](VALIDATION.md#frontend).
- Zustand selectors must not create fresh arrays/objects inside the selector.
  Return the raw reference and default outside, or use `usePlayerArray`.
  `local/stable-store-selector` enforces this.
- Use `toast`, `confirmDialog`, and `inputDialog`; do not use browser
  `alert`, `confirm`, or `prompt`.
- Use existing components, SVG icons, design tokens, and semantic accent rules.
  Do not introduce decorative danger/warning/success colors.
- Feature styles follow `frontend/src/styles/README.md`. Preserve the single eager
  `global.css` import order; lazy view imports must not change the shared cascade.
- Keep global keyboard shortcuts out of interactive controls and synchronized
  with the shortcut sheet. Mutating shortcuts remain unavailable to guests.
- The old-TV compatibility client is a supported guest output. Preserve the
  bundle-execution watchdog, `nomodule` path, idempotent takeover guard,
  stable client ID, and polling fallback. Do not let it clobber a booting SPA.
- User-visible asynchronous work needs loading, empty, failure, retry, and
  partial-success feedback as applicable.

## Persistence and deployment

- Long-running server work uses the durable background-job runner. Enqueue the
  database row before waking the worker, report cooperative progress/cancellation,
  and declare restartability explicitly. CPU and blocking work goes through bounded
  analysis/media adapters rather than running directly on Tokio workers; a restartable handler
  must be idempotent or checkpointed.
- Graceful shutdown follows the same restartability policy as crash recovery. Never requeue a
  non-restartable provider job after it may have incurred cost; retain its latest safe checkpoint
  and mark it interrupted instead.
- Job ordering breaks equal creation timestamps by insertion order, not random UUID.
  Keep `jobs timing` diagnostics read-only and bounded; never load job payloads or
  treat missing, unfinished, or restarted-job timing as zero. Follow
  [`docs/JOB_DIAGNOSTICS.md`](JOB_DIAGNOSTICS.md) before changing lane fairness.
- SQLx owns the ordered migration ledger and is the schema authority. Applied migrations are
  immutable (checksums are verified); every change is a new migration, applied after a verified
  pre-migration backup. A successful migration keeps the three newest pre-migration backups and
  removes older ones; a failed removal is logged, never fatal. Databases from before the Rust
  server are not supported.
- Runtime persistence is `app.db`, media directories, mode data, and the separately held Assistant
  key. Seed modes copy only when the target is empty.
- Never drop an error's cause silently. Where a failure becomes a short public error
  (`ApiError::internal_from`, `JobHandlerError::caused_by`, `log_dependency_failure`), the full
  `ErrorChain` is logged at that point; responses and job records keep only the safe message.
  Mapping parse failures to a validation response needs no log.
- The reusable verification workflow validates Rust, the frontend, architecture boundaries,
  dependencies and tracked files; pull requests also verify the non-root image. The
  `main` workflow calls it, then builds, smoke-tests and publishes the image before dispatching
  infrastructure deployment.
- Private-library context/voice runs, long resource soaks, and physical-speaker checks are useful
  post-cutover operational checks for this personal deployment, not merge blockers. Keep failures
  visible and fix them normally; never weaken model or protocol contracts merely to make a check pass.
- `tracked-files.mts` keeps build output, databases, media, environment files and keys out of Git.
- This repository does not SSH to production. Deployment rollout, reverse
  proxy, bind mounts, and production `.env` live in the infrastructure repository
  (`pjunak/infra`).
