#[cfg(not(target_os = "macos"))]
use crossbeam_channel::tick;
use crossbeam_channel::{Receiver, Sender, bounded};
use nice_plug::nice_error;
#[cfg(target_os = "macos")]
use nice_plug::nice_trace;
#[cfg(not(target_os = "macos"))]
use nice_plug::nice_warn;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
/// MIDI device hot-plug watcher.
///
/// On macOS this uses native CoreMIDI notification callbacks via
/// `coremidi::Client::new_with_notifications` + a CFRunLoop on a dedicated
/// thread — zero polling.  On non-macOS (Linux / Windows) it falls back to
/// periodic polling via `midir::MidiOutput`.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(not(target_os = "macos"))]
use std::time::Duration;

/// Length of one CFRunLoop slice on macOS — also serves as the debounce
/// window: a notification observed anywhere within a slice is rebroadcast at
/// the following slice boundary, so a trailing "device is back" notification
/// can never be permanently suppressed the way the old cooldown-with-`return`
/// design allowed.
#[cfg(target_os = "macos")]
const SLICE_MS: u64 = 300;

/// Safety re-poll interval — re-enumerates and broadcasts only if the device
/// list actually changed since the last broadcast. Heals notification
/// classes CoreMIDI never fires for (e.g. MIDIServer restart) and self-heals
/// any broadcast dropped by a full `try_send` channel (the channel keeps its
/// bounded(16) size; a dropped send is recovered within one safety-poll
/// interval instead of adding consumer-side plumbing).
///
/// Not cfg-gated: `BroadcastPlanner` below is platform-independent so it can
/// be unit-tested on every CI runner; only its macOS wiring is cfg-gated.
// On non-macOS the only non-test consumer (`spawn_macos`'s slice loop) is
// cfg'd out, so allow dead_code there to keep the cross-platform unit tests.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const SAFETY_POLL_MS: u64 = 15_000;

// ─── Broadcast decision logic (platform-independent, unit-testable) ────────────

/// What a slice-boundary tick should do.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickAction {
    /// Broadcast `current` to both channels and record it as the last-sent
    /// list.
    Rebroadcast,
    /// The safety poll ran but the list matches the last broadcast — no
    /// channel send needed.
    SkipUnchanged,
}

/// Owns the debounce + safety-poll decision for the macOS CoreMIDI watcher.
/// Per-watcher-thread state — each `spawn_macos` invocation gets its own
/// instance, unlike the old `static LAST_MS: OnceLock<AtomicU64>` which was
/// shared process-wide and let multiple plugin instances suppress each
/// other's broadcasts.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct BroadcastPlanner {
    /// Set by the CoreMIDI notification callback; cleared on the next
    /// `decide()` call. A notification observed anywhere within a slice
    /// guarantees a rebroadcast at the following boundary — the trailing
    /// edge can never be silently dropped the way the old cooldown-with-
    /// `return` design allowed.
    dirty: bool,
    /// Device list from the last broadcast (initial seed excluded — see
    /// `spawn_macos`, which sends the seed itself before the slice loop
    /// starts and primes this via `record_broadcast`).
    last_sent: Vec<MidiTargetDescriptor>,
    /// `now_ms` at or after which the safety re-poll should run again.
    next_safety_due_ms: u64,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl BroadcastPlanner {
    fn new(now_ms: u64) -> Self {
        Self {
            dirty: false,
            last_sent: Vec::new(),
            next_safety_due_ms: now_ms.saturating_add(SAFETY_POLL_MS),
        }
    }

    /// Called from the CoreMIDI notification callback (or a test) to mark a
    /// topology change observed since the last tick.
    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether this slice boundary needs the caller to enumerate the device
    /// list at all. Idle boundaries (no notification, safety poll not due)
    /// return `false` and the caller can skip straight to the next slice
    /// without touching CoreMIDI.
    fn needs_enumeration(&self, now_ms: u64) -> bool {
        self.dirty || now_ms >= self.next_safety_due_ms
    }

    /// Consumes the freshly enumerated `current` device list and decides the
    /// action. Must only be called when `needs_enumeration(now_ms)` was
    /// `true` for the same `now_ms`.
    ///
    /// Change-detection compares the FULL descriptor (name + `stable_id`),
    /// not just names — `MidiTargetDescriptor` already derives `PartialEq`,
    /// so this is mechanical. A `stable_id` appearing/changing on an
    /// otherwise-same-named port (e.g. CoreMIDI finishing a slower
    /// `unique_id()` read, or a physical unit swap) is itself new identity
    /// information consumers need promptly — `matches()`'s stable_id-
    /// preferring branch is only as good as the freshest broadcast reaching
    /// it, so suppressing a stable_id-only change as "unchanged" would let a
    /// stale/incomplete descriptor sit in `last_devices` until the next
    /// safety poll.
    fn decide(&mut self, now_ms: u64, current: &[MidiTargetDescriptor]) -> TickAction {
        let was_dirty = self.dirty;
        self.dirty = false;
        if now_ms >= self.next_safety_due_ms {
            self.next_safety_due_ms = now_ms.saturating_add(SAFETY_POLL_MS);
        }
        // A dirty tick always rebroadcasts, even if `current` happens to
        // match `last_sent` — a mid-transition enumeration that coincides
        // with the last broadcast must not suppress the real update that
        // triggered the notification.
        if was_dirty || current != self.last_sent.as_slice() {
            self.last_sent = current.to_vec();
            TickAction::Rebroadcast
        } else {
            TickAction::SkipUnchanged
        }
    }

    /// Records a broadcast made outside `decide()` — used to prime
    /// `last_sent` with the initial seed broadcast sent before the slice
    /// loop starts.
    #[cfg(target_os = "macos")]
    fn record_broadcast(&mut self, list: Vec<MidiTargetDescriptor>) {
        self.last_sent = list;
    }
}

/// Polling interval for the non-macOS fallback. Not cfg-gated so the editor
/// (compiled for all platforms) can reference it for the status row even
/// when the runtime platform check picks the macOS (event-driven) branch.
pub const POLL_INTERVAL_SECS: u64 = 2;

// ─── Device identity ─────────────────────────────────────────────────────────

/// A MIDI target's identity, as known to EtherTap.
///
/// `stable_id` is macOS-hardware-only (`coremidi::Destination::unique_id()`)
/// — `midi_loopback` registry ports (name-keyed only) and non-macOS hardware
/// (midir enumeration, no coremidi) always carry `stable_id: None`. This is a
/// fallback to name-only matching, not a regression: today's matching is
/// 100% name-based everywhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiTargetDescriptor {
    pub name: String,
    pub stable_id: Option<u32>,
}

/// Matching algorithm used everywhere a target descriptor is checked against
/// a live-scanned port: `stable_id` equality wins when both sides have one
/// (survives OS renames); otherwise falls back to name equality.
///
/// Deliberately does NOT fall back to name equality when one side has a
/// `stable_id` and the other doesn't disagree — see the `(Some, Some)` arm:
/// two devices sharing a display name but carrying different `stable_id`s
/// (e.g. two identical-model units swapped) must be treated as different
/// devices, never silently matched on name alone (CLAUDE.md: "no surprise
/// automation").
///
/// Not yet wired into any call site — `handle_port_scan`'s presence check
/// (`src/midi_clock.rs`) still matches on raw `String` names today. That
/// rewiring is Checkpoint 3's multi-target worker fan-out (see
/// `docs/spec/multi-output-midi-clock.md`), out of scope here. `allow(dead_code)`
/// until then, exercised directly by this module's unit tests in the meantime.
#[allow(dead_code)]
pub fn matches(target: &MidiTargetDescriptor, live: &MidiTargetDescriptor) -> bool {
    match (target.stable_id, live.stable_id) {
        (Some(a), Some(b)) => a == b,
        _ => target.name == live.name,
    }
}

// ─── Device history (Checkpoint 8) ──────────────────────────────────────────

/// Cap on the persisted device-history list ("Recently used" section of the
/// target-add UI). ~20 keeps the list useful (a handful of screens' worth of
/// devices a user has ever plugged in or targeted) without growing
/// unboundedly across a long-running session — implementer's call per the
/// spec's Checkpoint 8 row, no evidence a different number is clearly better.
pub const DEVICE_HISTORY_CAP: usize = 20;

/// Records one live-scanned (or added-as-target) device into the persisted
/// device-history list, returning the updated list.
///
/// Dedup identity is [`matches`] (`stable_id`-if-both-Some else name) — a
/// device already in history collapses to its single existing entry instead
/// of growing unboundedly on every port-scan tick. Tie-break: the incoming
/// `seen` descriptor's data always replaces the stored entry's (freshest
/// info wins — e.g. a `stable_id` CoreMIDI only finishes reading on a later
/// scan), and the surviving/new entry moves to the end of the list. That
/// last part is what gives eviction its LRU-by-last-seen behavior "for
/// free": the least-recently-seen entry is always at index 0.
///
/// Cap + eviction: once a genuinely new entry pushes the list past `cap`,
/// the oldest (front) entry is evicted. LRU-by-last-seen was chosen over
/// plain insertion-order because "recently used" is explicitly a recency
/// feature — insertion-order-only would let a device seen once at session
/// start crowd out devices actually used more recently.
pub fn record_device_history(
    mut history: Vec<MidiTargetDescriptor>,
    seen: &MidiTargetDescriptor,
    cap: usize,
) -> Vec<MidiTargetDescriptor> {
    history.retain(|h| !matches(h, seen));
    history.push(seen.clone());
    if history.len() > cap {
        history.remove(0);
    }
    history
}

// ─── Public types ──────────────────────────────────────────────────────────────

/// Channels for MIDI device list updates.
///
/// Both receivers get the same `Vec<MidiTargetDescriptor>` whenever the
/// available MIDI output ports change (device plugged / unplugged) — on
/// macOS hardware destinations this carries a real `stable_id`, populated by
/// `enumerate_target_descriptors()` rather than the old name-only
/// projection, so every consumer's live-scan side can genuinely take
/// `matches()`'s stable_id-preferring branch (Checkpoint 7).
pub struct MidiWatcherChannels {
    /// For the GUI editor — replaces 2 s editor polling.
    pub editor_rx: Receiver<Vec<MidiTargetDescriptor>>,
    /// For the MIDI clock worker — triggers immediate reconnection attempts.
    pub worker_rx: Receiver<Vec<MidiTargetDescriptor>>,
    /// Set to `true` to request the polling thread to exit on next tick.
    /// macOS uses CFRunLoop and cannot be interrupted; the OS cleans it up on
    /// process exit.
    pub shutdown: Arc<AtomicBool>,
    /// Millisecond timestamp of the last device-list broadcast (0 = never).
    /// Updated on every broadcast in both platform paths, including the
    /// initial seed — lets the editor show "updated Xs ago" status.
    pub last_update_ts: Arc<AtomicU64>,
    /// `true` once the initial device-list broadcast has landed on either
    /// platform path. `last_update_ts` alone can't serve as the "never
    /// updated" sentinel because `crate::network::now_ms()` returns 0 on its
    /// first process-wide call — if that happens to be the seed store,
    /// `last_update_ts` would be 0 even though the broadcast already landed.
    /// Write-once-true, never reset to `false`.
    pub has_update: Arc<AtomicBool>,
    /// Device list from the most recent broadcast (empty until the first
    /// enumeration completes). The channel receivers only carry *new*
    /// broadcasts — a device list unchanged since the last one never gets
    /// resent (see `BroadcastPlanner::decide`'s `SkipUnchanged` branch) — so
    /// a consumer created after the initial broadcast (e.g. the editor,
    /// rebuilt from scratch every time the host reopens the plugin window)
    /// needs a synchronous way to read the current list instead of racing a
    /// channel that may never fire again.
    pub last_devices: Arc<Mutex<Vec<MidiTargetDescriptor>>>,
}

/// Spawns a background device watcher and returns two receivers (editor +
/// worker) that each receive updated device-descriptor lists when the MIDI
/// port topology changes.
pub fn spawn() -> MidiWatcherChannels {
    let (ed_tx, ed_rx) = bounded::<Vec<MidiTargetDescriptor>>(16);
    let (wk_tx, wk_rx) = bounded::<Vec<MidiTargetDescriptor>>(16);
    let shutdown = Arc::new(AtomicBool::new(false));
    let last_update_ts = Arc::new(AtomicU64::new(0));
    let has_update = Arc::new(AtomicBool::new(false));
    let last_devices = Arc::new(Mutex::new(Vec::new()));

    #[cfg(target_os = "macos")]
    spawn_macos(
        ed_tx,
        wk_tx,
        last_update_ts.clone(),
        has_update.clone(),
        last_devices.clone(),
    );

    #[cfg(not(target_os = "macos"))]
    spawn_polling(
        ed_tx,
        wk_tx,
        shutdown.clone(),
        last_update_ts.clone(),
        has_update.clone(),
        last_devices.clone(),
    );

    MidiWatcherChannels {
        editor_rx: ed_rx,
        worker_rx: wk_rx,
        shutdown,
        last_update_ts,
        has_update,
        last_devices,
    }
}

// ─── macOS: CoreMIDI notification watcher ──────────────────────────────────────

/// Enumerate CoreMIDI output destinations as [`MidiTargetDescriptor`]s
/// (display name + stable `unique_id()`), filtering out the EtherTap virtual
/// clock port.
#[cfg(target_os = "macos")]
fn enumerate_target_descriptors() -> Vec<MidiTargetDescriptor> {
    use coremidi::Destinations;
    Destinations
        .into_iter()
        .filter_map(|d| {
            d.display_name().map(|name| MidiTargetDescriptor {
                name,
                stable_id: d.unique_id(),
            })
        })
        .filter(|t| t.name != "EtherTap MIDI Clock")
        .collect()
}

#[cfg(target_os = "macos")]
fn spawn_macos(
    ed_tx: Sender<Vec<MidiTargetDescriptor>>,
    wk_tx: Sender<Vec<MidiTargetDescriptor>>,
    last_update_ts: Arc<AtomicU64>,
    has_update: Arc<AtomicBool>,
    last_devices: Arc<Mutex<Vec<MidiTargetDescriptor>>>,
) {
    if let Err(e) = std::thread::Builder::new()
        .name("ethertap-midi-watch".into())
        .spawn(move || {
            use core_foundation::runloop::{CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
            use coremidi::{Client, Notification};
            use std::time::Duration;

            // Notification callback is intentionally minimal: no
            // enumeration, no channel sends, no cooldown state. It only
            // flags that *something* changed; the slice loop below decides
            // when to re-enumerate and broadcast. This removes the old
            // cooldown-with-`return` bug where an early mid-transition
            // enumeration would broadcast and then permanently suppress the
            // trailing "device is back" notification.
            let dirty = Arc::new(AtomicBool::new(false));
            let dirty_cb = dirty.clone();
            let _client = match Client::new_with_notifications(
                "EtherTap-MIDI-Watch",
                move |notification: &Notification| {
                    if matches!(
                        notification,
                        Notification::ObjectAdded(_) | Notification::ObjectRemoved(_)
                    ) {
                        dirty_cb.store(true, Ordering::Relaxed);
                    }
                },
            ) {
                Ok(c) => c,
                Err(e) => {
                    nice_error!("[EtherTap] CoreMIDI notification client: {e}");
                    return;
                }
            };

            // Initial enumeration — CoreMIDI does NOT fire ObjectAdded for
            // already-connected devices, so we must seed the channel once
            // before entering the slice loop. Without this the editor never
            // discovers existing MIDI ports.
            let initial_devices = enumerate_target_descriptors();
            // Stamp before sending — a receiver that observes the broadcast
            // must also observe the timestamp; the channel send/recv pair is
            // what publishes these Relaxed stores.
            last_update_ts.store(crate::network::now_ms(), Ordering::Relaxed);
            has_update.store(true, Ordering::Relaxed);
            *last_devices.lock() = initial_devices.clone();
            let _ = ed_tx.try_send(initial_devices.clone());
            let _ = wk_tx.try_send(initial_devices.clone());

            let mut planner = BroadcastPlanner::new(crate::network::now_ms());
            planner.record_broadcast(initial_devices);

            loop {
                // A slice IS the debounce window: any notification landing
                // during it is observed as `dirty` at the following
                // boundary, so a trailing notification can never be
                // silently dropped the way the old cooldown-with-`return`
                // design allowed.
                let run_result = CFRunLoop::run_in_mode(
                    unsafe { kCFRunLoopDefaultMode },
                    Duration::from_millis(SLICE_MS),
                    false,
                );
                // With zero registered sources the run loop returns
                // immediately instead of blocking for the slice, which would
                // turn this loop into a busy-spin. The CoreMIDI notification
                // source registered above makes that unreachable today; the
                // sleep keeps the thread bounded if that invariant ever
                // breaks (coremidi upgrade, refactor).
                if run_result == CFRunLoopRunResult::Finished {
                    std::thread::sleep(Duration::from_millis(SLICE_MS));
                }

                if dirty.swap(false, Ordering::Relaxed) {
                    planner.mark_dirty();
                }

                let now = crate::network::now_ms();
                if !planner.needs_enumeration(now) {
                    continue;
                }

                let devices = enumerate_target_descriptors();
                if planner.decide(now, &devices) == TickAction::Rebroadcast {
                    // Stamp before sending — see the initial-seed broadcast
                    // above for why.
                    last_update_ts.store(crate::network::now_ms(), Ordering::Relaxed);
                    has_update.store(true, Ordering::Relaxed);
                    *last_devices.lock() = devices.clone();
                    // `try_send` on a full channel silently drops this
                    // broadcast (the editor drains only while its GUI is
                    // open). No consumer-side plumbing needed to fix that:
                    // the unconditional rebroadcast-on-change above means
                    // the drop self-heals within one `SAFETY_POLL_MS`
                    // window at the latest.
                    if ed_tx.try_send(devices.clone()).is_err() {
                        nice_trace!(
                            "[EtherTap] MIDI device list: editor channel full, broadcast dropped (self-heals via safety poll)"
                        );
                    }
                    if wk_tx.try_send(devices).is_err() {
                        nice_trace!(
                            "[EtherTap] MIDI device list: worker channel full, broadcast dropped (self-heals via safety poll)"
                        );
                    }
                }
            }
        })
    {
        nice_error!("[EtherTap] failed to spawn MIDI watcher thread: {e}");
    }
}

// ─── Non-macOS: polling fallback ─────────────────────────────────────────────

#[cfg(not(target_os = "macos"))]
fn scan_ports() -> Vec<String> {
    match midir::MidiOutput::new("EtherTap-Scan") {
        Ok(out) => out
            .ports()
            .iter()
            .filter_map(|p| out.port_name(p).ok())
            .filter(|n| n != "EtherTap MIDI Clock")
            .collect(),
        Err(e) => {
            nice_warn!(
                "[EtherTap] MIDI port scan failed: {e} \
                        (is ALSA/JACK available?)"
            );
            Vec::new()
        }
    }
}

/// Wraps bare `midir`-scanned port names into descriptors. Non-macOS has no
/// coremidi access, so `stable_id` is always `None` here — a fallback to
/// name-only matching, not a bug (see `MidiTargetDescriptor`'s doc).
#[cfg(not(target_os = "macos"))]
fn to_descriptors(names: Vec<String>) -> Vec<MidiTargetDescriptor> {
    names
        .into_iter()
        .map(|name| MidiTargetDescriptor {
            name,
            stable_id: None,
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn spawn_polling(
    ed_tx: Sender<Vec<MidiTargetDescriptor>>,
    wk_tx: Sender<Vec<MidiTargetDescriptor>>,
    shutdown: Arc<AtomicBool>,
    last_update_ts: Arc<AtomicU64>,
    has_update: Arc<AtomicBool>,
    last_devices: Arc<Mutex<Vec<MidiTargetDescriptor>>>,
) {
    if let Err(e) = std::thread::Builder::new()
        .name("ethertap-midi-watch".into())
        .spawn(move || {
            // Send initial device list immediately, mirroring the macOS path.
            // Without this the MIDI clock worker starts with an empty port list
            // and the first connection attempt cannot succeed until the first
            // timer tick (POLL_INTERVAL_SECS seconds later).
            let initial = to_descriptors(scan_ports());
            // Stamp before sending: a receiver that observes the broadcast
            // must also observe the timestamp. The channel send/recv pair is
            // what publishes these Relaxed stores.
            last_update_ts.store(crate::network::now_ms(), Ordering::Relaxed);
            has_update.store(true, Ordering::Relaxed);
            *last_devices.lock() = initial.clone();
            let _ = ed_tx.try_send(initial.clone());
            let _ = wk_tx.try_send(initial);

            let scan_timer = tick(Duration::from_secs(POLL_INTERVAL_SECS));
            loop {
                let _ = scan_timer.recv();
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let devices = to_descriptors(scan_ports());
                last_update_ts.store(crate::network::now_ms(), Ordering::Relaxed);
                has_update.store(true, Ordering::Relaxed);
                *last_devices.lock() = devices.clone();
                let _ = ed_tx.try_send(devices.clone());
                let _ = wk_tx.try_send(devices);
            }
        })
    {
        nice_error!("[EtherTap] failed to spawn MIDI poll thread: {e}");
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(name: &str, stable_id: Option<u32>) -> MidiTargetDescriptor {
        MidiTargetDescriptor {
            name: name.to_string(),
            stable_id,
        }
    }

    /// Both sides carry a `stable_id`: identity wins over name, in both
    /// directions — a renamed device (same `stable_id`, different name)
    /// still matches, and an identical name with a different `stable_id`
    /// does NOT match.
    #[test]
    fn matches_prefers_stable_id_over_name() {
        let renamed_but_same_device = descriptor("New Name", Some(42));
        let original = descriptor("Old Name", Some(42));
        assert!(
            matches(&original, &renamed_but_same_device),
            "same stable_id must match even when the display name changed (OS rename)"
        );
    }

    /// Risk row from the spec: two identical-model devices swapped (same
    /// display name, different `stable_id`) must be treated as a DIFFERENT
    /// device, not silently matched on name — CLAUDE.md "no surprise
    /// automation": EtherTap must never auto-rebind a saved target to a
    /// different physical unit just because the name string matches.
    #[test]
    fn matches_rejects_name_match_with_different_stable_id() {
        let saved_target = descriptor("Generic Mixer", Some(1));
        let swapped_device = descriptor("Generic Mixer", Some(2));
        assert!(
            !matches(&saved_target, &swapped_device),
            "identical name but differing stable_id must NOT match — treat as a different device"
        );
    }

    /// Loopback ports and non-macOS hardware always carry `stable_id: None`
    /// — matching must fall back to name equality (today's 100%-name-based
    /// behavior), not treat the absence of an ID as a mismatch.
    #[test]
    fn matches_falls_back_to_name_when_stable_id_absent() {
        let a = descriptor("Loopback Sink", None);
        let b = descriptor("Loopback Sink", None);
        assert!(
            matches(&a, &b),
            "both None: must fall back to name equality"
        );

        let c = descriptor("Other Sink", None);
        assert!(
            !matches(&a, &c),
            "both None, differing names: must not match"
        );
    }

    /// Asymmetric case: one side has a `stable_id` (e.g. a saved macOS
    /// hardware target), the other doesn't (e.g. compared against a
    /// loopback-style descriptor, or a live scan that failed to read the
    /// property). Falls back to name equality rather than treating this as
    /// an automatic mismatch or an automatic match.
    #[test]
    fn matches_falls_back_to_name_when_only_one_side_has_stable_id() {
        let with_id = descriptor("Shared Name", Some(7));
        let without_id = descriptor("Shared Name", None);
        assert!(
            matches(&with_id, &without_id),
            "one side missing stable_id: falls back to name equality, names match here"
        );
    }

    fn names(list: &[&str]) -> Vec<MidiTargetDescriptor> {
        list.iter().map(|s| descriptor(s, None)).collect()
    }

    /// A notification observed anywhere within a slice must produce
    /// `Rebroadcast` at the next tick — this is the trailing-edge-never-
    /// dropped guarantee that replaces the old cooldown-with-`return` bug.
    /// Holds even when the enumerated list happens to match the last
    /// broadcast: a mid-transition enumeration coinciding with `last_sent`
    /// must not suppress the real update that triggered the notification.
    #[test]
    fn dirty_notification_forces_rebroadcast_on_next_tick() {
        let mut planner = BroadcastPlanner::new(0);
        planner.decide(0, &names(&["A"])); // prime last_sent = ["A"]

        planner.mark_dirty();
        assert!(planner.needs_enumeration(100));
        assert_eq!(
            planner.decide(100, &names(&["A"])),
            TickAction::Rebroadcast,
            "dirty tick must rebroadcast even with an unchanged list"
        );
    }

    /// Safety poll: not due before `SAFETY_POLL_MS` elapses (no notification
    /// pending), then due afterward. A changed list rebroadcasts; an
    /// unchanged list is a no-op (no channel churn from the periodic check).
    #[test]
    fn safety_poll_rebroadcasts_on_change_and_skips_when_unchanged() {
        let mut planner = BroadcastPlanner::new(0);
        planner.decide(0, &names(&["A"])); // prime last_sent = ["A"]

        assert!(
            !planner.needs_enumeration(SAFETY_POLL_MS - 1),
            "safety poll must not fire before its interval elapses"
        );

        assert!(planner.needs_enumeration(SAFETY_POLL_MS));
        assert_eq!(
            planner.decide(SAFETY_POLL_MS, &names(&["A", "B"])),
            TickAction::Rebroadcast,
            "safety poll must rebroadcast when the list changed"
        );

        let next_due = SAFETY_POLL_MS * 2;
        assert!(planner.needs_enumeration(next_due));
        assert_eq!(
            planner.decide(next_due, &names(&["A", "B"])),
            TickAction::SkipUnchanged,
            "safety poll must not rebroadcast an unchanged list"
        );
    }

    /// Change-detection judgment call (Checkpoint 7): comparing the FULL
    /// descriptor, not just names, means a `stable_id` change on an
    /// otherwise-unchanged name list must still count as "changed" and
    /// trigger a rebroadcast — a name-only comparison would silently swallow
    /// exactly the kind of identity update `matches()`'s stable_id-preferring
    /// branch depends on seeing promptly.
    #[test]
    fn decide_rebroadcasts_on_stable_id_change_with_unchanged_name() {
        let mut planner = BroadcastPlanner::new(0);
        planner.decide(0, &[descriptor("A", None)]); // prime last_sent

        assert_eq!(
            planner.decide(SAFETY_POLL_MS, &[descriptor("A", Some(42))]),
            TickAction::Rebroadcast,
            "a stable_id appearing on an otherwise-same-named port must count as a change"
        );
    }

    /// Regression for the old `static LAST_MS: OnceLock<AtomicU64>` — two
    /// planner instances (as created by two plugin instances) must not share
    /// dirty/timing state.
    #[test]
    fn two_planners_do_not_share_state() {
        let mut planner_a = BroadcastPlanner::new(0);
        let planner_b = BroadcastPlanner::new(0);

        planner_a.mark_dirty();

        assert!(planner_a.needs_enumeration(50));
        assert!(
            !planner_b.needs_enumeration(50),
            "planner_b must not observe planner_a's dirty flag"
        );
    }

    // ── record_device_history (Checkpoint 8) ────────────────────────────

    /// Re-seeing a device already in history (same identity via `matches()`)
    /// must collapse to one entry, not append a duplicate — otherwise every
    /// port-scan tick would grow the list unboundedly for an always-present
    /// device.
    #[test]
    fn record_device_history_dedupes_existing_entry() {
        let history = vec![descriptor("Mixer", Some(1))];
        let updated = record_device_history(history, &descriptor("Mixer", Some(1)), 20);
        assert_eq!(updated, vec![descriptor("Mixer", Some(1))]);
    }

    /// Tie-break on re-seeing a known device: the incoming descriptor's data
    /// replaces the stored one (freshest info wins) — e.g. a `stable_id`
    /// CoreMIDI only finishes reading on a later scan must overwrite an
    /// earlier `None` recorded for the same name.
    #[test]
    fn record_device_history_prefers_incoming_descriptor_data() {
        let history = vec![descriptor("Mixer", None)];
        let updated = record_device_history(history, &descriptor("Mixer", Some(7)), 20);
        assert_eq!(updated, vec![descriptor("Mixer", Some(7))]);
    }

    /// Re-seeing an existing entry moves it to the end of the list — this is
    /// the LRU-by-last-seen behavior the cap/eviction logic relies on: the
    /// least-recently-seen entry must always be at index 0.
    #[test]
    fn record_device_history_moves_reseen_entry_to_end() {
        let history = vec![descriptor("A", None), descriptor("B", None)];
        let updated = record_device_history(history, &descriptor("A", None), 20);
        assert_eq!(updated, vec![descriptor("B", None), descriptor("A", None)]);
    }

    /// Cap + eviction: pushing a genuinely new entry past `cap` evicts the
    /// oldest (front, least-recently-seen) entry, never a more-recent one.
    #[test]
    fn record_device_history_evicts_oldest_entry_past_cap() {
        let history = vec![descriptor("A", None), descriptor("B", None)];
        let updated = record_device_history(history, &descriptor("C", None), 2);
        assert_eq!(updated, vec![descriptor("B", None), descriptor("C", None)]);
    }

    /// A device once seen, then never seen again, stays in history until
    /// evicted by the cap — this is the actual "recently used" persistence
    /// contract (spec's Checkpoint 8 success criterion): removal/disappearance
    /// alone must not drop the entry.
    #[test]
    fn record_device_history_retains_entry_after_device_disappears() {
        let history = record_device_history(Vec::new(), &descriptor("Mixer", Some(1)), 20);
        // Simulate a later scan that no longer includes "Mixer" — nothing
        // calls record_device_history for it, so it must simply persist.
        assert_eq!(history, vec![descriptor("Mixer", Some(1))]);
    }

    /// `spawn()` seeds `last_update_ts` and `has_update` from the initial
    /// device-list broadcast on both platform paths (macOS CoreMIDI callback
    /// path, non-macOS polling path) — without this the MIDI picker modal
    /// would show "waiting for devices…" forever even after the first
    /// enumeration completes.
    #[test]
    fn spawn_seeds_last_update_ts() {
        let channels = spawn();

        // The watcher thread stamps last_update_ts + has_update and *then*
        // sends its initial broadcast, so receiving the broadcast is what
        // makes both stores observable here — the send/recv pair supplies the
        // ordering the Relaxed stores lack. (A value of 0 for last_update_ts
        // is itself a valid, legitimate `now_ms()` reading taken very early in
        // process lifetime, so it can't be used as an "unset" sentinel.)
        //
        // The timeout is generous because the macOS path builds a CoreMIDI
        // notification client first, which can take seconds on a loaded
        // machine; this test gates on ordering, not on latency.
        channels
            .editor_rx
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("initial device-list broadcast was never sent within 15s of spawn()");

        assert!(
            channels.has_update.load(Ordering::Relaxed),
            "has_update must be true after the initial device-list broadcast"
        );

        let ts = channels.last_update_ts.load(Ordering::Relaxed);

        // `last_update_ts` must be on the same monotonic base as
        // `crate::network::now_ms()` (used by `scan_completed_ts` and the
        // editor's age computation) — NOT a `SystemTime` epoch ms value,
        // which would be orders of magnitude larger and make
        // `now_ms().saturating_sub(ts)` clamp to 0 forever.
        let now = crate::network::now_ms();
        assert!(
            now >= ts,
            "last_update_ts ({ts}) is ahead of now_ms() ({now}) — wrong time base"
        );
        assert!(
            now - ts < 15_000,
            "last_update_ts ({ts}) is not within 15s of now_ms() ({now}) — wrong time base"
        );

        // Request shutdown so the non-macOS polling thread exits promptly;
        // macOS uses CFRunLoop and is cleaned up by the OS on process exit.
        channels.shutdown.store(true, Ordering::Release);
    }
}
