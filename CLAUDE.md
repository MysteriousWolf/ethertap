# EtherTap — Persistent AI Coding Guidelines

<atomic-signals>

## Project signals (auto-loaded)

@.claude/project/signals.md

</atomic-signals>

## Real-Time Safety (Non-Negotiable)

`process()` in `src/lib.rs` is called on the **audio thread**.  It must never:

- Allocate heap memory (`Vec::new`, `String::from`, `Box::new`, etc.)
- Block on a mutex (`parking_lot::Mutex::lock()` in the hot path is acceptable
  only because parking_lot is wait-free when uncontended, but prefer atomics)
- Call any blocking I/O or system call
- `unwrap()` on anything that could realistically panic

**Allowed patterns in `process()`:**
- `crossbeam_channel::try_recv()` / `try_send()` — non-blocking, lock-free
- `Arc<AtomicBool/U32/U64>::load/store/swap()` — always safe
- `parking_lot::Mutex::lock()` on `params.fx_slot` — uncontended in practice;
  future work should migrate to `AtomicU8`

## EtherTap Design Philosophy

EtherTap is a **Status-Aware Proxy** with a "Human-in-the-loop" approach:

1. **Quantised Sync** — timing-sensitive operations (Hard Reset) are deferred to
   integer beat boundaries so any audio glitch is rhythmically masked.
2. **Telemetry-only read-back** — the hardware is polled for its current state
   every 3 s, but EtherTap never automatically retries or corrects.  The user
   sees the drift and decides to act.
3. **No surprise automation** — Sync Continuous fires plain syncs; Hard Reset
   only fires when the user explicitly enables it (Manual Only / Auto+Manual).

## Inter-Thread Communication

| Channel | Direction | Type | Notes |
|---|---|---|---|
| `cmd_tx` / `cmd_rx` | audio → network | `crossbeam_channel` | bounded(64), non-blocking |
| `status_tx` / `status_rx` | network → audio | `crossbeam_channel` | bounded(64), non-blocking |
| trigger params (`connect_to_last`, `disconnect`, `force_sync_rate`, `force_sync_phase`, `audit_slots`) | editor/host → audio | momentary `BoolParam` | editor pulses via `ParamSetter`; `process()` consumes the rising edge then self-resets via `context.set_parameter(param, false)` |
| `auto_reconnect_atom` | host → network | `Arc<AtomicBool>` | mirrored from the `auto_reconnect` param each buffer; worker polls it to self-connect / rescan |
| `last_device` | network ↔ persisted params | `Arc<Mutex<(String, String)>>` | device (name, model) write-through; worker-thread only, never touched by `process()` |
| `last_slot_types` | network ↔ persisted params | `Arc<Mutex<[i32; 8]>>` | slot audit write-through; worker-thread only. Seeded back into `slot_types` by `initialize()` |
| `scan_health` | network → editor | `Arc<AtomicU8>` | `ScanHealth` discriminant; tints the Scan control when probes go unanswered |
| `hardware_float` | network → editor | `Arc<AtomicU32>` | f32 bits via `f32::to/from_bits` |
| `host_bpm` | audio → editor | `Arc<AtomicU32>` | f32 bits |
| `tx/rx_activity_ts` | audio → editor | `Arc<AtomicU64>` | ms since epoch for LED pulse |
| `midi_out_targets` | editor ↔ persisted params | `Arc<Mutex<String>>` | `#[persist = "midi-out-targets"]` in `src/params.rs`; JSON-encoded `Vec<MidiTargetDescriptor>`, ordered = user's target-list order |
| `device_change_tx` / `device_change_rx` | editor → worker | `Sender<Vec<MidiTargetDescriptor>>` / `Receiver<Vec<MidiTargetDescriptor>>` | full-list REPLACE; also pushed by `adopt_restored_state()` on session reload. Worker merges via `merge_targets()` in `src/midi_clock.rs`, preserving connection/suppressed state for descriptors still present |
| `disconnect_tx` / `disconnect_rx` | editor → worker | `Sender<MidiTargetDescriptor>` / `Receiver<MidiTargetDescriptor>` | bounded(16); session-only disconnect — worker matches via `midi_watcher::matches()` and calls `Target::suppress()`; does not touch `midi_out_targets`, clears on restart or remove+re-add |
| `midi_out_device_autopick` | worker → editor | `Arc<Mutex<Option<String>>>` | mirrors `last_device`'s pattern; read by `current_out_device_display()` in `src/editor.rs`, preferred over the persisted field's first entry |
| `midi_bridge_connected` / `midi_bridge_connecting` | worker → editor | `Arc<AtomicBool>` | (`bridge_connected`/`bridge_connecting` inside `MidiClockWorker`) derived from the "display primary" target (index 0 of the ordered list, any type); distinct from the "passthrough primary" (first HARDWARE entry, used for MIDI input bridging via `try_connect_in`), which is `src/midi_clock.rs`-internal only (`passthrough_primary_idx`) |
| `midi_target_status` | worker → editor | `Arc<Mutex<Vec<TargetStatus>>>` | one entry per live target (`TargetStatus { descriptor, state: Connected/Connecting/Absent }`); editor looks up each row by descriptor-match (`midi_watcher::matches()`), not index — the persisted list and the worker's live list can momentarily disagree in order/length mid-reorder/mid-add, and index alignment would risk showing row N the wrong device's status during that window |
| `midi_out_history` | worker ↔ persisted params | `Arc<Mutex<String>>` | `#[persist = "midi-out-history"]` in `src/params.rs`; JSON-encoded `Vec<MidiTargetDescriptor>`, capped at 20, LRU-by-last-seen (dedup via `matches()` always moves the touched entry to the end, so eviction is always index 0); written from the worker's `device_watch_rx` arm on every real watcher broadcast, read by the editor's "recently used" add-device list |

**Never** add a `std::sync::Mutex` or `tokio::sync::Mutex` to the hot path.

## nice-plug-iced API Notes (Elm-style, iced 0.14)

- Widgets are stateless functions (`button(content)`, `text_input(placeholder, value)`)
  — no per-widget `button::State`/`TextInput::State` fields to thread through
- `view(&self)` — takes `&self`, not `&mut self`; state lives in `Message`-driven updates
- `WindowState::from_size(LogicalSize::new(w, h))` — not `IcedState::from_size(w, h)`
- Fonts are resolved by `(family, weight, style)` against bytes registered via
  `Application::font()` — the family name must match the font file's own `name`
  table (id 1), not an arbitrary label (see `src/editor.rs` Fonts section)
- `ProcessContext::set_parameter()` **is** implemented — via the fork's patch — used
  only inside `process()`: momentary-trigger self-reset and telemetry write-back to the
  host (see Inter-Thread table). UI→audio stays on `ParamSetter` as before
- `vst-runtime` harness drives params/state through the fork's `_internal_set_normalized_value`
  / `_internal_update_smoother` setters (upstream renamed these from the old `pub(crate)` names)

## Commit Standards

All commits must use **Capitalized Imperative Verbs**:  
`Add`, `Fix`, `Improve`, `Implement`, `Update`

Examples:
- `Implement hardware telemetry poll loop`
- `Add BPM settle detection for Sync on Change`
- `Fix Hard Reset quantisation at beat boundary`

## OSC Quick Reference

```
bpm_to_float(bpm) = (60_000 / bpm / 3_000).clamp(0, 1)   // = 20/bpm
float_to_bpm(f)   = 20.0 / f

/fx/{slot}/par/02  float  — delay time for DLY (type 10) — confirmed by X32Tap.c
                            (mix=par/01, time=par/02)
/fx/{slot}/par/01  float  — delay time for 3TAP/4TAP/MODD/D/RV/D/CR/D/FL (types 11/12/26/21/24/25)
                            (time is the first effect param; confirmed fxparse1.c)
/fx/{slot}/type    —      — query effect type (DLY=10, 3TAP=11, 4TAP=12, MODD=26,
                            D/RV=21, D/CR=24, D/FL=25)
/fxrtn/{slot}/mix/on  int — 0=mute, 1=unmute
/info              —      — heartbeat / connectivity probe
```

## Documentation surfaces

| Path | Covers | Voice |
|------|--------|-------|
| `README.md` | project overview, install, mixer connection / setup | atomic-prose |
