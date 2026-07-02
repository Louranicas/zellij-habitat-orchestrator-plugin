//! `habfact seed-handoff` — pane context-continuity packet seeding from an
//! emitted habitat, through the HSC governor ONLY (S1009146 HF-P6.T1).
//!
//! `habfact emit` compiles a `HabitatSpec` into `layout.kdl`, `seatmap.json`,
//! `receipt.json`, and two more artifacts, all under
//! `<out_root>/<name>@<version>/` ([`habfact::m3_emit::emit`]). This module
//! reads that output back and, for every seat in `seatmap.json`, builds one
//! `handoff`-family packet — the "anti-drift organ" fabric §7 describes —
//! and hands it to `bin/hsc put` on stdin. **This module never writes a
//! file itself** (HSC-INV discipline: the governor is the only write path;
//! no direct writes into `/dev/shm` or the journal ever happen here — the
//! only filesystem calls in [`seed_handoff`] are two reads, `seatmap.json`
//! and `receipt.json`).
//!
//! # The admission law (IE-B2)
//!
//! `config/hsc-families.toml`'s `[family.handoff]` entry is
//! `class_default = "causal"`, and the `handoff` family's own schema
//! (`loom-dependencies/schemas/handoff-packet.schema.json`) pins
//! `"class": {"const": "causal"}` — every handoff packet is causal, no
//! exceptions. The memory-causality law (IE-B2, constitutional: "provenance
//! absent on any memory write" is a hard red) says a causal write without
//! provenance is refused, never journaled. Here the packet's provenance
//! chain IS `receipt.json` — the only durable proof this habitat was
//! actually emitted (SHA-256-verified, read-back-law-checked at emit time,
//! [`habfact::m3_emit::emit`]). So when `receipt.json` is missing or does
//! not parse, there is nothing honest to cite as provenance, and this
//! module refuses before ever invoking the governor: **no receipt, no
//! causal packet** ([`SeedHandoffError::ReceiptRefused`]).
//!
//! # The honesty law (payload field derivation)
//!
//! [`build_payload`] is given exactly three inputs — the seatmap's habitat
//! identity, one [`Seat`] (`pane` + `genome`), and the [`Receipt`]
//! (`spec_sha` + `files` + `emitted_at`) — plus the concrete directory all
//! three files live in. Every payload field is derived from *only* those
//! inputs; nothing is guessed. Two fields this command genuinely cannot
//! know from those inputs (`branch`, real prior session/command history)
//! are left honestly empty or carry an explicit disclaimer rather than a
//! value that would look authoritative but is fabricated — see
//! [`build_payload`]'s doc comment for the field-by-field rationale.
//!
//! # No shell, ever
//!
//! Every governor invocation ([`invoke_hsc_put`]) is built as an explicit
//! `argv` vector ([`hsc_put_argv`]) passed to [`std::process::Command`]
//! directly — never a shell string, never `sh -c`. A hostile pane name or
//! provenance string can therefore never be interpreted as shell syntax;
//! it arrives at `bin/hsc` as a single, verbatim `argv` element (`bin/hsc`
//! is itself responsible for its own SQL/JSON injection defense on that
//! input — see its `hexs`/`san_key` helpers — this module's job is only to
//! never *introduce* a shell-interpretation layer on top of that).
//!
//! # Testing without touching real HSC state
//!
//! [`resolve_hsc_bin`] reads the real `HSC_BIN` environment variable in
//! production. This crate is `#![forbid(unsafe_code)]` (inherited from the
//! binary crate root, `main.rs`), and `std::env::set_var` has required an
//! `unsafe` block since Rust 1.82 (process-wide `setenv` is not
//! thread-safe) — so tests in this module never mutate real process
//! environment. Instead:
//!
//! * The *resolution logic* (`HSC_BIN`/`HSC_WS` present vs. absent) is
//!   covered by the pure [`resolve_env_or`] helper, exercised directly with
//!   synthetic `Some`/`None` inputs.
//! * The *governor invocation* is covered by calling [`seed_handoff`] with
//!   an explicit `hsc_bin: &Path` parameter pointing at a tiny fixture
//!   `bash` script the test itself writes into a tempdir (never the real
//!   `bin/hsc`, never real `/dev/shm/habitat-hsc` state) — this exercises
//!   the exact same code path production uses once `resolve_hsc_bin` has
//!   returned a path; `resolve_hsc_bin` itself does nothing to that path
//!   beyond returning it verbatim, so there is no behavior gap between "an
//!   env-resolved path" and "an explicitly-passed path" from
//!   [`seed_handoff`]'s point of view.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use habfact::m1_spec::Seat;
use habfact::m2_validate::is_kebab;
use habfact::m3_emit::{Receipt, SeatMap};

/// Default `HSC_WS` (workspace root) when the environment variable is not
/// set — mirrors `bin/hsc`'s own
/// `WS="${HSC_WS:-/home/louranicas/claude-code-workspace}"`.
const DEFAULT_HSC_WS: &str = "/home/louranicas/claude-code-workspace";

// ---------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------

/// Errors produced while seeding `handoff` packets for one emitted habitat.
#[derive(Debug, thiserror::Error)]
pub enum SeedHandoffError {
    /// `<name>@<version>` failed the same kebab-name/digits-version shape
    /// law [`habfact::m3_emit::emit`] enforces on `habitat.name`/
    /// `habitat.version` — the out-root traversal guard: a name/version
    /// pair this law admits can never contain `/`, `.`, or `..`, so the
    /// joined `<out_root>/<name>@<version>` path can never escape
    /// `out_root`.
    #[error(
        "invalid habitat identity '{identity}': expected '<kebab-name>@<digits>' (out-root traversal guard)"
    )]
    InvalidIdentity {
        /// The offending `<name>@<version>` argument, verbatim.
        identity: String,
    },

    /// `seatmap.json` could not be read off disk.
    #[error("seatmap not found or unreadable at '{path}': {detail}")]
    SeatmapUnreadable {
        /// The `seatmap.json` path that could not be read.
        path: String,
        /// The underlying I/O error, rendered for diagnostics.
        detail: String,
    },

    /// `seatmap.json` was read but does not parse as a [`SeatMap`].
    #[error("seatmap at '{path}' does not parse as a valid seatmap.json: {detail}")]
    SeatmapMalformed {
        /// The `seatmap.json` path whose content failed to parse.
        path: String,
        /// The underlying deserialize error, rendered for diagnostics.
        detail: String,
    },

    /// `seatmap.json`'s own `habitat` field disagrees with the
    /// `<name>@<version>` identity that was requested — a stale or
    /// mismatched artifact directory (e.g. copied under the wrong name).
    #[error(
        "seatmap at '{path}' declares habitat '{found}' but '{expected}' was requested — stale or mismatched artifact directory"
    )]
    SeatmapIdentityMismatch {
        /// The `seatmap.json` path that disagreed with the request.
        path: String,
        /// The `<name>@<version>` identity that was requested.
        expected: String,
        /// The `habitat` value `seatmap.json` actually declared.
        found: String,
    },

    /// `receipt.json` is missing or does not parse — the IE-B2
    /// memory-causality law's refusal: a handoff packet's provenance chain
    /// IS `receipt.json`; with no receipt there is nothing honest to cite,
    /// so this command refuses before ever invoking the governor.
    #[error(
        "REFUSED (IE-B2 memory-causality law: no receipt, no causal packet) — receipt.json missing or unparseable at '{path}': {detail}"
    )]
    ReceiptRefused {
        /// The `receipt.json` path that was missing or unparseable.
        path: String,
        /// The underlying I/O or deserialize error, rendered for
        /// diagnostics.
        detail: String,
    },

    /// A seat's [`HandoffPayload`] could not be serialized to JSON
    /// (unreachable for the closed shape this module builds, but
    /// propagated rather than unwrapped).
    #[error("failed to serialize the handoff payload for seat '{pane}': {detail}")]
    Serialize {
        /// The seat (`seatmap.json` `pane` locator) whose payload failed to
        /// serialize.
        pane: String,
        /// The underlying serializer error, rendered for diagnostics.
        detail: String,
    },

    /// The governor process (`bin/hsc put`) could not be spawned, its
    /// stdin pipe could not be written, or waiting on it failed.
    #[error("failed to invoke the HSC governor for seat '{pane}': {detail}")]
    GovernorSpawn {
        /// The seat whose governor invocation failed to run at all.
        pane: String,
        /// The underlying I/O error, rendered for diagnostics.
        detail: String,
    },

    /// The governor process ran and exited non-zero — an explicit refusal
    /// (e.g. `bin/hsc`'s own admission law), not a spawn failure.
    #[error("HSC governor refused seat '{pane}' (exit {code:?}): {detail}")]
    GovernorRefused {
        /// The seat the governor refused.
        pane: String,
        /// The governor process's exit code, when the OS reports one.
        code: Option<i32>,
        /// The governor's stderr output, trimmed, for diagnostics.
        detail: String,
    },
}

// ---------------------------------------------------------------------
// identity parsing (mirrors `habfact::m3_emit::emit`'s `InvalidIdentity` law)
// ---------------------------------------------------------------------

/// Parses `<name>@<version>` into its `(name, version)` parts, enforcing
/// the same shape law [`is_kebab`] gives every other habitat identity in
/// this crate: `name` is kebab-case, `version` is one or more ASCII
/// digits.
///
/// This is the out-root traversal guard: because kebab-case admits no `/`,
/// `.`, or `..`, and the version segment must be entirely digits, the
/// joined `<name>@<version>` path component this module builds
/// ([`artifact_dir`]) can never escape `out_root` — mirrors
/// [`habfact::m3_emit::emit`]'s `InvalidIdentity` guard on
/// `habitat.name`/`habitat.version`.
///
/// # Errors
/// Returns [`SeedHandoffError::InvalidIdentity`] if `spec` has no `@`, its
/// name half fails [`is_kebab`], or its version half is empty or contains
/// a non-digit character.
pub fn parse_identity(spec: &str) -> Result<(String, String), SeedHandoffError> {
    let invalid = || SeedHandoffError::InvalidIdentity {
        identity: spec.to_owned(),
    };
    let (name, version) = spec.split_once('@').ok_or_else(invalid)?;
    if !is_kebab(name) || version.is_empty() || !version.chars().all(|c| c.is_ascii_digit()) {
        return Err(invalid());
    }
    Ok((name.to_owned(), version.to_owned()))
}

/// Builds `<out_root>/<name>@<version>/` for an already-[`parse_identity`]-validated
/// `(name, version)` pair.
#[must_use]
pub fn artifact_dir(out_root: &Path, name: &str, version: &str) -> PathBuf {
    out_root.join(format!("{name}@{version}"))
}

// ---------------------------------------------------------------------
// reading seatmap.json + receipt.json
// ---------------------------------------------------------------------

/// Reads and parses `path` as a [`SeatMap`].
///
/// # Errors
/// Returns [`SeedHandoffError::SeatmapUnreadable`] if `path` cannot be
/// read, or [`SeedHandoffError::SeatmapMalformed`] if its content does not
/// parse as a [`SeatMap`].
fn read_seatmap(path: &Path) -> Result<SeatMap, SeedHandoffError> {
    let text = std::fs::read_to_string(path).map_err(|e| SeedHandoffError::SeatmapUnreadable {
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    serde_json::from_str(&text).map_err(|e| SeedHandoffError::SeatmapMalformed {
        path: path.display().to_string(),
        detail: e.to_string(),
    })
}

/// Reads and parses `path` as a [`Receipt`] — the IE-B2 admission check's
/// own read, factored out so its failure mode is distinct and itemized.
///
/// # Errors
/// Returns [`SeedHandoffError::ReceiptRefused`] if `path` cannot be read or
/// its content does not parse as a [`Receipt`] (both cases are the same
/// law: no receipt, no causal packet — the `detail` field distinguishes
/// "cannot read" from "cannot parse" for diagnostics).
fn read_receipt(path: &Path) -> Result<Receipt, SeedHandoffError> {
    let text = std::fs::read_to_string(path).map_err(|e| SeedHandoffError::ReceiptRefused {
        path: path.display().to_string(),
        detail: format!("cannot read: {e}"),
    })?;
    serde_json::from_str(&text).map_err(|e| SeedHandoffError::ReceiptRefused {
        path: path.display().to_string(),
        detail: format!("cannot parse: {e}"),
    })
}

// ---------------------------------------------------------------------
// the handoff packet payload (fabric §7 / handoff-packet.schema.json)
// ---------------------------------------------------------------------

/// `payload.cascade_state` — mirrors `.claude/cascade-state.json`'s own
/// three-state machine (`schemas/handoff-packet.schema.json`'s
/// `payload.cascade_state` enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CascadeState {
    /// The packet has been read by a booting pane agent but no work has
    /// started yet — the state a freshly-seeded packet starts in.
    Read,
    /// Work seeded from this packet is underway.
    InProgress,
    /// Work seeded from this packet is done.
    Completed,
}

/// The `handoff` family's `payload` object
/// (`schemas/handoff-packet.schema.json`'s `payload` sub-schema) — what
/// this module sends on `bin/hsc put`'s stdin. `bin/hsc` wraps this
/// verbatim under the written envelope's own `payload` field; the envelope
/// as a whole (this struct plus `v`, `family`, `key`, `generation`, `ts`,
/// `ttl_s`, `content_sha`, `source`, `provenance`, `class`, `relevance` —
/// all governor-computed) is what conforms to the full
/// `handoff-packet.schema.json` document once written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffPayload {
    /// Where this packet's provenance chain lives — the concrete,
    /// receipt-verified directory holding `seatmap.json`/`receipt.json`
    /// for this habitat instance. **Not** a git remote URL: `seatmap.json`
    /// carries no `cwd`/git information for this module to honestly
    /// report (see the module doc's honesty law).
    pub repo: String,
    /// A git branch, when known. Deliberately empty here: none of
    /// `seatmap.json`/`receipt.json` carries branch information, and this
    /// module never fabricates one.
    pub branch: String,
    /// A short, honestly-derived description of what this packet is (not
    /// a fabricated task narrative) — see [`build_payload`].
    pub task: String,
    /// The seat's assigned persona genome id (`seatmap.json`'s
    /// `seats[].genome`, verbatim).
    pub persona: String,
    /// This habitat's `RUNBOOK.md`, when `receipt.json` confirms it was
    /// emitted — empty when the receipt lists no `RUNBOOK.md` entry.
    pub runbooks: Vec<String>,
    /// The commands that produced this packet, honestly limited to the
    /// one command this module knows for certain ran: its own invocation.
    pub last_cmds: Vec<String>,
    /// Open questions a booting pane agent should know about. Honestly
    /// limited to a single disclaimer: this packet was seeded from static
    /// artifact files only, with no prior session history behind it.
    pub open_questions: Vec<String>,
    /// The cascade-state a freshly-seeded packet starts in.
    pub cascade_state: CascadeState,
}

/// Builds the honest [`HandoffPayload`] for one seat, deriving every field
/// strictly from the inputs this module is given: `habitat` (the seatmap's
/// own identity string), `seat` (`pane` + `genome`), `receipt`
/// (`spec_sha` + `files` + `emitted_at`), the concrete `out_dir` all three
/// artifact files live in, and `identity` (the `<name>@<version>` argument
/// this command was invoked with — used only to record the literal
/// invocation in `last_cmds`).
///
/// Field-by-field honesty rationale (module doc's "honesty law"):
///
/// * `repo` — `out_dir`, the concrete receipt-verified location, not a
///   fabricated git remote.
/// * `branch` — left empty; not derivable from `seatmap.json`/
///   `receipt.json`.
/// * `task` — a self-describing sentence naming exactly the inputs used to
///   build this packet (habitat, pane, genome, `spec_sha`, `emitted_at`) —
///   not an invented task narrative.
/// * `persona` — `seat.genome`, verbatim.
/// * `runbooks` — `out_dir`'s `RUNBOOK.md`, only when `receipt.files`
///   confirms it was actually emitted.
/// * `last_cmds` — the literal `habfact seed-handoff <identity>` invocation
///   that produced this packet (the one command this module can vouch
///   for).
/// * `open_questions` — one honest disclaimer: no prior session history is
///   available from these inputs alone.
/// * `cascade_state` — [`CascadeState::Read`]: freshly seeded, unread by
///   any pane agent yet.
#[must_use]
pub fn build_payload(
    habitat: &str,
    seat: &Seat,
    receipt: &Receipt,
    out_dir: &Path,
    identity: &str,
) -> HandoffPayload {
    let runbooks = if receipt.files.contains_key("RUNBOOK.md") {
        vec![out_dir.join("RUNBOOK.md").display().to_string()]
    } else {
        Vec::new()
    };
    HandoffPayload {
        repo: out_dir.display().to_string(),
        branch: String::new(),
        task: format!(
            "seed-handoff continuity for habitat '{habitat}' pane '{}' (persona '{}', spec_sha {}, emitted_at {})",
            seat.pane, seat.genome, receipt.spec_sha, receipt.emitted_at
        ),
        persona: seat.genome.clone(),
        runbooks,
        last_cmds: vec![format!("habfact seed-handoff {identity}")],
        open_questions: vec![
            "freshly seeded from seatmap.json + receipt.json only — no prior session/task \
             history is available for this seat"
                .to_owned(),
        ],
        cascade_state: CascadeState::Read,
    }
}

// ---------------------------------------------------------------------
// the governor invocation — argv, env resolution, spawn
// ---------------------------------------------------------------------

/// Builds the exact `hsc put` `argv` (excluding the program name itself)
/// for one seat: `put handoff pane:<pane> --class causal --provenance
/// <provenance>`. Never touches a shell — every element is a discrete
/// `argv` entry, so a hostile `pane`/`provenance` value can never be
/// reinterpreted as shell syntax.
#[must_use]
pub fn hsc_put_argv(pane: &str, provenance: &str) -> Vec<String> {
    vec![
        "put".to_owned(),
        "handoff".to_owned(),
        format!("pane:{pane}"),
        "--class".to_owned(),
        "causal".to_owned(),
        "--provenance".to_owned(),
        provenance.to_owned(),
    ]
}

/// Resolves `var` to a [`PathBuf`] when set, else `default` — the pure
/// resolution logic behind [`resolve_hsc_bin`]/[`resolve_hsc_ws`], factored
/// out so it is directly testable with synthetic `Some`/`None` inputs
/// rather than by mutating real process environment (see the module doc's
/// "Testing without touching real HSC state" section).
#[must_use]
pub fn resolve_env_or(var: Option<std::ffi::OsString>, default: &str) -> PathBuf {
    var.map_or_else(|| PathBuf::from(default), PathBuf::from)
}

/// Resolves the HSC workspace root: `HSC_WS` when set, else
/// [`DEFAULT_HSC_WS`] — mirrors `bin/hsc`'s own `WS` resolution.
#[must_use]
pub fn resolve_hsc_ws() -> PathBuf {
    resolve_env_or(std::env::var_os("HSC_WS"), DEFAULT_HSC_WS)
}

/// Resolves the `hsc` governor binary: `HSC_BIN` when set, else
/// `<workspace root>/bin/hsc` (workspace root from [`resolve_hsc_ws`]).
#[must_use]
pub fn resolve_hsc_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("HSC_BIN") {
        return PathBuf::from(bin);
    }
    resolve_hsc_ws().join("bin/hsc")
}

/// Summarizes `stdout` (a governor `put` invocation's captured stdout) for
/// human-readable per-seat reporting: `bin/hsc put` prints the written
/// envelope JSON on success, so when it parses and carries `generation`/
/// `content_sha`, those are surfaced directly; otherwise a generic
/// confirmation is returned (the governor's own exit code, not this
/// parse, is what determines success — a display-only parse failure here
/// is never treated as a put failure).
fn summarize_envelope(stdout: &[u8]) -> String {
    // `bin/hsc put` runs `db_init` on every invocation, whose
    // `PRAGMA journal_mode=WAL;` the `sqlite3` CLI echoes as a one-row
    // result ("wal") on stdout BEFORE the envelope — so the envelope is
    // reliably the last non-empty line, never necessarily the whole
    // captured stdout blob.
    let text = String::from_utf8_lossy(stdout);
    let Some(last_line) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return "put ok (governor produced no stdout for display)".to_owned();
    };
    let Ok(value) = serde_json::from_str::<Value>(last_line) else {
        return "put ok (governor stdout was not a JSON envelope for display)".to_owned();
    };
    let generation = value.get("generation").and_then(Value::as_i64);
    let content_sha = value.get("content_sha").and_then(Value::as_str);
    match (generation, content_sha) {
        (Some(generation), Some(content_sha)) => {
            format!("generation={generation} content_sha={content_sha}")
        }
        _ => "put ok (envelope missing generation/content_sha for display)".to_owned(),
    }
}

/// Invokes `<hsc_bin> put handoff pane:<pane> --class causal --provenance
/// <provenance>` as a direct child process (never a shell), writes
/// `payload_json` to its stdin, closes stdin (so the governor sees EOF),
/// then waits for it to exit.
///
/// # Errors
/// Returns [`SeedHandoffError::GovernorSpawn`] if the process cannot be
/// spawned, its stdin pipe is unavailable or cannot be written, or waiting
/// on it fails. Returns [`SeedHandoffError::GovernorRefused`] if the
/// process runs but exits non-zero (e.g. `bin/hsc`'s own admission law
/// refused the write).
fn invoke_hsc_put(
    hsc_bin: &Path,
    pane: &str,
    provenance: &str,
    payload_json: &[u8],
) -> Result<String, SeedHandoffError> {
    let spawn_err = |detail: String| SeedHandoffError::GovernorSpawn {
        pane: pane.to_owned(),
        detail,
    };

    let mut child = Command::new(hsc_bin)
        .args(hsc_put_argv(pane, provenance))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_err(format!("spawn '{}' failed: {e}", hsc_bin.display())))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| spawn_err("governor stdin pipe unavailable".to_owned()))?;
    stdin
        .write_all(payload_json)
        .map_err(|e| spawn_err(format!("failed writing packet to governor stdin: {e}")))?;
    drop(stdin); // close the write side so the governor sees EOF before wait

    let output = child
        .wait_with_output()
        .map_err(|e| spawn_err(format!("waiting on governor process failed: {e}")))?;

    if !output.status.success() {
        return Err(SeedHandoffError::GovernorRefused {
            pane: pane.to_owned(),
            code: output.status.code(),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(summarize_envelope(&output.stdout))
}

// ---------------------------------------------------------------------
// per-seat + overall outcome reporting
// ---------------------------------------------------------------------

/// One seat's `handoff` packet-seeding outcome — itemized so a partial
/// failure across a multi-seat habitat is never silently swallowed.
#[derive(Debug)]
pub struct SeatOutcome {
    /// The seat's `seatmap.json` `pane` locator (e.g. `"Research/driver"`).
    pub pane: String,
    /// The `hsc` family key this seat was written under (`"pane:<pane>"`).
    pub key: String,
    /// `Ok` with a short human-readable confirmation, or the typed refusal
    /// this seat hit.
    pub result: Result<String, SeedHandoffError>,
}

/// The complete, itemized outcome of one `seed_handoff` call — one
/// [`SeatOutcome`] per seat `seatmap.json` declared, in seatmap order.
#[derive(Debug)]
pub struct SeedHandoffOutcome {
    /// The `<name>@<version>` habitat identity this outcome covers.
    pub habitat: String,
    /// The artifact directory (`<out_root>/<name>@<version>/`) this
    /// outcome was built from.
    pub out_dir: PathBuf,
    /// Every seat's outcome, in `seatmap.json` order — complete even when
    /// some entries are `Err` (fail-closed, complete worklist: a failing
    /// seat never stops the remaining seats from being attempted).
    pub seats: Vec<SeatOutcome>,
}

impl SeedHandoffOutcome {
    /// Whether every seat's outcome was `Ok` — vacuously `true` when
    /// `seats` is empty (an un-personified habitat is not itself a
    /// failure).
    #[must_use]
    pub fn all_ok(&self) -> bool {
        self.seats.iter().all(|seat| seat.result.is_ok())
    }
}

// ---------------------------------------------------------------------
// the orchestrating entry point
// ---------------------------------------------------------------------

/// Seeds one `handoff` packet per seat in `<out_root>/<identity>/seatmap.json`,
/// through the HSC governor (`<hsc_bin> put`) ONLY.
///
/// Sequence: [`parse_identity`] (fail-closed, before any filesystem access)
/// -> read + parse `seatmap.json` -> cross-check `seatmap.json`'s own
/// `habitat` field against `identity` -> read + parse `receipt.json` (the
/// IE-B2 admission check — no receipt, no causal packet) -> for every seat,
/// build its [`HandoffPayload`] and [`invoke_hsc_put`] it, collecting every
/// seat's outcome regardless of earlier seats' failures.
///
/// # Errors
/// Returns [`SeedHandoffError::InvalidIdentity`], [`SeedHandoffError::SeatmapUnreadable`],
/// [`SeedHandoffError::SeatmapMalformed`], [`SeedHandoffError::SeatmapIdentityMismatch`],
/// or [`SeedHandoffError::ReceiptRefused`] for the fail-closed guards that
/// stop the whole command before any seat is attempted. Per-seat governor
/// failures ([`SeedHandoffError::Serialize`], [`SeedHandoffError::GovernorSpawn`],
/// [`SeedHandoffError::GovernorRefused`]) are never returned as this
/// function's own `Err` — they are itemized in the returned
/// [`SeedHandoffOutcome`]'s `seats` field instead (check
/// [`SeedHandoffOutcome::all_ok`]).
pub fn seed_handoff(
    identity: &str,
    out_root: &Path,
    hsc_bin: &Path,
) -> Result<SeedHandoffOutcome, SeedHandoffError> {
    let (name, version) = parse_identity(identity)?;
    let out_dir = artifact_dir(out_root, &name, &version);

    let seatmap = read_seatmap(&out_dir.join("seatmap.json"))?;
    if seatmap.habitat != identity {
        return Err(SeedHandoffError::SeatmapIdentityMismatch {
            path: out_dir.join("seatmap.json").display().to_string(),
            expected: identity.to_owned(),
            found: seatmap.habitat.clone(),
        });
    }

    let receipt = read_receipt(&out_dir.join("receipt.json"))?;
    let provenance = format!("file:{}", out_dir.join("receipt.json").display());

    let mut seats = Vec::with_capacity(seatmap.seats.len());
    for seat in &seatmap.seats {
        let key = format!("pane:{}", seat.pane);
        let payload = build_payload(&seatmap.habitat, seat, &receipt, &out_dir, identity);
        let result = serde_json::to_vec(&payload)
            .map_err(|e| SeedHandoffError::Serialize {
                pane: seat.pane.clone(),
                detail: e.to_string(),
            })
            .and_then(|bytes| invoke_hsc_put(hsc_bin, &seat.pane, &provenance, &bytes));
        seats.push(SeatOutcome {
            pane: seat.pane.clone(),
            key,
            result,
        });
    }

    Ok(SeedHandoffOutcome {
        habitat: seatmap.habitat,
        out_dir,
        seats,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        artifact_dir, build_payload, hsc_put_argv, parse_identity, resolve_env_or,
        resolve_hsc_bin, resolve_hsc_ws, seed_handoff, summarize_envelope, CascadeState,
        HandoffPayload, SeedHandoffError,
    };
    use habfact::m1_spec::Seat;
    use habfact::m3_emit::Receipt;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    // ---- a minimal std-only tempdir helper (mirrors m3_emit's) ----

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "habfact-m5-test-{label}-{}-{:?}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).expect("create tempdir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Serializes fixture-script write→exec across parallel test threads.
    ///
    /// On Linux, `fork()` snapshots every open file descriptor in the
    /// process; a sibling test thread's still-open write-FD on its fixture
    /// script makes this thread's exec of its own freshly-written script
    /// fail intermittently with `ETXTBSY` (proven flaky ~3/10 full-suite
    /// runs, 0/20 isolated). Each test that writes-then-execs a governor
    /// fixture holds this lock for its whole body so no write overlaps any
    /// exec. Poisoning is ignored: a failed test must not cascade into
    /// false failures in the remaining serialized tests.
    fn spawn_serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_fixture_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write fixture script");
        let mut perms = std::fs::metadata(&path).expect("stat fixture").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod fixture");
        path
    }

    fn sample_seat() -> Seat {
        Seat {
            pane: "Research/driver".to_owned(),
            genome: "archon-7".to_owned(),
        }
    }

    fn sample_receipt(with_runbook: bool) -> Receipt {
        let mut files = BTreeMap::new();
        files.insert("layout.kdl".to_owned(), "a".repeat(64));
        files.insert("seatmap.json".to_owned(), "b".repeat(64));
        if with_runbook {
            files.insert("RUNBOOK.md".to_owned(), "c".repeat(64));
        }
        Receipt {
            spec_sha: "d".repeat(64),
            files,
            emitted_at: 1_783_024_993,
        }
    }

    fn sample_payload() -> HandoffPayload {
        build_payload(
            "ai-research@3",
            &sample_seat(),
            &sample_receipt(true),
            Path::new("/home/louranicas/claude-code-workspace/habfact-out/ai-research@3"),
            "ai-research@3",
        )
    }

    fn write_seatmap(dir: &Path, habitat: &str, seats: &[(&str, &str)]) {
        let seats_json: Vec<String> = seats
            .iter()
            .map(|(pane, genome)| format!(r#"{{"pane":"{pane}","genome":"{genome}"}}"#))
            .collect();
        let json = format!(
            r#"{{"habitat":"{habitat}","seats":[{}],"panes":[{{"tab":"Research","index":0,"role":"driver","kdl_name":"driver-1"}}]}}"#,
            seats_json.join(",")
        );
        std::fs::write(dir.join("seatmap.json"), json).expect("write seatmap");
    }

    fn write_receipt(dir: &Path) {
        let json = r#"{"spec_sha":"deadbeef","files":{"RUNBOOK.md":"cafe"},"emitted_at":42}"#;
        std::fs::write(dir.join("receipt.json"), json).expect("write receipt");
    }

    /// A minimal, hand-rolled conformance check against
    /// `handoff-packet.schema.json`'s `payload` sub-schema: exact required
    /// key set (`additionalProperties: false`), non-empty `repo`/`task`/
    /// `persona`, `branch` present as a string, `runbooks`/`last_cmds`/
    /// `open_questions` present as arrays, and `cascade_state` one of the
    /// schema's three enum values.
    fn payload_conforms_to_schema(value: &Value) -> bool {
        let Some(obj) = value.as_object() else {
            return false;
        };
        let required = [
            "repo",
            "branch",
            "task",
            "persona",
            "runbooks",
            "last_cmds",
            "open_questions",
            "cascade_state",
        ];
        if obj.len() != required.len() {
            return false;
        }
        if !required.iter().all(|key| obj.contains_key(*key)) {
            return false;
        }
        let non_empty_str = |key: &str| {
            obj.get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        };
        let is_array = |key: &str| obj.get(key).and_then(Value::as_array).is_some();
        non_empty_str("repo")
            && non_empty_str("task")
            && non_empty_str("persona")
            && obj.get("branch").and_then(Value::as_str).is_some()
            && is_array("runbooks")
            && is_array("last_cmds")
            && is_array("open_questions")
            && matches!(
                obj.get("cascade_state").and_then(Value::as_str),
                Some("read" | "in-progress" | "completed")
            )
    }

    // ==================================================================
    // parse_identity
    // ==================================================================

    #[test]
    fn parse_identity_accepts_the_ground_truth_habitat() {
        assert_eq!(
            parse_identity("ai-research@3").expect("parse"),
            ("ai-research".to_owned(), "3".to_owned())
        );
    }

    #[test]
    fn parse_identity_accepts_single_char_name() {
        assert_eq!(
            parse_identity("x@1").expect("parse"),
            ("x".to_owned(), "1".to_owned())
        );
    }

    #[test]
    fn parse_identity_accepts_multi_digit_version() {
        assert_eq!(
            parse_identity("gate-arena@123").expect("parse"),
            ("gate-arena".to_owned(), "123".to_owned())
        );
    }

    #[test]
    fn parse_identity_accepts_leading_zero_version() {
        assert_eq!(
            parse_identity("x@01").expect("parse"),
            ("x".to_owned(), "01".to_owned())
        );
    }

    #[test]
    fn parse_identity_rejects_missing_at_sign() {
        assert!(matches!(
            parse_identity("ai-research-3"),
            Err(SeedHandoffError::InvalidIdentity { .. })
        ));
    }

    #[test]
    fn parse_identity_rejects_empty_name() {
        assert!(parse_identity("@1").is_err());
    }

    #[test]
    fn parse_identity_rejects_uppercase_name() {
        assert!(parse_identity("AI-Research@3").is_err());
    }

    #[test]
    fn parse_identity_rejects_underscore_name() {
        assert!(parse_identity("ai_research@3").is_err());
    }

    #[test]
    fn parse_identity_rejects_digit_led_name() {
        assert!(parse_identity("1ai@3").is_err());
    }

    #[test]
    fn parse_identity_rejects_empty_version() {
        assert!(parse_identity("ai-research@").is_err());
    }

    #[test]
    fn parse_identity_rejects_non_digit_version() {
        assert!(parse_identity("ai-research@abc").is_err());
    }

    #[test]
    fn parse_identity_rejects_negative_version() {
        assert!(parse_identity("ai-research@-1").is_err());
    }

    #[test]
    fn parse_identity_rejects_path_traversal_in_version() {
        assert!(parse_identity("ai-research@1/../../etc").is_err());
    }

    #[test]
    fn parse_identity_rejects_slash_in_name() {
        assert!(parse_identity("a/b@1").is_err());
    }

    #[test]
    fn parse_identity_rejects_dotdot_name() {
        assert!(parse_identity("..@1").is_err());
    }

    #[test]
    fn parse_identity_takes_first_at_sign_and_then_fails_on_double_at() {
        // "a@b@1" splits on the FIRST '@' -> name="a", version="b@1", which
        // fails the all-digit version law.
        assert!(parse_identity("a@b@1").is_err());
    }

    #[test]
    fn parse_identity_error_message_echoes_input_verbatim() {
        let err = parse_identity("BAD@1").expect_err("must refuse");
        assert!(err.to_string().contains("BAD@1"));
    }

    // ==================================================================
    // artifact_dir
    // ==================================================================

    #[test]
    fn artifact_dir_joins_name_and_version() {
        let dir = artifact_dir(Path::new("habfact-out"), "ai-research", "3");
        assert_eq!(dir, Path::new("habfact-out/ai-research@3"));
    }

    #[test]
    fn artifact_dir_preserves_absolute_out_root() {
        let dir = artifact_dir(
            Path::new("/home/louranicas/claude-code-workspace/habfact-out"),
            "ai-research",
            "3",
        );
        assert_eq!(
            dir,
            Path::new("/home/louranicas/claude-code-workspace/habfact-out/ai-research@3")
        );
    }

    #[test]
    fn artifact_dir_never_escapes_a_kebab_validated_identity() {
        // Guaranteed by construction: a name/version pair that reaches
        // `artifact_dir` has already passed `parse_identity`'s kebab/digit
        // law, so neither half can contain `/`, `.`, or `..`.
        let (name, version) = parse_identity("ai-research@3").expect("parse");
        let dir = artifact_dir(Path::new("out"), &name, &version);
        assert!(!dir.display().to_string().contains(".."));
    }

    // ==================================================================
    // build_payload — schema conformance + field-by-field content
    // ==================================================================

    #[test]
    fn build_payload_matches_schema_shape() {
        let value = serde_json::to_value(sample_payload()).expect("serialize");
        assert!(payload_conforms_to_schema(&value));
    }

    #[test]
    fn build_payload_repo_is_the_out_dir() {
        let payload = sample_payload();
        assert_eq!(
            payload.repo,
            "/home/louranicas/claude-code-workspace/habfact-out/ai-research@3"
        );
    }

    #[test]
    fn build_payload_branch_is_honestly_empty() {
        assert_eq!(sample_payload().branch, "");
    }

    #[test]
    fn build_payload_persona_is_the_seat_genome() {
        assert_eq!(sample_payload().persona, "archon-7");
    }

    #[test]
    fn build_payload_task_names_habitat_pane_genome_sha_and_emitted_at() {
        let task = sample_payload().task;
        assert!(task.contains("ai-research@3"));
        assert!(task.contains("Research/driver"));
        assert!(task.contains("archon-7"));
        assert!(task.contains(&"d".repeat(64)));
        assert!(task.contains("1783024993"));
    }

    #[test]
    fn build_payload_runbooks_includes_runbook_when_receipt_confirms_it() {
        let payload = build_payload(
            "ai-research@3",
            &sample_seat(),
            &sample_receipt(true),
            Path::new("out/ai-research@3"),
            "ai-research@3",
        );
        assert_eq!(payload.runbooks, vec!["out/ai-research@3/RUNBOOK.md"]);
    }

    #[test]
    fn build_payload_runbooks_is_empty_when_receipt_omits_it() {
        let payload = build_payload(
            "ai-research@3",
            &sample_seat(),
            &sample_receipt(false),
            Path::new("out/ai-research@3"),
            "ai-research@3",
        );
        assert!(payload.runbooks.is_empty());
    }

    #[test]
    fn build_payload_last_cmds_records_its_own_invocation() {
        let payload = sample_payload();
        assert_eq!(payload.last_cmds, vec!["habfact seed-handoff ai-research@3"]);
    }

    #[test]
    fn build_payload_open_questions_carries_one_honest_disclaimer() {
        let payload = sample_payload();
        assert_eq!(payload.open_questions.len(), 1);
        assert!(payload.open_questions[0].contains("no prior session"));
    }

    #[test]
    fn build_payload_cascade_state_starts_at_read() {
        assert_eq!(sample_payload().cascade_state, CascadeState::Read);
    }

    #[test]
    fn build_payload_two_seats_produce_distinct_tasks_and_personas() {
        let seat_a = Seat {
            pane: "Research/driver".to_owned(),
            genome: "archon-7".to_owned(),
        };
        let seat_b = Seat {
            pane: "Sources/tool".to_owned(),
            genome: "scribe-2".to_owned(),
        };
        let receipt = sample_receipt(true);
        let out_dir = Path::new("out/ai-research@3");
        let payload_a = build_payload("ai-research@3", &seat_a, &receipt, out_dir, "ai-research@3");
        let payload_b = build_payload("ai-research@3", &seat_b, &receipt, out_dir, "ai-research@3");
        assert_ne!(payload_a.task, payload_b.task);
        assert_ne!(payload_a.persona, payload_b.persona);
    }

    #[test]
    fn build_payload_survives_unicode_and_quote_bearing_seat_fields() {
        let seat = Seat {
            pane: "Wëird \"Pane\"/driver".to_owned(),
            genome: "gé-nome`; DROP TABLE".to_owned(),
        };
        let payload = build_payload(
            "ai-research@3",
            &seat,
            &sample_receipt(true),
            Path::new("out/ai-research@3"),
            "ai-research@3",
        );
        let bytes = serde_json::to_vec(&payload).expect("serialize");
        let round_tripped: HandoffPayload = serde_json::from_slice(&bytes).expect("deserialize");
        assert_eq!(round_tripped, payload);
        assert_eq!(round_tripped.persona, "gé-nome`; DROP TABLE");
    }

    #[test]
    fn build_payload_serialized_json_has_no_extra_keys() {
        let value = serde_json::to_value(sample_payload()).expect("serialize");
        let obj = value.as_object().expect("object");
        assert_eq!(obj.len(), 8);
    }

    // ==================================================================
    // payload_conforms_to_schema — the checker itself, negative-tested
    // ==================================================================

    #[test]
    fn schema_checker_rejects_extra_key() {
        let mut value = serde_json::to_value(sample_payload()).expect("serialize");
        value
            .as_object_mut()
            .expect("obj")
            .insert("extra".to_owned(), serde_json::json!("nope"));
        assert!(!payload_conforms_to_schema(&value));
    }

    #[test]
    fn schema_checker_rejects_missing_task() {
        let mut value = serde_json::to_value(sample_payload()).expect("serialize");
        value.as_object_mut().expect("obj").remove("task");
        assert!(!payload_conforms_to_schema(&value));
    }

    #[test]
    fn schema_checker_rejects_empty_task() {
        let mut value = serde_json::to_value(sample_payload()).expect("serialize");
        value["task"] = serde_json::json!("");
        assert!(!payload_conforms_to_schema(&value));
    }

    #[test]
    fn schema_checker_rejects_bad_cascade_state() {
        let mut value = serde_json::to_value(sample_payload()).expect("serialize");
        value["cascade_state"] = serde_json::json!("unknown-state");
        assert!(!payload_conforms_to_schema(&value));
    }

    #[test]
    fn schema_checker_rejects_non_object() {
        assert!(!payload_conforms_to_schema(&serde_json::json!([1, 2, 3])));
    }

    // ==================================================================
    // HandoffPayload — deny_unknown_fields + CascadeState serde
    // ==================================================================

    #[test]
    fn handoff_payload_deserialize_rejects_unknown_field() {
        let mut value = serde_json::to_value(sample_payload()).expect("serialize");
        value
            .as_object_mut()
            .expect("obj")
            .insert("bogus".to_owned(), serde_json::json!(1));
        let result: Result<HandoffPayload, _> = serde_json::from_value(value);
        assert!(result.is_err());
    }

    #[test]
    fn handoff_payload_deserialize_rejects_missing_field() {
        let mut value = serde_json::to_value(sample_payload()).expect("serialize");
        value.as_object_mut().expect("obj").remove("branch");
        let result: Result<HandoffPayload, _> = serde_json::from_value(value);
        assert!(result.is_err());
    }

    #[test]
    fn cascade_state_read_serializes_to_read() {
        assert_eq!(
            serde_json::to_value(CascadeState::Read).expect("serialize"),
            serde_json::json!("read")
        );
    }

    #[test]
    fn cascade_state_in_progress_serializes_kebab_case() {
        assert_eq!(
            serde_json::to_value(CascadeState::InProgress).expect("serialize"),
            serde_json::json!("in-progress")
        );
    }

    #[test]
    fn cascade_state_completed_serializes_to_completed() {
        assert_eq!(
            serde_json::to_value(CascadeState::Completed).expect("serialize"),
            serde_json::json!("completed")
        );
    }

    #[test]
    fn cascade_state_round_trips_every_variant() {
        for variant in [
            CascadeState::Read,
            CascadeState::InProgress,
            CascadeState::Completed,
        ] {
            let json = serde_json::to_value(variant).expect("serialize");
            let back: CascadeState = serde_json::from_value(json).expect("deserialize");
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn cascade_state_rejects_unknown_variant() {
        let result: Result<CascadeState, _> = serde_json::from_value(serde_json::json!("nope"));
        assert!(result.is_err());
    }

    // ==================================================================
    // hsc_put_argv — argv exactness, no shell
    // ==================================================================

    #[test]
    fn hsc_put_argv_has_seven_elements() {
        assert_eq!(hsc_put_argv("Research/driver", "file:x").len(), 7);
    }

    #[test]
    fn hsc_put_argv_exact_shape() {
        let argv = hsc_put_argv("Research/driver", "file:out/ai-research@3/receipt.json");
        assert_eq!(
            argv,
            vec![
                "put".to_owned(),
                "handoff".to_owned(),
                "pane:Research/driver".to_owned(),
                "--class".to_owned(),
                "causal".to_owned(),
                "--provenance".to_owned(),
                "file:out/ai-research@3/receipt.json".to_owned(),
            ]
        );
    }

    #[test]
    fn hsc_put_argv_preserves_spaces_in_pane_as_one_element() {
        let argv = hsc_put_argv("Weird Pane/driver", "file:x");
        assert_eq!(argv[2], "pane:Weird Pane/driver");
        assert_eq!(argv.len(), 7, "no argv splitting on the embedded space");
    }

    #[test]
    fn hsc_put_argv_preserves_shell_metacharacters_verbatim() {
        let hostile = "x/driver; rm -rf / #`$(reboot)`";
        let argv = hsc_put_argv(hostile, "file:x");
        assert_eq!(argv[2], format!("pane:{hostile}"));
    }

    #[test]
    fn hsc_put_argv_embeds_provenance_verbatim() {
        let provenance = "file:/home/louranicas/claude-code-workspace/habfact-out/ai-research@3/receipt.json";
        let argv = hsc_put_argv("Research/driver", provenance);
        assert_eq!(argv[6], provenance);
    }

    #[test]
    fn hsc_put_argv_class_flag_is_always_causal() {
        let argv = hsc_put_argv("p", "file:x");
        assert_eq!(argv[3], "--class");
        assert_eq!(argv[4], "causal");
    }

    #[test]
    fn hsc_put_argv_provenance_flag_precedes_its_value() {
        let argv = hsc_put_argv("p", "file:x");
        assert_eq!(argv[5], "--provenance");
    }

    // ==================================================================
    // resolve_env_or / resolve_hsc_ws / resolve_hsc_bin
    // ==================================================================

    #[test]
    fn resolve_env_or_uses_the_value_when_present() {
        let resolved = resolve_env_or(Some("/custom/hsc".into()), "/default/hsc");
        assert_eq!(resolved, PathBuf::from("/custom/hsc"));
    }

    #[test]
    fn resolve_env_or_uses_default_when_absent() {
        let resolved = resolve_env_or(None, "/default/hsc");
        assert_eq!(resolved, PathBuf::from("/default/hsc"));
    }

    #[test]
    fn resolve_env_or_treats_empty_value_as_present_not_absent() {
        // An explicitly-set-but-empty env var is still `Some("")`; the
        // caller asked for an empty path, not the default.
        let resolved = resolve_env_or(Some(String::new().into()), "/default/hsc");
        assert_eq!(resolved, PathBuf::new());
    }

    #[test]
    fn resolve_hsc_ws_returns_a_path() {
        // Without mutating real env (forbidden by this crate's
        // `forbid(unsafe_code)`), this only asserts the function returns a
        // usable path; the default-vs-HSC_WS-set branch logic itself is
        // covered exhaustively by `resolve_env_or`'s tests above.
        let ws = resolve_hsc_ws();
        assert!(!ws.as_os_str().is_empty());
    }

    #[test]
    fn resolve_hsc_ws_matches_the_documented_default_when_unset() {
        if std::env::var_os("HSC_WS").is_none() {
            assert_eq!(
                resolve_hsc_ws(),
                PathBuf::from("/home/louranicas/claude-code-workspace")
            );
        }
    }

    #[test]
    fn resolve_hsc_bin_joins_workspace_and_bin_hsc_when_unset() {
        if std::env::var_os("HSC_BIN").is_none() && std::env::var_os("HSC_WS").is_none() {
            assert_eq!(
                resolve_hsc_bin(),
                PathBuf::from("/home/louranicas/claude-code-workspace/bin/hsc")
            );
        }
    }

    // ==================================================================
    // summarize_envelope
    // ==================================================================

    #[test]
    fn summarize_envelope_reports_generation_and_sha() {
        let stdout = br#"{"v":1,"generation":3,"content_sha":"abc123"}"#;
        assert_eq!(
            summarize_envelope(stdout),
            "generation=3 content_sha=abc123"
        );
    }

    #[test]
    fn summarize_envelope_falls_back_on_missing_generation() {
        let stdout = br#"{"content_sha":"abc123"}"#;
        assert!(summarize_envelope(stdout).contains("missing generation"));
    }

    #[test]
    fn summarize_envelope_falls_back_on_missing_content_sha() {
        let stdout = br#"{"generation":3}"#;
        assert!(summarize_envelope(stdout).contains("missing generation"));
    }

    #[test]
    fn summarize_envelope_falls_back_on_non_json_stdout() {
        let stdout = b"not json at all";
        assert!(summarize_envelope(stdout).contains("not a JSON envelope"));
    }

    #[test]
    fn summarize_envelope_falls_back_on_empty_stdout() {
        assert!(summarize_envelope(b"").contains("no stdout"));
    }

    #[test]
    fn summarize_envelope_falls_back_on_whitespace_only_stdout() {
        assert!(summarize_envelope(b"\n\n  \n").contains("no stdout"));
    }

    #[test]
    fn summarize_envelope_extracts_the_envelope_past_a_sqlite_pragma_preamble() {
        // The real `bin/hsc put` behavior: `db_init`'s
        // `PRAGMA journal_mode=WAL;` makes `sqlite3` echo "wal" on stdout
        // on every invocation, before the envelope line.
        let stdout = b"wal\n{\"v\":1,\"generation\":2,\"content_sha\":\"cafebabe\"}\n";
        assert_eq!(
            summarize_envelope(stdout),
            "generation=2 content_sha=cafebabe"
        );
    }

    #[test]
    fn summarize_envelope_uses_the_last_line_when_multiple_preamble_lines_precede_it() {
        let stdout = b"wal\nsome other diagnostic line\n{\"generation\":9,\"content_sha\":\"z\"}\n";
        assert_eq!(summarize_envelope(stdout), "generation=9 content_sha=z");
    }

    // ==================================================================
    // seed_handoff — full integration against fixture governor scripts
    // ==================================================================

    const SUCCESS_SCRIPT: &str = "#!/usr/bin/env bash\ncat > /dev/null\necho '{\"v\":1,\"generation\":1,\"content_sha\":\"deadbeef\"}'\nexit 0\n";
    const FAILURE_SCRIPT: &str =
        "#!/usr/bin/env bash\ncat > /dev/null\necho 'REFUSE: fixture failure' >&2\nexit 4\n";

    #[test]
    fn seed_handoff_happy_path_single_seat() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("happy-single");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("must succeed");
        assert_eq!(outcome.habitat, "ai-research@3");
        assert_eq!(outcome.seats.len(), 1);
        assert!(outcome.all_ok());
        assert_eq!(outcome.seats[0].pane, "Research/driver");
        assert_eq!(outcome.seats[0].key, "pane:Research/driver");
        assert!(outcome.seats[0]
            .result
            .as_ref()
            .expect("ok")
            .contains("generation=1"));
    }

    #[test]
    fn seed_handoff_happy_path_survives_the_real_hsc_sqlite_pragma_preamble() {
        let _serial = spawn_serial();
        // Mirrors the real `bin/hsc put`: its `db_init` always echoes "wal"
        // (the `PRAGMA journal_mode=WAL;` result) on stdout before the
        // envelope. This proves `seed_handoff`'s per-seat summary still
        // extracts generation/content_sha correctly against that exact
        // real-world shape (discovered via the live-proof run against
        // `bin/hsc` itself, not fabricated).
        let tmp = TempDir::new("wal-preamble");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);
        let script = "#!/usr/bin/env bash\ncat > /dev/null\necho wal\necho '{\"v\":1,\"generation\":1,\"content_sha\":\"deadbeef\"}'\nexit 0\n";
        let hsc = write_fixture_script(tmp.path(), "hsc-wal.sh", script);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("must succeed");
        assert!(outcome.all_ok());
        assert_eq!(
            outcome.seats[0].result.as_ref().expect("ok"),
            "generation=1 content_sha=deadbeef"
        );
    }

    #[test]
    fn seed_handoff_happy_path_multi_seat() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("happy-multi");
        let habitat_dir = tmp.path().join("gate-arena@1");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(
            &habitat_dir,
            "gate-arena@1",
            &[("Gate/driver", "fleet-qa-tester"), ("Fleet-A/driver", "archon-7")],
        );
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let outcome = seed_handoff("gate-arena@1", tmp.path(), &hsc).expect("must succeed");
        assert_eq!(outcome.seats.len(), 2);
        assert!(outcome.all_ok());
        assert_eq!(outcome.seats[0].key, "pane:Gate/driver");
        assert_eq!(outcome.seats[1].key, "pane:Fleet-A/driver");
    }

    #[test]
    fn seed_handoff_refuses_on_invalid_identity_before_touching_filesystem() {
        // A nonexistent out_root proves the filesystem was never touched:
        // if identity validation ran second, this would surface as a
        // seatmap-read error instead of InvalidIdentity.
        let result = seed_handoff(
            "BAD_NAME@1",
            Path::new("/does/not/exist/at/all"),
            Path::new("/does/not/exist/hsc"),
        );
        assert!(matches!(result, Err(SeedHandoffError::InvalidIdentity { .. })));
    }

    #[test]
    fn seed_handoff_refuses_on_missing_seatmap() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("missing-seatmap");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let result = seed_handoff("ai-research@3", tmp.path(), &hsc);
        assert!(matches!(
            result,
            Err(SeedHandoffError::SeatmapUnreadable { .. })
        ));
    }

    #[test]
    fn seed_handoff_refuses_on_malformed_seatmap() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("malformed-seatmap");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        std::fs::write(habitat_dir.join("seatmap.json"), "{not valid json").expect("write");
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let result = seed_handoff("ai-research@3", tmp.path(), &hsc);
        assert!(matches!(
            result,
            Err(SeedHandoffError::SeatmapMalformed { .. })
        ));
    }

    #[test]
    fn seed_handoff_refuses_on_seatmap_identity_mismatch() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("identity-mismatch");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        // seatmap.json claims to be a DIFFERENT habitat than the directory
        // name / requested identity — a stale-copy scenario.
        write_seatmap(&habitat_dir, "gate-arena@9", &[("Gate/driver", "x")]);
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let result = seed_handoff("ai-research@3", tmp.path(), &hsc);
        assert!(matches!(
            result,
            Err(SeedHandoffError::SeatmapIdentityMismatch { .. })
        ));
    }

    #[test]
    fn seed_handoff_refuses_on_missing_receipt_ie_b2() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("missing-receipt");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        // NO receipt.json written.

        // A governor script that would leave a marker file if it were ever
        // invoked — proves the IE-B2 refusal happens BEFORE any governor
        // call.
        let marker = tmp.path().join("governor-was-called");
        let script = format!(
            "#!/usr/bin/env bash\ncat > /dev/null\ntouch '{}'\necho '{{}}'\nexit 0\n",
            marker.display()
        );
        let hsc = write_fixture_script(tmp.path(), "hsc-marker.sh", &script);

        let result = seed_handoff("ai-research@3", tmp.path(), &hsc);
        assert!(matches!(
            result,
            Err(SeedHandoffError::ReceiptRefused { .. })
        ));
        assert!(!marker.exists(), "governor must never be invoked without a receipt");
    }

    #[test]
    fn seed_handoff_refuses_on_malformed_receipt() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("malformed-receipt");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        std::fs::write(habitat_dir.join("receipt.json"), "not json").expect("write");
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let result = seed_handoff("ai-research@3", tmp.path(), &hsc);
        match result {
            Err(SeedHandoffError::ReceiptRefused { detail, .. }) => {
                assert!(detail.contains("cannot parse"));
            }
            other => panic!("expected ReceiptRefused, got {other:?}"),
        }
    }

    #[test]
    fn seed_handoff_empty_seats_is_ok_and_never_calls_the_governor() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("empty-seats");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[]);
        write_receipt(&habitat_dir);

        let marker = tmp.path().join("governor-was-called");
        let script = format!(
            "#!/usr/bin/env bash\ncat > /dev/null\ntouch '{}'\necho '{{}}'\nexit 0\n",
            marker.display()
        );
        let hsc = write_fixture_script(tmp.path(), "hsc-marker.sh", &script);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("must succeed");
        assert!(outcome.seats.is_empty());
        assert!(outcome.all_ok(), "vacuously true with zero seats");
        assert!(!marker.exists(), "governor must never be invoked for zero seats");
    }

    #[test]
    fn seed_handoff_governor_refusal_surfaces_as_itemized_seat_failure_not_top_level_err() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("governor-refuses");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-fail.sh", FAILURE_SCRIPT);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("top-level Ok");
        assert_eq!(outcome.seats.len(), 1);
        assert!(!outcome.all_ok());
        match &outcome.seats[0].result {
            Err(SeedHandoffError::GovernorRefused { code, detail, .. }) => {
                assert_eq!(*code, Some(4));
                assert!(detail.contains("fixture failure"));
            }
            other => panic!("expected GovernorRefused, got {other:?}"),
        }
    }

    #[test]
    fn seed_handoff_partial_failure_still_attempts_every_seat() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("partial-failure");
        let habitat_dir = tmp.path().join("gate-arena@1");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(
            &habitat_dir,
            "gate-arena@1",
            &[("Gate/driver", "fleet-qa-tester"), ("Fleet-A/driver", "archon-7")],
        );
        write_receipt(&habitat_dir);

        // Fails only for the SECOND seat's pane key (argv[2] ==
        // "pane:Fleet-A/driver"); succeeds otherwise — proves the loop
        // does not short-circuit on the first failure.
        let script = "#!/usr/bin/env bash\ncat > /dev/null\nif [ \"$3\" = \"pane:Fleet-A/driver\" ]; then echo 'REFUSE: fleet-a' >&2; exit 7; fi\necho '{\"generation\":1,\"content_sha\":\"ok\"}'\nexit 0\n";
        let hsc = write_fixture_script(tmp.path(), "hsc-partial.sh", script);

        let outcome = seed_handoff("gate-arena@1", tmp.path(), &hsc).expect("top-level Ok");
        assert_eq!(outcome.seats.len(), 2);
        assert!(!outcome.all_ok());
        assert!(outcome.seats[0].result.is_ok(), "first seat must still succeed");
        match &outcome.seats[1].result {
            Err(SeedHandoffError::GovernorRefused { code, .. }) => assert_eq!(*code, Some(7)),
            other => panic!("expected GovernorRefused for the second seat, got {other:?}"),
        }
    }

    #[test]
    fn seed_handoff_all_seats_fail_still_returns_top_level_ok() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("all-fail");
        let habitat_dir = tmp.path().join("gate-arena@1");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(
            &habitat_dir,
            "gate-arena@1",
            &[("Gate/driver", "fleet-qa-tester"), ("Fleet-A/driver", "archon-7")],
        );
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-fail.sh", FAILURE_SCRIPT);

        let outcome = seed_handoff("gate-arena@1", tmp.path(), &hsc).expect("top-level Ok");
        assert_eq!(outcome.seats.len(), 2);
        assert!(!outcome.all_ok());
        assert!(outcome.seats.iter().all(|s| s.result.is_err()));
    }

    #[test]
    fn seed_handoff_provenance_argv_matches_the_receipt_path_exactly() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("provenance-exact");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);

        let expected_provenance =
            format!("file:{}", habitat_dir.join("receipt.json").display());
        // A script that fails unless argv[6] (the --provenance value)
        // matches EXACTLY the expected `file:<out_root>/<identity>/receipt.json`.
        let script = format!(
            "#!/usr/bin/env bash\ncat > /dev/null\n[ \"$7\" = '{expected_provenance}' ] || {{ echo \"MISMATCH: $7\" >&2; exit 9; }}\necho '{{\"generation\":1,\"content_sha\":\"ok\"}}'\nexit 0\n"
        );
        let hsc = write_fixture_script(tmp.path(), "hsc-prov.sh", &script);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("top-level Ok");
        assert!(outcome.all_ok(), "provenance argv must match exactly");
    }

    #[test]
    fn seed_handoff_stdin_carries_the_exact_serialized_payload() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("stdin-roundtrip");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);

        let capture = tmp.path().join("captured-stdin.json");
        let script = format!(
            "#!/usr/bin/env bash\ncat > '{}'\necho '{{\"generation\":1,\"content_sha\":\"ok\"}}'\nexit 0\n",
            capture.display()
        );
        let hsc = write_fixture_script(tmp.path(), "hsc-capture.sh", &script);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("top-level Ok");
        assert!(outcome.all_ok());

        let captured = std::fs::read_to_string(&capture).expect("read captured stdin");
        let value: Value = serde_json::from_str(&captured).expect("captured stdin is valid JSON");
        assert_eq!(
            value.get("persona").and_then(Value::as_str),
            Some("archon-7")
        );
        assert!(payload_conforms_to_schema(&value));
    }

    #[test]
    fn seed_handoff_nonexistent_governor_binary_yields_governor_spawn_error() {
        let tmp = TempDir::new("no-governor");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);

        let outcome = seed_handoff(
            "ai-research@3",
            tmp.path(),
            Path::new("/does/not/exist/hsc-binary"),
        )
        .expect("top-level Ok — governor failures are itemized, not fatal");
        assert!(!outcome.all_ok());
        assert!(matches!(
            outcome.seats[0].result,
            Err(SeedHandoffError::GovernorSpawn { .. })
        ));
    }

    #[test]
    fn seed_handoff_non_executable_governor_script_yields_governor_spawn_error() {
        let tmp = TempDir::new("non-exec-governor");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);

        let hsc_path = tmp.path().join("hsc-noexec.sh");
        std::fs::write(&hsc_path, SUCCESS_SCRIPT).expect("write");
        // Deliberately NOT chmod +x.

        let outcome =
            seed_handoff("ai-research@3", tmp.path(), &hsc_path).expect("top-level Ok");
        assert!(!outcome.all_ok());
        assert!(matches!(
            outcome.seats[0].result,
            Err(SeedHandoffError::GovernorSpawn { .. })
        ));
    }

    #[test]
    fn seed_handoff_out_dir_matches_out_root_join_identity() {
        let _serial = spawn_serial();
        let tmp = TempDir::new("out-dir-check");
        let habitat_dir = tmp.path().join("ai-research@3");
        std::fs::create_dir_all(&habitat_dir).expect("mkdir");
        write_seatmap(&habitat_dir, "ai-research@3", &[("Research/driver", "archon-7")]);
        write_receipt(&habitat_dir);
        let hsc = write_fixture_script(tmp.path(), "hsc-ok.sh", SUCCESS_SCRIPT);

        let outcome = seed_handoff("ai-research@3", tmp.path(), &hsc).expect("must succeed");
        assert_eq!(outcome.out_dir, habitat_dir);
    }

    // ==================================================================
    // SeedHandoffOutcome::all_ok
    // ==================================================================

    #[test]
    fn all_ok_is_vacuously_true_for_zero_seats() {
        use super::SeedHandoffOutcome;
        let outcome = SeedHandoffOutcome {
            habitat: "x@1".to_owned(),
            out_dir: PathBuf::from("x@1"),
            seats: Vec::new(),
        };
        assert!(outcome.all_ok());
    }

    #[test]
    fn all_ok_is_true_when_every_seat_is_ok() {
        use super::{SeatOutcome, SeedHandoffOutcome};
        let outcome = SeedHandoffOutcome {
            habitat: "x@1".to_owned(),
            out_dir: PathBuf::from("x@1"),
            seats: vec![
                SeatOutcome {
                    pane: "A".to_owned(),
                    key: "pane:A".to_owned(),
                    result: Ok("ok".to_owned()),
                },
                SeatOutcome {
                    pane: "B".to_owned(),
                    key: "pane:B".to_owned(),
                    result: Ok("ok".to_owned()),
                },
            ],
        };
        assert!(outcome.all_ok());
    }

    #[test]
    fn all_ok_is_false_when_one_seat_errs() {
        use super::{SeatOutcome, SeedHandoffOutcome};
        let outcome = SeedHandoffOutcome {
            habitat: "x@1".to_owned(),
            out_dir: PathBuf::from("x@1"),
            seats: vec![
                SeatOutcome {
                    pane: "A".to_owned(),
                    key: "pane:A".to_owned(),
                    result: Ok("ok".to_owned()),
                },
                SeatOutcome {
                    pane: "B".to_owned(),
                    key: "pane:B".to_owned(),
                    result: Err(SeedHandoffError::InvalidIdentity {
                        identity: "irrelevant".to_owned(),
                    }),
                },
            ],
        };
        assert!(!outcome.all_ok());
    }
}
