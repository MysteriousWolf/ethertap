/// Iced-based editor for EtherTap (nice-plug-iced 0.2 / iced 0.14, Elm-style).
///
/// # Colour palette
/// All colours live in `PALETTE` (a `Palette::dark()` constant at the bottom of
/// the "Theme" section).  To produce a different skin, copy `dark()`, rename
/// it, and change the `static PALETTE` assignment — nothing else needs to move.
/// (Named `Palette` rather than `Theme` to avoid colliding with `iced::Theme`,
/// the framework's own theme-catalog type used by every `.style()` closure.)
///
/// Solar Icon Set Bold (PUA U+E900…) is used for all non-text glyphs.
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use nice_plug::prelude::*;
use nice_plug_iced::iced::{
    Alignment, Background, Border, Color, Element, Font, Length, Padding, PollSubNotifier, Shadow,
    Subscription, Task, Theme, font, futures,
    overlay::menu,
    widget::{
        Button, Column, Container, PickList, Row, Space, TextInput, button, container, pick_list,
        text_input, tooltip,
    },
};
use nice_plug_iced::{
    EditorSettings, EditorState, NiceGuiContext, application, create_iced_editor,
};
use parking_lot::Mutex;

#[cfg(feature = "standalone")]
use crate::params::SyncStatus;
use crate::{
    network::{DeviceInfo, NetworkCommand, ScanHealth, now_ms},
    osc,
    params::{EtherTapParams, Ppq, SyncMode},
};

// ─── Fonts ───────────────────────────────────────────────────────────────────
//
// nice-plug-iced (iced 0.14) resolves fonts by (family, weight, style) against
// whatever bytes were registered on the `Application` builder via `.font()` —
// unlike the old nih-plug-iced `Font::External { name, bytes }`, the `name`
// here must match the family name baked into the font file itself. Verified
// against each ttf's `name` table (id 1 = family): both JetBrains Mono files
// share family "JetBrains Mono" and differ only by weight; the Solar icon
// font's baked-in family is the literal "Solar-Icon-Set_Bold".

const SOLAR_BOLD_BYTES: &[u8] = include_bytes!("../assets/Solar-Icon-Set_Bold.ttf");
const LOGO_FONT_BYTES: &[u8] = include_bytes!("../assets/JetBrainsMono-Bold.ttf");
const MONO_FONT_BYTES: &[u8] = include_bytes!("../assets/JetBrainsMono-Regular.ttf");

const SOLAR_BOLD: Font = Font::with_name("Solar-Icon-Set_Bold");
/// Body/UI text font (regular weight).
const MONO_FONT: Font = Font::with_name("JetBrains Mono");
/// Logo font — same family as [`MONO_FONT`], bold weight.
const LOGO_FONT: Font = Font {
    weight: font::Weight::Bold,
    ..MONO_FONT
};

// ─── Text helper ─────────────────────────────────────────────────────────────
// Every text element in the UI uses MONO_FONT.  `t!(expr)` expands to
// `text(expr).font(MONO_FONT)` so callers can still chain `.size()`,
// `.color()`, and `.font(SOLAR_BOLD)` (the last overrides for icon glyphs).
//
// `.line_height(1.0)` pins every text node to a 1:1 (size == line height)
// box. iced 0.14's default is `LineHeight::Relative(1.3)` — every pixel
// value in this file (button padding, row/column spacing, section heights)
// was tuned against the iced 0.4 editor's 1:1 line height, so the 1.3x
// default alone was enough to blow every section's fixed-height budget and
// clip/overflow the 360x280 frame.
macro_rules! t {
    ($s:expr) => {
        nice_plug_iced::iced::widget::text($s)
            .font(MONO_FONT)
            .line_height(1.0)
    };
}

// ─── Icon codepoints (Solar Icon Set Bold, PUA) ──────────────────────────────

mod icon {
    pub const LINK: &str = "\u{ecf2}"; // si-Link — connected
    pub const LINK_BROKEN: &str = "\u{ecf3}"; // si-Link-Broken — disconnected
    pub const ARROW_RIGHT: &str = "\u{e908}"; // si-Arrow-Right
    pub const ARROW_LEFT: &str = "\u{e905}"; // si-Arrow-Left
    pub const BOLT: &str = "\u{ea50}"; // si-Bolt — force / destructive
    pub const SCAN: &str = "\u{ec8a}"; // si-Scanner
    pub const CLOCK: &str = "\u{ed1c}"; // si-Clock-Circle — MIDI clock
}

// ─── Palette ─────────────────────────────────────────────────────────────────
//
// Edit ONLY the colour values inside `Palette::dark()` to restyle the entire
// UI. Field names are intentionally semantic (not widget-specific) so this
// block reads as a design-token palette.

struct Palette {
    // ── Window ────────────────────────────────────────────────────────────
    bg: Color, // window background

    // ── Surfaces (idle buttons, text inputs) ─────────────────────────────
    surface: Color, // button / input fill
    // Single uniform 1px hairline border tone used wherever a flat surface
    // needs an edge (idle buttons, inputs, picklists). One fill colour +
    // (at most) this hairline, no bevels.
    surface_border: Color,
    muted: Color, // idle / placeholder text

    // ── Selected state (active radio option, focused input) ───────────────
    selected_bg: Color,
    selected_border: Color,
    selected_text: Color,

    // ── Force action (momentary bolt button) ─────────────────────────────
    danger_bg: Color, // amber fill
    danger_border: Color,

    // ── Body text ─────────────────────────────────────────────────────────
    text: Color,     // main body
    text_dim: Color, // labels, secondary

    // ── Status ────────────────────────────────────────────────────────────
    ok: Color,   // green — connected, synced
    err: Color,  // red   — disconnected, drift
    warn: Color, // amber — TX activity, connecting

    // ── Brand accent ─────────────────────────────────────────────────────
    // Used for: logo "ETHER" glyph, RX active dot, bolt icon, focused input.
    accent: Color,

    // ── Section grouping ──────────────────────────────────────────────────
    section_border: Color, // subtle border around grouped controls
    section_bg: Color,     // background tint for grouped controls
    banner_bg: Color,      // dark banner background
    banner_text: Color,    // primary text on dark banner (ETHER/TAP logo)

    // ── Button state fills ────────────────────────────────────────────────
    enabled_bg: Color, // green fill for Enabled buttons
    error_bg: Color,   // red fill for Error/Disconnect buttons

    // ── Inset surfaces (recessed text inputs, sunken panels) ─────────────
    inset_border: Color, // border for recessed elements
    inset_bg: Color,     // background for recessed elements

    // ── Standalone DAW-shell chrome (test harness only, never shipped) ───
    // dark Asiimov palette — black base, gunmetal panels, orange accents,
    // near-white text. Compiled only with the standalone feature: the shipped
    // VST3 never renders DAW chrome, so the fields don't exist there.
    #[cfg(feature = "standalone")]
    daw_chrome_bg: Color, // transport row / DAW I/O footer background
    #[cfg(feature = "standalone")]
    daw_chrome_panel: Color, // subsection panel backgrounds
    #[cfg(feature = "standalone")]
    daw_chrome_border: Color, // panel border + accent (Asiimov orange)
    #[cfg(feature = "standalone")]
    daw_chrome_text: Color, // primary text on the chrome surface
    #[cfg(feature = "standalone")]
    daw_chrome_text_dim: Color, // secondary/label text on the chrome surface
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    }
}

impl Palette {
    /// Professional audio engineering palette — warm charcoal surfaces with
    /// amber accent and clean status LEDs, inspired by analog mixing consoles.
    const fn dark() -> Self {
        Self {
            // ── Window ──────────────────────────────────────────────────────
            bg: rgb(10, 10, 10), // near-black neutral

            // ── Surfaces ────────────────────────────────────────────────────
            surface: rgb(22, 22, 22), // button fill — one step above cards
            surface_border: rgb(40, 40, 40), // hairline: idle buttons, inputs, picklists
            muted: rgb(75, 75, 75),   // placeholder / disabled text

            // ── Selected / active ────────────────────────────────────────────
            selected_bg: rgb(55, 88, 145), // muted engineering blue, flattened
            selected_border: rgb(55, 88, 145),
            selected_text: rgb(210, 225, 250), // bright on blue

            // ── Force action ───────────────────────────────────────────────────
            danger_bg: rgb(125, 50, 25), // burnt-amber fill, flattened
            danger_border: rgb(125, 50, 25),

            // ── Body text ────────────────────────────────────────────────────
            text: rgb(230, 228, 224),     // warm off-white
            text_dim: rgb(120, 120, 120), // dimmer but readable

            // ── Status ──────────────────────────────────────────────────────
            ok: rgb(65, 185, 75),
            err: rgb(210, 55, 55),
            warn: rgb(220, 170, 50),

            // ── Brand accent ────────────────────────────────────────────────
            accent: rgb(210, 160, 55),

            // ── Section grouping ────────────────────────────────────────────
            section_border: rgb(34, 34, 34),
            section_bg: rgb(16, 16, 16),
            banner_bg: rgb(22, 22, 22), // flat dark banner, one step up from bg
            banner_text: rgb(230, 228, 224), // primary text on dark banner

            // ── Button fills ───────────────────────────────────────────────
            enabled_bg: rgb(25, 60, 35), // dark green, flattened
            error_bg: rgb(65, 22, 22),   // dark red, flattened

            // ── Inset surfaces ──────────────────────────────────────────────
            inset_border: rgb(34, 34, 34),
            inset_bg: rgb(7, 7, 7),

            // ── Standalone DAW-shell chrome ─────────────────────────────────
            #[cfg(feature = "standalone")]
            daw_chrome_bg: rgb(0, 0, 0), // Asiimov black base
            #[cfg(feature = "standalone")]
            daw_chrome_panel: rgb(18, 18, 22), // Asiimov near-black panel
            #[cfg(feature = "standalone")]
            daw_chrome_border: rgb(251, 116, 45), // Asiimov signature orange (#fb742d)
            #[cfg(feature = "standalone")]
            daw_chrome_text: rgb(246, 246, 246), // Asiimov near-white (#f6f6f6)
            #[cfg(feature = "standalone")]
            daw_chrome_text_dim: rgb(165, 163, 170), // dimmed chrome text (readable on black)
        }
    }
}

static PALETTE: Palette = Palette::dark();

// ─── Pulse window ────────────────────────────────────────────────────────────

const PULSE_MS: u64 = 100;

/// Interval for the `on_frame_stream` redraw tick. Kept well below `PULSE_MS`
/// so at least 2-3 ticks land inside every LED-pulse visibility window —
/// 1:1 aliasing at `PULSE_MS` could render a TX/RX flash for 0 frames.
const TICK_MS: u64 = 30;

// ─── Layout constants ─────────────────────────────────────────────────────────

// Inputs, picklists, modal/section cards, and the outer plugin frame.
const BORDER_RADIUS: f32 = 5.0;
// Buttons — larger, TE rounded-key feel.
const BORDER_RADIUS_BTN: f32 = 8.0;
const SPACING_BTN_BASELINE: f32 = 10.0;
const SPACING_FX_ROW_GAP: f32 = 12.0;
const SCAN_MODAL_W: f32 = 290.0;
const MIDI_MODAL_W: f32 = 240.0;
/// Max chars (ellipsis included) for a device name in the Targets section —
/// that row also carries an icon and a fixed-width trailing button cluster
/// (reorder/disconnect/remove), which is the tighter budget of the modal's
/// two name-bearing row shapes.
const TARGET_ROW_NAME_MAX_CHARS: usize = 20;
/// Max chars (ellipsis included) for a device name in the Recently
/// Used/New sections — those rows are a plain "+ name" button with no
/// trailing cluster, so they can afford a longer budget than
/// `TARGET_ROW_NAME_MAX_CHARS`.
const AVAILABLE_ROW_NAME_MAX_CHARS: usize = 28;
/// Vertical gap between titled sections in the main column.
const SECTION_GAP: f32 = 3.0;
/// Inner padding of every section frame: [top, right, bottom, left].
const SECTION_PAD: Padding = Padding {
    top: 2.0,
    right: 6.0,
    bottom: 4.0,
    left: 6.0,
};
/// Title size of every section header (MIXER / EFFECTS / MIDI / SYNC).
const SECTION_TITLE_SIZE: f32 = 8.0;
/// Uniform inset between `PluginFrame`'s hairline border and its content,
/// applied on all 4 sides in both render paths.
const PLUGIN_FRAME_PAD: f32 = 3.0;

// ─── Space helpers ────────────────────────────────────────────────────────────
// iced 0.14's `Space` dropped its `with_width`/`with_height`/two-arg `new`
// constructors in favour of `Space::new().width(...)`; these two mirror the
// old call shape at every horizontal/vertical gap call site.

fn hgap(px: f32) -> Space {
    Space::new().width(px)
}
fn vgap(px: f32) -> Space {
    Space::new().height(px)
}

/// Resolve the device name the single-device MIDI picker should display:
/// the worker's live auto-pick (`autopick`) if set, mirroring
/// `connected_device`'s worker→GUI write-through pattern — otherwise the
/// first entry of the persisted `midi_out_targets` JSON list.
fn current_out_device_display(
    autopick: &Mutex<Option<String>>,
    targets_json: &str,
) -> Option<String> {
    autopick.lock().clone().or_else(|| {
        let targets: Vec<crate::midi_watcher::MidiTargetDescriptor> =
            serde_json::from_str(targets_json).unwrap_or_default();
        targets.into_iter().next().map(|t| t.name)
    })
}

// ─── MIDI target-list skeleton helpers (Checkpoint 4a) ────────────────────
// Pure, unit-testable classification logic backing the read-only target-list
// modal in `view()` — kept out of the widget tree so it can be tested without
// standing up an iced runtime.

/// Per-row state for the Targets section (design doc's state taxonomy,
/// entries a/b/c — d/e apply to the separate "available to add" section).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetRowState {
    /// (a) In target list, live status says connected.
    Connected,
    /// (b) In target list, live status says a connection attempt is in flight.
    Connecting,
    /// (c) In target list, no evidence it's connected — either genuinely
    /// absent from the live port scan, or (documented simplification, see
    /// this checkpoint's judgment-call notes) simply a row this checkpoint
    /// has no live per-target status for yet.
    Absent,
    /// User clicked "disconnect" on this target this session. Distinct from
    /// `Absent` so the row can offer a "reconnect" action instead of just
    /// sitting there looking identical to a genuinely unplugged device.
    Suppressed,
}

/// Classifies one Targets-section row from the worker's real per-target
/// status (Checkpoint 6), replacing the old `is_primary_display`-only
/// approximation. Looks up `descriptor` in `status` via
/// [`crate::midi_watcher::matches`] (descriptor-match, not index) — see
/// `EtherTap::midi_target_status`'s field doc in `src/lib.rs` for why index
/// alignment was rejected. No match (row not yet reported by the worker,
/// e.g. an add not yet processed) falls back to `Absent`, the same state a
/// genuinely-absent target reports — indistinguishable to the user, and
/// correct either way ("not yet known to be connected").
fn classify_target_row_state(
    descriptor: &crate::midi_watcher::MidiTargetDescriptor,
    status: &[crate::midi_clock::TargetStatus],
) -> TargetRowState {
    status
        .iter()
        .find(|s| crate::midi_watcher::matches(&s.descriptor, descriptor))
        .map(|s| match s.state {
            crate::midi_clock::TargetLiveState::Connected => TargetRowState::Connected,
            crate::midi_clock::TargetLiveState::Connecting => TargetRowState::Connecting,
            crate::midi_clock::TargetLiveState::Absent => TargetRowState::Absent,
            crate::midi_clock::TargetLiveState::Suppressed => TargetRowState::Suppressed,
        })
        .unwrap_or(TargetRowState::Absent)
}

/// The passthrough-primary target's name: the first entry in list order that
/// is not a registered `midi_loopback` port (mirrors
/// `midi_clock::passthrough_primary_idx`'s rule, re-derived here from the
/// editor's read-only view of the persisted target list since the worker
/// doesn't expose the index itself). `None` if the list is empty or every
/// entry is a loopback port.
fn passthrough_primary_name<'a>(
    targets: &'a [crate::midi_watcher::MidiTargetDescriptor],
    loopback_names: &[String],
) -> Option<&'a str> {
    targets
        .iter()
        .find(|t| !loopback_names.contains(&t.name))
        .map(|t| t.name.as_str())
}

/// Truncates a device name to `max_chars` (counting the ellipsis itself),
/// appending `…`. The MIDI targets modal is a fixed-width panel
/// (`MIDI_MODAL_W`) with a fixed-width trailing button cluster on every row —
/// without this, a long device name's intrinsic text width blows past the
/// panel edge and pushes the reorder/disconnect/remove buttons out of the
/// visible/clickable area entirely (reported: buttons "overlap/underlap" and
/// disappear off the right edge for long names). iced_widget 0.14's `text`
/// widget has no CSS-style truncation, so this is done on the string before
/// it ever reaches the widget tree. `max_chars` must be ≥ 1; a name at or
/// under the budget passes through unchanged. Operates on `char` count, not
/// bytes, so it never splits a multi-byte UTF-8 sequence.
fn truncate_device_name(name: &str, max_chars: usize) -> String {
    let char_count = name.chars().count();
    if char_count <= max_chars {
        return name.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let head: String = name.chars().take(keep).collect();
    format!("{head}\u{2026}")
}

/// Splits live-scanned devices not already in the target list into
/// "recently used" (present in `history`) and "new" (not present in
/// `history`) — design doc's states (d)/(e). `history` is a slice of
/// previously-seen device names, sourced from the persisted device-history
/// field (Checkpoint 8) at this function's call site.
///
/// Both buckets return full descriptors (not just names) — the add action
/// needs to carry `stable_id` through into `AddMidiTarget`, not re-wrap a
/// bare name. Previously `recently_used` was name-only and rendered as inert
/// text, so a device already in history could never be manually re-added
/// (follow-up F-3, now closed).
fn classify_available_devices<'a>(
    live: &'a [crate::midi_watcher::MidiTargetDescriptor],
    targeted: &[String],
    history: &[String],
) -> (
    Vec<&'a crate::midi_watcher::MidiTargetDescriptor>,
    Vec<&'a crate::midi_watcher::MidiTargetDescriptor>,
) {
    let mut recently_used = Vec::new();
    let mut new_devices = Vec::new();
    for d in live {
        if targeted.iter().any(|t| t == &d.name) {
            continue;
        }
        if history.iter().any(|h| h == &d.name) {
            recently_used.push(d);
        } else {
            new_devices.push(d);
        }
    }
    (recently_used, new_devices)
}

// ─── MIDI target-list mutation helpers (Checkpoint 4b) ─────────────────────
// Pure, unit-testable list-mutation logic backing the add/remove/reorder
// actions wired into `update()` below — kept out of the widget tree so it can
// be tested without standing up an iced runtime, same rationale as the
// Checkpoint 4a classification helpers above.

/// Appends a newly-scanned device (design doc's state (e)) to the end of the
/// target list — "position-append" order, matching the old single-device
/// picker's add behavior. Takes the full live descriptor (Checkpoint 7) so a
/// macOS hardware port's `stable_id` is carried straight into the target
/// list, instead of being re-wrapped into a `stable_id: None` entry built
/// from just its name.
fn add_target(
    mut targets: Vec<crate::midi_watcher::MidiTargetDescriptor>,
    descriptor: crate::midi_watcher::MidiTargetDescriptor,
) -> Vec<crate::midi_watcher::MidiTargetDescriptor> {
    targets.push(descriptor);
    targets
}

/// Removes the target at `index`, if present. Out-of-range indices are a
/// no-op rather than a panic — the index is derived from a render-time
/// snapshot, so a race against a concurrent list mutation (e.g. two rapid
/// clicks) must degrade gracefully, not crash the editor.
fn remove_target(
    mut targets: Vec<crate::midi_watcher::MidiTargetDescriptor>,
    index: usize,
) -> Vec<crate::midi_watcher::MidiTargetDescriptor> {
    if index < targets.len() {
        targets.remove(index);
    }
    targets
}

/// Swaps the entry at `index` with its predecessor ("move up" — toward
/// position 0, i.e. toward passthrough-primary). No-op at the start of the
/// list or for an out-of-range index.
fn move_target_up(
    mut targets: Vec<crate::midi_watcher::MidiTargetDescriptor>,
    index: usize,
) -> Vec<crate::midi_watcher::MidiTargetDescriptor> {
    if index > 0 && index < targets.len() {
        targets.swap(index - 1, index);
    }
    targets
}

/// Swaps the entry at `index` with its successor ("move down"). No-op at the
/// end of the list or for an out-of-range index.
fn move_target_down(
    mut targets: Vec<crate::midi_watcher::MidiTargetDescriptor>,
    index: usize,
) -> Vec<crate::midi_watcher::MidiTargetDescriptor> {
    if index + 1 < targets.len() {
        targets.swap(index, index + 1);
    }
    targets
}

/// Deserializes the persisted `midi_out_targets` JSON, fail-open to an empty
/// list on malformed input — same posture as `current_out_device_display`
/// and `parse_midi_out_targets` (`src/lib.rs`).
fn current_targets(targets_json: &str) -> Vec<crate::midi_watcher::MidiTargetDescriptor> {
    serde_json::from_str(targets_json).unwrap_or_default()
}

/// Dual write-through for every add/remove/reorder action (spec: "write-
/// through to Checkpoint 2's persisted field on every add/remove/reorder"):
/// serializes `targets` into the persisted `midi_out_targets` field AND
/// pushes the full replaced list to the worker via `device_change_tx` —
/// mirrors the old `SelectMidiDevice` handler's write-through
/// (`parse_midi_out_targets()`'s "persisted field is source of truth"
/// pattern, `src/lib.rs`). Session-only disconnect (`DisconnectMidiTarget`)
/// deliberately does NOT call this — see its `update()` arm.
fn write_through_targets(
    data: &EditorData,
    targets: Vec<crate::midi_watcher::MidiTargetDescriptor>,
) {
    let json = serde_json::to_string(&targets).unwrap_or_else(|_| "[]".to_string());
    *data.params.midi_out_targets.lock() = json;
    if data.device_change_tx.try_send(targets).is_err() {
        nice_warn!("[EtherTap] editor: target-list update dropped (worker channel full)");
    }
}

// ─── Bounded-width MIDI clock stat formatters ────────────────────────────────
// Real hardware jitter tops out around 10ms; the dummy/mock backend used in
// tests can emit pathological 6-digit µs jitter. Formatting raw µs/ms values
// with a fixed-width spec (`{:5}`) only pads the *minimum* width — it doesn't
// cap the maximum, so a 6-digit value still overflows the row and wraps/clips
// past the 360px plugin frame. These formatters instead cap the *maximum*
// rendered width by changing units or falling back to a literal once a value
// would otherwise grow unbounded.

/// Bounded-width jitter-value formatter (input in µs).
///
/// Width budget (never exceeded):
/// - `us < 10_000`   → `"{:4}µs"`  → 4 digits + "µs"      = 6 chars max
/// - `us < 99_500`   → `"{:4.1}ms"` → up to "99.4ms"      = 6 chars max
/// - `us >= 99_500`  → literal `">99ms"`                  = 5 chars
///
/// The 99_500 cutoff (rather than 100_000) avoids the case where `{:4.1}`
/// rounding pushes "99.95ms"-ish inputs to "100.0ms" (5-char number, blowing
/// the 4-char budget).
fn format_jitter_us(us: u32) -> String {
    if us < 10_000 {
        format!("{us:4}\u{b5}s")
    } else if us < 99_500 {
        format!("{:4.1}ms", us as f32 / 1_000.0)
    } else {
        ">99ms".to_string()
    }
}

/// Bounded-width average-interval formatter (input already in ms).
///
/// Width budget: `"{:5.1}"` is 5 chars for any value below 1000.0; MIDI
/// clock intervals realistically never approach 1s (that would mean the
/// clock stalled outright), but the pathological dummy backend can still
/// produce huge intervals, so values ≥1000ms fall back to the 5-char
/// literal `" >999"` to keep the same bound.
fn format_avg_ms(ms: f32) -> String {
    if ms < 1000.0 {
        format!("{ms:5.1}")
    } else {
        " >999".to_string()
    }
}

// ─── Button stylesheet ───────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum BtnKind {
    Idle,
    Active,
    Force,
    Disabled,
    Enabled,
    Error,
}

/// Builds a `.style()` closure for `BtnKind` — replaces the old
/// `EtherBtn(BtnKind)` `button::StyleSheet` impl. Hover/press states lighten
/// the active fill; the `Disabled` iced-native status (no `on_press` set)
/// falls back to the base fill since `BtnKind::Disabled` already carries its
/// own dimmed colours.
fn ether_btn_style(kind: BtnKind) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme, status| {
        let base = match kind {
            // Idle — flat fill, hairline border.
            BtnKind::Idle => button::Style {
                background: Some(Background::Color(PALETTE.surface)),
                border: Border {
                    color: PALETTE.surface_border,
                    width: 1.0,
                    radius: BORDER_RADIUS_BTN.into(),
                },
                text_color: PALETTE.muted,
                ..Default::default()
            },
            // Active / selected — blue fill, no border (flat highlight).
            BtnKind::Active => button::Style {
                background: Some(Background::Color(PALETTE.selected_bg)),
                border: Border {
                    color: PALETTE.selected_border,
                    width: 0.0,
                    radius: BORDER_RADIUS_BTN.into(),
                },
                text_color: PALETTE.selected_text,
                ..Default::default()
            },
            // Force / momentary action — amber fill, no border.
            BtnKind::Force => button::Style {
                background: Some(Background::Color(PALETTE.danger_bg)),
                border: Border {
                    color: PALETTE.danger_border,
                    width: 0.0,
                    radius: BORDER_RADIUS_BTN.into(),
                },
                text_color: PALETTE.accent,
                ..Default::default()
            },
            // Disabled / recessed — flat dark fill, hairline border.
            BtnKind::Disabled => button::Style {
                background: Some(Background::Color(PALETTE.inset_bg)),
                border: Border {
                    color: PALETTE.surface_border,
                    width: 1.0,
                    radius: BORDER_RADIUS_BTN.into(),
                },
                text_color: PALETTE.surface_border,
                ..Default::default()
            },
            // Enabled / connected — green fill, no border.
            BtnKind::Enabled => button::Style {
                background: Some(Background::Color(PALETTE.enabled_bg)),
                border: Border {
                    color: PALETTE.ok,
                    width: 0.0,
                    radius: BORDER_RADIUS_BTN.into(),
                },
                text_color: PALETTE.ok,
                ..Default::default()
            },
            // Error / disconnected — red fill, no border.
            BtnKind::Error => button::Style {
                background: Some(Background::Color(PALETTE.error_bg)),
                border: Border {
                    color: PALETTE.err,
                    width: 0.0,
                    radius: BORDER_RADIUS_BTN.into(),
                },
                text_color: PALETTE.err,
                ..Default::default()
            },
        };
        match status {
            button::Status::Hovered => lighten(base, 0.04),
            button::Status::Pressed => lighten(base, -0.03),
            button::Status::Active | button::Status::Disabled => base,
        }
    }
}

/// Ghost button — no background or border, text only.  Used for close (×).
fn ghost_btn_style(_theme: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        background: None,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 0.0.into(),
        },
        text_color: PALETTE.text_dim,
        ..Default::default()
    };
    match status {
        button::Status::Hovered | button::Status::Pressed => button::Style {
            text_color: PALETTE.text,
            ..base
        },
        button::Status::Active | button::Status::Disabled => base,
    }
}

/// Icon-only action button (reorder / disconnect / reconnect / remove / add,
/// used throughout the MIDI targets modal). Unlike `ghost_btn_style` (no
/// background or border at any state — reserved for the header's dismiss ×),
/// this carries a visible hairline frame at rest and a filled hover/press
/// state, so a small glyph still reads as a clickable control rather than
/// static text.
fn modal_icon_btn_style(_theme: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        background: Some(Background::Color(PALETTE.surface)),
        border: Border {
            color: PALETTE.surface_border,
            width: 1.0,
            radius: BORDER_RADIUS_BTN.into(),
        },
        text_color: PALETTE.text_dim,
        ..Default::default()
    };
    match status {
        button::Status::Hovered => button::Style {
            text_color: PALETTE.text,
            ..lighten(base, 0.06)
        },
        button::Status::Pressed => lighten(base, -0.03),
        button::Status::Active | button::Status::Disabled => base,
    }
}

// ─── Text-input stylesheet ────────────────────────────────────────────────────

/// Builds a `.style()` closure for text inputs — replaces the old
/// `EtherInput`/`EtherInputLocked` `text_input::StyleSheet` impls. `locked`
/// mirrors the old `EtherInputLocked::Locked` variant: border/placeholder/
/// value/selection stay flat regardless of focus/hover (used for the IP/port
/// fields while connected).
fn ether_input_style(locked: bool) -> impl Fn(&Theme, text_input::Status) -> text_input::Style {
    move |_theme, status| {
        let border_color = if locked {
            PALETTE.inset_border
        } else {
            match status {
                text_input::Status::Focused { .. } => PALETTE.accent,
                text_input::Status::Hovered => PALETTE.muted,
                _ => PALETTE.inset_border,
            }
        };
        text_input::Style {
            background: Background::Color(PALETTE.inset_bg),
            border: Border {
                color: border_color,
                width: 1.0,
                radius: BORDER_RADIUS.into(),
            },
            icon: PALETTE.text_dim,
            placeholder: if locked {
                PALETTE.surface_border
            } else {
                PALETTE.text_dim
            },
            value: if locked {
                PALETTE.text_dim
            } else {
                PALETTE.text
            },
            selection: if locked {
                PALETTE.bg
            } else {
                PALETTE.selected_bg
            },
        }
    }
}

// ─── PickList stylesheet ──────────────────────────────────────────────────────

fn ppq_pick_style(_theme: &Theme, status: pick_list::Status) -> pick_list::Style {
    let border_color = match status {
        pick_list::Status::Hovered | pick_list::Status::Opened { .. } => PALETTE.accent,
        pick_list::Status::Active => PALETTE.inset_border,
    };
    pick_list::Style {
        text_color: PALETTE.text,
        placeholder_color: PALETTE.muted,
        handle_color: PALETTE.text,
        background: Background::Color(PALETTE.inset_bg),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: BORDER_RADIUS.into(),
        },
    }
}

fn ppq_menu_style(_theme: &Theme) -> menu::Style {
    menu::Style {
        background: Background::Color(PALETTE.inset_bg),
        border: Border {
            color: PALETTE.inset_border,
            width: 1.0,
            radius: BORDER_RADIUS.into(),
        },
        text_color: PALETTE.text,
        selected_text_color: PALETTE.selected_text,
        selected_background: Background::Color(PALETTE.selected_bg),
        shadow: Shadow::default(),
    }
}

// ─── Container stylesheets ────────────────────────────────────────────────────

/// Card surface used for the scan popup.
fn modal_card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.section_bg)),
        border: Border {
            color: PALETTE.section_border,
            width: 1.0,
            radius: BORDER_RADIUS.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Tooltip background card.
fn tooltip_card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.section_bg)),
        border: Border {
            color: PALETTE.inset_border,
            width: 1.0,
            radius: BORDER_RADIUS.into(),
        },
        text_color: Some(PALETTE.text_dim),
        ..Default::default()
    }
}

/// Section card — wraps a group of related controls in a subtle border and
/// slightly darker background to visually cluster them (mixer-style panel).
fn mod_section_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.section_bg)),
        border: Border {
            color: PALETTE.section_border,
            width: 1.0,
            radius: BORDER_RADIUS.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Single coherent outer frame around the whole plugin surface (banner +
/// MIXER/EFFECTS/MIDI/SYNC sections).  Used in both modes: VST3 fills the
/// window with it; standalone pins it at the true 360×280 VST3 dimensions.
fn plugin_frame_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.bg)),
        border: Border {
            color: PALETTE.section_border,
            width: 1.0,
            radius: BORDER_RADIUS.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Standalone DAW-shell chrome — transport row + "DAW I/O" footer panel.
/// Deliberately cool-toned against `mod_section_style`/`banner_bg_style`'s
/// warm neutrals so the framed 360×280 box reads at a glance as "real plugin
/// content" vs. "test-harness scaffolding we built around it".
#[cfg(feature = "standalone")]
fn daw_chrome_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.daw_chrome_bg)),
        border: Border {
            color: PALETTE.daw_chrome_border,
            width: 2.0,
            radius: 0.0.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Gunmetal subsection panel — used for transport row and footer interior
/// sections to visually separate them from the black chrome base.
#[cfg(feature = "standalone")]
fn daw_panel_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.daw_chrome_panel)),
        border: Border {
            color: PALETTE.daw_chrome_border,
            width: 1.0,
            radius: 0.0.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Thin divider line for the standalone dimension-ruler overlay — a colored
/// 1-unit-thick bar (horizontal: width Fill / height 1; vertical: the reverse).
#[cfg(feature = "standalone")]
fn dim_line_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.daw_chrome_border)),
        border: Border {
            color: PALETTE.daw_chrome_border,
            width: 0.0,
            radius: 0.0.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Full-window dark backdrop behind the scan popup.
fn modal_backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.bg)),
        border: Border {
            color: PALETTE.bg,
            width: 0.0,
            radius: 0.0.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

/// Top banner with warm-tinted background for logo + status row.
/// Borderless by design — just a coloured band at the top.
fn banner_bg_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PALETTE.banner_bg)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 0.0.into(),
        },
        text_color: None,
        ..Default::default()
    }
}

// ─── Shared data bundle ───────────────────────────────────────────────────────

pub struct EditorData {
    pub params: Arc<EtherTapParams>,
    pub conn_status: Arc<AtomicBool>,
    pub tx_activity_ts: Arc<AtomicU64>,
    pub rx_activity_ts: Arc<AtomicU64>,
    pub midi_clock_activity_ts: Arc<AtomicU64>,
    pub hardware_float: Arc<AtomicU32>,
    pub host_bpm: Arc<AtomicU32>,
    /// Bitmask: bit n set ↔ slot (n+1) compatible. Written by network worker.
    pub compatible_slots: Arc<AtomicU8>,
    /// Bitmask: bit n set ↔ slot (n+1) occupied. Written by network worker.
    pub occupied_slots: Arc<AtomicU8>,
    /// Raw effect type ID per slot (index = slot-1). i32::MIN = not yet queried.
    pub slot_types: Arc<[AtomicI32; 8]>,
    pub scan_targets: Arc<Mutex<Vec<DeviceInfo>>>,
    /// Millisecond timestamp of the last completed scan (0 = never scanned).
    pub scan_completed_ts: Arc<AtomicU64>,
    /// Latest [`ScanHealth`] as a `u8`, written by the network worker. Tints
    /// the Scan control so a network that is silently swallowing probes looks
    /// different from a network with no mixer on it.
    pub scan_health: Arc<AtomicU8>,
    /// Name and model parsed from /info heartbeat responses.
    pub connected_device: Arc<Mutex<(String, String)>>,
    /// Incremented each time the editor opens a new scan and clears stale
    /// results.  Background scan threads discard their results if this changed.
    pub scan_generation: Arc<AtomicU64>,
    pub cmd_tx: crossbeam_channel::Sender<NetworkCommand>,
    /// Notifies the MIDI clock worker of a full target-list replace. Used by
    /// both `src/lib.rs`'s `adopt_restored_state()` (mid-session restore
    /// push) and the editor's add/remove/reorder target-list actions
    /// (Checkpoint 4b) — each sends the FULL updated list, mirroring
    /// `parse_midi_out_targets()`'s "persisted field is source of truth"
    /// pattern.
    pub device_change_tx: crossbeam_channel::Sender<Vec<crate::midi_watcher::MidiTargetDescriptor>>,
    /// Session-only manual-disconnect channel (Checkpoint 4b) — see
    /// `EtherTap::disconnect_tx`'s field doc in `src/lib.rs`.
    pub disconnect_tx: crossbeam_channel::Sender<crate::midi_watcher::MidiTargetDescriptor>,
    /// Session-only manual-reconnect channel — see `EtherTap::reconnect_tx`'s
    /// field doc in `src/lib.rs`.
    pub reconnect_tx: crossbeam_channel::Sender<crate::midi_watcher::MidiTargetDescriptor>,
    /// GUI-visible write-through target for the MIDI clock worker's
    /// auto-connect pick (mirrors `connected_device`'s worker→GUI pattern).
    /// Read as an override on top of the persisted `midi_out_targets` field
    /// so the single-device picker reflects an auto-pick immediately, before
    /// (if ever) the editor writes the pick back into `midi_out_targets`.
    pub midi_out_device_autopick: Arc<Mutex<Option<String>>>,
    /// Receives MIDI device hot-plug notifications from midi_watcher.
    pub midi_device_rx:
        Arc<crossbeam_channel::Receiver<Vec<crate::midi_watcher::MidiTargetDescriptor>>>,
    /// Millisecond timestamp of the last MIDI device-list broadcast (0 = never).
    pub midi_last_update_ts: Arc<AtomicU64>,
    /// True once the initial MIDI device-list broadcast has landed.
    pub midi_has_update: Arc<AtomicBool>,
    /// Most recently broadcast MIDI device list. Read synchronously at
    /// editor construction to seed `midi_out_ports` immediately — the
    /// watcher only rebroadcasts on the channel when the device list
    /// actually changes, so a freshly (re)opened editor waiting on the
    /// channel alone could sit empty indefinitely if nothing changed since
    /// the last broadcast.
    pub midi_last_devices: Arc<Mutex<Vec<crate::midi_watcher::MidiTargetDescriptor>>>,
    /// True when the worker has an active connection to the selected MIDI output.
    pub midi_bridge_connected: Arc<AtomicBool>,
    /// True while the worker is attempting to reconnect to the selected MIDI output.
    pub midi_bridge_connecting: Arc<AtomicBool>,
    /// Per-target connection status write-through (Checkpoint 6) — see
    /// `EtherTap::midi_target_status`'s field doc in `src/lib.rs` for the
    /// descriptor-match-vs-index-alignment reasoning.
    pub midi_target_status: Arc<parking_lot::Mutex<Vec<crate::midi_clock::TargetStatus>>>,
    /// Rolling timing statistics from the MIDI clock worker.
    pub midi_clock_stats: Arc<crate::midi_clock::AtomicClockStats>,
    /// Cumulative count of MIDI clock messages dropped on the audio thread.
    /// Written lock-free by process(); drained and logged here on each frame.
    pub midi_clock_drop_count: Arc<AtomicU32>,
    /// BPM set by the standalone transport panel (f32 bits).
    pub standalone_bpm: Arc<AtomicU32>,
    /// Play/stop state for standalone mode.
    pub standalone_playing: Arc<AtomicBool>,
    /// Cumulative beat position in standalone mode (f64 bits), written by process().
    /// Only read by the #[cfg(feature = "standalone")] DAW-shell view.
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    pub standalone_pos_beats: Arc<AtomicU64>,
    /// One-shot Stop trigger: editor sets, process() swap(false)-consumes.
    pub standalone_stop_trigger: Arc<AtomicBool>,
}

// ─── Editor entry point ───────────────────────────────────────────────────────

/// Periodic tick stream driving `Message::OnFrame` — the adapter equivalent of
/// old nih-plug-iced's `WindowSubs::on_frame`.
///
/// nice-plug-iced's `PollSubNotifier` only re-broadcasts `poll_events()` when
/// something explicitly calls `.notify()` on it (checked once at start, then
/// one-shot) — there is no periodic redraw baked into the adapter by default.
/// Rather than wire a `notifier.notify()` call into `process()` (out of this
/// checkpoint's `src/editor.rs`/`src/params.rs` scope, and dependent on the
/// host actually calling `process()` while the editor sits idle), this
/// subscription is entirely self-contained: a genuine dedicated background
/// thread ticks every `TICK_MS` and feeds `Message::OnFrame` through a
/// `futures::channel::mpsc` channel, so nothing blocks the shared
/// `futures::executor::ThreadPool` workers iced runs subscriptions on.
///
/// nice-plug-iced's default executor feature is `thread-pool`
/// (`iced_futures::backend::native::thread_pool`), whose `time` module is
/// empty — `iced::time::every`-style timers only exist for the `tokio`/`smol`
/// executor backends. Switching the executor feature to pull in `tokio` (or
/// `smol`) just for this one periodic tick would add a full async-runtime
/// dependency to a VST3 plugin GUI; the hand-rolled thread + channel below
/// gets the same non-blocking guarantee without that cost. `Subscription::run`
/// requires a plain `fn` pointer (not a capturing closure) — the thread +
/// channel are created fresh each time this builder runs, once per editor
/// open.
fn on_frame_stream() -> impl futures::Stream<Item = Message> {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(TICK_MS));
            if tx.unbounded_send(Message::OnFrame).is_err() {
                break;
            }
        }
    });
    rx
}

pub fn create(data: Arc<EditorData>) -> Option<Box<dyn Editor>> {
    let notifier = PollSubNotifier::new();
    create_iced_editor(
        data.params.editor_state.clone(),
        data,
        notifier,
        EditorSettings {
            window_title: "EtherTap".to_string(),
            ..Default::default()
        },
        |editor_state, nice_ctx| {
            application(
                editor_state,
                nice_ctx,
                EtherTapEditor::new,
                EtherTapEditor::update,
                EtherTapEditor::view,
            )
            .theme(EtherTapEditor::theme)
            .subscription(EtherTapEditor::subscription)
            .font(SOLAR_BOLD_BYTES)
            .font(MONO_FONT_BYTES)
            .font(LOGO_FONT_BYTES)
            .run()
        },
    )
}

/// Build [`EditorData`] from a live plugin instance and open the editor.
///
/// Kept in `editor.rs` (excluded from coverage) so that the GUI-construction
/// code does not inflate missed-line counts in `lib.rs`.
pub(crate) fn create_editor(plugin: &crate::EtherTap) -> Option<Box<dyn Editor>> {
    let data = Arc::new(EditorData {
        params: plugin.params.clone(),
        conn_status: plugin.conn_status.clone(),
        tx_activity_ts: plugin.tx_activity_ts.clone(),
        rx_activity_ts: plugin.rx_activity_ts.clone(),
        midi_clock_activity_ts: plugin.midi_clock_activity_ts.clone(),
        hardware_float: plugin.hardware_float.clone(),
        host_bpm: plugin.host_bpm.clone(),
        midi_device_rx: plugin.midi_device_rx.clone(),
        midi_last_update_ts: plugin.midi_last_update_ts.clone(),
        midi_has_update: plugin.midi_has_update.clone(),
        midi_last_devices: plugin.midi_last_devices.clone(),
        compatible_slots: plugin.compatible_slots.clone(),
        occupied_slots: plugin.occupied_slots.clone(),
        slot_types: plugin.slot_types.clone(),
        scan_targets: plugin.scan_targets.clone(),
        scan_completed_ts: plugin.scan_completed_ts.clone(),
        scan_health: plugin.scan_health.clone(),
        connected_device: plugin.connected_device.clone(),
        scan_generation: plugin.scan_generation.clone(),
        cmd_tx: plugin.cmd_tx.clone(),
        device_change_tx: plugin.device_change_tx.clone(),
        disconnect_tx: plugin.disconnect_tx.clone(),
        reconnect_tx: plugin.reconnect_tx.clone(),
        midi_out_device_autopick: plugin.midi_out_device_autopick.clone(),
        midi_bridge_connected: plugin.midi_bridge_connected.clone(),
        midi_bridge_connecting: plugin.midi_bridge_connecting.clone(),
        midi_target_status: plugin.midi_target_status.clone(),
        midi_clock_stats: plugin.midi_clock_stats.clone(),
        midi_clock_drop_count: plugin.midi_clock_drop_count.clone(),
        standalone_bpm: plugin.standalone_bpm.clone(),
        standalone_playing: plugin.standalone_playing.clone(),
        standalone_pos_beats: plugin.standalone_pos_beats.clone(),
        standalone_stop_trigger: plugin.standalone_stop_trigger.clone(),
    });
    create(data)
}

// ─── Editor struct ────────────────────────────────────────────────────────────
//
// iced 0.14 widgets are stateless (no `button::State`/`text_input::State`
// fields to thread through `view()`); this struct only holds data that
// genuinely persists between messages.

struct EtherTapEditor {
    editor_state: EditorState<Arc<EditorData>>,
    nice_ctx: NiceGuiContext,
    /// Available MIDI output ports from the most recent watcher broadcast —
    /// carries a real `stable_id` on macOS hardware entries (Checkpoint 7),
    /// so an "Available to add" selection preserves it into the target list
    /// instead of re-wrapping a bare name.
    midi_out_ports: Vec<crate::midi_watcher::MidiTargetDescriptor>,
    show_midi_targets: bool,
    show_scan_results: bool,
    /// ms-since-epoch when the last ScanTargets command was dispatched.
    last_scan_trigger_ms: u64,
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    tap_times: VecDeque<Instant>,
    /// Text-input buffer for the standalone BPM field — decoupled from the
    /// `standalone_bpm` atomic so a partially-typed/invalid value stays on
    /// screen instead of snapping back every frame.
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    bpm_input_value: String,
}

// ─── Messages ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum Message {
    IpEdited(String),
    PortEdited(String),
    SlotSelected(u8),
    SetRateSyncMode(SyncMode),
    SetPhaseSyncMode(SyncMode),
    ForceRateSync,
    ForcePhaseSync,
    QuerySlots,
    ToggleAutoSlots,
    ToggleAutoReconnect,
    /// Flip one bit in the fx_type_filter bitmask (bit = 0..6).
    ToggleFxType(u8),
    /// Toggle MIDI clock output on/off.
    ToggleMidiClock,
    /// Toggle the persisted `midi_auto_connect` param.
    ToggleMidiAutoConnect,
    /// Set MIDI clock pulses per quarter note.
    SetClockPpq(Ppq),
    /// Open/close the MIDI target-list modal dialog.
    ToggleMidiTargets,
    /// Add a newly-scanned device (full descriptor, carrying `stable_id` if
    /// the live scan had one — Checkpoint 7) to the persisted target list —
    /// appended at the end (position-append), same order convention the old
    /// single-device picker used.
    AddMidiTarget(crate::midi_watcher::MidiTargetDescriptor),
    /// Remove the target at this index from the persisted list.
    RemoveMidiTarget(usize),
    /// Session-only manual disconnect for the target at this index — does
    /// NOT touch the persisted list (design doc: "Manual disconnect vs.
    /// target-list membership").
    DisconnectMidiTarget(usize),
    ReconnectMidiTarget(usize),
    /// Move the target at this index one position toward index 0
    /// (passthrough-primary).
    MoveMidiTargetUp(usize),
    /// Move the target at this index one position away from index 0.
    MoveMidiTargetDown(usize),
    ScanTargets,
    /// Fired periodically via the `on_frame_stream` subscription; gated to 5 s.
    OnFrame,
    SelectTarget(String, u16),
    Connect,
    Disconnect,
    // Standalone transport controls (constructed only in --features standalone view code)
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    SetStandaloneBpm(String),
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    ToggleStandalonePlay,
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    StopStandalone,
    #[cfg_attr(not(feature = "standalone"), allow(dead_code))]
    TapTempo,
}

// ─── GUI impl ────────────────────────────────────────────────────────────────

impl EtherTapEditor {
    fn new(editor_state: EditorState<Arc<EditorData>>, nice_ctx: NiceGuiContext) -> Self {
        let init_bpm = f32::from_bits(editor_state.standalone_bpm.load(Ordering::Relaxed));
        // Seed from the watcher's last-known list rather than starting empty:
        // the watcher only rebroadcasts on its channel when the device list
        // actually changes, so a freshly (re)opened editor waiting on that
        // channel alone could sit empty forever if nothing has changed since
        // the last broadcast.
        let midi_out_ports = editor_state.midi_last_devices.lock().clone();
        Self {
            editor_state,
            nice_ctx,
            midi_out_ports,
            show_midi_targets: false,
            show_scan_results: false,
            last_scan_trigger_ms: 0,
            tap_times: VecDeque::new(),
            bpm_input_value: format!("{:.1}", init_bpm),
        }
    }

    fn theme(&self) -> Option<Theme> {
        Some(Theme::Dark)
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::run(on_frame_stream)
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        let data: &EditorData = &self.editor_state;
        match msg {
            Message::IpEdited(s) => {
                // Only update when disconnected — editing while connected is ignored.
                if !data.conn_status.load(Ordering::Acquire) {
                    *data.params.target_ip.lock() = s;
                }
            }
            Message::PortEdited(s) => {
                if !data.conn_status.load(Ordering::Acquire)
                    && let Ok(port) = s.parse::<u16>()
                {
                    *data.params.target_port.lock() = port;
                    // invalid input: rejected; params unchanged, TextInput reverts on next frame
                }
            }
            Message::SlotSelected(slot) => {
                let setter = self.nice_ctx.param_setter();
                setter.begin_set_parameter(&data.params.fx_slot);
                setter.set_parameter(&data.params.fx_slot, slot as i32);
                setter.end_set_parameter(&data.params.fx_slot);
            }
            Message::SetRateSyncMode(mode) => {
                let setter = self.nice_ctx.param_setter();
                setter.begin_set_parameter(&data.params.rate_sync_mode);
                setter.set_parameter(&data.params.rate_sync_mode, mode);
                setter.end_set_parameter(&data.params.rate_sync_mode);
            }
            Message::SetPhaseSyncMode(mode) => {
                let setter = self.nice_ctx.param_setter();
                setter.begin_set_parameter(&data.params.phase_sync_mode);
                setter.set_parameter(&data.params.phase_sync_mode, mode);
                setter.end_set_parameter(&data.params.phase_sync_mode);
            }
            Message::ForceRateSync => {
                pulse_param(&self.nice_ctx, &data.params.force_sync_rate);
            }
            Message::ForcePhaseSync => {
                pulse_param(&self.nice_ctx, &data.params.force_sync_phase);
            }
            Message::QuerySlots => {
                pulse_param(&self.nice_ctx, &data.params.audit_slots);
            }
            Message::ToggleAutoSlots => {
                let setter = self.nice_ctx.param_setter();
                let next = !data.params.all_slots.value();
                setter.begin_set_parameter(&data.params.all_slots);
                setter.set_parameter(&data.params.all_slots, next);
                setter.end_set_parameter(&data.params.all_slots);
            }
            Message::ToggleFxType(bit) => {
                let setter = self.nice_ctx.param_setter();
                toggle_fx_filter_param(&setter, &data.params, bit);
            }
            Message::ToggleMidiClock => {
                let setter = self.nice_ctx.param_setter();
                let next = !data.params.midi_clock_enabled.value();
                setter.begin_set_parameter(&data.params.midi_clock_enabled);
                setter.set_parameter(&data.params.midi_clock_enabled, next);
                setter.end_set_parameter(&data.params.midi_clock_enabled);
            }
            Message::ToggleMidiAutoConnect => {
                let setter = self.nice_ctx.param_setter();
                let next = !data.params.midi_auto_connect.value();
                setter.begin_set_parameter(&data.params.midi_auto_connect);
                setter.set_parameter(&data.params.midi_auto_connect, next);
                setter.end_set_parameter(&data.params.midi_auto_connect);
            }
            Message::ToggleAutoReconnect => {
                let setter = self.nice_ctx.param_setter();
                let next = !data.params.auto_reconnect.value();
                setter.begin_set_parameter(&data.params.auto_reconnect);
                setter.set_parameter(&data.params.auto_reconnect, next);
                setter.end_set_parameter(&data.params.auto_reconnect);
                // Mirror straight into the worker-facing atom rather than
                // waiting for the next process() call to do it. Toggling this
                // in a stopped DAW, or on a track the host has suspended, must
                // still reach the worker — that is the whole point of the
                // switch.
                data.params
                    .auto_reconnect_atom
                    .store(next, Ordering::Relaxed);
            }
            Message::SetClockPpq(ppq) => {
                let setter = self.nice_ctx.param_setter();
                setter.begin_set_parameter(&data.params.midi_clock_ppq);
                setter.set_parameter(&data.params.midi_clock_ppq, ppq);
                setter.end_set_parameter(&data.params.midi_clock_ppq);
            }
            Message::ToggleMidiTargets => {
                self.show_midi_targets = !self.show_midi_targets;
            }
            Message::AddMidiTarget(descriptor) => {
                let targets = current_targets(&data.params.midi_out_targets.lock());
                write_through_targets(data, add_target(targets, descriptor));
            }
            Message::RemoveMidiTarget(index) => {
                let targets = current_targets(&data.params.midi_out_targets.lock());
                write_through_targets(data, remove_target(targets, index));
            }
            Message::DisconnectMidiTarget(index) => {
                // Session-only — reads the current list to resolve the
                // descriptor at `index`, but deliberately does NOT write
                // through to the persisted field: disconnect must not
                // survive a reload (design doc: "Manual disconnect vs.
                // target-list membership").
                let targets = current_targets(&data.params.midi_out_targets.lock());
                if let Some(target) = targets.into_iter().nth(index)
                    && data.disconnect_tx.try_send(target).is_err()
                {
                    nice_warn!(
                        "[EtherTap] editor: DisconnectMidiTarget dropped (worker channel full)"
                    );
                }
            }
            Message::ReconnectMidiTarget(index) => {
                // Counterpart to DisconnectMidiTarget above — un-suppresses
                // the target in place, no remove+re-add required. Same
                // session-only channel shape, deliberately not
                // `device_change_tx` for the same reason disconnect isn't.
                let targets = current_targets(&data.params.midi_out_targets.lock());
                if let Some(target) = targets.into_iter().nth(index)
                    && data.reconnect_tx.try_send(target).is_err()
                {
                    nice_warn!(
                        "[EtherTap] editor: ReconnectMidiTarget dropped (worker channel full)"
                    );
                }
            }
            Message::MoveMidiTargetUp(index) => {
                let targets = current_targets(&data.params.midi_out_targets.lock());
                write_through_targets(data, move_target_up(targets, index));
            }
            Message::MoveMidiTargetDown(index) => {
                let targets = current_targets(&data.params.midi_out_targets.lock());
                write_through_targets(data, move_target_down(targets, index));
            }
            Message::ScanTargets => {
                self.show_scan_results = !self.show_scan_results;
                if self.show_scan_results {
                    // Increment the generation BEFORE clearing so any background
                    // scan thread that finishes after the clear will see the
                    // changed generation and discard its (now-stale) results.
                    data.scan_generation.fetch_add(1, Ordering::Release);
                    // Clear stale entries from a previous session so the panel
                    // starts fresh; the first scan result arrives within ~600 ms.
                    data.scan_targets.lock().clear();
                    if data.cmd_tx.try_send(NetworkCommand::ScanTargets).is_err() {
                        nice_warn!("[EtherTap] editor: ScanTargets dropped (worker channel full)");
                    }
                    self.last_scan_trigger_ms = now_ms();
                }
            }
            Message::OnFrame => {
                // Rate-limit: only dispatch a rescan every 5 s while the panel is open.
                if self.show_scan_results {
                    let elapsed = now_ms().saturating_sub(self.last_scan_trigger_ms);
                    if elapsed >= 5_000 {
                        // Don't clear — merge so known devices stay visible.
                        let _ = data.cmd_tx.try_send(NetworkCommand::ScanTargets);
                        self.last_scan_trigger_ms = now_ms();
                    }
                }
                // Drain MIDI device notifications from the watcher channel.
                // On macOS these arrive via CoreMIDI callback (no polling);
                // on other platforms the watcher polls internally at 2 s.
                while let Ok(ports) = data.midi_device_rx.try_recv() {
                    self.midi_out_ports = ports;
                }
                // Drain MIDI clock drop counter written by the audio thread.
                let drops = data.midi_clock_drop_count.swap(0, Ordering::Relaxed);
                if drops > 0 {
                    nice_warn!(
                        "[EtherTap] {drops} MIDI clock message(s) dropped (worker stalled?)"
                    );
                }
            }
            Message::SelectTarget(ip, port) => {
                *data.params.target_ip.lock() = ip.clone();
                *data.params.target_port.lock() = port;
                let _ = data
                    .cmd_tx
                    .try_send(NetworkCommand::UpdateTarget { ip, port });
                self.show_scan_results = false;
            }
            Message::Connect => {
                // Pulse the connect_to_last trigger param: process() detects the
                // rising edge, sends ConnectToLast (worker reads the persisted
                // ip/port mutexes itself) + AuditSlots, and sets all_slots true —
                // so a host recording automation sees the gesture too.
                pulse_param(&self.nice_ctx, &data.params.connect_to_last);
            }
            Message::Disconnect => {
                pulse_param(&self.nice_ctx, &data.params.disconnect);
                // Keep connected_device so the header shows the last known name.
            }
            Message::SetStandaloneBpm(s) => {
                if let Ok(v) = s.parse::<f32>() {
                    let clamped = v.clamp(20.0, 300.0);
                    data.standalone_bpm
                        .store(clamped.to_bits(), Ordering::Relaxed);
                    self.bpm_input_value = format!("{:.1}", clamped);
                } else {
                    self.bpm_input_value = s;
                }
            }
            Message::ToggleStandalonePlay => {
                let was = data.standalone_playing.load(Ordering::Relaxed);
                data.standalone_playing.store(!was, Ordering::Relaxed);
            }
            Message::StopStandalone => {
                // One-shot trigger only — process() performs the
                // standalone_playing/standalone_pos_beats reset itself,
                // serialized with its own accumulation logic. Do NOT store
                // those atomics here: a pair of independent cross-thread
                // store()s would race process()'s Relaxed read-modify-write
                // of standalone_pos_beats and risk a clobbered reset.
                data.standalone_stop_trigger.store(true, Ordering::Release);
            }
            Message::TapTempo => {
                let now = Instant::now();
                const MAX_GAP: Duration = Duration::from_secs(2);
                if let Some(&last) = self.tap_times.back()
                    && now.duration_since(last) > MAX_GAP
                {
                    self.tap_times.clear();
                }
                self.tap_times.push_back(now);
                if self.tap_times.len() > 8 {
                    self.tap_times.pop_front();
                }
                if self.tap_times.len() >= 2 {
                    debug_assert!(self.tap_times.len() >= 2);
                    let first = self.tap_times[0];
                    let last = *self.tap_times.back().unwrap();
                    let secs = last.duration_since(first).as_secs_f32()
                        / (self.tap_times.len() - 1) as f32;
                    if secs > 0.0 {
                        let bpm = (60.0 / secs).clamp(20.0, 300.0);
                        data.standalone_bpm.store(bpm.to_bits(), Ordering::Relaxed);
                        self.bpm_input_value = format!("{:.1}", bpm);
                    }
                }
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let data: &EditorData = &self.editor_state;

        // ── Read shared state ─────────────────────────────────────────────
        let connected = data.conn_status.load(Ordering::Acquire);
        let now = now_ms();
        let tx_on = {
            let ts = data.tx_activity_ts.load(Ordering::Relaxed);
            ts > 0 && now.saturating_sub(ts) < PULSE_MS
        };
        let rx_on = {
            let ts = data.rx_activity_ts.load(Ordering::Relaxed);
            ts > 0 && now.saturating_sub(ts) < PULSE_MS
        };

        let host_bpm_f = f32::from_bits(data.host_bpm.load(Ordering::Acquire));
        let host_float = osc::bpm_to_float(host_bpm_f as f64);
        let hw_float = f32::from_bits(data.hardware_float.load(Ordering::Acquire));
        let hw_bpm = osc::float_to_bpm(hw_float);
        let has_hw = hw_float > 0.0001;
        let in_sync = has_hw && (host_float - hw_float).abs() < 0.001;

        let rate_mode = data.params.rate_sync_mode.value();
        let phase_mode = data.params.phase_sync_mode.value();
        let cur_slot = data.params.fx_slot.value() as u8;
        let compat_mask = data.compatible_slots.load(Ordering::Acquire);
        let occup_mask = data.occupied_slots.load(Ordering::Acquire);
        // Snapshot slot_types from atomics (i32::MIN = not yet queried → None).
        let slot_types: [Option<i32>; 8] = std::array::from_fn(|i| {
            let raw = data.slot_types[i].load(Ordering::Relaxed);
            if raw == i32::MIN { None } else { Some(raw) }
        });
        let all_mode = data.params.all_slots.value();
        let post_audit = compat_mask != 0 || occup_mask != 0;

        // ── Scan popup modal ──────────────────────────────────────────────
        //
        // When open, we return a completely different view (full-window
        // dark card) so the main layout height never changes.
        if self.show_scan_results {
            let scan_targets_snap = data.scan_targets.lock().clone();
            let completed_ts = data.scan_completed_ts.load(Ordering::Relaxed);
            let scanning_now = now_ms().saturating_sub(self.last_scan_trigger_ms) < 1500;

            // ── Title row ────────────────────────────────────────────────────
            let status_str = if completed_ts == 0 {
                "scanning\u{2026}".to_string()
            } else {
                let age_s = now_ms().saturating_sub(completed_ts) as f32 / 1000.0;
                if scanning_now {
                    format!("{:.1}s ago \u{2022} rescanning\u{2026}", age_s)
                } else {
                    format!("{:.1}s ago", age_s)
                }
            };
            let status_color = if scanning_now {
                PALETTE.warn
            } else {
                PALETTE.text_dim
            };

            let mut card_col = Column::new()
                .push(
                    Row::new()
                        .push(t!("DISCOVERED DEVICES").size(10).color(PALETTE.text))
                        .push(hgap(10.0))
                        .push(t!(status_str).size(8).color(status_color))
                        .push(Space::new().width(Length::Fill))
                        .push(
                            Button::new(t!("\u{00d7}").size(14).color(PALETTE.text_dim))
                                .on_press(Message::ScanTargets)
                                .style(ghost_btn_style)
                                .padding([0, 4]),
                        )
                        .align_y(Alignment::Center),
                )
                .push(vgap(6.0))
                .spacing(4);

            if scan_targets_snap.is_empty() && completed_ts == 0 {
                card_col = card_col.push(
                    t!("Waiting for responses\u{2026}")
                        .size(10)
                        .color(PALETTE.text_dim),
                );
            } else {
                for dev in scan_targets_snap.iter() {
                    let name_line = dev.display_name();

                    // Primary (preferred) address — brighter than alt routes.
                    let lat_str = dev
                        .latency_ms
                        .map_or("\u{2014}".into(), |ms| format!("{:.1} ms", ms));
                    let direct = dev.all_addrs.first().map(|(_, _, d)| *d).unwrap_or(false);
                    let path_str = if direct { "direct" } else { "routed" };
                    let addr_line = format!("{}  {}  {}", dev.ip, lat_str, path_str);

                    let mut entry = Column::new()
                        .push(t!(name_line).size(10).color(PALETTE.text))
                        .push(t!(addr_line).size(8).color(PALETTE.muted))
                        .spacing(2);

                    // Alt IPs — dimmer than the preferred route.
                    for (alt_ip, alt_lat, alt_direct) in dev.all_addrs.iter().skip(1) {
                        let alt_lat_str =
                            alt_lat.map_or("\u{2014}".into(), |ms| format!("{:.1} ms", ms));
                        let alt_path = if *alt_direct { "direct" } else { "routed" };
                        let alt_line = format!("{} (alt)  {}  {}", alt_ip, alt_lat_str, alt_path);
                        entry = entry.push(t!(alt_line).size(8).color(PALETTE.text_dim));
                    }

                    card_col = card_col.push(
                        Button::new(entry)
                            .on_press(Message::SelectTarget(dev.ip.clone(), dev.port))
                            .style(ether_btn_style(BtnKind::Idle))
                            .padding([5, 8])
                            .width(Length::Fill),
                    );
                }
            }

            let card = Container::new(card_col)
                .padding(12)
                .style(modal_card_style)
                .width(Length::Fixed(SCAN_MODAL_W));

            // Backdrop fills the plugin frame only — in standalone the DAW
            // chrome (transport/footer) stays visible and interactive.
            let backdrop = Container::new(card)
                .center(Length::Fill)
                .style(modal_backdrop_style);

            #[cfg(feature = "standalone")]
            return daw_shell(
                backdrop.into(),
                data,
                &self.bpm_input_value,
                connected,
                in_sync,
            );
            #[cfg(not(feature = "standalone"))]
            return Container::new(backdrop)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(plugin_frame_style)
                .into();
        }

        // ── MIDI target-list modal ─────────────────────────────────────────
        //
        // Overlaid full-window card, same frame-scoped-backdrop treatment as
        // the scan popup / old device picker it replaces. Two sections:
        // ordered Targets (state icons a/b/c + passthrough-primary badge,
        // up/down reorder, disconnect, remove) and Available to add
        // (recently-used — real history source since Checkpoint 8, still
        // non-interactive (no add action) — that's a separate follow-up /
        // new — one-click add).
        if self.show_midi_targets {
            let last_update = data.midi_last_update_ts.load(Ordering::Relaxed);
            let (midi_status_str, midi_status_color) =
                if !data.midi_has_update.load(Ordering::Relaxed) {
                    ("waiting for devices\u{2026}".to_string(), PALETTE.warn)
                } else {
                    let age_s = now_ms().saturating_sub(last_update) as f32 / 1000.0;
                    if cfg!(target_os = "macos") {
                        (
                            format!("updated {:.1}s ago \u{2022} live (event-driven)", age_s),
                            PALETTE.text_dim,
                        )
                    } else {
                        let next_in =
                            (crate::midi_watcher::POLL_INTERVAL_SECS as f32 - age_s).max(0.0);
                        (
                            format!(
                                "updated {:.1}s ago \u{2022} next scan in {:.1}s",
                                age_s, next_in
                            ),
                            PALETTE.text_dim,
                        )
                    }
                };

            let targets: Vec<crate::midi_watcher::MidiTargetDescriptor> =
                serde_json::from_str(&data.params.midi_out_targets.lock()).unwrap_or_default();
            let loopback_names = midi_loopback::registered_names();
            let primary_name = passthrough_primary_name(&targets, &loopback_names);
            let target_status = data.midi_target_status.lock().clone();

            let mut modal_col = Column::new()
                .push(
                    Row::new()
                        .push(t!("MIDI TARGETS").size(10).color(PALETTE.text))
                        .push(hgap(10.0))
                        .push(t!(midi_status_str).size(8).color(midi_status_color))
                        .push(Space::new().width(Length::Fill))
                        .push(
                            Button::new(t!("\u{00d7}").size(14).color(PALETTE.text_dim))
                                .on_press(Message::ToggleMidiTargets)
                                .style(ghost_btn_style)
                                .padding([0, 4]),
                        )
                        .align_y(Alignment::Center),
                )
                .push(vgap(6.0))
                .spacing(4);

            // ── Targets section ─────────────────────────────────────────
            modal_col = modal_col.push(t!("TARGETS").size(8).color(PALETTE.text_dim));
            if targets.is_empty() {
                modal_col = modal_col.push(
                    t!("No targets yet — add one below")
                        .size(9)
                        .color(PALETTE.text_dim),
                );
            } else {
                let last_index = targets.len() - 1;
                for (i, target) in targets.iter().enumerate() {
                    // Real per-target status (Checkpoint 6) — every row
                    // reflects its own live connected/connecting/absent
                    // state via descriptor-match against `midi_target_status`,
                    // not just index 0.
                    let state = classify_target_row_state(target, &target_status);
                    // Colors carry every signal on this row — no text badges
                    // (a "BRIDGE"/"DISCONNECTED" label pair used to sit here,
                    // but on a long device name they ran past the fixed-width
                    // panel edge and pushed the action buttons off-screen).
                    // `Suppressed` gets `err` (red), distinct from
                    // `Connecting`'s `warn` (amber) — before this they shared
                    // a color and were indistinguishable at a glance.
                    let (icon, icon_color) = match state {
                        TargetRowState::Connected => (icon::LINK, PALETTE.ok),
                        TargetRowState::Connecting => (icon::LINK, PALETTE.warn),
                        TargetRowState::Absent => (icon::LINK_BROKEN, PALETTE.muted),
                        TargetRowState::Suppressed => (icon::LINK_BROKEN, PALETTE.err),
                    };
                    let is_primary = primary_name == Some(target.name.as_str());
                    // The passthrough-primary ("bridge") role, formerly a
                    // separate text badge, is now just the name's own color.
                    let name_color = if is_primary {
                        PALETTE.accent
                    } else {
                        PALETTE.text
                    };
                    let row = Row::new()
                        .push(t!(icon).size(10).font(SOLAR_BOLD).color(icon_color))
                        .push(hgap(4.0))
                        .push(
                            t!(truncate_device_name(
                                &target.name,
                                TARGET_ROW_NAME_MAX_CHARS
                            ))
                            .size(9)
                            .color(name_color),
                        );
                    let mut row = row.push(Space::new().width(Length::Fill));
                    // Reorder — up/down-arrow buttons (no drag-and-drop primitive
                    // exists in iced_widget 0.14.2 — design doc's resolved v1).
                    let up_btn = Button::new(t!("\u{25b2}").size(8).color(PALETTE.text_dim))
                        .style(modal_icon_btn_style)
                        .padding([1, 4]);
                    row = row.push(if i > 0 {
                        up_btn.on_press(Message::MoveMidiTargetUp(i))
                    } else {
                        up_btn
                    });
                    row = row.push(hgap(3.0));
                    let down_btn = Button::new(t!("\u{25bc}").size(8).color(PALETTE.text_dim))
                        .style(modal_icon_btn_style)
                        .padding([1, 4]);
                    row = row.push(if i < last_index {
                        down_btn.on_press(Message::MoveMidiTargetDown(i))
                    } else {
                        down_btn
                    });
                    row = row.push(hgap(3.0));
                    // Disconnect (session-only suppress) vs. Reconnect
                    // (un-suppress) — mutually exclusive actions on the same
                    // slot, swapped based on live state so there's never a
                    // dead "disconnect" button sitting on an already-
                    // disconnected row with nothing useful to do.
                    row = row.push(if state == TargetRowState::Suppressed {
                        Button::new(t!("\u{21bb}").size(9).color(PALETTE.ok))
                            .on_press(Message::ReconnectMidiTarget(i))
                            .style(modal_icon_btn_style)
                            .padding([1, 4])
                    } else {
                        Button::new(t!("\u{23fb}").size(9).color(PALETTE.warn))
                            .on_press(Message::DisconnectMidiTarget(i))
                            .style(modal_icon_btn_style)
                            .padding([1, 4])
                    });
                    row = row.push(hgap(3.0)).push(
                        Button::new(t!("\u{2715}").size(9).color(PALETTE.err))
                            .on_press(Message::RemoveMidiTarget(i))
                            .style(modal_icon_btn_style)
                            .padding([1, 4]),
                    );
                    modal_col = modal_col.push(row.align_y(Alignment::Center));
                }
            }

            // ── Available to add: recently used / new ─────────────────────
            let targeted_names: Vec<String> = targets.iter().map(|t| t.name.clone()).collect();
            // Real device-history data source (Checkpoint 8) — every device
            // ever live-scanned or ever added as a target, written by the
            // MIDI clock worker's `device_watch_rx` arm (`src/midi_clock.rs`).
            let history: Vec<crate::midi_watcher::MidiTargetDescriptor> =
                serde_json::from_str(&data.params.midi_out_history.lock()).unwrap_or_default();
            let history_names: Vec<String> = history.iter().map(|h| h.name.clone()).collect();
            let (recently_used, new_devices) =
                classify_available_devices(&self.midi_out_ports, &targeted_names, &history_names);

            modal_col = modal_col.push(vgap(4.0));
            modal_col = modal_col.push(t!("RECENTLY USED").size(8).color(PALETTE.text_dim));
            if recently_used.is_empty() {
                modal_col = modal_col.push(t!("\u{2014}").size(9).color(PALETTE.surface_border));
            } else {
                for d in &recently_used {
                    modal_col = modal_col.push(
                        Button::new(
                            Row::new()
                                .push(t!("+").size(10).color(PALETTE.text_dim))
                                .push(hgap(4.0))
                                .push(
                                    t!(truncate_device_name(&d.name, AVAILABLE_ROW_NAME_MAX_CHARS))
                                        .size(9)
                                        .color(PALETTE.text),
                                )
                                .align_y(Alignment::Center),
                        )
                        .on_press(Message::AddMidiTarget((*d).clone()))
                        .style(modal_icon_btn_style)
                        .padding([2, 4]),
                    );
                }
            }

            modal_col = modal_col.push(vgap(4.0));
            modal_col = modal_col.push(t!("NEW").size(8).color(PALETTE.text_dim));
            if new_devices.is_empty() {
                modal_col = modal_col.push(t!("\u{2014}").size(9).color(PALETTE.surface_border));
            } else {
                for d in &new_devices {
                    // `(*d).clone()` carries the live descriptor's
                    // `stable_id` straight into the target list (Checkpoint
                    // 7) instead of re-wrapping just the name.
                    modal_col = modal_col.push(
                        Button::new(
                            Row::new()
                                .push(t!("+").size(10).color(PALETTE.text_dim))
                                .push(hgap(4.0))
                                .push(
                                    t!(truncate_device_name(&d.name, AVAILABLE_ROW_NAME_MAX_CHARS))
                                        .size(9)
                                        .color(PALETTE.text),
                                )
                                .align_y(Alignment::Center),
                        )
                        .on_press(Message::AddMidiTarget((*d).clone()))
                        .style(modal_icon_btn_style)
                        .padding([2, 4]),
                    );
                }
            }

            let card = Container::new(modal_col)
                .padding(12)
                .style(modal_card_style)
                .width(Length::Fixed(MIDI_MODAL_W));

            // Same frame-scoped backdrop treatment as the scan modal above.
            let backdrop = Container::new(card)
                .center(Length::Fill)
                .style(modal_backdrop_style);

            #[cfg(feature = "standalone")]
            return daw_shell(
                backdrop.into(),
                data,
                &self.bpm_input_value,
                connected,
                in_sync,
            );
            #[cfg(not(feature = "standalone"))]
            return Container::new(backdrop)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(plugin_frame_style)
                .into();
        }

        // ── Logo + device info + status header ────────────────────────────
        //
        // Layout:  ETHERTAP  [fill]  [icon] device-name  [fill]  TX TX  RX RX
        let conn_color = if connected { PALETTE.ok } else { PALETTE.err };
        let ck_on = {
            let ts = data.midi_clock_activity_ts.load(Ordering::Relaxed);
            ts > 0 && now.saturating_sub(ts) < PULSE_MS
        };
        let tx_color = if tx_on {
            PALETTE.warn
        } else {
            PALETTE.text_dim
        };
        let rx_color = if rx_on {
            PALETTE.accent
        } else {
            PALETTE.text_dim
        };
        let ck_color = if ck_on { PALETTE.ok } else { PALETTE.text_dim };

        let target_ip = data.params.target_ip.lock().clone();
        let target_port = *data.params.target_port.lock();
        let device_label = {
            let (name, model) = data.connected_device.lock().clone();
            if !name.is_empty() || !model.is_empty() {
                let dev = DeviceInfo {
                    ip: target_ip.clone(),
                    port: target_port,
                    name,
                    model,
                    latency_ms: None,
                    all_addrs: vec![],
                };
                dev.display_name()
            } else if connected {
                format!("{}:{}", target_ip, target_port)
            } else {
                "Disconnected".to_string()
            }
        };

        // LOGO_FONT (JetBrains Mono Bold) gives the logo a chunky console-inspired
        // weight that contrasts against the regular MONO_FONT body text.
        // The entire row sits inside a warm-tinted banner container.
        // Connection indicator uses a colored dot (●/○) matching TX/RX/CK style.
        let header = Container::new(
            Row::new()
                .push(t!("ETHER").size(22).font(LOGO_FONT).color(PALETTE.accent))
                .push(
                    t!("TAP")
                        .size(22)
                        .font(LOGO_FONT)
                        .color(PALETTE.banner_text),
                )
                // Version tag: confirms at a glance which build the host loaded.
                .push(
                    t!(concat!(" v", env!("CARGO_PKG_VERSION")))
                        .size(10)
                        .color(PALETTE.text_dim),
                )
                .push(Space::new().width(Length::Fill))
                .push(
                    t!(if connected { "●" } else { "○" })
                        .size(9)
                        .color(conn_color),
                )
                .push(hgap(4.0))
                .push(t!(device_label).size(10).color(if connected {
                    PALETTE.text
                } else {
                    PALETTE.muted
                }))
                .push(Space::new().width(Length::Fill))
                .push(t!(if tx_on { "●" } else { "○" }).size(8).color(tx_color))
                .push(hgap(2.0))
                .push(t!("TX").size(9).color(tx_color))
                .push(hgap(8.0))
                .push(t!(if rx_on { "●" } else { "○" }).size(8).color(rx_color))
                .push(hgap(2.0))
                .push(t!("RX").size(9).color(rx_color))
                .push(hgap(8.0))
                .push(t!(if ck_on { "●" } else { "○" }).size(8).color(ck_color))
                .push(hgap(2.0))
                .push(t!("CK").size(9).color(ck_color))
                .align_y(Alignment::Center),
        )
        .padding([4, 10]) // slim vertical, horizontal inset for centering
        .style(banner_bg_style);

        // ── Network config + scan + connect ──────────────────────────────
        let locked = connected;
        // Single source of truth: read display values from params each frame.
        let ip_val = data.params.target_ip.lock().clone();
        let port_val = data.params.target_port.lock().to_string();
        let ip_input: Element<'_, Message> = TextInput::new("IP address", &ip_val)
            .on_input(Message::IpEdited)
            .size(10)
            .font(MONO_FONT)
            .padding(4)
            .width(Length::FillPortion(3))
            .style(ether_input_style(locked))
            .into();
        let port_input: Element<'_, Message> = TextInput::new("Port", &port_val)
            .on_input(Message::PortEdited)
            .size(10)
            .font(MONO_FONT)
            .padding(4)
            .width(Length::FillPortion(2))
            .style(ether_input_style(locked))
            .into();

        let scan_btn = {
            // A scan that finds nothing is ambiguous: no mixer on the network
            // looks identical to a network that is discarding the probes. The
            // worker's health verdict is the only way to tell, so it colours
            // the control — amber once several scans go unanswered, red when
            // there is no usable interface at all.
            let health = ScanHealth::from_u8(data.scan_health.load(Ordering::Relaxed));
            let icon_color = match (connected, health) {
                (true, _) => PALETTE.surface_border,
                (false, ScanHealth::NoInterfaces) => PALETTE.err,
                (false, ScanHealth::NoReplies) => PALETTE.warn,
                (false, _) => PALETTE.text_dim,
            };
            let inner = Row::new()
                .push(t!(icon::SCAN).size(10).font(SOLAR_BOLD).color(icon_color))
                .push(hgap(4.0))
                .push(t!("Scan").size(9).color(icon_color))
                .align_y(Alignment::Center);
            let btn = Button::new(inner)
                .style(ether_btn_style(if connected {
                    BtnKind::Disabled
                } else {
                    BtnKind::Idle
                }))
                .padding([4, 8]);
            if connected {
                btn
            } else {
                btn.on_press(Message::ScanTargets)
            }
        };

        // Content-sized so it adapts to text length; BtnKind variants handle
        // the text color automatically via the stylesheet.
        let conn_btn = if connected {
            Button::new(t!("Disconnect").size(9))
                .on_press(Message::Disconnect)
                .style(ether_btn_style(BtnKind::Enabled))
                .padding([4, 6])
        } else {
            Button::new(t!("Connect").size(9))
                .on_press(Message::Connect)
                .style(ether_btn_style(BtnKind::Error))
                .padding([4, 6])
        };

        // Persisted `auto_reconnect` toggle — same visual pattern as the MIDI
        // auto-connect toggle. ON: reconnect to the last mixer at load and
        // retarget by device identity when the address moves.
        let auto_reconnect_on = data.params.auto_reconnect.value();
        let auto_reconnect_btn = Button::new(
            Row::new()
                .push(t!(if auto_reconnect_on { "●" } else { "○" }).size(8).color(
                    if auto_reconnect_on {
                        PALETTE.ok
                    } else {
                        PALETTE.muted
                    },
                ))
                .push(hgap(4.0))
                .push(t!("Auto").size(9))
                .align_y(Alignment::Center),
        )
        .on_press(Message::ToggleAutoReconnect)
        .style(ether_btn_style(if auto_reconnect_on {
            BtnKind::Enabled
        } else {
            BtnKind::Idle
        }))
        .padding([4, 8]);

        let net_row = Row::new()
            .push(ip_input)
            .push(t!("  :  ").size(10).color(PALETTE.text_dim))
            .push(port_input)
            .push(hgap(8.0))
            .push(scan_btn)
            .push(hgap(4.0))
            .push(conn_btn)
            .push(hgap(4.0))
            .push(auto_reconnect_btn)
            .align_y(Alignment::Center);

        // ── Slot selector ─────────────────────────────────────────────────
        //
        // Each slot column: [button, gap(2), type label].
        // "All" and "Query" reserve a matching spacer below so button text
        // baselines align across the row regardless of label presence.

        let slot_cols = (1u8..=8u8).fold(
            Row::new()
                .spacing(2)
                .width(Length::Fill)
                .align_y(Alignment::Center),
            |row, slot| {
                let is_compat = !post_audit || compat_mask & (1 << (slot - 1)) != 0;
                let is_sel = !all_mode && slot == cur_slot && is_compat;
                let is_all_sel = all_mode && compat_mask & (1 << (slot - 1)) != 0;

                let kind = if !is_compat {
                    BtnKind::Disabled
                } else if is_sel || is_all_sel {
                    BtnKind::Active
                } else {
                    BtnKind::Idle
                };
                let text_color = match kind {
                    BtnKind::Active => PALETTE.selected_text,
                    BtnKind::Disabled => PALETTE.surface_border,
                    _ => PALETTE.muted,
                };
                let btn = Button::new(Container::new(
                    t!(slot.to_string()).size(10).color(text_color),
                ))
                .style(ether_btn_style(kind))
                .padding([4, 8]);
                let btn = if is_compat && !all_mode {
                    btn.on_press(Message::SlotSelected(slot))
                } else {
                    btn
                };

                // Resolve the short type label (e.g. "DLY", "GEQ2", "···").
                let (label_text, label_color) = if !post_audit {
                    (
                        "\u{00b7}\u{00b7}\u{00b7}".to_string(),
                        PALETTE.surface_border,
                    )
                } else {
                    let type_id = slot_types[(slot - 1) as usize];
                    let name = type_id.map_or("···".to_string(), |t| {
                        crate::osc::fx_type_short(t, slot).to_string()
                    });
                    let color = if compat_mask & (1 << (slot - 1)) != 0 {
                        PALETTE.ok
                    } else if occup_mask & (1 << (slot - 1)) != 0 {
                        PALETTE.warn
                    } else {
                        PALETTE.text_dim
                    };
                    (name, color)
                };

                let slot_col = Column::new()
                    .push(btn)
                    .push(vgap(2.0))
                    .push(t!(label_text).size(8).color(label_color))
                    .align_x(Alignment::Center);

                // Tooltip on hover: full effect name at the same size as the UI font.
                let long_name: &'static str = if post_audit {
                    slot_types[(slot - 1) as usize]
                        .map(|t| crate::osc::fx_type_long(t, slot))
                        .unwrap_or("")
                } else {
                    ""
                };

                let slot_elem: Element<'_, Message> = if !long_name.is_empty() {
                    tooltip(slot_col, t!(long_name).size(10), tooltip::Position::Bottom)
                        .gap(2)
                        .padding(4.0)
                        .style(tooltip_card_style)
                        .into()
                } else {
                    slot_col.into()
                };

                let slot_elem: Element<'_, Message> = Container::new(slot_elem)
                    .center_x(Length::FillPortion(1))
                    .into();

                row.push(slot_elem)
            },
        );

        // Slot buttons row — the 8 numbered slots now use FillPortion for
        // equal-width distribution across the available space.

        // Query button prepended to the slot row (line 1).
        // Wrapped in a Column with a bottom spacer so its button baseline aligns
        // with the slot columns (which have a sub-label below each button).
        let query_col = Column::new()
            .push(
                Button::new(
                    Row::new()
                        .push(
                            t!(icon::SCAN)
                                .size(10)
                                .font(SOLAR_BOLD)
                                .color(PALETTE.text_dim),
                        )
                        .push(hgap(4.0))
                        .push(t!("Scan").size(9).color(PALETTE.text_dim))
                        .align_y(Alignment::Center),
                )
                .on_press(Message::QuerySlots)
                .style(ether_btn_style(BtnKind::Idle))
                .padding([4, 8]),
            )
            .push(vgap(SPACING_BTN_BASELINE))
            .align_x(Alignment::Center);
        let fx_line1 = Row::new()
            .push(query_col)
            .push(hgap(SPACING_FX_ROW_GAP))
            .push(slot_cols)
            .align_y(Alignment::Start);

        // ── FX type filter toggles (line 2, with All button prepended) ────
        //
        // The All button uses BtnKind::Enabled (green) when active.
        let filter_on: [bool; 7] = [
            data.params.fx_filter_dly.value(),
            data.params.fx_filter_3tap.value(),
            data.params.fx_filter_4tap.value(),
            data.params.fx_filter_drv.value(),
            data.params.fx_filter_dcr.value(),
            data.params.fx_filter_dfl.value(),
            data.params.fx_filter_modd.value(),
        ];
        const TYPE_BITS: &[(&str, u8, &str)] = &[
            ("Delay", 0, "Stereo Delay"),
            (
                "3 Tap",
                1,
                "3-Tap Delay — three echoes, delay time at par/01",
            ),
            (
                "4 Tap",
                2,
                "4-Tap Delay — four echoes, delay time at par/01",
            ),
            ("D+Rev", 3, "Delay + Reverb"),
            ("D+Cho", 4, "Delay + Chorus"),
            ("D+Fln", 5, "Delay + Flanger"),
            (
                "Mod",
                6,
                "Modulated Delay — chorused delay, delay time at par/02",
            ),
        ];
        let mut fx_type_row = Row::new().width(Length::Fill).align_y(Alignment::Center);
        for &(name, bit, tip) in TYPE_BITS.iter() {
            let on = filter_on[bit as usize];
            let btn = Button::new(t!(name).size(8).color(if on {
                PALETTE.selected_text
            } else {
                PALETTE.muted
            }))
            .on_press(Message::ToggleFxType(bit))
            .style(ether_btn_style(if on {
                BtnKind::Active
            } else {
                BtnKind::Idle
            }))
            .padding([4, 6]);
            let elem: Element<'_, Message> = Container::new(
                tooltip(btn, t!(tip).size(10), tooltip::Position::Bottom)
                    .gap(2)
                    .padding(4.0)
                    .style(tooltip_card_style),
            )
            .center_x(Length::FillPortion(1))
            .into();
            fx_type_row = fx_type_row.push(elem);
        }
        let fx_line2 = Row::new()
            .push(
                Button::new(t!("All").size(10).color(if all_mode {
                    PALETTE.ok
                } else {
                    PALETTE.muted
                }))
                .on_press(Message::ToggleAutoSlots)
                .style(ether_btn_style(if all_mode {
                    BtnKind::Enabled
                } else {
                    BtnKind::Idle
                }))
                .padding([4, 8]),
            )
            .push(hgap(SPACING_FX_ROW_GAP))
            .push(fx_type_row)
            .align_y(Alignment::Center);

        // ── Telemetry (host + mixer on one line) ──────────────────────────
        // Realistic BPM range is 000.00-999.99, i.e. the numeric part never
        // exceeds 6 chars — `{:>6.2}` fits it exactly with zero wasted
        // padding (the old `{:>7.2}` always wasted at least 1 leading-space
        // column). The disconnected placeholder is padded to that same
        // 6-char numeric width rather than its own wider literal — an
        // oversized placeholder was quietly eating into the row's tight
        // width budget even while idle. The trailing " BPM" unit suffix is
        // dropped entirely: at cosmic-text's rendered width the full row
        // (both halves + the trailing sync badge) doesn't fit the 360px
        // frame with it present, and "Host"/"Mixer" already establish that
        // these are BPM readouts.
        let host_bpm_str = if host_bpm_f > 0.0 {
            format!("{host_bpm_f:>6.2}")
        } else {
            "   ---".to_string()
        };
        let host_float_str = if host_bpm_f > 0.0 {
            format!("{host_float:.4}")
        } else {
            "------".into()
        };
        let hw_bpm_str = if has_hw {
            format!("{hw_bpm:>6.2}")
        } else {
            "   ---".to_string()
        };
        let hw_float_str = if has_hw {
            format!("{hw_float:.4}")
        } else {
            "------".into()
        };

        let sync_badge: Element<'_, Message> = if !has_hw {
            Row::new()
                .push(t!("○").size(9).color(PALETTE.text_dim))
                .push(hgap(4.0))
                .push(t!("NONE").size(10).color(PALETTE.text_dim))
                .align_y(Alignment::Center)
                .into()
        } else if in_sync {
            Row::new()
                .push(t!("●").size(9).color(PALETTE.ok))
                .push(hgap(4.0))
                .push(t!("MATCH").size(10).color(PALETTE.ok))
                .align_y(Alignment::Center)
                .into()
        } else {
            Row::new()
                .push(t!("●").size(9).color(PALETTE.err))
                .push(hgap(4.0))
                .push(t!("DRIFT").size(10).color(PALETTE.err))
                .align_y(Alignment::Center)
                .into()
        };

        let telem_row = Row::new()
            .push(t!("Host ").size(10).color(PALETTE.text_dim))
            .push(t!(host_bpm_str).size(10).color(PALETTE.text))
            .push(hgap(2.0))
            .push(
                t!(icon::ARROW_RIGHT)
                    .size(11)
                    .font(SOLAR_BOLD)
                    .color(PALETTE.text_dim),
            )
            .push(hgap(2.0))
            .push(t!(host_float_str).size(10).color(PALETTE.text))
            // Guaranteed minimum separation between the halves: a plain
            // `Length::Fill` spacer collapses to 0px once the two halves'
            // content over-budgets the frame, leaving "Mixer" glued to the
            // float above it with no breathing room. The fixed `hgap` below
            // survives that collapse; the `Fill` after it still absorbs any
            // leftover space when the halves fit comfortably.
            .push(hgap(4.0))
            .push(Space::new().width(Length::Fill))
            .push(t!("Mixer ").size(10).color(PALETTE.text_dim))
            .push(t!(hw_bpm_str).size(10).color(PALETTE.text))
            .push(hgap(2.0))
            .push(
                t!(icon::ARROW_LEFT)
                    .size(11)
                    .font(SOLAR_BOLD)
                    .color(PALETTE.text_dim),
            )
            .push(hgap(2.0))
            .push(t!(hw_float_str).size(10).color(PALETTE.text))
            .push(hgap(4.0))
            .push(sync_badge)
            .align_y(Alignment::Center);

        // ── MIDI section (2 rows: device+auto+PPQ / enable+stats) ─────────
        let clock_on = data.params.midi_clock_enabled.value();
        let clock_ppq = data.params.midi_clock_ppq.value();

        const PPQ_OPTIONS: &[Ppq] = &[
            Ppq::P3,
            Ppq::P4,
            Ppq::P6,
            Ppq::P8,
            Ppq::P12,
            Ppq::P16,
            Ppq::P24,
            Ppq::P32,
            Ppq::P48,
            Ppq::P96,
        ];

        // ── Row 1: device picker (Fill) + auto-connect + PPQ ──────────────
        // ── Row 2: clock enable toggle + jitter stats (right-aligned) ─────
        // The worker's live auto-pick (if any) overrides the persisted field's
        // display — mirrors `connected_device`'s worker→GUI write-through
        // pattern so the picker reflects an auto-connect immediately, without
        // waiting for the editor's own write-through into `midi_out_targets`.
        let current_out_device: Option<String> = current_out_device_display(
            &data.midi_out_device_autopick,
            &data.params.midi_out_targets.lock(),
        );
        let bridge_conn = data.midi_bridge_connected.load(Ordering::Acquire);
        let bridge_connecting = data.midi_bridge_connecting.load(Ordering::Acquire);
        let device_selected = current_out_device.is_some();

        // MIDI picker button style depends on selection + connection state.
        let midi_targets_btn_kind = if !device_selected {
            BtnKind::Disabled
        } else if bridge_connecting && !bridge_conn {
            BtnKind::Active
        } else if bridge_conn {
            BtnKind::Enabled
        } else {
            BtnKind::Idle
        };

        // No separate status ladder: the device picker button already encodes
        // connection state (SCAN/LINK_BROKEN/LINK icon + BtnKind color) and
        // `midi_clk_btn` text encodes Enable/Enabled/Connecting/Active.

        // Persisted `midi_auto_connect` toggle, placed right of the picker.
        let auto_connect_on = data.params.midi_auto_connect.value();
        let midi_auto_connect_btn: Element<'_, Message> = Button::new(
            Row::new()
                .push(t!(if auto_connect_on { "●" } else { "○" }).size(8).color(
                    if auto_connect_on {
                        PALETTE.ok
                    } else {
                        PALETTE.muted
                    },
                ))
                .push(hgap(4.0))
                .push(t!("Auto").size(9))
                .align_y(Alignment::Center),
        )
        .on_press(Message::ToggleMidiAutoConnect)
        .style(ether_btn_style(if auto_connect_on {
            BtnKind::Enabled
        } else {
            BtnKind::Idle
        }))
        .padding([4, 8])
        .into();

        // MIDI clock output toggle — state-aware text and color.
        let (clk_text, clk_style) = if !clock_on {
            ("Enable", BtnKind::Idle)
        } else if bridge_conn {
            ("Active", BtnKind::Enabled)
        } else if bridge_connecting {
            ("Connecting...", BtnKind::Active)
        } else {
            ("Enabled", BtnKind::Idle)
        };
        let midi_clk_btn: Element<'_, Message> = Button::new(
            Row::new()
                .push(t!(icon::CLOCK).size(9).font(SOLAR_BOLD))
                .push(hgap(3.0))
                .push(t!(clk_text).size(8))
                .align_y(Alignment::Center),
        )
        .on_press(Message::ToggleMidiClock)
        .style(ether_btn_style(clk_style))
        .padding([3, 6])
        .into();

        // Device selector on the left, PPQ on the right.
        // When no device is selected, show a "Select" button with SCAN icon
        // plus a device count hint.
        let (midi_icon, midi_icon_color, selected_display) = if device_selected {
            let icon = if bridge_conn {
                icon::LINK
            } else {
                icon::LINK_BROKEN
            };
            let color = if bridge_conn {
                PALETTE.ok
            } else {
                PALETTE.muted
            };
            (
                icon,
                color,
                current_out_device.unwrap_or_else(|| {
                    nice_error!("[EtherTap] device_selected=true but current_out_device is None");
                    String::new()
                }),
            )
        } else {
            // No sentinel entry any more (the old picker's "— None —" row is
            // gone, torn down with it) — count is the raw live-scanned list.
            let count = self.midi_out_ports.len();
            let label = if count == 0 {
                "Select".to_string()
            } else {
                format!("Select  ({})", count)
            };
            (icon::SCAN, PALETTE.text_dim, label)
        };

        let clock_row = Row::new()
            .push(
                Button::new(
                    Row::new()
                        .push(
                            t!(midi_icon)
                                .size(10)
                                .font(SOLAR_BOLD)
                                .color(midi_icon_color),
                        )
                        .push(hgap(4.0))
                        .push(t!(selected_display).size(9).color(midi_icon_color))
                        .align_y(Alignment::Center),
                )
                .on_press(Message::ToggleMidiTargets)
                .style(ether_btn_style(midi_targets_btn_kind))
                .padding([4, 8])
                .width(Length::Fill),
            )
            .push(hgap(8.0))
            .push(midi_auto_connect_btn)
            .push(hgap(8.0))
            .push(t!("PPQ").size(8).color(PALETTE.text_dim))
            .push(hgap(4.0))
            .push(
                PickList::new(PPQ_OPTIONS, Some(clock_ppq), Message::SetClockPpq)
                    .text_size(9)
                    .font(MONO_FONT)
                    .padding([4, 6])
                    .width(Length::Fixed(48.0))
                    .style(ppq_pick_style)
                    .menu_style(ppq_menu_style),
            )
            .spacing(0)
            .align_y(Alignment::Center);

        // ── MIDI clock timing stats (jitter percentiles) ──────────────────
        //
        // Always rendered — shows placeholder dashes until 48 samples (2 beats)
        // are collected.
        //
        // Realistic hardware jitter tops out around 10ms (10281µs seen on
        // real devices); the dummy/mock backend used for testing can emit
        // pathological 6-digit µs jitter.  Fixed-width `{:5}` formatting of
        // raw µs values wraps/clips the row once a field grows past 5
        // digits, so each field is rendered through `format_jitter_us` /
        // `format_avg_ms` below, which bound the rendered width instead of
        // just padding it — see their doc comments for the exact budget.
        let clock_stats_row: Element<'_, Message> = {
            let stats = data.midi_clock_stats.load();
            let has_data = clock_on && stats.sample_n >= 48;

            // Colour for the p99 / max values.
            let p99_color = if !has_data {
                PALETTE.text_dim
            } else if stats.p99_us > 5_000 {
                PALETTE.err
            } else if stats.p99_us > 2_000 {
                PALETTE.warn
            } else {
                PALETTE.ok
            };
            let max_color = if !has_data {
                PALETTE.text_dim
            } else if stats.max_us > 10_000 {
                PALETTE.err
            } else if stats.max_us > 5_000 {
                PALETTE.warn
            } else {
                PALETTE.ok
            };

            let avg_str = if has_data {
                format_avg_ms(stats.interval_us as f32 / 1_000.0)
            } else {
                " --.-".to_string()
            };
            let p50_str = if has_data {
                format_jitter_us(stats.p50_us)
            } else {
                "   --".to_string()
            };
            let p95_str = if has_data {
                format_jitter_us(stats.p95_us)
            } else {
                "   --".to_string()
            };
            let p99_str = if has_data {
                format_jitter_us(stats.p99_us)
            } else {
                "   --".to_string()
            };
            let max_str = if has_data {
                format_jitter_us(stats.max_us)
            } else {
                "   --".to_string()
            };

            // Split into dim labels + variably-coloured values so p99/max
            // can turn yellow/red while keeping a single monospace typeface.
            // Unlike the old layout, the unit ("ms"/"µs") now lives *inside*
            // each jitter value string (it can switch per-field), so the
            // separator labels below carry no trailing unit of their own.
            Row::new()
                .push(midi_clk_btn)
                .push(Space::new().width(Length::Fill))
                .push(t!("avg ").size(8).color(PALETTE.text_dim))
                .push(t!(avg_str).size(8).color(PALETTE.text_dim))
                .push(t!("ms p50\u{b1}").size(8).color(PALETTE.text_dim))
                .push(t!(p50_str).size(8).color(if has_data {
                    PALETTE.ok
                } else {
                    PALETTE.text_dim
                }))
                .push(t!(" p95\u{b1}").size(8).color(PALETTE.text_dim))
                .push(t!(p95_str).size(8).color(if has_data {
                    PALETTE.ok
                } else {
                    PALETTE.text_dim
                }))
                .push(t!(" p99\u{b1}").size(8).color(PALETTE.text_dim))
                .push(t!(p99_str).size(8).color(p99_color))
                .push(t!(" max\u{b1}").size(8).color(PALETTE.text_dim))
                .push(t!(max_str).size(8).color(max_color))
                .align_y(Alignment::Center)
                .into()
        };

        // ── Rate Sync row ─────────────────────────────────────────────────
        let rate_row = Row::new()
            .push(t!("RATE").size(8).color(PALETTE.text_dim))
            .push(hgap(2.0))
            .push(sync_btn(
                "Man",
                rate_mode == SyncMode::Manual,
                Message::SetRateSyncMode(SyncMode::Manual),
            ))
            .push(hgap(2.0))
            .push(sync_btn(
                "BPM",
                rate_mode == SyncMode::OnChange,
                Message::SetRateSyncMode(SyncMode::OnChange),
            ))
            .push(hgap(2.0))
            .push(sync_btn(
                "Cont",
                rate_mode == SyncMode::Continuous,
                Message::SetRateSyncMode(SyncMode::Continuous),
            ))
            .push(hgap(2.0))
            .push(force_icon_btn(Message::ForceRateSync))
            .push(Space::new().width(Length::Fill))
            .push(t!("PHASE").size(8).color(PALETTE.text_dim))
            .push(hgap(2.0))
            .push(sync_btn(
                "Man",
                phase_mode == SyncMode::Manual,
                Message::SetPhaseSyncMode(SyncMode::Manual),
            ))
            .push(hgap(2.0))
            .push(sync_btn(
                "BPM",
                phase_mode == SyncMode::OnChange,
                Message::SetPhaseSyncMode(SyncMode::OnChange),
            ))
            .push(hgap(2.0))
            .push(sync_btn(
                "Cont",
                phase_mode == SyncMode::Continuous,
                Message::SetPhaseSyncMode(SyncMode::Continuous),
            ))
            .push(hgap(2.0))
            .push(force_icon_btn(Message::ForcePhaseSync))
            .align_y(Alignment::Center);

        // ── Assembly ──────────────────────────────────────────────────────
        //
        // The banner is edge-to-edge (outside the content padding).  Each
        // section frame uses a titled-border pattern via `section()`: the
        // title text sits right on the top border line (zero top padding,
        // no background patch) with the content below it.
        let banner = header; // edge-to-edge, outside content padding
        let content = Column::new()
            .push(section(
                "MIXER",
                Column::new()
                    .push(net_row)
                    .push(vgap(6.0))
                    .push(telem_row)
                    .into(),
                Length::FillPortion(2),
            ))
            .push(vgap(SECTION_GAP))
            .push(section(
                "EFFECTS",
                Column::new()
                    .push(fx_line1)
                    .push(vgap(3.0))
                    .push(fx_line2)
                    .into(),
                Length::FillPortion(2),
            ))
            .push(vgap(SECTION_GAP))
            .push(section(
                "MIDI",
                Column::new()
                    .push(clock_row)
                    .push(vgap(3.0))
                    .push(clock_stats_row)
                    .into(),
                Length::FillPortion(2),
            ))
            .push(vgap(SECTION_GAP))
            .push(section("SYNC", rate_row.into(), Length::FillPortion(1)))
            .padding([0, 5])
            .spacing(0)
            .height(Length::Fill);

        // One coherent plugin surface: banner (edge-to-edge) + all four
        // sections inside a single outer frame.  Identical column in both
        // modes; each cfg block below wraps it in a `plugin_frame_style`
        // container at its mode's dimensions. `content` is the only
        // `Length::Fill` child, so it absorbs all space left over after the
        // banner.
        let plugin_column = Column::new()
            .push(banner)
            .push(vgap(4.0))
            .push(content)
            .height(Length::Fill);

        // ── Standalone DAW frame (compiled only with --features standalone) ──
        #[cfg(feature = "standalone")]
        let result = daw_shell(
            plugin_column.into(),
            data,
            &self.bpm_input_value,
            connected,
            in_sync,
        );

        #[cfg(not(feature = "standalone"))]
        let result = Container::new(plugin_column)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(PLUGIN_FRAME_PAD)
            .style(plugin_frame_style)
            .into();

        result
    }
}

// ─── View helpers ─────────────────────────────────────────────────────────────

/// Titled section frame — the one visual pattern every main-column group
/// (MIXER / EFFECTS / MIDI / SYNC) uses: dim uppercase title sitting on the
/// frame's top edge, content inside a `mod_section_style`-styled container
/// with the shared `SECTION_PAD` inset.
fn section<'a>(
    title: &'static str,
    content: Element<'a, Message>,
    height: Length,
) -> Element<'a, Message> {
    Column::new()
        .push(t!(title).size(SECTION_TITLE_SIZE).color(PALETTE.text_dim))
        .push(
            Container::new(
                Container::new(content)
                    .padding(SECTION_PAD)
                    .width(Length::Fill),
            )
            .center_y(Length::Fill)
            .style(mod_section_style),
        )
        .height(height)
        .into()
}

/// Pulse a momentary trigger BoolParam: set true via ParamSetter so the host
/// records the gesture; process() consumes the rising edge and self-resets the
/// param to false through context.set_parameter().
fn pulse_param(nice_ctx: &NiceGuiContext, param: &BoolParam) {
    let setter = nice_ctx.param_setter();
    setter.begin_set_parameter(param);
    setter.set_parameter(param, true);
    setter.end_set_parameter(param);
}

/// Build the standalone DAW shell — transport row, dimension rulers, param
/// footer — around `inner`, which gets framed at the true VST3 dimensions
/// (360×280, `plugin_frame_style`).  `inner` is either the shared plugin
/// surface column or a modal backdrop replacing it: modals cover only the
/// plugin frame; the DAW chrome stays visible and interactive around them.
#[cfg(feature = "standalone")]
fn daw_shell<'a>(
    inner: Element<'a, Message>,
    data: &'a EditorData,
    bpm_input_value: &'a str,
    connected: bool,
    in_sync: bool,
) -> Element<'a, Message> {
    let sa_playing = data.standalone_playing.load(Ordering::Relaxed);
    let sa_pos = f64::from_bits(data.standalone_pos_beats.load(Ordering::Relaxed));
    let rate_mode = data.params.rate_sync_mode.value();
    let phase_mode = data.params.phase_sync_mode.value();

    let transport_row = Container::new(
        Row::new()
            .push(
                Button::new(
                    t!(if sa_playing { "\u{2016}" } else { "\u{25b6}" })
                        .size(11)
                        .color(if sa_playing {
                            PALETTE.ok
                        } else {
                            PALETTE.muted
                        }),
                )
                .on_press(Message::ToggleStandalonePlay)
                .style(ether_btn_style(BtnKind::Idle))
                .padding([3, 7]),
            )
            .push(hgap(4.0))
            .push(
                Button::new(t!("\u{25a0}").size(11).color(PALETTE.muted))
                    .on_press(Message::StopStandalone)
                    .style(ether_btn_style(BtnKind::Idle))
                    .padding([3, 7]),
            )
            .push(hgap(8.0))
            .push(t!("BPM").size(9).color(PALETTE.daw_chrome_text_dim))
            .push(hgap(4.0))
            .push(
                TextInput::new("120.0", bpm_input_value)
                    .on_input(Message::SetStandaloneBpm)
                    .size(11)
                    .font(MONO_FONT)
                    .padding([3, 5])
                    .style(ether_input_style(false))
                    .width(Length::Fixed(52.0)),
            )
            .push(hgap(6.0))
            .push(
                Button::new(t!("Tap").size(10).color(PALETTE.accent))
                    .on_press(Message::TapTempo)
                    .style(ether_btn_style(BtnKind::Idle))
                    .padding([3, 7]),
            )
            .push(Space::new().width(Length::Fill))
            .push(
                t!(format!("\u{25ce} {:.2}", sa_pos))
                    .size(9)
                    .font(MONO_FONT)
                    .color(PALETTE.daw_chrome_text_dim),
            )
            .align_y(Alignment::Center),
    )
    .padding([4, 10])
    .width(Length::Fill)
    .style(daw_panel_style);

    // RATE / PHASE sync mode chips: interactive (sync_btn/force_icon_btn).
    let rate_chip: Element<'_, Message> = Row::new()
        .push(
            t!("rate_sync_mode")
                .size(9)
                .color(PALETTE.daw_chrome_text_dim),
        )
        .push(hgap(4.0))
        .push(sync_btn(
            "Man",
            rate_mode == SyncMode::Manual,
            Message::SetRateSyncMode(SyncMode::Manual),
        ))
        .push(sync_btn(
            "BPM",
            rate_mode == SyncMode::OnChange,
            Message::SetRateSyncMode(SyncMode::OnChange),
        ))
        .push(sync_btn(
            "Con",
            rate_mode == SyncMode::Continuous,
            Message::SetRateSyncMode(SyncMode::Continuous),
        ))
        .push(force_icon_btn(Message::ForceRateSync))
        .spacing(2)
        .align_y(Alignment::Center)
        .into();

    let phase_chip: Element<'_, Message> = Row::new()
        .push(
            t!("phase_sync_mode")
                .size(9)
                .color(PALETTE.daw_chrome_text_dim),
        )
        .push(hgap(4.0))
        .push(sync_btn(
            "Man",
            phase_mode == SyncMode::Manual,
            Message::SetPhaseSyncMode(SyncMode::Manual),
        ))
        .push(sync_btn(
            "BPM",
            phase_mode == SyncMode::OnChange,
            Message::SetPhaseSyncMode(SyncMode::OnChange),
        ))
        .push(sync_btn(
            "Con",
            phase_mode == SyncMode::Continuous,
            Message::SetPhaseSyncMode(SyncMode::Continuous),
        ))
        .push(force_icon_btn(Message::ForcePhaseSync))
        .spacing(2)
        .align_y(Alignment::Center)
        .into();

    // PARAMETERS IN: automatable params the DAW can write to the plugin.
    // Compound mode selectors (rate/phase + force) get one row each;
    // momentary trigger / toggle chips follow at 4 per row, built from this
    // table — adding a param here is the only change a new chip needs.
    let params_in_compound = vec![rate_chip, phase_chip];
    let all_slots_on = data.params.all_slots.value();
    let auto_reconnect_on = data.params.auto_reconnect.value();
    let trigger_specs: [(&'static str, Message, bool); 5] = [
        ("connect_to_last", Message::Connect, false),
        ("disconnect", Message::Disconnect, false),
        ("audit_slots", Message::QuerySlots, false),
        ("all_slots", Message::ToggleAutoSlots, !all_slots_on),
        (
            "auto_reconnect",
            Message::ToggleAutoReconnect,
            !auto_reconnect_on,
        ),
    ];
    let params_in_triggers: Vec<Element<'_, Message>> = trigger_specs
        .into_iter()
        .map(|(label, msg, dimmed)| daw_trigger_chip(label, msg, dimmed))
        .collect();

    // PARAMETERS OUT: read-only status the plugin writes back to the DAW.
    let sync_status = data.params.sync_status.value();
    let hardware_bpm = data.params.hardware_bpm.value();
    let compatible_slot_count = data.params.compatible_slot_count.value();
    let phase_reset_pending = data.params.phase_reset_pending.value();
    let midi_bridge_connected = data.params.midi_bridge_connected.value();
    let params_out: Vec<Element<'_, Message>> = vec![
        daw_indicator_chip("is_connected", connected),
        daw_indicator_chip("is_matched", in_sync),
        daw_value_chip("sync_status", sync_status_label(sync_status)),
        daw_indicator_chip("phase_reset_pending", phase_reset_pending),
        daw_value_chip("hardware_bpm", format!("{:.2}", hardware_bpm)),
        daw_value_chip(
            "compatible_slot_count",
            format!("{}", compatible_slot_count),
        ),
        daw_indicator_chip("midi_bridge_connected", midi_bridge_connected),
    ];

    let footer = Container::new(
        Column::new()
            .push(
                t!("\u{25B6} PARAMETERS IN")
                    .size(9)
                    .color(PALETTE.daw_chrome_border),
            )
            .push(vgap(4.0))
            .push(wrap_rows(params_in_compound, 1))
            .push(vgap(3.0))
            .push(wrap_rows(params_in_triggers, 4))
            .push(vgap(6.0))
            .push(
                t!("\u{25B6} PARAMETERS OUT")
                    .size(9)
                    .color(PALETTE.daw_chrome_border),
            )
            .push(vgap(4.0))
            .push(wrap_rows(params_out, 4))
            .padding([5, 6])
            .spacing(2)
            .width(Length::Fill),
    )
    .width(Length::Fill)
    .style(daw_panel_style);

    // The framed 360×280 box contains *exactly* what a real VST3 host
    // renders, so the frame's border is the one true seam between "what the
    // plugin draws" and "DAW chrome we built around it for standalone test".
    let framed_plugin = Container::new(inner)
        .width(Length::Fixed(360.0))
        .height(Length::Fixed(280.0))
        .padding(PLUGIN_FRAME_PAD)
        .style(plugin_frame_style);

    // Dimension-ruler overlay: rulers sized to the frame's exact edges
    // (360 / 280) so they double as a visual cross-check that the box really
    // does render at true VST3 dimensions.  Blank spacers mirror the ruler
    // gutters on the opposite edges so the framed box sits dead-center.
    const RULER_GUTTER: f32 = 40.0;
    let ruler_row_h = || {
        Row::new()
            .push(Space::new().width(RULER_GUTTER).height(1.0))
            .push(hgap(4.0))
            .push(dim_ruler_h(360.0, "360px".to_string()))
            .push(hgap(4.0))
            .push(Space::new().width(RULER_GUTTER).height(1.0))
    };

    let dimensioned_frame = Column::new()
        .push(ruler_row_h())
        .push(vgap(4.0))
        .push(
            Row::new()
                .push(dim_ruler_v(280.0, "280px".to_string()))
                .push(hgap(4.0))
                .push(framed_plugin)
                .push(hgap(4.0))
                .push(dim_ruler_v(280.0, "280px".to_string()))
                .align_y(Alignment::Center),
        )
        .push(vgap(4.0))
        .push(ruler_row_h());

    Container::new(
        Column::new()
            .push(transport_row)
            .push(Container::new(dimensioned_frame).center(Length::Fill))
            .push(footer)
            .height(Length::Fill),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .style(daw_chrome_style)
    .into()
}

/// Toggle one FX type filter BoolParam via ParamSetter (bit 0–6).
fn toggle_fx_filter_param(setter: &ParamSetter, params: &EtherTapParams, bit: u8) {
    macro_rules! toggle {
        ($field:ident) => {{
            let next = !params.$field.value();
            setter.begin_set_parameter(&params.$field);
            setter.set_parameter(&params.$field, next);
            setter.end_set_parameter(&params.$field);
        }};
    }
    match bit {
        0 => toggle!(fx_filter_dly),
        1 => toggle!(fx_filter_3tap),
        2 => toggle!(fx_filter_4tap),
        3 => toggle!(fx_filter_drv),
        4 => toggle!(fx_filter_dcr),
        5 => toggle!(fx_filter_dfl),
        6 => toggle!(fx_filter_modd),
        _ => {}
    }
}

/// Compact radio-style sync mode button (Man / BPM / Cont).
fn sync_btn<'a>(label: &'static str, selected: bool, msg: Message) -> Button<'a, Message> {
    Button::new(Container::new(t!(label).size(8).color(if selected {
        PALETTE.selected_text
    } else {
        PALETTE.muted
    })))
    .on_press(msg)
    .style(ether_btn_style(if selected {
        BtnKind::Active
    } else {
        BtnKind::Idle
    }))
    .padding([3, 6])
}

/// Bolt-only force-sync button (no text label).
fn force_icon_btn<'a>(msg: Message) -> Button<'a, Message> {
    Button::new(
        t!(icon::BOLT)
            .size(9)
            .font(SOLAR_BOLD)
            .color(PALETTE.accent),
    )
    .on_press(msg)
    .style(ether_btn_style(BtnKind::Force))
    .padding([3, 6])
}

/// Momentary trigger button for the DAW parameters-in footer.
/// `dimmed` = legacy/secondary params rendered in dim chrome text.
#[cfg(feature = "standalone")]
fn daw_trigger_chip<'a>(label: &'static str, msg: Message, dimmed: bool) -> Element<'a, Message> {
    let color = if dimmed {
        PALETTE.daw_chrome_text_dim
    } else {
        PALETTE.daw_chrome_text
    };
    Button::new(t!(label).size(9).color(color))
        .on_press(msg)
        .style(ether_btn_style(BtnKind::Idle))
        .padding([3, 6])
        .into()
}

/// Read-only indicator LED for the DAW parameters-out footer.
#[cfg(feature = "standalone")]
fn daw_indicator_chip<'a>(label: &'static str, on: bool) -> Element<'a, Message> {
    let (dot, color) = if on {
        ("●", PALETTE.ok)
    } else {
        ("○", PALETTE.err)
    };
    Row::new()
        .push(t!(dot).size(9).color(color))
        .push(hgap(3.0))
        .push(t!(label).size(9).color(PALETTE.daw_chrome_text_dim))
        .align_y(Alignment::Center)
        .into()
}

/// Read-only label=value chip for the DAW parameters-out footer — for params
/// whose host-visible state isn't a simple on/off LED (`sync_status`,
/// `hardware_bpm`, `compatible_slot_count`).
#[cfg(feature = "standalone")]
fn daw_value_chip<'a>(label: &'static str, value: String) -> Element<'a, Message> {
    Row::new()
        .push(t!(label).size(9).color(PALETTE.daw_chrome_text_dim))
        .push(hgap(3.0))
        .push(t!(value).size(9).color(PALETTE.accent))
        .align_y(Alignment::Center)
        .into()
}

/// Maps `SyncStatus` to its DAW-shell footer label.
#[cfg(feature = "standalone")]
fn sync_status_label(status: SyncStatus) -> String {
    match status {
        SyncStatus::Offline => "offline".to_string(),
        SyncStatus::Connected => "connected".to_string(),
        SyncStatus::Syncing => "syncing".to_string(),
        SyncStatus::Synced => "synced".to_string(),
    }
}

/// Footer-scoped wrap/grid: chunks `items` into a `Column` of `Row`s, `per_row`
/// items each (last row may be shorter). Count-driven so the standalone footer
/// self-adjusts as params are added/removed — no hand-stacked layout to edit.
/// Scoped to this footer (non-goal: no general-purpose layout component).
#[cfg(feature = "standalone")]
fn wrap_rows<'a>(items: Vec<Element<'a, Message>>, per_row: usize) -> Column<'a, Message> {
    let mut rows = Column::new().spacing(4);
    let mut chunk = Row::new().spacing(8);
    let mut count = 0;

    for item in items {
        chunk = chunk.push(item);
        count += 1;
        if count == per_row {
            rows = rows.push(chunk);
            chunk = Row::new().spacing(8);
            count = 0;
        }
    }
    if count > 0 {
        rows = rows.push(chunk);
    }

    rows
}

/// Horizontal dimension ruler — `─── 360px ───`, spanning exactly `width`
/// units so it lines up with the framed VST box's edge. Drawn in the DAW
/// shell above the box to surface the host-rendered plugin's true pixel
/// dimensions ("more data on the actual VST" — not guessable from the
/// screenshot alone).
#[cfg(feature = "standalone")]
fn dim_ruler_h<'a>(width: f32, label: String) -> Element<'a, Message> {
    let line = || {
        Container::new(Space::new().width(Length::Fill).height(1.0))
            .width(Length::Fill)
            .style(dim_line_style)
    };
    Row::new()
        .push(line())
        .push(hgap(4.0))
        .push(t!(label).size(8).color(PALETTE.daw_chrome_border))
        .push(hgap(4.0))
        .push(line())
        .width(Length::Fixed(width))
        .align_y(Alignment::Center)
        .into()
}

/// Vertical counterpart to [`dim_ruler_h`] — spans `height` units alongside
/// the framed box. Label stays upright (no text rotation in this iced API).
#[cfg(feature = "standalone")]
fn dim_ruler_v<'a>(height: f32, label: String) -> Element<'a, Message> {
    let line = || {
        Container::new(Space::new().width(1.0).height(Length::Fill))
            .height(Length::Fill)
            .style(dim_line_style)
    };
    Column::new()
        .push(line())
        .push(vgap(4.0))
        .push(t!(label).size(8).color(PALETTE.daw_chrome_border))
        .push(vgap(4.0))
        .push(line())
        .width(Length::Fixed(40.0))
        .height(Length::Fixed(height))
        .align_x(Alignment::Center)
        .into()
}

// ─── Style utility ────────────────────────────────────────────────────────────

fn lighten(style: button::Style, delta: f32) -> button::Style {
    button::Style {
        background: style.background.map(|b| match b {
            Background::Color(c) => Background::Color(Color {
                r: (c.r + delta).clamp(0.0, 1.0),
                g: (c.g + delta).clamp(0.0, 1.0),
                b: (c.b + delta).clamp(0.0, 1.0),
                a: c.a,
            }),
            other => other,
        }),
        ..style
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Finding 2 (checkpoint 2, iteration 2): the MIDI clock worker's
    // auto-connect pick must be observable from the editor's own read path,
    // not just from the worker's internal field — otherwise the single-device
    // picker silently stops reflecting "GUI reflects the worker's auto-pick"
    // once the persisted field moved from a single value to a JSON list.
    #[test]
    fn current_out_device_display_prefers_live_autopick_over_persisted_field() {
        let autopick = Mutex::new(Some("Auto-Picked Port".to_string()));
        let targets = vec![crate::midi_watcher::MidiTargetDescriptor {
            name: "Persisted Port".to_string(),
            stable_id: None,
        }];
        let json = serde_json::to_string(&targets).unwrap();

        assert_eq!(
            current_out_device_display(&autopick, &json),
            Some("Auto-Picked Port".to_string()),
            "a live worker auto-pick must override the persisted field's display"
        );
    }

    #[test]
    fn current_out_device_display_falls_back_to_persisted_field_when_no_autopick() {
        let autopick = Mutex::new(None);
        let targets = vec![crate::midi_watcher::MidiTargetDescriptor {
            name: "Persisted Port".to_string(),
            stable_id: None,
        }];
        let json = serde_json::to_string(&targets).unwrap();

        assert_eq!(
            current_out_device_display(&autopick, &json),
            Some("Persisted Port".to_string())
        );
    }

    #[test]
    fn current_out_device_display_none_when_neither_set() {
        let autopick = Mutex::new(None);
        assert_eq!(current_out_device_display(&autopick, "[]"), None);
    }

    // ── classify_target_row_state (Checkpoint 6) ────────────────────────────

    fn status(
        name: &str,
        state: crate::midi_clock::TargetLiveState,
    ) -> crate::midi_clock::TargetStatus {
        crate::midi_clock::TargetStatus {
            descriptor: crate::midi_watcher::MidiTargetDescriptor {
                name: name.to_string(),
                stable_id: None,
            },
            state,
        }
    }

    #[test]
    fn classify_target_row_state_connected() {
        let target = desc("Target A");
        let statuses = vec![status(
            "Target A",
            crate::midi_clock::TargetLiveState::Connected,
        )];
        assert_eq!(
            classify_target_row_state(&target, &statuses),
            TargetRowState::Connected
        );
    }

    #[test]
    fn classify_target_row_state_connecting() {
        let target = desc("Target A");
        let statuses = vec![status(
            "Target A",
            crate::midi_clock::TargetLiveState::Connecting,
        )];
        assert_eq!(
            classify_target_row_state(&target, &statuses),
            TargetRowState::Connecting
        );
    }

    #[test]
    fn classify_target_row_state_absent() {
        let target = desc("Target A");
        let statuses = vec![status(
            "Target A",
            crate::midi_clock::TargetLiveState::Absent,
        )];
        assert_eq!(
            classify_target_row_state(&target, &statuses),
            TargetRowState::Absent
        );
    }

    /// Suppressed must classify distinctly from Absent — the row rendering
    /// depends on this to offer a reconnect action only for a user-initiated
    /// disconnect, not for a genuinely absent device.
    #[test]
    fn classify_target_row_state_suppressed() {
        let target = desc("Target A");
        let statuses = vec![status(
            "Target A",
            crate::midi_clock::TargetLiveState::Suppressed,
        )];
        assert_eq!(
            classify_target_row_state(&target, &statuses),
            TargetRowState::Suppressed
        );
    }

    #[test]
    fn classify_target_row_state_no_match_falls_back_to_absent() {
        // Row not yet reported by the worker (e.g. an add pushed via
        // device_change_tx but not yet processed) — must degrade to Absent,
        // not panic or show a stale/wrong state.
        let target = desc("Target Z");
        let statuses = vec![status(
            "Target A",
            crate::midi_clock::TargetLiveState::Connected,
        )];
        assert_eq!(
            classify_target_row_state(&target, &statuses),
            TargetRowState::Absent
        );
    }

    #[test]
    fn classify_target_row_state_non_primary_row_reflects_its_own_real_status() {
        // Checkpoint 6's core fix: a non-primary (index-1+) row must reflect
        // its OWN real connected state, not fall back to Absent just because
        // it isn't index 0 — this is what Checkpoint 4a's now-removed
        // `is_primary_display` special-case used to get wrong.
        let non_primary_target = desc("Target B");
        let statuses = vec![
            status("Target A", crate::midi_clock::TargetLiveState::Connected),
            status("Target B", crate::midi_clock::TargetLiveState::Connected),
        ];
        assert_eq!(
            classify_target_row_state(&non_primary_target, &statuses),
            TargetRowState::Connected,
            "a non-primary row must show its own real Connected state"
        );
    }

    // ── passthrough_primary_name (Checkpoint 4a) ───────────────────────────

    fn desc(name: &str) -> crate::midi_watcher::MidiTargetDescriptor {
        crate::midi_watcher::MidiTargetDescriptor {
            name: name.to_string(),
            stable_id: None,
        }
    }

    #[test]
    fn passthrough_primary_name_first_hardware_entry() {
        let targets = vec![desc("Hardware A"), desc("Hardware B")];
        assert_eq!(passthrough_primary_name(&targets, &[]), Some("Hardware A"));
    }

    #[test]
    fn passthrough_primary_name_skips_leading_loopback_entries() {
        let targets = vec![desc("Loopback A"), desc("Hardware B")];
        let loopback_names = vec!["Loopback A".to_string()];
        assert_eq!(
            passthrough_primary_name(&targets, &loopback_names),
            Some("Hardware B")
        );
    }

    #[test]
    fn passthrough_primary_name_none_when_all_loopback() {
        let targets = vec![desc("Loopback A"), desc("Loopback B")];
        let loopback_names = vec!["Loopback A".to_string(), "Loopback B".to_string()];
        assert_eq!(passthrough_primary_name(&targets, &loopback_names), None);
    }

    #[test]
    fn passthrough_primary_name_none_when_empty() {
        assert_eq!(passthrough_primary_name(&[], &[]), None);
    }

    // ── truncate_device_name ─────────────────────────────────────────────

    #[test]
    fn truncate_device_name_passes_short_name_through_unchanged() {
        assert_eq!(truncate_device_name("Short", 20), "Short");
    }

    #[test]
    fn truncate_device_name_at_exactly_the_budget_is_unchanged() {
        let name = "12345678901234567890"; // exactly 20 chars
        assert_eq!(truncate_device_name(name, 20), name);
    }

    #[test]
    fn truncate_device_name_over_budget_gets_ellipsis() {
        let name = "EtherTap Very Long Hardware Device Name";
        let truncated = truncate_device_name(name, 20);
        assert_eq!(truncated.chars().count(), 20);
        assert!(truncated.ends_with('\u{2026}'));
        assert!(name.starts_with(truncated.trim_end_matches('\u{2026}')));
    }

    #[test]
    fn truncate_device_name_never_splits_a_multibyte_char() {
        // Each "é" is 2 bytes in UTF-8 — a byte-index truncation would panic
        // or produce invalid UTF-8 if it landed mid-character.
        let name = "éééééééééééééééééééééééé";
        let truncated = truncate_device_name(name, 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(truncated.ends_with('\u{2026}'));
    }

    // ── classify_available_devices (Checkpoint 4a) ─────────────────────────

    /// Collects `new_devices`' names for assertion convenience — the return
    /// type is now `Vec<&MidiTargetDescriptor>` (Checkpoint 7), not
    /// `Vec<&str>`, so tests can also assert on `stable_id`.
    fn names_of<'a>(devices: &[&'a crate::midi_watcher::MidiTargetDescriptor]) -> Vec<&'a str> {
        devices.iter().map(|d| d.name.as_str()).collect()
    }

    #[test]
    fn classify_available_devices_excludes_already_targeted() {
        let live = vec![desc("A"), desc("B")];
        let targeted = vec!["A".to_string()];
        let (recently_used, new_devices) = classify_available_devices(&live, &targeted, &[]);
        assert!(recently_used.is_empty());
        assert_eq!(names_of(&new_devices), vec!["B"]);
    }

    #[test]
    fn classify_available_devices_splits_history_vs_new() {
        let live = vec![desc("A"), desc("B"), desc("C")];
        let targeted = vec![];
        let history = vec!["B".to_string()];
        let (recently_used, new_devices) = classify_available_devices(&live, &targeted, &history);
        assert_eq!(names_of(&recently_used), vec!["B"]);
        assert_eq!(names_of(&new_devices), vec!["A", "C"]);
    }

    #[test]
    fn classify_available_devices_empty_history_puts_everything_in_new() {
        let live = vec![desc("A"), desc("B")];
        let (recently_used, new_devices) = classify_available_devices(&live, &[], &[]);
        assert!(recently_used.is_empty());
        assert_eq!(names_of(&new_devices), vec!["A", "B"]);
    }

    /// Checkpoint 7 success criterion (editor side): a live-scanned macOS
    /// hardware descriptor's `stable_id` must survive `classify_available_devices`
    /// into the "new" bucket — not just its name — so `AddMidiTarget` can
    /// carry it into the persisted target list.
    #[test]
    fn classify_available_devices_new_bucket_preserves_stable_id() {
        let live = vec![crate::midi_watcher::MidiTargetDescriptor {
            name: "Hardware With Id".to_string(),
            stable_id: Some(42),
        }];
        let (_, new_devices) = classify_available_devices(&live, &[], &[]);
        assert_eq!(
            new_devices[0].stable_id,
            Some(42),
            "new_devices must carry the live descriptor's stable_id, not just its name"
        );
    }

    /// Recently-used devices need a working add action too (the RECENTLY USED
    /// bucket was previously name-only and rendered as inert text — a device
    /// already in history could never be manually re-added). The fix carries
    /// the full descriptor, same as `new_devices`.
    #[test]
    fn classify_available_devices_recently_used_bucket_preserves_stable_id() {
        let live = vec![crate::midi_watcher::MidiTargetDescriptor {
            name: "Hardware With Id".to_string(),
            stable_id: Some(7),
        }];
        let history = vec!["Hardware With Id".to_string()];
        let (recently_used, _) = classify_available_devices(&live, &[], &history);
        assert_eq!(
            recently_used[0].stable_id,
            Some(7),
            "recently_used must carry the live descriptor's stable_id so it can be re-added"
        );
    }

    // ── add/remove/reorder target-list mutation helpers (Checkpoint 4b) ────

    fn td(name: &str) -> crate::midi_watcher::MidiTargetDescriptor {
        crate::midi_watcher::MidiTargetDescriptor {
            name: name.to_string(),
            stable_id: None,
        }
    }

    #[test]
    fn add_target_appends_to_end_with_no_stable_id() {
        let targets = vec![td("A")];
        let result = add_target(targets, td("B"));
        assert_eq!(result.len(), 2);
        assert_eq!(result[1].name, "B");
        assert_eq!(result[1].stable_id, None);
    }

    #[test]
    fn add_target_on_empty_list_becomes_sole_entry() {
        let result = add_target(Vec::new(), td("A"));
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "A");
    }

    /// Checkpoint 7: `add_target` must carry a live descriptor's `stable_id`
    /// straight through into the target list — no re-wrap into
    /// `stable_id: None`.
    #[test]
    fn add_target_preserves_stable_id_from_live_descriptor() {
        let result = add_target(
            Vec::new(),
            crate::midi_watcher::MidiTargetDescriptor {
                name: "Hardware With Id".to_string(),
                stable_id: Some(7),
            },
        );
        assert_eq!(result[0].stable_id, Some(7));
    }

    #[test]
    fn remove_target_drops_the_indexed_entry_and_shifts_the_rest() {
        let targets = vec![td("A"), td("B"), td("C")];
        let result = remove_target(targets, 1);
        assert_eq!(
            result.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["A", "C"]
        );
    }

    #[test]
    fn remove_target_out_of_range_index_is_a_no_op() {
        let targets = vec![td("A"), td("B")];
        let result = remove_target(targets, 5);
        assert_eq!(
            result.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["A", "B"]
        );
    }

    #[test]
    fn move_target_up_swaps_with_predecessor() {
        let targets = vec![td("A"), td("B"), td("C")];
        let result = move_target_up(targets, 1);
        assert_eq!(
            result.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["B", "A", "C"]
        );
    }

    #[test]
    fn move_target_up_at_index_zero_is_a_no_op() {
        let targets = vec![td("A"), td("B")];
        let result = move_target_up(targets, 0);
        assert_eq!(
            result.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["A", "B"]
        );
    }

    #[test]
    fn move_target_up_changes_passthrough_primary() {
        // Direct verification of the spec's success criterion: reordering
        // the list changes which entry is position 0 (passthrough-primary),
        // re-derived by `passthrough_primary_name` from the reordered list.
        let targets = vec![td("Hardware A"), td("Hardware B")];
        assert_eq!(passthrough_primary_name(&targets, &[]), Some("Hardware A"));
        let reordered = move_target_up(targets, 1);
        assert_eq!(
            passthrough_primary_name(&reordered, &[]),
            Some("Hardware B"),
            "moving the second entry to position 0 must flip the passthrough-primary badge"
        );
    }

    #[test]
    fn move_target_down_swaps_with_successor() {
        let targets = vec![td("A"), td("B"), td("C")];
        let result = move_target_down(targets, 0);
        assert_eq!(
            result.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["B", "A", "C"]
        );
    }

    #[test]
    fn move_target_down_at_last_index_is_a_no_op() {
        let targets = vec![td("A"), td("B")];
        let result = move_target_down(targets, 1);
        assert_eq!(
            result.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["A", "B"]
        );
    }

    // format_jitter_us must never render past its documented 7-char budget,
    // regardless of how pathological the input (the mock/dummy MIDI backend
    // used in testing can emit 6-digit µs jitter that the real formatter
    // used to render as an unbounded 5-6 digit string, wrapping/clipping the
    // MIDI stats row past the 360px plugin frame).
    #[test]
    fn format_jitter_us_stays_within_width_budget() {
        for us in [
            0u32, 1, 128, 9_999, 10_000, 50_000, 99_499, 99_500, 250_000, 999_999,
        ] {
            let s = format_jitter_us(us);
            assert!(
                s.chars().count() <= 7,
                "format_jitter_us({us}) = {s:?} ({} chars) exceeds 7-char budget",
                s.chars().count()
            );
        }
    }

    #[test]
    fn format_jitter_us_uses_expected_tiers() {
        assert_eq!(format_jitter_us(0), "   0\u{b5}s");
        assert_eq!(format_jitter_us(507), " 507\u{b5}s");
        assert_eq!(format_jitter_us(9_999), "9999\u{b5}s");
        assert_eq!(format_jitter_us(10_281), "10.3ms");
        assert_eq!(format_jitter_us(100_000), ">99ms");
        assert_eq!(format_jitter_us(999_999), ">99ms");
    }

    // format_avg_ms must never render past its documented 5-char budget even
    // for pathological (dummy-backend) input intervals.
    #[test]
    fn format_avg_ms_stays_within_width_budget() {
        for ms in [0.0f32, 8.3, 20.9, 999.9, 1_000.0, 171_900.0] {
            let s = format_avg_ms(ms);
            assert!(
                s.chars().count() <= 5,
                "format_avg_ms({ms}) = {s:?} ({} chars) exceeds 5-char budget",
                s.chars().count()
            );
        }
    }

    #[test]
    fn format_avg_ms_uses_expected_tiers() {
        assert_eq!(format_avg_ms(20.9), " 20.9");
        assert_eq!(format_avg_ms(999.9), "999.9");
        assert_eq!(format_avg_ms(1_000.0), " >999");
        assert_eq!(format_avg_ms(171_900.0), " >999");
    }
}
