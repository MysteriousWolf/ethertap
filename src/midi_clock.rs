/// Background MIDI clock + bridge worker.
///
/// # BPM accuracy — why we use the burst approach
///
/// MIDI receivers determine tempo by **counting how many 0xF8 bytes arrive per
/// beat window**, not by measuring the inter-pulse interval.  Sending exactly
/// 24 pulses per quarter note gives the correct BPM regardless of when within
/// the beat the burst arrives.
///
/// Using `std::thread::sleep` to space pulses *appears* cleaner but breaks BPM
/// accuracy: the OS scheduler on macOS/Linux overshoots sleeps by 0.5–2 ms.
/// At 120 BPM (24 PPQ, 20.8 ms interval) a 1 ms overshoot makes the receiver
/// report ~114 BPM — 5 BPM low.  More importantly, if the worker sleeps between
/// every tick it consumes the channel slower than the audio thread fills it;
/// the bounded channel saturates within minutes and `try_send` starts silently
/// dropping ticks, killing the clock entirely.
///
/// # Phase sync — resync gap on BPM change
///
/// When the DAW BPM changes by more than 0.5 BPM the worker inserts a silence
/// gap (no 0xF8 bytes) sized to 1.5 beats, floored at 1 500 ms and capped at
/// 3 000 ms.  Receivers detect the missing pulses, reset their tempo-averaging
/// filter, and snap to the new BPM immediately on the first burst after the
/// gap.  Resumption is held until the next beat-boundary tick so the receiver's
/// pulse counter is aligned with the DAW click track.
///
/// When transport starts from stopped (`TransportStart`) there is no silence
/// gap — we simply hold off until the next beat boundary so the first 0xF8
/// always lands on a quarter-note edge that the DAW metronome is also clicking.
///
/// No MIDI Start / Stop / Continue messages are sent — those travel back into
/// the DAW through the virtual port and would inadvertently stop/start playback.
///
/// # Bridge / passthrough
///
/// When a physical MIDI output device is selected the worker also opens the
/// matching MIDI input and forwards every non-clock byte through the virtual
/// port, making it a transparent proxy.
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use nice_plug::{nice_error, nice_log, nice_trace, nice_warn};

use crate::midi_watcher::{self, MidiTargetDescriptor};

// ─── Constants ────────────────────────────────────────────────────────────────

/// Minimum silence inserted after `BpmChanged`.  1 500 ms ≈ 3× the former
/// 500 ms — gives sluggish receivers (some Behringer units need >800 ms) a
/// clean window to detect the gap and reset phase.
const MIN_RESYNC_GAP_MS: u64 = 1_500;

/// Maximum silence cap.  At very slow BPM (≤13) the 1.5-beat formula would
/// exceed 4 500 ms.  Receivers that implement a "no clock = stopped" timeout
/// (typically 2–5 s) would misinterpret such a long gap as a transport stop
/// and emit a spurious MIDI Start on resumption.  3 000 ms is safely below
/// common timeouts while still being long enough for all known receivers.
const MAX_RESYNC_GAP_MS: u64 = 3_000;

/// Gap duration expressed in beats.  Must be > 1.0 to guarantee at least one
/// *full* silent beat regardless of where within the current beat the gap
/// starts.  1.5 beats is the smallest value that satisfies this and is long
/// enough for receivers that count multiple missing pulses before resetting.
const BEATS_IN_GAP: f64 = 1.5;

const CLOCK_BYTE: &[u8] = &[0xF8];

/// Log one debug line every N ticks (4 beats @ 24-PPQ = 96 ticks).
const DEBUG_LOG_INTERVAL_TICKS: u64 = 96;

/// Rolling window size for timing statistics.  256 pulses ≈ 10.7 beats @ 120 BPM.
/// Gives a meaningful p99 (≥100 samples needed) within ~5 s of starting playback.
const STAT_WINDOW: usize = 256;

// ─── Timing stats ─────────────────────────────────────────────────────────────

/// Jitter statistics computed from a rolling 256-pulse window.
/// All `_us` fields are in microseconds (absolute deviation from mean interval).
///
/// Interpretation:
/// - `p50_us` — half of all pulses deviate by less than this  (median jitter)
/// - `p95_us` — 5 % of pulses deviate by more than this
/// - `p99_us` — 1 % of pulses deviate by more than this  (worst 1 %)
/// - `max_us` — single worst pulse in the current window
#[derive(Default, Clone, Copy, Debug)]
pub struct ClockStats {
    pub interval_us: u32, // mean inter-pulse interval
    pub p50_us: u32,      // 50th-percentile jitter (median)
    pub p95_us: u32,      // 95th-percentile jitter
    pub p99_us: u32,      // 99th-percentile jitter
    pub max_us: u32,      // peak jitter in current window
    pub sample_n: u32,    // samples currently in window (≤ 256)
}

/// Lock-free version of `ClockStats` for sharing between the RT-priority MIDI
/// worker (writer) and the editor GUI thread (reader).  Replacing
/// `Mutex<ClockStats>` eliminates the mutex acquisition on the RT thread.
#[derive(Default)]
pub struct AtomicClockStats {
    pub interval_us: AtomicU32,
    pub p50_us: AtomicU32,
    pub p95_us: AtomicU32,
    pub p99_us: AtomicU32,
    pub max_us: AtomicU32,
    pub sample_n: AtomicU32,
}

impl AtomicClockStats {
    pub fn store(&self, s: &ClockStats) {
        self.interval_us.store(s.interval_us, Ordering::Relaxed);
        self.p50_us.store(s.p50_us, Ordering::Relaxed);
        self.p95_us.store(s.p95_us, Ordering::Relaxed);
        self.p99_us.store(s.p99_us, Ordering::Relaxed);
        self.max_us.store(s.max_us, Ordering::Relaxed);
        self.sample_n.store(s.sample_n, Ordering::Relaxed);
    }

    pub fn load(&self) -> ClockStats {
        ClockStats {
            interval_us: self.interval_us.load(Ordering::Relaxed),
            p50_us: self.p50_us.load(Ordering::Relaxed),
            p95_us: self.p95_us.load(Ordering::Relaxed),
            p99_us: self.p99_us.load(Ordering::Relaxed),
            max_us: self.max_us.load(Ordering::Relaxed),
            sample_n: self.sample_n.load(Ordering::Relaxed),
        }
    }
}

// ─── Clock message ────────────────────────────────────────────────────────────

/// Which grid boundary the worker holds for before resuming clock output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignTarget {
    /// No hold — forward ticks immediately.
    None,
    /// Hold until the next quarter-note boundary.
    Beat,
    /// Hold until the next bar downbeat.
    Bar,
}

#[derive(Debug, Clone, Copy)]
pub enum ClockMsg {
    /// A single 0xF8 clock pulse.
    /// `on_beat` is true when this tick falls exactly on a quarter-note boundary
    /// (tick_index % ppq == 0); `on_bar` is true when it additionally falls on a
    /// bar downbeat.  Both are used to phase-align resumption after a gap.
    Tick { on_beat: bool, on_bar: bool },

    /// BPM changed significantly (> 0.5 BPM).
    /// Worker inserts a 1 500 ms silence, then waits for the next beat-boundary
    /// tick before resuming, giving receivers a clean phase-locked restart.
    BpmChanged { new_bpm: f64 },

    /// User-driven phase realignment (phase-sync mode switched, or Force Phase
    /// pressed).  Same silence gap as `BpmChanged`, but resumption is held until
    /// the next *bar* downbeat rather than the next beat, so the clock restarts
    /// on the DAW's downbeat after a pause of a few beats.
    PhaseAlign { bpm: f64 },

    /// Transport moved from stopped → playing.
    /// No silence gap is inserted; the worker simply holds off until the next
    /// beat-boundary tick so the first 0xF8 is phase-aligned with the DAW click.
    TransportStart,

    /// Transport stopped.  Gates all pending ticks so that 0xF8 pulses queued
    /// in the channel before the stop do not reach the output after transport
    /// halts.  The next `TransportStart` re-arms phase alignment.
    Stop,
}

// ─── Worker struct ────────────────────────────────────────────────────────────

pub struct MidiClockWorker {
    enabled: Arc<AtomicBool>,
    /// When true, auto-pick + connect the first available physical MIDI
    /// device whenever a port scan finds none currently selected. Mirrors
    /// the mixer's `connect_to_last` reconnect posture. Default OFF.
    auto_connect: Arc<AtomicBool>,
    clock_rx: Receiver<ClockMsg>,
    /// Full target-list replace channel — fed by the pre-multi-output editor
    /// picker (`src/editor.rs`'s `SelectMidiDevice`, torn down in Checkpoint
    /// 4a) and by `EtherTap::adopt_restored_state()`'s mid-session state
    /// restore (undo, preset reload, DAW project reopen with instance
    /// reuse). Carries the FULL ordered target list on every send — an empty
    /// `Vec` clears the list. Widened from a single-device `Option<String>`
    /// compat shape (Checkpoint 3 iteration 1) because that shape could only
    /// carry one target through the restore path, silently truncating any
    /// persisted list beyond its first entry. Checkpoint 4b's real
    /// add/remove/reorder editor channel(s) supersede this.
    device_change_rx: Receiver<Vec<MidiTargetDescriptor>>,
    /// Session-only manual-disconnect channel (Checkpoint 4b). The editor's
    /// "disconnect" action sends the descriptor of the target to suppress —
    /// deliberately NOT `device_change_rx`, whose full-list-replace semantics
    /// would make "disconnect but keep in list" indistinguishable from
    /// "remove". Matched against the live target list via
    /// [`midi_watcher::matches`] and calls `Target::suppress()` on the first
    /// match; does not touch the persisted `midi_out_targets` field (design
    /// doc: "Manual disconnect vs. target-list membership").
    disconnect_rx: Receiver<MidiTargetDescriptor>,
    /// Session-only manual-reconnect channel — counterpart to
    /// `disconnect_rx` above. The editor's "reconnect" action (shown only on
    /// a row the worker has published as [`TargetLiveState::Suppressed`])
    /// sends the descriptor to un-suppress. Matched via
    /// [`midi_watcher::matches`] and calls `Target::unsuppress()` on the
    /// first match, mirroring `disconnect_rx`'s handling exactly.
    reconnect_rx: Receiver<MidiTargetDescriptor>,
    device_watch_rx: Receiver<Vec<MidiTargetDescriptor>>,
    initial_targets: Vec<MidiTargetDescriptor>,
    /// Display/GUI status, derived from `targets[0]` (any type — hardware or
    /// loopback), matching the still-live single-device picker's "first
    /// entry is the displayed one" convention (`current_out_device_display`,
    /// Checkpoint 2). NOT the passthrough-primary rule below, which is
    /// hardware-only.
    bridge_connected: Arc<AtomicBool>,
    bridge_connecting: Arc<AtomicBool>,
    /// Per-target connection status write-through (Checkpoint 6) — every
    /// entry in the ordered target list, not just index 0. Mirrors
    /// `last_device`/`last_slot_types`'s worker-thread-only-mutation,
    /// short-lived-lock-scope pattern (CLAUDE.md's Inter-Thread
    /// Communication table). Never touched by `process()`.
    target_status: Arc<parking_lot::Mutex<Vec<TargetStatus>>>,
    /// Shared timing statistics — written by this worker, read by the editor.
    pub clock_stats: Arc<AtomicClockStats>,
    /// Pulses per quarter note — used to gate stats updates at beat boundaries.
    pub midi_ppq: u8,
    /// GUI-visible device selection — write-through target for auto-connect
    /// picks, mirroring the network worker's `last_device` pattern (see
    /// CLAUDE.md). Read by the editor's Select button / device picker.
    midi_out_device: Arc<parking_lot::Mutex<Option<String>>>,
    /// Persisted device-history write-through (Checkpoint 8) — JSON-encoded
    /// `Vec<MidiTargetDescriptor>`, mirrors `midi_out_targets`'s exact shape.
    /// Updated on every `device_watch_rx` broadcast (every live-scanned
    /// device, whether ever targeted or not — see `record_seen_devices`'s
    /// doc for why the watcher-broadcast arm is the write site, not the
    /// editor's add action). Worker-thread-only mutation, short-lived lock
    /// scope, same posture as `last_device`/`last_slot_types`; never touched
    /// by `process()`.
    device_history: Arc<parking_lot::Mutex<String>>,
    /// Persisted target-list write-through (Checkpoint 9) — the SAME
    /// `Arc<Mutex<String>>` backing `params.midi_out_targets` (`src/lib.rs`
    /// passes `params.midi_out_targets.clone()` directly, exactly mirroring
    /// how `device_history` above is threaded from `params.midi_out_history`
    /// — no separate `Plugin`-level Arc needed). `scan_one_target` writes the
    /// corrected name here after connecting a `stable_id`-matched target
    /// under a renamed live port, so a future restart starts from the
    /// corrected name instead of re-discovering the rename via `stable_id`
    /// matching on every session. Worker-thread-only mutation, short-lived
    /// lock scope, same posture as `last_device`/`last_slot_types`; never
    /// touched by `process()`.
    midi_out_targets: Arc<parking_lot::Mutex<String>>,
}

impl MidiClockWorker {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        enabled: Arc<AtomicBool>,
        auto_connect: Arc<AtomicBool>,
        clock_rx: Receiver<ClockMsg>,
        device_change_rx: Receiver<Vec<MidiTargetDescriptor>>,
        disconnect_rx: Receiver<MidiTargetDescriptor>,
        reconnect_rx: Receiver<MidiTargetDescriptor>,
        device_watch_rx: Receiver<Vec<MidiTargetDescriptor>>,
        initial_targets: Vec<MidiTargetDescriptor>,
        bridge_connected: Arc<AtomicBool>,
        bridge_connecting: Arc<AtomicBool>,
        target_status: Arc<parking_lot::Mutex<Vec<TargetStatus>>>,
        clock_stats: Arc<AtomicClockStats>,
        midi_ppq: u8,
        midi_out_device: Arc<parking_lot::Mutex<Option<String>>>,
        device_history: Arc<parking_lot::Mutex<String>>,
        midi_out_targets: Arc<parking_lot::Mutex<String>>,
    ) -> Self {
        Self {
            enabled,
            auto_connect,
            clock_rx,
            device_change_rx,
            disconnect_rx,
            reconnect_rx,
            device_watch_rx,
            initial_targets,
            bridge_connected,
            bridge_connecting,
            target_status,
            clock_stats,
            midi_ppq,
            midi_out_device,
            device_history,
            midi_out_targets,
        }
    }

    pub fn run(self) {
        use midir::MidiOutput;
        // A MidiOutput handle is only needed for the macOS/Linux "publish our
        // own virtual port" feature below. Its absence (e.g. no ALSA seq
        // device) must not prevent the platform-independent phys_out /
        // loopback bridge from starting.
        let output = match MidiOutput::new("EtherTap") {
            Ok(o) => Some(o),
            Err(e) => {
                nice_warn!("[EtherTap] MIDI clock: virtual port host init failed: {e}");
                None
            }
        };

        run_worker(self, output);
    }
}

// ─── Physical output: hardware midir port or in-process loopback ─────────────

/// A connected `phys_out` device — either a real midir hardware port or a
/// registered [`midi_loopback`] port. Loopback ports are interchangeable with
/// hardware ports from the worker's point of view (see
/// `docs/spec/cross-platform-midi-clock.md`, Approach C).
enum PhysOutput {
    Hardware(midir::MidiOutputConnection),
    Loopback(Sender<Vec<u8>>),
}

impl PhysOutput {
    /// Send a MIDI message. Mirrors `midir::MidiOutputConnection::send`'s
    /// error-as-disconnect semantics: a loopback send failure (port full or
    /// its receiver dropped) is treated the same as a hardware send failure.
    fn send(&mut self, message: &[u8]) -> Result<(), ()> {
        match self {
            PhysOutput::Hardware(conn) => conn.send(message).map_err(|_| ()),
            PhysOutput::Loopback(tx) => tx.try_send(message.to_vec()).map_err(|_| ()),
        }
    }
}

// ─── Multi-target fan-out (Checkpoint 3) ──────────────────────────────────────
//
// Approach B (docs/design/multi-output-midi-clock.md, "Approaches"): one
// ordered `Vec<Target>`, order == user's target-list order. Each entry owns
// its own connection state and `Backoff`, so a flapping/absent target never
// throttles reconnect attempts for a healthy one, and reordering the list is
// exactly "reorder this Vec" with no separate index to keep in sync.

/// One entry in the ordered target list: descriptor + its own connection
/// state, `Backoff`, and session-only manual-disconnect flag.
struct Target {
    descriptor: MidiTargetDescriptor,
    phys_out: Option<PhysOutput>,
    /// Only ever `Some` for the passthrough-primary target (first hardware
    /// entry in list order) — see `try_connect_in`'s call sites below.
    phys_in: Option<midir::MidiInputConnection<()>>,
    backoff: crate::reconnect::Backoff,
    /// True while a connection attempt for this target is in flight —
    /// mirrors the old single-target `bridge_connecting` atomic, but
    /// per-target now.
    connecting: bool,
    /// Session-only manual disconnect (design doc: "Manual disconnect vs.
    /// target-list membership"). Default `false`; set by an explicit editor
    /// "disconnect" action. Not persisted — a reload clears every target's
    /// flag. No editor UI can reach `Target::suppress` yet (Checkpoint 4b's
    /// job); the field and its enforcement in `scan_one_target`/the `Tick`
    /// fan-out are wired in now so 4b only has to add a caller.
    suppressed: bool,
}

/// Per-target live connection state — the worker→editor write-through
/// counterpart of `TargetRowState` in `src/editor.rs` (design doc's states
/// a/b/c). Distinct from `TargetRowState` because that type lives in the
/// editor crate module and carries UI-only semantics; this one is the plain
/// data the worker publishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetLiveState {
    /// (a) `phys_out` open.
    Connected,
    /// (b) a connection attempt is in flight.
    Connecting,
    /// (c) neither of the above — absent from the live port scan, or
    /// cooling down after a failed attempt.
    Absent,
    /// User-initiated session disconnect (`Target::suppress()`), distinct
    /// from `Absent` — the editor uses this to show a "reconnect" action
    /// instead of just an inert "waiting to reconnect" icon.
    Suppressed,
}

/// One entry of the worker→editor per-target status write-through (Checkpoint
/// 6). Carries the descriptor alongside the state so the editor can key by
/// descriptor-match (`midi_watcher::matches`) rather than by index — see
/// `Plugin::midi_target_status`'s field doc in `src/lib.rs` for why index
/// alignment was rejected.
#[derive(Debug, Clone)]
pub struct TargetStatus {
    pub descriptor: MidiTargetDescriptor,
    pub state: TargetLiveState,
}

impl Target {
    fn new(descriptor: MidiTargetDescriptor) -> Self {
        Self {
            descriptor,
            phys_out: None,
            phys_in: None,
            backoff: crate::reconnect::Backoff::new(1000, 10000),
            connecting: false,
            suppressed: false,
        }
    }

    /// Session-only manual disconnect — stops reconnect attempts and tears
    /// down any live connection for this target until the target list is
    /// next rebuilt (add/remove/reorder, or process restart). Reached from
    /// the `disconnect_rx` select-loop arm below — the editor's "disconnect"
    /// action (Checkpoint 4b).
    fn suppress(&mut self) {
        self.suppressed = true;
        self.phys_out = None;
        self.phys_in = None;
        self.connecting = false;
    }

    /// Explicit editor "reconnect" action — counterpart to `suppress()`.
    /// Clears the flag and resets `backoff` so `scan_one_target` retries on
    /// its very next pass rather than sitting through whatever cooldown was
    /// in effect when the target was suppressed.
    fn unsuppress(&mut self) {
        self.suppressed = false;
        self.backoff.reset();
    }
}

/// Index of the passthrough-primary target: the first entry in list order
/// that is NOT a registered `midi_loopback` port (loopback ports never
/// support input passthrough — see `try_connect_in`). `None` if the list is
/// empty or every entry is a loopback port. Recomputed on every scan, so
/// reordering the list changes which target holds passthrough, and there is
/// no fallback if the current primary is absent — exactly the design doc's
/// "Passthrough" contract.
fn passthrough_primary_idx(targets: &[Target]) -> Option<usize> {
    let loopback_names = midi_loopback::registered_names();
    targets
        .iter()
        .position(|t| !loopback_names.contains(&t.descriptor.name))
}

/// Builds a fresh `Vec<Target>` from an ordered descriptor list, attempting
/// an initial connection for each entry (passthrough input only for the
/// passthrough-primary target — see `passthrough_primary_idx`). Used by
/// worker startup (`run_worker`'s `initial_targets` seed), where there is no
/// prior live state to preserve. `merge_targets` below is the counterpart
/// for a mid-session list replace, which must NOT rebuild targets that are
/// still present — see its doc for why.
fn connect_targets(
    descriptors: &[MidiTargetDescriptor],
    pass_tx: &Sender<Vec<u8>>,
    pass_drop_count: &Arc<AtomicU32>,
) -> Vec<Target> {
    merge_targets(Vec::new(), descriptors, pass_tx, pass_drop_count)
}

/// Replaces the live target list with a new ordered descriptor list,
/// preserving each surviving target's live state (`suppressed`, `phys_out`,
/// `backoff`, `connecting`) instead of rebuilding it from scratch.
///
/// `connect_targets` (a full rebuild via `Target::new()`) is only correct
/// when there is no prior state — worker startup. Calling it from the
/// `device_change_rx` full-list-replace arm on every add/remove/reorder was
/// a bug: it always produced fresh `Target`s with `suppressed = false`,
/// silently clearing a session-only manual disconnect (`Target::suppress()`)
/// on a target the editor action never touched, and dropping/reconnecting
/// already-connected targets that didn't move. A target here "survives" if
/// [`midi_watcher::matches`] finds it in `old_targets` — matched entries are
/// moved into their new list position as-is; new descriptors with no match
/// get a fresh `Target::new()`; old targets with no match in the new list
/// are dropped (tearing down their connections via `Drop`).
///
/// Passthrough input is re-evaluated after the merge since reordering can
/// move which entry is passthrough-primary (`passthrough_primary_idx`): the
/// new primary gets `phys_in` connected if not already, and any non-primary
/// entry that still holds a stale `phys_in` (moved off primary by a
/// reorder) has it dropped.
fn merge_targets(
    mut old_targets: Vec<Target>,
    descriptors: &[MidiTargetDescriptor],
    pass_tx: &Sender<Vec<u8>>,
    pass_drop_count: &Arc<AtomicU32>,
) -> Vec<Target> {
    let mut targets: Vec<Target> = descriptors
        .iter()
        .map(|d| {
            match old_targets
                .iter()
                .position(|t| midi_watcher::matches(&t.descriptor, d))
            {
                Some(pos) => {
                    let mut existing = old_targets.remove(pos);
                    existing.descriptor = d.clone();
                    existing
                }
                None => Target::new(d.clone()),
            }
        })
        .collect();
    // Any remaining `old_targets` have no match in the new list — dropping
    // them here tears down their connections via `Target`'s field `Drop`
    // impls, same as the old full-rebuild behavior.
    drop(old_targets);

    let primary_idx = passthrough_primary_idx(&targets);
    for (i, target) in targets.iter_mut().enumerate() {
        if target.suppressed {
            // Manual disconnect stays in effect across a list replace that
            // doesn't touch this target — no reconnect attempt.
            continue;
        }
        if target.phys_out.is_none() {
            target.phys_out = try_connect_out(&target.descriptor.name);
        }
        if Some(i) == primary_idx {
            if target.phys_out.is_some() && target.phys_in.is_none() {
                target.phys_in = try_connect_in(
                    &target.descriptor.name,
                    pass_tx.clone(),
                    pass_drop_count.clone(),
                );
            }
        } else if target.phys_in.is_some() {
            target.phys_in = None;
        }
        // Selected but not yet connected → show connecting state (mirrors
        // the old single-device "device selected, phys_out None" rule); the
        // port-scan timer takes over reconnect attempts from here.
        target.connecting = target.phys_out.is_none();
    }
    targets
}

/// Fan `bytes` out to every connected, non-suppressed target. A single
/// target's send failure disconnects only that target — the loop continues
/// for the rest (design doc: "Tick fan-out"). Factored out of the
/// `ClockMsg::Tick` select-loop arm so its unit test exercises this exact
/// production code path instead of a hand-copied loop body that could drift.
fn fan_out_tick(targets: &mut [Target], bytes: &[u8]) {
    for target in targets.iter_mut() {
        if target.suppressed {
            continue;
        }
        if let Some(ref mut out) = target.phys_out
            && out.send(bytes).is_err()
        {
            nice_warn!(
                "[EtherTap] MIDI clock send failed for '{}' — disconnecting that target only",
                target.descriptor.name
            );
            target.phys_out = None;
            target.phys_in = None;
        }
    }
}

/// Updates `bridge_connected`/`bridge_connecting` from `targets[0]` — the
/// still-live single-device picker's "first entry is the displayed one"
/// convention (`current_out_device_display`, Checkpoint 2), independent of
/// whether that entry is hardware or loopback. This is a different notion of
/// "primary" than `passthrough_primary_idx` above (which is hardware-only);
/// see the field doc on `MidiClockWorker::bridge_connected`.
///
/// Also refreshes `worker.target_status` (Checkpoint 6) — every entry in
/// `targets`, not just index 0 — so the editor's per-row rendering reflects
/// real live state instead of falling back to "absent" for non-primary rows.
/// Called from every place `targets`' connection state can change (tick
/// fan-out, list replace, disconnect, port scan) — same call sites that
/// already refresh `bridge_connected`/`bridge_connecting`, so the two never
/// drift out of sync.
fn update_display_status(targets: &[Target], worker: &MidiClockWorker) {
    match targets.first() {
        Some(t) => {
            worker
                .bridge_connected
                .store(t.phys_out.is_some(), Ordering::Release);
            worker
                .bridge_connecting
                .store(t.connecting, Ordering::Release);
        }
        None => {
            worker.bridge_connected.store(false, Ordering::Release);
            worker.bridge_connecting.store(false, Ordering::Release);
        }
    }

    let statuses: Vec<TargetStatus> = targets
        .iter()
        .map(|t| TargetStatus {
            descriptor: t.descriptor.clone(),
            state: if t.phys_out.is_some() {
                TargetLiveState::Connected
            } else if t.connecting {
                TargetLiveState::Connecting
            } else if t.suppressed {
                TargetLiveState::Suppressed
            } else {
                TargetLiveState::Absent
            },
        })
        .collect();
    *worker.target_status.lock() = statuses;
}

// ─── macOS real-time thread priority ─────────────────────────────────────────
//
// Calls thread_policy_set(THREAD_TIME_CONSTRAINT_POLICY) so the OS scheduler
// treats the MIDI clock worker as a soft real-time thread, preventing the
// "two pulses bunched together" stutters that happen under normal scheduling
// when a context switch lands between consecutive 0xF8 sends.
//
// Period 8 ms / computation 0.5 ms / constraint 4 ms / preemptible true.

#[cfg(target_os = "macos")]
fn set_realtime_priority() {
    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    #[repr(C)]
    struct ThreadTimeConstraintPolicy {
        period: u32,
        computation: u32,
        constraint: u32,
        preemptible: i32, // boolean_t
    }

    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;
    const THREAD_TIME_CONSTRAINT_POLICY_COUNT: u32 = 4;

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
        fn mach_thread_self() -> u32;
        fn thread_policy_set(thread: u32, flavor: u32, policy_info: *const u32, count: u32) -> i32;
    }

    unsafe {
        let mut tb = MachTimebaseInfo { numer: 1, denom: 1 };
        mach_timebase_info(&mut tb);

        let ratio = tb.numer as f64 / tb.denom as f64;
        let policy = ThreadTimeConstraintPolicy {
            period: (8_000_000.0 / ratio) as u32,     //  8 ms
            computation: (500_000.0 / ratio) as u32,  //  0.5 ms
            constraint: (4_000_000.0 / ratio) as u32, //  4 ms
            preemptible: 1,
        };

        let ret = thread_policy_set(
            mach_thread_self(),
            THREAD_TIME_CONSTRAINT_POLICY,
            &policy as *const _ as *const u32,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
        if ret != 0 {
            nice_warn!("[EtherTap] MIDI RT thread priority failed (kern={ret})");
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn set_realtime_priority() {}

// ─── Stat helpers ─────────────────────────────────────────────────────────────

/// Compute timing stats from `n` interval samples (µs) in `win`.
/// Only the first `n` entries are read — safe before the ring wraps.
fn compute_stats(win: &[u32; STAT_WINDOW], n: usize) -> ClockStats {
    if n < 2 {
        return ClockStats::default();
    }

    let slice = &win[..n];

    // Mean interval.
    let sum: u64 = slice.iter().map(|&x| x as u64).sum();
    let mean = (sum / n as u64) as u32;

    // Absolute deviations from mean, sorted ascending.
    let mut devs = [0u32; STAT_WINDOW];
    for (i, &x) in slice.iter().enumerate() {
        devs[i] = x.abs_diff(mean);
    }
    let dev_slice = &mut devs[..n];
    dev_slice.sort_unstable();

    let pct = |p: usize| -> u32 {
        // Index of the p-th percentile (0-based, round up).
        let idx = (n * p).div_ceil(100).saturating_sub(1).min(n - 1);
        dev_slice[idx]
    };

    ClockStats {
        interval_us: mean,
        p50_us: pct(50),
        p95_us: pct(95),
        p99_us: pct(99),
        max_us: *dev_slice.last().unwrap_or(&0),
        sample_n: n as u32,
    }
}

// ─── Worker implementation ─────────────────────────────────────────────────

#[allow(unused_assignments)]
fn run_worker(worker: MidiClockWorker, output: Option<midir::MidiOutput>) {
    set_realtime_priority();

    nice_log!(
        "[EtherTap] MidiClockWorker starting: initial_targets={:?}",
        worker.initial_targets
    );

    #[cfg(unix)]
    let mut virt_conn: Option<midir::MidiOutputConnection> = output.and_then(|output| {
        use midir::os::unix::VirtualOutput;
        match output.create_virtual("EtherTap MIDI Clock") {
            Ok(c) => Some(c),
            Err(e) => {
                nice_error!("[EtherTap] MIDI clock: virtual port failed: {e:?}");
                nice_error!("[EtherTap] The port may already exist from a previous run.");
                nice_error!("[EtherTap] Try: killall CoreMIDI 2>/dev/null; or reboot.");
                nice_error!(
                    "[EtherTap] MIDI clock will NOT be emitted until EtherTap is restarted."
                );
                None
            }
        }
    });
    #[cfg(not(unix))]
    {
        drop(output);
    }

    let (pass_tx, pass_rx) = crossbeam_channel::bounded::<Vec<u8>>(256);
    let pass_drop_count = Arc::new(AtomicU32::new(0));

    // ── Resync gap — silence inserted after BPM change ───────────────────────
    let mut gap_expires: Option<Instant> = None;
    // Boundary the worker currently holds for before forwarding ticks.
    let mut align: AlignTarget = AlignTarget::None;
    // Boundary to arm once the active gap drains.
    let mut align_after_gap: AlignTarget = AlignTarget::Beat;

    // ── Initial physical device connections (Checkpoint 3: one per target) ────
    if worker.initial_targets.is_empty() {
        nice_log!("[EtherTap] run_worker: no initial targets (user must add one)");
    }
    for target in &worker.initial_targets {
        nice_log!("[EtherTap] run_worker: initial target = {:?}", target);
    }
    let mut targets: Vec<Target> =
        connect_targets(&worker.initial_targets, &pass_tx, &pass_drop_count);
    update_display_status(&targets, &worker);

    let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();

    // ── Inter-pulse timing stats ─ rolling STAT_WINDOW (256) sample ring ──────
    let mut last_send: Option<Instant> = None;
    let mut win_us: [u32; STAT_WINDOW] = [0u32; STAT_WINDOW];
    let mut win_idx: usize = 0;
    // Total pulses received — used to detect wrap and to gate stat updates.
    let mut win_total: usize = 0;
    // Per-instance tick counter for debug log throttling (replaces static AtomicU64).
    let mut tick_count: u64 = 0;

    // Periodic port scan timer — fires every 1 s regardless of clock activity.
    let port_scan_timer = crossbeam_channel::tick(Duration::from_secs(1));

    // Per-target reconnect backoff now lives on `Target::backoff` — see the
    // struct doc above `struct Target`.
    loop {
        crossbeam_channel::select! {

                    // ── Clock messages from the audio thread ──────────────────────────
                    recv(worker.clock_rx) -> msg => {
                        let Ok(msg) = msg else { break };

                        match msg {
                            // ── BPM changed: insert silence gap ──────────────────────
                            ClockMsg::BpmChanged { new_bpm } => {
                                let beat_ms = 60_000.0 / new_bpm.max(1.0);
                                let gap_ms = (BEATS_IN_GAP * beat_ms)
                                    .max(MIN_RESYNC_GAP_MS as f64)
                                    .min(MAX_RESYNC_GAP_MS as f64) as u64;
                                gap_expires = Some(Instant::now()
                                    + Duration::from_millis(gap_ms));
                                align_after_gap = AlignTarget::Beat;
                                // Discard timing history — the gap will corrupt intervals.
                                last_send = None;
                            }

                            // ── User phase realignment: gap, then hold for the bar ───
                            ClockMsg::PhaseAlign { bpm } => {
                                let beat_ms = 60_000.0 / bpm.max(1.0);
                                let gap_ms = (BEATS_IN_GAP * beat_ms)
                                    .max(MIN_RESYNC_GAP_MS as f64)
                                    .min(MAX_RESYNC_GAP_MS as f64) as u64;
                                gap_expires = Some(Instant::now()
                                    + Duration::from_millis(gap_ms));
                                align_after_gap = AlignTarget::Bar;
                                last_send = None;
                            }

                            // ── Transport started: phase-align without gap ────────────
                            ClockMsg::TransportStart => {
                                // Cancel any in-progress BPM-change gap — the user
                                // explicitly restarted transport, so phase-align now
                                // rather than waiting for the gap to drain.
                                gap_expires = None;
                                align       = AlignTarget::Beat;
                                // Reset timing history so stats start fresh each play.
                                last_send  = None;
                                win_total  = 0;
                                win_idx    = 0;
                                worker.clock_stats.store(&ClockStats::default());
                            }

                            // ── Transport stopped: gate pending ticks ─────────────────
                            ClockMsg::Stop => {
                                // Any ticks already queued before this Stop was sent will
                                // be consumed and silenced by the alignment gate.
                                // The next TransportStart re-arms with a beat-boundary
                                // realignment so resumption is always in-phase.
                                gap_expires = None;
                                align       = AlignTarget::Beat;
                                last_send   = None;
                            }

                            // ── Clock tick (forwarded immediately — no sleep) ─────────
                            ClockMsg::Tick { on_beat, on_bar } => {
                                // Drop ticks while a resync gap is active.
                                if let Some(exp) = gap_expires {
                                    if Instant::now() < exp {
                                        continue; // still in gap
                                    }
                                    // Gap over — wait for the armed boundary.
                                    gap_expires = None;
                                    align       = align_after_gap;
                                    last_send   = None; // discard stale timestamp
                                }

                                // Hold until the armed grid boundary to phase-align.
                                match align {
                                    AlignTarget::None => {}
                                    AlignTarget::Beat => {
                                        if !on_beat {
                                            continue;
                                        }
                                        align = AlignTarget::None;
                                    }
                                    AlignTarget::Bar => {
                                        if !on_bar {
                                            continue;
                                        }
                                        align = AlignTarget::None;
                                    }
                                }

                                if !worker.enabled.load(Ordering::Relaxed) {
                                    continue;
                                }

                                // ── Timing stats: rolling 256-pulse window ────────────
                                if let Some(prev) = last_send.take() {
                                    let us = prev.elapsed().as_micros()
                                                 .min(u32::MAX as u128) as u32;
                                    win_us[win_idx] = us;
                                    win_idx   = (win_idx + 1) % STAT_WINDOW;
                                    win_total = win_total.saturating_add(1);

                                    // Update stats every PPQ ticks (one beat).
                                    // Gate on ≥2*PPQ samples so p50/p95 are meaningful.
                                    let ppq_usize = worker.midi_ppq as usize;
                                    if win_total.is_multiple_of(ppq_usize) && win_total >= ppq_usize * 2 {
                                        let n = win_total.min(STAT_WINDOW);
                                        let stats = compute_stats(&win_us, n);
                                        worker.clock_stats.store(&stats);
                                    }
                                }
                                last_send = Some(Instant::now());
                                tick_count = tick_count.wrapping_add(1);
                                if tick_count.is_multiple_of(DEBUG_LOG_INTERVAL_TICKS) {
                                    nice_trace!("[EtherTap] tick #{} to virtual port, enabled={}", tick_count, worker.enabled.load(Ordering::Relaxed));
                                }
                                #[cfg(unix)]
                                if let Some(ref mut vc) = virt_conn
                                    && vc.send(CLOCK_BYTE).is_err()
                                {
                                    nice_warn!("[EtherTap] virtual port send failed — port may be disconnected");
                                }
                                // Fan out to every connected, non-suppressed target.
                                // A single target's send failure disconnects only
                                // that target (design doc: "Tick fan-out").
                                fan_out_tick(&mut targets, CLOCK_BYTE);
                                update_display_status(&targets, &worker);
                            }
                        }
                    }

                    // ── Passthrough: forward non-clock bytes from physical input ───
                    recv(pass_rx) -> msg => {
                        let drops = pass_drop_count.swap(0, Ordering::Relaxed);
                        if drops > 0 {
                            nice_warn!("[EtherTap] MIDI passthrough: {drops} byte(s) dropped (pass channel full)");
                        }
                        if let Ok(bytes) = msg {
                            #[cfg(unix)]
                            if let Some(ref mut vc) = virt_conn {
                                let _ = vc.send(&bytes);
                            }
                            #[cfg(not(unix))]
                            let _ = bytes;
                        }
                    }

        // ── Target list replaced by editor selection or a mid-session state
        //     restore (see `MidiClockWorker::device_change_rx`'s field doc) ─
                    recv(worker.device_change_rx) -> dev => {
                        let Ok(new_targets) = dev else { break };
                        nice_log!(
                            "[EtherTap] device_change_rx: {} target(s): {:?}",
                            new_targets.len(),
                            new_targets
                        );
                        // Merge (not rebuild) — preserves live state (incl.
                        // `suppressed`) for targets still present; see
                        // `merge_targets`'s doc for why a full rebuild here
                        // was a bug. Old targets with no match in the new
                        // list are dropped, closing their PhysOutput/
                        // MidiInputConnection via their Drop impls.
                        targets = merge_targets(targets, &new_targets, &pass_tx, &pass_drop_count);
                        update_display_status(&targets, &worker);
                    }

                    // ── Session-only manual disconnect (editor "disconnect" action) ──
                    recv(worker.disconnect_rx) -> desc => {
                        if let Ok(target_desc) = desc
                            && let Some(target) = targets
                                .iter_mut()
                                .find(|t| midi_watcher::matches(&t.descriptor, &target_desc))
                        {
                            nice_log!(
                                "[EtherTap] disconnect_rx: suppressing '{}' for this session",
                                target.descriptor.name
                            );
                            target.suppress();
                            update_display_status(&targets, &worker);
                        }
                    }

                    // ── Session-only manual reconnect (editor "reconnect" action) ──
                    recv(worker.reconnect_rx) -> desc => {
                        if let Ok(target_desc) = desc
                            && let Some(target) = targets
                                .iter_mut()
                                .find(|t| midi_watcher::matches(&t.descriptor, &target_desc))
                        {
                            nice_log!(
                                "[EtherTap] reconnect_rx: un-suppressing '{}'",
                                target.descriptor.name
                            );
                            target.unsuppress();
                            update_display_status(&targets, &worker);
                        }
                    }

                    // ── Device watcher notification (macOS: native CoreMIDI callback;
                    //     non-macOS: polling fallback).  When device topology changes,
                    //     immediately try to reconnect or mark as disconnected.
                    recv(worker.device_watch_rx) -> msg => {
                        if let Ok(ports_now) = msg {
                            handle_port_scan(
                                &ports_now,
                                &mut known_ports,
                                &mut targets,
                                &pass_tx,
                                &pass_drop_count,
                                &worker,
                            );
                            record_seen_devices(&ports_now, &worker.device_history);
                        }
                    }

                    // ── Periodic port scan (safety net when notifications are delayed;
                    //     primary mechanism on non-macOS where polling is the only option).
                    recv(port_scan_timer) -> _ => {
                        // On macOS the notification callback is the primary trigger; the
                        // timer is a 30 s recovery fallback.  On non-macOS it runs every 1 s.
                        // midir's generic port enumeration has no coremidi unique_id() access
                        // (unlike `midi_watcher`'s macOS notification path), so this fallback
                        // scan always carries `stable_id: None` — degrades to name matching
                        // via `midi_watcher::matches`'s fallback arm, same as today.
                        let ports_now: Vec<MidiTargetDescriptor> =
                            if let Ok(out) = midir::MidiOutput::new("EtherTap-Scan") {
                                out.ports()
                                    .iter()
                                    .filter_map(|p| out.port_name(p).ok())
                                    .map(|name| MidiTargetDescriptor {
                                        name,
                                        stable_id: None,
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            };
                        handle_port_scan(
                            &ports_now,
                            &mut known_ports,
                            &mut targets,
                            &pass_tx,
                            &pass_drop_count,
                            &worker,
                        );
                    }
                }
    }
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

/// Shared port-scan logic used by both the notification callback (macOS) and
/// the periodic timer (all platforms). Runs one presence-check/connect/
/// disconnect pass per target in `targets` (Checkpoint 3: multi-target
/// fan-out) using [`midi_watcher::matches`] rather than raw name equality.
///
/// `ports_now` carries real `stable_id`s when it originates from the
/// watcher's macOS notification path (`midi_watcher::MidiWatcherChannels`,
/// enriched by `enumerate_target_descriptors()` — Checkpoint 7); the periodic
/// timer fallback (`midir::MidiOutput::ports()` directly, no coremidi access)
/// still wraps names with `stable_id: None`, same as loopback ports. Either
/// way `matches()` is the single shared matching function — no more re-
/// wrapping a bare name into a `stable_id: None` descriptor here.
/// Records every device in a fresh watcher broadcast into the persisted
/// device-history field (Checkpoint 8), read/write-through the same JSON
/// posture as `midi_out_targets` (fail-open on malformed JSON, see
/// `parse_midi_out_targets` in `src/lib.rs`).
///
/// Hooked into `device_watch_rx` (the watcher's own broadcast), not into
/// `handle_port_scan`'s periodic-timer fallback arm or the editor's add
/// action: the design doc's stated intent is "every device ever seen live-
/// scanned OR ever added as a target" — a device the user never added but
/// that was once plugged in must still show up in "recently used" (state
/// (d)). The watcher-broadcast arm is the one call site that observes every
/// live-scanned device unconditionally, including ones never added as a
/// target; anything ever added as a target was necessarily live-scanned
/// first (the editor's "new devices" add bucket is sourced from the live
/// scan), so this single hook covers both halves of the requirement without
/// a second write site.
fn record_seen_devices(seen: &[MidiTargetDescriptor], device_history: &parking_lot::Mutex<String>) {
    if seen.is_empty() {
        return;
    }
    let mut history: Vec<MidiTargetDescriptor> =
        serde_json::from_str(&device_history.lock()).unwrap_or_default();
    for d in seen {
        history = midi_watcher::record_device_history(history, d, midi_watcher::DEVICE_HISTORY_CAP);
    }
    let json = serde_json::to_string(&history).unwrap_or_else(|_| "[]".to_string());
    *device_history.lock() = json;
}

fn handle_port_scan(
    ports_now: &[MidiTargetDescriptor],
    known_ports: &mut Vec<MidiTargetDescriptor>,
    targets: &mut Vec<Target>,
    pass_tx: &crossbeam_channel::Sender<Vec<u8>>,
    pass_drop_count: &Arc<AtomicU32>,
    worker: &MidiClockWorker,
) {
    known_ports.clear();
    known_ports.extend_from_slice(ports_now);
    // Registered loopback ports are invisible to midir's hardware port
    // enumeration (the source of `ports_now`), so union them in here — a
    // connected loopback port must never be reported as "disappeared" by
    // the presence check below. Loopback registry is name-keyed only, so
    // these always carry `stable_id: None` (per design doc).
    for name in midi_loopback::registered_names() {
        if !known_ports.iter().any(|d| d.name == name) {
            known_ports.push(MidiTargetDescriptor {
                name,
                stable_id: None,
            });
        }
    }

    // ── Auto-connect guard: target list empty, a port is present ───────────
    // Mirrors `connect_to_last`'s reconnect posture (params.rs `connect_to_last`).
    // Only auto-picks when the toggle is explicitly ON — default OFF means
    // zero behavior change ("no surprise automation", CLAUDE.md).
    if worker.auto_connect.load(Ordering::Relaxed) && targets.is_empty() && !known_ports.is_empty()
    {
        // Clone the full live descriptor (not just its name) so an
        // auto-picked macOS hardware port keeps its `stable_id` from the
        // start, instead of being re-wrapped with `stable_id: None`.
        let picked = known_ports[0].clone();
        nice_log!(
            "[EtherTap] handle_port_scan: auto_connect ON, no target selected — \
                    auto-picking '{}'",
            picked.name
        );
        *worker.midi_out_device.lock() = Some(picked.name.clone());
        targets.push(Target::new(picked));
        // Write through to the persisted target list immediately, not just
        // `midi_out_device` — the editor's MIDI TARGETS modal reads ONLY
        // `midi_out_targets` to populate its Targets section. Without this,
        // auto-connect would light up the main panel as "Active" while the
        // modal simultaneously showed "No targets yet", the auto-picked
        // device having bypassed the persisted list entirely.
        write_targets_json(targets, &worker.midi_out_targets);
    }

    let primary_idx = passthrough_primary_idx(targets);
    let mut any_renamed = false;
    for (i, target) in targets.iter_mut().enumerate() {
        let renamed = scan_one_target(
            target,
            known_ports,
            Some(i) == primary_idx,
            pass_tx,
            pass_drop_count,
        );
        any_renamed |= renamed;
    }
    if any_renamed {
        write_targets_json(targets, &worker.midi_out_targets);
    }
    update_display_status(targets, worker);
}

/// Persists the current ordered target-list descriptors as JSON into
/// `midi_out_targets` (Checkpoint 9) — same fail-open JSON posture as
/// `record_seen_devices`/`parse_midi_out_targets`. Called only when
/// `scan_one_target` corrects a stored descriptor's name after a
/// `stable_id`-matched reconnect under a renamed live port; a future
/// restart then seeds from the corrected name instead of relying on
/// `stable_id` matching to rediscover the rename every session.
fn write_targets_json(targets: &[Target], midi_out_targets: &parking_lot::Mutex<String>) {
    let descriptors: Vec<&MidiTargetDescriptor> = targets.iter().map(|t| &t.descriptor).collect();
    let json = serde_json::to_string(&descriptors).unwrap_or_else(|_| "[]".to_string());
    *midi_out_targets.lock() = json;
}

/// Per-target presence-check/connect/disconnect pass, run once per target by
/// `handle_port_scan`. Each target owns its own `Backoff` — a target that's
/// cooling down after a failed attempt is simply skipped this pass; it never
/// blocks the scan of any other target in the list.
///
/// `known_ports` entries carry a real `stable_id` when sourced from the
/// macOS watcher path (Checkpoint 7) — the presence check below matches
/// directly against them via [`midi_watcher::matches`], so a saved target
/// with a `stable_id` genuinely survives an OS rename here, not just in
/// `matches()` unit tests.
/// Returns `true` when this pass corrected `target.descriptor`'s stored name
/// to match a live-scanned port found via `stable_id` under a different
/// (OS-renamed) name — the caller (`handle_port_scan`) uses this to decide
/// whether the persisted `midi_out_targets` field needs rewriting.
fn scan_one_target(
    target: &mut Target,
    known_ports: &[MidiTargetDescriptor],
    is_primary: bool,
    pass_tx: &crossbeam_channel::Sender<Vec<u8>>,
    pass_drop_count: &Arc<AtomicU32>,
) -> bool {
    // Passthrough only ever attaches to the current passthrough-primary —
    // drop it immediately if a reorder (or this target dropping out of
    // hardware-primary contention) means this target no longer holds that
    // role, even if it's suppressed or cooling down.
    if !is_primary && target.phys_in.is_some() {
        target.phys_in = None;
    }

    if target.suppressed {
        target.connecting = false;
        return false;
    }
    if target.backoff.is_cooling_down() {
        nice_trace!(
            "[EtherTap] scan_one_target: '{}' backoff cooling down, skipping",
            target.descriptor.name
        );
        return false;
    }

    // Keep the matched live descriptor (not just a presence bool) — its
    // `name` is the CURRENT name midir/loopback expects for a connect call.
    // `target.descriptor.name` may be stale if `matches()` found this port
    // via `stable_id` after an OS rename (Checkpoint 7 made that presence
    // check reachable; this checkpoint fixes the connect call that follows
    // it, which used to pass the stale saved name straight to
    // `try_connect_out`/`try_connect_in`).
    let matched = known_ports
        .iter()
        .find(|p| midi_watcher::matches(&target.descriptor, p));
    let present = matched.is_some();
    nice_trace!(
        "[EtherTap] scan_one_target: target={:?}, present={}, connected={}",
        target.descriptor,
        present,
        target.phys_out.is_some()
    );

    let mut renamed = false;
    if let Some(live) = matched
        && target.phys_out.is_none()
    {
        let connect_name = live.name.clone();
        nice_log!(
            "[EtherTap] scan_one_target: attempting to connect to {:?}",
            connect_name
        );
        target.connecting = true;
        target.phys_out = try_connect_out(&connect_name);
        if target.phys_out.is_some() {
            target.backoff.record_success();
            if connect_name != target.descriptor.name {
                nice_log!(
                    "[EtherTap] scan_one_target: '{}' reconnected under renamed live port '{}' \
                     (matched via stable_id) — updating stored descriptor",
                    target.descriptor.name,
                    connect_name
                );
                target.descriptor = live.clone();
                renamed = true;
            }
            if is_primary {
                target.phys_in =
                    try_connect_in(&connect_name, pass_tx.clone(), pass_drop_count.clone());
                if target.phys_in.is_none() {
                    nice_warn!(
                        "[EtherTap] MIDI passthrough unavailable: \
                                no input port matching '{}'",
                        connect_name
                    );
                }
            }
        } else {
            target.backoff.record_failure();
        }
        target.connecting = false;
    } else if !present && target.phys_out.is_some() {
        target.phys_out = None;
        target.phys_in = None;
        // Target disappeared — show as disconnected, not "connecting". It
        // becomes true only once the next reconnect attempt actually starts
        // (the `present && phys_out.is_none()` branch above).
        target.connecting = false;
    } else {
        // present && phys_out.is_some() (already connected, nothing to do)
        // or !present && phys_out.is_none() (absent, awaiting reconnect).
        target.connecting = false;
    }
    renamed
}

/// Try to connect `phys_out` to `device_name`. First consults the
/// [`midi_loopback`] registry — a registered loopback port under this name is
/// interchangeable with a hardware port (see
/// `docs/spec/cross-platform-midi-clock.md`, Approach C). Falls back to midir
/// hardware port enumeration via [`crate::midi_hw::try_hw_out`] if no loopback
/// port is registered.
fn try_connect_out(device_name: &str) -> Option<PhysOutput> {
    if let Ok(tx) = midi_loopback::connect(device_name) {
        nice_log!("[EtherTap] try_connect_out: connected to loopback port '{device_name}'");
        return Some(PhysOutput::Loopback(tx));
    }
    crate::midi_hw::try_hw_out(device_name).map(PhysOutput::Hardware)
}

/// Open a MIDI input on `device_name` and forward every non-clock byte to
/// `pass_tx`.  0xF8 bytes are dropped — EtherTap is the clock master.
/// `drop_count` is incremented when the pass channel is full (silent drop).
///
/// If `device_name` is registered in the [`midi_loopback`] registry, input
/// passthrough is unavailable for it (loopback ports are output-only sinks
/// from the worker's point of view) — this returns `None`, which the caller
/// already logs as "passthrough unavailable".
fn try_connect_in(
    device_name: &str,
    pass_tx: Sender<Vec<u8>>,
    drop_count: Arc<AtomicU32>,
) -> Option<midir::MidiInputConnection<()>> {
    if midi_loopback::connect(device_name).is_ok() {
        nice_log!(
            "[EtherTap] try_connect_in: '{device_name}' is a loopback port — no input passthrough"
        );
        return None;
    }
    crate::midi_hw::try_hw_in(device_name, pass_tx, drop_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_stats_empty_window() {
        let win = [0u32; STAT_WINDOW];
        let stats = compute_stats(&win, 0);
        assert_eq!(stats.sample_n, 0);
        assert_eq!(stats.interval_us, 0);
    }

    #[test]
    fn compute_stats_single_sample() {
        let mut win = [0u32; STAT_WINDOW];
        win[0] = 20833;
        let stats = compute_stats(&win, 1);
        assert_eq!(stats.sample_n, 0, "n=1 < 2 → early return, no stats");
    }

    #[test]
    fn compute_stats_mixed_jitter() {
        // 63 samples at 20833 µs, 1 outlier at 21333 µs.
        // Mean = (63*20833 + 21333) / 64 = 20840 µs (integer truncation).
        // Deviation of majority: abs(20833 - 20840) = 7 µs → p50 = 7.
        // Deviation of outlier:  abs(21333 - 20840) = 493 µs → max = 493.
        let mut win = [20833u32; STAT_WINDOW];
        win[0] = 21333;
        let stats = compute_stats(&win, 64);
        assert_eq!(stats.p50_us, 7, "p50 should be 7 µs, got {}", stats.p50_us);
        assert_eq!(
            stats.max_us, 493,
            "max should be 493 µs, got {}",
            stats.max_us
        );
    }

    #[test]
    fn compute_stats_identical_intervals() {
        let mut win = [0u32; STAT_WINDOW];
        for slot in win.iter_mut() {
            *slot = 20833;
        }
        let stats = compute_stats(&win, 64);
        assert_eq!(stats.p50_us, 0);
        assert_eq!(stats.p95_us, 0);
        assert_eq!(stats.p99_us, 0);
        assert_eq!(stats.max_us, 0);
        assert_eq!(stats.interval_us, 20833);
    }

    /// Builds a `MidiClockWorker` with dummy channels/atomics for exercising
    /// `handle_port_scan` directly — no real MIDI I/O involved.
    fn make_test_worker(auto_connect: bool) -> MidiClockWorker {
        let (_clock_tx, clock_rx) = crossbeam_channel::bounded(1);
        let (_dc_tx, device_change_rx) = crossbeam_channel::bounded(1);
        let (_disc_tx, disconnect_rx) = crossbeam_channel::bounded(1);
        let (_recon_tx, reconnect_rx) = crossbeam_channel::bounded(1);
        let (_dw_tx, device_watch_rx) = crossbeam_channel::bounded(1);
        MidiClockWorker::new(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(auto_connect)),
            clock_rx,
            device_change_rx,
            disconnect_rx,
            reconnect_rx,
            device_watch_rx,
            Vec::new(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(parking_lot::Mutex::new(Vec::new())),
            Arc::new(AtomicClockStats::default()),
            24,
            Arc::new(parking_lot::Mutex::new(None)),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
        )
    }

    fn descriptor(name: &str) -> MidiTargetDescriptor {
        MidiTargetDescriptor {
            name: name.to_string(),
            stable_id: None,
        }
    }

    fn scan_channels() -> (
        crossbeam_channel::Sender<Vec<u8>>,
        Arc<AtomicU32>,
        crossbeam_channel::Receiver<Vec<u8>>,
    ) {
        let (pass_tx, pass_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
        (pass_tx, Arc::new(AtomicU32::new(0)), pass_rx)
    }

    /// Checkpoint 6: `update_display_status` must publish a `TargetStatus`
    /// for EVERY entry in `targets`, not just index 0 — the whole point of
    /// this checkpoint is that non-primary rows stop falling back to
    /// "absent" by construction and instead reflect their own real state.
    #[test]
    fn update_display_status_publishes_status_for_every_target_not_just_primary() {
        let worker = make_test_worker(false);
        let (loop_tx, _loop_rx) = crossbeam_channel::bounded::<Vec<u8>>(4);

        let mut connected = Target::new(descriptor("Target A"));
        connected.phys_out = Some(PhysOutput::Loopback(loop_tx));

        let mut connecting = Target::new(descriptor("Target B"));
        connecting.connecting = true;

        let absent = Target::new(descriptor("Target C"));

        let targets = vec![connected, connecting, absent];
        update_display_status(&targets, &worker);

        let status = worker.target_status.lock().clone();
        assert_eq!(
            status.len(),
            3,
            "one TargetStatus per target, order-preserving"
        );
        assert_eq!(status[0].descriptor.name, "Target A");
        assert_eq!(status[0].state, TargetLiveState::Connected);
        assert_eq!(
            status[1].descriptor.name, "Target B",
            "non-primary (index 1) row must carry its own real descriptor"
        );
        assert_eq!(
            status[1].state,
            TargetLiveState::Connecting,
            "non-primary row must reflect its own real connecting state, not fall back to Absent"
        );
        assert_eq!(status[2].descriptor.name, "Target C");
        assert_eq!(status[2].state, TargetLiveState::Absent);
    }

    /// A user-suppressed target must publish `Suppressed`, not `Absent` —
    /// the editor needs to tell "genuinely not there" apart from "user
    /// clicked disconnect" so it can offer a reconnect action only for the
    /// latter.
    #[test]
    fn update_display_status_publishes_suppressed_distinct_from_absent() {
        let worker = make_test_worker(false);
        let mut suppressed = Target::new(descriptor("Target A"));
        suppressed.suppress();

        update_display_status(&[suppressed], &worker);

        let status = worker.target_status.lock().clone();
        assert_eq!(status[0].state, TargetLiveState::Suppressed);
    }

    /// `update_display_status` must clear any stale rows left over from a
    /// previous pass when the new target list is empty, rather than leaving
    /// them stranded.
    #[test]
    fn update_display_status_clears_stale_status_for_empty_target_list() {
        let worker = make_test_worker(false);
        *worker.target_status.lock() = vec![TargetStatus {
            descriptor: descriptor("Stale"),
            state: TargetLiveState::Connected,
        }];
        update_display_status(&[], &worker);
        assert!(worker.target_status.lock().is_empty());
    }

    /// `Target::suppress()` (Checkpoint 4b's disconnect action) must tear
    /// down any live connection and mark the target so `scan_one_target`
    /// skips it on the next pass, without the caller needing to remove it
    /// from the list — session-only, distinct from `remove_target` in
    /// `src/editor.rs`.
    #[test]
    fn target_suppress_clears_connection_state_and_sets_flag() {
        let mut target = Target::new(descriptor("FakeDevice"));
        target.connecting = true;
        target.suppress();
        assert!(target.suppressed);
        assert!(target.phys_out.is_none());
        assert!(target.phys_in.is_none());
        assert!(!target.connecting);
    }

    /// `Target::unsuppress()` (the editor's "reconnect" action, counterpart
    /// to `suppress()`) must clear the flag AND reset backoff — without the
    /// reset, a target suppressed shortly after a failed connection attempt
    /// would sit through the remainder of its cooldown before
    /// `scan_one_target` retried it, so a manual reconnect click would
    /// silently do nothing for up to `cap_ms`.
    #[test]
    fn target_unsuppress_clears_flag_and_resets_backoff() {
        let mut target = Target::new(descriptor("FakeDevice"));
        target.suppress();
        target.backoff.record_failure();
        assert!(target.backoff.is_cooling_down());

        target.unsuppress();

        assert!(!target.suppressed);
        assert!(
            !target.backoff.is_cooling_down(),
            "unsuppress must reset backoff so scan_one_target retries on the very next pass"
        );
    }

    /// Reproduces the Checkpoint-4b-review bug: the `device_change_rx` arm
    /// used to call `connect_targets` (a full rebuild via `Target::new()`)
    /// on every add/remove/reorder, which always resets `suppressed = false`
    /// — silently clearing a session-only manual disconnect on a target the
    /// editor action never touched. `merge_targets` must carry `suppressed`
    /// forward for any target still present in the new list.
    #[test]
    fn merge_targets_preserves_suppressed_flag_for_untouched_target() {
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();
        let a = descriptor("Target A");
        let b = descriptor("Target B");
        let mut old_targets = vec![Target::new(a.clone()), Target::new(b.clone())];
        old_targets[0].suppress(); // user disconnected A this session

        // Simulate an unrelated list edit (e.g. reordering B) reaching the
        // worker via `device_change_tx` — A is untouched by the editor
        // action but its index/neighbors change.
        let new_list = vec![b.clone(), a.clone()];
        let merged = merge_targets(old_targets, &new_list, &pass_tx, &pass_drop_count);

        let target_a = merged
            .iter()
            .find(|t| t.descriptor.name == "Target A")
            .expect("Target A must still be present after the merge");
        assert!(
            target_a.suppressed,
            "disconnect suppression must survive an unrelated list edit, not just a reload"
        );
        assert!(
            target_a.phys_out.is_none(),
            "a suppressed target must not reconnect as a side effect of merging in an unrelated edit"
        );
    }

    /// Counterpart to the above: a genuinely new descriptor (no match in the
    /// prior target list) must still get fresh `Target::new()` state —
    /// `suppressed = false` — the merge must not accidentally suppress new
    /// adds.
    #[test]
    fn merge_targets_assigns_fresh_unsuppressed_state_to_new_descriptor() {
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();
        let a = descriptor("Target A");
        let old_targets = vec![Target::new(a.clone())];

        let c = descriptor("Target C");
        let new_list = vec![a.clone(), c.clone()];
        let merged = merge_targets(old_targets, &new_list, &pass_tx, &pass_drop_count);

        let target_c = merged
            .iter()
            .find(|t| t.descriptor.name == "Target C")
            .expect("newly-added Target C must be present after the merge");
        assert!(
            !target_c.suppressed,
            "a genuinely new target must start unsuppressed (fresh Target::new() behavior)"
        );
    }

    /// Same root-cause bug class as the suppressed-flag case above: a full
    /// rebuild also spuriously drops-and-reconnects an already-connected
    /// target that never moved out of the list, just because some other
    /// entry was added/removed/reordered around it.
    #[test]
    fn merge_targets_preserves_phys_out_for_untouched_connected_target() {
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();
        let (loop_tx, _loop_rx) = crossbeam_channel::bounded::<Vec<u8>>(4);
        let a = descriptor("Target A");
        let b = descriptor("Target B");
        let mut old_targets = vec![Target::new(a.clone()), Target::new(b.clone())];
        old_targets[0].phys_out = Some(PhysOutput::Loopback(loop_tx));

        // Reorder — A's list index changes even though A itself is untouched.
        let new_list = vec![b.clone(), a.clone()];
        let merged = merge_targets(old_targets, &new_list, &pass_tx, &pass_drop_count);

        let target_a = merged
            .iter()
            .find(|t| t.descriptor.name == "Target A")
            .expect("Target A must still be present after the merge");
        assert!(
            target_a.phys_out.is_some(),
            "an already-connected target that didn't move must keep its live connection across a merge"
        );
    }

    /// ON + empty target list + a device is present → auto-pick the first
    /// available device as a new single-entry target (mirrors
    /// `connect_to_last`'s "device present, none selected" guard). The actual
    /// `try_connect_out` will fail in CI (no real port named "Fake Device 1"),
    /// but the auto-pick landing in `targets` is the deterministic, testable
    /// signal that the guard fired.
    #[test]
    fn handle_port_scan_auto_connect_on_picks_first_device_when_none_selected() {
        let worker = make_test_worker(true);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut targets: Vec<Target> = Vec::new();
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[descriptor("Fake Device 1"), descriptor("Fake Device 2")],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert_eq!(
            targets.len(),
            1,
            "auto_connect ON + empty target list must auto-pick exactly one target"
        );
        assert_eq!(
            targets[0].descriptor.name, "Fake Device 1",
            "auto_connect ON + no target selected must auto-pick the first available device"
        );
        assert_eq!(
            worker.midi_out_device.lock().as_deref(),
            Some("Fake Device 1"),
            "auto-pick must write through to midi_out_device so the GUI Select button reflects it"
        );

        // Bug repro: the editor's MIDI TARGETS modal reads ONLY
        // `midi_out_targets` (not `midi_out_device`) to populate the Targets
        // section. Without this write-through, auto-connect would show
        // "Active" in the main panel (via `midi_out_device`/bridge_connected)
        // while the modal simultaneously claimed "No targets yet" — the
        // auto-picked device bypassing the persisted target list entirely.
        let persisted: Vec<MidiTargetDescriptor> =
            serde_json::from_str(&worker.midi_out_targets.lock()).unwrap();
        assert_eq!(
            persisted.len(),
            1,
            "auto-pick must write through to midi_out_targets so the editor's Targets list \
             reflects the same device the main panel shows as connected"
        );
        assert_eq!(persisted[0].name, "Fake Device 1");
    }

    /// Checkpoint 7: auto-pick must clone the FULL live descriptor (name +
    /// `stable_id`), not re-wrap just the name into a `stable_id: None`
    /// target — otherwise an auto-picked macOS hardware port would lose its
    /// stable_id from the moment it's first selected.
    #[test]
    fn handle_port_scan_auto_connect_preserves_stable_id_of_picked_device() {
        let worker = make_test_worker(true);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut targets: Vec<Target> = Vec::new();
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[MidiTargetDescriptor {
                name: "Fake Device With Id".to_string(),
                stable_id: Some(99),
            }],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert_eq!(
            targets[0].descriptor.stable_id,
            Some(99),
            "auto-pick must carry the live descriptor's stable_id through, not discard it"
        );
    }

    /// OFF (default) → zero behavior change: no auto-pick, target list stays
    /// empty, connection remains fully manual.
    #[test]
    fn handle_port_scan_auto_connect_off_is_a_no_op() {
        let worker = make_test_worker(false);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut targets: Vec<Target> = Vec::new();
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[descriptor("Fake Device 1"), descriptor("Fake Device 2")],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets.is_empty(),
            "auto_connect OFF must leave the target list untouched — fully manual, no surprise automation"
        );
    }

    // ── record_seen_devices (Checkpoint 8) ──────────────────────────────

    /// A watcher broadcast writes every seen device into the persisted
    /// `device_history` field as JSON — the write-through counterpart of
    /// `midi_watcher::record_device_history`'s pure logic.
    #[test]
    fn record_seen_devices_writes_json_history() {
        let device_history = parking_lot::Mutex::new("[]".to_string());
        record_seen_devices(&[descriptor("Mixer")], &device_history);

        let history: Vec<MidiTargetDescriptor> =
            serde_json::from_str(&device_history.lock()).unwrap();
        assert_eq!(history, vec![descriptor("Mixer")]);
    }

    /// A device present in the persisted history from a previous broadcast,
    /// then absent from a later `ports_now` scan (unplugged), stays recorded
    /// — `record_seen_devices` is only ever called with what's currently
    /// live, so it must never drop entries for devices it wasn't told about
    /// this round. This is the actual "recently used after disappearing"
    /// contract (spec's Checkpoint 8 success criterion).
    #[test]
    fn record_seen_devices_retains_history_for_devices_not_in_latest_scan() {
        let device_history = parking_lot::Mutex::new("[]".to_string());
        record_seen_devices(&[descriptor("Mixer")], &device_history);
        // Later broadcast: "Mixer" no longer present (unplugged).
        record_seen_devices(&[descriptor("Other Device")], &device_history);

        let history: Vec<MidiTargetDescriptor> =
            serde_json::from_str(&device_history.lock()).unwrap();
        assert!(
            history.contains(&descriptor("Mixer")),
            "a device once seen, then absent from a later scan, must remain in history"
        );
        assert!(history.contains(&descriptor("Other Device")));
    }

    /// An empty broadcast (e.g. all ports briefly gone) must not clobber
    /// existing history — `record_seen_devices` short-circuits on an empty
    /// `seen` slice rather than parsing/rewriting the field for a no-op.
    #[test]
    fn record_seen_devices_empty_broadcast_is_a_no_op() {
        let device_history = parking_lot::Mutex::new("[]".to_string());
        record_seen_devices(&[descriptor("Mixer")], &device_history);
        record_seen_devices(&[], &device_history);

        let history: Vec<MidiTargetDescriptor> =
            serde_json::from_str(&device_history.lock()).unwrap();
        assert_eq!(history, vec![descriptor("Mixer")]);
    }

    /// Spec Risk row (mirrors `midi_out_targets_malformed_json_falls_back_to_empty_list_not_panic`
    /// in `src/lib.rs`): malformed/corrupted persisted `device_history` JSON
    /// (e.g. a downgrade to an older build, or a hand-edited preset) must
    /// fail open to an empty prior history, never panic — same posture as
    /// `record_seen_devices`'s own `unwrap_or_default()` fallback.
    #[test]
    fn record_seen_devices_malformed_history_falls_back_to_empty_list_not_panic() {
        let device_history = parking_lot::Mutex::new("{not valid json at all".to_string());

        record_seen_devices(&[descriptor("Mixer")], &device_history);

        let history: Vec<MidiTargetDescriptor> =
            serde_json::from_str(&device_history.lock()).unwrap();
        assert_eq!(
            history,
            vec![descriptor("Mixer")],
            "malformed prior history must fail open (empty) rather than panic or retain garbage"
        );
    }

    #[test]
    fn clock_stats_default() {
        let stats = ClockStats::default();
        assert_eq!(stats.interval_us, 0);
        assert_eq!(stats.p50_us, 0);
        assert_eq!(stats.p95_us, 0);
        assert_eq!(stats.p99_us, 0);
        assert_eq!(stats.max_us, 0);
        assert_eq!(stats.sample_n, 0);
    }

    /// `try_connect_out` consults the `midi_loopback` registry by name before
    /// falling back to midir hardware enumeration — a registered loopback
    /// port is interchangeable with a hardware port.
    #[test]
    fn try_connect_out_finds_registered_loopback_port() {
        let name = format!(
            "EtherTap Test Loopback Out {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register should succeed");

        let mut out = try_connect_out(&name).expect("should connect to registered loopback port");
        out.send(&[0xF8]).expect("send to loopback should succeed");

        let received = port
            .try_recv()
            .expect("loopback port should receive the sent message");
        assert_eq!(received, vec![0xF8]);
    }

    /// A connected loopback `phys_out` must survive a periodic-scan
    /// `handle_port_scan` call even when the scan's `ports_now` (built from
    /// real midir hardware enumeration) does not list the loopback name —
    /// `handle_port_scan` must union in `midi_loopback::registered_names()`
    /// for its presence check, otherwise `!present && phys_out.is_some()`
    /// disconnects the loopback ~1s after every successful connection.
    #[test]
    fn handle_port_scan_does_not_disconnect_present_loopback_port() {
        let name = format!(
            "EtherTap Test Loopback Scan {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register should succeed");

        let worker = make_test_worker(false);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut target = Target::new(descriptor(&name));
        target.phys_out = try_connect_out(&name);
        assert!(
            target.phys_out.is_some(),
            "should connect to registered loopback port"
        );
        let mut targets = vec![target];
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        // Simulate a midir hardware scan tick that does NOT include the
        // loopback-registered name (loopback ports are invisible to midir).
        handle_port_scan(
            &[],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets[0].phys_out.is_some(),
            "a connected loopback port must not be reported as disappeared by the scan timer"
        );
    }

    /// `try_connect_in` recognizes a registered loopback port by name and
    /// returns `None` (no input passthrough for loopback-backed devices)
    /// rather than falling through to a hardware port search.
    #[test]
    fn try_connect_in_returns_none_for_registered_loopback_port() {
        let name = format!(
            "EtherTap Test Loopback In {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register should succeed");

        let (pass_tx, _pass_rx) = crossbeam_channel::bounded::<Vec<u8>>(16);
        let drop_count = Arc::new(AtomicU32::new(0));

        assert!(
            try_connect_in(&name, pass_tx, drop_count).is_none(),
            "loopback-backed devices have no input passthrough"
        );
    }

    #[test]
    fn atomic_clock_stats_store_and_load_roundtrip() {
        let atomic = AtomicClockStats::default();
        let written = ClockStats {
            interval_us: 20833,
            p50_us: 7,
            p95_us: 42,
            p99_us: 100,
            max_us: 493,
            sample_n: 64,
        };
        atomic.store(&written);
        let loaded = atomic.load();
        assert_eq!(loaded.interval_us, 20833);
        assert_eq!(loaded.p50_us, 7);
        assert_eq!(loaded.p95_us, 42);
        assert_eq!(loaded.p99_us, 100);
        assert_eq!(loaded.max_us, 493);
        assert_eq!(loaded.sample_n, 64);
    }

    /// When the selected device is present in the port list but phys_out is None
    /// (not yet connected), handle_port_scan must attempt to connect and, on
    /// success, record a backoff success and call try_connect_in for passthrough.
    /// Uses a loopback port so try_connect_out succeeds deterministically.
    #[test]
    fn handle_port_scan_connects_when_device_present_unconnected() {
        let name = format!(
            "EtherTap Test Connect {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for connect test");

        let worker = make_test_worker(false);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut targets = vec![Target::new(descriptor(&name))]; // not yet connected
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[], // loopback port present via registered_names() union
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets[0].phys_out.is_some(),
            "loopback port should be connected after scan"
        );
        assert!(
            worker
                .bridge_connected
                .load(std::sync::atomic::Ordering::Acquire),
            "bridge_connected must be true after successful connect"
        );
        assert!(
            !targets[0].backoff.is_cooling_down(),
            "backoff must reset (record_success) after a successful connect"
        );
    }

    /// When a target's backoff is cooling down, `scan_one_target` must skip it
    /// without mutating its connection state — otherwise it would hammer a
    /// just-failed device at full scan-timer rate instead of respecting the
    /// backoff delay.
    #[test]
    fn handle_port_scan_skips_when_backoff_cooling_down() {
        let worker = make_test_worker(false);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut target = Target::new(descriptor("FakeDevice"));
        target.backoff = crate::reconnect::Backoff::new(100, 10000);
        target.backoff.record_failure(); // puts it in cooling-down state
        assert!(target.backoff.is_cooling_down());
        let mut targets = vec![target];

        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[descriptor("FakeDevice")],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        // Still None — the cooling-down skip prevented the connect attempt.
        assert!(
            targets[0].phys_out.is_none(),
            "backoff cooling must prevent connect attempt"
        );
    }

    /// A flapping/absent target's cooling-down `Backoff` must never block a
    /// reconnect attempt for a healthy target elsewhere in the list — each
    /// target's `Backoff` is fully independent (spec success criterion).
    #[test]
    fn handle_port_scan_one_target_cooling_down_does_not_block_another() {
        let name = format!(
            "EtherTap Test Independent Backoff {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for independent-backoff test");

        let worker = make_test_worker(false);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();

        let mut cooling = Target::new(descriptor("FakeDevice Cooling"));
        cooling.backoff = crate::reconnect::Backoff::new(100, 10000);
        cooling.backoff.record_failure();
        assert!(cooling.backoff.is_cooling_down());

        let healthy = Target::new(descriptor(&name)); // registered loopback, connectable

        let mut targets = vec![cooling, healthy];
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[], // "FakeDevice Cooling" absent from hardware ports either way
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets[0].phys_out.is_none(),
            "the cooling-down target must stay disconnected (its Backoff is still skipping)"
        );
        assert!(
            targets[1].phys_out.is_some(),
            "the second target's own Backoff must not be blocked by the first target's cooldown"
        );
    }

    /// When a connected device disappears from the port list, `handle_port_scan`
    /// must clear `phys_out` / `phys_in` and update the bridge-connected atom.
    #[test]
    fn handle_port_scan_device_disappears_disconnects() {
        let name = format!(
            "EtherTap Test Disappear {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for disappear test");

        let worker = make_test_worker(false);
        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        // Connect to the loopback port so phys_out is Some.
        let mut target = Target::new(descriptor(&name));
        target.phys_out = try_connect_out(&name);
        assert!(target.phys_out.is_some());
        let mut targets = vec![target];
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        // Drop the registered port so it disappears from loopback_names().
        drop(_port);

        // Simulate a scan where the device is no longer listed anywhere.
        handle_port_scan(
            &[], // no hardware ports
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets[0].phys_out.is_none(),
            "disappeared device must disconnect phys_out"
        );
        assert!(
            !worker
                .bridge_connected
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }

    /// When a selected device is present AND already connected (`phys_out.is_some()`),
    /// `handle_port_scan` must set `bridge_connecting = false` and leave the
    /// connection intact — no reconnect attempt, no state mutation.
    #[test]
    fn handle_port_scan_device_present_and_already_connected() {
        let name = format!(
            "EtherTap Test AlreadyConn {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback");

        let worker = make_test_worker(false);
        worker
            .bridge_connecting
            .store(true, std::sync::atomic::Ordering::Release);

        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut target = Target::new(descriptor(&name));
        target.phys_out = try_connect_out(&name);
        assert!(target.phys_out.is_some());
        let mut targets = vec![target];
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[], // loopback port is still registered, so it IS present via loopback union
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets[0].phys_out.is_some(),
            "connected port must remain connected"
        );
        assert!(
            !worker
                .bridge_connecting
                .load(std::sync::atomic::Ordering::Acquire),
            "bridge_connecting must be cleared when already connected"
        );
    }

    /// When the target list is empty, `handle_port_scan` must set
    /// `bridge_connecting = false` regardless of the port list — there is
    /// nothing to connect to.
    #[test]
    fn handle_port_scan_no_device_selected_clears_connecting() {
        let worker = make_test_worker(false);
        worker
            .bridge_connecting
            .store(true, std::sync::atomic::Ordering::Release);

        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut targets: Vec<Target> = Vec::new();
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[descriptor("SomeDevice")],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            !worker
                .bridge_connecting
                .load(std::sync::atomic::Ordering::Acquire),
            "bridge_connecting must be cleared when no device is selected"
        );
    }

    /// Fan-out isolation (spec success criterion): when one target's send
    /// fails, only that target disconnects — the `Tick` handler's loop must
    /// keep sending to the rest. Calls `fan_out_tick` directly — the same
    /// function the `ClockMsg::Tick` select-loop arm calls — so this test
    /// exercises production code, not a hand-copied stand-in that could
    /// silently drift from it.
    #[test]
    fn tick_fan_out_isolates_one_target_send_failure() {
        let ok_name = format!(
            "EtherTap Test FanOut OK {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let fail_name = format!(
            "EtherTap Test FanOut Fail {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let ok_port = midi_loopback::register(&ok_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register ok port");
        let fail_port = midi_loopback::register(&fail_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register fail port");

        let mut ok_target = Target::new(descriptor(&ok_name));
        ok_target.phys_out = try_connect_out(&ok_name);
        assert!(ok_target.phys_out.is_some());

        let mut fail_target = Target::new(descriptor(&fail_name));
        fail_target.phys_out = try_connect_out(&fail_name);
        assert!(fail_target.phys_out.is_some());
        // Drop the receiving end so the loopback Sender's next send fails —
        // mirrors a hardware port disappearing mid-send.
        drop(fail_port);

        let mut targets = [ok_target, fail_target];

        fan_out_tick(&mut targets, CLOCK_BYTE);

        assert!(
            targets[1].phys_out.is_none(),
            "the failing target must disconnect"
        );
        assert!(
            targets[0].phys_out.is_some(),
            "a healthy target must stay connected after another target's send failure"
        );
        let received = ok_port
            .try_recv()
            .expect("the healthy target must still have received the tick");
        assert_eq!(received, vec![0xF8]);
    }

    /// Passthrough-primary rule (spec success criterion): the first HARDWARE
    /// entry in list order gets `try_connect_in` attention, never a loopback
    /// entry ahead of it, and reordering changes which target is primary.
    #[test]
    fn passthrough_primary_idx_skips_leading_loopback_entries() {
        let loopback_name = format!(
            "EtherTap Test Primary Loopback {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&loopback_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for primary test");

        let targets = vec![
            Target::new(descriptor(&loopback_name)), // loopback — never primary
            Target::new(descriptor("Some Hardware Port")), // first hardware entry
            Target::new(descriptor("Another Hardware Port")),
        ];

        assert_eq!(
            passthrough_primary_idx(&targets),
            Some(1),
            "passthrough primary must be the first HARDWARE entry, skipping leading loopback ports"
        );
    }

    /// All-loopback target list → no passthrough primary at all (loopback
    /// never supports input passthrough, per `try_connect_in`'s existing
    /// short-circuit).
    #[test]
    fn passthrough_primary_idx_none_when_all_loopback() {
        let name = format!(
            "EtherTap Test All Loopback {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port =
            midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY).expect("register");

        let targets = vec![Target::new(descriptor(&name))];
        assert_eq!(
            passthrough_primary_idx(&targets),
            None,
            "an all-loopback target list has no passthrough primary"
        );
    }

    /// `scan_one_target` must only ever attach `phys_in` when told it is the
    /// primary; a non-primary hardware target reconnecting must stay
    /// passthrough-less. Also covers the display-primary vs
    /// passthrough-primary distinction: `bridge_connected` (display) is
    /// driven by `targets[0]` regardless of hardware/loopback, independent of
    /// this test's passthrough assertion.
    #[test]
    fn scan_one_target_only_attaches_phys_in_when_primary() {
        let name = format!(
            "EtherTap Test NonPrimary {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for non-primary test");

        let mut target = Target::new(descriptor(&name));
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        // `scan_one_target` checks presence against the `known_ports` it's
        // handed directly — the loopback-registry union happens one level up
        // in `handle_port_scan` — so pass the name explicitly here.
        scan_one_target(
            &mut target,
            &[descriptor(&name)],
            false,
            &pass_tx,
            &pass_drop_count,
        );

        assert!(
            target.phys_out.is_some(),
            "non-primary target must still connect its output"
        );
        assert!(
            target.phys_in.is_none(),
            "non-primary target must never attach passthrough input (loopback also never does, \
             but the assertion holds regardless: only the primary attempts try_connect_in)"
        );
    }

    /// Checkpoint 7 success criterion: `stable_id` must genuinely be
    /// REACHED through the live `scan_one_target` path, not just exercised
    /// in `matches()` unit tests with hand-built descriptors. Saved target
    /// carries its original name + a `stable_id`; the live-scanned port
    /// reports the SAME `stable_id` under a DIFFERENT (OS-renamed) name — if
    /// `scan_one_target`'s presence check fell back to name equality (the
    /// bug Checkpoint 7 fixed), this live port would never match and the
    /// target would stay disconnected forever.
    ///
    /// The loopback port is registered under the RENAMED (live) name, not
    /// the saved one — Checkpoint 9 closed a follow-on bug where presence
    /// detection matched via `stable_id` but the actual connect call still
    /// used the stale saved name; see
    /// `scan_one_target_connects_using_live_name_after_rename_and_persists_it`
    /// for the dedicated regression test that pins that behavior with a
    /// loopback port registered ONLY under the stale name absent.
    #[test]
    fn scan_one_target_reconnects_via_stable_id_despite_renamed_live_port() {
        let name = format!(
            "EtherTap Test StableId Rename {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let renamed_name = format!("{name} (renamed)");
        let _port = midi_loopback::register(&renamed_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for stable_id-rename test");

        // Saved target: original name + a stable_id (macOS coremidi unique_id
        // survives OS renames, per the design doc).
        let mut target = Target::new(MidiTargetDescriptor {
            name: name.clone(),
            stable_id: Some(777),
        });

        // Live scan: same stable_id, but a display name that no longer
        // matches the saved one at all.
        let renamed_live_port = MidiTargetDescriptor {
            name: renamed_name.clone(),
            stable_id: Some(777),
        };
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        scan_one_target(
            &mut target,
            &[renamed_live_port],
            false,
            &pass_tx,
            &pass_drop_count,
        );

        assert!(
            target.phys_out.is_some(),
            "presence check must match via stable_id even though the live-scanned port's name \
             differs entirely from the saved target's name — connecting via the LIVE (renamed) \
             name, which is what's registered in the loopback registry"
        );
        assert_eq!(
            target.descriptor.name, renamed_name,
            "a successful reconnect under a renamed live port must update the stored descriptor"
        );
    }

    /// Checkpoint 9: the ACTUAL connect call must use the live-scanned
    /// current name, not the stale saved name. Unlike the Checkpoint 7 test
    /// above (which registers the loopback port under the saved/original
    /// name, so a stale-name connect attempt happens to succeed anyway),
    /// this test registers the loopback port ONLY under the NEW (renamed)
    /// name — a stale-name `try_connect_out` call would fail to find it at
    /// all. Also asserts the corrected name is written back to the
    /// persisted `midi_out_targets` field via `handle_port_scan`'s
    /// write-through, so a future restart doesn't need to rediscover the
    /// rename via `stable_id` matching every session.
    #[test]
    fn scan_one_target_connects_using_live_name_after_rename_and_persists_it() {
        let old_name = format!(
            "EtherTap Test Reconnect Old {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let new_name = format!("{old_name} (renamed)");
        // Only the NEW name is registered — a stale-name connect must fail.
        let _port = midi_loopback::register(&new_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback under the renamed name only");

        let worker = make_test_worker(false);
        *worker.midi_out_targets.lock() = serde_json::to_string(&vec![MidiTargetDescriptor {
            name: old_name.clone(),
            stable_id: Some(4242),
        }])
        .unwrap();

        let mut known_ports: Vec<MidiTargetDescriptor> = Vec::new();
        let mut targets = vec![Target::new(MidiTargetDescriptor {
            name: old_name.clone(),
            stable_id: Some(4242),
        })];
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        handle_port_scan(
            &[MidiTargetDescriptor {
                name: new_name.clone(),
                stable_id: Some(4242),
            }],
            &mut known_ports,
            &mut targets,
            &pass_tx,
            &pass_drop_count,
            &worker,
        );

        assert!(
            targets[0].phys_out.is_some(),
            "must actually connect using the live-scanned (renamed) name, not the stale saved name"
        );
        assert_eq!(
            targets[0].descriptor.name, new_name,
            "the in-memory Target descriptor must be corrected to the live name"
        );

        let persisted: Vec<MidiTargetDescriptor> =
            serde_json::from_str(&worker.midi_out_targets.lock()).unwrap();
        assert_eq!(
            persisted,
            vec![MidiTargetDescriptor {
                name: new_name,
                stable_id: Some(4242),
            }],
            "the corrected name must be written back to the persisted midi_out_targets field"
        );
    }

    /// Risk row from the design doc, exercised through the real
    /// `scan_one_target` path (not just `matches()` in isolation): two
    /// identical-model devices swapped (same display name, different
    /// `stable_id`) must be treated as a DIFFERENT device — no silent
    /// reconnect to the wrong physical unit (CLAUDE.md "no surprise
    /// automation").
    #[test]
    fn scan_one_target_does_not_connect_on_name_match_with_different_stable_id() {
        let name = format!(
            "EtherTap Test StableId Swap {}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback for stable_id-swap test");

        let mut target = Target::new(MidiTargetDescriptor {
            name: name.clone(),
            stable_id: Some(1),
        });
        let swapped_live_port = MidiTargetDescriptor {
            name: name.clone(),
            stable_id: Some(2),
        };
        let (pass_tx, pass_drop_count, _pass_rx) = scan_channels();

        scan_one_target(
            &mut target,
            &[swapped_live_port],
            false,
            &pass_tx,
            &pass_drop_count,
        );

        assert!(
            target.phys_out.is_none(),
            "identical name but differing stable_id must NOT be treated as present — a swapped \
             physical device must never be silently adopted under the old descriptor"
        );
    }

    /// When initial_targets is nonexistent at startup, bridge_connecting=true.
    /// Covers run_worker's initial per-target connect loop (target present in
    /// list, `try_connect_out` fails → `connecting = true`).
    #[test]
    fn run_worker_nonexistent_initial_device_sets_bridge_connecting() {
        let (clock_tx, clock_rx) = crossbeam_channel::bounded(1);
        let (_dc_tx, device_change_rx) = crossbeam_channel::bounded(1);
        let (_disc_tx, disconnect_rx) = crossbeam_channel::bounded(1);
        let (_recon_tx, reconnect_rx) = crossbeam_channel::bounded(1);
        let (_dw_tx, device_watch_rx) = crossbeam_channel::bounded(1);
        let bridge_connected = Arc::new(AtomicBool::new(false));
        let bridge_connecting = Arc::new(AtomicBool::new(false));

        let worker = MidiClockWorker::new(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            clock_rx,
            device_change_rx,
            disconnect_rx,
            reconnect_rx,
            device_watch_rx,
            vec![descriptor("EtherTap Test NonExistent Port 9999999")],
            bridge_connected.clone(),
            bridge_connecting.clone(),
            Arc::new(parking_lot::Mutex::new(Vec::new())),
            Arc::new(AtomicClockStats::default()),
            24,
            Arc::new(parking_lot::Mutex::new(None)),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
        );

        let bc = bridge_connected.clone();
        let bconn = bridge_connecting.clone();
        let handle = std::thread::spawn(move || worker.run());

        // Poll until the worker sets bridge_connecting (set synchronously before the
        // main loop, so this should be near-instant on any machine). 5 s is a generous
        // bound for a slow CI runner.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if bconn.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        assert!(
            bconn.load(std::sync::atomic::Ordering::Acquire),
            "bridge_connecting must be set when device is selected but port not found"
        );
        assert!(
            !bc.load(std::sync::atomic::Ordering::Acquire),
            "bridge_connected must remain false for a nonexistent port"
        );

        drop(clock_tx);
        let _ = handle.join();
    }

    /// When initial_device IS connectable at startup, bridge_connected=true.
    /// Covers run_worker line 400 (phys_in = try_connect_in) — the `if phys_out.is_some()` body.
    #[test]
    fn run_worker_existing_initial_device_sets_bridge_connected() {
        let port_name = format!(
            "EtherTap Test InitDev {} {:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&port_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback port");

        let (clock_tx, clock_rx) = crossbeam_channel::bounded(1);
        let (_dc_tx, device_change_rx) = crossbeam_channel::bounded(1);
        let (_disc_tx, disconnect_rx) = crossbeam_channel::bounded(1);
        let (_recon_tx, reconnect_rx) = crossbeam_channel::bounded(1);
        let (_dw_tx, device_watch_rx) = crossbeam_channel::bounded(1);
        let bridge_connected = Arc::new(AtomicBool::new(false));
        let bridge_connecting = Arc::new(AtomicBool::new(false));

        let worker = MidiClockWorker::new(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            clock_rx,
            device_change_rx,
            disconnect_rx,
            reconnect_rx,
            device_watch_rx,
            vec![descriptor(&port_name)],
            bridge_connected.clone(),
            bridge_connecting.clone(),
            Arc::new(parking_lot::Mutex::new(Vec::new())),
            Arc::new(AtomicClockStats::default()),
            24,
            Arc::new(parking_lot::Mutex::new(None)),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
        );

        let bc = bridge_connected.clone();
        let handle = std::thread::spawn(move || worker.run());

        // Poll until bridge_connected flips — it is set synchronously before the
        // main loop. 5 s covers the worst-case slow CI runner.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if bc.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        assert!(
            bc.load(std::sync::atomic::Ordering::Acquire),
            "bridge_connected must be true when initial device is connectable"
        );

        drop(clock_tx);
        let _ = handle.join();
    }

    /// End-to-end: a real `disconnect_rx` send reaches `Target::suppress()`
    /// inside `run_worker`'s select loop and flips `bridge_connected` to
    /// false — the concrete path the editor's "disconnect" action depends
    /// on, not just the pure `Target::suppress()` unit above. Continues on
    /// to a real `reconnect_rx` send reaching `Target::unsuppress()` and
    /// flipping `bridge_connected` back true — the editor's "reconnect"
    /// action's concrete path.
    #[test]
    fn run_worker_disconnect_rx_suppresses_and_reconnect_rx_restores_the_display_primary_target() {
        let port_name = format!(
            "EtherTap Test DisconnectRx {} {:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let _port = midi_loopback::register(&port_name, midi_loopback::DEFAULT_CAPACITY)
            .expect("register loopback port");

        let (clock_tx, clock_rx) = crossbeam_channel::bounded(1);
        let (_dc_tx, device_change_rx) = crossbeam_channel::bounded(1);
        let (disconnect_tx, disconnect_rx) = crossbeam_channel::bounded(1);
        let (reconnect_tx, reconnect_rx) = crossbeam_channel::bounded(1);
        let (_dw_tx, device_watch_rx) = crossbeam_channel::bounded(1);
        let bridge_connected = Arc::new(AtomicBool::new(false));
        let bridge_connecting = Arc::new(AtomicBool::new(false));

        let worker = MidiClockWorker::new(
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
            clock_rx,
            device_change_rx,
            disconnect_rx,
            reconnect_rx,
            device_watch_rx,
            vec![descriptor(&port_name)],
            bridge_connected.clone(),
            bridge_connecting.clone(),
            Arc::new(parking_lot::Mutex::new(Vec::new())),
            Arc::new(AtomicClockStats::default()),
            24,
            Arc::new(parking_lot::Mutex::new(None)),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
            Arc::new(parking_lot::Mutex::new("[]".to_string())),
        );

        let bc = bridge_connected.clone();
        let handle = std::thread::spawn(move || worker.run());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if bc.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            bc.load(std::sync::atomic::Ordering::Acquire),
            "precondition: target must be connected before disconnecting it"
        );

        disconnect_tx
            .send(descriptor(&port_name))
            .expect("disconnect_rx must still be open");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if !bc.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            !bc.load(std::sync::atomic::Ordering::Acquire),
            "bridge_connected must flip false once disconnect_rx suppresses the target"
        );

        // Editor "reconnect" action — un-suppress and expect the worker to
        // pick the target back up on its own, no remove+re-add required.
        reconnect_tx
            .send(descriptor(&port_name))
            .expect("reconnect_rx must still be open");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if bc.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            bc.load(std::sync::atomic::Ordering::Acquire),
            "bridge_connected must flip back true once reconnect_rx un-suppresses the target"
        );

        drop(clock_tx);
        let _ = handle.join();
    }
}
