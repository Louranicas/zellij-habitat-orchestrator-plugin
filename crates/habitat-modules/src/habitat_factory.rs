//! `habitat_factory` — the WITNESS module for the Habitat Factory control
//! surface (S1009146 plugin-triad, P5.T1). Renders the `HabitatSpec` catalog
//! (`habitat-specs/catalog/`), a read-only "would this spec compile" plan
//! preview per entry, the already-emitted receipt ledger (`habfact-out/`),
//! and an Apply-Tier readiness panel — all from ONE read-only aggregator,
//! `bin/habfact-snapshot`, polled as a [`CommandSource`] on the
//! `habfact_snapshot` tag (plus a manual `habfact-data`/`habfact-refresh`
//! pipe fallback, mirroring `fiber_cockpit`'s dual-feed shape). Design
//! contract: `ai_docs/plugin-plans/TRIAD_HABITAT_FACTORY_SPEC_S1009146.md`
//! §5-§7 + `TRIAD_HABITAT_FACTORY_SCHEMATICS_S1009146.md` (HF-S1..S4 /
//! HF-B1..B4).
//!
//! # Panes (tabbed, `'p'` cycles)
//!
//! | Pane | Content |
//! |------|---------|
//! | CATALOG | `habfact catalog` entries (name@version, type, parent, fingerprint) — a browser: `j`/`k` select, expand cross-references plan + emit status |
//! | PLANS | a read-only `habfact validate` preview per catalog entry (`OK` / `REFUSED(n)`) — expand (`l`/Enter/`v`) shows the first refusal reason ("plan-diff") |
//! | RECEIPTS | already-emitted `habfact-out/<name>@<version>/receipt.json` rows (spec sha, file count, emit timestamp) — expand reveals the full layout golden sha |
//! | APPLY-TIER | arming state of `factory.authorize.plugin-triad` plus the catalog entries that have no matching receipt yet ("pending") |
//!
//! # Boundary (witness, never actor)
//!
//! This module performs ZERO writes to any substrate — it only renders what
//! the read-only aggregator observed. One pipe name is structurally refused
//! at the host layer (`habitat-plugin::main::pipe()`), never reaching this
//! module: [`HABFACT_COMPILE_PIPE`] always NACKs with
//! [`HABFACT_COMPILE_NACK`] (exact string — host-testable here so the plugin
//! binary and this module can never drift on the reply text). Compiling a
//! spec (`habfact emit`) or landing it into a live layout is a Tier-0
//! operator action (or a Luke-armed one, gated by
//! `factory.authorize.plugin-triad`) that rides the `habfact` CLI directly,
//! entirely outside the WASM boundary — the plugin never emits, never
//! applies, never arms.
//!
//! Unlike the sibling `loom_core`/`innovation_engine` witnesses (self-poll
//! only), this module ALSO accepts a manual pipe feed —
//! [`HABFACT_DATA_PIPE`] replaces the snapshot exactly like the
//! `CommandSource` self-poll does, and [`HABFACT_REFRESH_PIPE`] takes a
//! catalog `node_id` payload and, if it matches a known entry, focuses the
//! CATALOG pane on it. Neither pipe writes to any substrate — both only
//! mutate this module's own render state, so they are not `NACKed` at the
//! host layer (mirrors `fiber_cockpit`'s `fiber-data`/`fiber-refresh` pair).
//!
//! # Failure posture
//!
//! Every wire field is `#[serde(default)]` (drift-tolerant); a malformed
//! *whole* payload (e.g. the top-level value isn't even a JSON object) is
//! never applied — the last good snapshot is retained and a dim
//! parse-error line renders instead of panicking.
//!
//! Individual **rows** get a stronger guarantee than the sibling witnesses:
//! `catalog`/`plans`/`receipts` are ingested as raw [`Value`] arrays first,
//! then each element is converted independently. A row that fails its typed
//! shape (e.g. a stray non-object element from a misbehaving helper) is
//! never dropped — it renders as a dim `[unparsed] <raw>` line instead, so
//! an operator counting "N entries" never silently loses one to a single
//! malformed row (HF-B3). Ingestion-time caps (`*_INGEST_CAP` constants)
//! bound memory even if a rogue helper returns an unbounded array;
//! render-time caps (`*_RENDER_CAP` constants) bound the visible window,
//! each with a `+N more` note when the list overruns it.
//!
//! # Ingestion sanitize (hard convention)
//!
//! Every helper-derived string field that can reach any `render_*` method,
//! on any of the four panes, is passed through [`sanitize`] exactly once —
//! at ingestion, in [`HabitatFactory::sanitize_snapshot`] — never at render
//! time. This mirrors `innovation_engine`'s post-cross-family-challenge
//! convention (see its `sanitize_snapshot_scrubs_every_rendered_string_field`
//! test) and is proven here the same way: see
//! `sanitize_snapshot_scrubs_every_rendered_string_field` below, which
//! poisons every one of these fields independently with a distinct marker
//! and asserts each is scrubbed — a dropped `sanitize` call on any single
//! field fails that field's specific assertion. This module's own literal
//! ANSI palette (`GRN`, `RED`, ...) is emitted by `render_*` code directly
//! and is never routed through [`sanitize`].

use habitat_core::config::ModuleConfig;
use habitat_core::events::{EventCategory, HabitatEvent};
use habitat_core::module::{CommandSource, DataSource, HabitatModule};
use habitat_core::render::{stale_tag, truncate, RenderLine, B, CYN, D, GRN, R, RED};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write as _;

// ── pipe contract (host-testable NACK consts, S1009146 §7) ─────────────────────

/// Pipe name a compile/apply attempt might target — always `NACKed`. The
/// plugin never compiles a `HabitatSpec` and never applies one to a live
/// layout; execution rides `habfact emit <spec> --out-root <dir>` (Tier-0
/// operator) or a Luke-armed follow-up, entirely outside the WASM boundary.
pub const HABFACT_COMPILE_PIPE: &str = "habfact-compile";
/// Exact NACK reply for [`HABFACT_COMPILE_PIPE`]. `habitat-plugin::main`
/// replies with this literal string via `cli_pipe_output` — never a JSON
/// envelope, never paraphrased — so operator scripts can match on it
/// verbatim.
pub const HABFACT_COMPILE_NACK: &str = "NACK use: habfact emit <spec> --out-root <dir> (operator Tier-0) / Luke-armed apply — witness never compiles";
/// Manual data-feed pipe name (module-level, NOT host-NACKed): replaces the
/// snapshot exactly like the `CommandSource` self-poll does. Mirrors
/// `fiber_cockpit`'s `fiber-data`.
pub const HABFACT_DATA_PIPE: &str = "habfact-data";
/// Manual refresh/focus pipe name (module-level, NOT host-NACKed): the
/// payload is a catalog `node_id` (`"<name>@<version>"`); if it matches a
/// known entry, the CATALOG pane focuses on it. Mirrors `fiber_cockpit`'s
/// `fiber-refresh`.
pub const HABFACT_REFRESH_PIPE: &str = "habfact-refresh";

// ── module identity / feed constants ────────────────────────────────────────────

/// `BridgeData`/`CommandSource` tag the snapshot arrives under.
const SNAPSHOT_TAG: &str = "habfact_snapshot";
/// Absolute path to the read-only aggregator (`run_command` execs argv
/// directly — no shell, no `$PATH`/`~` expansion, so the path must be
/// absolute).
const SNAPSHOT_HELPER: &str = "/home/louranicas/claude-code-workspace/bin/habfact-snapshot";
/// Default self-poll cadence in seconds — same figure and the same
/// `kernel_poll` config field the sibling `loom_core`/`innovation_engine`
/// witnesses use (existing config precedent; no new config key introduced
/// by this module).
const DEFAULT_POLL_SECS: f64 = 5.0;
/// `id()`/`version()` string.
const MODULE_VERSION: &str = "0.1.0";
/// The arming key gating Tier-1 (Luke-armed) apply, rendered by label only —
/// its value is never carried on the wire raw, only `set`/`not-set` (see
/// `bin/habfact-snapshot`'s honest `arming` field).
const ARM_KEY_LABEL: &str = "factory.authorize.plugin-triad";

// ── caps (ingestion = defensive DoS backstop; render = visible-window bound) ────

/// Defensive ingestion cap for `catalog`.
const CATALOG_INGEST_CAP: usize = 128;
/// Render cap for the CATALOG pane window.
const CATALOG_RENDER_CAP: usize = 24;
/// Defensive ingestion cap for `plans`.
const PLANS_INGEST_CAP: usize = 128;
/// Render cap for the PLANS pane window.
const PLANS_RENDER_CAP: usize = 24;
/// Defensive ingestion cap for `receipts`.
const RECEIPTS_INGEST_CAP: usize = 128;
/// Render cap for the RECEIPTS pane window.
const RECEIPTS_RENDER_CAP: usize = 24;
/// Render cap for the APPLY-TIER pane's "pending" sub-list.
const PENDING_RENDER_CAP: usize = 16;
/// Maximum character length of a `[unparsed] <raw>` fallback preview.
const RAW_ROW_MAX: usize = 80;

// ── wire row types (v1 shape, every field `#[serde(default)]`) ──────────────────

/// One `habfact catalog` entry.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
pub struct CatalogRow {
    /// `"<name>@<version>"` — the catalog's lineage node id.
    #[serde(default)]
    pub node_id: String,
    /// `habitat.type` (e.g. `research`, `testing`, `coding`).
    #[serde(default)]
    pub habitat_type: String,
    /// `habitat.parent` node id, empty when this entry has no parent.
    #[serde(default)]
    pub parent: String,
    /// Short content fingerprint of the spec source file (sha256, truncated).
    #[serde(default)]
    pub fp: String,
}

/// One read-only `habfact validate` outcome for a catalog entry — a "plan"
/// preview of whether `habfact emit` would currently succeed.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PlanRow {
    /// The catalog entry this preview covers.
    #[serde(default)]
    pub node_id: String,
    /// `true` when `habfact validate` exited 0 (no refusals).
    #[serde(default)]
    pub ok: bool,
    /// Number of `REFUSED:` lines the validator printed.
    #[serde(default)]
    pub issues: u32,
    /// The first refusal reason, if any (empty when `ok`).
    #[serde(default)]
    pub first_issue: String,
}

/// One already-emitted `habfact-out/<name>@<version>/receipt.json` row.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ReceiptRow {
    /// The emitted output directory name (`"<name>@<version>"`).
    #[serde(default)]
    pub name: String,
    /// The `spec_sha` recorded in the receipt.
    #[serde(default)]
    pub spec_sha: String,
    /// Unix seconds the receipt was written.
    #[serde(default)]
    pub emitted_at: u64,
    /// Number of files listed in the receipt's `files` map.
    #[serde(default)]
    pub file_count: u32,
    /// The golden sha of the emitted `layout.kdl`, if present.
    #[serde(default)]
    pub layout_sha: String,
}

/// The full `v1` wire document produced by `bin/habfact-snapshot`. Unlike
/// the sibling witnesses' snapshot structs, `catalog`/`plans`/`receipts`
/// stay untyped ([`Value`]) at this layer on purpose — see the module doc's
/// "Failure posture" section for why: it lets a single malformed row become
/// a dim fallback line instead of failing the whole payload.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
pub struct HabfactSnapshot {
    /// Wire schema version.
    #[serde(default)]
    pub v: u32,
    /// Unix seconds the snapshot was produced.
    #[serde(default)]
    pub ts: u64,
    /// Raw catalog rows (converted per-element at ingestion).
    #[serde(default)]
    pub catalog: Vec<Value>,
    /// Raw plan-preview rows (converted per-element at ingestion).
    #[serde(default)]
    pub plans: Vec<Value>,
    /// Raw receipt rows (converted per-element at ingestion).
    #[serde(default)]
    pub receipts: Vec<Value>,
    /// `"set"` / `"not-set"` — the raw arming value is never carried.
    #[serde(default)]
    pub arming: String,
    /// Aggregator-reported degradations (rendered as a count only, never
    /// as raw text — so these are never sanitized: they never reach a
    /// render path as free text).
    #[serde(default)]
    pub errors: Vec<String>,
}

/// A [`CatalogRow`] that ingestion could type-check, or the sanitized raw
/// JSON text of a row that it could not (rendered dim, never dropped).
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogRowView {
    /// Successfully typed row.
    Parsed(CatalogRow),
    /// Sanitized, truncated raw JSON text of an untypeable row.
    Raw(String),
}

/// A [`PlanRow`] view — see [`CatalogRowView`] for the Parsed/Raw contract.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanRowView {
    /// Successfully typed row.
    Parsed(PlanRow),
    /// Sanitized, truncated raw JSON text of an untypeable row.
    Raw(String),
}

/// A [`ReceiptRow`] view — see [`CatalogRowView`] for the Parsed/Raw
/// contract.
#[derive(Clone, Debug, PartialEq)]
pub enum ReceiptRowView {
    /// Successfully typed row.
    Parsed(ReceiptRow),
    /// Sanitized, truncated raw JSON text of an untypeable row.
    Raw(String),
}

/// The module's ingested, sanitized, per-row-resilient state — the
/// rendering-ready counterpart of [`HabfactSnapshot`].
#[derive(Clone, Debug, Default, PartialEq)]
struct HabfactState {
    v: u32,
    ts: u64,
    catalog: Vec<CatalogRowView>,
    plans: Vec<PlanRowView>,
    receipts: Vec<ReceiptRowView>,
    arming: String,
    errors: Vec<String>,
}

// ── ingestion-time sanitize (hard convention, see module doc) ───────────────────

/// Strips ANSI/control-character injection risk from untrusted snapshot
/// text before it ever reaches a rendered line. Every ASCII control
/// character (`0x00..=0x1F`, `0x7F`) is removed outright — most importantly
/// a raw newline, which could otherwise split one rendered row into
/// several, or a bare `ESC` used to open a non-CSI escape. Any ANSI CSI
/// escape sequence (`ESC` `[` ... final byte) is removed as a whole run —
/// including its parameter bytes — rather than leaving stray digits/`;`
/// characters behind once the `ESC` itself is dropped.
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

/// Sanitizes every string field of a [`CatalogRow`] in place.
fn sanitize_catalog_row(row: &mut CatalogRow) {
    row.node_id = sanitize(&row.node_id);
    row.habitat_type = sanitize(&row.habitat_type);
    row.parent = sanitize(&row.parent);
    row.fp = sanitize(&row.fp);
}

/// Sanitizes every string field of a [`PlanRow`] in place.
fn sanitize_plan_row(row: &mut PlanRow) {
    row.node_id = sanitize(&row.node_id);
    row.first_issue = sanitize(&row.first_issue);
}

/// Sanitizes every string field of a [`ReceiptRow`] in place.
fn sanitize_receipt_row(row: &mut ReceiptRow) {
    row.name = sanitize(&row.name);
    row.spec_sha = sanitize(&row.spec_sha);
    row.layout_sha = sanitize(&row.layout_sha);
}

/// Renders a compact, sanitized preview of an untypeable row's raw JSON —
/// the text that ends up inside a `[unparsed] <raw>` fallback line.
fn raw_preview(v: &Value) -> String {
    sanitize(truncate(&v.to_string(), RAW_ROW_MAX))
}

/// Clamp-and-center a scrollable list around a `selected` index: returns
/// `[start, end)` into a length-`len` list for a `cap`-sized window,
/// keeping `selected` inside the window whenever the list is longer than
/// the window.
#[must_use]
fn window_for_selection(len: usize, cap: usize, selected: usize) -> (usize, usize) {
    if len == 0 || cap == 0 {
        return (0, 0);
    }
    let window = cap.min(len);
    let sel = selected.min(len - 1);
    let half = window / 2;
    let max_start = len - window;
    let start = sel.saturating_sub(half).min(max_start);
    (start, start + window)
}

// ── pane state machine ───────────────────────────────────────────────────────────

/// The four cockpit panes, cycled by `'p'`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HabfactPane {
    #[default]
    Catalog,
    Plans,
    Receipts,
    ApplyTier,
}

/// Fixed canonical pane order (the `'p'`-cycle order and the tab-bar render
/// order).
const ALL_PANES: [HabfactPane; 4] = [
    HabfactPane::Catalog,
    HabfactPane::Plans,
    HabfactPane::Receipts,
    HabfactPane::ApplyTier,
];

impl HabfactPane {
    /// Stable index into the module's per-pane `selected` array.
    #[must_use]
    pub fn index(self) -> usize {
        match self {
            Self::Catalog => 0,
            Self::Plans => 1,
            Self::Receipts => 2,
            Self::ApplyTier => 3,
        }
    }

    /// Inverse of [`HabfactPane::index`] (used to restore persisted view
    /// state).
    #[must_use]
    pub fn from_index(idx: usize) -> Option<Self> {
        match idx {
            0 => Some(Self::Catalog),
            1 => Some(Self::Plans),
            2 => Some(Self::Receipts),
            3 => Some(Self::ApplyTier),
            _ => None,
        }
    }

    /// Tab-bar label (uppercase; `ApplyTier` renders as `APPLY-TIER`).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Catalog => "CATALOG",
            Self::Plans => "PLANS",
            Self::Receipts => "RECEIPTS",
            Self::ApplyTier => "APPLY-TIER",
        }
    }
}

/// The `habitat_factory` module state: the last-ingested snapshot plus the
/// tabbed-pane view cursor (active pane, per-pane selected-row index, expand
/// flag).
pub struct HabitatFactory {
    snapshot: HabfactState,
    pane: HabfactPane,
    selected: [usize; 4],
    expanded: bool,
    ticks_since_data: u64,
    poll_secs: f64,
    parse_error: Option<String>,
}

impl HabitatFactory {
    /// Construct an empty cockpit (no snapshot until the first self-poll or
    /// pipe feed arrives).
    #[must_use]
    pub fn new() -> Self {
        Self {
            snapshot: HabfactState::default(),
            pane: HabfactPane::Catalog,
            selected: [0; 4],
            expanded: false,
            ticks_since_data: 0,
            poll_secs: DEFAULT_POLL_SECS,
            parse_error: None,
        }
    }

    /// Replace the snapshot from an already-parsed JSON value (the
    /// `CommandSource` `BridgeData` path). Returns `true` if the *envelope*
    /// deserialised into a [`HabfactSnapshot`] (a per-row failure inside
    /// `catalog`/`plans`/`receipts` never causes this to return `false` —
    /// see the module doc's "Failure posture"); on an envelope-level
    /// failure the prior snapshot is retained and a parse-error line
    /// renders.
    fn apply_value(&mut self, value: &Value) -> bool {
        match serde_json::from_value::<HabfactSnapshot>(value.clone()) {
            Ok(raw) => {
                self.snapshot = Self::sanitize_snapshot(raw);
                self.ticks_since_data = 0;
                self.parse_error = None;
                self.clamp_selected();
                true
            }
            Err(err) => {
                self.parse_error = Some(err.to_string());
                false
            }
        }
    }

    /// Replace the snapshot from a raw `habfact-data` pipe payload string.
    /// Returns `true` if it parsed as JSON and applied.
    fn apply_payload(&mut self, payload: &str) -> bool {
        match serde_json::from_str::<Value>(payload) {
            Ok(v) => self.apply_value(&v),
            Err(err) => {
                self.parse_error = Some(err.to_string());
                false
            }
        }
    }

    /// Converts a raw wire envelope into the sanitized, per-row-resilient
    /// engine state — the single ingestion-time sanitize pass this module's
    /// hard convention requires (see the module doc). Every string field on
    /// every row of every pane is scrubbed here, exactly once, regardless
    /// of whether the row typed cleanly ([`CatalogRowView::Parsed`] etc,
    /// via the row-level `sanitize_*_row` helpers) or fell back to a raw
    /// preview ([`CatalogRowView::Raw`], via [`raw_preview`], itself
    /// [`sanitize`]-wrapped). `errors` is intentionally left unsanitized —
    /// it is never rendered as free text, only as a count (see
    /// [`HabitatModule::render`]), so it never reaches a render path.
    fn sanitize_snapshot(raw: HabfactSnapshot) -> HabfactState {
        HabfactState {
            v: raw.v,
            ts: raw.ts,
            catalog: raw
                .catalog
                .iter()
                .take(CATALOG_INGEST_CAP)
                .map(Self::to_catalog_view)
                .collect(),
            plans: raw
                .plans
                .iter()
                .take(PLANS_INGEST_CAP)
                .map(Self::to_plan_view)
                .collect(),
            receipts: raw
                .receipts
                .iter()
                .take(RECEIPTS_INGEST_CAP)
                .map(Self::to_receipt_view)
                .collect(),
            arming: sanitize(&raw.arming),
            errors: raw.errors,
        }
    }

    fn to_catalog_view(v: &Value) -> CatalogRowView {
        match serde_json::from_value::<CatalogRow>(v.clone()) {
            Ok(mut row) => {
                sanitize_catalog_row(&mut row);
                CatalogRowView::Parsed(row)
            }
            Err(_) => CatalogRowView::Raw(raw_preview(v)),
        }
    }

    fn to_plan_view(v: &Value) -> PlanRowView {
        match serde_json::from_value::<PlanRow>(v.clone()) {
            Ok(mut row) => {
                sanitize_plan_row(&mut row);
                PlanRowView::Parsed(row)
            }
            Err(_) => PlanRowView::Raw(raw_preview(v)),
        }
    }

    fn to_receipt_view(v: &Value) -> ReceiptRowView {
        match serde_json::from_value::<ReceiptRow>(v.clone()) {
            Ok(mut row) => {
                sanitize_receipt_row(&mut row);
                ReceiptRowView::Parsed(row)
            }
            Err(_) => ReceiptRowView::Raw(raw_preview(v)),
        }
    }

    /// Re-clamp every pane's `selected` index into the freshly-ingested
    /// snapshot's bounds (a shrinking list must not leave a stale
    /// out-of-range selection).
    fn clamp_selected(&mut self) {
        for pane in ALL_PANES {
            let idx = pane.index();
            let len = self.len_for(pane);
            if len == 0 {
                self.selected[idx] = 0;
            } else if self.selected[idx] >= len {
                self.selected[idx] = len - 1;
            }
        }
    }

    /// The list length backing `pane`'s browser/scroll behaviour.
    fn len_for(&self, pane: HabfactPane) -> usize {
        match pane {
            HabfactPane::Catalog => self.snapshot.catalog.len(),
            HabfactPane::Plans => self.snapshot.plans.len(),
            HabfactPane::Receipts => self.snapshot.receipts.len(),
            HabfactPane::ApplyTier => self.pending().len(),
        }
    }

    /// Catalog entries with no matching (by `node_id`) receipt yet. A raw
    /// (unparseable) catalog row is always included — its emit status
    /// cannot be determined, so it is never silently hidden from the
    /// "pending" view.
    fn pending(&self) -> Vec<CatalogRowView> {
        let emitted: BTreeSet<&str> = self
            .snapshot
            .receipts
            .iter()
            .filter_map(|r| match r {
                ReceiptRowView::Parsed(row) => Some(row.name.as_str()),
                ReceiptRowView::Raw(_) => None,
            })
            .collect();
        self.snapshot
            .catalog
            .iter()
            .filter(|c| match c {
                CatalogRowView::Parsed(row) => !emitted.contains(row.node_id.as_str()),
                CatalogRowView::Raw(_) => true,
            })
            .cloned()
            .collect()
    }

    /// The read-only plan-preview verdict for `node_id` (`"OK"` /
    /// `"REFUSED(n)"` / `"-"` when no preview is known).
    fn plan_status_for(&self, node_id: &str) -> String {
        self.snapshot
            .plans
            .iter()
            .find_map(|p| match p {
                PlanRowView::Parsed(row) if row.node_id == node_id => Some(if row.ok {
                    "OK".to_string()
                } else {
                    format!("REFUSED({})", row.issues)
                }),
                _ => None,
            })
            .unwrap_or_else(|| "-".to_string())
    }

    /// Whether any receipt row names `node_id` as its emitted output
    /// directory.
    fn emit_status_for(&self, node_id: &str) -> bool {
        self.snapshot
            .receipts
            .iter()
            .any(|r| matches!(r, ReceiptRowView::Parsed(row) if row.name == node_id))
    }

    /// Selects a catalog entry by `node_id` and focuses the CATALOG pane on
    /// it. Returns `true` on a hit (mirrors `fiber_cockpit::select_by_name`).
    fn select_by_node_id(&mut self, id: &str) -> bool {
        let hit = self.snapshot.catalog.iter().position(
            |c| matches!(c, CatalogRowView::Parsed(row) if row.node_id == id),
        );
        match hit {
            Some(idx) => {
                self.pane = HabfactPane::Catalog;
                self.selected[HabfactPane::Catalog.index()] = idx;
                true
            }
            None => false,
        }
    }

    /// Cycle to the next pane in [`ALL_PANES`] (wrapping); resets `expanded`
    /// (an expand flag belongs to the pane that was active when it was
    /// set).
    fn cycle_pane(&mut self) {
        let cur = self.pane.index();
        let next = (cur + 1) % ALL_PANES.len();
        self.pane = ALL_PANES[next];
        self.expanded = false;
    }

    /// Route a single keypress to the pane-cycle / select / expand state
    /// machine. Returns `true` if the visible state changed (render
    /// needed).
    fn handle_key(&mut self, key: char) -> bool {
        match key {
            'p' => {
                let before_pane = self.pane;
                let before_expanded = self.expanded;
                self.cycle_pane();
                before_pane != self.pane || before_expanded
            }
            'j' => {
                let len = self.len_for(self.pane);
                if len == 0 {
                    return false;
                }
                let idx = self.pane.index();
                if self.selected[idx] + 1 < len {
                    self.selected[idx] += 1;
                    true
                } else {
                    false
                }
            }
            'k' => {
                let idx = self.pane.index();
                if self.selected[idx] > 0 {
                    self.selected[idx] -= 1;
                    true
                } else {
                    false
                }
            }
            // 'l', Enter ('\n'), and 'v' all expand — 'v' is the "diff
            // view" alias called out for the PLANS pane (its expand shows
            // the plan-preview's refusal reason), but is honoured uniformly
            // across every pane for keymap consistency.
            'l' | '\n' | 'v' => {
                if self.expanded {
                    false
                } else {
                    self.expanded = true;
                    true
                }
            }
            // 'h' = back: collapses an expanded row without changing pane
            // or selection.
            'h' if self.expanded => {
                self.expanded = false;
                true
            }
            'g' => {
                let idx = self.pane.index();
                let changed = self.selected[idx] != 0 || self.expanded;
                self.selected[idx] = 0;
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

    /// Renders one catalog (or pending) row with a `marker` prefix
    /// (selection cursor) — shared by the CATALOG pane and the APPLY-TIER
    /// pane's "pending" sub-list so both present identical row formatting.
    fn render_catalog_row(marker: &str, row: &CatalogRowView, w: usize) -> String {
        match row {
            CatalogRowView::Parsed(c) => {
                let parent_tag = if c.parent.is_empty() {
                    String::new()
                } else {
                    format!(" {D}<- {}{R}", truncate(&c.parent, 24))
                };
                format!(
                    "{marker}{} {D}({}){R}{parent_tag} {D}fp={}{R}",
                    truncate(&c.node_id, w.saturating_sub(40).max(10)),
                    truncate(&c.habitat_type, 12),
                    truncate(&c.fp, 16),
                )
            }
            CatalogRowView::Raw(raw) => {
                format!(
                    "{marker}{D}[unparsed] {}{R}",
                    truncate(raw, w.saturating_sub(20).max(10))
                )
            }
        }
    }

    /// Shared window/selection bookkeeping for a `pane`'s row list: resolves
    /// the visible `[start, end)` slice (via [`window_for_selection`]) and
    /// the in-range selected index — the setup every `render_*` method
    /// needs before it walks its rows. Factored out once so the four
    /// near-identical setups don't each carry their own copy.
    fn window_and_selected(&self, pane: HabfactPane, len: usize, render_cap: usize, body_budget: usize) -> (usize, usize, usize) {
        let idx = pane.index();
        let cap = render_cap.min(body_budget.max(1));
        let (start, end) = window_for_selection(len, cap, self.selected[idx]);
        let sel = self.selected[idx].min(len.saturating_sub(1));
        (start, end, sel)
    }

    /// The selection-cursor marker prefix for row `abs` (`"> "` when it is
    /// the pane's selected row, `"  "` otherwise; never marked on an empty
    /// list).
    fn row_marker(len: usize, abs: usize, sel: usize) -> &'static str {
        if len > 0 && abs == sel {
            "> "
        } else {
            "  "
        }
    }

    /// Appends the shared list-footer: a `+N more` note when the window cut
    /// the list short, or `empty_note` when the list has no rows at all —
    /// the two footer states every `render_*` method ends its row loop
    /// with.
    fn push_list_footer(lines: &mut Vec<RenderLine>, len: usize, end: usize, empty_note: &str) {
        if len > end {
            lines.push(RenderLine::new(format!(" {D}+{} more{R}", len - end)));
        }
        if len == 0 {
            lines.push(RenderLine::new(format!(" {D}{empty_note}{R}")));
        }
    }

    fn render_catalog(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let rows = &self.snapshot.catalog;
        let len = rows.len();
        lines.push(RenderLine::new(format!(" CATALOG {D}{len} specs{R}")));

        let (start, end, sel) =
            self.window_and_selected(HabfactPane::Catalog, len, CATALOG_RENDER_CAP, body_budget);
        for (i, row) in rows[start..end].iter().enumerate() {
            let abs = start + i;
            let marker = Self::row_marker(len, abs, sel);
            lines.push(RenderLine::new(Self::render_catalog_row(marker, row, w)));
            if self.expanded && abs == sel {
                if let CatalogRowView::Parsed(c) = row {
                    let emitted = if self.emit_status_for(&c.node_id) { "yes" } else { "no" };
                    lines.push(RenderLine::new(format!(
                        "   {D}plan={} emitted={emitted}{R}",
                        self.plan_status_for(&c.node_id),
                    )));
                }
            }
        }
        Self::push_list_footer(lines, len, end, "no catalog entries observed");
    }

    fn render_plans(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let rows = &self.snapshot.plans;
        let len = rows.len();
        lines.push(RenderLine::new(format!(" PLANS {D}{len} previewed{R}")));

        let (start, end, sel) =
            self.window_and_selected(HabfactPane::Plans, len, PLANS_RENDER_CAP, body_budget);
        for (i, row) in rows[start..end].iter().enumerate() {
            let abs = start + i;
            let marker = Self::row_marker(len, abs, sel);
            match row {
                PlanRowView::Parsed(p) => {
                    let (col, verdict) = if p.ok {
                        (GRN, "OK".to_string())
                    } else {
                        (RED, format!("REFUSED({})", p.issues))
                    };
                    lines.push(RenderLine::new(format!(
                        "{marker}{} {col}{verdict}{R}",
                        truncate(&p.node_id, w.saturating_sub(30).max(10)),
                    )));
                    if self.expanded && abs == sel && !p.first_issue.is_empty() {
                        lines.push(RenderLine::new(format!(
                            "   {D}{}{R}",
                            truncate(&p.first_issue, w.saturating_sub(6).max(10))
                        )));
                    }
                }
                PlanRowView::Raw(raw) => {
                    lines.push(RenderLine::new(format!(
                        "{marker}{D}[unparsed] {}{R}",
                        truncate(raw, w.saturating_sub(20).max(10))
                    )));
                }
            }
        }
        Self::push_list_footer(lines, len, end, "no plan previews observed");
    }

    fn render_receipts(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let rows = &self.snapshot.receipts;
        let len = rows.len();
        lines.push(RenderLine::new(format!(" RECEIPTS {D}{len} emitted{R}")));

        let (start, end, sel) =
            self.window_and_selected(HabfactPane::Receipts, len, RECEIPTS_RENDER_CAP, body_budget);
        for (i, row) in rows[start..end].iter().enumerate() {
            let abs = start + i;
            let marker = Self::row_marker(len, abs, sel);
            match row {
                ReceiptRowView::Parsed(r) => {
                    lines.push(RenderLine::new(format!(
                        "{marker}{} {D}sha={} files={} ts={}{R}",
                        truncate(&r.name, w.saturating_sub(50).max(10)),
                        truncate(&r.spec_sha, 10),
                        r.file_count,
                        r.emitted_at,
                    )));
                    if self.expanded && abs == sel && !r.layout_sha.is_empty() {
                        lines.push(RenderLine::new(format!(
                            "   {D}layout_sha={}{R}",
                            truncate(&r.layout_sha, w.saturating_sub(16).max(10))
                        )));
                    }
                }
                ReceiptRowView::Raw(raw) => {
                    lines.push(RenderLine::new(format!(
                        "{marker}{D}[unparsed] {}{R}",
                        truncate(raw, w.saturating_sub(20).max(10))
                    )));
                }
            }
        }
        Self::push_list_footer(lines, len, end, "no receipts observed");
    }

    fn render_apply_tier(&self, lines: &mut Vec<RenderLine>, w: usize, body_budget: usize) {
        let armed =
            !(self.snapshot.arming.is_empty() || self.snapshot.arming.eq_ignore_ascii_case("not-set"));
        let (col, disp) = if armed { (GRN, "set") } else { (D, "not-set") };
        lines.push(RenderLine::new(format!(
            " APPLY-TIER {col}ARM {ARM_KEY_LABEL} = {disp}{R}"
        )));
        lines.push(RenderLine::new(format!(
            " {D}Tier-0 operator: habfact emit <spec> --out-root habfact-out{R}"
        )));
        lines.push(RenderLine::new(format!(
            " {D}Tier-1 Luke-armed apply: gated by {ARM_KEY_LABEL}{R}"
        )));

        let pending = self.pending();
        let len = pending.len();
        lines.push(RenderLine::new(format!(" PENDING {D}{len} not yet emitted{R}")));

        let (start, end, sel) =
            self.window_and_selected(HabfactPane::ApplyTier, len, PENDING_RENDER_CAP, body_budget);
        for (i, row) in pending[start..end].iter().enumerate() {
            let abs = start + i;
            let marker = Self::row_marker(len, abs, sel);
            lines.push(RenderLine::new(Self::render_catalog_row(marker, row, w)));
        }
        Self::push_list_footer(lines, len, end, "fully emitted \u{2014} nothing pending");
    }
}

impl Default for HabitatFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl HabitatModule for HabitatFactory {
    fn id(&self) -> &'static str {
        "habitat_factory"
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
            HabitatEvent::PipeCommand { name, payload } => match name.as_str() {
                HABFACT_DATA_PIPE => self.apply_payload(payload),
                HABFACT_REFRESH_PIPE => {
                    let trimmed = payload.trim();
                    if trimmed.is_empty() {
                        false
                    } else {
                        self.select_by_node_id(trimmed)
                    }
                }
                _ => false,
            },
            HabitatEvent::Tick { .. } => {
                self.ticks_since_data = self.ticks_since_data.saturating_add(1);
                false
            }
            HabitatEvent::KeyPress { key } => self.handle_key(*key),
            HabitatEvent::BridgeData { .. } | HabitatEvent::BridgeError { .. } => false,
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
            " {B}{CYN}HABFACT{R} {D}v{MODULE_VERSION}{R}{err_tag}{}",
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
            HabfactPane::Catalog => self.render_catalog(&mut lines, w, body_budget),
            HabfactPane::Plans => self.render_plans(&mut lines, w, body_budget),
            HabfactPane::Receipts => self.render_receipts(&mut lines, w, body_budget),
            HabfactPane::ApplyTier => self.render_apply_tier(&mut lines, w, body_budget),
        }

        if let Some(err) = &self.parse_error {
            lines.push(RenderLine::new(format!(
                " {D}parse-error: {} \u{2014} showing last good snapshot{R}",
                truncate(err, w.saturating_sub(30).max(8))
            )));
        }

        lines.push(RenderLine::new(format!(
            " {D}[p]ane [j/k]select [l/Enter/v]expand [h]back [g]top{R}"
        )));
        lines.push(RenderLine::new(format!(
            " {D}witness-only \u{2014} compile/apply: habfact CLI (operator Tier-0 / Luke-armed){R}"
        )));

        lines
    }

    fn serialize_state(&self) -> Option<String> {
        // Persist only the lightweight view cursor; the snapshot re-feeds on resume.
        serde_json::to_string(&(self.pane.index(), self.selected, self.expanded)).ok()
    }

    fn restore_state(&mut self, state: &str) {
        if let Ok((idx, selected, expanded)) = serde_json::from_str::<(usize, [usize; 4], bool)>(state) {
            self.pane = HabfactPane::from_index(idx).unwrap_or_default();
            self.selected = selected;
            self.expanded = expanded;
        }
    }

    fn subscriptions(&self) -> Vec<EventCategory> {
        vec![
            EventCategory::BridgeResponse, // self-poll snapshot feed
            EventCategory::KeyPress,
            EventCategory::Tick,
            EventCategory::PipeCommand, // manual `habfact-data` / `habfact-refresh` fallback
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
        "catalog": [
            {"node_id":"ai-research@3","habitat_type":"research","parent":"","fp":"dc92e94519e8224d"},
            {"node_id":"gate-arena@1","habitat_type":"testing","parent":"","fp":"42d2d8a40cd9d572"}
        ],
        "plans": [
            {"node_id":"ai-research@3","ok":true,"issues":0,"first_issue":""},
            {"node_id":"gate-arena@1","ok":false,"issues":2,"first_issue":"name must be lowercase"}
        ],
        "receipts": [
            {"name":"ai-research@3","spec_sha":"465188a1ac846d4417579177","emitted_at":1751490000,"file_count":4,"layout_sha":"73c123530dff198b9141"}
        ],
        "arming": "not-set",
        "errors": []
    }"#;

    fn loaded() -> HabitatFactory {
        let mut hf = HabitatFactory::new();
        let v: Value = serde_json::from_str(GOLDEN).expect("golden json");
        assert!(hf.apply_value(&v), "golden fixture must parse");
        hf
    }

    fn bridge(tag: &str, data: Value) -> HabitatEvent {
        HabitatEvent::BridgeData {
            module_id: "habitat_factory".into(),
            tag: tag.into(),
            data,
        }
    }

    fn pipe(name: &str, payload: &str) -> HabitatEvent {
        HabitatEvent::PipeCommand {
            name: name.into(),
            payload: payload.into(),
        }
    }

    fn keyp(k: char) -> HabitatEvent {
        HabitatEvent::KeyPress { key: k }
    }

    fn joined(hf: &HabitatFactory) -> String {
        hf.render(30, 100).iter().map(|l| l.content.as_str()).collect::<String>()
    }

    // ── NACK / pipe consts (host-testable exact strings) ────────────────────────

    #[test]
    fn habfact_compile_nack_is_exact_string() {
        assert_eq!(
            HABFACT_COMPILE_NACK,
            "NACK use: habfact emit <spec> --out-root <dir> (operator Tier-0) / Luke-armed apply — witness never compiles"
        );
    }

    #[test]
    fn habfact_compile_pipe_name_is_exact() {
        assert_eq!(HABFACT_COMPILE_PIPE, "habfact-compile");
    }

    #[test]
    fn habfact_compile_nack_starts_with_nack_marker() {
        assert!(HABFACT_COMPILE_NACK.starts_with("NACK "));
    }

    #[test]
    fn habfact_compile_nack_names_witness_never_compiles() {
        assert!(HABFACT_COMPILE_NACK.contains("witness never compiles"));
    }

    #[test]
    fn habfact_data_and_refresh_pipe_names_are_distinct_from_compile() {
        assert_ne!(HABFACT_DATA_PIPE, HABFACT_COMPILE_PIPE);
        assert_ne!(HABFACT_REFRESH_PIPE, HABFACT_COMPILE_PIPE);
        assert_ne!(HABFACT_DATA_PIPE, HABFACT_REFRESH_PIPE);
    }

    // ── construction / identity ──────────────────────────────────────────────────

    #[test]
    fn new_starts_on_catalog_pane_no_snapshot() {
        let hf = HabitatFactory::new();
        assert_eq!(hf.pane, HabfactPane::Catalog);
        assert!(!hf.expanded);
        assert_eq!(hf.snapshot.catalog.len(), 0);
    }

    #[test]
    fn default_equals_new() {
        let a = HabitatFactory::default();
        assert_eq!(a.pane, HabfactPane::Catalog);
        assert!(!a.expanded);
    }

    #[test]
    fn id_and_version_are_stable() {
        let hf = HabitatFactory::new();
        assert_eq!(hf.id(), "habitat_factory");
        assert_eq!(hf.version(), "0.1.0");
    }

    #[test]
    fn subscriptions_cover_bridge_key_tick_and_pipe() {
        let subs = HabitatFactory::new().subscriptions();
        assert!(subs.contains(&EventCategory::BridgeResponse));
        assert!(subs.contains(&EventCategory::KeyPress));
        assert!(subs.contains(&EventCategory::Tick));
        assert!(
            subs.contains(&EventCategory::PipeCommand),
            "unlike loom_core/innovation_engine, this module accepts a manual data-pipe fallback"
        );
    }

    #[test]
    fn data_sources_is_empty_command_source_fed() {
        assert!(HabitatFactory::new().data_sources().is_empty());
    }

    #[test]
    fn command_sources_declares_the_snapshot_helper() {
        let cs = HabitatFactory::new().command_sources();
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].tag, "habfact_snapshot");
        assert_eq!(cs[0].module_id, "habitat_factory");
        assert!(cs[0].argv[0].starts_with('/'), "argv[0] must be absolute");
        assert!(cs[0].argv[0].ends_with("habfact-snapshot"));
        assert!((cs[0].interval_secs - DEFAULT_POLL_SECS).abs() < f64::EPSILON);
    }

    #[test]
    fn init_reads_poll_secs_from_kernel_poll_config_field() {
        let mut hf = HabitatFactory::new();
        let (config, _warnings) = ModuleConfig::from_btree(&{
            let mut m = std::collections::BTreeMap::new();
            m.insert("kernel_poll".to_string(), "12.0".to_string());
            m
        });
        hf.init(&config);
        assert!((hf.poll_secs - 12.0).abs() < f64::EPSILON);
        let cs = hf.command_sources();
        assert!((cs[0].interval_secs - 12.0).abs() < f64::EPSILON);
    }

    // ── golden parse ──────────────────────────────────────────────────────────────

    #[test]
    fn golden_fixture_parses() {
        let hf = loaded();
        assert_eq!(hf.snapshot.v, 1);
        assert_eq!(hf.snapshot.catalog.len(), 2);
    }

    #[test]
    fn golden_fixture_has_expected_sections() {
        let hf = loaded();
        assert_eq!(hf.snapshot.plans.len(), 2);
        assert_eq!(hf.snapshot.receipts.len(), 1);
        assert_eq!(hf.snapshot.arming, "not-set");
        assert!(hf.snapshot.errors.is_empty());
    }

    #[test]
    fn golden_fixture_rows_are_all_parsed_not_raw() {
        let hf = loaded();
        assert!(hf.snapshot.catalog.iter().all(|r| matches!(r, CatalogRowView::Parsed(_))));
        assert!(hf.snapshot.plans.iter().all(|r| matches!(r, PlanRowView::Parsed(_))));
        assert!(hf.snapshot.receipts.iter().all(|r| matches!(r, ReceiptRowView::Parsed(_))));
    }

    #[test]
    fn empty_object_parses_to_all_defaults() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&serde_json::json!({})));
        assert_eq!(hf.snapshot.v, 0);
        assert!(hf.snapshot.catalog.is_empty());
        assert!(hf.snapshot.plans.is_empty());
        assert!(hf.snapshot.receipts.is_empty());
        assert_eq!(hf.snapshot.arming, "");
    }

    #[test]
    fn partial_payload_only_catalog_parses_other_sections_default() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&serde_json::json!({"catalog": [{"node_id":"x@1"}]})));
        assert_eq!(hf.snapshot.catalog.len(), 1);
        assert!(hf.snapshot.plans.is_empty());
        assert!(hf.snapshot.receipts.is_empty());
    }

    #[test]
    fn malformed_whole_value_ignored_keeps_prior_state() {
        let mut hf = loaded();
        let before = hf.snapshot.catalog.len();
        assert!(!hf.apply_value(&serde_json::json!("not an object")));
        assert_eq!(hf.snapshot.catalog.len(), before);
    }

    #[test]
    fn malformed_whole_value_sets_parse_error() {
        let mut hf = loaded();
        assert!(hf.parse_error.is_none());
        hf.apply_value(&serde_json::json!("garbage"));
        assert!(hf.parse_error.is_some());
    }

    #[test]
    fn successful_reparse_clears_prior_parse_error() {
        let mut hf = loaded();
        hf.apply_value(&serde_json::json!("garbage"));
        assert!(hf.parse_error.is_some());
        let v: Value = serde_json::from_str(GOLDEN).unwrap();
        assert!(hf.apply_value(&v));
        assert!(hf.parse_error.is_none());
    }

    #[test]
    fn drift_tolerant_unknown_top_level_fields() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&serde_json::json!({"v": 2, "future_field": 42, "catalog": []})));
        assert_eq!(hf.snapshot.v, 2);
    }

    #[test]
    fn wrong_type_for_arming_field_fails_envelope_parse_gracefully() {
        let mut hf = loaded();
        let before = hf.snapshot.arming.clone();
        assert!(!hf.apply_value(&serde_json::json!({"arming": 42})));
        assert_eq!(hf.snapshot.arming, before);
    }

    // ── per-row resilience: unparseable rows rendered dim-raw, never dropped ────

    #[test]
    fn catalog_row_that_is_not_an_object_becomes_raw_view_not_dropped() {
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({"catalog": [{"node_id":"a@1"}, 42, "oops"]});
        assert!(hf.apply_value(&payload));
        assert_eq!(hf.snapshot.catalog.len(), 3, "no row is dropped");
        assert!(matches!(hf.snapshot.catalog[0], CatalogRowView::Parsed(_)));
        assert!(matches!(hf.snapshot.catalog[1], CatalogRowView::Raw(_)));
        assert!(matches!(hf.snapshot.catalog[2], CatalogRowView::Raw(_)));
    }

    #[test]
    fn plans_row_that_is_not_an_object_becomes_raw_view_not_dropped() {
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({"plans": [{"node_id":"a@1","ok":true}, [1,2,3]]});
        assert!(hf.apply_value(&payload));
        assert_eq!(hf.snapshot.plans.len(), 2);
        assert!(matches!(hf.snapshot.plans[1], PlanRowView::Raw(_)));
    }

    #[test]
    fn receipts_row_that_is_not_an_object_becomes_raw_view_not_dropped() {
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({"receipts": [{"name":"a@1"}, null]});
        assert!(hf.apply_value(&payload));
        assert_eq!(hf.snapshot.receipts.len(), 2);
        assert!(matches!(hf.snapshot.receipts[1], ReceiptRowView::Raw(_)));
    }

    #[test]
    fn raw_row_preview_is_length_bounded() {
        let mut hf = HabitatFactory::new();
        let huge_bad_row = serde_json::Value::String("x".repeat(500));
        let payload = serde_json::json!({"catalog": [huge_bad_row]});
        assert!(hf.apply_value(&payload));
        if let CatalogRowView::Raw(raw) = &hf.snapshot.catalog[0] {
            assert!(raw.chars().count() <= RAW_ROW_MAX);
        } else {
            panic!("expected a Raw fallback view");
        }
    }

    #[test]
    fn raw_row_renders_dim_unparsed_marker_in_catalog_pane() {
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({"catalog": [1, 2, 3]});
        assert!(hf.apply_value(&payload));
        let text = joined(&hf);
        assert!(text.contains("[unparsed]"));
    }

    // ── ingestion caps ────────────────────────────────────────────────────────────

    #[test]
    fn catalog_ingestion_cap_truncates_oversized_array() {
        let mut hf = HabitatFactory::new();
        let rows: Vec<_> = (0..300).map(|i| serde_json::json!({"node_id": format!("n{i}@1")})).collect();
        assert!(hf.apply_value(&serde_json::json!({"catalog": rows})));
        assert_eq!(hf.snapshot.catalog.len(), CATALOG_INGEST_CAP);
    }

    #[test]
    fn plans_ingestion_cap_truncates_oversized_array() {
        let mut hf = HabitatFactory::new();
        let rows: Vec<_> = (0..300).map(|i| serde_json::json!({"node_id": format!("n{i}@1")})).collect();
        assert!(hf.apply_value(&serde_json::json!({"plans": rows})));
        assert_eq!(hf.snapshot.plans.len(), PLANS_INGEST_CAP);
    }

    #[test]
    fn receipts_ingestion_cap_truncates_oversized_array() {
        let mut hf = HabitatFactory::new();
        let rows: Vec<_> = (0..300).map(|i| serde_json::json!({"name": format!("n{i}@1")})).collect();
        assert!(hf.apply_value(&serde_json::json!({"receipts": rows})));
        assert_eq!(hf.snapshot.receipts.len(), RECEIPTS_INGEST_CAP);
    }

    // ── render caps ────────────────────────────────────────────────────────────────

    fn snapshot_with_n_catalog(n: usize) -> Value {
        let rows: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"node_id": format!("n{i}@1"), "habitat_type":"coding"}))
            .collect();
        serde_json::json!({"catalog": rows})
    }

    #[test]
    fn catalog_render_cap_shows_at_most_render_cap_rows() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(60)));
        let lines = hf.render(90, 100);
        let count = lines.iter().filter(|l| l.content.contains("(coding)")).count();
        assert_eq!(count, CATALOG_RENDER_CAP);
        let joined_text: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(joined_text.contains(&format!("+{} more", 60 - CATALOG_RENDER_CAP)));
    }

    #[test]
    fn catalog_render_shows_fewer_than_cap_when_list_is_smaller() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(5)));
        let lines = hf.render(90, 100);
        let count = lines.iter().filter(|l| l.content.contains("(coding)")).count();
        assert_eq!(count, 5);
        let joined_text: String = lines.iter().map(|l| l.content.as_str()).collect();
        assert!(!joined_text.contains("more"));
    }

    #[test]
    fn empty_catalog_shows_honest_zero_state() {
        let hf = HabitatFactory::new();
        let text = joined(&hf);
        assert!(text.contains("no catalog entries observed"));
    }

    #[test]
    fn empty_plans_shows_honest_zero_state() {
        let mut hf = HabitatFactory::new();
        hf.handle_event(&keyp('p'));
        let text = joined(&hf);
        assert!(text.contains("no plan previews observed"));
    }

    #[test]
    fn empty_receipts_shows_honest_zero_state() {
        let mut hf = HabitatFactory::new();
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p'));
        let text = joined(&hf);
        assert!(text.contains("no receipts observed"));
    }

    // ── keymap: pane cycling ─────────────────────────────────────────────────────

    #[test]
    fn p_cycles_through_all_four_panes_and_wraps() {
        let mut hf = HabitatFactory::new();
        assert_eq!(hf.pane, HabfactPane::Catalog);
        hf.handle_event(&keyp('p'));
        assert_eq!(hf.pane, HabfactPane::Plans);
        hf.handle_event(&keyp('p'));
        assert_eq!(hf.pane, HabfactPane::Receipts);
        hf.handle_event(&keyp('p'));
        assert_eq!(hf.pane, HabfactPane::ApplyTier);
        hf.handle_event(&keyp('p'));
        assert_eq!(hf.pane, HabfactPane::Catalog);
    }

    #[test]
    fn p_resets_expanded_flag() {
        let mut hf = loaded();
        hf.handle_event(&keyp('l'));
        assert!(hf.expanded);
        hf.handle_event(&keyp('p'));
        assert!(!hf.expanded);
    }

    #[test]
    fn pane_index_and_from_index_round_trip() {
        for pane in ALL_PANES {
            assert_eq!(HabfactPane::from_index(pane.index()), Some(pane));
        }
        assert_eq!(HabfactPane::from_index(99), None);
    }

    #[test]
    fn pane_labels_are_expected_strings() {
        assert_eq!(HabfactPane::Catalog.label(), "CATALOG");
        assert_eq!(HabfactPane::Plans.label(), "PLANS");
        assert_eq!(HabfactPane::Receipts.label(), "RECEIPTS");
        assert_eq!(HabfactPane::ApplyTier.label(), "APPLY-TIER");
    }

    // ── keymap: select (j/k) ─────────────────────────────────────────────────────

    #[test]
    fn j_advances_selection_bounded_by_length() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(3)));
        assert_eq!(hf.selected[0], 0);
        assert!(hf.handle_event(&keyp('j')));
        assert_eq!(hf.selected[0], 1);
        assert!(hf.handle_event(&keyp('j')));
        assert_eq!(hf.selected[0], 2);
        assert!(!hf.handle_event(&keyp('j')), "cannot advance past last row");
        assert_eq!(hf.selected[0], 2);
    }

    #[test]
    fn k_retreats_selection_bounded_by_zero() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(3)));
        hf.handle_event(&keyp('j'));
        hf.handle_event(&keyp('j'));
        assert!(hf.handle_event(&keyp('k')));
        assert_eq!(hf.selected[0], 1);
        assert!(hf.handle_event(&keyp('k')));
        assert_eq!(hf.selected[0], 0);
        assert!(!hf.handle_event(&keyp('k')), "cannot retreat below zero");
    }

    #[test]
    fn j_on_empty_pane_is_noop() {
        let mut hf = HabitatFactory::new();
        assert!(!hf.handle_event(&keyp('j')));
    }

    #[test]
    fn g_resets_selection_and_expand() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(5)));
        hf.handle_event(&keyp('j'));
        hf.handle_event(&keyp('j'));
        hf.handle_event(&keyp('l'));
        assert!(hf.handle_event(&keyp('g')));
        assert_eq!(hf.selected[0], 0);
        assert!(!hf.expanded);
    }

    #[test]
    fn g_at_top_already_is_noop() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(5)));
        assert!(!hf.handle_event(&keyp('g')));
    }

    // ── keymap: expand (l / Enter / v) + back (h) ───────────────────────────────

    #[test]
    fn l_expands_and_second_l_is_noop() {
        let mut hf = loaded();
        assert!(hf.handle_event(&keyp('l')));
        assert!(hf.expanded);
        assert!(!hf.handle_event(&keyp('l')));
    }

    #[test]
    fn enter_key_also_expands() {
        let mut hf = loaded();
        assert!(hf.handle_event(&keyp('\n')));
        assert!(hf.expanded);
    }

    #[test]
    fn v_also_expands_diff_view() {
        let mut hf = loaded();
        assert!(hf.handle_event(&keyp('v')));
        assert!(hf.expanded);
    }

    #[test]
    fn h_collapses_expanded_state() {
        let mut hf = loaded();
        hf.handle_event(&keyp('l'));
        assert!(hf.expanded);
        assert!(hf.handle_event(&keyp('h')));
        assert!(!hf.expanded);
    }

    #[test]
    fn h_when_not_expanded_is_noop() {
        let mut hf = loaded();
        assert!(!hf.expanded);
        assert!(!hf.handle_event(&keyp('h')));
    }

    #[test]
    fn unknown_key_is_noop() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&keyp('z')));
    }

    #[test]
    fn plans_expand_shows_first_issue_text() {
        let mut hf = loaded();
        hf.handle_event(&keyp('p')); // -> Plans
        hf.handle_event(&keyp('j')); // select gate-arena@1 (the REFUSED row)
        hf.handle_event(&keyp('l')); // expand
        let text = joined(&hf);
        assert!(text.contains("name must be lowercase"));
    }

    #[test]
    fn receipts_expand_shows_layout_sha() {
        let mut hf = loaded();
        hf.handle_event(&keyp('p')); // -> Plans
        hf.handle_event(&keyp('p')); // -> Receipts
        hf.handle_event(&keyp('l')); // expand
        let text = joined(&hf);
        assert!(text.contains("layout_sha=73c123530dff198b9141"));
    }

    #[test]
    fn catalog_expand_shows_plan_and_emit_cross_reference() {
        let mut hf = loaded();
        hf.handle_event(&keyp('l')); // expand ai-research@3 (selected 0)
        let text = joined(&hf);
        assert!(text.contains("plan=OK"));
        assert!(text.contains("emitted=yes"));
    }

    #[test]
    fn catalog_expand_shows_not_emitted_for_pending_entry() {
        let mut hf = loaded();
        hf.handle_event(&keyp('j')); // select gate-arena@1 (no receipt in GOLDEN)
        hf.handle_event(&keyp('l'));
        let text = joined(&hf);
        assert!(text.contains("emitted=no"));
    }

    // ── cross-reference helpers ──────────────────────────────────────────────────

    #[test]
    fn plan_status_for_unknown_node_id_is_dash() {
        let hf = loaded();
        assert_eq!(hf.plan_status_for("nonexistent@9"), "-");
    }

    #[test]
    fn plan_status_for_ok_node_is_ok() {
        let hf = loaded();
        assert_eq!(hf.plan_status_for("ai-research@3"), "OK");
    }

    #[test]
    fn plan_status_for_refused_node_shows_issue_count() {
        let hf = loaded();
        assert_eq!(hf.plan_status_for("gate-arena@1"), "REFUSED(2)");
    }

    #[test]
    fn emit_status_for_known_receipt_is_true() {
        let hf = loaded();
        assert!(hf.emit_status_for("ai-research@3"));
    }

    #[test]
    fn emit_status_for_unemitted_entry_is_false() {
        let hf = loaded();
        assert!(!hf.emit_status_for("gate-arena@1"));
    }

    // ── pending / APPLY-TIER ─────────────────────────────────────────────────────

    #[test]
    fn pending_excludes_entries_with_a_matching_receipt() {
        let hf = loaded();
        let pending = hf.pending();
        assert_eq!(pending.len(), 1);
        assert!(matches!(&pending[0], CatalogRowView::Parsed(row) if row.node_id == "gate-arena@1"));
    }

    #[test]
    fn pending_includes_raw_catalog_rows_unconditionally() {
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({"catalog": [1], "receipts": []});
        assert!(hf.apply_value(&payload));
        assert_eq!(hf.pending().len(), 1);
    }

    #[test]
    fn apply_tier_pane_renders_arming_and_pending_count() {
        let mut hf = loaded();
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p')); // -> ApplyTier
        let text = joined(&hf);
        assert!(text.contains("not-set"));
        assert!(text.contains("PENDING"));
        assert!(text.contains("gate-arena@1"));
    }

    #[test]
    fn apply_tier_pane_shows_armed_green_when_set() {
        let mut hf = loaded();
        hf.snapshot.arming = "set".to_string();
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p'));
        let text = joined(&hf);
        assert!(text.contains("= set"));
    }

    #[test]
    fn apply_tier_shows_fully_emitted_when_nothing_pending() {
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({
            "catalog": [{"node_id":"x@1"}],
            "receipts": [{"name":"x@1"}],
        });
        assert!(hf.apply_value(&payload));
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('p'));
        let text = joined(&hf);
        assert!(text.contains("nothing pending"));
    }

    // ── habfact-data / habfact-refresh pipes ────────────────────────────────────

    #[test]
    fn habfact_data_pipe_applies_a_valid_payload() {
        let mut hf = HabitatFactory::new();
        assert!(hf.handle_event(&pipe(HABFACT_DATA_PIPE, GOLDEN)));
        assert_eq!(hf.snapshot.catalog.len(), 2);
    }

    #[test]
    fn habfact_data_pipe_with_garbage_payload_is_rejected() {
        let mut hf = HabitatFactory::new();
        assert!(!hf.handle_event(&pipe(HABFACT_DATA_PIPE, "{not json")));
        assert!(hf.parse_error.is_some());
    }

    #[test]
    fn habfact_refresh_with_known_node_id_selects_and_focuses_catalog() {
        let mut hf = loaded();
        hf.handle_event(&keyp('p')); // move off Catalog
        assert!(hf.handle_event(&pipe(HABFACT_REFRESH_PIPE, "gate-arena@1")));
        assert_eq!(hf.pane, HabfactPane::Catalog);
        assert_eq!(hf.selected[HabfactPane::Catalog.index()], 1);
    }

    #[test]
    fn habfact_refresh_with_unknown_node_id_is_noop() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&pipe(HABFACT_REFRESH_PIPE, "nonexistent@9")));
    }

    #[test]
    fn habfact_refresh_empty_payload_is_noop() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&pipe(HABFACT_REFRESH_PIPE, "")));
    }

    #[test]
    fn habfact_refresh_trims_whitespace_in_payload() {
        let mut hf = loaded();
        assert!(hf.handle_event(&pipe(HABFACT_REFRESH_PIPE, "  ai-research@3  ")));
        assert_eq!(hf.selected[HabfactPane::Catalog.index()], 0);
    }

    #[test]
    fn unknown_pipe_name_is_noop() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&pipe("some-other-pipe", "x")));
    }

    // ── event routing ─────────────────────────────────────────────────────────────

    #[test]
    fn bridge_data_on_snapshot_tag_applies() {
        let mut hf = HabitatFactory::new();
        let v: Value = serde_json::from_str(GOLDEN).unwrap();
        assert!(hf.handle_event(&bridge("habfact_snapshot", v)));
        assert_eq!(hf.snapshot.catalog.len(), 2);
    }

    #[test]
    fn bridge_data_on_other_tag_ignored() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&bridge("something_else", serde_json::json!({"v": 99}))));
        assert_eq!(hf.snapshot.v, 1, "unrelated tag must not overwrite state");
    }

    #[test]
    fn bridge_error_event_ignored() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&HabitatEvent::BridgeError {
            module_id: "x".into(),
            tag: "habfact_snapshot".into(),
        }));
    }

    #[test]
    fn tick_event_increments_stale_counter_but_never_renders() {
        let mut hf = loaded();
        assert!(!hf.handle_event(&HabitatEvent::Tick { tick: 1 }));
        assert_eq!(hf.ticks_since_data, 1);
    }

    // ── stale tag ────────────────────────────────────────────────────────────────

    #[test]
    fn fresh_snapshot_shows_no_stale_tag() {
        let hf = loaded();
        let text = joined(&hf);
        assert!(!text.contains("STALE"));
    }

    #[test]
    fn many_ticks_without_data_shows_stale_tag() {
        let mut hf = loaded();
        for _ in 0..20 {
            hf.handle_event(&HabitatEvent::Tick { tick: 1 });
        }
        let text = joined(&hf);
        assert!(text.contains("STALE"));
    }

    // ── errors count (never rendered raw) ───────────────────────────────────────

    #[test]
    fn errors_present_renders_count_marker() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(
            &serde_json::json!({"errors": ["distinct-marker-one", "distinct-marker-two", "distinct-marker-three"]})
        ));
        let text = joined(&hf);
        assert!(text.contains("!3"));
        assert!(
            !text.contains("distinct-marker"),
            "raw error text must never render"
        );
    }

    #[test]
    fn no_errors_shows_no_error_marker_in_header() {
        let hf = loaded();
        let header = hf.render(30, 100)[0].content.clone();
        assert!(!header.contains('!'));
    }

    // ── serialize / restore state ────────────────────────────────────────────────

    #[test]
    fn serialize_and_restore_round_trips_view_cursor() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(5)));
        hf.handle_event(&keyp('j'));
        hf.handle_event(&keyp('p'));
        hf.handle_event(&keyp('l'));
        let state = hf.serialize_state().expect("must serialize");

        let mut restored = HabitatFactory::new();
        restored.restore_state(&state);
        assert_eq!(restored.pane, HabfactPane::Plans);
        assert!(restored.expanded);
        assert_eq!(restored.selected[HabfactPane::Catalog.index()], 1);
    }

    #[test]
    fn restore_state_with_garbage_is_ignored() {
        let mut hf = HabitatFactory::new();
        hf.restore_state("not valid json");
        assert_eq!(hf.pane, HabfactPane::Catalog);
    }

    #[test]
    fn restore_state_with_out_of_range_index_falls_back_to_default_pane() {
        let mut hf = HabitatFactory::new();
        let state = serde_json::to_string(&(99usize, [0usize; 4], false)).unwrap();
        hf.restore_state(&state);
        assert_eq!(hf.pane, HabfactPane::Catalog);
    }

    // ── window_for_selection helper ──────────────────────────────────────────────

    #[test]
    fn window_for_selection_empty_list_is_zero_zero() {
        assert_eq!(window_for_selection(0, 10, 0), (0, 0));
    }

    #[test]
    fn window_for_selection_zero_cap_is_zero_zero() {
        assert_eq!(window_for_selection(10, 0, 3), (0, 0));
    }

    #[test]
    fn window_for_selection_list_smaller_than_cap_shows_everything() {
        assert_eq!(window_for_selection(5, 10, 2), (0, 5));
    }

    #[test]
    fn window_for_selection_centers_selection_in_middle_of_large_list() {
        let (start, end) = window_for_selection(100, 10, 50);
        assert!(start <= 50 && 50 < end);
        assert_eq!(end - start, 10);
    }

    #[test]
    fn window_for_selection_never_runs_past_the_end() {
        let (start, end) = window_for_selection(20, 10, 19);
        assert_eq!(end, 20);
        assert_eq!(start, 10);
    }

    #[test]
    fn window_for_selection_at_zero_starts_at_zero() {
        let (start, _) = window_for_selection(20, 10, 0);
        assert_eq!(start, 0);
    }

    #[test]
    fn window_for_selection_out_of_range_selection_clamps() {
        let (start, end) = window_for_selection(10, 5, 999);
        assert_eq!(end, 10);
        assert_eq!(end - start, 5);
    }

    // ── selection marker rendering ───────────────────────────────────────────────

    #[test]
    fn selected_row_renders_with_selection_marker() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(3)));
        let lines = hf.render(30, 100);
        let marked = lines.iter().filter(|l| l.content.starts_with("> ")).count();
        assert_eq!(marked, 1);
    }

    #[test]
    fn selection_marker_moves_with_j() {
        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&snapshot_with_n_catalog(3)));
        hf.handle_event(&keyp('j'));
        let lines = hf.render(30, 100);
        let marked_line = lines.iter().find(|l| l.content.starts_with("> ")).unwrap();
        assert!(marked_line.content.contains("n1@1"));
    }

    // ── ingestion sanitize: the hard-convention mutation-killed test ────────────

    #[test]
    fn sanitize_snapshot_scrubs_every_rendered_string_field() {
        // Every helper-derived string field this module can render is poisoned
        // here with a distinct ANSI-CSI-wrapped marker. If any single field's
        // sanitize call were dropped from `sanitize_snapshot`/`sanitize_*_row`,
        // that field's specific assertion below fails — this is not a coarse
        // "no ESC anywhere" check, it independently proves coverage per field.
        const ESC: char = '\u{1B}';
        let poison = |mark: &str| format!("{ESC}[31m{mark}{ESC}[0m");

        let payload = serde_json::json!({
            "v": 1,
            "ts": 1,
            "catalog": [{
                "node_id": poison("NODE_ID_MARK"),
                "habitat_type": poison("TYPE_MARK"),
                "parent": poison("PARENT_MARK"),
                "fp": poison("FP_MARK"),
            }],
            "plans": [{
                "node_id": poison("PLAN_NODE_MARK"),
                "ok": false,
                "issues": 1,
                "first_issue": poison("ISSUE_MARK"),
            }],
            "receipts": [{
                "name": poison("RCPT_NAME_MARK"),
                "spec_sha": poison("SHA_MARK"),
                "emitted_at": 1,
                "file_count": 1,
                "layout_sha": poison("LAYOUT_MARK"),
            }],
            "arming": poison("ARMING_MARK"),
            "errors": [],
        });

        let mut hf = HabitatFactory::new();
        assert!(hf.apply_value(&payload));

        let CatalogRowView::Parsed(c) = &hf.snapshot.catalog[0] else {
            panic!("expected a parsed catalog row");
        };
        assert!(!c.node_id.contains(ESC) && c.node_id.contains("NODE_ID_MARK"));
        assert!(!c.habitat_type.contains(ESC) && c.habitat_type.contains("TYPE_MARK"));
        assert!(!c.parent.contains(ESC) && c.parent.contains("PARENT_MARK"));
        assert!(!c.fp.contains(ESC) && c.fp.contains("FP_MARK"));

        let PlanRowView::Parsed(p) = &hf.snapshot.plans[0] else {
            panic!("expected a parsed plan row");
        };
        assert!(!p.node_id.contains(ESC) && p.node_id.contains("PLAN_NODE_MARK"));
        assert!(!p.first_issue.contains(ESC) && p.first_issue.contains("ISSUE_MARK"));

        let ReceiptRowView::Parsed(r) = &hf.snapshot.receipts[0] else {
            panic!("expected a parsed receipt row");
        };
        assert!(!r.name.contains(ESC) && r.name.contains("RCPT_NAME_MARK"));
        assert!(!r.spec_sha.contains(ESC) && r.spec_sha.contains("SHA_MARK"));
        assert!(!r.layout_sha.contains(ESC) && r.layout_sha.contains("LAYOUT_MARK"));

        assert!(!hf.snapshot.arming.contains(ESC) && hf.snapshot.arming.contains("ARMING_MARK"));
    }

    #[test]
    fn sanitize_snapshot_scrubs_raw_fallback_row_text_too() {
        const ESC: char = '\u{1B}';
        let poisoned_scalar = format!("{ESC}[31mRAW_ROW_MARK{ESC}[0m");
        let mut hf = HabitatFactory::new();
        let payload = serde_json::json!({"catalog": [poisoned_scalar]});
        assert!(hf.apply_value(&payload));
        let CatalogRowView::Raw(raw) = &hf.snapshot.catalog[0] else {
            panic!("expected a Raw fallback view (a bare string is not a CatalogRow object)");
        };
        assert!(!raw.contains(ESC));
        assert!(raw.contains("RAW_ROW_MARK"));
    }

    #[test]
    fn sanitize_strips_bare_escape_without_bracket() {
        let s = format!("a{}b", '\u{1B}');
        let out = sanitize(&s);
        assert_eq!(out, "ab");
    }

    #[test]
    fn sanitize_strips_newlines_and_tabs() {
        let s = "line1\nline2\ttabbed";
        let out = sanitize(s);
        assert_eq!(out, "line1line2tabbed");
    }

    #[test]
    fn sanitize_strips_del_character() {
        let s = format!("a{}b", '\u{7F}');
        assert_eq!(sanitize(&s), "ab");
    }

    #[test]
    fn sanitize_preserves_clean_text_verbatim() {
        assert_eq!(sanitize("hello world 123"), "hello world 123");
    }

    #[test]
    fn sanitize_preserves_unicode_non_control_text() {
        assert_eq!(sanitize("caf\u{e9} \u{2713}"), "caf\u{e9} \u{2713}");
    }

    #[test]
    fn sanitize_strips_multiple_csi_sequences_in_one_string() {
        let s = format!("{}[1mBOLD{}[0m plain {}[31mRED{}[0m", '\u{1B}', '\u{1B}', '\u{1B}', '\u{1B}');
        assert_eq!(sanitize(&s), "BOLD plain RED");
    }

    // ── module-own ANSI palette is never routed through sanitize ────────────────

    #[test]
    fn rendered_lines_still_carry_the_modules_own_ansi_colors() {
        let hf = loaded();
        let text = joined(&hf);
        assert!(text.contains(GRN) || text.contains(D), "own palette colors must survive render");
    }
}
