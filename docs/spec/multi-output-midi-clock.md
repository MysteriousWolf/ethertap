# Multi-output MIDI clock

Design doc: `docs/design/multi-output-midi-clock.md`

## Goal

Fan `ClockMsg::Tick` out to N simultaneously connected MIDI clock targets (hardware + loopback), each with independent reconnect/backoff, driven by an explicit user-curated, persisted, ordered target list in the editor — replacing today's single-device (`current_device: Option<String>`, `phys_out: Option<PhysOutput>`) worker shape.

## Non-goals

- No `process()` (RT audio thread) changes — this is entirely worker/editor-side.
- No OSC/network worker or `MockMixer` fixture changes.
- No per-target independent BPM/phase — one clock stream, same tick timing, to every target.
- No migration shim for the old `midi-out-device` persisted field. It is superseded by `midi-out-targets`; a pre-multi-output session's saved device is not carried forward. This is deliberate (CLAUDE.md: no backwards-compat hacks for internal state) — do not add a compat-read path as part of any checkpoint below.
- No fan-in of multiple physical inputs for passthrough — passthrough stays 1 input → the fan-out set, sourced from a single designated primary target (see Checkpoint 3).
- No true pointer drag-and-drop for the target-list reorder UI (see UI note below) — v1 ships up/down-arrow reorder buttons.
- No target-list size cap (YAGNI — no evidence a cap is needed at expected list sizes).

## iced widget check (resolved)

Checked the actual pinned dependency tree, not a generic/unrelated iced checkout:

- `nice-plug-iced` (`~/.cargo/git/checkouts/nice-plug-4f201097cc848aa4/eb4d362/crates/nice-plug-iced/src/lib.rs:7`) re-exports `iced_baseview` as `iced` — it has no widgets of its own, only the `Application`/window-shell glue.
- `iced_baseview` 0.4.0 pulls `iced_widget` 0.14.2 as its widget set (confirmed via `cargo tree -p iced_widget` → `iced_widget v0.14.2`).
- `iced_widget-0.14.2/src/widget/` (`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/iced_widget-0.14.2/src/`) has no generic reorderable-list or drag-and-drop-list widget. The only widget with a built-in drag state machine is `pane_grid` (`pane_grid/draggable.rs`), which models tiled panes with drop-zone splitting — a semantic and API mismatch for a flat ordered row-list, not a fit worth forcing.
- `mouse_area` (`mouse_area.rs:38-120`) exposes raw `on_press`/`on_move`/`on_release` events only — no drag-threshold, ghost-row, or drop-index logic. Building true drag-and-drop on top of it means writing a new custom drag state machine from scratch, which is disproportionate net-new UI-primitive work for this checkpoint.

**Decision**: v1 target-list reorder ships as up/down-arrow buttons per row (move-one-position actions dispatched as editor `Message`s, mirroring the existing button-driven interaction style already used elsewhere in `src/editor.rs`), not pointer drag-and-drop. True drag-and-drop is a plausible follow-up once/if a reusable drag primitive exists in this codebase, but is out of scope here — no dangling TODO in the implementation, arrow buttons are the shipped v1 behavior.

## Success criteria

- [ ] `MidiClockWorker` fans `ClockMsg::Tick` to every currently-connected target in the ordered list; one target's send failure disconnects only that target (existing single-target behavior preserved for a 1-entry list).
- [ ] Each target in the list reconnects independently on its own `Backoff` — one flapping/absent target never delays or blocks reconnect attempts for another target.
- [ ] Device matching uses `stable_id`-if-both-`Some` else `name` (per the design's `matches()` algorithm) everywhere a target is checked against the live port list; macOS hardware descriptors carry `stable_id = Some(coremidi unique_id())`, loopback and non-macOS hardware carry `stable_id = None`.
- [ ] Editor renders all 5 states (target+connected / target+connecting / target+absent / known-not-targeted / available-new) with state (c) "target+absent" using a visually distinct icon from both (a) connected and (d)/(e) not-targeted.
- [ ] Editor supports add (from recently-used or newly-scanned), remove, session-only disconnect, and up/down reorder on the target list; the position-0 hardware entry is visibly flagged as the passthrough primary.
- [ ] Target-list *membership and order* persists across a save/restore round-trip (VST3 state save → reload) via a JSON-encoded `#[persist = "midi-out-targets"]` field; manual per-target "disconnect" does NOT persist (a reload clears all `suppressed` flags and every listed target becomes reconnect-eligible again).
- [ ] The old single-value `midi-out-device` persisted field is removed from `params.rs` (not kept in parallel, no compat-read path).
- [ ] Passthrough (`try_connect_in`) attaches to the first hardware entry in target-list order; if that entry is absent/disconnected, passthrough is off (no fallback to a secondary target); reordering the list changes which target holds passthrough.
- [ ] CLAUDE.md's Inter-Thread Communication table has rows describing the new target-list add/remove/reorder (editor→worker) and per-target connection-status (worker→editor) channels.
- [ ] `cargo test --workspace` passes; `./scripts/check.sh` (clippy both feature sets + fmt) passes.
- [ ] Every row in the target list (not just the display-primary row) reflects its own real connected/connecting/absent status (Checkpoint 6).
- [ ] `matches()`'s `stable_id`-preferring branch is genuinely reachable in the live port-scan path against real macOS hardware, not just in unit tests with hand-built descriptors (Checkpoint 7).
- [ ] The "Recently used" section of the add-device UI shows devices with real history, not permanently empty (Checkpoint 8).
- [ ] A target identified via `stable_id` under a changed live name actually reconnects, not just gets detected as present (Checkpoint 9).

## Approaches

| # | Approach | Pros | Cons |
|---|----------|------|------|
| A | Keyed `HashMap<TargetKey, PhysOutput>` + per-target `Backoff`, driven by an ordered `Vec<MidiTargetDescriptor>` for UI order | Matches existing worker patterns (small, explicit, testable `handle_port_scan`-style functions); order lives only where it's needed (UI + primary selection), not duplicated in the connection map | Two data structures to keep in sync (order list + connection map) |
| B | Single `Vec<(MidiTargetDescriptor, Option<PhysOutput>, Backoff, TargetStatus)>`, order is the vec order | One structure, order and connection state always consistent | Linear scan on every port-scan tick (fine at expected list sizes — a handful of devices — but couples "find by descriptor" to O(n); acceptable, not a real cost) |
| C | Spawn N independent sub-workers (one thread per target) | Total isolation — one target's thread panic/stall can't affect another | Massive complexity increase (N threads, N sets of channels) for no realistic benefit at this scale; over-engineered for "a handful of MIDI outputs" |

## Recommendation

Approach B (single ordered `Vec` carrying descriptor + connection state + per-target backoff + status) — simplest invariant (order and connection state can't drift apart), O(n) scan is irrelevant at realistic list sizes (single digits), smallest diff against today's single-`Option` worker fields. Approach C is rejected as disproportionate. Approach A is an acceptable implementer deviation if B's linked-structure sync proves awkward in practice — a judgment call for whoever builds Checkpoint 3, not a hard mandate. Exact Rust types (enum shapes, field names) are the implementer's call; this spec fixes behavior and structure at the conceptual level only.

## Checkpoints

| # | Checkpoint | Files/areas | Agent | Est. files | Verifies |
|---|------------|-------------|-------|------------|----------|
| 1 | Device descriptor + identity matching: add `MidiTargetDescriptor { name, stable_id }`, populate `stable_id` from `coremidi::Destination::unique_id()` on macOS hardware enumeration, `matches()` algorithm (stable_id-if-both-Some else name), replacing `name == device_name` presence checks | `src/midi_watcher.rs` (`enumerate_devices`), test coverage in `tests/midi_clock_tests.rs` or a new focused test module | atomic-builder | 2 | SC: device matching bullet |
| 2 | Persisted target-list field: `midi-out-targets` JSON-string `#[persist]` field replacing `midi-out-device`; write-through serialize/deserialize via `serde_json`; seed `MidiClockWorker`'s initial target list from it in `initialize()`/`adopt_restored_state()` | `src/params.rs`, `src/lib.rs` | atomic-builder | 2 | SC: persistence round-trip, old field removed |
| 3 | Worker multi-target fan-out: per-target `Backoff`/connection status, one port-scan pass per target using Checkpoint 1's `matches()`, `Tick` fan-out to all connected targets (isolated per-target send failure), session-only `suppressed` flag for manual disconnect, passthrough-primary selection (first hardware entry in list order, no fallback). Also owns retiring the old single-device `device_change_rx` channel's worker-side consumption, replaced by whatever new target-list add/remove/reorder channel(s) this checkpoint introduces: the `device_change_rx` field decl (`src/midi_clock.rs:184`), the `MidiClockWorker::new` constructor param (`:205`) and struct-literal init (`:218`), the select-loop `recv(worker.device_change_rx) -> dev` arm (`:605`), and the three test/harness constructor call sites that build a throwaway `(_dc_tx, device_change_rx)` channel to satisfy the old signature (`:868`, `:1310`, `:1370`, each followed by the corresponding struct-literal `device_change_rx,` field at `:874`, `:1319`, `:1379`) | `src/midi_clock.rs`, existing worker tests (`tests/midi_clock_tests.rs`, `tests/common/mod.rs`, `tests/functional_edge_cases.rs` device-selection setup) | atomic-builder | 3-4 | SC: fan-out isolation, per-target backoff, passthrough-primary rule |
| 4a | Editor target-list skeleton (read-only render) + old single-device picker teardown: two-section layout (ordered targets with state icons a/b/c + passthrough badge; "available to add" split into recently-used (d) and new (e) sections), no interaction handlers yet. Tear down the old single-device MIDI picker modal it replaces: remove `show_midi_picker: bool` field decl (`src/editor.rs:865`) and its struct initializer (`:936`); the `ToggleMidiPicker`/`SelectMidiDevice` `Message` variants (`:901`, `:903`) and their `update()` arms (`:1042-1053`, including the `midi_out_device`/`device_change_tx` write-through at `:1051-1052`); the picker modal render block (`:1318-1406` — includes the status row, port-list loop, `card`/`backdrop` construction, and both the `#[cfg(feature = "standalone")]` and `#[cfg(not(feature = "standalone"))]` return arms); the `current_out_device` read + `device_selected`/`midi_picker_kind` derivation (`:1914-1928`); the second derivation block computing `midi_icon`/`midi_icon_color`/`selected_display` off `device_selected`/`bridge_conn`/`current_out_device` that feeds the old picker button (`:1983-2010`); and the full `ToggleMidiPicker`-bound button widget pushed into `clock_row` — the entire `Button::new(...)` construction, not just its `.on_press(...)` line (`:2013-2030`). Also owns tearing down the old single-device `device_change_tx` channel's editor-side wiring, replaced by whatever new target-list channel(s) Checkpoint 3 introduces: in `src/editor.rs`, the `EditorData.device_change_tx` field decl (`:713`) and its construction-site assignment (`:841`); in `src/lib.rs`, the `Plugin.device_change_tx` field decl (`:72`), the channel's `bounded` construction (`:277`), the receiver being passed into `MidiClockWorker::new` (`:324`) and the sender being stored on `Plugin` (`:343`), and the test-only `TestHandles.device_change_tx` accessor (field decl `:1364`, populated at `:1342`) | `src/editor.rs`, `src/lib.rs` | atomic-builder | 2 | SC: 5-state rendering (read-only), old picker fully removed (no dead code, compiles clean against Checkpoint 2's `midi_out_device` removal) |
| 4b | Editor target-list actions + persistence: add (from newly-scanned devices only — see correction below), remove, session-only disconnect, up/down reorder handlers wired to Checkpoint 4a's skeleton; write-through to Checkpoint 2's persisted field on every add/remove/reorder | `src/editor.rs` | atomic-builder | 1 | SC: add/remove/disconnect/reorder wired, primary badge updates on reorder, persisted field write-through verified round-trip |
| 5 | Update CLAUDE.md Inter-Thread Communication table: rows for target-list add/remove/reorder (editor→worker) and per-target connection status (worker→editor), reflecting Checkpoints 2-4b's actual channel/field names | `CLAUDE.md` | atomic-surgeon | 1 | SC: CLAUDE.md documentation criterion |
| 6 | Per-target connection status plumbing: worker→editor write-through (e.g. `Arc<Mutex<Vec<TargetStatus>>>`, mirroring `last_device`/`last_slot_types`) so every row in the target list reflects its own real connected/connecting/absent state, not just the display-primary row. Replaces the `bridge_connected`/`bridge_connecting`-only approximation `classify_target_row_state` currently falls back to for non-primary rows | `src/midi_clock.rs`, `src/lib.rs`, `src/editor.rs` | atomic-builder | 3 | SC: every target row (not just primary) reflects real live status |
| 7 | Device-identity enrichment end-to-end: widen `MidiWatcherChannels`'s broadcast from `Vec<String>` to `Vec<MidiTargetDescriptor>`, populating `stable_id` via `enumerate_target_descriptors()` (exists since Checkpoint 1, currently only used internally); update every consumer (worker's `handle_port_scan`/`scan_one_target`, editor's device-list rendering) to carry `stable_id` through instead of re-wrapping a bare name into a `stable_id: None` descriptor. Makes Checkpoint 1's `matches()` stable_id-preferring branch actually reachable against live hardware | `src/midi_watcher.rs`, `src/midi_clock.rs`, `src/editor.rs` | atomic-builder | 3 | SC: a live-scanned macOS hardware port's descriptor carries `stable_id: Some(...)`, `matches()` genuinely prefers it over name in the live path (not just in unit tests with hand-built descriptors) |
| 8 | Device-history persistence: a small persisted list of every device name ever seen (live-scanned or added as a target), deduped via `matches()`-equivalent identity, capped at a reasonable count (implementer's call, ~20 is a reasonable default), written from the watcher/worker, read by `classify_available_devices`'s `history` param (currently always `&[]`). Unblocks the "Recently used" section of the target-add UI, which has rendered permanently empty since Checkpoint 4a | `src/params.rs`, `src/midi_watcher.rs` or `src/midi_clock.rs` (implementer's call where the write happens), `src/editor.rs` (wire the real history into the existing call site) | atomic-builder | 3 | SC: a device that was once live-scanned or once targeted, then removed/disappeared, shows up in "Recently used" |
| 9 | Connect-by-live-name on rename: once `scan_one_target`'s presence check identifies a live port via `matches()`'s `stable_id` branch (i.e. the live-scanned name differs from the saved descriptor's name), connect using the live-scanned *current* name rather than the stale saved name, and write the updated name back to the persisted `midi_out_targets` field so future restarts don't need to re-discover the rename | `src/midi_clock.rs` (`scan_one_target`, connect logic) | atomic-builder | 1 | SC: a target identified via stable_id under a changed live name actually connects (not just gets detected as present) |
| 10 | Polish pass: fix 3 minor nits surfaced by Checkpoint 6-8's reviews — stale test comment claiming a `PartialEq` derive `TargetStatus` doesn't have (`src/midi_clock.rs`); stale `matches()` doc comment claiming it's "not yet wired into any call site" (`src/midi_watcher.rs`, false since Checkpoint 3); missing malformed-JSON fail-open test for `midi_out_history` (`src/midi_clock.rs`/`src/editor.rs`, asymmetric with `midi_out_targets`'s existing coverage) | `src/midi_clock.rs`, `src/midi_watcher.rs`, `src/editor.rs` | atomic-builder | 3 | SC: comments accurate, malformed-JSON fail-open path for `midi_out_history` has a dedicated test |

Suggested build order: 1 → 2 → 3 → 4a → 4b → 5 (identity and persistence are load-bearing for the worker checkpoint; editor skeleton replaces the old picker before wiring actions; CLAUDE.md documents whatever channel shape Checkpoint 3/4b actually land on).

## Risks

| Risk | Likelihood | Mitigation |
|------|------------|------------|
| Approach B's `Vec` scan + mutation (add/remove/reorder from editor thread, scan/connect from worker thread) needs care around the existing `parking_lot::Mutex` write-through pattern to avoid holding the lock across a blocking MIDI connect call | Medium | Follow the existing `last_device`/`last_slot_types` pattern: worker-thread-only mutation of live connection state, short-lived lock scope for snapshot/write-through, never inside `process()` |
| Two identical-model devices swapped (same name, different `stable_id`) mis-identified as the same target, silently reconnecting to the wrong physical unit | Low | Design's `matches()` algorithm explicitly treats stable_id mismatch under a name match as "different device" — Checkpoint 1 must test this case, not just the happy path |
| Existing single-device tests (`tests/common/mod.rs:392-396`, `tests/functional_edge_cases.rs:847-849,883-885`, `tests/midi_clock_tests.rs:38-40`) assume single-device selection API shape and will need updating alongside Checkpoint 3's worker changes | High (expected, not a surprise) | Checkpoint 3 explicitly scopes updating these call sites as part of its TDD loop, not deferred |
| Up/down-arrow reorder is a UX downgrade from the drag-and-drop the design doc's stated user preference wanted | Medium | Documented and justified in the iced widget check above; revisit only if a reusable drag primitive is built elsewhere in the editor first |
| `midi-out-targets` JSON field grows unboundedly if malformed/corrupted state is loaded (e.g. from a downgrade to an older EtherTap version after upgrading, or a hand-edited preset) | Low | Deserialize failure should fall back to an empty target list (fail open, not panic) — same posture as any other persisted-field parse in this codebase |

## Change log

### 2026-08-18 — Add Checkpoints 9, 10: close remaining follow-ups from Checkpoints 6-8's reviews

**What changed:** Added Checkpoint 9 (connect-by-live-name on rename — F-5, a real functional gap) and Checkpoint 10 (batched polish pass — F-4, F-6, F-7, all minor nits). Added 1 corresponding `## Success criteria` bullet for Checkpoint 9 (Checkpoint 10 is covered by its own row's `Verifies` column, no new top-level criterion needed for cosmetic fixes).

**Why:** Checkpoints 6-8's reviews surfaced 4 more findings after F-1/F-2/F-3 closed. Surfaced to the user at Phase 3 finalization; user chose "fix now" for F-5 and "fix now, batched" for F-4/F-6/F-7 rather than defer/issue/drop.

**Superseded:** none — additive.

### 2026-08-18 — Add Checkpoints 6, 7, 8: close the three follow-ups surfaced during implementation

**What changed:** Added Checkpoint 6 (per-target status plumbing), Checkpoint 7 (device-identity enrichment end-to-end — wires `stable_id` into the live watcher broadcast), Checkpoint 8 (device-history persistence, unblocking "Recently used"). Added 3 corresponding `## Success criteria` bullets.

**Why:** Checkpoints 3 and 4a each shipped a documented, tested v1 simplification rather than block on scope not yet owned by any checkpoint (F-1: `matches()` wired but live scan never carries `stable_id`; F-2: only the display-primary row shows real per-target status; F-3: "Recently used" has no history source). All three were logged as follow-ups and surfaced to the user at Phase 3 finalization; the user chose "fix now" for all three rather than defer, so they're promoted from the scratchpad's `FOLLOWUPS.md` into the spec proper as real checkpoints with their own success criteria, rather than staying informal.

**Superseded:** none — this is additive, no prior checkpoint's behavior changes.

### 2026-08-17 — Correction: no checkpoint builds device-history persistence; narrow Checkpoint 4b's add-from-recently-used scope

**What changed:** Checkpoint 4b's row no longer describes "add (from recently-used or newly-scanned)" — narrowed to "add (from newly-scanned devices only)". The recently-used re-add / position-append behavior described in the original row is deferred until a device-history persistence mechanism exists.

**Why:** Checkpoint 4a's implementation (commit `db60e1e`) discovered that no checkpoint in this spec — nor the design doc — actually specifies where "recently used" device history (design doc's state (d): "known device from history, NOT currently targeted") is supposed to come from or be persisted. `classify_available_devices` (the read-only classification helper) was built and tested correctly, but its 4a call site has no history data to pass it, so the "recently used" section renders permanently empty. Checkpoint 4b's original wording assumed this data source would already exist by the time it runs — it doesn't, and building device-history persistence (what counts as "history," how long entries are retained, where they're persisted) is its own small design decision, not something to fold silently into 4b's add/remove/reorder scope. Tracked as follow-up `F-3` in the implementation scratchpad; a future spec amendment (or a new checkpoint) should scope the actual history mechanism before "add from recently-used" can be built.

**Superseded:** The original Checkpoint 4b row read: "add (from recently-used or newly-scanned — recently-used re-add appends to the end of the target list, matching today's position-append add order, per the design doc's 'restores original position-append' rule), remove, session-only disconnect, up/down reorder handlers..."

## Implementation log

### Shipped — 2026-08-18

Built across 14 iterations of `/subagent-implementation`, spanning 10 checkpoints (6 original build-order + 2 rounds of follow-up-driven checkpoints added after finalization surfaced review findings). Commits (chronological):

- `4446d9e` — CP1: device descriptor + identity matching (`MidiTargetDescriptor`, `matches()`)
- `9280e07` — CP2: persisted ordered target list, drop `midi-out-device`; fixed a mid-implementation reload-reconnect bug (worker only ever seeded once at construction, not on host restore)
- `b3a91dd` — CP3: worker multi-target fan-out, per-target `Backoff`, passthrough-primary; fixed a mid-implementation reload-truncation bug (`adopt_restored_state()` only pushed the first target)
- `db60e1e` — CP4a: editor target-list skeleton, old single-device picker teardown
- `3822b94` — CP4b: add/remove/disconnect/reorder wired; fixed a mid-implementation bug where any unrelated list edit silently cleared a different target's session-only disconnect
- `61c7458` — CP6: per-target live status for every row, not just the primary (closes F-2)
- `040b367` — CP7: `stable_id` reaches the live device-scan path end-to-end (closes F-1)
- `eed44fc` — CP8: device-history persistence, unblocks "Recently used" (closes F-3)
- `b8bf57d` — CP9: reconnect uses the live-scanned current name after an OS rename, not the stale saved name (closes F-5)
- `c297540` — CP10: polish pass — stale comments, missing malformed-JSON test (closes F-4, F-6, F-7)
- `3fb373d`, `fc05acd`, `07e34e9` — CLAUDE.md + spec doc updates accompanying the above

**Out-of-scope work performed during this build:**
- None beyond what each checkpoint's spec row authorized. Two narrow, explicitly-flagged exceptions were forced by cross-cutting type/field changes: Checkpoint 2's field rename required a 2-line compile-compat patch to `src/editor.rs`'s then-still-live single-device picker (predates this spec); Checkpoint 3's channel-type widening required one call site in `src/editor.rs`. Both logged in `STATE.md` at the time, both minimal.

**Unforeseens — surprises that emerged during implementation:**
- The original 6-checkpoint plan shipped with 3 known, deliberately-scoped v1 simplifications (F-1/F-2/F-3), each because no checkpoint in the spec owned closing them. Rather than leave them as permanent gaps, the user chose "fix now" for all three at finalization, and again for a further round (F-4 through F-7) surfaced by those checkpoints' own reviews — hence checkpoints 6-10 beyond the original plan.
- Two reload/restore-path bugs (Checkpoint 2, Checkpoint 3) and one cross-target state-corruption bug (Checkpoint 4b) were caught by reviewer scrutiny before ever reaching a commit — none were user-reported, all were found by dispatching an independent reviewer against every implementer pass.
- One prior checkpoint's own test (Checkpoint 7's rename-detection test) turned out to pass by construction accident — its fixture happened to register a test port under both the old and new name, so it validated presence-detection but not the actual reconnect-with-new-name behavior Checkpoint 9 later added. Caught and repaired during Checkpoint 9's review.

**Deferred items still open:**
- None. All follow-ups (F-1 through F-7) were resolved within this implementation run.
