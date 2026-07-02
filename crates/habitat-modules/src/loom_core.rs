//! `loom_core` — the WITNESS module of the LOOM control-plane cockpit.
//!
//! Renders TIERWRIGHT routing verdicts, loom law-check status, hopf campaign fibers
//! (shared medium with `fiber_cockpit`), engine health, and a dispatch-proposal
//! queue — all from ONE read-only aggregator, `bin/loom-core-snapshot`, polled as a
//! [`CommandSource`] on the `loom_snapshot` tag. Design contract:
//! `ai_docs/plugin-plans/TRIAD_LOOM_CORE_SPEC_S1009146.md` §5-§8 +
//! `TRIAD_LOOM_CORE_SCHEMATICS_S1009146.md` (LC-S1/LC-S4/LC-B).
//!
//! # Panes (tabbed, `'p'` cycles)
//!
//! | Pane | Content |
//! |------|---------|
//! | ROUTES | `kernel` status (`up`/`degraded`/`modules`/`registry_rows`) + `recent_routes` |
//! | LAW | `law` — contract/receipt/policy check status + `checked_at` |
//! | FIBERS | `fibers.campaigns` + `leases` (shared coordination medium, mirrors `fiber_cockpit`'s browse view) |
//! | ENGINES | `engines` (WFE/WFE2/LCM) + `arming` (render-only, set/not-set) |
//! | QUEUE | `queue` — dispatch proposals; `tier_verdict` empty/unknown renders `[?] approve-blocked` |
//!
//! # Boundary (witness, never actor)
//!
//! This module performs ZERO writes to any substrate — it only renders what the
//! read-only helper observed. Two pipe names are structurally refused at the host
//! layer (`habitat-plugin::main::pipe()`), never reaching this module:
//! [`LOOM_DISPATCH_PIPE`] / [`LOOM_PROPOSE_PIPE`] always NACK with
//! [`LOOM_DISPATCH_NACK`] / [`LOOM_PROPOSE_NACK`] (exact strings — host-testable
//! here so the plugin binary and this module can never drift on the reply text).
//! ORAC (`:8133`) is never consulted anywhere in this module (BUG-009 isolation,
//! LC-B2) — a mechanical grep gate over this file enforces both the write-verb
//! boundary and the ORAC absence, so neither is re-litigated as an in-source test
//! (a literal forbidden-string list would match itself; see `bug-hunt-swarm`
//! precedent in `fiber_cockpit.rs`).
//!
//! # Failure posture
//!
//! Every wire field is `#[serde(default)]` (drift-tolerant). A malformed snapshot
//! payload is never applied — the last good snapshot is retained and a dim
//! parse-error line renders instead of panicking. Ingestion-time caps
//! (`*_INGEST_CAP` constants) bound memory even if a rogue helper returns an
//! unbounded array; render-time caps (`*_RENDER_*` constants) match the design
//! contract's `≤5/≤32`, `≤16`, `≤8`, `≤10` figures.
//!
//! # Config keys (host-tested, not yet host-wired — see `configure()` doc)
//!
//! The design contract names three config keys: `loom_poll`, `loom_helper`,
//! `loom_panes`. [`LoomCore::configure`] implements and unit-tests all three
//! against the same clamp window `ModuleConfig` uses
//! (`POLL_INTERVAL_MIN_SECS`/`POLL_INTERVAL_MAX_SECS`), but this build's lease is
//! scoped to this file plus a two-line `habitat-plugin` registration/pipe edit —
//! wiring `configure()` into the live `habitat-plugin::main::load()` `BTreeMap` is a
//! documented follow-up (see the function doc for why). [`HabitatModule::init`]
//! reuses the existing `ModuleConfig::kernel_poll` field (same 5.0s default,
//! same TIERWRIGHT-kernel-adjacent semantics as `orchestrator_kernel`) for the
//! live self-poll cadence today.

use habitat_core::config::{ModuleConfig, POLL_INTERVAL_MAX_SECS, POLL_INTERVAL_MIN_SECS};
use habitat_core::events::{EventCategory, HabitatEvent};
use habitat_core::module::{CommandSource, DataSource, HabitatModule};
use habitat_core::render::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;

// ── pipe contract (host-testable NACK consts, S1009146 §7) ─────────────────────

/// Pipe name that a dispatch proposer might target — always `NACKed`. The plugin
/// never dispatches; execution rides `just loom-dispatch` (dry-run default)
/// outside the WASM boundary.
pub const LOOM_DISPATCH_PIPE: &str = "loom-dispatch";
/// Pipe name that a proposal-append attempt might target — always `NACKed`. `P0`
/// ships no queue-write path from the plugin; `bin/loom-propose` is the
/// documented CLI for proposal creation (P1+).
pub const LOOM_PROPOSE_PIPE: &str = "loom-propose";
/// Exact NACK reply for [`LOOM_DISPATCH_PIPE`]. `habitat-plugin::main` replies
/// with this literal string via `cli_pipe_output` — never a JSON envelope, never
/// paraphrased — so operator scripts can match on it verbatim.
pub const LOOM_DISPATCH_NACK: &str =
    "NACK use: just loom-dispatch (dry-run default) — witness never dispatches";
/// Exact NACK reply for [`LOOM_PROPOSE_PIPE`].
pub const LOOM_PROPOSE_NACK: &str =
    "NACK use: bin/loom-propose — proposals are inert KV until armed approval";

// ── module identity / feed constants ────────────────────────────────────────────

/// `BridgeData`/`CommandSource` tag the snapshot arrives under.
const SNAPSHOT_TAG: &str = "loom_snapshot";
/// Absolute path to the read-only aggregator (`run_command` execs argv directly —
/// no shell, no `$PATH`/`~` expansion, so the path must be absolute).
const SNAPSHOT_HELPER: &str = "/home/louranicas/claude-code-workspace/bin/loom-core-snapshot";
/// Default self-poll cadence in seconds (design contract §10 default).
const DEFAULT_LOOM_POLL_SECS: f64 = 5.0;
/// `id()`/`version()` string.
const MODULE_VERSION: &str = "0.1.0";

// ── caps (ingestion = defensive DoS backstop; render = design-contract figures) ─

/// Defensive ingestion cap for `kernel.recent_routes` (design contract caps the
/// *source* at 32; this backstop tolerates a misbehaving helper without
/// unbounded memory growth before the render cap trims further).
const ROUTES_INGEST_CAP: usize = 64;
/// Render cap for `ROUTES` pane, compact (not expanded).
const ROUTES_RENDER_COMPACT: usize = 5;
/// Render cap for `ROUTES` pane, expanded (matches contract "of ≤32").
const ROUTES_RENDER_FULL: usize = 32;
/// Defensive ingestion cap for `fibers.campaigns`.
const CAMPAIGNS_INGEST_CAP: usize = 128;
/// Render cap for `FIBERS` pane campaigns (contract: "campaigns ≤16").
const CAMPAIGNS_RENDER_CAP: usize = 16;
/// Defensive ingestion cap for `leases`.
const LEASES_INGEST_CAP: usize = 64;
/// Render cap for the leases table inside `FIBERS` pane (contract: "leases ≤8").
const LEASES_RENDER_CAP: usize = 8;
/// Defensive ingestion cap for `queue`.
const QUEUE_INGEST_CAP: usize = 256;
/// Render cap for `QUEUE` pane (contract: "queue ≤10 with +N more").
const QUEUE_RENDER_CAP: usize = 10;
/// Defensive ingestion cap for `arming`.
const ARMING_INGEST_CAP: usize = 64;
/// Render cap for arming rows inside `ENGINES` pane, compact.
const ARMING_RENDER_COMPACT: usize = 3;
/// Render cap for arming rows inside `ENGINES` pane, expanded.
const ARMING_RENDER_FULL: usize = 16;

// ── wire types (v1 shape, every field `#[serde(default)]`) ──────────────────────

/// One entry in `kernel.recent_routes` — an H3 audit-tail row. `hash` is an
/// FNV-64 hex digest, never raw task text (design contract §5/§8).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct RouteRow {
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub floor: String,
    #[serde(default)]
    pub ts: u64,
}

/// TIERWRIGHT `:8201` kernel status as observed by the snapshot helper.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct KernelStatus {
    #[serde(default)]
    pub up: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub modules: u32,
    #[serde(default)]
    pub registry_rows: u32,
    #[serde(default)]
    pub recent_routes: Vec<RouteRow>,
    #[serde(default)]
    pub degraded: bool,
}

/// Loom-law check status (`bin/loom-contract`/`receipt`/`policy`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct LawStatus {
    #[serde(default)]
    pub contract: String,
    #[serde(default)]
    pub receipt: String,
    #[serde(default)]
    pub policy: String,
    #[serde(default)]
    pub checked_at: u64,
}

/// One hopf campaign summary (aggregate counts only — `loom_core` does not carry
/// the full fiber-node tree `fiber_cockpit` does; it witnesses the same medium at
/// a coarser grain).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct CampaignSummary {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub nodes: u32,
    #[serde(default)]
    pub root_ts: u64,
}

/// The `fibers` section of the snapshot: campaign summaries plus an
/// upstream-truncation flag (the helper's own enumeration limit, distinct from
/// this module's render cap).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct FiberSection {
    #[serde(default)]
    pub campaigns: Vec<CampaignSummary>,
    #[serde(default)]
    pub truncated: bool,
}

/// One kv-lease row (render-only — mirrors `fiber_cockpit::LeaseRow`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct LoomLeaseRow {
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub ttl_remaining: i64,
    #[serde(default)]
    pub expired: bool,
}

/// One factory arming-key state. Per the design contract, only `set`/`not-set`
/// is ever rendered from `value` — the raw value string never reaches the pane.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ArmingRow {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
}

/// Engine health (`WFE`/`WFE2`/`LCM`) as observed by the snapshot helper.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct EngineStatus {
    #[serde(default)]
    pub wfe: bool,
    #[serde(default)]
    pub wfe2: bool,
    #[serde(default)]
    pub lcm: String,
}

/// One dispatch-proposal queue row.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct QueueRow {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub intent: String,
    #[serde(default)]
    pub tier_verdict: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub ts: u64,
}

/// The full `v1` snapshot document produced by `bin/loom-core-snapshot`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct LoomSnapshot {
    #[serde(default)]
    pub v: u32,
    #[serde(default)]
    pub ts: u64,
    #[serde(default)]
    pub kernel: KernelStatus,
    #[serde(default)]
    pub law: LawStatus,
    #[serde(default)]
    pub fibers: FiberSection,
    #[serde(default)]
    pub leases: Vec<LoomLeaseRow>,
    #[serde(default)]
    pub arming: Vec<ArmingRow>,
    #[serde(default)]
    pub engines: EngineStatus,
    #[serde(default)]
    pub queue: Vec<QueueRow>,
    #[serde(default)]
    pub errors: Vec<String>,
}

// ── pane state machine ───────────────────────────────────────────────────────────

/// The five cockpit panes, cycled by `'p'`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoomPane {
    #[default]
    Routes,
    Law,
    Fibers,
    Engines,
    Queue,
}

/// Fixed canonical pane order (used as the default `'p'`-cycle order and as the
/// tab-bar render order, regardless of any `loom_panes` restriction).
const ALL_PANES: [LoomPane; 5] = [
    LoomPane::Routes,
    LoomPane::Law,
    LoomPane::Fibers,
    LoomPane::Engines,
    LoomPane::Queue,
];

impl LoomPane {
    /// Stable index into the module's per-pane `scroll` array.
    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Routes => 0,
            Self::Law => 1,
            Self::Fibers => 2,
            Self::Engines => 3,
            Self::Queue => 4,
        }
    }

    /// Inverse of [`LoomPane::index`] (used to restore persisted view state).
    #[must_use]
    pub fn from_index(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(Self::Routes),
            1 => Some(Self::Law),
            2 => Some(Self::Fibers),
            3 => Some(Self::Engines),
            4 => Some(Self::Queue),
            _ => None,
        }
    }

    /// Tab-bar / config label (uppercase, matches the design contract's render mock).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Routes => "ROUTES",
            Self::Law => "LAW",
            Self::Fibers => "FIBERS",
            Self::Engines => "ENGINES",
            Self::Queue => "QUEUE",
        }
    }

    /// Parse a `loom_panes` list entry (case-insensitive, whitespace-trimmed).
    /// Returns `None` for any name that is not one of the five canonical panes.
    #[must_use]
    pub fn from_label(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "routes" => Some(Self::Routes),
            "law" => Some(Self::Law),
            "fibers" => Some(Self::Fibers),
            "engines" => Some(Self::Engines),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }
}

/// Non-fatal configuration warning for `loom_core`'s three module-specific config
/// keys. Mirrors the warning-machinery shape of `habitat_core::config::ConfigWarning`
/// (typed variants, never a panic) without touching the shared `ModuleConfig`
/// struct — see [`LoomCore::configure`] for the host-wiring status.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum LoomConfigWarning {
    /// `loom_poll` failed to parse as a finite number; the previous value was kept.
    PollNotNumeric { raw: String },
    /// `loom_poll` parsed but fell outside `[POLL_INTERVAL_MIN_SECS,
    /// POLL_INTERVAL_MAX_SECS]`; clamped to the boundary.
    PollClamped { requested: f64, clamped_to: f64 },
    /// `loom_helper` was not an absolute path; the default helper path was kept
    /// (never shell-expanded — `run_command` execs argv directly).
    HelperNotAbsolute { raw: String },
    /// `loom_panes` produced no recognised pane names; the default 5-pane order
    /// was kept.
    PanesEmpty { raw: String },
}

/// Clamp-and-window a scrollable list: returns `[start, end)` into a length-`len`
/// list for a `window`-sized view at scroll `offset`. `offset` is clamped
/// (saturating) so the window never runs past the list's end.
#[must_use]
fn scroll_window(len: usize, window: usize, offset: usize) -> (usize, usize) {
    if len == 0 || window == 0 {
        return (0, 0);
    }
    let window = window.min(len);
    let max_offset = len - window;
    let start = offset.min(max_offset);
    (start, start + window)
}

/// The `loom_core` module state: the last-applied snapshot plus the tabbed-pane
/// view cursor (active pane, per-pane scroll offset, expand flag).
pub struct LoomCore {
    snapshot: LoomSnapshot,
    pane: LoomPane,
    pane_order: Vec<LoomPane>,
    scroll: [usize; 5],
    expanded: bool,
    ticks_since_data: u64,
    poll_secs: f64,
    helper_argv0: String,
    parse_error: Option<String>,
}

impl LoomCore {
    /// Construct an empty cockpit (no snapshot until the first self-poll returns).
    #[must_use]
    pub fn new() -> Self {
        Self {
            snapshot: LoomSnapshot::default(),
            pane: LoomPane::Routes,
            pane_order: ALL_PANES.to_vec(),
            scroll: [0; 5],
            expanded: false,
            ticks_since_data: 0,
            poll_secs: DEFAULT_LOOM_POLL_SECS,
            helper_argv0: SNAPSHOT_HELPER.to_string(),
            parse_error: None,
        }
    }

    /// Parse `loom_core`'s three module-specific config keys from a raw plugin
    /// configuration map: `loom_poll` (seconds, clamped to the same
    /// `[POLL_INTERVAL_MIN_SECS, POLL_INTERVAL_MAX_SECS]` window `ModuleConfig`
    /// uses), `loom_helper` (absolute-path override for `argv[0]`; non-absolute
    /// values are rejected, never silently shell-expanded), and `loom_panes`
    /// (comma-separated pane names controlling the `'p'`-cycle order; unknown
    /// names are dropped, an all-unknown result falls back to the full 5-pane
    /// default order).
    ///
    /// Returns a warning for every key that fell back to a default; a missing key
    /// is not a warning (it simply keeps the constructed default), matching
    /// `ModuleConfig::from_btree`'s convention.
    ///
    /// # Deviation note (host-tested, not yet host-wired)
    /// This module's build lease is scoped to this file plus a two-line
    /// `habitat-plugin` registration/pipe edit. Wiring these keys into the live
    /// `habitat-plugin::main::load()` `BTreeMap` requires either extending the
    /// shared `ModuleConfig` struct (a different crate, outside this lease) or
    /// threading the raw config map through `HabitatDashboard::init_modules()`
    /// (a `main.rs` change beyond the two authorised edit sites, and a collision
    /// risk with sibling module-fiber leases touching the same file in the same
    /// wave). This function is therefore fully implemented and unit-tested here
    /// so wiring it in is a pure call-site change, not a design gap.
    #[must_use]
    pub fn configure(&mut self, raw: &BTreeMap<String, String>) -> Vec<LoomConfigWarning> {
        let mut warnings = Vec::new();

        if let Some(raw_poll) = raw.get("loom_poll") {
            match raw_poll.parse::<f64>() {
                Ok(v) if v.is_finite() => {
                    let clamped = v.clamp(POLL_INTERVAL_MIN_SECS, POLL_INTERVAL_MAX_SECS);
                    if (clamped - v).abs() > f64::EPSILON {
                        warnings.push(LoomConfigWarning::PollClamped {
                            requested: v,
                            clamped_to: clamped,
                        });
                    }
                    self.poll_secs = clamped;
                }
                _ => {
                    warnings.push(LoomConfigWarning::PollNotNumeric {
                        raw: raw_poll.clone(),
                    });
                }
            }
        }

        if let Some(helper) = raw.get("loom_helper") {
            if helper.starts_with('/') && helper.len() > 1 {
                self.helper_argv0.clone_from(helper);
            } else {
                warnings.push(LoomConfigWarning::HelperNotAbsolute { raw: helper.clone() });
            }
        }

        if let Some(panes) = raw.get("loom_panes") {
            let parsed: Vec<LoomPane> = panes.split(',').filter_map(LoomPane::from_label).collect();
            if parsed.is_empty() {
                warnings.push(LoomConfigWarning::PanesEmpty { raw: panes.clone() });
            } else {
                self.pane_order = parsed;
                if !self.pane_order.contains(&self.pane) {
                    self.pane = self.pane_order[0];
                }
            }
        }

        warnings
    }

    /// Replace the snapshot from an already-parsed JSON value (the `CommandSource`
    /// `BridgeData` path). Returns `true` if it deserialised into a [`LoomSnapshot`];
    /// on failure the prior snapshot is retained and a parse-error line renders.
    fn apply_value(&mut self, value: &Value) -> bool {
        match serde_json::from_value::<LoomSnapshot>(value.clone()) {
            Ok(mut snap) => {
                Self::cap_ingestion(&mut snap);
                self.snapshot = snap;
                self.ticks_since_data = 0;
                self.parse_error = None;
                self.clamp_scroll();
                true
            }
            Err(err) => {
                self.parse_error = Some(err.to_string());
                false
            }
        }
    }

    /// Defensive ingestion-time truncation — bounds memory even if a
    /// misbehaving helper returns an unbounded array.
    fn cap_ingestion(snap: &mut LoomSnapshot) {
        snap.kernel.recent_routes.truncate(ROUTES_INGEST_CAP);
        snap.fibers.campaigns.truncate(CAMPAIGNS_INGEST_CAP);
        snap.leases.truncate(LEASES_INGEST_CAP);
        snap.queue.truncate(QUEUE_INGEST_CAP);
        snap.arming.truncate(ARMING_INGEST_CAP);
    }

    /// Re-clamp every pane's scroll offset into the freshly-applied snapshot's
    /// bounds (a shrinking list must not leave a stale huge offset).
    fn clamp_scroll(&mut self) {
        for pane in ALL_PANES {
            let idx = pane.index();
            let max = self.max_scroll_for(pane);
            if self.scroll[idx] > max {
                self.scroll[idx] = max;
            }
        }
    }

    /// The scrollable-list length for `pane` (0 for panes with no list, e.g. LAW).
    fn len_for(&self, pane: LoomPane) -> usize {
        match pane {
            LoomPane::Routes => self.snapshot.kernel.recent_routes.len(),
            LoomPane::Law => 0,
            LoomPane::Fibers => self.snapshot.fibers.campaigns.len(),
            LoomPane::Engines => self.snapshot.arming.len(),
            LoomPane::Queue => self.snapshot.queue.len(),
        }
    }

    /// The render window size for `pane`. ROUTES and ENGINES have a two-tier
    /// compact/expanded window (only when `pane` is the *active* pane and
    /// `expanded` is set); FIBERS and QUEUE have one fixed window.
    fn window_for(&self, pane: LoomPane) -> usize {
        let is_active_expanded = pane == self.pane && self.expanded;
        match pane {
            LoomPane::Routes => {
                if is_active_expanded {
                    ROUTES_RENDER_FULL
                } else {
                    ROUTES_RENDER_COMPACT
                }
            }
            LoomPane::Law => 0,
            LoomPane::Fibers => CAMPAIGNS_RENDER_CAP,
            LoomPane::Engines => {
                if is_active_expanded {
                    ARMING_RENDER_FULL
                } else {
                    ARMING_RENDER_COMPACT
                }
            }
            LoomPane::Queue => QUEUE_RENDER_CAP,
        }
    }

    /// Maximum scroll offset for `pane` given its current length and window.
    fn max_scroll_for(&self, pane: LoomPane) -> usize {
        let len = self.len_for(pane);
        let window = self.window_for(pane).min(len);
        len.saturating_sub(window)
    }

    /// Cycle to the next pane in `pane_order` (wrapping); resets `expanded`
    /// (an expand flag belongs to the pane that was active when it was set).
    fn cycle_pane(&mut self) {
        let order: &[LoomPane] = if self.pane_order.is_empty() {
            &ALL_PANES
        } else {
            &self.pane_order
        };
        let cur = order.iter().position(|p| *p == self.pane).unwrap_or(0);
        let next = (cur + 1) % order.len();
        self.pane = order[next];
        self.expanded = false;
    }

    /// Route a single keypress to the pane-cycle / scroll / expand state machine.
    /// Returns `true` if the visible state changed (render needed).
    fn handle_key(&mut self, key: char) -> bool {
        match key {
            'p' => {
                let before_pane = self.pane;
                let before_expanded = self.expanded;
                self.cycle_pane();
                before_pane != self.pane || before_expanded
            }
            'j' => {
                let max = self.max_scroll_for(self.pane);
                let idx = self.pane.index();
                if self.scroll[idx] < max {
                    self.scroll[idx] += 1;
                    true
                } else {
                    false
                }
            }
            'k' => {
                let idx = self.pane.index();
                if self.scroll[idx] > 0 {
                    self.scroll[idx] -= 1;
                    true
                } else {
                    false
                }
            }
            // 'l' and Enter ('\n') both expand — mirrors `fiber_cockpit`'s
            // always-available expand key (the host only forwards `Char`; Enter
            // is not currently forwarded by `habitat-plugin::main`'s Key handler,
            // so 'l' is the operative key in practice — '\n' is honoured here for
            // parity/forward-compatibility if that host diff ever ships).
            'l' | '\n' => {
                if self.pane == LoomPane::Law || self.expanded {
                    false
                } else {
                    self.expanded = true;
                    true
                }
            }
            'g' => {
                let idx = self.pane.index();
                let changed = self.scroll[idx] != 0 || self.expanded;
                self.scroll[idx] = 0;
                self.expanded = false;
                changed
            }
            _ => false,
        }
    }

    /// Estimated seconds since the last successful snapshot (display-only).
    fn stale_seconds(&self) -> f64 {
        self.ticks_since_data as f64 * self.poll_secs.max(1.0)
    }

    /// Stale-tag threshold per `render.rs`' documented policy: `max(3 ×
    /// interval, 45.0)`.
    fn stale_threshold(&self) -> f64 {
        (3.0 * self.poll_secs).max(45.0)
    }

    fn render_routes(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let k = &self.snapshot.kernel;
        let up = if k.up {
            format!("{GRN}UP{R}")
        } else {
            format!("{RED}DOWN{R}")
        };
        let degraded = if !k.up || k.degraded {
            format!(" {RED}[DEGRADED]{R}")
        } else {
            String::new()
        };
        lines.push(RenderLine::new(format!(
            " KERNEL :8201 {up} {D}{} mod / {} rows{R}{degraded}",
            k.modules, k.registry_rows,
        )));
        if !k.version.is_empty() {
            lines.push(RenderLine::new(format!(
                " {D}v{}{R}",
                truncate(&k.version, w.saturating_sub(4).max(4))
            )));
        }

        let len = k.recent_routes.len();
        let cap = if self.expanded {
            ROUTES_RENDER_FULL
        } else {
            ROUTES_RENDER_COMPACT
        };
        let window = cap.min(body_budget.max(1));
        let (start, end) = scroll_window(len, window, self.scroll[LoomPane::Routes.index()]);
        let first_shown = if len == 0 { 0 } else { start + 1 };
        lines.push(RenderLine::new(format!(
            " {D}routes {first_shown}-{end} of {len}{R}"
        )));
        for r in &k.recent_routes[start..end] {
            lines.push(RenderLine::new(format!(
                " {} {B}{}{R} {D}floor={} ts={}{R}",
                r.hash, r.tier, r.floor, r.ts,
            )));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no routes observed yet{R}")));
        }
    }

    fn render_law(&self, lines: &mut Vec<RenderLine>) {
        let l = &self.snapshot.law;
        lines.push(RenderLine::new(format!(
            " CONTRACT {}",
            Self::law_glyph(&l.contract)
        )));
        lines.push(RenderLine::new(format!(
            " RECEIPT  {}",
            Self::law_glyph(&l.receipt)
        )));
        lines.push(RenderLine::new(format!(
            " POLICY   {}",
            Self::law_glyph(&l.policy)
        )));
        lines.push(RenderLine::new(format!(
            " {D}checked_at={}{R}",
            l.checked_at
        )));
    }

    fn law_glyph(status: &str) -> String {
        match status {
            "OK" => format!("{GRN}{ICON_CHECK} OK{R}"),
            "" => format!("{D}- unknown{R}"),
            other => format!("{RED}{ICON_CROSS} {other}{R}"),
        }
    }

    fn render_fibers(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let f = &self.snapshot.fibers;
        let len = f.campaigns.len();
        let window = CAMPAIGNS_RENDER_CAP.min(body_budget.max(1));
        let (start, end) = scroll_window(len, window, self.scroll[LoomPane::Fibers.index()]);
        lines.push(RenderLine::new(format!(
            " FIBERS {D}{len} campaigns{R}"
        )));
        for c in &f.campaigns[start..end] {
            lines.push(RenderLine::new(format!(
                " {B}{}{R} {D}nodes={}{R}",
                truncate(&c.name, w.saturating_sub(20).max(8)),
                c.nodes,
            )));
            if self.expanded {
                lines.push(RenderLine::new(format!("   {D}root_ts={}{R}", c.root_ts)));
            }
        }
        if f.truncated {
            lines.push(RenderLine::new(format!(
                " {YEL}+more upstream (fibers.truncated){R}"
            )));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no campaigns observed{R}")));
        }

        let leases = &self.snapshot.leases;
        if !leases.is_empty() {
            lines.push(RenderLine::new(format!(" {D}\u{2500}\u{2500} leases \u{2500}\u{2500}{R}")));
            for lease in leases.iter().take(LEASES_RENDER_CAP) {
                let (col, ttl) = if lease.expired {
                    (D, "EXPIRED".to_string())
                } else {
                    (GRN, format!("{}s", lease.ttl_remaining.max(0)))
                };
                lines.push(RenderLine::new(format!(
                    " {col}{}{R} {D}{}{R} {col}{}{R}",
                    truncate(&lease.resource, 24),
                    truncate(&lease.owner, 18),
                    ttl,
                )));
            }
            if leases.len() > LEASES_RENDER_CAP {
                lines.push(RenderLine::new(format!(
                    " {D}+{} more leases{R}",
                    leases.len() - LEASES_RENDER_CAP,
                )));
            }
        }
    }

    fn render_engines(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let e = &self.snapshot.engines;
        let lcm_disp = if e.lcm.is_empty() {
            format!("{D}-{R}")
        } else {
            truncate(&e.lcm, w.saturating_sub(40).max(8)).to_string()
        };
        lines.push(RenderLine::new(format!(
            " WFE {}  WFE2 {}  LCM {lcm_disp}",
            Self::bool_glyph(e.wfe),
            Self::bool_glyph(e.wfe2),
        )));

        let arming = &self.snapshot.arming;
        let len = arming.len();
        let cap = if self.expanded {
            ARMING_RENDER_FULL
        } else {
            ARMING_RENDER_COMPACT
        };
        let window = cap.min(body_budget.max(1));
        let (start, end) = scroll_window(len, window, self.scroll[LoomPane::Engines.index()]);
        for a in &arming[start..end] {
            let set = !(a.value.is_empty() || a.value.eq_ignore_ascii_case("not-set"));
            let (col, disp) = if set { (GRN, "set") } else { (D, "not-set") };
            lines.push(RenderLine::new(format!(
                " {col}ARM {} = {disp}{R}",
                truncate(&a.key, 36),
            )));
        }
        if len > end {
            lines.push(RenderLine::new(format!(
                " {D}+{} more arming keys{R}",
                len - end,
            )));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no arming keys observed{R}")));
        }
    }

    fn bool_glyph(up: bool) -> String {
        if up {
            format!("{GRN}{ICON_CHECK}{R}")
        } else {
            format!("{RED}{ICON_CROSS}{R}")
        }
    }

    fn render_queue(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let q = &self.snapshot.queue;
        let len = q.len();
        let window = QUEUE_RENDER_CAP.min(body_budget.max(1));
        let (start, end) = scroll_window(len, window, self.scroll[LoomPane::Queue.index()]);
        lines.push(RenderLine::new(format!(" QUEUE {D}{len} proposals{R}")));
        let intent_cap = if self.expanded { 60 } else { 24 }.min(w.saturating_sub(30).max(8));
        for row in &q[start..end] {
            let verdict = if row.tier_verdict.is_empty() || row.tier_verdict.eq_ignore_ascii_case("unknown")
            {
                format!("{YEL}[?] approve-blocked{R}")
            } else {
                row.tier_verdict.clone()
            };
            let state_col = match row.state.as_str() {
                "sealed" => GRN,
                "dispatched" => CYN,
                "approved" => BLU,
                "proposed" => D,
                _ => YEL,
            };
            lines.push(RenderLine::new(format!(
                " {} {state_col}{}{R} {D}{}{R} tier={verdict}",
                truncate(&row.id, 12),
                row.state,
                truncate(&row.intent, intent_cap),
            )));
        }
        if len > end {
            lines.push(RenderLine::new(format!(" {D}+{} more{R}", len - end)));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}queue empty{R}")));
        }
    }
}

impl Default for LoomCore {
    fn default() -> Self {
        Self::new()
    }
}

impl HabitatModule for LoomCore {
    fn id(&self) -> &'static str {
        "loom_core"
    }

    fn version(&self) -> &'static str {
        MODULE_VERSION
    }

    fn init(&mut self, config: &ModuleConfig) {
        self.poll_secs = config.kernel_poll;
    }

    fn handle_event(&mut self, event: &HabitatEvent) -> bool {
        match event {
            HabitatEvent::BridgeData { tag, data, .. } if tag == SNAPSHOT_TAG => self.apply_value(data),
            HabitatEvent::Tick { .. } => {
                self.ticks_since_data = self.ticks_since_data.saturating_add(1);
                false
            }
            HabitatEvent::KeyPress { key } => self.handle_key(*key),
            HabitatEvent::BridgeData { .. }
            | HabitatEvent::BridgeError { .. }
            | HabitatEvent::PipeCommand { .. } => false,
        }
    }

    fn render(&self, rows: usize, cols: usize) -> Vec<RenderLine> {
        let w = cols.min(120);
        let mut lines = Vec::new();

        let stale = stale_tag(self.stale_seconds(), self.stale_threshold()).unwrap_or_default();
        let err_tag = if self.snapshot.errors.is_empty() {
            String::new()
        } else {
            format!("  {RED}!{}{R}", self.snapshot.errors.len())
        };
        lines.push(RenderLine::new(format!(
            " {B}{CYN}LOOM CORE{R} {D}v{MODULE_VERSION}{R}{err_tag}{}",
            if stale.is_empty() {
                String::new()
            } else {
                format!("  {stale}")
            },
        )));
        lines.push(RenderLine::separator(w));

        let mut tab_line = String::from(" ");
        for pane in ALL_PANES {
            if pane == self.pane {
                let _ = write!(tab_line, "{B}{CYN}[{}]{R} ", pane.label());
            } else {
                let _ = write!(tab_line, "{D}{}{R} ", pane.label());
            }
        }
        lines.push(RenderLine::new(tab_line));
        lines.push(RenderLine::separator(w));

        let header_used = lines.len();
        let body_budget = rows.saturating_sub(header_used + 3).max(1);

        match self.pane {
            LoomPane::Routes => self.render_routes(&mut lines, w, body_budget),
            LoomPane::Law => self.render_law(&mut lines),
            LoomPane::Fibers => self.render_fibers(&mut lines, w, body_budget),
            LoomPane::Engines => self.render_engines(&mut lines, w, body_budget),
            LoomPane::Queue => self.render_queue(&mut lines, w, body_budget),
        }

        if let Some(err) = &self.parse_error {
            lines.push(RenderLine::new(format!(
                " {D}parse-error: {} \u{2014} showing last good snapshot{R}",
                truncate(err, w.saturating_sub(30).max(8))
            )));
        }

        lines.push(RenderLine::new(format!(
            " {D}[p]ane [j/k]scroll [l]expand [g]top{R}"
        )));
        lines.push(RenderLine::new(format!(
            " {D}witness-only \u{2014} dispatch: just loom-dispatch{R}"
        )));

        lines
    }

    fn serialize_state(&self) -> Option<String> {
        // Persist only the lightweight view cursor; the snapshot re-feeds on resume.
        serde_json::to_string(&(self.pane.index(), self.scroll, self.expanded)).ok()
    }

    fn restore_state(&mut self, state: &str) {
        if let Ok((idx, scroll, expanded)) = serde_json::from_str::<(usize, [usize; 5], bool)>(state) {
            self.pane = LoomPane::from_index(idx).unwrap_or_default();
            self.scroll = scroll;
            self.expanded = expanded;
        }
    }

    fn subscriptions(&self) -> Vec<EventCategory> {
        vec![
            EventCategory::BridgeResponse, // self-poll snapshot feed
            EventCategory::KeyPress,
            EventCategory::Tick,
        ]
    }

    fn data_sources(&self) -> Vec<DataSource> {
        Vec::new() // no curl sources — the snapshot is a CommandSource (below)
    }

    fn command_sources(&self) -> Vec<CommandSource> {
        vec![CommandSource {
            argv: vec![self.helper_argv0.clone()],
            interval_secs: self.poll_secs,
            tag: SNAPSHOT_TAG.to_string(),
            module_id: self.id().to_string(),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = r#"{
        "v": 1,
        "ts": 1751500000,
        "kernel": {
            "up": true,
            "version": "1.2.3",
            "modules": 13,
            "registry_rows": 8,
            "recent_routes": [
                {"hash":"a91f0000deadbeef","tier":"Single","floor":"haiku","ts":1751499000},
                {"hash":"77c2000011223344","tier":"FullLoom","floor":"","ts":1751498000}
            ],
            "degraded": false
        },
        "law": {"contract":"OK","receipt":"OK","policy":"OK","checked_at":1751499500},
        "fibers": {
            "campaigns": [
                {"name":"loom-habitat-factory","nodes":9,"root_ts":1751490000},
                {"name":"plugin-plans-s1009146","nodes":3,"root_ts":1751480000}
            ],
            "truncated": false
        },
        "leases": [
            {"resource":"factory.plugin-triad","owner":"pane-1","ttl_remaining":612,"expired":false}
        ],
        "arming": [
            {"key":"factory.authorize.plugin-triad","value":"not-set"}
        ],
        "engines": {"wfe": true, "wfe2": true, "lcm": "degraded-ok"},
        "queue": [
            {"id":"q-01","intent":"fixture re-run","tier_verdict":"Single","state":"proposed","ts":1751499900}
        ],
        "errors": []
    }"#;

    fn loaded() -> LoomCore {
        let mut lc = LoomCore::new();
        let v: Value = serde_json::from_str(GOLDEN).expect("golden json");
        assert!(lc.apply_value(&v), "golden fixture must parse");
        lc
    }

    fn bridge(tag: &str, data: Value) -> HabitatEvent {
        HabitatEvent::BridgeData {
            module_id: "loom_core".into(),
            tag: tag.into(),
            data,
        }
    }

    fn keyp(k: char) -> HabitatEvent {
        HabitatEvent::KeyPress { key: k }
    }

    fn joined(lc: &LoomCore) -> String {
        lc.render(30, 100)
            .iter()
            .map(|l| l.content.as_str())
            .collect::<String>()
    }

    // ── NACK / pipe consts (host-testable exact strings) ────────────────────────

    #[test]
    fn loom_dispatch_nack_is_exact_string() {
        assert_eq!(
            LOOM_DISPATCH_NACK,
            "NACK use: just loom-dispatch (dry-run default) — witness never dispatches"
        );
    }

    #[test]
    fn loom_propose_nack_is_exact_string() {
        assert_eq!(
            LOOM_PROPOSE_NACK,
            "NACK use: bin/loom-propose — proposals are inert KV until armed approval"
        );
    }

    #[test]
    fn loom_dispatch_pipe_name_is_exact() {
        assert_eq!(LOOM_DISPATCH_PIPE, "loom-dispatch");
    }

    #[test]
    fn loom_propose_pipe_name_is_exact() {
        assert_eq!(LOOM_PROPOSE_PIPE, "loom-propose");
    }

    #[test]
    fn nack_strings_are_distinct() {
        assert_ne!(LOOM_DISPATCH_NACK, LOOM_PROPOSE_NACK);
    }

    // ── construction / identity ──────────────────────────────────────────────────

    #[test]
    fn new_starts_on_routes_pane_no_snapshot() {
        let lc = LoomCore::new();
        assert_eq!(lc.pane, LoomPane::Routes);
        assert!(!lc.expanded);
        assert_eq!(lc.snapshot.kernel.recent_routes.len(), 0);
    }

    #[test]
    fn default_equals_new() {
        let a = LoomCore::default();
        assert_eq!(a.pane, LoomPane::Routes);
        assert!(!a.expanded);
    }

    #[test]
    fn id_and_version_are_stable() {
        let lc = LoomCore::new();
        assert_eq!(lc.id(), "loom_core");
        assert_eq!(lc.version(), "0.1.0");
    }

    #[test]
    fn subscriptions_cover_bridge_key_tick_only() {
        let subs = LoomCore::new().subscriptions();
        assert!(subs.contains(&EventCategory::BridgeResponse));
        assert!(subs.contains(&EventCategory::KeyPress));
        assert!(subs.contains(&EventCategory::Tick));
        assert!(
            !subs.contains(&EventCategory::PipeCommand),
            "loom_core has no module-level pipes; NACK handling lives host-side"
        );
    }

    #[test]
    fn data_sources_is_empty_command_source_fed() {
        assert!(LoomCore::new().data_sources().is_empty());
    }

    #[test]
    fn command_sources_declares_the_snapshot_helper() {
        let cs = LoomCore::new().command_sources();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].tag, "loom_snapshot");
        assert_eq!(cs[0].module_id, "loom_core");
        assert!(cs[0].argv[0].starts_with('/'), "argv[0] must be absolute");
        assert!(cs[0].argv[0].ends_with("loom-core-snapshot"));
        assert!((cs[0].interval_secs - DEFAULT_LOOM_POLL_SECS).abs() < f64::EPSILON);
    }

    #[test]
    fn init_reads_poll_secs_from_kernel_poll_config_field() {
        let mut lc = LoomCore::new();
        let (config, _warnings) = ModuleConfig::from_btree(&{
            let mut m = BTreeMap::new();
            m.insert("kernel_poll".to_string(), "12.0".to_string());
            m
        });
        lc.init(&config);
        assert!((lc.poll_secs - 12.0).abs() < f64::EPSILON);
        let cs = lc.command_sources();
        assert!((cs[0].interval_secs - 12.0).abs() < f64::EPSILON);
    }

    // ── golden parse ──────────────────────────────────────────────────────────────

    #[test]
    fn golden_fixture_parses() {
        let lc = loaded();
        assert_eq!(lc.snapshot.v, 1);
        assert!(lc.snapshot.kernel.up);
        assert_eq!(lc.snapshot.kernel.recent_routes.len(), 2);
    }

    #[test]
    fn golden_fixture_has_expected_sections() {
        let lc = loaded();
        assert_eq!(lc.snapshot.law.contract, "OK");
        assert_eq!(lc.snapshot.fibers.campaigns.len(), 2);
        assert_eq!(lc.snapshot.leases.len(), 1);
        assert_eq!(lc.snapshot.arming.len(), 1);
        assert!(lc.snapshot.engines.wfe);
        assert_eq!(lc.snapshot.queue.len(), 1);
        assert!(lc.snapshot.errors.is_empty());
    }

    #[test]
    fn empty_object_parses_to_all_defaults() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({})));
        assert_eq!(lc.snapshot.v, 0);
        assert!(!lc.snapshot.kernel.up);
        assert!(lc.snapshot.kernel.recent_routes.is_empty());
        assert!(lc.snapshot.queue.is_empty());
    }

    #[test]
    fn partial_payload_only_kernel_parses_other_sections_default() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"kernel": {"up": true, "modules": 5}})));
        assert!(lc.snapshot.kernel.up);
        assert_eq!(lc.snapshot.kernel.modules, 5);
        assert!(lc.snapshot.law.contract.is_empty());
        assert!(lc.snapshot.queue.is_empty());
    }

    #[test]
    fn malformed_value_ignored_keeps_prior_state() {
        let mut lc = loaded();
        let before = lc.snapshot.kernel.recent_routes.len();
        assert!(!lc.apply_value(&serde_json::json!("not an object")));
        assert_eq!(lc.snapshot.kernel.recent_routes.len(), before);
    }

    #[test]
    fn malformed_value_sets_parse_error() {
        let mut lc = loaded();
        assert!(lc.parse_error.is_none());
        lc.apply_value(&serde_json::json!("garbage"));
        assert!(lc.parse_error.is_some());
    }

    #[test]
    fn successful_reparse_clears_prior_parse_error() {
        let mut lc = loaded();
        lc.apply_value(&serde_json::json!("garbage"));
        assert!(lc.parse_error.is_some());
        let v: Value = serde_json::from_str(GOLDEN).unwrap();
        assert!(lc.apply_value(&v));
        assert!(lc.parse_error.is_none());
    }

    #[test]
    fn drift_tolerant_unknown_top_level_fields() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"v": 2, "future_field": 42, "kernel": {"up": true}})));
        assert_eq!(lc.snapshot.v, 2);
        assert!(lc.snapshot.kernel.up);
    }

    #[test]
    fn negative_unsigned_field_fails_parse_gracefully() {
        // `modules` is u32 — a negative value cannot deserialize; the module
        // must reject (not panic) and retain prior state.
        let mut lc = loaded();
        let before = lc.snapshot.kernel.modules;
        assert!(!lc.apply_value(&serde_json::json!({"kernel": {"modules": -1}})));
        assert_eq!(lc.snapshot.kernel.modules, before);
    }

    #[test]
    fn bridge_data_on_snapshot_tag_applies() {
        let mut lc = LoomCore::new();
        let v: Value = serde_json::from_str(GOLDEN).unwrap();
        assert!(lc.handle_event(&bridge("loom_snapshot", v)));
        assert!(lc.snapshot.kernel.up);
    }

    #[test]
    fn bridge_data_on_other_tag_ignored() {
        let mut lc = loaded();
        assert!(!lc.handle_event(&bridge("something_else", serde_json::json!({"kernel": {"up": false}}))));
        assert!(lc.snapshot.kernel.up, "unrelated tag must not overwrite state");
    }

    #[test]
    fn bridge_error_event_ignored() {
        let mut lc = loaded();
        assert!(!lc.handle_event(&HabitatEvent::BridgeError {
            module_id: "x".into(),
            tag: "loom_snapshot".into(),
        }));
    }

    #[test]
    fn pipe_command_event_ignored_at_module_level() {
        let mut lc = loaded();
        assert!(!lc.handle_event(&HabitatEvent::PipeCommand {
            name: "loom-dispatch".into(),
            payload: String::new(),
        }));
    }

    // ── ingestion caps ────────────────────────────────────────────────────────────

    #[test]
    fn routes_ingestion_cap_truncates_oversized_array() {
        let mut lc = LoomCore::new();
        let routes: Vec<_> = (0..200)
            .map(|i| serde_json::json!({"hash": format!("h{i}"), "tier": "Single"}))
            .collect();
        assert!(lc.apply_value(&serde_json::json!({"kernel": {"recent_routes": routes}})));
        assert_eq!(lc.snapshot.kernel.recent_routes.len(), ROUTES_INGEST_CAP);
    }

    #[test]
    fn campaigns_ingestion_cap_truncates_oversized_array() {
        let mut lc = LoomCore::new();
        let camps: Vec<_> = (0..300)
            .map(|i| serde_json::json!({"name": format!("c{i}"), "nodes": 1}))
            .collect();
        assert!(lc.apply_value(&serde_json::json!({"fibers": {"campaigns": camps}})));
        assert_eq!(lc.snapshot.fibers.campaigns.len(), CAMPAIGNS_INGEST_CAP);
    }

    #[test]
    fn leases_ingestion_cap_truncates_oversized_array() {
        let mut lc = LoomCore::new();
        let leases: Vec<_> = (0..150)
            .map(|i| serde_json::json!({"resource": format!("r{i}"), "owner": "o"}))
            .collect();
        assert!(lc.apply_value(&serde_json::json!({"leases": leases})));
        assert_eq!(lc.snapshot.leases.len(), LEASES_INGEST_CAP);
    }

    #[test]
    fn queue_ingestion_cap_truncates_oversized_array() {
        let mut lc = LoomCore::new();
        let rows: Vec<_> = (0..400)
            .map(|i| serde_json::json!({"id": format!("q{i}")}))
            .collect();
        assert!(lc.apply_value(&serde_json::json!({"queue": rows})));
        assert_eq!(lc.snapshot.queue.len(), QUEUE_INGEST_CAP);
    }

    #[test]
    fn arming_ingestion_cap_truncates_oversized_array() {
        let mut lc = LoomCore::new();
        let rows: Vec<_> = (0..100)
            .map(|i| serde_json::json!({"key": format!("k{i}"), "value": "armed"}))
            .collect();
        assert!(lc.apply_value(&serde_json::json!({"arming": rows})));
        assert_eq!(lc.snapshot.arming.len(), ARMING_INGEST_CAP);
    }

    // ── render caps ────────────────────────────────────────────────────────────────

    fn snapshot_with_n_routes(n: usize) -> Value {
        let routes: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"hash": format!("h{i}"), "tier": "Single", "ts": i}))
            .collect();
        serde_json::json!({"kernel": {"up": true, "recent_routes": routes}})
    }

    #[test]
    fn routes_compact_render_shows_at_most_five() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        let lines = lc.render(40, 100);
        let route_lines = lines.iter().filter(|l| l.content.contains("floor=")).count();
        assert_eq!(route_lines, ROUTES_RENDER_COMPACT);
    }

    #[test]
    fn routes_expanded_render_shows_up_to_thirty_two() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(50)));
        lc.handle_event(&keyp('l'));
        let lines = lc.render(80, 100);
        let route_lines = lines.iter().filter(|l| l.content.contains("floor=")).count();
        assert_eq!(route_lines, ROUTES_RENDER_FULL);
    }

    #[test]
    fn routes_expanded_render_shows_fewer_than_full_cap_when_list_is_smaller() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(10)));
        lc.handle_event(&keyp('l'));
        let lines = lc.render(80, 100);
        let route_lines = lines.iter().filter(|l| l.content.contains("floor=")).count();
        assert_eq!(route_lines, 10);
    }

    fn snapshot_with_n_campaigns(n: usize) -> Value {
        let camps: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"name": format!("camp-{i}"), "nodes": i}))
            .collect();
        serde_json::json!({"fibers": {"campaigns": camps}})
    }

    #[test]
    fn campaigns_render_cap_is_sixteen() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_campaigns(40)));
        lc.handle_event(&keyp('p')); // -> LAW
        lc.handle_event(&keyp('p')); // -> FIBERS
        let lines = lc.render(60, 100);
        let camp_lines = lines.iter().filter(|l| l.content.contains("nodes=")).count();
        assert_eq!(camp_lines, CAMPAIGNS_RENDER_CAP);
    }

    fn snapshot_with_n_leases(n: usize) -> Value {
        let leases: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"resource": format!("res-{i}"), "owner": "o", "ttl_remaining": 10}))
            .collect();
        serde_json::json!({"leases": leases})
    }

    #[test]
    fn leases_render_cap_is_eight_with_more_note() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_leases(20)));
        lc.handle_event(&keyp('p')); // LAW
        lc.handle_event(&keyp('p')); // FIBERS
        let joined = joined(&lc);
        assert!(joined.contains("+12 more leases"));
        let lease_lines = lc
            .render(60, 100)
            .iter()
            .filter(|l| l.content.contains("res-"))
            .count();
        assert_eq!(lease_lines, LEASES_RENDER_CAP);
    }

    fn snapshot_with_n_queue_rows(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"id": format!("q-{i}"), "state": "proposed", "tier_verdict": "Single"}))
            .collect();
        serde_json::json!({"queue": rows})
    }

    #[test]
    fn queue_render_cap_is_ten_with_plus_n_more() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_queue_rows(37)));
        for _ in 0..4 {
            lc.handle_event(&keyp('p'));
        }
        let joined = joined(&lc);
        assert!(joined.contains("+27 more"));
    }

    fn snapshot_with_n_arming(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"key": format!("factory.authorize.k{i}"), "value": "armed"}))
            .collect();
        serde_json::json!({"arming": rows})
    }

    #[test]
    fn arming_compact_render_cap_is_three() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_arming(20)));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        let lines = lc.render(60, 100);
        let arm_lines = lines.iter().filter(|l| l.content.contains("ARM ")).count();
        assert_eq!(arm_lines, ARMING_RENDER_COMPACT);
    }

    #[test]
    fn arming_expanded_render_cap_is_sixteen() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_arming(20)));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        lc.handle_event(&keyp('l'));
        let lines = lc.render(60, 100);
        let arm_lines = lines.iter().filter(|l| l.content.contains("ARM ")).count();
        assert_eq!(arm_lines, ARMING_RENDER_FULL);
    }

    // ── degraded / kernel-down ────────────────────────────────────────────────────

    #[test]
    fn kernel_down_renders_degraded_marker_on_routes_pane() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"kernel": {"up": false}})));
        assert!(joined(&lc).contains("[DEGRADED]"));
    }

    #[test]
    fn kernel_up_but_degraded_flag_renders_marker() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"kernel": {"up": true, "degraded": true}})));
        assert!(joined(&lc).contains("[DEGRADED]"));
    }

    #[test]
    fn kernel_healthy_renders_no_degraded_marker() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"kernel": {"up": true, "degraded": false}})));
        assert!(!joined(&lc).contains("[DEGRADED]"));
    }

    // ── tier_verdict / approve-blocked ───────────────────────────────────────────

    #[test]
    fn empty_tier_verdict_renders_approve_blocked() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"queue": [{"id":"q1","state":"proposed","tier_verdict":""}]})
        ));
        for _ in 0..4 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains("[?] approve-blocked"));
    }

    #[test]
    fn unknown_tier_verdict_case_insensitive_renders_approve_blocked() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"queue": [{"id":"q1","state":"proposed","tier_verdict":"Unknown"}]})
        ));
        for _ in 0..4 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains("[?] approve-blocked"));
    }

    #[test]
    fn concrete_tier_verdict_renders_verbatim_not_blocked() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"queue": [{"id":"q1","state":"proposed","tier_verdict":"FullLoom"}]})
        ));
        for _ in 0..4 {
            lc.handle_event(&keyp('p'));
        }
        let joined = joined(&lc);
        assert!(joined.contains("FullLoom"));
        assert!(!joined.contains("approve-blocked"));
    }

    // ── arming set/not-set only ───────────────────────────────────────────────────

    #[test]
    fn empty_arming_value_renders_not_set() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"arming": [{"key":"factory.authorize.x","value":""}]})));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains("not-set"));
    }

    #[test]
    fn literal_not_set_value_renders_not_set() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"arming": [{"key":"factory.authorize.x","value":"not-set"}]})
        ));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains("not-set"));
    }

    #[test]
    fn truthy_arming_value_renders_set_only() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"arming": [{"key":"factory.authorize.x","value":"armed"}]})
        ));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains("= set"));
    }

    #[test]
    fn raw_secret_like_arming_value_never_leaks_into_render() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({
            "arming": [{"key":"factory.authorize.x","value":"sk-super-secret-token-123"}]
        })));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        let joined = joined(&lc);
        assert!(!joined.contains("sk-super-secret-token-123"));
        assert!(joined.contains("= set"));
    }

    // ── errors[] header count ─────────────────────────────────────────────────────

    #[test]
    fn no_errors_no_error_tag() {
        let lc = loaded();
        assert!(!joined(&lc).contains('!'));
    }

    #[test]
    fn errors_present_shows_count_tag() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"errors": ["kernel-unreachable", "law-check-timeout"]})));
        assert!(joined(&lc).contains("!2"));
    }

    // ── stale tag ─────────────────────────────────────────────────────────────────

    #[test]
    fn fresh_snapshot_shows_no_stale_tag() {
        let lc = loaded();
        assert!(!joined(&lc).contains("STALE"));
    }

    #[test]
    fn many_ticks_without_data_shows_stale_tag() {
        let mut lc = loaded();
        for _ in 0..40 {
            lc.handle_event(&HabitatEvent::Tick { tick: 1 });
        }
        assert!(joined(&lc).contains("STALE"));
    }

    #[test]
    fn tick_counter_saturates() {
        let mut lc = LoomCore::new();
        lc.ticks_since_data = u64::MAX;
        lc.handle_event(&HabitatEvent::Tick { tick: 1 });
        assert_eq!(lc.ticks_since_data, u64::MAX);
    }

    #[test]
    fn stale_seconds_uses_poll_floor() {
        let mut lc = LoomCore::new();
        lc.poll_secs = 0.0;
        lc.ticks_since_data = 9;
        assert!((lc.stale_seconds() - 9.0).abs() < f64::EPSILON);
    }

    // ── parse-error line ──────────────────────────────────────────────────────────

    #[test]
    fn parse_error_renders_dim_line_and_never_panics() {
        let mut lc = loaded();
        lc.apply_value(&serde_json::json!("not-an-object"));
        let joined = joined(&lc);
        assert!(joined.contains("parse-error"));
        assert!(joined.contains("showing last good snapshot"));
    }

    #[test]
    fn no_parse_error_omits_parse_error_line() {
        let lc = loaded();
        assert!(!joined(&lc).contains("parse-error"));
    }

    // ── pane cycle state machine ─────────────────────────────────────────────────

    #[test]
    fn p_cycles_through_all_five_panes_in_order() {
        let mut lc = LoomCore::new();
        let expected = [
            LoomPane::Law,
            LoomPane::Fibers,
            LoomPane::Engines,
            LoomPane::Queue,
            LoomPane::Routes,
        ];
        for want in expected {
            assert!(lc.handle_event(&keyp('p')));
            assert_eq!(lc.pane, want);
        }
    }

    #[test]
    fn p_cycle_resets_expanded() {
        let mut lc = LoomCore::new();
        lc.expanded = true;
        assert!(lc.handle_event(&keyp('p')));
        assert!(!lc.expanded);
    }

    #[test]
    fn p_cycle_with_single_pane_order_is_a_noop_on_pane_but_may_clear_expanded() {
        let mut lc = LoomCore::new();
        let _ = lc.configure(&{
            let mut m = BTreeMap::new();
            m.insert("loom_panes".to_string(), "queue".to_string());
            m
        });
        lc.pane = LoomPane::Queue;
        assert!(!lc.handle_event(&keyp('p')), "single-pane order can't change pane");
        assert_eq!(lc.pane, LoomPane::Queue);
    }

    #[test]
    fn pane_order_restricts_cycle_to_configured_subset() {
        let mut lc = LoomCore::new();
        let _ = lc.configure(&{
            let mut m = BTreeMap::new();
            m.insert("loom_panes".to_string(), "routes,queue".to_string());
            m
        });
        assert!(lc.handle_event(&keyp('p')));
        assert_eq!(lc.pane, LoomPane::Queue);
        assert!(lc.handle_event(&keyp('p')));
        assert_eq!(lc.pane, LoomPane::Routes);
    }

    // ── scroll j/k saturating clamp ───────────────────────────────────────────────

    #[test]
    fn j_scrolls_and_k_reverses_on_routes_pane() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        assert!(lc.handle_event(&keyp('j')));
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 1);
        assert!(lc.handle_event(&keyp('k')));
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 0);
    }

    #[test]
    fn k_at_zero_is_noop() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        assert!(!lc.handle_event(&keyp('k')));
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 0);
    }

    #[test]
    fn j_saturates_at_max_scroll_compact_window() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20))); // window=5, len=20, max=15
        for _ in 0..30 {
            lc.handle_event(&keyp('j'));
        }
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 15);
        assert!(!lc.handle_event(&keyp('j')), "further j at max is a no-op");
    }

    #[test]
    fn expand_widens_window_and_allows_less_scroll_room() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        for _ in 0..30 {
            lc.handle_event(&keyp('j'));
        }
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 15, "compact max is len-5=15");
        lc.handle_event(&keyp('l')); // expand -> window 32 > len 20, max scroll clamps to 0
        assert_eq!(lc.max_scroll_for(LoomPane::Routes), 0);
    }

    #[test]
    fn scroll_is_per_pane_independent() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        lc.handle_event(&keyp('j'));
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 1);
        lc.handle_event(&keyp('p')); // -> LAW (no scroll)
        assert!(!lc.handle_event(&keyp('j')), "LAW pane has nothing to scroll");
        lc.handle_event(&keyp('p')); // -> FIBERS
        lc.handle_event(&keyp('p')); // -> ENGINES
        lc.handle_event(&keyp('p')); // -> QUEUE
        lc.handle_event(&keyp('p')); // -> ROUTES again
        assert_eq!(
            lc.scroll[LoomPane::Routes.index()], 1,
            "returning to ROUTES preserves its own scroll offset"
        );
    }

    #[test]
    fn scroll_clamps_down_when_snapshot_shrinks() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        for _ in 0..30 {
            lc.handle_event(&keyp('j'));
        }
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 15);
        assert!(lc.apply_value(&snapshot_with_n_routes(3))); // shrinks below window
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 0);
    }

    #[test]
    fn law_pane_j_k_are_always_noop() {
        let mut lc = loaded();
        lc.handle_event(&keyp('p')); // -> LAW
        assert_eq!(lc.pane, LoomPane::Law);
        assert!(!lc.handle_event(&keyp('j')));
        assert!(!lc.handle_event(&keyp('k')));
    }

    // ── expand / collapse ─────────────────────────────────────────────────────────

    #[test]
    fn l_expands_and_second_press_is_noop() {
        let mut lc = loaded();
        assert!(lc.handle_event(&keyp('l')));
        assert!(lc.expanded);
        assert!(!lc.handle_event(&keyp('l')));
    }

    #[test]
    fn enter_newline_also_expands() {
        let mut lc = loaded();
        assert!(lc.handle_event(&keyp('\n')));
        assert!(lc.expanded);
    }

    #[test]
    fn law_pane_expand_is_always_noop() {
        let mut lc = loaded();
        lc.handle_event(&keyp('p')); // -> LAW
        assert!(!lc.handle_event(&keyp('l')));
        assert!(!lc.expanded);
    }

    #[test]
    fn g_resets_scroll_and_expand_for_current_pane() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&snapshot_with_n_routes(20)));
        lc.handle_event(&keyp('j'));
        lc.handle_event(&keyp('l'));
        assert!(lc.handle_event(&keyp('g')));
        assert_eq!(lc.scroll[LoomPane::Routes.index()], 0);
        assert!(!lc.expanded);
    }

    #[test]
    fn g_at_rest_is_noop() {
        let mut lc = LoomCore::new();
        assert!(!lc.handle_event(&keyp('g')));
    }

    #[test]
    fn unknown_key_is_ignored() {
        let mut lc = loaded();
        assert!(!lc.handle_event(&keyp('z')));
    }

    #[test]
    fn key_events_on_empty_snapshot_never_panic() {
        let mut lc = LoomCore::new();
        assert!(!lc.handle_event(&keyp('j')));
        assert!(!lc.handle_event(&keyp('k')));
        assert!(!lc.handle_event(&keyp('g')));
        lc.handle_event(&keyp('l'));
        let _ = lc.render(20, 80);
    }

    // ── configure() — loom_poll / loom_helper / loom_panes ───────────────────────

    #[test]
    fn configure_with_no_keys_produces_no_warnings_and_keeps_defaults() {
        let mut lc = LoomCore::new();
        let warnings = lc.configure(&BTreeMap::new());
        assert!(warnings.is_empty());
        assert!((lc.poll_secs - DEFAULT_LOOM_POLL_SECS).abs() < f64::EPSILON);
        assert_eq!(lc.helper_argv0, SNAPSHOT_HELPER);
    }

    #[test]
    fn configure_loom_poll_in_range_applies_without_warning() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_poll".to_string(), "10.0".to_string());
        let warnings = lc.configure(&m);
        assert!(warnings.is_empty());
        assert!((lc.poll_secs - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn configure_loom_poll_above_max_clamps_with_warning() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_poll".to_string(), "999.0".to_string());
        let warnings = lc.configure(&m);
        assert!((lc.poll_secs - POLL_INTERVAL_MAX_SECS).abs() < f64::EPSILON);
        assert!(matches!(
            warnings[0],
            LoomConfigWarning::PollClamped { clamped_to, .. }
                if (clamped_to - POLL_INTERVAL_MAX_SECS).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn configure_loom_poll_below_min_clamps_with_warning() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_poll".to_string(), "0.0".to_string());
        let warnings = lc.configure(&m);
        assert!((lc.poll_secs - POLL_INTERVAL_MIN_SECS).abs() < f64::EPSILON);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn configure_loom_poll_non_numeric_falls_back_with_warning() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_poll".to_string(), "not-a-number".to_string());
        let warnings = lc.configure(&m);
        assert!((lc.poll_secs - DEFAULT_LOOM_POLL_SECS).abs() < f64::EPSILON);
        assert!(matches!(warnings[0], LoomConfigWarning::PollNotNumeric { .. }));
    }

    #[test]
    fn configure_loom_poll_nan_is_rejected_not_silently_passed() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_poll".to_string(), "NaN".to_string());
        let warnings = lc.configure(&m);
        assert!((lc.poll_secs - DEFAULT_LOOM_POLL_SECS).abs() < f64::EPSILON);
        assert!(matches!(warnings[0], LoomConfigWarning::PollNotNumeric { .. }));
    }

    #[test]
    fn configure_loom_helper_absolute_path_overrides_and_reflects_in_command_sources() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_helper".to_string(), "/opt/custom/loom-snapshot".to_string());
        let warnings = lc.configure(&m);
        assert!(warnings.is_empty());
        assert_eq!(lc.command_sources()[0].argv[0], "/opt/custom/loom-snapshot");
    }

    #[test]
    fn configure_loom_helper_relative_path_rejected_with_warning() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_helper".to_string(), "bin/loom-core-snapshot".to_string());
        let warnings = lc.configure(&m);
        assert_eq!(lc.command_sources()[0].argv[0], SNAPSHOT_HELPER);
        assert!(matches!(warnings[0], LoomConfigWarning::HelperNotAbsolute { .. }));
    }

    #[test]
    fn configure_loom_helper_bare_slash_rejected() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_helper".to_string(), "/".to_string());
        let warnings = lc.configure(&m);
        assert_eq!(lc.command_sources()[0].argv[0], SNAPSHOT_HELPER);
        assert!(matches!(warnings[0], LoomConfigWarning::HelperNotAbsolute { .. }));
    }

    #[test]
    fn configure_loom_panes_valid_subset_restricts_pane_order() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_panes".to_string(), "law,engines".to_string());
        let warnings = lc.configure(&m);
        assert!(warnings.is_empty());
        assert_eq!(lc.pane_order, vec![LoomPane::Law, LoomPane::Engines]);
    }

    #[test]
    fn configure_loom_panes_all_unknown_falls_back_with_warning() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_panes".to_string(), "bogus,nonsense".to_string());
        let warnings = lc.configure(&m);
        assert_eq!(lc.pane_order, ALL_PANES.to_vec());
        assert!(matches!(warnings[0], LoomConfigWarning::PanesEmpty { .. }));
    }

    #[test]
    fn configure_loom_panes_mixed_known_unknown_keeps_only_known() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_panes".to_string(), "routes,bogus,queue".to_string());
        let warnings = lc.configure(&m);
        assert!(warnings.is_empty());
        assert_eq!(lc.pane_order, vec![LoomPane::Routes, LoomPane::Queue]);
    }

    #[test]
    fn configure_multiple_keys_accumulate_independent_warnings() {
        let mut lc = LoomCore::new();
        let mut m = BTreeMap::new();
        m.insert("loom_poll".to_string(), "bogus".to_string());
        m.insert("loom_helper".to_string(), "relative/path".to_string());
        m.insert("loom_panes".to_string(), "nope".to_string());
        let warnings = lc.configure(&m);
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn configure_re_snaps_active_pane_when_it_leaves_restricted_order() {
        let mut lc = LoomCore::new();
        lc.pane = LoomPane::Queue;
        let mut m = BTreeMap::new();
        m.insert("loom_panes".to_string(), "routes,law".to_string());
        let _ = lc.configure(&m);
        assert_eq!(lc.pane, LoomPane::Routes, "active pane snaps to the new order's head");
    }

    // ── LoomPane helpers ──────────────────────────────────────────────────────────

    #[test]
    fn pane_index_round_trips_through_from_index() {
        for pane in ALL_PANES {
            let idx = pane.index();
            assert_eq!(LoomPane::from_index(idx), Some(pane));
        }
    }

    #[test]
    fn from_index_out_of_range_is_none() {
        assert_eq!(LoomPane::from_index(5), None);
        assert_eq!(LoomPane::from_index(99), None);
    }

    #[test]
    fn from_label_is_case_and_whitespace_insensitive() {
        assert_eq!(LoomPane::from_label(" Routes "), Some(LoomPane::Routes));
        assert_eq!(LoomPane::from_label("ENGINES"), Some(LoomPane::Engines));
        assert_eq!(LoomPane::from_label("QuEuE"), Some(LoomPane::Queue));
    }

    #[test]
    fn from_label_unknown_is_none() {
        assert_eq!(LoomPane::from_label("nonexistent"), None);
    }

    #[test]
    fn labels_are_distinct_uppercase_tokens() {
        let labels: Vec<&str> = ALL_PANES.iter().map(|p| p.label()).collect();
        for l in &labels {
            assert_eq!(*l, l.to_ascii_uppercase());
        }
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), labels.len(), "labels must be unique");
    }

    #[test]
    fn default_pane_is_routes() {
        assert_eq!(LoomPane::default(), LoomPane::Routes);
    }

    // ── scroll_window helper (direct) ────────────────────────────────────────────

    #[test]
    fn scroll_window_empty_list_is_zero_zero() {
        assert_eq!(scroll_window(0, 5, 3), (0, 0));
    }

    #[test]
    fn scroll_window_zero_window_is_zero_zero() {
        assert_eq!(scroll_window(10, 0, 0), (0, 0));
    }

    #[test]
    fn scroll_window_window_larger_than_list_shows_whole_list() {
        assert_eq!(scroll_window(3, 10, 0), (0, 3));
    }

    #[test]
    fn scroll_window_offset_beyond_max_clamps() {
        assert_eq!(scroll_window(10, 3, 999), (7, 10));
    }

    #[test]
    fn scroll_window_normal_windowing() {
        assert_eq!(scroll_window(10, 3, 2), (2, 5));
    }

    // ── render marker strings / footer ────────────────────────────────────────────

    #[test]
    fn footer_witness_only_text_is_present_on_every_pane() {
        let mut lc = loaded();
        for _ in 0..5 {
            let joined = joined(&lc);
            assert!(joined.contains("witness-only \u{2014} dispatch: just loom-dispatch"));
            lc.handle_event(&keyp('p'));
        }
    }

    #[test]
    fn key_hint_footer_present() {
        let lc = loaded();
        let joined = joined(&lc);
        assert!(joined.contains("[p]ane"));
        assert!(joined.contains("[j/k]scroll"));
        assert!(joined.contains("[l]expand"));
        assert!(joined.contains("[g]top"));
    }

    #[test]
    fn tab_bar_shows_all_five_pane_labels() {
        let joined = joined(&loaded());
        for pane in ALL_PANES {
            assert!(joined.contains(pane.label()));
        }
    }

    #[test]
    fn route_hash_renders_verbatim_not_truncated_or_rehashed() {
        let lc = loaded();
        assert!(joined(&lc).contains("a91f0000deadbeef"));
    }

    #[test]
    fn no_orac_or_port_8133_reference_in_render_output() {
        // LC-B2: ORAC is never consulted by this witness. This is a behavioural
        // proxy for the source-level grep gate (which covers the file itself).
        let lc = loaded();
        let joined = joined(&lc);
        assert!(!joined.to_ascii_lowercase().contains("orac"));
        assert!(!joined.contains("8133"));
    }

    // ── LAW pane glyphs ───────────────────────────────────────────────────────────

    #[test]
    fn law_ok_status_renders_green_check() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"law": {"contract": "OK"}})));
        lc.handle_event(&keyp('p')); // -> LAW
        let joined = joined(&lc);
        assert!(joined.contains(GRN));
        assert!(joined.contains("OK"));
    }

    #[test]
    fn law_empty_status_renders_dim_unknown() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"law": {}})));
        lc.handle_event(&keyp('p'));
        assert!(joined(&lc).contains("unknown"));
    }

    #[test]
    fn law_failed_status_renders_red_cross_with_raw_text() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"law": {"contract": "FAILED"}})));
        lc.handle_event(&keyp('p'));
        let joined = joined(&lc);
        assert!(joined.contains(RED));
        assert!(joined.contains("FAILED"));
    }

    #[test]
    fn law_checked_at_timestamp_rendered() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"law": {"checked_at": 1_751_499_999_u64}})));
        lc.handle_event(&keyp('p'));
        assert!(joined(&lc).contains("1751499999"));
    }

    // ── engines pane ──────────────────────────────────────────────────────────────

    #[test]
    fn engines_pane_shows_wfe_wfe2_lcm() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"engines": {"wfe": true, "wfe2": false, "lcm": "degraded-ok"}})
        ));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        let joined = joined(&lc);
        assert!(joined.contains("WFE"));
        assert!(joined.contains("degraded-ok"));
    }

    #[test]
    fn engines_pane_empty_lcm_renders_dash() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"engines": {}})));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains(&format!("LCM {D}-{R}")));
    }

    #[test]
    fn engines_pane_no_arming_shows_placeholder() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"engines": {"wfe": true}})));
        for _ in 0..3 {
            lc.handle_event(&keyp('p'));
        }
        assert!(joined(&lc).contains("no arming keys observed"));
    }

    // ── fibers pane empty states ──────────────────────────────────────────────────

    #[test]
    fn fibers_pane_no_campaigns_shows_placeholder() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(&serde_json::json!({"fibers": {"campaigns": []}})));
        lc.handle_event(&keyp('p'));
        lc.handle_event(&keyp('p'));
        assert!(joined(&lc).contains("no campaigns observed"));
    }

    #[test]
    fn fibers_truncated_flag_renders_upstream_note() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"fibers": {"campaigns": [{"name":"c","nodes":1}], "truncated": true}})
        ));
        lc.handle_event(&keyp('p'));
        lc.handle_event(&keyp('p'));
        assert!(joined(&lc).contains("fibers.truncated"));
    }

    #[test]
    fn fibers_expanded_shows_root_ts_line() {
        let mut lc = LoomCore::new();
        assert!(lc.apply_value(
            &serde_json::json!({"fibers": {"campaigns": [{"name":"c","nodes":1,"root_ts":555}]}})
        ));
        lc.handle_event(&keyp('p'));
        lc.handle_event(&keyp('p'));
        assert!(!joined(&lc).contains("root_ts=555"));
        lc.handle_event(&keyp('l'));
        assert!(joined(&lc).contains("root_ts=555"));
    }

    // ── queue pane empty state ────────────────────────────────────────────────────

    #[test]
    fn queue_pane_empty_shows_placeholder() {
        let lc = loaded(); // golden has a non-empty queue; use a fresh empty one instead
        let mut empty = LoomCore::new();
        assert!(empty.apply_value(&serde_json::json!({"queue": []})));
        for _ in 0..4 {
            empty.handle_event(&keyp('p'));
        }
        assert!(joined(&empty).contains("queue empty"));
        // sanity: golden's queue is non-empty, contrasting case
        assert!(!lc.snapshot.queue.is_empty());
    }

    // ── serialize / restore ───────────────────────────────────────────────────────

    #[test]
    fn serialize_restore_round_trips_view_cursor() {
        let mut lc = loaded();
        lc.pane = LoomPane::Queue;
        lc.scroll[LoomPane::Queue.index()] = 3;
        lc.expanded = true;
        let state = lc.serialize_state().expect("serialize");
        let mut fresh = LoomCore::new();
        fresh.restore_state(&state);
        assert_eq!(fresh.pane, LoomPane::Queue);
        assert_eq!(fresh.scroll[LoomPane::Queue.index()], 3);
        assert!(fresh.expanded);
    }

    #[test]
    fn restore_state_ignores_garbage() {
        let mut lc = loaded();
        lc.pane = LoomPane::Engines;
        lc.restore_state("not a tuple");
        assert_eq!(lc.pane, LoomPane::Engines, "garbage restore leaves cursor intact");
    }

    #[test]
    fn restore_does_not_resurrect_snapshot_data() {
        let lc = loaded();
        let state = lc.serialize_state().unwrap();
        let mut fresh = LoomCore::new();
        fresh.restore_state(&state);
        assert!(fresh.snapshot.kernel.recent_routes.is_empty());
    }

    #[test]
    fn restore_out_of_range_pane_index_falls_back_to_default() {
        // Hand-craft a state tuple with an invalid pane index (defensive parse).
        let state = serde_json::to_string(&(99_usize, [0usize; 5], false)).unwrap();
        let mut lc = LoomCore::new();
        lc.pane = LoomPane::Queue;
        lc.restore_state(&state);
        assert_eq!(lc.pane, LoomPane::Routes, "out-of-range index falls back to default");
    }

    // ── never panics across dims ──────────────────────────────────────────────────

    #[test]
    fn render_never_panics_across_tiny_and_wide_dims() {
        let lc = loaded();
        for (r, c) in [(0, 0), (1, 1), (2, 10), (5, 200), (60, 300)] {
            let _ = lc.render(r, c);
        }
    }

    #[test]
    fn render_never_panics_on_every_pane_with_full_golden_data() {
        let mut lc = loaded();
        for _ in 0..5 {
            let _ = lc.render(24, 100);
            lc.handle_event(&keyp('l'));
            let _ = lc.render(24, 100);
            lc.handle_event(&keyp('p'));
        }
    }

    #[test]
    fn render_never_panics_on_empty_state() {
        let lc = LoomCore::new();
        for (r, c) in [(0, 0), (1, 1), (10, 50)] {
            let _ = lc.render(r, c);
        }
    }
}
