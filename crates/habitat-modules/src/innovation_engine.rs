//! `innovation_engine` — the WITNESS module for the Idea-Lifecycle / Triad
//! Innovation Engine control surface (S1009146). Renders the TAILWRIGHT
//! archive digest, the persona genome roster, the mutation-seed physiology
//! board, and the promotion queue — all from ONE read-only aggregator,
//! `bin/innovation-snapshot`, polled as a [`CommandSource`] on the
//! `innovation_snapshot` tag. Design contract:
//! `ai_docs/plugin-plans/TRIAD_INNOVATION_ENGINE_SPEC_S1009146.md` §5-§6 +
//! `TRIAD_INNOVATION_ENGINE_SCHEMATICS_S1009146.md` (IE-S1..S5 / IE-B1..B5).
//!
//! # Panes (tabbed, `'p'` cycles)
//!
//! | Pane | Content |
//! |------|---------|
//! | IDEAS | N-LADDER archive digest (`ideas`) + TAILWRIGHT archive status (`tailwright`) |
//! | PERSONAS | genome roster (`personas`) — id, dispatchable flag, role, geometry |
//! | SEEDS | mutation-seed physiology board (`seeds`) — nominally 15 rows: id/class/arming/state |
//! | PROMOTIONS | promotion queue (`promotions`) + verdict-entropy brake status |
//!
//! # Boundary (witness, never actor)
//!
//! This module performs ZERO writes to any substrate — it only renders what the
//! read-only helper observed. One pipe name is structurally refused at the host
//! layer (`habitat-plugin::main::pipe()`), never reaching this module:
//! [`INNOV_PROMOTE_PIPE`] always NACKs with [`INNOV_PROMOTE_NACK`] (exact string
//! — host-testable here so the plugin binary and this module can never drift on
//! the reply text). Promotion landing is a Luke-gated `just` recipe outside the
//! WASM boundary; the plugin never proposes, never lands, never arms.
//!
//! # Failure posture
//!
//! Every wire field is `#[serde(default)]` (drift-tolerant). A malformed
//! snapshot payload is never applied — the last good snapshot is retained and
//! a dim parse-error line renders instead of panicking. Ingestion-time caps
//! (`*_INGEST_CAP` constants) bound memory even if a rogue helper returns an
//! unbounded array; render-time caps (`*_RENDER_CAP` constants) match the
//! design contract's `ideas ≤64 / personas ≤48 / seeds 15 / promotions ≤32`
//! figures, each with a `+N more` note when the list overruns its window.

use habitat_core::config::ModuleConfig;
use habitat_core::events::{EventCategory, HabitatEvent};
use habitat_core::module::{CommandSource, DataSource, HabitatModule};
use habitat_core::render::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt::Write as _;

// ── pipe contract (host-testable NACK const, S1009146 §5) ──────────────────────

/// Pipe name a promotion-landing attempt might target — always `NACKed`. The
/// plugin never lands a promotion; execution rides `just innov-promote <uuid>`
/// (Luke-gated) outside the WASM boundary.
pub const INNOV_PROMOTE_PIPE: &str = "innov-promote";
/// Exact NACK reply for [`INNOV_PROMOTE_PIPE`]. `habitat-plugin::main` replies
/// with this literal string via `cli_pipe_output` — never a JSON envelope,
/// never paraphrased — so operator scripts can match on it verbatim.
pub const INNOV_PROMOTE_NACK: &str =
    "NACK use: just innov-promote <uuid> (Luke-gated landing) — witness never promotes";

// ── module identity / feed constants ────────────────────────────────────────────

/// `BridgeData`/`CommandSource` tag the snapshot arrives under.
const SNAPSHOT_TAG: &str = "innovation_snapshot";
/// Absolute path to the read-only aggregator (`run_command` execs argv directly —
/// no shell, no `$PATH`/`~` expansion, so the path must be absolute).
const SNAPSHOT_HELPER: &str = "/home/louranicas/claude-code-workspace/bin/innovation-snapshot";
/// Default self-poll cadence in seconds — same figure and same `kernel_poll`
/// config field the sibling `loom_core` witness uses (existing config
/// precedent; no new config key introduced by this module).
const DEFAULT_POLL_SECS: f64 = 5.0;
/// `id()`/`version()` string.
const MODULE_VERSION: &str = "0.1.0";

// ── caps (ingestion = defensive DoS backstop; render = design-contract figures) ─

/// Defensive ingestion cap for `ideas` (design contract renders at most 64).
const IDEAS_INGEST_CAP: usize = 256;
/// Render cap for the IDEAS pane (design contract: "ideas ≤64").
const IDEAS_RENDER_CAP: usize = 64;
/// Defensive ingestion cap for `personas`.
const PERSONAS_INGEST_CAP: usize = 128;
/// Render cap for the PERSONAS pane (design contract: "personas ≤48").
const PERSONAS_RENDER_CAP: usize = 48;
/// Defensive ingestion cap for `seeds` (nominal physiology board is exactly 15).
const SEEDS_INGEST_CAP: usize = 64;
/// Render cap for the SEEDS pane (design contract: "seeds 15").
const SEEDS_RENDER_CAP: usize = 15;
/// Defensive ingestion cap for `promotions`.
const PROMOTIONS_INGEST_CAP: usize = 128;
/// Render cap for the PROMOTIONS pane (design contract: "promotions ≤32").
const PROMOTIONS_RENDER_CAP: usize = 32;

// ── wire types (v1 shape, every field `#[serde(default)]`) ──────────────────────

/// One row of the mutation-seed physiology board (`seed-model.mutations.toml`
/// v1 setpoints — 9 physiology fields plus arming/state).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct SeedRow {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub fitness_signal: String,
    #[serde(default)]
    pub inhibitor_signal: String,
    #[serde(default)]
    pub decay: String,
    #[serde(default)]
    pub blast_radius: String,
    #[serde(default)]
    pub receipt_class: String,
    #[serde(default)]
    pub anti_goodhart_probe: String,
    #[serde(default)]
    pub rollback_plan: String,
    #[serde(default)]
    pub arming_required: bool,
    #[serde(default)]
    pub state: String,
}

/// One persona genome roster row (`PERSONA_MANIFEST.json` + genome file stats).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PersonaRow {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub dispatchable: bool,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub geometry: String,
    #[serde(default)]
    pub safety_class: String,
    #[serde(default)]
    pub genome_sha: String,
}

/// One N-LADDER archive digest row.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct IdeaRow {
    #[serde(default)]
    pub seed: String,
    #[serde(default)]
    pub stratum: String,
    #[serde(default)]
    pub novelty: f64,
    #[serde(default)]
    pub judge: String,
    #[serde(default)]
    pub refuted: bool,
}

/// TAILWRIGHT archive status as observed by the snapshot helper (read verbs
/// only — `status`/`dissent-status`; the helper degrades honestly on an
/// absent archive rather than dressing it).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct TailwrightStatus {
    #[serde(default)]
    pub status_exit: i32,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub degraded: bool,
    #[serde(default)]
    pub note: String,
}

/// One promotion-queue row (`atuin kv list triad.promotion.*`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PromotionRow {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub state: String,
}

/// Verdict-entropy brake status (IE-B4: panel rubber-stamping guard). `window`
/// and `threshold` are render-only placeholders pending a ratified tolerance
/// setting (Ledger Q3) — both are `null` on the wire until then.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct VerdictEntropy {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default)]
    pub threshold: Option<f64>,
    #[serde(default)]
    pub note: String,
}

/// The full `v1` snapshot document produced by `bin/innovation-snapshot`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct InnovationSnapshot {
    #[serde(default)]
    pub v: u32,
    #[serde(default)]
    pub ts: u64,
    #[serde(default)]
    pub seeds: Vec<SeedRow>,
    #[serde(default)]
    pub personas: Vec<PersonaRow>,
    #[serde(default)]
    pub ideas: Vec<IdeaRow>,
    #[serde(default)]
    pub tailwright: TailwrightStatus,
    #[serde(default)]
    pub promotions: Vec<PromotionRow>,
    #[serde(default)]
    pub arming: String,
    #[serde(default)]
    pub wfe: bool,
    #[serde(default)]
    pub verdict_entropy: VerdictEntropy,
    #[serde(default)]
    pub errors: Vec<String>,
}

// ── pane state machine ───────────────────────────────────────────────────────────

/// The four cockpit panes, cycled by `'p'`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InnovationPane {
    #[default]
    Ideas,
    Personas,
    Seeds,
    Promotions,
}

/// Fixed canonical pane order (the `'p'`-cycle order and the tab-bar render order).
const ALL_PANES: [InnovationPane; 4] = [
    InnovationPane::Ideas,
    InnovationPane::Personas,
    InnovationPane::Seeds,
    InnovationPane::Promotions,
];

impl InnovationPane {
    /// Stable index into the module's per-pane `scroll` array.
    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Ideas => 0,
            Self::Personas => 1,
            Self::Seeds => 2,
            Self::Promotions => 3,
        }
    }

    /// Inverse of [`InnovationPane::index`] (used to restore persisted view state).
    #[must_use]
    pub fn from_index(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(Self::Ideas),
            1 => Some(Self::Personas),
            2 => Some(Self::Seeds),
            3 => Some(Self::Promotions),
            _ => None,
        }
    }

    /// Tab-bar label (uppercase, matches the design contract's render mock).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Ideas => "IDEAS",
            Self::Personas => "PERSONAS",
            Self::Seeds => "SEEDS",
            Self::Promotions => "PROMOTIONS",
        }
    }
}

/// Strips ANSI/control-character injection risk from untrusted snapshot
/// text before it ever reaches a rendered line (S1009146 W3 F-7).
///
/// Every ASCII control character (`0x00..=0x1F`, `0x7F`) is removed
/// outright — most importantly a raw newline, which could otherwise split
/// one rendered row into several, or a bare `ESC` used to open a
/// non-CSI escape. Any ANSI CSI escape sequence (`ESC` `[` ... final byte)
/// is removed as a whole run — including its parameter bytes — rather than
/// leaving stray digits/`;` characters behind once the `ESC` itself is
/// dropped.
///
/// Applied once at ingestion ([`InnovationEngine::apply_value`] via
/// [`InnovationEngine::sanitize_snapshot`]) to every free-text field this
/// witness renders — directly or via `truncate()` — across all four panes
/// (see [`InnovationEngine::sanitize_snapshot`] for the full field list),
/// so this module's own `render_*` methods can keep interpolating the
/// legitimate ANSI color constants (`GRN`, `RED`, ...) around already-clean
/// text without a second pass.
#[must_use]
fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1B}' {
            if chars.peek() == Some(&'[') {
                chars.next(); // consume '['
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break; // final byte consumed — sequence done
                    }
                    // else: a parameter/intermediate byte — drop it too
                }
            }
            // a bare ESC (or an unterminated CSI run-off) is simply dropped
            continue;
        }
        let code = ch as u32;
        if code < 0x20 || code == 0x7F {
            continue; // every other ASCII control character
        }
        out.push(ch);
    }
    out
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

/// The `innovation_engine` module state: the last-applied snapshot plus the
/// tabbed-pane view cursor (active pane, per-pane scroll offset, expand flag).
pub struct InnovationEngine {
    snapshot: InnovationSnapshot,
    pane: InnovationPane,
    scroll: [usize; 4],
    expanded: bool,
    ticks_since_data: u64,
    poll_secs: f64,
    parse_error: Option<String>,
}

impl InnovationEngine {
    /// Construct an empty cockpit (no snapshot until the first self-poll returns).
    #[must_use]
    pub fn new() -> Self {
        Self {
            snapshot: InnovationSnapshot::default(),
            pane: InnovationPane::Ideas,
            scroll: [0; 4],
            expanded: false,
            ticks_since_data: 0,
            poll_secs: DEFAULT_POLL_SECS,
            parse_error: None,
        }
    }

    /// Replace the snapshot from an already-parsed JSON value (the `CommandSource`
    /// `BridgeData` path). Returns `true` if it deserialised into an
    /// [`InnovationSnapshot`]; on failure the prior snapshot is retained and a
    /// parse-error line renders.
    fn apply_value(&mut self, value: &Value) -> bool {
        match serde_json::from_value::<InnovationSnapshot>(value.clone()) {
            Ok(mut snap) => {
                Self::cap_ingestion(&mut snap);
                Self::sanitize_snapshot(&mut snap);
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
    fn cap_ingestion(snap: &mut InnovationSnapshot) {
        snap.ideas.truncate(IDEAS_INGEST_CAP);
        snap.personas.truncate(PERSONAS_INGEST_CAP);
        snap.seeds.truncate(SEEDS_INGEST_CAP);
        snap.promotions.truncate(PROMOTIONS_INGEST_CAP);
    }

    /// Neutralizes ANSI/control-character injection ([`sanitize`]) in
    /// **every** spec/helper-derived free-text field that reaches any
    /// `render_*` method, on any of the four panes (S1009146 W3 F-7;
    /// coverage extended post cross-family challenge to close the gap
    /// where only 5 of the ~26 rendered string fields were sanitized):
    /// `tailwright.summary` and `.note`; every [`IdeaRow`] string field
    /// (`seed`, `stratum`, `judge`); every [`SeedRow`] string field (`id`,
    /// `class`, `fitness_signal`, `inhibitor_signal`, `decay`,
    /// `blast_radius`, `receipt_class`, `anti_goodhart_probe`,
    /// `rollback_plan`, `state`); every [`PersonaRow`] string field (`id`,
    /// `role`, `geometry`, `safety_class`, `genome_sha`); every
    /// [`PromotionRow`] string field (`id`, `target`, `verdict`, `state`);
    /// and `verdict_entropy.state` / `.note`. Applied once at ingestion so
    /// every `render_*` method downstream sees already-clean text — none
    /// of them need a second sanitizing pass, and this module's own
    /// literal ANSI palette (`GRN`, `RED`, ...) is untouched since it is
    /// never routed through this function.
    fn sanitize_snapshot(snap: &mut InnovationSnapshot) {
        snap.tailwright.summary = sanitize(&snap.tailwright.summary);
        snap.tailwright.note = sanitize(&snap.tailwright.note);
        for row in &mut snap.ideas {
            row.seed = sanitize(&row.seed);
            row.stratum = sanitize(&row.stratum);
            row.judge = sanitize(&row.judge);
        }
        for row in &mut snap.seeds {
            row.id = sanitize(&row.id);
            row.class = sanitize(&row.class);
            row.fitness_signal = sanitize(&row.fitness_signal);
            row.inhibitor_signal = sanitize(&row.inhibitor_signal);
            row.decay = sanitize(&row.decay);
            row.blast_radius = sanitize(&row.blast_radius);
            row.receipt_class = sanitize(&row.receipt_class);
            row.anti_goodhart_probe = sanitize(&row.anti_goodhart_probe);
            row.rollback_plan = sanitize(&row.rollback_plan);
            row.state = sanitize(&row.state);
        }
        for row in &mut snap.personas {
            row.id = sanitize(&row.id);
            row.role = sanitize(&row.role);
            row.geometry = sanitize(&row.geometry);
            row.safety_class = sanitize(&row.safety_class);
            row.genome_sha = sanitize(&row.genome_sha);
        }
        for row in &mut snap.promotions {
            row.id = sanitize(&row.id);
            row.target = sanitize(&row.target);
            row.verdict = sanitize(&row.verdict);
            row.state = sanitize(&row.state);
        }
        snap.verdict_entropy.state = sanitize(&snap.verdict_entropy.state);
        snap.verdict_entropy.note = sanitize(&snap.verdict_entropy.note);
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

    /// The scrollable-list length for `pane`.
    fn len_for(&self, pane: InnovationPane) -> usize {
        match pane {
            InnovationPane::Ideas => self.snapshot.ideas.len(),
            InnovationPane::Personas => self.snapshot.personas.len(),
            InnovationPane::Seeds => self.snapshot.seeds.len(),
            InnovationPane::Promotions => self.snapshot.promotions.len(),
        }
    }

    /// The render window size for `pane` (fixed cap; `'l'`/Enter reveals extra
    /// per-row detail rather than a wider window — see the individual
    /// `render_*` methods).
    fn window_for(pane: InnovationPane) -> usize {
        match pane {
            InnovationPane::Ideas => IDEAS_RENDER_CAP,
            InnovationPane::Personas => PERSONAS_RENDER_CAP,
            InnovationPane::Seeds => SEEDS_RENDER_CAP,
            InnovationPane::Promotions => PROMOTIONS_RENDER_CAP,
        }
    }

    /// Maximum scroll offset for `pane` given its current length and window.
    fn max_scroll_for(&self, pane: InnovationPane) -> usize {
        let len = self.len_for(pane);
        let window = Self::window_for(pane).min(len);
        len.saturating_sub(window)
    }

    /// Cycle to the next pane in [`ALL_PANES`] (wrapping); resets `expanded`
    /// (an expand flag belongs to the pane that was active when it was set).
    fn cycle_pane(&mut self) {
        let cur = self.pane.index();
        let next = (cur + 1) % ALL_PANES.len();
        self.pane = ALL_PANES[next];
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
            // 'l' and Enter ('\n') both expand — mirrors `loom_core`'s
            // always-available expand key.
            'l' | '\n' => {
                if self.expanded {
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

    fn render_ideas(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let t = &self.snapshot.tailwright;
        let wfe_glyph = if self.snapshot.wfe {
            format!("{GRN}{ICON_CHECK}{R}")
        } else {
            format!("{RED}{ICON_CROSS}{R}")
        };
        // Honest health render (S1009146 cross-family challenge close):
        // `status_exit` is fired independently of `degraded` so a helper
        // that exits non-zero but under-reports `degraded: false` (an
        // inconsistent/buggy helper) is still surfaced — the marker fires
        // on EITHER signal, never only the one the helper chose to set.
        let degraded_tag = if t.status_exit != 0 || t.degraded {
            format!(" {RED}[DEGRADED archive exit={}]{R}", t.status_exit)
        } else {
            String::new()
        };
        let ideas = &self.snapshot.ideas;
        let len = ideas.len();
        lines.push(RenderLine::new(format!(
            " IDEAS {D}{len} archived{R} WFE {wfe_glyph}{degraded_tag}"
        )));
        if !t.summary.is_empty() {
            lines.push(RenderLine::new(format!(
                " {D}tailwright: {}{R}",
                truncate(&t.summary, w.saturating_sub(15).max(8))
            )));
        }
        if t.degraded && !t.note.is_empty() {
            lines.push(RenderLine::new(format!(
                " {D}{}{R}",
                truncate(&t.note, w.saturating_sub(4).max(8))
            )));
        }

        let window = IDEAS_RENDER_CAP.min(body_budget.max(1));
        let (start, end) = scroll_window(len, window, self.scroll[InnovationPane::Ideas.index()]);
        for row in &ideas[start..end] {
            let judge_col = match row.judge.as_str() {
                "PASS" => GRN,
                "FAIL" => RED,
                _ => D,
            };
            let refuted_tag = if row.refuted {
                format!(" {RED}[refuted]{R}")
            } else {
                String::new()
            };
            lines.push(RenderLine::new(format!(
                " {} {D}{}{R} {judge_col}{}{R} novelty={:.2}{refuted_tag}",
                truncate(&row.seed, w.saturating_sub(60).max(10)),
                truncate(&row.stratum, 14),
                row.judge,
                row.novelty,
            )));
        }
        if len > end {
            lines.push(RenderLine::new(format!(" {D}+{} more{R}", len - end)));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no ideas archived yet{R}")));
        }
    }

    fn render_personas(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let personas = &self.snapshot.personas;
        let len = personas.len();
        lines.push(RenderLine::new(format!(" PERSONAS {D}{len} genomes{R}")));

        let window = PERSONAS_RENDER_CAP.min(body_budget.max(1));
        let (start, end) =
            scroll_window(len, window, self.scroll[InnovationPane::Personas.index()]);
        for p in &personas[start..end] {
            let disp = if p.dispatchable {
                format!("{GRN}{ICON_CHECK}{R}")
            } else {
                format!("{D}{ICON_CROSS}{R}")
            };
            lines.push(RenderLine::new(format!(
                " {disp} {} {D}{} / {}{R}",
                truncate(&p.id, w.saturating_sub(40).max(10)),
                truncate(&p.role, 16),
                truncate(&p.geometry, 14),
            )));
            if self.expanded {
                lines.push(RenderLine::new(format!(
                    "   {D}safety={} sha={}{R}",
                    truncate(&p.safety_class, 16),
                    truncate(&p.genome_sha, 16),
                )));
            }
        }
        if len > end {
            lines.push(RenderLine::new(format!(" {D}+{} more{R}", len - end)));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no personas observed{R}")));
        }
    }

    fn render_seeds(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let seeds = &self.snapshot.seeds;
        let len = seeds.len();
        lines.push(RenderLine::new(format!(
            " SEEDS {D}{len} physiology rows{R}"
        )));

        let window = SEEDS_RENDER_CAP.min(body_budget.max(1));
        let (start, end) = scroll_window(len, window, self.scroll[InnovationPane::Seeds.index()]);
        for s in &seeds[start..end] {
            let arm = if s.arming_required {
                format!("{YEL}ARM{R}")
            } else {
                format!("{D}auto{R}")
            };
            let state_col = match s.state.as_str() {
                "dormant" => D,
                "active" => CYN,
                "promoted" => GRN,
                _ => YEL,
            };
            lines.push(RenderLine::new(format!(
                " {} {D}{}{R} {arm} {state_col}{}{R}",
                truncate(&s.id, w.saturating_sub(50).max(10)),
                truncate(&s.class, 20),
                s.state,
            )));
            if self.expanded {
                lines.push(RenderLine::new(format!(
                    "   {D}fit={} inhib={} decay={}{R}",
                    truncate(&s.fitness_signal, 16),
                    truncate(&s.inhibitor_signal, 16),
                    truncate(&s.decay, 12),
                )));
                lines.push(RenderLine::new(format!(
                    "   {D}blast={} receipt={} probe={}{R}",
                    truncate(&s.blast_radius, 12),
                    truncate(&s.receipt_class, 12),
                    truncate(&s.anti_goodhart_probe, 20),
                )));
                lines.push(RenderLine::new(format!(
                    "   {D}rollback={}{R}",
                    truncate(&s.rollback_plan, 40),
                )));
            }
        }
        if len > end {
            lines.push(RenderLine::new(format!(" {D}+{} more{R}", len - end)));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no seeds observed{R}")));
        }
    }

    fn render_promotions(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let ve = &self.snapshot.verdict_entropy;
        if ve.state.eq_ignore_ascii_case("dormant") {
            lines.push(RenderLine::new(format!(
                " {D}entropy brake: dormant (IE-D2 pending){R}"
            )));
        } else if !ve.state.is_empty() {
            lines.push(RenderLine::new(format!(
                " {YEL}entropy: {}{R}",
                truncate(&ve.state, 24)
            )));
        }

        let rows = &self.snapshot.promotions;
        let len = rows.len();
        lines.push(RenderLine::new(format!(" PROMOTIONS {D}{len} queued{R}")));

        let arming_not_set =
            self.snapshot.arming.is_empty() || self.snapshot.arming.eq_ignore_ascii_case("not-set");
        let window = PROMOTIONS_RENDER_CAP.min(body_budget.max(1));
        let (start, end) =
            scroll_window(len, window, self.scroll[InnovationPane::Promotions.index()]);
        for row in &rows[start..end] {
            let verdict_disp = if row.verdict.is_empty() {
                if arming_not_set {
                    format!("{YEL}[?] blocked{R} {D}(factory.authorize.plugin-triad not-set){R}")
                } else {
                    format!("{YEL}[?] blocked{R}")
                }
            } else {
                row.verdict.clone()
            };
            let state_col = match row.state.as_str() {
                "landed" | "sealed" => GRN,
                "blocked" | "archived" => RED,
                "proposed" => D,
                _ => YEL,
            };
            lines.push(RenderLine::new(format!(
                " {} {state_col}{}{R} {D}->{}{R} {verdict_disp}",
                truncate(&row.id, w.saturating_sub(60).max(10)),
                row.state,
                truncate(&row.target, 16),
            )));
        }
        if len > end {
            lines.push(RenderLine::new(format!(" {D}+{} more{R}", len - end)));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}no promotions queued{R}")));
        }
        if self.expanded && !ve.note.is_empty() {
            lines.push(RenderLine::new(format!(
                " {D}entropy note: {}{R}",
                truncate(&ve.note, w.saturating_sub(20).max(8))
            )));
        }
    }
}

impl Default for InnovationEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl HabitatModule for InnovationEngine {
    fn id(&self) -> &'static str {
        "innovation_engine"
    }

    fn version(&self) -> &'static str {
        MODULE_VERSION
    }

    fn init(&mut self, config: &ModuleConfig) {
        self.poll_secs = config.kernel_poll;
    }

    fn handle_event(&mut self, event: &HabitatEvent) -> bool {
        match event {
            HabitatEvent::BridgeData { tag, data, .. } if tag == SNAPSHOT_TAG => {
                self.apply_value(data)
            }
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
            " {B}{CYN}INNOVATION ENGINE{R} {D}v{MODULE_VERSION}{R}{err_tag}{}",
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
            InnovationPane::Ideas => self.render_ideas(&mut lines, w, body_budget),
            InnovationPane::Personas => self.render_personas(&mut lines, w, body_budget),
            InnovationPane::Seeds => self.render_seeds(&mut lines, w, body_budget),
            InnovationPane::Promotions => self.render_promotions(&mut lines, w, body_budget),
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
            " {D}witness-only \u{2014} promote: just innov-promote (Luke-gated){R}"
        )));

        lines
    }

    fn serialize_state(&self) -> Option<String> {
        // Persist only the lightweight view cursor; the snapshot re-feeds on resume.
        serde_json::to_string(&(self.pane.index(), self.scroll, self.expanded)).ok()
    }

    fn restore_state(&mut self, state: &str) {
        if let Ok((idx, scroll, expanded)) =
            serde_json::from_str::<(usize, [usize; 4], bool)>(state)
        {
            self.pane = InnovationPane::from_index(idx).unwrap_or_default();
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
            argv: vec![SNAPSHOT_HELPER.to_string()],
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
        "seeds": [
            {"id":"s-01","class":"routing-nudge","fitness_signal":"route_accept_rate",
             "inhibitor_signal":"route_reject_rate","decay":"0.02/day","blast_radius":"single-service",
             "receipt_class":"causal","anti_goodhart_probe":"probe-01","rollback_plan":"revert toml row",
             "arming_required": true, "state": "dormant"},
            {"id":"s-02","class":"persona-tune","fitness_signal":"panel_pass_rate",
             "inhibitor_signal":"panel_refute_rate","decay":"0.01/day","blast_radius":"persona-pool",
             "receipt_class":"archive","anti_goodhart_probe":"probe-02","rollback_plan":"restore genome sha",
             "arming_required": false, "state": "active"}
        ],
        "personas": [
            {"id":"archon-7","dispatchable":true,"role":"synthesis","geometry":"hyperbolic",
             "safety_class":"low","genome_sha":"a1b2c3d4e5f60000"},
            {"id":"refuter-2","dispatchable":false,"role":"refuter","geometry":"geodesic",
             "safety_class":"medium","genome_sha":"1122334455667788"}
        ],
        "ideas": [
            {"seed":"stacked-search-loom-v4","stratum":"strata-2","novelty":0.82,"judge":"PASS","refuted":false},
            {"seed":"idea-factory-cache","stratum":"strata-1","novelty":0.41,"judge":"FAIL","refuted":true}
        ],
        "tailwright": {"status_exit": 0, "summary": "archive nominal", "degraded": false, "note": ""},
        "promotions": [
            {"id":"p-01","target":"seed","verdict":"","state":"proposed"},
            {"id":"p-02","target":"genome","verdict":"APPROVE","state":"landed"}
        ],
        "arming": "not-set",
        "wfe": true,
        "verdict_entropy": {"state": "", "window": null, "threshold": null, "note": ""},
        "errors": []
    }"#;

    fn loaded() -> InnovationEngine {
        let mut ie = InnovationEngine::new();
        let v: Value = serde_json::from_str(GOLDEN).expect("golden json");
        assert!(ie.apply_value(&v), "golden fixture must parse");
        ie
    }

    fn bridge(tag: &str, data: Value) -> HabitatEvent {
        HabitatEvent::BridgeData {
            module_id: "innovation_engine".into(),
            tag: tag.into(),
            data,
        }
    }

    fn keyp(k: char) -> HabitatEvent {
        HabitatEvent::KeyPress { key: k }
    }

    fn joined(ie: &InnovationEngine) -> String {
        ie.render(30, 100)
            .iter()
            .map(|l| l.content.as_str())
            .collect::<String>()
    }

    // ── NACK / pipe const (host-testable exact string) ──────────────────────────

    #[test]
    fn innov_promote_nack_is_exact_string() {
        assert_eq!(
            INNOV_PROMOTE_NACK,
            "NACK use: just innov-promote <uuid> (Luke-gated landing) — witness never promotes"
        );
    }

    #[test]
    fn innov_promote_pipe_name_is_exact() {
        assert_eq!(INNOV_PROMOTE_PIPE, "innov-promote");
    }

    #[test]
    fn innov_promote_nack_starts_with_nack_marker() {
        assert!(INNOV_PROMOTE_NACK.starts_with("NACK "));
    }

    #[test]
    fn innov_promote_nack_names_the_witness_never_promotes_boundary() {
        assert!(INNOV_PROMOTE_NACK.contains("witness never promotes"));
    }

    // ── construction / identity ──────────────────────────────────────────────────

    #[test]
    fn new_starts_on_ideas_pane_no_snapshot() {
        let ie = InnovationEngine::new();
        assert_eq!(ie.pane, InnovationPane::Ideas);
        assert!(!ie.expanded);
        assert_eq!(ie.snapshot.seeds.len(), 0);
    }

    #[test]
    fn default_equals_new() {
        let a = InnovationEngine::default();
        assert_eq!(a.pane, InnovationPane::Ideas);
        assert!(!a.expanded);
    }

    #[test]
    fn id_and_version_are_stable() {
        let ie = InnovationEngine::new();
        assert_eq!(ie.id(), "innovation_engine");
        assert_eq!(ie.version(), "0.1.0");
    }

    #[test]
    fn subscriptions_cover_bridge_key_tick_only() {
        let subs = InnovationEngine::new().subscriptions();
        assert!(subs.contains(&EventCategory::BridgeResponse));
        assert!(subs.contains(&EventCategory::KeyPress));
        assert!(subs.contains(&EventCategory::Tick));
        assert!(
            !subs.contains(&EventCategory::PipeCommand),
            "innovation_engine has no module-level pipes; NACK handling lives host-side"
        );
    }

    #[test]
    fn data_sources_is_empty_command_source_fed() {
        assert!(InnovationEngine::new().data_sources().is_empty());
    }

    #[test]
    fn command_sources_declares_the_snapshot_helper() {
        let cs = InnovationEngine::new().command_sources();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].tag, "innovation_snapshot");
        assert_eq!(cs[0].module_id, "innovation_engine");
        assert!(cs[0].argv[0].starts_with('/'), "argv[0] must be absolute");
        assert!(cs[0].argv[0].ends_with("innovation-snapshot"));
        assert!((cs[0].interval_secs - DEFAULT_POLL_SECS).abs() < f64::EPSILON);
    }

    #[test]
    fn init_reads_poll_secs_from_kernel_poll_config_field() {
        let mut ie = InnovationEngine::new();
        let (config, _warnings) = ModuleConfig::from_btree(&{
            let mut m = std::collections::BTreeMap::new();
            m.insert("kernel_poll".to_string(), "12.0".to_string());
            m
        });
        ie.init(&config);
        assert!((ie.poll_secs - 12.0).abs() < f64::EPSILON);
        let cs = ie.command_sources();
        assert!((cs[0].interval_secs - 12.0).abs() < f64::EPSILON);
    }

    // ── golden parse ──────────────────────────────────────────────────────────────

    #[test]
    fn golden_fixture_parses() {
        let ie = loaded();
        assert_eq!(ie.snapshot.v, 1);
        assert_eq!(ie.snapshot.seeds.len(), 2);
        assert_eq!(ie.snapshot.personas.len(), 2);
    }

    #[test]
    fn golden_fixture_has_expected_sections() {
        let ie = loaded();
        assert_eq!(ie.snapshot.ideas.len(), 2);
        assert_eq!(ie.snapshot.promotions.len(), 2);
        assert_eq!(ie.snapshot.tailwright.summary, "archive nominal");
        assert_eq!(ie.snapshot.arming, "not-set");
        assert!(ie.snapshot.wfe);
        assert!(ie.snapshot.errors.is_empty());
    }

    #[test]
    fn empty_object_parses_to_all_defaults() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({})));
        assert_eq!(ie.snapshot.v, 0);
        assert!(ie.snapshot.seeds.is_empty());
        assert!(ie.snapshot.personas.is_empty());
        assert!(ie.snapshot.ideas.is_empty());
        assert!(ie.snapshot.promotions.is_empty());
        assert_eq!(ie.snapshot.arming, "");
        assert!(!ie.snapshot.wfe);
    }

    #[test]
    fn partial_payload_only_seeds_parses_other_sections_default() {
        let mut ie = InnovationEngine::new();
        assert!(
            ie.apply_value(&serde_json::json!({"seeds": [{"id": "s-1", "arming_required": true}]}))
        );
        assert_eq!(ie.snapshot.seeds.len(), 1);
        assert!(ie.snapshot.seeds[0].arming_required);
        assert!(ie.snapshot.personas.is_empty());
        assert!(ie.snapshot.tailwright.summary.is_empty());
    }

    #[test]
    fn malformed_value_ignored_keeps_prior_state() {
        let mut ie = loaded();
        let before = ie.snapshot.seeds.len();
        assert!(!ie.apply_value(&serde_json::json!("not an object")));
        assert_eq!(ie.snapshot.seeds.len(), before);
    }

    #[test]
    fn malformed_value_sets_parse_error() {
        let mut ie = loaded();
        assert!(ie.parse_error.is_none());
        ie.apply_value(&serde_json::json!("garbage"));
        assert!(ie.parse_error.is_some());
    }

    #[test]
    fn successful_reparse_clears_prior_parse_error() {
        let mut ie = loaded();
        ie.apply_value(&serde_json::json!("garbage"));
        assert!(ie.parse_error.is_some());
        let v: Value = serde_json::from_str(GOLDEN).unwrap();
        assert!(ie.apply_value(&v));
        assert!(ie.parse_error.is_none());
    }

    #[test]
    fn drift_tolerant_unknown_top_level_fields() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"v": 2, "future_field": 42, "seeds": [{"id": "s-1"}]})
        ));
        assert_eq!(ie.snapshot.v, 2);
        assert_eq!(ie.snapshot.seeds.len(), 1);
    }

    #[test]
    fn negative_unsigned_field_fails_parse_gracefully() {
        // `v` is u32 — a negative value cannot deserialize; the module must
        // reject (not panic) and retain prior state.
        let mut ie = loaded();
        let before = ie.snapshot.v;
        assert!(!ie.apply_value(&serde_json::json!({"v": -1})));
        assert_eq!(ie.snapshot.v, before);
    }

    #[test]
    fn wrong_type_for_bool_field_fails_parse_gracefully() {
        let mut ie = loaded();
        let before = ie.snapshot.wfe;
        assert!(!ie.apply_value(&serde_json::json!({"wfe": "yes"})));
        assert_eq!(ie.snapshot.wfe, before);
    }

    // ── event routing ─────────────────────────────────────────────────────────────

    #[test]
    fn bridge_data_on_snapshot_tag_applies() {
        let mut ie = InnovationEngine::new();
        let v: Value = serde_json::from_str(GOLDEN).unwrap();
        assert!(ie.handle_event(&bridge("innovation_snapshot", v)));
        assert_eq!(ie.snapshot.seeds.len(), 2);
    }

    #[test]
    fn bridge_data_on_other_tag_ignored() {
        let mut ie = loaded();
        assert!(!ie.handle_event(&bridge("something_else", serde_json::json!({"v": 99}))));
        assert_eq!(ie.snapshot.v, 1, "unrelated tag must not overwrite state");
    }

    #[test]
    fn bridge_error_event_ignored() {
        let mut ie = loaded();
        assert!(!ie.handle_event(&HabitatEvent::BridgeError {
            module_id: "x".into(),
            tag: "innovation_snapshot".into(),
        }));
    }

    #[test]
    fn pipe_command_event_ignored_at_module_level() {
        let mut ie = loaded();
        assert!(!ie.handle_event(&HabitatEvent::PipeCommand {
            name: "innov-promote".into(),
            payload: String::new(),
        }));
    }

    // ── ingestion caps ────────────────────────────────────────────────────────────

    #[test]
    fn ideas_ingestion_cap_truncates_oversized_array() {
        let mut ie = InnovationEngine::new();
        let rows: Vec<_> = (0..400)
            .map(|i| serde_json::json!({"seed": format!("s{i}")}))
            .collect();
        assert!(ie.apply_value(&serde_json::json!({"ideas": rows})));
        assert_eq!(ie.snapshot.ideas.len(), IDEAS_INGEST_CAP);
    }

    #[test]
    fn personas_ingestion_cap_truncates_oversized_array() {
        let mut ie = InnovationEngine::new();
        let rows: Vec<_> = (0..200)
            .map(|i| serde_json::json!({"id": format!("p{i}")}))
            .collect();
        assert!(ie.apply_value(&serde_json::json!({"personas": rows})));
        assert_eq!(ie.snapshot.personas.len(), PERSONAS_INGEST_CAP);
    }

    #[test]
    fn seeds_ingestion_cap_truncates_oversized_array() {
        let mut ie = InnovationEngine::new();
        let rows: Vec<_> = (0..150)
            .map(|i| serde_json::json!({"id": format!("s{i}")}))
            .collect();
        assert!(ie.apply_value(&serde_json::json!({"seeds": rows})));
        assert_eq!(ie.snapshot.seeds.len(), SEEDS_INGEST_CAP);
    }

    #[test]
    fn promotions_ingestion_cap_truncates_oversized_array() {
        let mut ie = InnovationEngine::new();
        let rows: Vec<_> = (0..300)
            .map(|i| serde_json::json!({"id": format!("q{i}")}))
            .collect();
        assert!(ie.apply_value(&serde_json::json!({"promotions": rows})));
        assert_eq!(ie.snapshot.promotions.len(), PROMOTIONS_INGEST_CAP);
    }

    // ── render caps ────────────────────────────────────────────────────────────────

    fn snapshot_with_n_ideas(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"seed": format!("seed-{i}"), "judge": "PASS"}))
            .collect();
        serde_json::json!({"ideas": rows})
    }

    #[test]
    fn ideas_render_cap_is_sixty_four_with_more_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(100)));
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined.contains("+36 more"));
        let novelty_lines = lines
            .iter()
            .filter(|l| l.content.contains("novelty="))
            .count();
        assert_eq!(novelty_lines, IDEAS_RENDER_CAP);
    }

    #[test]
    fn ideas_render_shows_fewer_than_cap_when_list_is_smaller() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(10)));
        let novelty_lines = ie
            .render(90, 100)
            .iter()
            .filter(|l| l.content.contains("novelty="))
            .count();
        assert_eq!(novelty_lines, 10);
    }

    #[test]
    fn ideas_render_at_exact_cap_shows_all_rows_no_more_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(IDEAS_RENDER_CAP)));
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(!joined.contains("more"), "N == cap must not trigger +N more");
        let novelty_lines = lines
            .iter()
            .filter(|l| l.content.contains("novelty="))
            .count();
        assert_eq!(novelty_lines, IDEAS_RENDER_CAP);
    }

    #[test]
    fn ideas_render_at_cap_plus_one_shows_cap_rows_and_one_more() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(IDEAS_RENDER_CAP + 1)));
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined.contains("+1 more"));
        let novelty_lines = lines
            .iter()
            .filter(|l| l.content.contains("novelty="))
            .count();
        assert_eq!(novelty_lines, IDEAS_RENDER_CAP);
    }

    fn snapshot_with_n_personas(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"id": format!("persona-{i}"), "role": "r"}))
            .collect();
        serde_json::json!({"personas": rows})
    }

    #[test]
    fn personas_render_cap_is_forty_eight_with_more_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_personas(80)));
        ie.handle_event(&keyp('p')); // -> PERSONAS
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined.contains("+32 more"));
        let persona_lines = lines
            .iter()
            .filter(|l| l.content.contains("persona-"))
            .count();
        assert_eq!(persona_lines, PERSONAS_RENDER_CAP);
    }

    #[test]
    fn personas_render_at_exact_cap_shows_all_rows_no_more_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_personas(PERSONAS_RENDER_CAP)));
        ie.handle_event(&keyp('p')); // -> PERSONAS
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(!joined.contains("more"), "N == cap must not trigger +N more");
        let persona_lines = lines
            .iter()
            .filter(|l| l.content.contains("persona-"))
            .count();
        assert_eq!(persona_lines, PERSONAS_RENDER_CAP);
    }

    #[test]
    fn personas_render_at_cap_plus_one_shows_cap_rows_and_one_more() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_personas(PERSONAS_RENDER_CAP + 1)));
        ie.handle_event(&keyp('p')); // -> PERSONAS
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined.contains("+1 more"));
        let persona_lines = lines
            .iter()
            .filter(|l| l.content.contains("persona-"))
            .count();
        assert_eq!(persona_lines, PERSONAS_RENDER_CAP);
    }

    fn snapshot_with_n_seeds(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"id": format!("seed-{i}"), "class": "c", "state": "dormant"}))
            .collect();
        serde_json::json!({"seeds": rows})
    }

    #[test]
    fn fifteen_seed_render_shows_all_fifteen_rows() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_seeds(15)));
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        assert_eq!(ie.pane, InnovationPane::Seeds);
        let seed_lines = ie
            .render(90, 100)
            .iter()
            .filter(|l| l.content.contains("seed-"))
            .count();
        assert_eq!(seed_lines, 15);
        let joined = joined(&ie);
        assert!(
            !joined.contains("more"),
            "exactly 15 rows must not trigger +N more"
        );
    }

    #[test]
    fn seeds_render_cap_is_fifteen_with_more_note_when_oversized() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_seeds(40)));
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("+25 more"));
        let seed_lines = ie
            .render(90, 100)
            .iter()
            .filter(|l| l.content.contains("seed-"))
            .count();
        assert_eq!(seed_lines, SEEDS_RENDER_CAP);
    }

    fn snapshot_with_n_promotions(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"id": format!("promo-{i}"), "state": "proposed"}))
            .collect();
        serde_json::json!({"promotions": rows})
    }

    #[test]
    fn promotions_render_cap_is_thirty_two_with_more_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_promotions(50)));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert_eq!(ie.pane, InnovationPane::Promotions);
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined.contains("+18 more"));
        let promo_lines = lines
            .iter()
            .filter(|l| l.content.contains("promo-"))
            .count();
        assert_eq!(promo_lines, PROMOTIONS_RENDER_CAP);
    }

    #[test]
    fn promotions_render_at_exact_cap_shows_all_rows_no_more_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_promotions(PROMOTIONS_RENDER_CAP)));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert_eq!(ie.pane, InnovationPane::Promotions);
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(!joined.contains("more"), "N == cap must not trigger +N more");
        let promo_lines = lines
            .iter()
            .filter(|l| l.content.contains("promo-"))
            .count();
        assert_eq!(promo_lines, PROMOTIONS_RENDER_CAP);
    }

    #[test]
    fn promotions_render_at_cap_plus_one_shows_cap_rows_and_one_more() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_promotions(PROMOTIONS_RENDER_CAP + 1)));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert_eq!(ie.pane, InnovationPane::Promotions);
        let lines = ie.render(90, 100);
        let joined: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined.contains("+1 more"));
        let promo_lines = lines
            .iter()
            .filter(|l| l.content.contains("promo-"))
            .count();
        assert_eq!(promo_lines, PROMOTIONS_RENDER_CAP);
    }

    // ── sanitize — ANSI / control-char injection defense (F-7) ───────────────────

    #[test]
    fn sanitize_passes_through_plain_text() {
        assert_eq!(sanitize("archive nominal"), "archive nominal");
    }

    #[test]
    fn sanitize_strips_ansi_color_codes() {
        let hostile = format!("{RED}evil{R}");
        assert_eq!(sanitize(&hostile), "evil");
    }

    #[test]
    fn sanitize_strips_bare_esc() {
        assert_eq!(sanitize("a\u{1B}b"), "ab");
    }

    #[test]
    fn sanitize_strips_raw_newline() {
        assert_eq!(sanitize("a\nb"), "ab");
    }

    #[test]
    fn sanitize_strips_other_control_characters() {
        assert_eq!(sanitize("a\u{0007}b"), "ab");
        assert_eq!(sanitize("a\u{007F}b"), "ab");
    }

    #[test]
    fn sanitize_empty_string_is_empty() {
        assert_eq!(sanitize(""), "");
    }

    #[test]
    fn sanitize_conservatively_drops_unterminated_csi_sequence() {
        // ESC '[' with no final byte before end-of-string: the whole
        // dangling run is dropped rather than leaving raw parameter bytes.
        assert_eq!(sanitize("a\u{1B}[31"), "a");
    }

    #[test]
    fn render_neutralizes_ansi_injection_in_tailwright_summary() {
        let mut ie = InnovationEngine::new();
        let hostile = format!("{RED}fake red{R} status");
        assert!(ie.apply_value(&serde_json::json!({"tailwright": {"summary": hostile}})));
        assert_eq!(ie.snapshot.tailwright.summary, "fake red status");
        assert!(joined(&ie).contains("fake red status"));
    }

    #[test]
    fn render_neutralizes_raw_newline_in_tailwright_summary() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"tailwright": {"summary": "line1\nline2"}})));
        assert_eq!(ie.snapshot.tailwright.summary, "line1line2");
        assert!(!joined(&ie).contains('\n'));
    }

    #[test]
    fn sanitize_applied_to_seed_persona_and_promotion_ids_and_target() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "seeds": [{"id": "s\u{1B}[31m1"}],
            "personas": [{"id": "p\n1"}],
            "promotions": [{"id": "q\u{0007}1", "target": "t\u{1B}[0mx"}]
        })));
        assert_eq!(ie.snapshot.seeds[0].id, "s1");
        assert_eq!(ie.snapshot.personas[0].id, "p1");
        assert_eq!(ie.snapshot.promotions[0].id, "q1");
        assert_eq!(ie.snapshot.promotions[0].target, "tx");
    }

    /// Mutation-kill for the sanitize contract (cross-family challenge close):
    /// EVERY helper-derived string field that reaches a `render_*` method carries
    /// a hostile `CSI` payload; each must be fully scrubbed at ingestion. A distinct
    /// clean suffix per field means dropping any single `sanitize()` line from
    /// `sanitize_snapshot` fails exactly one assertion — the test is not a spot-check.
    #[test]
    fn sanitize_snapshot_scrubs_every_rendered_string_field() {
        // JSON value = `<clean>\u{1B}[31m<suffix>`; expected = `<clean><suffix>`.
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "ideas": [{
                "seed":    "sd\u{1B}[31mA", "stratum": "st\u{1B}[31mB",
                "judge":   "jg\u{1B}[31mC"
            }],
            "seeds": [{
                "id": "id\u{1B}[31mD", "class": "cl\u{1B}[31mE",
                "fitness_signal": "fs\u{1B}[31mF", "inhibitor_signal": "in\u{1B}[31mG",
                "decay": "dc\u{1B}[31mH", "blast_radius": "br\u{1B}[31mI",
                "receipt_class": "rc\u{1B}[31mJ", "anti_goodhart_probe": "ag\u{1B}[31mK",
                "rollback_plan": "rb\u{1B}[31mL", "state": "se\u{1B}[31mM"
            }],
            "personas": [{
                "id": "pi\u{1B}[31mN", "role": "ro\u{1B}[31mO",
                "geometry": "ge\u{1B}[31mP", "safety_class": "sc\u{1B}[31mQ",
                "genome_sha": "gs\u{1B}[31mR"
            }],
            "promotions": [{
                "id": "qi\u{1B}[31mS", "target": "tg\u{1B}[31mT",
                "verdict": "vd\u{1B}[31mU", "state": "qs\u{1B}[31mV"
            }],
            "tailwright": { "summary": "su\u{1B}[31mW", "note": "nt\u{1B}[31mX" },
            "verdict_entropy": { "state": "ve\u{1B}[31mY", "note": "vn\u{1B}[31mZ" }
        })));
        let i = &ie.snapshot.ideas[0];
        assert_eq!((i.seed.as_str(), i.stratum.as_str(), i.judge.as_str()),
                   ("sdA", "stB", "jgC"));
        let s = &ie.snapshot.seeds[0];
        assert_eq!(s.id, "idD");
        assert_eq!(s.class, "clE");
        assert_eq!(s.fitness_signal, "fsF");
        assert_eq!(s.inhibitor_signal, "inG");
        assert_eq!(s.decay, "dcH");
        assert_eq!(s.blast_radius, "brI");
        assert_eq!(s.receipt_class, "rcJ");
        assert_eq!(s.anti_goodhart_probe, "agK");
        assert_eq!(s.rollback_plan, "rbL");
        assert_eq!(s.state, "seM");
        let p = &ie.snapshot.personas[0];
        assert_eq!(p.id, "piN");
        assert_eq!(p.role, "roO");
        assert_eq!(p.geometry, "geP");
        assert_eq!(p.safety_class, "scQ");
        assert_eq!(p.genome_sha, "gsR");
        let q = &ie.snapshot.promotions[0];
        assert_eq!(q.id, "qiS");
        assert_eq!(q.target, "tgT");
        assert_eq!(q.verdict, "vdU");
        assert_eq!(q.state, "qsV");
        assert_eq!(ie.snapshot.tailwright.summary, "suW");
        assert_eq!(ie.snapshot.tailwright.note, "ntX");
        assert_eq!(ie.snapshot.verdict_entropy.state, "veY");
        assert_eq!(ie.snapshot.verdict_entropy.note, "vnZ");
    }

    // ── degraded tailwright ────────────────────────────────────────────────────────

    #[test]
    fn tailwright_degraded_renders_degraded_archive_marker_on_ideas() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"tailwright": {"degraded": true}})));
        assert!(joined(&ie).contains("[DEGRADED archive exit=0]"));
    }

    #[test]
    fn tailwright_not_degraded_omits_marker() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"tailwright": {"degraded": false}})));
        assert!(!joined(&ie).contains("[DEGRADED archive"));
    }

    // ── honest status_exit health render (cross-family challenge close) ──────────

    #[test]
    fn status_exit_zero_and_not_degraded_renders_nominal() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"tailwright": {"status_exit": 0, "degraded": false}})
        ));
        assert!(!joined(&ie).contains("[DEGRADED archive"));
    }

    #[test]
    fn nonzero_status_exit_shows_degraded_marker_even_when_degraded_flag_false() {
        // The exact inconsistent-helper case the judge named: a failed
        // helper (exit=3) that under-reports degraded:false must still
        // render as degraded — never silently pass as nominal.
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"tailwright": {"status_exit": 3, "degraded": false}})
        ));
        assert!(joined(&ie).contains("[DEGRADED archive exit=3]"));
    }

    #[test]
    fn degraded_flag_true_shows_marker_even_when_status_exit_zero() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"tailwright": {"status_exit": 0, "degraded": true}})
        ));
        assert!(joined(&ie).contains("[DEGRADED archive exit=0]"));
    }

    #[test]
    fn tailwright_degraded_note_renders_when_present() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"tailwright": {"degraded": true, "note": "archive unavailable"}})
        ));
        assert!(joined(&ie).contains("archive unavailable"));
    }

    // ── verdict entropy ────────────────────────────────────────────────────────────

    #[test]
    fn verdict_entropy_dormant_renders_dim_brake_line() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"verdict_entropy": {"state": "dormant"}})));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert!(joined(&ie).contains("entropy brake: dormant (IE-D2 pending)"));
    }

    #[test]
    fn verdict_entropy_empty_state_shows_no_brake_line() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"verdict_entropy": {"state": ""}})));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert!(!joined(&ie).contains("entropy brake"));
    }

    #[test]
    fn verdict_entropy_non_dormant_state_renders_verbatim_not_dormant_line() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"verdict_entropy": {"state": "collapsing"}})));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("collapsing"));
        assert!(!joined.contains("IE-D2 pending"));
    }

    #[test]
    fn verdict_entropy_dormant_is_case_insensitive() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"verdict_entropy": {"state": "Dormant"}})));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert!(joined(&ie).contains("entropy brake: dormant"));
    }

    #[test]
    fn verdict_entropy_note_renders_only_when_expanded() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"verdict_entropy": {"state": "dormant", "note": "rotate refuters"}})
        ));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert!(!joined(&ie).contains("rotate refuters"));
        ie.handle_event(&keyp('l'));
        assert!(joined(&ie).contains("rotate refuters"));
    }

    // ── arming / promotions blocked marker ───────────────────────────────────────

    #[test]
    fn empty_verdict_with_arming_not_set_renders_blocked_with_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "promotions": [{"id": "p1", "verdict": ""}],
            "arming": "not-set"
        })));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("[?] blocked"));
        assert!(joined.contains("factory.authorize.plugin-triad not-set"));
    }

    #[test]
    fn empty_verdict_with_arming_set_renders_blocked_without_note() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "promotions": [{"id": "p1", "verdict": ""}],
            "arming": "set"
        })));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("[?] blocked"));
        assert!(!joined.contains("factory.authorize.plugin-triad not-set"));
    }

    #[test]
    fn empty_arming_string_treated_as_not_set() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "promotions": [{"id": "p1", "verdict": ""}],
            "arming": ""
        })));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert!(joined(&ie).contains("factory.authorize.plugin-triad not-set"));
    }

    #[test]
    fn concrete_verdict_renders_verbatim_not_blocked() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "promotions": [{"id": "p1", "verdict": "APPROVE"}],
            "arming": "not-set"
        })));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("APPROVE"));
        assert!(!joined.contains("[?] blocked"));
    }

    // ── errors[] header count ─────────────────────────────────────────────────────

    #[test]
    fn no_errors_no_error_tag() {
        let ie = loaded();
        assert!(!joined(&ie).contains('!'));
    }

    #[test]
    fn errors_present_shows_count_tag() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"errors": ["tailwright: producer empty", "promotion: unparseable k"]})
        ));
        assert!(joined(&ie).contains("!2"));
    }

    #[test]
    fn single_error_shows_count_one() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"errors": ["seed_state: hsc timeout"]})));
        assert!(joined(&ie).contains("!1"));
    }

    // ── stale tag ─────────────────────────────────────────────────────────────────

    #[test]
    fn fresh_snapshot_shows_no_stale_tag() {
        let ie = loaded();
        assert!(!joined(&ie).contains("STALE"));
    }

    #[test]
    fn many_ticks_without_data_shows_stale_tag() {
        let mut ie = loaded();
        for _ in 0..40 {
            ie.handle_event(&HabitatEvent::Tick { tick: 1 });
        }
        assert!(joined(&ie).contains("STALE"));
    }

    #[test]
    fn tick_counter_saturates() {
        let mut ie = InnovationEngine::new();
        ie.ticks_since_data = u64::MAX;
        ie.handle_event(&HabitatEvent::Tick { tick: 1 });
        assert_eq!(ie.ticks_since_data, u64::MAX);
    }

    #[test]
    fn stale_seconds_uses_poll_floor() {
        let mut ie = InnovationEngine::new();
        ie.poll_secs = 0.0;
        ie.ticks_since_data = 9;
        assert!((ie.stale_seconds() - 9.0).abs() < f64::EPSILON);
    }

    // ── parse-error line ──────────────────────────────────────────────────────────

    #[test]
    fn parse_error_renders_dim_line_and_never_panics() {
        let mut ie = loaded();
        ie.apply_value(&serde_json::json!("not-an-object"));
        let joined = joined(&ie);
        assert!(joined.contains("parse-error"));
        assert!(joined.contains("showing last good snapshot"));
    }

    #[test]
    fn no_parse_error_omits_parse_error_line() {
        let ie = loaded();
        assert!(!joined(&ie).contains("parse-error"));
    }

    #[test]
    fn garbage_payload_keeps_last_good_seed_rows() {
        let mut ie = loaded();
        let before = ie.snapshot.seeds.clone();
        ie.apply_value(&serde_json::json!([1, 2, 3]));
        assert_eq!(ie.snapshot.seeds, before);
        assert!(joined(&ie).contains("parse-error"));
    }

    // ── pane cycle state machine ─────────────────────────────────────────────────

    #[test]
    fn p_cycles_through_all_four_panes_in_order() {
        let mut ie = InnovationEngine::new();
        let expected = [
            InnovationPane::Personas,
            InnovationPane::Seeds,
            InnovationPane::Promotions,
            InnovationPane::Ideas,
        ];
        for want in expected {
            assert!(ie.handle_event(&keyp('p')));
            assert_eq!(ie.pane, want);
        }
    }

    #[test]
    fn p_cycle_resets_expanded() {
        let mut ie = InnovationEngine::new();
        ie.expanded = true;
        assert!(ie.handle_event(&keyp('p')));
        assert!(!ie.expanded);
    }

    // ── scroll j/k saturating clamp ───────────────────────────────────────────────

    #[test]
    fn j_scrolls_and_k_reverses_on_ideas_pane() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(100)));
        assert!(ie.handle_event(&keyp('j')));
        assert_eq!(ie.scroll[InnovationPane::Ideas.index()], 1);
        assert!(ie.handle_event(&keyp('k')));
        assert_eq!(ie.scroll[InnovationPane::Ideas.index()], 0);
    }

    #[test]
    fn k_at_zero_is_noop() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(100)));
        assert!(!ie.handle_event(&keyp('k')));
        assert_eq!(ie.scroll[InnovationPane::Ideas.index()], 0);
    }

    #[test]
    fn j_saturates_at_max_scroll() {
        let mut ie = InnovationEngine::new();
        // 20 seeds, window 15 -> max scroll 5.
        assert!(ie.apply_value(&snapshot_with_n_seeds(20)));
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        for _ in 0..30 {
            ie.handle_event(&keyp('j'));
        }
        assert_eq!(ie.scroll[InnovationPane::Seeds.index()], 5);
        assert!(!ie.handle_event(&keyp('j')), "further j at max is a no-op");
    }

    #[test]
    fn scroll_is_per_pane_independent() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(100)));
        ie.handle_event(&keyp('j'));
        assert_eq!(ie.scroll[InnovationPane::Ideas.index()], 1);
        for _ in 0..4 {
            ie.handle_event(&keyp('p'));
        }
        assert_eq!(ie.pane, InnovationPane::Ideas);
        assert_eq!(
            ie.scroll[InnovationPane::Ideas.index()],
            1,
            "returning to IDEAS preserves its own scroll offset"
        );
    }

    #[test]
    fn scroll_clamps_down_when_snapshot_shrinks() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(100)));
        for _ in 0..30 {
            ie.handle_event(&keyp('j'));
        }
        let before = ie.scroll[InnovationPane::Ideas.index()];
        assert!(before > 0);
        assert!(ie.apply_value(&snapshot_with_n_ideas(3))); // shrinks below window
        assert_eq!(ie.scroll[InnovationPane::Ideas.index()], 0);
    }

    #[test]
    fn unknown_key_is_ignored() {
        let mut ie = loaded();
        assert!(!ie.handle_event(&keyp('z')));
    }

    #[test]
    fn key_events_on_empty_snapshot_never_panic() {
        let mut ie = InnovationEngine::new();
        assert!(!ie.handle_event(&keyp('j')));
        assert!(!ie.handle_event(&keyp('k')));
        assert!(!ie.handle_event(&keyp('g')));
        ie.handle_event(&keyp('l'));
        let _ = ie.render(20, 80);
    }

    // ── expand / collapse ─────────────────────────────────────────────────────────

    #[test]
    fn l_expands_and_second_press_is_noop() {
        let mut ie = loaded();
        assert!(ie.handle_event(&keyp('l')));
        assert!(ie.expanded);
        assert!(!ie.handle_event(&keyp('l')));
    }

    #[test]
    fn enter_newline_also_expands() {
        let mut ie = loaded();
        assert!(ie.handle_event(&keyp('\n')));
        assert!(ie.expanded);
    }

    #[test]
    fn expand_reveals_persona_genome_sha() {
        let mut ie = loaded();
        ie.handle_event(&keyp('p')); // -> PERSONAS
        assert!(!joined(&ie).contains("a1b2c3d4e5f60000"));
        ie.handle_event(&keyp('l'));
        assert!(joined(&ie).contains("a1b2c3d4e5f60000"));
    }

    #[test]
    fn expand_reveals_seed_rollback_plan() {
        let mut ie = loaded();
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        assert_eq!(ie.pane, InnovationPane::Seeds);
        assert!(!joined(&ie).contains("revert toml row"));
        ie.handle_event(&keyp('l'));
        assert!(joined(&ie).contains("revert toml row"));
    }

    #[test]
    fn g_resets_scroll_and_expand_for_current_pane() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&snapshot_with_n_ideas(100)));
        ie.handle_event(&keyp('j'));
        ie.handle_event(&keyp('l'));
        assert!(ie.handle_event(&keyp('g')));
        assert_eq!(ie.scroll[InnovationPane::Ideas.index()], 0);
        assert!(!ie.expanded);
    }

    #[test]
    fn g_at_rest_is_noop() {
        let mut ie = InnovationEngine::new();
        assert!(!ie.handle_event(&keyp('g')));
    }

    // ── SEEDS pane compact fields ─────────────────────────────────────────────────

    #[test]
    fn seeds_compact_shows_id_class_arming_state() {
        let mut ie = loaded();
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("s-01"));
        assert!(joined.contains("routing-nudge"));
        assert!(joined.contains("ARM"));
        assert!(joined.contains("dormant"));
    }

    #[test]
    fn seed_arming_not_required_renders_auto_tag() {
        let mut ie = loaded();
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains("auto"));
    }

    #[test]
    fn seeds_compact_does_not_leak_expanded_only_fields() {
        let mut ie = loaded();
        for _ in 0..2 {
            ie.handle_event(&keyp('p'));
        }
        assert!(!joined(&ie).contains("route_accept_rate"));
    }

    // ── PERSONAS pane ──────────────────────────────────────────────────────────────

    #[test]
    fn persona_dispatchable_renders_green_check() {
        let mut ie = loaded();
        ie.handle_event(&keyp('p'));
        let joined = joined(&ie);
        assert!(joined.contains(GRN));
        assert!(joined.contains("archon-7"));
    }

    #[test]
    fn persona_non_dispatchable_renders_dim_cross() {
        let mut ie = loaded();
        ie.handle_event(&keyp('p'));
        let joined = joined(&ie);
        assert!(joined.contains("refuter-2"));
    }

    #[test]
    fn personas_pane_empty_shows_placeholder() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"personas": []})));
        ie.handle_event(&keyp('p'));
        assert!(joined(&ie).contains("no personas observed"));
    }

    // ── IDEAS pane judge glyphs ────────────────────────────────────────────────────

    #[test]
    fn idea_pass_judge_renders_green() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"ideas": [{"seed": "x", "judge": "PASS"}]})));
        assert!(joined(&ie).contains(GRN));
    }

    #[test]
    fn idea_fail_judge_renders_red() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"ideas": [{"seed": "x", "judge": "FAIL"}]})));
        assert!(joined(&ie).contains(RED));
    }

    #[test]
    fn idea_refuted_flag_renders_refuted_tag() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"ideas": [{"seed": "x", "judge": "FAIL", "refuted": true}]})
        ));
        assert!(joined(&ie).contains("[refuted]"));
    }

    #[test]
    fn idea_not_refuted_omits_refuted_tag() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(
            &serde_json::json!({"ideas": [{"seed": "x", "judge": "PASS", "refuted": false}]})
        ));
        assert!(!joined(&ie).contains("[refuted]"));
    }

    #[test]
    fn ideas_pane_empty_shows_placeholder() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"ideas": []})));
        assert!(joined(&ie).contains("no ideas archived yet"));
    }

    #[test]
    fn wfe_up_renders_green_check_on_ideas_pane() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"wfe": true})));
        assert!(joined(&ie).contains(GRN));
    }

    #[test]
    fn wfe_down_renders_red_cross_on_ideas_pane() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"wfe": false})));
        assert!(joined(&ie).contains(RED));
    }

    // ── PROMOTIONS pane empty state ───────────────────────────────────────────────

    #[test]
    fn promotions_pane_empty_shows_placeholder() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({"promotions": []})));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        assert!(joined(&ie).contains("no promotions queued"));
    }

    // ── render marker / footer ─────────────────────────────────────────────────────

    #[test]
    fn footer_witness_only_text_is_present_on_every_pane() {
        let mut ie = loaded();
        for _ in 0..4 {
            let joined = joined(&ie);
            assert!(
                joined.contains("witness-only \u{2014} promote: just innov-promote (Luke-gated)")
            );
            ie.handle_event(&keyp('p'));
        }
    }

    #[test]
    fn key_hint_footer_present() {
        let ie = loaded();
        let joined = joined(&ie);
        assert!(joined.contains("[p]ane"));
        assert!(joined.contains("[j/k]scroll"));
        assert!(joined.contains("[l]expand"));
        assert!(joined.contains("[g]top"));
    }

    #[test]
    fn tab_bar_shows_all_four_pane_labels() {
        let joined = joined(&loaded());
        for pane in ALL_PANES {
            assert!(joined.contains(pane.label()));
        }
    }

    #[test]
    fn command_sources_reads_only_the_local_snapshot_helper_no_external_url() {
        // This module's only external contact is the local, read-only snapshot
        // helper on `argv` — no `DataSource` (curl) endpoints, no evolution or
        // self-modification surfaces of any kind are consulted here.
        let ie = InnovationEngine::new();
        assert!(ie.data_sources().is_empty());
        let cs = ie.command_sources();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].argv.len(), 1);
    }

    #[test]
    fn promotion_state_colors_landed_and_blocked_render_distinctly() {
        let mut ie = InnovationEngine::new();
        assert!(ie.apply_value(&serde_json::json!({
            "promotions": [
                {"id": "p1", "verdict": "APPROVE", "state": "landed"},
                {"id": "p2", "verdict": "REJECT", "state": "archived"}
            ],
            "arming": "set"
        })));
        for _ in 0..3 {
            ie.handle_event(&keyp('p'));
        }
        let joined = joined(&ie);
        assert!(joined.contains(GRN));
        assert!(joined.contains(RED));
    }

    // ── InnovationPane helpers ────────────────────────────────────────────────────

    #[test]
    fn pane_index_round_trips_through_from_index() {
        for pane in ALL_PANES {
            let idx = pane.index();
            assert_eq!(InnovationPane::from_index(idx), Some(pane));
        }
    }

    #[test]
    fn from_index_out_of_range_is_none() {
        assert_eq!(InnovationPane::from_index(4), None);
        assert_eq!(InnovationPane::from_index(99), None);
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
    fn default_pane_is_ideas() {
        assert_eq!(InnovationPane::default(), InnovationPane::Ideas);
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

    // ── serialize / restore ───────────────────────────────────────────────────────

    #[test]
    fn serialize_restore_round_trips_view_cursor() {
        let mut ie = loaded();
        ie.pane = InnovationPane::Promotions;
        ie.scroll[InnovationPane::Promotions.index()] = 3;
        ie.expanded = true;
        let state = ie.serialize_state().expect("serialize");
        let mut fresh = InnovationEngine::new();
        fresh.restore_state(&state);
        assert_eq!(fresh.pane, InnovationPane::Promotions);
        assert_eq!(fresh.scroll[InnovationPane::Promotions.index()], 3);
        assert!(fresh.expanded);
    }

    #[test]
    fn restore_state_ignores_garbage() {
        let mut ie = loaded();
        ie.pane = InnovationPane::Seeds;
        ie.restore_state("not a tuple");
        assert_eq!(
            ie.pane,
            InnovationPane::Seeds,
            "garbage restore leaves cursor intact"
        );
    }

    #[test]
    fn restore_does_not_resurrect_snapshot_data() {
        let ie = loaded();
        let state = ie.serialize_state().unwrap();
        let mut fresh = InnovationEngine::new();
        fresh.restore_state(&state);
        assert!(fresh.snapshot.seeds.is_empty());
    }

    #[test]
    fn restore_out_of_range_pane_index_falls_back_to_default() {
        let state = serde_json::to_string(&(99_usize, [0usize; 4], false)).unwrap();
        let mut ie = InnovationEngine::new();
        ie.pane = InnovationPane::Promotions;
        ie.restore_state(&state);
        assert_eq!(
            ie.pane,
            InnovationPane::Ideas,
            "out-of-range index falls back to default"
        );
    }

    // ── never panics across dims ──────────────────────────────────────────────────

    #[test]
    fn render_never_panics_across_tiny_and_wide_dims() {
        let ie = loaded();
        for (r, c) in [(0, 0), (1, 1), (2, 10), (5, 200), (60, 300)] {
            let _ = ie.render(r, c);
        }
    }

    #[test]
    fn render_never_panics_on_every_pane_with_full_golden_data() {
        let mut ie = loaded();
        for _ in 0..4 {
            let _ = ie.render(24, 100);
            ie.handle_event(&keyp('l'));
            let _ = ie.render(24, 100);
            ie.handle_event(&keyp('p'));
        }
    }

    #[test]
    fn render_never_panics_on_empty_state() {
        let ie = InnovationEngine::new();
        for (r, c) in [(0, 0), (1, 1), (10, 50)] {
            let _ = ie.render(r, c);
        }
    }
}
