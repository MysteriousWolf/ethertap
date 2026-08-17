# Multi-output MIDI clock

## Problem

MIDI clock out is single-device today: one `current_device: Option<String>`, one `phys_out: Option<PhysOutput>` in `MidiClockWorker` (`src/midi_clock.rs`). Users running multiple downstream devices (e.g. two hardware mixers, or a mixer + a hardware sequencer) currently must run separate EtherTap instances or manually re-patch. They want one plugin instance fanning the same clock signal out to several devices at once, with reconnection that survives device dropout, OS port renames, and patch changes — without EtherTap ever auto-connecting to something the user didn't ask for (CLAUDE.md: "No surprise automation").

## Goals / Non-goals

**Goals**
- Fan the same `ClockMsg::Tick` stream out to N simultaneously connected physical/loopback outputs.
- Per-target reconnect: a target that disappears keeps being retried (subject to backoff) while present targets stay connected; one target's failure never blocks another's.
- Device identity survives OS port renames on macOS (CoreMIDI exposes a stable `unique_id`); other platforms/backends fall back to name matching, same as today.
- Editor: explicit, user-curated, drag-reorderable target list. Distinguishes "connected", "connecting", "known but absent" targets, and separately offers previously-used-but-not-targeted devices for quick re-add.
- Persist the target list (ordered, by descriptor) across host reload / DAW restart.

**Non-goals**
- No change to RT `process()` contract — this is entirely worker/editor-side.
- No change to the OSC/network worker or `MockMixer` test fixture.
- No per-target independent phase/BPM — one clock stream, same tick timing, to every target (matches today's single-stream architecture; independent per-target timing is out of scope).
- No cross-DAW-restart persistence of *manual disconnect* (see Manual disconnect below) — only target-list *membership* persists.
- Passthrough (MIDI input bridging) is not extended to multi-input fan-in; see Passthrough below for the reduced but explicit contract.

## Device identity

### Current state
`enumerate_devices()` (`src/midi_watcher.rs:220`) calls `coremidi::Destinations` → `display_name()` only. No stable ID is read anywhere in the codebase today (confirmed: `coremidi::Destination::unique_id()` is available in the `coremidi = "0.9"` dependency but unused). Matching everywhere else (`handle_port_scan`, `try_connect_out/in`, `midi_loopback` registry) is name-string equality.

### Descriptor

```rust
pub struct MidiTargetDescriptor {
    pub name: String,           // display name — always present, used for UI + as the sole
                                 // matching key on non-macOS / loopback ports
    pub stable_id: Option<u32>, // coremidi unique_id() — macOS hardware destinations only
}
```

- **macOS hardware destinations**: `stable_id = Some(coremidi::Destination::unique_id())`. Matching: `stable_id` equality if both sides have `Some` and they're equal → same device, even if `name` changed (OS rename, firmware update). If `stable_id` is `Some` on the descriptor but the currently-enumerated port with a matching name has a *different* `unique_id` (device replaced, e.g. two identical-model devices swapped), that's a **name match but not identity match** — treat as a different device (do not silently reconnect to it); surface as a distinct "known but absent" entry rather than auto-adopting the new port under the old descriptor. Rationale: CLAUDE.md's "no surprise automation" — silently rebinding a saved target to a different physical device the first time two look alike is exactly the kind of surprise the design forbids.
- **`midi_loopback` registry ports**: registry is name-keyed only (`midi_loopback::connect(name)`); `stable_id = None` always.
- **Non-macOS hardware** (midir enumeration only, no coremidi): `stable_id = None` always. Matching falls back to name equality, identical to current behavior — this is a fallback, not a regression, since today's behavior is 100%-name-based everywhere.
- **Windows/Linux future stable-ID sources** (e.g. ALSA client:port, WinMM device path) are an explicit non-goal here; the `Option<u32>` field and the "prefer stable_id, else name" matching rule leaves room to add them later without changing the persistence format or matching algorithm.

### Matching algorithm (used everywhere a target is checked against the live port list)

```
fn matches(target: &MidiTargetDescriptor, live: &MidiTargetDescriptor) -> bool {
    match (target.stable_id, live.stable_id) {
        (Some(a), Some(b)) => a == b,     // stable ID wins when both sides have one
        _ => target.name == live.name,    // else name fallback
    }
}
```

This one function replaces every `name == device_name` presence check in `handle_port_scan` today.

## State taxonomy

Five states per known device, driving the editor's icon/list placement:

| # | State | Definition | Icon intent |
|---|-------|------------|--------------|
| a | Target · connected | In target list, port present, `PhysOutput` open | solid/lit connected icon (existing "Active" style) |
| b | Target · connecting | In target list, port present, connection attempt in flight | existing "connecting" spinner/pulse style |
| c | Target · absent | In target list, port NOT present in live scan | **new** distinct icon — "waiting to reconnect" (e.g. dimmed/outline plug or a clock-badge on the device icon) — this is the icon the user explicitly asked for |
| d | Known · not targeted | In device history (previously a target, or previously connected ad hoc) but currently removed from the target list | shown in a separate "recently used" section, plain "add" affordance, no connection icon |
| e | Available · new | Present in live scan, never seen before (not in history) | shown in the scan/available section, plain "add" affordance |

State c is intentionally distinct from "manually disconnected" (see below) — c always means "EtherTap wants this device connected and will retry it," which is true whether the device merely unplugged itself or the user disconnected it in a *previous* session (disconnect does not persist — see below), or it's the very first scan after host load before the port shows up.

## Manual disconnect vs. target-list membership

Two independent, differently-scoped actions:

1. **Remove from target list** — persisted. The device drops out of the target list entirely; it becomes state (d) if it has history, or disappears if it never had any (shouldn't happen — anything ever added has history). No reconnect attempts.
2. **Disconnect (session-only)** — NOT persisted. User clicks "disconnect" on a currently-connected target without removing it from the list. EtherTap stops trying to reconnect that target *for the remainder of this session* (in-memory suppression flag per target, mirroring `auto_connect`'s "no surprise automation" posture — an explicit user action, honored until the next natural reset point). Reloading the plugin / restarting the DAW clears this flag — the target list is re-read from scratch and every entry starts eligible for reconnect again, gated as always by the existing `auto_connect` toggle for *initial* connection and by present-in-target-list for *ongoing* reconnect. This matches the explicit user requirement ("surviving DAW restarts is NOT required to persist as disconnected").

This means the worker needs one additional per-target piece of session state beyond the persisted descriptor: a `suppressed: bool` (in-memory only, default `false`, set by an explicit editor "disconnect" action, cleared only by removing+re-adding the target or by process restart).

## Passthrough (MIDI input bridging)

Today: 1:1, the same device selected for clock-out also supplies passthrough input (`try_connect_in`). With N outputs this 1:1 relationship breaks — there is no single "the" device anymore.

**Decision**: passthrough follows one designated **primary** target — the first entry in the ordered target list (position 0) that is a hardware device (loopback ports never support passthrough today, per `try_connect_in`'s existing loopback short-circuit). This is the least surprising rule for existing single-device users: if they add exactly one hardware device, behavior is unchanged. Reordering the list changes which target is primary; the editor should reflect which target currently holds the passthrough role (e.g. a small "bridge" badge on that entry) so it's never ambiguous. If the primary target is absent/disconnected, passthrough is simply off until it reconnects or a new primary is chosen by reorder — no fallback to a secondary target, to avoid silently switching input sources underneath the user.

This is called out explicitly per the non-goal note: existing single-device users see zero behavior change (one target = same as today); multi-target users get one explicit, visible rule instead of implicit fan-in.

## Persistence format

Existing pattern: `#[persist = "midi-out-device"] midi_out_device: Arc<Mutex<Option<String>>>` (`src/params.rs:209`) — VST3 host state save/restore serializes it as a plain string field, framework-owned.

For an ordered list of descriptors, follow the same "persisted `String`, worker-side ordinary type" shape used elsewhere in this codebase for structured persisted state (`last_slot_types: Arc<Mutex<[i32; 8]>>`, mixer's slot audit) — but since a `Vec<MidiTargetDescriptor>` isn't a fixed-size array, persist it as a JSON-encoded string:

```rust
#[persist = "midi-out-targets"]
midi_out_targets: Arc<Mutex<String>>, // JSON: Vec<MidiTargetDescriptor>, order = user's drag order
```

Serialize/deserialize with `serde_json` (confirmed already a direct dependency — `Cargo.toml:35`) at the two existing write-through points: editor add/remove/reorder handlers write the new JSON immediately (mirrors `SelectMidiDevice`'s current write-through at `src/editor.rs:1045`), and `initialize()`/`adopt_restored_state()` deserializes it once at load to seed `MidiClockWorker`'s initial target list, replacing today's single `initial_device: Option<String>` seed (`src/lib.rs:316`).

The existing single-string `midi-out-device` persisted param is superseded, not kept in parallel — no migration shim (CLAUDE.md: no backwards-compat hacks for internal state; VST3 state from a pre-multi-output session simply won't carry the old field forward, which is acceptable for a plugin, not a user-facing data-loss migration).

## Worker shape (conceptual, not prescriptive — spec/implementer decide exact types)

`phys_out: Option<PhysOutput>` becomes a keyed collection, one connection attempt/backoff/status per target:

- Each target carries its own `Backoff` instance (today: one shared `Backoff` for the single device) — one flapping device must not throttle reconnect attempts for a healthy one.
- `handle_port_scan`'s single presence-check/connect/disconnect logic runs once per target in the list against the live port set, using the matching algorithm above.
- `bridge_connected`/`bridge_connecting` (today: two `AtomicBool`) become per-target status — the editor needs to render state (a)/(b)/(c) independently per row. Likely shape: a small per-target status enum shared via a `parking_lot::Mutex<Vec<TargetStatus>>` write-through (mirrors `last_device`/`last_slot_types`'s existing worker→editor Mutex pattern; a full lock-free per-target atomic scheme is not warranted at this list size and update frequency — status changes on connect/disconnect events, not per-tick).
- `ClockMsg::Tick` fan-out: iterate connected targets, `send()` to each; a single target's send failure disconnects only that target (mirrors today's single-target `phys_out = None` on send failure), never breaks the loop for the others.

## Editor UI/UX

Explicit, drag-reorderable target list (user's stated preference: option 2 — explicit add/remove, not implicit checkbox-toggle-only — with drag support). Two-section layout:

1. **Targets** (ordered, drag-to-reorder, position 0 = passthrough-primary when it's hardware): each row shows name, state icon (a/b/c above), a "bridge" badge on the primary, and a remove (✕) / disconnect action.
2. **Available to add**, itself split:
   - *Recently used* (state d — known, not currently targeted) — one-click re-add, restores original position-append (goes to end of target list).
   - *New devices* (state e — live-scanned, no history) — one-click add.

No new drag-reorder primitive exists elsewhere in the editor today (grounding found none) — spec loop should treat drag-reorder as new editor-side UI work, scoped to this list only, using whatever `nice-plug-iced` 0.14 supports for pointer-drag + reorder (subagent should check nice-plug-iced's widget set before committing to an approach; a simple up/down-arrow reorder is an acceptable fallback if true drag-and-drop isn't cleanly supported by the iced version pinned here, and should be flagged as an open question / approach choice in the spec rather than assumed).

## Approaches considered

| # | Approach | Pros | Cons |
|---|----------|------|------|
| A | Keyed `HashMap<TargetKey, PhysOutput>` + per-target `Backoff`, driven by an ordered `Vec<MidiTargetDescriptor>` for UI order | Matches existing worker patterns (small, explicit, testable `handle_port_scan`-style functions); order lives only where it's needed (UI + primary selection), not duplicated in the connection map | Two data structures to keep in sync (order list + connection map) |
| B | Single `Vec<(MidiTargetDescriptor, Option<PhysOutput>, Backoff, TargetStatus)>`, order is the vec order | One structure, order and connection state always consistent | Linear scan on every port-scan tick (fine at expected list sizes — a handful of devices — but couples "find by descriptor" to O(n); acceptable, not a real cost) |
| C | Spawn N independent sub-workers (one thread per target) | Total isolation — one target's thread panic/stall can't affect another | Massive complexity increase (N threads, N sets of channels) for no realistic benefit at this scale; over-engineered for "a handful of MIDI outputs" |

## Recommendation

**Approach B** — single ordered `Vec` carrying descriptor + connection state + per-target backoff + status. Simpler invariant (order and connection state can never drift apart), the O(n) scan is irrelevant at realistic target-list sizes (single digits), and it minimizes the diff against today's single-`Option` worker fields — each becomes "the same field, but a per-entry field in a small Vec" rather than a wholesale re-architecture. Approach C is rejected as disproportionate (see table). Approach A is a reasonable alternative if the spec loop's implementer finds the linked-structure sync in B awkward in practice — leaving that as an implementer judgment call, not a hard design mandate.

## Open questions

Resolved during spec authoring (`docs/spec/multi-output-midi-clock.md`):
- `nice-plug-iced` (via `iced_baseview` 0.4.0 → `iced_widget` 0.14.2) has no reorderable-list/drag widget — v1 ships up/down-arrow reorder buttons, not pointer drag-and-drop.
- No target-list size cap — YAGNI, no evidence one is needed at expected list sizes.
