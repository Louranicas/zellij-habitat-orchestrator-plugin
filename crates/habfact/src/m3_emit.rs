//! The `HabitatSpec` v1 **emitter** — compiles a validated spec into the
//! Tier-0 apply artifact set (S1009146 HF-P1).
//!
//! [`emit`] writes `habfact-out/<name>@<version>/` with five files:
//!
//! * `layout.kdl` — a Zellij 0.44.3 KDL layout ([`render_layout`]), the
//!   Tier-0 apply target (`zellij action new-tab --layout <path>`).
//! * `RUNBOOK.md` — launch/verify/teardown instructions ([`render_runbook`]).
//! * `seatmap.json` — `personas.seats` verbatim plus the pane -> tab mapping
//!   the layout renders ([`render_seatmap`]).
//! * `devenv-fragment.toml` — `services.propose`, rendered as a **proposal
//!   that is never auto-applied** ([`render_devenv_fragment`], HF-D1/HF-B3).
//! * `receipt.json` — the input spec's content hash plus a hash of every
//!   other emitted file, re-verified by reading each file back off disk
//!   before [`emit`] returns `Ok` (the read-back law).
//!
//! # Injection defense (HF §10)
//!
//! Every spec-derived string reaching `layout.kdl` passes through
//! [`kdl_escape`] before interpolation. `kdl_escape` neutralizes the KDL
//! metacharacters that could otherwise corrupt document structure —
//! backslashes, double quotes, newlines/carriage-returns/tabs, braces, and
//! every other ASCII control character — so a hostile `tabs[].name`,
//! `panes[].cwd`, `panes[].plugin`, or `panes[].modules` value can never
//! break out of its quoted string. Pane commands come from the closed
//! [`crate::m1_spec::PaneCommand`] enum and are therefore already
//! injection-safe; [`render_pane`]'s helper still escapes them (defense in
//! depth: the escaping law protects every interpolation site uniformly,
//! not just the ones a reviewer judges risky today).
//!
//! [`diff`] computes spec-level deltas between two `HabitatSpec` documents
//! — added/removed/changed tabs, panes, `[services]` entries, and
//! `[personas]` seats — as typed [`DiffRow`] values (HF-S4 lineage
//! tooling).
//!
//! Grounding: `ai_docs/plugin-plans/TRIAD_HABITAT_FACTORY_SPEC_S1009146.md`
//! §4/§10, `TRIAD_HABITAT_FACTORY_SCHEMATICS_S1009146.md` HF-S1/HF-S3/HF-B3,
//! and the live KDL grammar exemplar
//! `~/.config/zellij/layouts/synth-orchestrator.kdl` (zellij 0.44.3, D7).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::m1_spec::{HabitatSpec, Pane, PaneRole, Seat, Services, Tab};
use crate::m2_validate::is_kebab;

// ---------------------------------------------------------------------
// hashing (sha2, already a workspace dependency — HF-P1 receipt law)
// ---------------------------------------------------------------------

/// Returns the lowercase hex-encoded SHA-256 digest of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

// ---------------------------------------------------------------------
// KDL injection defense
// ---------------------------------------------------------------------

/// Escapes `s` for safe interpolation inside a double-quoted KDL string
/// literal.
///
/// Neutralizes every character that could corrupt document structure if a
/// hostile spec value reached `layout.kdl` unescaped:
///
/// * `\` -> `\\`, `"` -> `\"` — the two characters that terminate or
///   redirect a quoted string.
/// * `\n`, `\r`, `\t` -> their named escapes — a raw newline inside a
///   quoted string is themselves grammatically broken (KDL strings are
///   single-line) and, worse, lets attacker content resume as live KDL on
///   the following line.
/// * `{`, `}` -> `\u{007B}` / `\u{007D}` — braces are load-bearing for KDL
///   block nesting; escaped even though they are already inert inside a
///   properly quoted string (defense in depth, HF §10).
/// * every other ASCII control character (`0x00..=0x1F`, `0x7F`) ->
///   `\u{XXXX}` — closes the ANSI/terminal-escape injection class the
///   sibling `habitat-zellij` plugin already tracks as a scar
///   (`cmd_pipe` ANSI sanitizer, P0 G9).
///
/// Every other `char` (including backticks, `$`, `{`/`}` peers like `(`/`)`,
/// and non-ASCII text) passes through unchanged — they carry no KDL
/// structural meaning inside a quoted string.
#[must_use]
pub fn kdl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '{' => out.push_str("\\u{007B}"),
            '}' => out.push_str("\\u{007D}"),
            c if (c as u32) < 0x20 || c as u32 == 0x7F => {
                let _ = write!(out, "\\u{{{:04X}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------

/// Errors produced while emitting a `HabitatSpec`'s compiled artifact set.
#[derive(Debug, thiserror::Error)]
pub enum EmitError {
    /// A directory or file could not be created, written, or read.
    #[error("failed on '{path}': {detail}")]
    Io {
        /// The path the failing operation targeted.
        path: String,
        /// The underlying OS error, rendered for diagnostics.
        detail: String,
    },
    /// A written file's content did not match what was read back off disk
    /// (or `receipt.json` did not round-trip to an identical value) — the
    /// read-back law's own failure mode, distinct from a plain I/O error.
    #[error(
        "read-back verification failed for '{path}': content on disk does not match what was just written"
    )]
    ReadBack {
        /// The path whose read-back verification failed.
        path: String,
    },
    /// A value could not be serialized to its target format.
    #[error("failed to serialize {what}: {detail}")]
    Serialize {
        /// A short label for what was being serialized (e.g. `"seatmap.json"`).
        what: &'static str,
        /// The underlying serializer error, rendered for diagnostics.
        detail: String,
    },
    /// [`emit`]'s own fail-closed guard refused a `habitat.name`/
    /// `habitat.version` pair that fails the kebab-name law or the version
    /// floor — defense in depth against building an output path from an
    /// un-validated identity when `emit` is called directly, bypassing the
    /// CLI's `validate_shape` gate (mirrors [`crate::m2_validate::is_kebab`]
    /// and the `habitat.version >= 1` law rather than re-implementing them).
    #[error(
        "refusing to emit: habitat identity '{name}@{version}' fails the kebab-name/version law"
    )]
    InvalidIdentity {
        /// The offending `habitat.name`.
        name: String,
        /// The offending `habitat.version`.
        version: i64,
    },
}

// ---------------------------------------------------------------------
// layout.kdl
// ---------------------------------------------------------------------

/// Renders a `HabitatSpec`'s `[[tabs]]` section as a Zellij 0.44.3 KDL
/// layout document — the Tier-0 apply artifact (`layout.kdl`).
///
/// Structure: one `tab { }` node per `[[tabs]]` entry, in spec order, each
/// holding one flat `pane { }` node per `[[tabs.panes]]` entry (also in
/// spec order — no synthetic split containers, matching the flat-list
/// layout idiom the 0.44.3 grammar accepts). A `witness` pane with a
/// `plugin` renders a nested `plugin location="file:~/.config/zellij/plugins/<plugin>.wasm"`
/// node, itself holding a `modules "<modules>"` child when the spec
/// declares one. Every interpolated string passes through [`kdl_escape`].
#[must_use]
pub fn render_layout(spec: &HabitatSpec) -> String {
    let mut out = String::new();
    out.push_str("// habfact — generated layout (Tier 0). DO NOT HAND-EDIT.\n");
    out.push_str("// Regenerate via `habfact emit <spec>`. Source: a HabitatSpec\n");
    out.push_str("// document (habitat-specs/*.toml). Target grammar: zellij 0.44.3\n");
    out.push_str("// (pinned, D7 — never `cargo install zellij`).\n");
    out.push('\n');
    out.push_str("layout {\n");
    for tab in &spec.tabs {
        render_tab(&mut out, tab);
    }
    out.push_str("}\n");
    out
}

/// Renders one `tab { }` node (and its panes) into `out`.
fn render_tab(out: &mut String, tab: &Tab) {
    out.push_str("    tab name=\"");
    out.push_str(&kdl_escape(&tab.name));
    out.push('"');
    if tab.focus == Some(true) {
        out.push_str(" focus=true");
    }
    out.push_str(" {\n");
    for (index, pane) in tab.panes.iter().enumerate() {
        render_pane(out, pane, index);
    }
    out.push_str("    }\n");
}

/// Synthesizes this pane's KDL `name` attribute: `"<role>-<1-based index>"`
/// within its tab (panes carry no explicit `name` field in the grammar;
/// this keeps every rendered pane addressable and collision-free even when
/// a tab declares two panes with the same role).
fn pane_kdl_name(pane: &Pane, index: usize) -> String {
    format!("{}-{}", pane.role.as_str(), index + 1)
}

/// Renders one `pane { }` (or single-line `pane`) node into `out`.
fn render_pane(out: &mut String, pane: &Pane, index: usize) {
    let name = pane_kdl_name(pane, index);
    let mut head = String::from("pane name=\"");
    head.push_str(&kdl_escape(&name));
    head.push('"');
    if let Some(size) = &pane.size {
        head.push_str(" size=\"");
        head.push_str(&kdl_escape(size));
        head.push('"');
    }
    if let Some(cwd) = &pane.cwd {
        head.push_str(" cwd=\"");
        head.push_str(&kdl_escape(cwd));
        head.push('"');
    }

    if pane.role == PaneRole::Witness {
        if let Some(plugin) = &pane.plugin {
            render_witness_pane(out, &head, plugin, pane.modules.as_deref());
            return;
        }
        out.push_str("        ");
        out.push_str(&head);
        out.push('\n');
        return;
    }

    if let Some(command) = pane.command {
        head.push_str(" command=\"");
        head.push_str(&kdl_escape(command.as_str()));
        head.push('"');
    }
    out.push_str("        ");
    out.push_str(&head);
    out.push('\n');
}

/// Renders a witness pane's `plugin location="file:...wasm"` block
/// (optionally holding a `modules "..."` child) into `out`.
fn render_witness_pane(out: &mut String, head: &str, plugin: &str, modules: Option<&str>) {
    out.push_str("        ");
    out.push_str(head);
    out.push_str(" {\n");
    out.push_str("            plugin location=\"file:~/.config/zellij/plugins/");
    out.push_str(&kdl_escape(plugin));
    out.push_str(".wasm\"");
    if let Some(modules) = modules {
        out.push_str(" {\n");
        out.push_str("                modules \"");
        out.push_str(&kdl_escape(modules));
        out.push_str("\"\n");
        out.push_str("            }\n");
    } else {
        out.push('\n');
    }
    out.push_str("        }\n");
}

// ---------------------------------------------------------------------
// RUNBOOK.md
// ---------------------------------------------------------------------

/// Escapes `s` for safe interpolation into `RUNBOOK.md`'s Markdown body.
///
/// Neutralizes the injection classes a hostile spec value could otherwise
/// use against a rendered runbook:
///
/// * every ASCII control character (`0x00..=0x1F`, `0x7F`) — most notably
///   a raw newline, which would otherwise let attacker content resume as a
///   fresh Markdown line (a new heading, list item, or fenced code block)
///   — replaced with the Unicode replacement character (`U+FFFD`), closing
///   the same line-injection / terminal-escape class [`kdl_escape`] already
///   tracks for `layout.kdl`.
/// * a leading `#` or `-` — neutralized with a leading backslash so the
///   value can never reinterpret its line as a heading or list item, even
///   at a call site that places it at true line start.
/// * every backtick (`` ` ``) — replaced with `'`, since two of this
///   function's call sites already wrap their value inside a single-
///   backtick inline-code span (`` `hmem recall "..."` ``); a raw backtick
///   in the value would otherwise break out of that span (and three in a
///   row could impersonate a fenced code block once broken out).
///
/// Every other character passes through unchanged.
#[must_use]
pub fn md_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 1);
    if matches!(s.chars().next(), Some('#' | '-')) {
        out.push('\\');
    }
    for ch in s.chars() {
        match ch {
            c if (c as u32) < 0x20 || c as u32 == 0x7F => out.push('\u{FFFD}'),
            '`' => out.push('\''),
            c => out.push(c),
        }
    }
    out
}

/// Renders `RUNBOOK.md`: launch/verify/teardown instructions naming the
/// Tier-0 apply command (`zellij action new-tab --layout <path>`) and its
/// `dump-screen` verification step, plus this habitat's bound runbooks
/// (`[runbooks].bind`) and `[memory]` bootstrap list (HF §11).
#[must_use]
pub fn render_runbook(spec: &HabitatSpec) -> String {
    let node = format!("{}@{}", md_escape(&spec.habitat.name), spec.habitat.version);
    let mut out = String::new();
    let _ = write!(out, "# RUNBOOK — {node}\n\n");
    out.push_str(
        "> Generated by `habfact emit`. Regenerate via `habfact emit <spec>` — do not hand-edit.\n\n",
    );

    out.push_str("## Launch (Tier 0 — operator-invoked)\n\n");
    out.push_str("```bash\n");
    let _ = writeln!(
        out,
        "zellij action new-tab --layout habfact-out/{node}/layout.kdl"
    );
    out.push_str("```\n\n");

    out.push_str("## Verify\n\n");
    out.push_str("```bash\n");
    let _ = writeln!(
        out,
        "zellij action dump-screen /tmp/habfact-verify-{}.txt",
        md_escape(&spec.habitat.name)
    );
    out.push_str("```\n\n");
    out.push_str(
        "Confirm the dumped screen shows every tab listed below, and (for witness panes) \
         the expected plugin rendering. Cross-check any `[services].require` entries with \
         `cc-health` — never a hand-rolled health loop.\n\n",
    );

    out.push_str("## Tabs\n\n");
    for tab in &spec.tabs {
        let _ = writeln!(out, "- {}", md_escape(&tab.name));
    }
    out.push('\n');

    out.push_str("## Teardown\n\n");
    out.push_str(
        "Close the tab(s) opened above (`zellij action close-tab`, or `Ctrl+q` in the pane). \
         Every file under `habfact-out/` is inert once written — there is no process or daemon \
         state to reap.\n\n",
    );

    if let Some(bind) = spec.runbooks.as_ref().and_then(|r| r.bind.as_ref()) {
        if !bind.is_empty() {
            out.push_str("## Bound runbooks\n\n");
            for path in bind {
                let _ = writeln!(out, "- {}", md_escape(path));
            }
            out.push('\n');
        }
    }

    if let Some(memory) = &spec.memory {
        let recall = memory.recall.as_deref().unwrap_or(&[]);
        let kv_watch = memory.kv_watch.as_deref().unwrap_or(&[]);
        if !recall.is_empty() || !kv_watch.is_empty() {
            out.push_str("## Memory bootstraps\n\n");
            for query in recall {
                let _ = writeln!(out, "- `hmem recall \"{}\"`", md_escape(query));
            }
            for key in kv_watch {
                let _ = writeln!(out, "- watch: `atuin kv get {}`", md_escape(key));
            }
            out.push('\n');
        }
    }

    out
}

// ---------------------------------------------------------------------
// seatmap.json
// ---------------------------------------------------------------------

/// One pane's location within the compiled layout — a `seatmap.json`
/// `panes[]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLocation {
    /// The owning tab's name.
    pub tab: String,
    /// Zero-based pane index within its tab.
    pub index: usize,
    /// The pane's role catalog string (`"driver"`, `"witness"`, `"tool"`,
    /// `"shell"`).
    pub role: String,
    /// The synthesized KDL pane name [`render_layout`] gave this pane
    /// (`"<role>-<1-based index>"`).
    pub kdl_name: String,
}

/// `seatmap.json`'s document shape: `personas.seats` verbatim plus the
/// pane -> tab mapping the compiled layout renders.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatMap {
    /// `"<name>@<version>"` — this habitat's lineage node id.
    pub habitat: String,
    /// `personas.seats`, verbatim (empty when the section is absent).
    pub seats: Vec<Seat>,
    /// Every pane in `tabs`, in spec order.
    pub panes: Vec<PaneLocation>,
}

/// Builds the [`SeatMap`] for `spec`.
#[must_use]
pub fn render_seatmap(spec: &HabitatSpec) -> SeatMap {
    let seats = spec
        .personas
        .as_ref()
        .and_then(|p| p.seats.clone())
        .unwrap_or_default();

    let mut panes = Vec::new();
    for tab in &spec.tabs {
        for (index, pane) in tab.panes.iter().enumerate() {
            panes.push(PaneLocation {
                tab: tab.name.clone(),
                index,
                role: pane.role.as_str().to_owned(),
                kdl_name: pane_kdl_name(pane, index),
            });
        }
    }

    SeatMap {
        habitat: format!("{}@{}", spec.habitat.name, spec.habitat.version),
        seats,
        panes,
    }
}

// ---------------------------------------------------------------------
// devenv-fragment.toml
// ---------------------------------------------------------------------

/// One `services.propose` entry rendered into `devenv-fragment.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevenvFragmentProposal {
    /// The free-form proposal name, verbatim from `services.propose`.
    pub name: String,
}

/// `devenv-fragment.toml`'s document shape — Tier-1 PROPOSAL only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DevenvFragment {
    /// Every `services.propose` entry, verbatim.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub proposal: Vec<DevenvFragmentProposal>,
}

/// The loud, constitutional (HF-B3) banner every `devenv-fragment.toml`
/// carries, whether or not the spec proposes any services.
const DEVENV_FRAGMENT_BANNER: &str =
    "# ============================================================================\n\
# PROPOSAL — NEVER auto-applied (HF-D1)\n\
# habfact writes ONLY under habitat-specs/ and habfact-out/ (HF §10) — it\n\
# never touches ~/.config/devenv/devenv.toml. Luke applies this by hand:\n\
# review each proposal, then author the full [[services]] block yourself.\n\
# Generated by `habfact emit`. Regenerate via `habfact emit <spec>`.\n\
# ============================================================================\n\n";

/// Renders `devenv-fragment.toml`: `services.propose` under the
/// [`DEVENV_FRAGMENT_BANNER`], emitted even when `services.propose` is
/// empty or absent (banner-only file — HF-B3: the compiler never
/// auto-applies, so the file always says so).
///
/// # Errors
/// Returns [`EmitError::Serialize`] if the proposal list cannot be
/// serialized as TOML (unreachable for the closed `DevenvFragment` shape
/// this function builds, but propagated rather than unwrapped).
pub fn render_devenv_fragment(spec: &HabitatSpec) -> Result<String, EmitError> {
    let proposals: Vec<DevenvFragmentProposal> = spec
        .services
        .as_ref()
        .and_then(|s| s.propose.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|name| DevenvFragmentProposal { name })
        .collect();

    if proposals.is_empty() {
        return Ok(format!(
            "{DEVENV_FRAGMENT_BANNER}# (no service proposals in this spec)\n"
        ));
    }

    let fragment = DevenvFragment {
        proposal: proposals,
    };
    let body = toml::to_string_pretty(&fragment).map_err(|e| EmitError::Serialize {
        what: "devenv-fragment.toml",
        detail: e.to_string(),
    })?;
    Ok(format!("{DEVENV_FRAGMENT_BANNER}{body}"))
}

// ---------------------------------------------------------------------
// receipt.json + emit()
// ---------------------------------------------------------------------

/// `receipt.json`'s document shape: the input spec's content hash plus a
/// hash of every other emitted file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    /// SHA-256 (hex) of the canonical (`serde_json`-serialized) input spec.
    pub spec_sha: String,
    /// `{filename: sha256_hex}` for `layout.kdl`, `RUNBOOK.md`,
    /// `seatmap.json`, and `devenv-fragment.toml` (a `BTreeMap` for
    /// deterministic, sorted-key serialization).
    pub files: BTreeMap<String, String>,
    /// Unix seconds at emit time (`0` if the system clock is unavailable —
    /// never a panic on a clock error).
    pub emitted_at: u64,
}

/// The successful outcome of [`emit`].
#[derive(Debug, Clone, PartialEq)]
pub struct EmitReport {
    /// The directory `emit` wrote into (`<out_root>/<name>@<version>/`).
    pub out_dir: PathBuf,
    /// SHA-256 (hex) of the canonical input spec (same value as
    /// `receipt.json`'s `spec_sha`).
    pub spec_sha: String,
    /// `{filename: sha256_hex}` for the four content files (mirrors
    /// `receipt.json`'s `files` map).
    pub files: BTreeMap<String, String>,
}

/// Re-reads `path` off disk and verifies its SHA-256 matches
/// `expected_sha` — the read-back law's actual check, factored out of
/// [`write_and_verify`] as a directly testable unit so the law itself (not
/// just "some write happened") has unit coverage independent of a prior
/// write in the same call.
///
/// # Errors
/// Returns [`EmitError::Io`] if `path` cannot be read, or
/// [`EmitError::ReadBack`] if the file's SHA-256 does not match
/// `expected_sha`.
fn verify_written(path: &Path, expected_sha: &str) -> Result<(), EmitError> {
    let read_back = std::fs::read(path).map_err(|e| EmitError::Io {
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    let actual = sha256_hex(&read_back);
    if actual != expected_sha {
        return Err(EmitError::ReadBack {
            path: path.display().to_string(),
        });
    }
    Ok(())
}

/// Writes `content` to `path`, then re-reads `path` and verifies its
/// SHA-256 matches `content`'s ([`verify_written`]) — the read-back law.
/// Returns the verified hex digest.
fn write_and_verify(path: &Path, content: &str) -> Result<String, EmitError> {
    std::fs::write(path, content).map_err(|e| EmitError::Io {
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    let expected = sha256_hex(content.as_bytes());
    verify_written(path, &expected)?;
    Ok(expected)
}

/// Unix seconds since the epoch, or `0` if the system clock reports a time
/// before the epoch (never a panic on a clock error).
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Compiles `spec` into its Tier-0 artifact set under
/// `<out_root>/<name>@<version>/`: `layout.kdl`, `RUNBOOK.md`,
/// `seatmap.json`, `devenv-fragment.toml`, and `receipt.json`.
///
/// Every one of the first four files is written, then immediately re-read
/// off disk and SHA-256-verified against the hash recorded for it
/// (the read-back law) before `receipt.json` itself is written; after
/// `receipt.json` is written it is re-read and re-parsed, and the parsed
/// value is compared against the in-memory [`Receipt`] this call built —
/// `emit` never returns `Ok` on the strength of an in-memory value alone.
///
/// # Errors
/// Returns [`EmitError::InvalidIdentity`] if `spec.habitat.name` fails the
/// kebab-name law or `spec.habitat.version` is below the lineage floor of
/// `1` — a fail-closed guard so `emit` never builds an output path from an
/// un-validated identity, even when called directly rather than through the
/// CLI's `validate_shape` gate. Otherwise returns [`EmitError::Io`] if the
/// output directory cannot be created or a file cannot be written/read,
/// [`EmitError::Serialize`] if a value cannot be serialized to its target
/// format, or [`EmitError::ReadBack`] if any written file's re-read content
/// does not match what was written.
pub fn emit(spec: &HabitatSpec, out_root: &Path) -> Result<EmitReport, EmitError> {
    if !is_kebab(&spec.habitat.name) || spec.habitat.version < 1 {
        return Err(EmitError::InvalidIdentity {
            name: spec.habitat.name.clone(),
            version: spec.habitat.version,
        });
    }

    let out_dir = out_root.join(format!("{}@{}", spec.habitat.name, spec.habitat.version));
    std::fs::create_dir_all(&out_dir).map_err(|e| EmitError::Io {
        path: out_dir.display().to_string(),
        detail: e.to_string(),
    })?;

    let spec_json = serde_json::to_vec(spec).map_err(|e| EmitError::Serialize {
        what: "spec (canonical JSON for spec_sha)",
        detail: e.to_string(),
    })?;
    let spec_sha = sha256_hex(&spec_json);

    let layout = render_layout(spec);
    let runbook = render_runbook(spec);
    let seatmap_json =
        serde_json::to_string_pretty(&render_seatmap(spec)).map_err(|e| EmitError::Serialize {
            what: "seatmap.json",
            detail: e.to_string(),
        })?;
    let devenv_fragment = render_devenv_fragment(spec)?;

    let mut files = BTreeMap::new();
    files.insert(
        "layout.kdl".to_owned(),
        write_and_verify(&out_dir.join("layout.kdl"), &layout)?,
    );
    files.insert(
        "RUNBOOK.md".to_owned(),
        write_and_verify(&out_dir.join("RUNBOOK.md"), &runbook)?,
    );
    files.insert(
        "seatmap.json".to_owned(),
        write_and_verify(&out_dir.join("seatmap.json"), &seatmap_json)?,
    );
    files.insert(
        "devenv-fragment.toml".to_owned(),
        write_and_verify(&out_dir.join("devenv-fragment.toml"), &devenv_fragment)?,
    );

    let receipt = Receipt {
        spec_sha: spec_sha.clone(),
        files: files.clone(),
        emitted_at: unix_now(),
    };
    let receipt_json =
        serde_json::to_string_pretty(&receipt).map_err(|e| EmitError::Serialize {
            what: "receipt.json",
            detail: e.to_string(),
        })?;
    let receipt_path = out_dir.join("receipt.json");
    std::fs::write(&receipt_path, &receipt_json).map_err(|e| EmitError::Io {
        path: receipt_path.display().to_string(),
        detail: e.to_string(),
    })?;
    let receipt_read_back = std::fs::read_to_string(&receipt_path).map_err(|e| EmitError::Io {
        path: receipt_path.display().to_string(),
        detail: e.to_string(),
    })?;
    let round_tripped: Receipt =
        serde_json::from_str(&receipt_read_back).map_err(|e| EmitError::Serialize {
            what: "receipt.json (read-back parse)",
            detail: e.to_string(),
        })?;
    if round_tripped != receipt {
        return Err(EmitError::ReadBack {
            path: receipt_path.display().to_string(),
        });
    }

    Ok(EmitReport {
        out_dir,
        spec_sha,
        files,
    })
}

// ---------------------------------------------------------------------
// diff
// ---------------------------------------------------------------------

/// Whether a [`DiffRow`] describes an addition, a removal, or a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// Present in `b` but not `a`.
    Added,
    /// Present in `a` but not `b`.
    Removed,
    /// Present in both, with a different value.
    Changed,
}

/// What a [`DiffRow`] is about — a typed locator, not a loose string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    /// A `[habitat]` scalar field (`"name"`, `"type"`, `"version"`,
    /// `"parent"`, or `"description"`).
    Habitat(&'static str),
    /// A whole tab, by name.
    Tab(String),
    /// A tab's `focus` flag, by tab name.
    TabFocus(String),
    /// One pane's field, addressed by `(tab, pane index, field)`. `field`
    /// is `"*"` for a whole-pane add/remove row.
    Pane(String, usize, &'static str),
    /// A `services.require` entry.
    ServiceRequire(String),
    /// A `services.propose` entry.
    ServicePropose(String),
    /// A persona seat, by its `pane` locator.
    Seat(String),
}

impl std::fmt::Display for DiffTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Habitat(field) => write!(f, "habitat.{field}"),
            Self::Tab(name) => write!(f, "tab:{name}"),
            Self::TabFocus(name) => write!(f, "tab:{name}.focus"),
            Self::Pane(tab, index, field) => write!(f, "pane:{tab}[{index}].{field}"),
            Self::ServiceRequire(entry) => write!(f, "services.require:{entry}"),
            Self::ServicePropose(entry) => write!(f, "services.propose:{entry}"),
            Self::Seat(pane) => write!(f, "seat:{pane}"),
        }
    }
}

/// One typed spec-level delta between two `HabitatSpec` documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    /// Added / removed / changed.
    pub kind: DiffKind,
    /// What changed.
    pub target: DiffTarget,
    /// The prior value (rendered), when meaningful.
    pub before: Option<String>,
    /// The new value (rendered), when meaningful.
    pub after: Option<String>,
}

impl std::fmt::Display for DiffRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let marker = match self.kind {
            DiffKind::Added => '+',
            DiffKind::Removed => '-',
            DiffKind::Changed => '~',
        };
        match (&self.before, &self.after) {
            (Some(b), Some(a)) => write!(f, "{marker} {}: {b} -> {a}", self.target),
            _ => write!(f, "{marker} {}", self.target),
        }
    }
}

/// Computes every spec-level delta between `a` (before) and `b` (after):
/// `[habitat]` scalar fields, tabs (added/removed/focus-changed), panes
/// within matched tabs (added/removed/field-changed, matched positionally
/// by index), `[services]` `require`/`propose` (set deltas), and
/// `[personas].seats` (matched by `pane` locator).
#[must_use]
pub fn diff(a: &HabitatSpec, b: &HabitatSpec) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    diff_habitat(a, b, &mut rows);
    diff_tabs(&a.tabs, &b.tabs, &mut rows);
    diff_services(a.services.as_ref(), b.services.as_ref(), &mut rows);
    diff_seats(
        a.personas.as_ref().and_then(|p| p.seats.as_ref()),
        b.personas.as_ref().and_then(|p| p.seats.as_ref()),
        &mut rows,
    );
    rows
}

fn push_changed(rows: &mut Vec<DiffRow>, field: &'static str, before: &str, after: &str) {
    if before != after {
        rows.push(DiffRow {
            kind: DiffKind::Changed,
            target: DiffTarget::Habitat(field),
            before: Some(before.to_owned()),
            after: Some(after.to_owned()),
        });
    }
}

fn push_changed_opt(
    rows: &mut Vec<DiffRow>,
    field: &'static str,
    before: Option<&str>,
    after: Option<&str>,
) {
    if before != after {
        rows.push(DiffRow {
            kind: DiffKind::Changed,
            target: DiffTarget::Habitat(field),
            before: before.map(str::to_owned),
            after: after.map(str::to_owned),
        });
    }
}

fn diff_habitat(a: &HabitatSpec, b: &HabitatSpec, rows: &mut Vec<DiffRow>) {
    push_changed(rows, "name", &a.habitat.name, &b.habitat.name);
    push_changed(
        rows,
        "type",
        a.habitat.habitat_type.as_str(),
        b.habitat.habitat_type.as_str(),
    );
    push_changed(
        rows,
        "version",
        &a.habitat.version.to_string(),
        &b.habitat.version.to_string(),
    );
    push_changed_opt(
        rows,
        "parent",
        a.habitat.parent.as_deref(),
        b.habitat.parent.as_deref(),
    );
    push_changed(
        rows,
        "description",
        &a.habitat.description,
        &b.habitat.description,
    );
}

fn diff_tabs(a: &[Tab], b: &[Tab], rows: &mut Vec<DiffRow>) {
    let a_by_name: HashMap<&str, &Tab> = a.iter().map(|t| (t.name.as_str(), t)).collect();
    let b_by_name: HashMap<&str, &Tab> = b.iter().map(|t| (t.name.as_str(), t)).collect();

    for tab in a {
        if !b_by_name.contains_key(tab.name.as_str()) {
            rows.push(DiffRow {
                kind: DiffKind::Removed,
                target: DiffTarget::Tab(tab.name.clone()),
                before: None,
                after: None,
            });
        }
    }
    for tab in b {
        if !a_by_name.contains_key(tab.name.as_str()) {
            rows.push(DiffRow {
                kind: DiffKind::Added,
                target: DiffTarget::Tab(tab.name.clone()),
                before: None,
                after: None,
            });
        }
    }
    for tab_a in a {
        if let Some(tab_b) = b_by_name.get(tab_a.name.as_str()) {
            if tab_a.focus != tab_b.focus {
                rows.push(DiffRow {
                    kind: DiffKind::Changed,
                    target: DiffTarget::TabFocus(tab_a.name.clone()),
                    before: Some(format!("{:?}", tab_a.focus)),
                    after: Some(format!("{:?}", tab_b.focus)),
                });
            }
            diff_panes(&tab_a.name, &tab_a.panes, &tab_b.panes, rows);
        }
    }
}

fn describe_pane(pane: &Pane) -> String {
    let mut parts = vec![format!("role={}", pane.role.as_str())];
    if let Some(c) = pane.command {
        parts.push(format!("command={c}"));
    }
    if let Some(p) = &pane.plugin {
        parts.push(format!("plugin={p}"));
    }
    if let Some(m) = &pane.modules {
        parts.push(format!("modules={m}"));
    }
    if let Some(cwd) = &pane.cwd {
        parts.push(format!("cwd={cwd}"));
    }
    if let Some(s) = &pane.size {
        parts.push(format!("size={s}"));
    }
    parts.join(" ")
}

fn diff_panes(tab_name: &str, a: &[Pane], b: &[Pane], rows: &mut Vec<DiffRow>) {
    let max_len = a.len().max(b.len());
    for index in 0..max_len {
        let pa = a.get(index);
        let pb = b.get(index);
        if let (Some(pa), Some(pb)) = (pa, pb) {
            diff_pane_fields(tab_name, index, pa, pb, rows);
        } else if let Some(pa) = pa {
            rows.push(DiffRow {
                kind: DiffKind::Removed,
                target: DiffTarget::Pane(tab_name.to_owned(), index, "*"),
                before: Some(describe_pane(pa)),
                after: None,
            });
        } else if let Some(pb) = pb {
            rows.push(DiffRow {
                kind: DiffKind::Added,
                target: DiffTarget::Pane(tab_name.to_owned(), index, "*"),
                before: None,
                after: Some(describe_pane(pb)),
            });
        }
    }
}

fn push_pane_change(
    rows: &mut Vec<DiffRow>,
    tab: &str,
    index: usize,
    field: &'static str,
    before: Option<String>,
    after: Option<String>,
) {
    rows.push(DiffRow {
        kind: DiffKind::Changed,
        target: DiffTarget::Pane(tab.to_owned(), index, field),
        before,
        after,
    });
}

fn diff_pane_fields(tab: &str, index: usize, a: &Pane, b: &Pane, rows: &mut Vec<DiffRow>) {
    if a.role != b.role {
        push_pane_change(
            rows,
            tab,
            index,
            "role",
            Some(a.role.as_str().to_owned()),
            Some(b.role.as_str().to_owned()),
        );
    }
    let a_cmd = a.command.map(|c| c.as_str().to_owned());
    let b_cmd = b.command.map(|c| c.as_str().to_owned());
    if a_cmd != b_cmd {
        push_pane_change(rows, tab, index, "command", a_cmd, b_cmd);
    }
    if a.plugin != b.plugin {
        push_pane_change(
            rows,
            tab,
            index,
            "plugin",
            a.plugin.clone(),
            b.plugin.clone(),
        );
    }
    if a.modules != b.modules {
        push_pane_change(
            rows,
            tab,
            index,
            "modules",
            a.modules.clone(),
            b.modules.clone(),
        );
    }
    if a.cwd != b.cwd {
        push_pane_change(rows, tab, index, "cwd", a.cwd.clone(), b.cwd.clone());
    }
    if a.size != b.size {
        push_pane_change(rows, tab, index, "size", a.size.clone(), b.size.clone());
    }
}

fn string_set(v: Option<&Vec<String>>) -> HashSet<&str> {
    v.map(|items| items.iter().map(String::as_str).collect())
        .unwrap_or_default()
}

fn diff_string_set(
    a: &HashSet<&str>,
    b: &HashSet<&str>,
    rows: &mut Vec<DiffRow>,
    make_target: fn(String) -> DiffTarget,
) {
    let mut removed: Vec<&str> = a.difference(b).copied().collect();
    removed.sort_unstable();
    for item in removed {
        rows.push(DiffRow {
            kind: DiffKind::Removed,
            target: make_target(item.to_owned()),
            before: Some(item.to_owned()),
            after: None,
        });
    }
    let mut added: Vec<&str> = b.difference(a).copied().collect();
    added.sort_unstable();
    for item in added {
        rows.push(DiffRow {
            kind: DiffKind::Added,
            target: make_target(item.to_owned()),
            before: None,
            after: Some(item.to_owned()),
        });
    }
}

fn diff_services(a: Option<&Services>, b: Option<&Services>, rows: &mut Vec<DiffRow>) {
    let a_require = string_set(a.and_then(|s| s.require.as_ref()));
    let b_require = string_set(b.and_then(|s| s.require.as_ref()));
    diff_string_set(&a_require, &b_require, rows, DiffTarget::ServiceRequire);

    let a_propose = string_set(a.and_then(|s| s.propose.as_ref()));
    let b_propose = string_set(b.and_then(|s| s.propose.as_ref()));
    diff_string_set(&a_propose, &b_propose, rows, DiffTarget::ServicePropose);
}

fn diff_seats(a: Option<&Vec<Seat>>, b: Option<&Vec<Seat>>, rows: &mut Vec<DiffRow>) {
    let empty: Vec<Seat> = Vec::new();
    let a_seats = a.unwrap_or(&empty);
    let b_seats = b.unwrap_or(&empty);
    let a_by_pane: HashMap<&str, &str> = a_seats
        .iter()
        .map(|s| (s.pane.as_str(), s.genome.as_str()))
        .collect();
    let b_by_pane: HashMap<&str, &str> = b_seats
        .iter()
        .map(|s| (s.pane.as_str(), s.genome.as_str()))
        .collect();

    let mut a_panes: Vec<&str> = a_by_pane.keys().copied().collect();
    a_panes.sort_unstable();
    for pane in &a_panes {
        if !b_by_pane.contains_key(pane) {
            if let Some(genome) = a_by_pane.get(pane) {
                rows.push(DiffRow {
                    kind: DiffKind::Removed,
                    target: DiffTarget::Seat((*pane).to_owned()),
                    before: Some((*genome).to_owned()),
                    after: None,
                });
            }
        }
    }

    let mut b_panes: Vec<&str> = b_by_pane.keys().copied().collect();
    b_panes.sort_unstable();
    for pane in &b_panes {
        if !a_by_pane.contains_key(pane) {
            if let Some(genome) = b_by_pane.get(pane) {
                rows.push(DiffRow {
                    kind: DiffKind::Added,
                    target: DiffTarget::Seat((*pane).to_owned()),
                    before: None,
                    after: Some((*genome).to_owned()),
                });
            }
        }
    }

    let mut common: Vec<&str> = a_panes
        .iter()
        .copied()
        .filter(|p| b_by_pane.contains_key(p))
        .collect();
    common.sort_unstable();
    for pane in common {
        if let (Some(ga), Some(gb)) = (a_by_pane.get(pane), b_by_pane.get(pane)) {
            if ga != gb {
                rows.push(DiffRow {
                    kind: DiffKind::Changed,
                    target: DiffTarget::Seat(pane.to_owned()),
                    before: Some((*ga).to_owned()),
                    after: Some((*gb).to_owned()),
                });
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        diff, emit, kdl_escape, md_escape, render_devenv_fragment, render_layout, render_runbook,
        render_seatmap, sha256_hex, verify_written, DiffKind, DiffTarget, EmitError,
    };
    use crate::m1_spec::{from_json_str, HabitatSpec};
    use std::path::{Path, PathBuf};

    // ---- a minimal std-only tempdir helper (no new deps) ----

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "habfact-m3-test-{label}-{}-{:?}",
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

    const RESEARCH_JSON: &str = r#"{"habitat":{"name":"ai-research","type":"research","version":3,"parent":"ai-research@2",
        "description":"clustered research habitat with witness cockpit"},
       "tabs":[
        {"name":"Research","focus":true,"panes":[
          {"role":"driver","command":"claude","cwd":"~/claude-code-workspace","size":"60%"},
          {"role":"witness","plugin":"habitat-plugin","modules":"loom_core","size":"20%"},
          {"role":"shell","command":"bash","size":"20%"}]},
        {"name":"Sources","panes":[{"role":"tool","command":"yazi"}]}],
       "services":{"require":["8142:wfe","8200:lcm"],"propose":[]},
       "personas":{"seats":[{"pane":"Research/driver","genome":"archon-7"}]},
       "runbooks":{"bind":["ai_docs/plugin-plans/RUNBOOK_TRIAD_S1009146.md"]},
       "memory":{"recall":["active work"],"kv_watch":["factory.authorize.plugin-triad"]},
       "tool_graph":{"clusters":["stack-a"]}}"#;

    const TESTING_JSON: &str = r#"{"habitat":{"name":"gate-arena","type":"testing","version":1,
        "description":"fleet testing habitat: gate panes plus arena dirs"},
       "tabs":[
        {"name":"Gate","focus":true,"panes":[
          {"role":"driver","command":"bash","cwd":"~/claude-code-workspace"},
          {"role":"tool","command":"bacon","cwd":"~/claude-code-workspace/habitat-zellij"}]},
        {"name":"Fleet-A","panes":[{"role":"driver","command":"claude"},{"role":"shell","command":"bash"}]}],
       "services":{"require":["8201:tierwright"]},
       "personas":{"seats":[{"pane":"Gate/driver","genome":"fleet-qa-tester"}]},
       "memory":{"recall":["gate discipline"]}}"#;

    fn research_spec() -> HabitatSpec {
        from_json_str(RESEARCH_JSON).expect("research fixture must parse")
    }

    fn testing_spec() -> HabitatSpec {
        from_json_str(TESTING_JSON).expect("testing fixture must parse")
    }

    fn minimal_spec(name: &str) -> HabitatSpec {
        let json = format!(
            r#"{{"habitat":{{"name":"{name}","type":"coding","version":1,"description":"d"}},
                "tabs":[{{"name":"T","panes":[{{"role":"shell","command":"bash"}}]}}]}}"#
        );
        from_json_str(&json).expect("minimal fixture must parse")
    }

    /// A tiny structural sanity checker for emitted KDL: braces balance
    /// outside quoted strings, and no raw newline ever appears *inside* a
    /// quoted string (both would signal that a hostile spec value broke
    /// out of its escaping).
    fn kdl_structurally_sane(text: &str) -> bool {
        let mut depth: i32 = 0;
        let mut in_string = false;
        let mut escaped = false;
        for ch in text.chars() {
            if in_string {
                if escaped {
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    '\n' => return false,
                    _ => {}
                }
            } else {
                match ch {
                    '"' => in_string = true,
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth < 0 {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
        }
        !in_string && depth == 0
    }

    // ==================================================================
    // kdl_escape
    // ==================================================================

    #[test]
    fn kdl_escape_passes_through_plain_text() {
        assert_eq!(kdl_escape("ai-research"), "ai-research");
    }

    #[test]
    fn kdl_escape_escapes_backslash() {
        assert_eq!(kdl_escape("a\\b"), "a\\\\b");
    }

    #[test]
    fn kdl_escape_escapes_double_quote() {
        assert_eq!(kdl_escape("a\"b"), "a\\\"b");
    }

    #[test]
    fn kdl_escape_escapes_newline() {
        assert_eq!(kdl_escape("a\nb"), "a\\nb");
    }

    #[test]
    fn kdl_escape_escapes_carriage_return() {
        assert_eq!(kdl_escape("a\rb"), "a\\rb");
    }

    #[test]
    fn kdl_escape_escapes_tab() {
        assert_eq!(kdl_escape("a\tb"), "a\\tb");
    }

    #[test]
    fn kdl_escape_escapes_open_brace() {
        assert_eq!(kdl_escape("a{b"), "a\\u{007B}b");
    }

    #[test]
    fn kdl_escape_escapes_close_brace() {
        assert_eq!(kdl_escape("a}b"), "a\\u{007D}b");
    }

    #[test]
    fn kdl_escape_escapes_control_characters() {
        assert_eq!(kdl_escape("a\u{0007}b"), "a\\u{0007}b");
    }

    #[test]
    fn kdl_escape_escapes_del() {
        assert_eq!(kdl_escape("a\u{007F}b"), "a\\u{007F}b");
    }

    #[test]
    fn kdl_escape_leaves_backtick_untouched() {
        assert_eq!(kdl_escape("a`b"), "a`b");
    }

    #[test]
    fn kdl_escape_leaves_dollar_brace_body_untouched_except_braces() {
        assert_eq!(kdl_escape("${HOME}"), "$\\u{007B}HOME\\u{007D}");
    }

    #[test]
    fn kdl_escape_leaves_unicode_untouched() {
        assert_eq!(kdl_escape("caf\u{e9}"), "caf\u{e9}");
    }

    #[test]
    fn kdl_escape_empty_string_is_empty() {
        assert_eq!(kdl_escape(""), "");
    }

    #[test]
    fn kdl_escape_handles_combined_hostile_string() {
        let hostile = "\"; }}malicious{{ \\ \n /* comment */";
        let escaped = kdl_escape(hostile);
        assert!(!escaped.contains('\n'));
        assert!(escaped.contains("\\\""));
        assert!(escaped.contains("\\u{007B}"));
        assert!(escaped.contains("\\u{007D}"));
    }

    // ==================================================================
    // render_layout — structural shape
    // ==================================================================

    #[test]
    fn render_layout_wraps_single_layout_block() {
        let out = render_layout(&minimal_spec("x"));
        assert!(out.trim_start().starts_with("//"));
        assert!(out.contains("layout {\n"));
        assert!(out.trim_end().ends_with('}'));
    }

    #[test]
    fn render_layout_emits_one_tab_per_spec_tab() {
        let out = render_layout(&research_spec());
        assert_eq!(out.matches("tab name=").count(), 2);
    }

    #[test]
    fn render_layout_quotes_tab_name() {
        let out = render_layout(&research_spec());
        assert!(out.contains("tab name=\"Research\""));
        assert!(out.contains("tab name=\"Sources\""));
    }

    #[test]
    fn render_layout_renders_focus_true_only_when_set() {
        let out = render_layout(&research_spec());
        assert!(out.contains("tab name=\"Research\" focus=true"));
        assert!(!out.contains("tab name=\"Sources\" focus=true"));
    }

    #[test]
    fn render_layout_driver_pane_has_command() {
        let out = render_layout(&research_spec());
        assert!(out.contains("pane name=\"driver-1\" size=\"60%\" cwd=\"~/claude-code-workspace\" command=\"claude\""));
    }

    #[test]
    fn render_layout_shell_pane_without_size_omits_size_attr() {
        let spec = testing_spec();
        let out = render_layout(&spec);
        assert!(
            out.contains("pane name=\"driver-1\" cwd=\"~/claude-code-workspace\" command=\"bash\"")
        );
    }

    #[test]
    fn render_layout_witness_pane_with_modules_nests_plugin_block() {
        let out = render_layout(&research_spec());
        assert!(out.contains(
            "pane name=\"witness-2\" size=\"20%\" {\n            plugin location=\"file:~/.config/zellij/plugins/habitat-plugin.wasm\" {\n                modules \"loom_core\"\n            }\n        }\n"
        ));
    }

    #[test]
    fn render_layout_witness_pane_without_modules_has_no_modules_child() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"cockpit"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(!out.contains("modules"));
        assert!(out.contains(
            "plugin location=\"file:~/.config/zellij/plugins/cockpit.wasm\"\n        }\n"
        ));
    }

    #[test]
    fn render_layout_witness_pane_without_plugin_renders_flat_line() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"witness"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(out.contains("pane name=\"witness-1\"\n"));
        assert!(!out.contains("plugin location"));
    }

    #[test]
    fn render_layout_pane_names_are_role_and_one_based_index() {
        let out = render_layout(&research_spec());
        assert!(out.contains("driver-1"));
        assert!(out.contains("witness-2"));
        assert!(out.contains("shell-3"));
        assert!(out.contains("tool-1"));
    }

    #[test]
    fn render_layout_duplicate_roles_in_one_tab_get_distinct_names() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"},{"role":"shell","command":"nvim"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(out.contains("pane name=\"shell-1\""));
        assert!(out.contains("pane name=\"shell-2\""));
    }

    #[test]
    fn render_layout_empty_tabs_produces_empty_layout_block() {
        let json =
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},"tabs":[]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(out.contains("layout {\n}\n"));
    }

    #[test]
    fn render_layout_escapes_hostile_tab_name() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"evil\" }} pane{{","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(out.contains("\\\""));
        assert!(out.contains("\\u{007B}"));
        assert!(kdl_structurally_sane(&out));
    }

    #[test]
    fn render_layout_escapes_hostile_cwd() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","cwd":"~/x\"\n} evil {"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(kdl_structurally_sane(&out));
    }

    #[test]
    fn render_layout_is_deterministic() {
        let spec = research_spec();
        assert_eq!(render_layout(&spec), render_layout(&spec));
    }

    #[test]
    fn render_layout_is_structurally_sane_for_the_research_fixture() {
        assert!(kdl_structurally_sane(&render_layout(&research_spec())));
    }

    #[test]
    fn render_layout_is_structurally_sane_for_the_testing_fixture() {
        assert!(kdl_structurally_sane(&render_layout(&testing_spec())));
    }

    // ==================================================================
    // golden-file tests (byte-exact against tests/golden/*.kdl)
    // ==================================================================

    #[test]
    fn render_layout_matches_golden_research_fixture() {
        let golden = include_str!("../tests/golden/valid-research.kdl");
        assert_eq!(render_layout(&research_spec()), golden);
    }

    #[test]
    fn render_layout_matches_golden_testing_fixture() {
        let golden = include_str!("../tests/golden/valid-testing.kdl");
        assert_eq!(render_layout(&testing_spec()), golden);
    }

    // ==================================================================
    // structural sanity checker — self-tests
    // ==================================================================

    #[test]
    fn structural_checker_accepts_balanced_text() {
        assert!(kdl_structurally_sane(
            "layout {\n    tab name=\"x\" {\n    }\n}\n"
        ));
    }

    #[test]
    fn structural_checker_rejects_unbalanced_open_brace() {
        assert!(!kdl_structurally_sane("layout {\n    tab {\n"));
    }

    #[test]
    fn structural_checker_rejects_unbalanced_close_brace() {
        assert!(!kdl_structurally_sane("layout }\n"));
    }

    #[test]
    fn structural_checker_rejects_raw_newline_inside_quotes() {
        assert!(!kdl_structurally_sane("pane name=\"a\nb\"\n"));
    }

    #[test]
    fn structural_checker_accepts_escaped_quote_inside_string() {
        assert!(kdl_structurally_sane("pane name=\"a\\\"b\" {\n}\n"));
    }

    #[test]
    fn structural_checker_rejects_unterminated_string() {
        assert!(!kdl_structurally_sane("pane name=\"unterminated"));
    }

    #[test]
    fn structural_checker_ignores_braces_inside_quoted_strings() {
        assert!(kdl_structurally_sane("pane name=\"{{{\" {\n}\n"));
    }

    // ==================================================================
    // injection tests — hostile end-to-end specs stay structurally sane
    // ==================================================================

    #[test]
    fn injection_quotes_do_not_corrupt_layout() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T\"","panes":[{"role":"shell","command":"bash","cwd":"a\"b"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert!(kdl_structurally_sane(&render_layout(&spec)));
    }

    #[test]
    fn injection_newlines_do_not_corrupt_layout() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T\nnext line { }","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert!(kdl_structurally_sane(&render_layout(&spec)));
    }

    #[test]
    fn injection_dollar_brace_does_not_corrupt_layout() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","cwd":"${HOME}/../../etc"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert!(kdl_structurally_sane(&render_layout(&spec)));
    }

    #[test]
    fn injection_backticks_do_not_corrupt_layout() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","cwd":"`rm -rf /`"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert!(kdl_structurally_sane(&render_layout(&spec)));
    }

    #[test]
    fn injection_braces_do_not_corrupt_layout() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"p","modules":"a}} tab name={{evil"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert!(kdl_structurally_sane(&render_layout(&spec)));
    }

    #[test]
    fn injection_kdl_comment_tokens_do_not_corrupt_layout() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T // comment /* block */","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert!(kdl_structurally_sane(&render_layout(&spec)));
    }

    #[test]
    fn injection_combined_multi_field_hostile_spec_stays_sane() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[
              {"name":"T1\"\n{}`$", "panes":[
                {"role":"driver","command":"claude","cwd":"\\evil\"{\n}"},
                {"role":"witness","plugin":"p\"}{","modules":"m\n\\}{"}
              ]}
            ]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(kdl_structurally_sane(&out));
        assert!(!out.contains("\n\n\n")); // no run-away structure from a raw embedded newline
    }

    #[test]
    fn injection_escaped_content_still_contains_original_semantic_payload_escaped() {
        // the hostile bytes reach the document (nothing is silently dropped) —
        // they just arrive escaped rather than structurally live.
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","cwd":"secret{value}"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_layout(&spec);
        assert!(out.contains("secret"));
        assert!(out.contains("value"));
        assert!(!out.contains("secret{value}"));
    }

    // ==================================================================
    // render_runbook
    // ==================================================================

    #[test]
    fn render_runbook_includes_node_id_header() {
        let out = render_runbook(&research_spec());
        assert!(out.starts_with("# RUNBOOK — ai-research@3\n"));
    }

    #[test]
    fn render_runbook_includes_launch_command() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("zellij action new-tab --layout habfact-out/ai-research@3/layout.kdl"));
    }

    #[test]
    fn render_runbook_includes_dump_screen_verification() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("zellij action dump-screen"));
    }

    #[test]
    fn render_runbook_lists_every_tab() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("- Research\n"));
        assert!(out.contains("- Sources\n"));
    }

    #[test]
    fn render_runbook_includes_bound_runbooks_when_present() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("## Bound runbooks"));
        assert!(out.contains("ai_docs/plugin-plans/RUNBOOK_TRIAD_S1009146.md"));
    }

    #[test]
    fn render_runbook_omits_bound_runbooks_section_when_absent() {
        let out = render_runbook(&testing_spec());
        assert!(!out.contains("## Bound runbooks"));
    }

    #[test]
    fn render_runbook_includes_memory_recall_bootstraps() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("## Memory bootstraps"));
        assert!(out.contains("hmem recall \"active work\""));
    }

    #[test]
    fn render_runbook_includes_kv_watch_bootstraps() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("atuin kv get factory.authorize.plugin-triad"));
    }

    #[test]
    fn render_runbook_omits_memory_section_when_absent() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_runbook(&spec);
        assert!(!out.contains("## Memory bootstraps"));
    }

    #[test]
    fn render_runbook_includes_teardown_section() {
        let out = render_runbook(&research_spec());
        assert!(out.contains("## Teardown"));
    }

    // ==================================================================
    // md_escape
    // ==================================================================

    #[test]
    fn md_escape_passes_through_plain_text() {
        assert_eq!(md_escape("ai-research"), "ai-research");
    }

    #[test]
    fn md_escape_neutralizes_newline() {
        let out = md_escape("a\nb");
        assert!(!out.contains('\n'));
        assert!(out.contains('\u{FFFD}'));
    }

    #[test]
    fn md_escape_neutralizes_control_characters() {
        let out = md_escape("a\u{0007}b");
        assert!(!out.contains('\u{0007}'));
        assert!(out.contains('\u{FFFD}'));
    }

    #[test]
    fn md_escape_neutralizes_del() {
        let out = md_escape("a\u{007F}b");
        assert!(!out.contains('\u{007F}'));
    }

    #[test]
    fn md_escape_neutralizes_backtick() {
        assert_eq!(md_escape("a`b"), "a'b");
    }

    #[test]
    fn md_escape_breaks_up_a_backtick_fence() {
        let out = md_escape("```rm -rf /");
        assert!(!out.contains("```"));
    }

    #[test]
    fn md_escape_escapes_leading_hash() {
        let out = md_escape("# evil heading");
        assert!(out.starts_with("\\#"));
    }

    #[test]
    fn md_escape_escapes_leading_dash() {
        let out = md_escape("- evil item");
        assert!(out.starts_with("\\-"));
    }

    #[test]
    fn md_escape_does_not_escape_interior_hash_or_dash() {
        assert_eq!(md_escape("x#y-z"), "x#y-z");
    }

    #[test]
    fn md_escape_empty_string_is_empty() {
        assert_eq!(md_escape(""), "");
    }

    // ==================================================================
    // render_runbook — injection defense (F-4)
    // ==================================================================

    #[test]
    fn render_runbook_neutralizes_newline_injection_in_tab_name() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"evil\n# Injected Heading","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_runbook(&spec);
        assert!(!out.contains("evil\n# Injected Heading"));
        assert!(!out.contains("\n# Injected Heading"));
    }

    #[test]
    fn render_runbook_neutralizes_backtick_fence_injection_in_memory_recall() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "memory":{"recall":["```\nrm -rf /\n```"]}}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_runbook(&spec);
        assert!(!out.contains("```\nrm"));
        assert!(!out.contains("rm -rf /\n```"));
    }

    #[test]
    fn render_runbook_neutralizes_control_characters_in_bound_runbook_path() {
        let json = "{\"habitat\":{\"name\":\"x\",\"type\":\"coding\",\"version\":1,\"description\":\"d\"},\
            \"tabs\":[{\"name\":\"T\",\"panes\":[{\"role\":\"shell\",\"command\":\"bash\"}]}],\
            \"runbooks\":{\"bind\":[\"a\\u0007b\"]}}";
        let spec = from_json_str(json).expect("must parse");
        let out = render_runbook(&spec);
        assert!(!out.contains('\u{0007}'));
    }

    #[test]
    fn render_runbook_escapes_leading_hash_in_tab_name() {
        let json = r##"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"# fake heading","panes":[{"role":"shell","command":"bash"}]}]}"##;
        let spec = from_json_str(json).expect("must parse");
        let out = render_runbook(&spec);
        assert!(out.contains("- \\# fake heading"));
    }

    #[test]
    fn render_runbook_neutralizes_control_characters_in_memory_kv_watch_key() {
        let json = "{\"habitat\":{\"name\":\"x\",\"type\":\"coding\",\"version\":1,\"description\":\"d\"},\
            \"tabs\":[{\"name\":\"T\",\"panes\":[{\"role\":\"shell\",\"command\":\"bash\"}]}],\
            \"memory\":{\"kv_watch\":[\"evil\\u001bkey\"]}}";
        let spec = from_json_str(json).expect("must parse");
        let out = render_runbook(&spec);
        assert!(!out.contains('\u{001b}'));
    }

    // ==================================================================
    // render_seatmap
    // ==================================================================

    #[test]
    fn render_seatmap_habitat_id_is_name_at_version() {
        let sm = render_seatmap(&research_spec());
        assert_eq!(sm.habitat, "ai-research@3");
    }

    #[test]
    fn render_seatmap_seats_are_verbatim() {
        let sm = render_seatmap(&research_spec());
        assert_eq!(sm.seats.len(), 1);
        assert_eq!(sm.seats[0].pane, "Research/driver");
        assert_eq!(sm.seats[0].genome, "archon-7");
    }

    #[test]
    fn render_seatmap_seats_empty_when_personas_absent() {
        let with_personas = render_seatmap(&testing_spec());
        assert_eq!(with_personas.seats.len(), 1); // sanity: testing_spec has its own seat

        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let without_personas = render_seatmap(&spec);
        assert!(without_personas.seats.is_empty());
    }

    #[test]
    fn render_seatmap_panes_count_matches_spec() {
        let sm = render_seatmap(&research_spec());
        assert_eq!(sm.panes.len(), 4); // 3 in Research + 1 in Sources
    }

    #[test]
    fn render_seatmap_pane_kdl_names_match_layout_names() {
        let sm = render_seatmap(&research_spec());
        let names: Vec<&str> = sm.panes.iter().map(|p| p.kdl_name.as_str()).collect();
        assert_eq!(names, vec!["driver-1", "witness-2", "shell-3", "tool-1"]);
    }

    #[test]
    fn render_seatmap_pane_tab_field_matches_owning_tab() {
        let sm = render_seatmap(&research_spec());
        assert_eq!(sm.panes[0].tab, "Research");
        assert_eq!(sm.panes[3].tab, "Sources");
    }

    #[test]
    fn render_seatmap_pane_role_field_is_catalog_string() {
        let sm = render_seatmap(&research_spec());
        assert_eq!(sm.panes[1].role, "witness");
    }

    #[test]
    fn render_seatmap_serializes_to_json() {
        let sm = render_seatmap(&research_spec());
        let json = serde_json::to_string(&sm).expect("must serialize");
        assert!(json.contains("\"habitat\":\"ai-research@3\""));
    }

    // ==================================================================
    // render_devenv_fragment
    // ==================================================================

    #[test]
    fn render_devenv_fragment_always_has_banner() {
        let out = render_devenv_fragment(&research_spec()).expect("must render");
        assert!(out.contains("PROPOSAL — NEVER auto-applied"));
    }

    #[test]
    fn render_devenv_fragment_empty_propose_still_has_banner_only() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"propose":[]}}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_devenv_fragment(&spec).expect("must render");
        assert!(out.contains("no service proposals"));
        assert!(!out.contains("[[proposal]]"));
    }

    #[test]
    fn render_devenv_fragment_absent_services_still_has_banner_only() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_devenv_fragment(&spec).expect("must render");
        assert!(out.contains("PROPOSAL"));
    }

    #[test]
    fn render_devenv_fragment_renders_each_proposal() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"propose":["wfe-companion","lcm-satellite"]}}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_devenv_fragment(&spec).expect("must render");
        assert!(out.contains("wfe-companion"));
        assert!(out.contains("lcm-satellite"));
        assert!(out.contains("[[proposal]]"));
    }

    #[test]
    fn render_devenv_fragment_hostile_proposal_name_round_trips_as_toml() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"propose":["evil\" ]]\nname = \"hijacked"]}}"#;
        let spec = from_json_str(json).expect("must parse");
        let out = render_devenv_fragment(&spec).expect("must render");
        // strip the leading banner (comment lines) before parsing as TOML
        let body: String = out
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: toml::Value = toml::from_str(&body).expect("must remain valid TOML");
        let proposals = parsed
            .get("proposal")
            .and_then(toml::Value::as_array)
            .expect("proposal array present");
        assert_eq!(proposals.len(), 1);
    }

    #[test]
    fn render_devenv_fragment_is_deterministic() {
        let spec = research_spec();
        assert_eq!(
            render_devenv_fragment(&spec).expect("ok"),
            render_devenv_fragment(&spec).expect("ok")
        );
    }

    // ==================================================================
    // sha256_hex — NIST test vectors + basic properties
    // ==================================================================

    #[test]
    fn sha256_hex_of_empty_string_matches_nist_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_hex_of_abc_matches_nist_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_hex_of_multi_block_message_matches_known_vector() {
        // 56-byte message — spans the SHA-256 padding boundary into a
        // second 64-byte block; exercises the multi-chunk path.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_hex_is_deterministic() {
        assert_eq!(sha256_hex(b"habfact"), sha256_hex(b"habfact"));
    }

    #[test]
    fn sha256_hex_differs_for_different_input() {
        assert_ne!(sha256_hex(b"a"), sha256_hex(b"b"));
    }

    #[test]
    fn sha256_hex_is_64_hex_chars() {
        let hash = sha256_hex(b"anything");
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    // ==================================================================
    // emit() — end-to-end, tempdir-based
    // ==================================================================

    #[test]
    fn emit_creates_out_dir_named_name_at_version() {
        let tmp = TempDir::new("outdir");
        let report = emit(&research_spec(), tmp.path()).expect("emit must succeed");
        assert_eq!(report.out_dir, tmp.path().join("ai-research@3"));
        assert!(report.out_dir.is_dir());
    }

    #[test]
    fn emit_writes_all_five_files() {
        let tmp = TempDir::new("fivefiles");
        let report = emit(&research_spec(), tmp.path()).expect("emit must succeed");
        for name in [
            "layout.kdl",
            "RUNBOOK.md",
            "seatmap.json",
            "devenv-fragment.toml",
            "receipt.json",
        ] {
            assert!(report.out_dir.join(name).is_file(), "missing {name}");
        }
    }

    #[test]
    fn emit_receipt_files_map_has_exactly_four_entries() {
        let tmp = TempDir::new("fourentries");
        let report = emit(&research_spec(), tmp.path()).expect("emit must succeed");
        assert_eq!(report.files.len(), 4);
        assert!(report.files.contains_key("layout.kdl"));
        assert!(report.files.contains_key("RUNBOOK.md"));
        assert!(report.files.contains_key("seatmap.json"));
        assert!(report.files.contains_key("devenv-fragment.toml"));
    }

    #[test]
    fn emit_receipt_hashes_match_actual_file_content() {
        let tmp = TempDir::new("hashmatch");
        let report = emit(&research_spec(), tmp.path()).expect("emit must succeed");
        for (name, expected_sha) in &report.files {
            let content = std::fs::read(report.out_dir.join(name)).expect("read written file");
            assert_eq!(
                &sha256_hex(&content),
                expected_sha,
                "hash mismatch for {name}"
            );
        }
    }

    #[test]
    fn emit_spec_sha_matches_independent_computation() {
        let spec = research_spec();
        let tmp = TempDir::new("specsha");
        let report = emit(&spec, tmp.path()).expect("emit must succeed");
        let expected = sha256_hex(&serde_json::to_vec(&spec).expect("serialize"));
        assert_eq!(report.spec_sha, expected);
    }

    #[test]
    fn emit_receipt_json_parses_and_matches_report() {
        let tmp = TempDir::new("receiptparse");
        let report = emit(&research_spec(), tmp.path()).expect("emit must succeed");
        let text =
            std::fs::read_to_string(report.out_dir.join("receipt.json")).expect("read receipt");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
        assert_eq!(value["spec_sha"], report.spec_sha);
        assert!(value["emitted_at"].as_u64().is_some());
    }

    #[test]
    fn emit_is_content_idempotent_across_two_calls() {
        let spec = research_spec();
        let tmp1 = TempDir::new("idem1");
        let tmp2 = TempDir::new("idem2");
        let r1 = emit(&spec, tmp1.path()).expect("emit 1");
        let r2 = emit(&spec, tmp2.path()).expect("emit 2");
        assert_eq!(r1.spec_sha, r2.spec_sha);
        assert_eq!(r1.files, r2.files);
        let layout1 = std::fs::read_to_string(r1.out_dir.join("layout.kdl")).expect("read");
        let layout2 = std::fs::read_to_string(r2.out_dir.join("layout.kdl")).expect("read");
        assert_eq!(layout1, layout2);
    }

    #[test]
    fn emit_creates_nested_out_root_that_does_not_yet_exist() {
        let tmp = TempDir::new("nested");
        let out_root = tmp.path().join("a/b/c");
        assert!(!out_root.exists());
        let report = emit(&testing_spec(), &out_root).expect("emit must succeed");
        assert!(report.out_dir.is_dir());
    }

    #[test]
    fn emit_tampered_file_is_detected_by_recomputed_sha() {
        let tmp = TempDir::new("tamper");
        let report = emit(&research_spec(), tmp.path()).expect("emit must succeed");
        let layout_path = report.out_dir.join("layout.kdl");
        std::fs::write(&layout_path, "// tampered content\n").expect("tamper the file");
        let recorded_sha = report
            .files
            .get("layout.kdl")
            .expect("recorded hash present");
        let actual_content = std::fs::read(&layout_path).expect("read tampered file");
        let actual_sha = sha256_hex(&actual_content);
        assert_ne!(
            &actual_sha, recorded_sha,
            "tamper must be detectable via sha mismatch"
        );
    }

    #[test]
    fn emit_different_specs_produce_different_spec_sha() {
        let tmp = TempDir::new("diffshas");
        let r1 = emit(&research_spec(), tmp.path()).expect("emit 1");
        let r2 = emit(&testing_spec(), tmp.path()).expect("emit 2");
        assert_ne!(r1.spec_sha, r2.spec_sha);
    }

    #[test]
    fn emit_devenv_fragment_content_reflects_propose_list() {
        let tmp = TempDir::new("devenvcontent");
        let json = r#"{"habitat":{"name":"proposer","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"propose":["a-service"]}}"#;
        let spec = from_json_str(json).expect("must parse");
        let report = emit(&spec, tmp.path()).expect("emit must succeed");
        let content =
            std::fs::read_to_string(report.out_dir.join("devenv-fragment.toml")).expect("read");
        assert!(content.contains("a-service"));
    }

    // ==================================================================
    // verify_written — the read-back law's own unit (F-2, mutation-kill)
    // ==================================================================
    //
    // `write_and_verify` (used by every `emit()` file write) delegates its
    // actual read-back check to `verify_written`. These tests exercise
    // that check directly: a mutant that disables the comparison inside
    // `verify_written` (e.g. always returning `Ok(())`) is killed by
    // `verify_written_errs_on_wrong_expected_sha` and
    // `verify_written_errs_when_file_tampered_after_write` below — both
    // require an `Err` where the disabled check would silently return
    // `Ok`.

    #[test]
    fn verify_written_ok_on_matching_sha() {
        let tmp = TempDir::new("verify-ok");
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, "hello").expect("write fixture");
        let sha = sha256_hex(b"hello");
        assert!(verify_written(&path, &sha).is_ok());
    }

    #[test]
    fn verify_written_errs_on_wrong_expected_sha() {
        let tmp = TempDir::new("verify-wrong-sha");
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, "hello").expect("write fixture");
        let wrong_sha = sha256_hex(b"not-hello-at-all");
        let result = verify_written(&path, &wrong_sha);
        assert!(
            matches!(result, Err(EmitError::ReadBack { .. })),
            "a wrong expected sha must be refused, not silently accepted"
        );
    }

    #[test]
    fn verify_written_errs_when_file_tampered_after_write() {
        let tmp = TempDir::new("verify-tampered");
        let path = tmp.path().join("f.txt");
        std::fs::write(&path, "hello").expect("write fixture");
        let sha_at_write_time = sha256_hex(b"hello");
        std::fs::write(&path, "tampered content").expect("tamper the file");
        let result = verify_written(&path, &sha_at_write_time);
        assert!(matches!(result, Err(EmitError::ReadBack { .. })));
    }

    #[test]
    fn verify_written_errs_on_unreadable_path() {
        let missing = std::env::temp_dir().join("habfact-m3-verify-does-not-exist-xyz");
        let result = verify_written(&missing, "irrelevant");
        assert!(matches!(result, Err(EmitError::Io { .. })));
    }

    // ==================================================================
    // emit() — fail-closed identity guard (F-5)
    // ==================================================================

    #[test]
    fn emit_refuses_hostile_name_directly() {
        // "../escape" is JSON/TOML-legal (m1's grammar has no opinion on
        // it) but fails `is_kebab` — `emit` must refuse it itself rather
        // than trusting a caller to have already run `validate_shape`.
        let tmp = TempDir::new("emit-hostile-name");
        let spec = minimal_spec("../escape");
        let result = emit(&spec, tmp.path());
        assert!(matches!(result, Err(EmitError::InvalidIdentity { .. })));
        assert!(
            !tmp.path().join("../escape@1").exists(),
            "a refused identity must never reach the filesystem"
        );
    }

    #[test]
    fn emit_refuses_version_below_lineage_floor() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":0,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        let tmp = TempDir::new("emit-bad-version");
        let result = emit(&spec, tmp.path());
        assert!(matches!(result, Err(EmitError::InvalidIdentity { .. })));
    }

    #[test]
    fn emit_accepts_a_valid_kebab_name_and_version() {
        let tmp = TempDir::new("emit-valid-identity");
        let result = emit(&minimal_spec("valid-name"), tmp.path());
        assert!(result.is_ok());
    }

    // ==================================================================
    // diff()
    // ==================================================================

    #[test]
    fn diff_identical_specs_is_empty() {
        let spec = research_spec();
        assert!(diff(&spec, &spec).is_empty());
    }

    #[test]
    fn diff_detects_added_tab() {
        let a = minimal_spec("x");
        let b = research_spec();
        let rows = diff(&a, &b);
        assert!(rows.iter().any(
            |r| r.kind == DiffKind::Added && r.target == DiffTarget::Tab("Research".to_owned())
        ));
    }

    #[test]
    fn diff_detects_removed_tab() {
        let a = research_spec();
        let b = minimal_spec("x");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| r.kind == DiffKind::Removed
                && r.target == DiffTarget::Tab("Research".to_owned())));
    }

    #[test]
    fn diff_detects_tab_focus_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","focus":true,"panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| matches!(r.target, DiffTarget::TabFocus(ref t) if t == "T")));
    }

    #[test]
    fn diff_detects_pane_command_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"nvim"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        let row = rows
            .iter()
            .find(|r| matches!(r.target, DiffTarget::Pane(_, 0, "command")))
            .expect("command-change row present");
        assert_eq!(row.before.as_deref(), Some("bash"));
        assert_eq!(row.after.as_deref(), Some("nvim"));
    }

    #[test]
    fn diff_detects_pane_added() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"},{"role":"tool","command":"yazi"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| r.kind == DiffKind::Added && matches!(r.target, DiffTarget::Pane(_, 1, "*"))));
    }

    #[test]
    fn diff_detects_pane_removed() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"},{"role":"tool","command":"yazi"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows.iter().any(
            |r| r.kind == DiffKind::Removed && matches!(r.target, DiffTarget::Pane(_, 1, "*"))
        ));
    }

    #[test]
    fn diff_detects_pane_size_and_cwd_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","size":"50%","cwd":"~/a"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","size":"70%","cwd":"~/b"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| matches!(r.target, DiffTarget::Pane(_, 0, "size"))));
        assert!(rows
            .iter()
            .any(|r| matches!(r.target, DiffTarget::Pane(_, 0, "cwd"))));
    }

    #[test]
    fn diff_detects_pane_role_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"tool","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"driver","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| matches!(r.target, DiffTarget::Pane(_, 0, "role"))));
    }

    #[test]
    fn diff_detects_services_require_added_and_removed() {
        let rows = diff(&research_spec(), &testing_spec());
        assert!(rows.iter().any(|r| r.kind == DiffKind::Removed
            && r.target == DiffTarget::ServiceRequire("8142:wfe".to_owned())));
        assert!(rows.iter().any(|r| r.kind == DiffKind::Added
            && r.target == DiffTarget::ServiceRequire("8201:tierwright".to_owned())));
    }

    #[test]
    fn diff_detects_services_propose_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"propose":["a"]}}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"propose":["b"]}}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows.iter().any(|r| r.kind == DiffKind::Removed
            && r.target == DiffTarget::ServicePropose("a".to_owned())));
        assert!(rows
            .iter()
            .any(|r| r.kind == DiffKind::Added
                && r.target == DiffTarget::ServicePropose("b".to_owned())));
    }

    #[test]
    fn diff_detects_seat_added_removed_changed() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "personas":{"seats":[{"pane":"T/shell","genome":"g1"},{"pane":"Old/shell","genome":"gx"}]}}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "personas":{"seats":[{"pane":"T/shell","genome":"g2"},{"pane":"New/shell","genome":"gy"}]}}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| r.kind == DiffKind::Changed
                && r.target == DiffTarget::Seat("T/shell".to_owned())));
        assert!(rows
            .iter()
            .any(|r| r.kind == DiffKind::Removed
                && r.target == DiffTarget::Seat("Old/shell".to_owned())));
        assert!(rows
            .iter()
            .any(|r| r.kind == DiffKind::Added
                && r.target == DiffTarget::Seat("New/shell".to_owned())));
    }

    #[test]
    fn diff_detects_habitat_version_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":2,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        let row = rows
            .iter()
            .find(|r| r.target == DiffTarget::Habitat("version"))
            .expect("version change row");
        assert_eq!(row.before.as_deref(), Some("1"));
        assert_eq!(row.after.as_deref(), Some("2"));
    }

    #[test]
    fn diff_detects_habitat_parent_change_none_to_some() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":2,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":2,"parent":"x@1","description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        let row = rows
            .iter()
            .find(|r| r.target == DiffTarget::Habitat("parent"))
            .expect("parent change row");
        assert_eq!(row.before, None);
        assert_eq!(row.after.as_deref(), Some("x@1"));
    }

    #[test]
    fn diff_detects_habitat_description_change() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"old"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"new"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        assert!(rows
            .iter()
            .any(|r| r.target == DiffTarget::Habitat("description")));
    }

    #[test]
    fn diff_row_display_added_has_plus_marker() {
        let a = minimal_spec("x");
        let b = research_spec();
        let rows = diff(&a, &b);
        let row = rows
            .iter()
            .find(|r| r.kind == DiffKind::Added)
            .expect("at least one Added row");
        assert!(row.to_string().starts_with('+'));
    }

    #[test]
    fn diff_row_display_removed_has_minus_marker() {
        let a = research_spec();
        let b = minimal_spec("x");
        let rows = diff(&a, &b);
        let row = rows
            .iter()
            .find(|r| r.kind == DiffKind::Removed)
            .expect("at least one Removed row");
        assert!(row.to_string().starts_with('-'));
    }

    #[test]
    fn diff_row_display_changed_has_tilde_marker_and_arrow() {
        let json_a = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let json_b = r#"{"habitat":{"name":"x","type":"coding","version":2,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let a = from_json_str(json_a).expect("parse a");
        let b = from_json_str(json_b).expect("parse b");
        let rows = diff(&a, &b);
        let row = rows
            .iter()
            .find(|r| r.target == DiffTarget::Habitat("version"))
            .expect("version row");
        let text = row.to_string();
        assert!(text.starts_with('~'));
        assert!(text.contains("->"));
    }

    #[test]
    fn diff_is_symmetric_in_which_side_reports_add_vs_remove() {
        let forward = diff(&testing_spec(), &research_spec());
        let backward = diff(&research_spec(), &testing_spec());
        let forward_added_tabs = forward.iter().filter(|r| r.kind == DiffKind::Added).count();
        let backward_removed_tabs = backward
            .iter()
            .filter(|r| r.kind == DiffKind::Removed)
            .count();
        assert_eq!(forward_added_tabs, backward_removed_tabs);
    }

    #[test]
    fn diff_error_display_mentions_path_for_io_error() {
        let err = EmitError::Io {
            path: "/nonexistent/x".to_owned(),
            detail: "boom".to_owned(),
        };
        assert!(err.to_string().contains("/nonexistent/x"));
    }

    #[test]
    fn emit_fails_cleanly_when_out_root_is_a_file_not_a_directory() {
        let tmp = TempDir::new("blockedroot");
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "not a directory").expect("write blocker file");
        let result = emit(&minimal_spec("x"), &blocker);
        assert!(result.is_err());
        if let Err(EmitError::Io { path, .. }) = result {
            assert!(path.contains("blocker"));
        } else {
            panic!("expected EmitError::Io");
        }
    }
}
