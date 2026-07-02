//! Validation law beyond serde — the semantic checks a closed struct tree
//! cannot express on its own.
//!
//! [`crate::m1_spec`] refuses anything the *grammar* forbids (unknown
//! fields, missing required fields, an enum value outside its catalog).
//! This module refuses anything the *law* forbids: pattern-shaped strings
//! (kebab names, `name@version` lineage pointers, `NN%` sizes, `port:service`
//! entries, `pane/role` seat locators), cardinality minimums (`>=1` tab,
//! `>=1` pane per tab), the role-conditional pane requirement
//! (driver ⇒ command, witness ⇒ plugin), and two referential laws that need
//! the filesystem — a seat's persona genome must resolve in
//! `PERSONA_MANIFEST.json`, a witness pane's plugin must be an installed
//! `.wasm` — plus habitat lineage acyclicity across a catalog of specs.
//!
//! No `regex` dependency: every pattern law below is a hand-rolled character
//! scan over the (small, bounded) input strings.
//!
//! # Fail-closed contract
//!
//! [`validate_shape`], [`validate_referential`], [`validate`], and
//! [`lineage_check`] all return **every** [`ValidationIssue`] they find in
//! one pass — never just the first. A caller that only checks `is_empty()`
//! still gets a fail-closed refusal; a caller that wants the itemized list
//! (the CLI's `habfact validate` contract) gets it without a second call.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::m1_spec::{HabitatSpec, PaneRole};

/// Errors produced while constructing a filesystem-backed referential
/// source ([`FsPersonaSource`] / [`FsWasmSource`]).
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    /// The path could not be read (missing, permission-denied, or not the
    /// expected kind of filesystem entry).
    #[error("failed to read '{path}': {detail}")]
    Io {
        /// The path that could not be read.
        path: String,
        /// The underlying OS error, rendered for diagnostics.
        detail: String,
    },
    /// The persona manifest's content was not the expected JSON shape.
    #[error("failed to parse persona manifest '{path}': {detail}")]
    ManifestParse {
        /// The manifest path that failed to parse.
        path: String,
        /// The underlying parser error, rendered for diagnostics.
        detail: String,
    },
}

/// A single, itemized validation-law violation.
///
/// Every variant renders a human-readable message via `Display`
/// (thiserror-generated) that names the offending field and its value —
/// [`validate`] and friends never collapse multiple violations into one
/// opaque failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationIssue {
    /// `habitat.name` is not kebab-case (`^[a-z][a-z0-9-]*$`).
    #[error("habitat.name '{name}' is not kebab-case (pattern ^[a-z][a-z0-9-]*$)")]
    NameNotKebab {
        /// The offending name.
        name: String,
    },
    /// `habitat.parent` is not `name@version` shaped.
    #[error("habitat.parent '{parent}' does not match pattern ^[a-z][a-z0-9-]*@[0-9]+$")]
    ParentShape {
        /// The offending parent pointer.
        parent: String,
    },
    /// `habitat.version` is below the lineage floor of `1`.
    #[error("habitat.version {version} must be >= 1")]
    VersionTooLow {
        /// The offending version.
        version: i64,
    },
    /// `habitat.description` is the empty string (schema `minLength: 1`).
    #[error("habitat.description must not be empty")]
    DescriptionEmpty,
    /// `tabs` is empty; at least one tab is required.
    #[error("tabs must contain at least one tab")]
    NoTabs,
    /// A tab's `name` is the empty string (schema `minLength: 1`).
    #[error("tabs[{index}].name must not be empty")]
    TabNameEmpty {
        /// Zero-based index of the offending tab.
        index: usize,
    },
    /// A tab declared zero panes.
    #[error("tab '{tab}' must contain at least one pane")]
    NoPanes {
        /// The offending tab's name.
        tab: String,
    },
    /// A pane's `size` is not `NN%` shaped (1-3 digits).
    #[error("tab '{tab}' pane size '{size}' does not match pattern ^[0-9]{{1,3}}%$")]
    SizeShape {
        /// The tab containing the offending pane.
        tab: String,
        /// The offending size string.
        size: String,
    },
    /// A pane's `plugin` name is not kebab-case.
    #[error("tab '{tab}' pane plugin '{plugin}' is not kebab-case (pattern ^[a-z][a-z0-9-]*$)")]
    PluginNameShape {
        /// The tab containing the offending pane.
        tab: String,
        /// The offending plugin name.
        plugin: String,
    },
    /// A pane's `modules` string is not `^[a-z][a-z0-9_,]*$` shaped.
    #[error("tab '{tab}' pane modules '{modules}' does not match pattern ^[a-z][a-z0-9_,]*$")]
    ModulesShape {
        /// The tab containing the offending pane.
        tab: String,
        /// The offending modules string.
        modules: String,
    },
    /// A `driver` pane declared no `command`.
    #[error("tab '{tab}' pane {index} has role 'driver' but no command")]
    DriverMissingCommand {
        /// The tab containing the offending pane.
        tab: String,
        /// Zero-based pane index within the tab.
        index: usize,
    },
    /// A `witness` pane declared no `plugin`.
    #[error("tab '{tab}' pane {index} has role 'witness' but no plugin")]
    WitnessMissingPlugin {
        /// The tab containing the offending pane.
        tab: String,
        /// Zero-based pane index within the tab.
        index: usize,
    },
    /// A `services.require` entry is not `port:service` shaped.
    #[error(
        "services.require entry '{entry}' does not match pattern ^[0-9]{{4,5}}:[a-z][a-z0-9-]*$"
    )]
    ServicePortShape {
        /// The offending entry.
        entry: String,
    },
    /// A `services.require` entry repeats a prior entry verbatim.
    #[error("services.require entry '{entry}' is a duplicate")]
    ServicePortDuplicate {
        /// The offending (repeated) entry.
        entry: String,
    },
    /// A seat's `pane` locator is not `<pane>/<role>` shaped.
    #[error("personas seat pane '{pane}' does not match pattern ^[^/]+/[a-z]+$")]
    SeatPaneShape {
        /// The offending pane locator.
        pane: String,
    },
    /// A seat's `genome` is the empty string (schema `minLength: 1`).
    #[error("personas seat '{pane}' has an empty genome")]
    SeatGenomeEmpty {
        /// The seat's pane locator (for identification, since genome itself is empty).
        pane: String,
    },
    /// A seat's `genome` does not resolve in the persona manifest.
    #[error("personas seat genome '{genome}' is unknown (not present in PERSONA_MANIFEST.json)")]
    UnknownPersona {
        /// The unresolved genome id.
        genome: String,
    },
    /// A witness pane's `plugin` is not an installed `.wasm`.
    #[error("witness plugin '{plugin}' is not installed under ~/.config/zellij/plugins/")]
    UnknownWasm {
        /// The unresolved plugin name.
        plugin: String,
    },
    /// A lineage cycle was found among a set of specs' `parent` pointers.
    #[error("lineage cycle detected: {cycle}")]
    LineageCycle {
        /// A rendered `a@1 -> a@2 -> a@1` description of the cycle.
        cycle: String,
    },
}

// ---------------------------------------------------------------------
// hand-rolled pattern-law character scans (no regex crate)
// ---------------------------------------------------------------------

/// `^[a-z][a-z0-9-]*$` — kebab-case: lowercase-letter start, then lowercase
/// letters / digits / hyphens.
#[must_use]
pub fn is_kebab(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `^[a-z][a-z0-9-]*@[0-9]+$` — a kebab name, `@`, then one or more digits.
#[must_use]
pub fn is_parent_shape(s: &str) -> bool {
    let Some((name, version)) = s.split_once('@') else {
        return false;
    };
    is_kebab(name) && !version.is_empty() && version.chars().all(|c| c.is_ascii_digit())
}

/// `^[0-9]{1,3}%$` — one to three digits followed by `%`.
#[must_use]
pub fn is_size_shape(s: &str) -> bool {
    let Some(digits) = s.strip_suffix('%') else {
        return false;
    };
    let len = digits.chars().count();
    (1..=3).contains(&len) && digits.chars().all(|c| c.is_ascii_digit())
}

/// `^[0-9]{4,5}:[a-z][a-z0-9-]*$` — a 4-5 digit port, `:`, then a kebab
/// service name.
#[must_use]
pub fn is_port_shape(s: &str) -> bool {
    let Some((port, service)) = s.split_once(':') else {
        return false;
    };
    let port_len = port.chars().count();
    (4..=5).contains(&port_len) && port.chars().all(|c| c.is_ascii_digit()) && is_kebab(service)
}

/// `^[^/]+/[a-z]+$` — a non-slash pane locator, `/`, then lowercase letters
/// only.
#[must_use]
pub fn is_seat_pane_shape(s: &str) -> bool {
    let Some((pane, role)) = s.split_once('/') else {
        return false;
    };
    !pane.is_empty() && !role.is_empty() && role.chars().all(|c| c.is_ascii_lowercase())
}

/// `^[a-z][a-z0-9_,]*$` — lowercase-letter start, then lowercase letters /
/// digits / underscores / commas.
#[must_use]
pub fn is_modules_shape(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == ',')
}

// ---------------------------------------------------------------------
// shape law (no filesystem)
// ---------------------------------------------------------------------

/// Runs every validation law that needs only the spec itself — no
/// filesystem access. Returns every violation found (fail-closed; never
/// just the first).
#[must_use]
pub fn validate_shape(spec: &HabitatSpec) -> Vec<ValidationIssue> {
    let mut issues = validate_habitat_shape(spec);
    issues.extend(validate_tabs_shape(&spec.tabs));
    if let Some(services) = &spec.services {
        issues.extend(validate_services_shape(services));
    }
    if let Some(personas) = &spec.personas {
        issues.extend(validate_personas_shape(personas));
    }
    issues
}

/// Shape law for the `[habitat]` block: kebab name, parent pointer shape,
/// lineage floor, non-empty description.
fn validate_habitat_shape(spec: &HabitatSpec) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();

    if !is_kebab(&spec.habitat.name) {
        issues.push(ValidationIssue::NameNotKebab {
            name: spec.habitat.name.clone(),
        });
    }
    if let Some(parent) = &spec.habitat.parent {
        if !is_parent_shape(parent) {
            issues.push(ValidationIssue::ParentShape {
                parent: parent.clone(),
            });
        }
    }
    if spec.habitat.version < 1 {
        issues.push(ValidationIssue::VersionTooLow {
            version: spec.habitat.version,
        });
    }
    if spec.habitat.description.is_empty() {
        issues.push(ValidationIssue::DescriptionEmpty);
    }

    issues
}

/// Shape law for `tabs`: cardinality (`>=1` tab, `>=1` pane per tab),
/// non-empty tab names, per-pane pattern law, and the role-conditional
/// pane requirement.
fn validate_tabs_shape(tabs: &[crate::m1_spec::Tab]) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();

    if tabs.is_empty() {
        issues.push(ValidationIssue::NoTabs);
    }

    for (tab_index, tab) in tabs.iter().enumerate() {
        if tab.name.is_empty() {
            issues.push(ValidationIssue::TabNameEmpty { index: tab_index });
        }
        if tab.panes.is_empty() {
            issues.push(ValidationIssue::NoPanes {
                tab: tab.name.clone(),
            });
        }
        issues.extend(validate_panes_shape(&tab.name, &tab.panes));
    }

    issues
}

/// Shape law for one tab's panes: size / plugin-name / modules pattern
/// law, and the role-conditional requirement (driver ⇒ command,
/// witness ⇒ plugin).
fn validate_panes_shape(tab_name: &str, panes: &[crate::m1_spec::Pane]) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();

    for (pane_index, pane) in panes.iter().enumerate() {
        if let Some(size) = &pane.size {
            if !is_size_shape(size) {
                issues.push(ValidationIssue::SizeShape {
                    tab: tab_name.to_owned(),
                    size: size.clone(),
                });
            }
        }
        if let Some(plugin) = &pane.plugin {
            if !is_kebab(plugin) {
                issues.push(ValidationIssue::PluginNameShape {
                    tab: tab_name.to_owned(),
                    plugin: plugin.clone(),
                });
            }
        }
        if let Some(modules) = &pane.modules {
            if !is_modules_shape(modules) {
                issues.push(ValidationIssue::ModulesShape {
                    tab: tab_name.to_owned(),
                    modules: modules.clone(),
                });
            }
        }
        match pane.role {
            PaneRole::Driver if pane.command.is_none() => {
                issues.push(ValidationIssue::DriverMissingCommand {
                    tab: tab_name.to_owned(),
                    index: pane_index,
                });
            }
            PaneRole::Witness if pane.plugin.is_none() => {
                issues.push(ValidationIssue::WitnessMissingPlugin {
                    tab: tab_name.to_owned(),
                    index: pane_index,
                });
            }
            PaneRole::Driver | PaneRole::Witness | PaneRole::Tool | PaneRole::Shell => {}
        }
    }

    issues
}

/// Shape law for `[services]`: `require` entries are `port:service` shaped
/// and unique.
fn validate_services_shape(services: &crate::m1_spec::Services) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    if let Some(require) = &services.require {
        let mut seen = HashSet::new();
        for entry in require {
            if !is_port_shape(entry) {
                issues.push(ValidationIssue::ServicePortShape {
                    entry: entry.clone(),
                });
            }
            if !seen.insert(entry.clone()) {
                issues.push(ValidationIssue::ServicePortDuplicate {
                    entry: entry.clone(),
                });
            }
        }
    }
    issues
}

/// Shape law for `[personas]`: seat pane locator shape and non-empty
/// genome.
fn validate_personas_shape(personas: &crate::m1_spec::Personas) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    if let Some(seats) = &personas.seats {
        for seat in seats {
            if !is_seat_pane_shape(&seat.pane) {
                issues.push(ValidationIssue::SeatPaneShape {
                    pane: seat.pane.clone(),
                });
            }
            if seat.genome.is_empty() {
                issues.push(ValidationIssue::SeatGenomeEmpty {
                    pane: seat.pane.clone(),
                });
            }
        }
    }
    issues
}

// ---------------------------------------------------------------------
// referential law (needs the filesystem, behind injectable traits)
// ---------------------------------------------------------------------

/// An injectable source of known persona genome ids.
///
/// Production code uses [`FsPersonaSource`] (reads
/// `loom-dependencies/personas/PERSONA_MANIFEST.json`); tests inject a fake.
pub trait PersonaSource {
    /// Returns `true` if `genome` is a known persona id.
    fn has_persona(&self, genome: &str) -> bool;
}

/// An injectable source of installed Zellij plugin `.wasm` base-names.
///
/// Production code uses [`FsWasmSource`] (lists
/// `~/.config/zellij/plugins/*.wasm`); tests inject a fake.
pub trait WasmSource {
    /// Returns `true` if `plugin` (the file stem, no `.wasm` extension) is
    /// installed.
    fn has_wasm(&self, plugin: &str) -> bool;
}

/// Runs the two referential laws that need the filesystem: every seat
/// genome must resolve via `personas`, and every witness pane's plugin
/// must resolve via `wasm`. Returns every violation found (fail-closed).
#[must_use]
pub fn validate_referential(
    spec: &HabitatSpec,
    personas: &dyn PersonaSource,
    wasm: &dyn WasmSource,
) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();

    if let Some(p) = &spec.personas {
        if let Some(seats) = &p.seats {
            for seat in seats {
                if !seat.genome.is_empty() && !personas.has_persona(&seat.genome) {
                    issues.push(ValidationIssue::UnknownPersona {
                        genome: seat.genome.clone(),
                    });
                }
            }
        }
    }

    for tab in &spec.tabs {
        for pane in &tab.panes {
            if pane.role == PaneRole::Witness {
                if let Some(plugin) = &pane.plugin {
                    if !wasm.has_wasm(plugin) {
                        issues.push(ValidationIssue::UnknownWasm {
                            plugin: plugin.clone(),
                        });
                    }
                }
            }
        }
    }

    issues
}

/// Runs every validation law — shape and referential — and returns every
/// violation found in one pass (fail-closed: never just the first).
#[must_use]
pub fn validate(
    spec: &HabitatSpec,
    personas: &dyn PersonaSource,
    wasm: &dyn WasmSource,
) -> Vec<ValidationIssue> {
    let mut issues = validate_shape(spec);
    issues.extend(validate_referential(spec, personas, wasm));
    issues
}

/// A filesystem-backed [`PersonaSource`] loaded from a
/// `PERSONA_MANIFEST.json` document (`{"personas":[{"id": "..."}, ...]}`).
#[derive(Debug, Clone, Default)]
pub struct FsPersonaSource {
    ids: HashSet<String>,
}

impl FsPersonaSource {
    /// Loads known persona genome ids from a `PERSONA_MANIFEST.json`
    /// document at `path`.
    ///
    /// A manifest with no top-level `personas` array (or entries missing a
    /// string `id`) loads as an empty set rather than erroring — an
    /// unreadable *file* is an error, an unexpected-but-parseable *shape*
    /// degrades to "no known personas" (every seat then correctly refuses
    /// as unknown).
    ///
    /// # Errors
    /// Returns [`ValidationError::Io`] if `path` cannot be read, or
    /// [`ValidationError::ManifestParse`] if its content is not valid JSON.
    pub fn load(path: &Path) -> Result<Self, ValidationError> {
        let text = std::fs::read_to_string(path).map_err(|e| ValidationError::Io {
            path: path.display().to_string(),
            detail: e.to_string(),
        })?;
        let value: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| ValidationError::ManifestParse {
                path: path.display().to_string(),
                detail: e.to_string(),
            })?;
        let ids = value
            .get("personas")
            .and_then(serde_json::Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry.get("id").and_then(serde_json::Value::as_str))
                    .map(str::to_owned)
                    .collect::<HashSet<String>>()
            })
            .unwrap_or_default();
        Ok(Self { ids })
    }

    /// Builds a source directly from a known id set (a convenience
    /// constructor for callers that already hold a parsed manifest).
    #[must_use]
    pub fn from_ids<I: IntoIterator<Item = String>>(ids: I) -> Self {
        Self {
            ids: ids.into_iter().collect(),
        }
    }
}

impl PersonaSource for FsPersonaSource {
    fn has_persona(&self, genome: &str) -> bool {
        self.ids.contains(genome)
    }
}

/// A filesystem-backed [`WasmSource`] loaded by listing `*.wasm` files in a
/// directory (e.g. `~/.config/zellij/plugins/`).
#[derive(Debug, Clone, Default)]
pub struct FsWasmSource {
    names: HashSet<String>,
}

impl FsWasmSource {
    /// Loads installed plugin base-names by listing `*.wasm` files in
    /// `dir` (extension compared case-sensitively, matching the on-disk
    /// convention observed in `~/.config/zellij/plugins/`).
    ///
    /// # Errors
    /// Returns [`ValidationError::Io`] if `dir` cannot be listed, or if any
    /// directory entry cannot be read.
    pub fn load(dir: &Path) -> Result<Self, ValidationError> {
        let entries = std::fs::read_dir(dir).map_err(|e| ValidationError::Io {
            path: dir.display().to_string(),
            detail: e.to_string(),
        })?;
        let mut names = HashSet::new();
        for entry in entries {
            let entry = entry.map_err(|e| ValidationError::Io {
                path: dir.display().to_string(),
                detail: e.to_string(),
            })?;
            let path = entry.path();
            if path.extension().and_then(std::ffi::OsStr::to_str) == Some("wasm") {
                if let Some(stem) = path.file_stem().and_then(std::ffi::OsStr::to_str) {
                    names.insert(stem.to_owned());
                }
            }
        }
        Ok(Self { names })
    }

    /// Builds a source directly from a known name set (a convenience
    /// constructor for callers that already hold a directory listing).
    #[must_use]
    pub fn from_names<I: IntoIterator<Item = String>>(names: I) -> Self {
        Self {
            names: names.into_iter().collect(),
        }
    }
}

impl WasmSource for FsWasmSource {
    fn has_wasm(&self, plugin: &str) -> bool {
        self.names.contains(plugin)
    }
}

// ---------------------------------------------------------------------
// lineage acyclicity
// ---------------------------------------------------------------------

/// Detects lineage cycles among a catalog of specs' `habitat.parent`
/// pointers.
///
/// Each spec is identified by its own `name@version` node id. A cycle is
/// any chain of `parent` pointers (including a spec naming itself as its
/// own parent) that returns to a node already visited on the same walk.
/// Returns one [`ValidationIssue::LineageCycle`] per distinct cycle found
/// (fail-closed — a catalog with two independent cycles reports both).
#[must_use]
pub fn lineage_check(specs: &[HabitatSpec]) -> Vec<ValidationIssue> {
    let mut parent_of: HashMap<String, String> = HashMap::new();
    for spec in specs {
        let node = format!("{}@{}", spec.habitat.name, spec.habitat.version);
        if let Some(parent) = &spec.habitat.parent {
            parent_of.insert(node, parent.clone());
        }
    }

    let mut issues = Vec::new();
    let mut cleared: HashSet<String> = HashSet::new();

    for start in parent_of.keys() {
        if cleared.contains(start) {
            continue;
        }
        let mut path: Vec<String> = Vec::new();
        let mut path_set: HashSet<String> = HashSet::new();
        let mut current = start.clone();
        loop {
            if !path_set.insert(current.clone()) {
                let cycle_start = path.iter().position(|n| n == &current).unwrap_or(0);
                let mut cycle_desc = path[cycle_start..].join(" -> ");
                cycle_desc.push_str(" -> ");
                cycle_desc.push_str(&current);
                issues.push(ValidationIssue::LineageCycle { cycle: cycle_desc });
                break;
            }
            path.push(current.clone());
            match parent_of.get(&current) {
                Some(parent) => current = parent.clone(),
                None => break,
            }
        }
        cleared.extend(path);
    }

    issues
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        is_kebab, is_modules_shape, is_parent_shape, is_port_shape, is_seat_pane_shape,
        is_size_shape, lineage_check, validate, validate_referential, validate_shape,
        FsPersonaSource, FsWasmSource, PersonaSource, ValidationError, ValidationIssue, WasmSource,
    };
    use crate::m1_spec::{from_json_str, from_toml_str, HabitatSpec};
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    // ---- pattern law: is_kebab ----

    #[test]
    fn kebab_accepts_single_lowercase_letter() {
        assert!(is_kebab("a"));
    }

    #[test]
    fn kebab_accepts_letters_digits_hyphens() {
        assert!(is_kebab("ai-research-2"));
    }

    #[test]
    fn kebab_rejects_empty_string() {
        assert!(!is_kebab(""));
    }

    #[test]
    fn kebab_rejects_leading_digit() {
        assert!(!is_kebab("1abc"));
    }

    #[test]
    fn kebab_rejects_leading_hyphen() {
        assert!(!is_kebab("-abc"));
    }

    #[test]
    fn kebab_rejects_uppercase() {
        assert!(!is_kebab("AbC"));
    }

    #[test]
    fn kebab_rejects_underscore() {
        assert!(!is_kebab("ai_research"));
    }

    #[test]
    fn kebab_rejects_space() {
        assert!(!is_kebab("ai research"));
    }

    #[test]
    fn kebab_rejects_trailing_hyphen_is_actually_allowed() {
        // The schema pattern ^[a-z][a-z0-9-]*$ has no "no trailing hyphen"
        // clause — a trailing hyphen is structurally permitted.
        assert!(is_kebab("ai-"));
    }

    // ---- pattern law: is_parent_shape ----

    #[test]
    fn parent_shape_accepts_name_at_version() {
        assert!(is_parent_shape("ai-research@2"));
    }

    #[test]
    fn parent_shape_accepts_multi_digit_version() {
        assert!(is_parent_shape("a@123"));
    }

    #[test]
    fn parent_shape_rejects_missing_at() {
        assert!(!is_parent_shape("ai-research2"));
    }

    #[test]
    fn parent_shape_rejects_non_kebab_name() {
        assert!(!is_parent_shape("Ai-Research@2"));
    }

    #[test]
    fn parent_shape_rejects_empty_version() {
        assert!(!is_parent_shape("ai-research@"));
    }

    #[test]
    fn parent_shape_rejects_non_numeric_version() {
        assert!(!is_parent_shape("ai-research@v2"));
    }

    #[test]
    fn parent_shape_rejects_double_at() {
        assert!(!is_parent_shape("a@1@2"));
    }

    #[test]
    fn parent_shape_rejects_bare_at_sign() {
        assert!(!is_parent_shape("@"));
    }

    // ---- pattern law: is_size_shape ----

    #[test]
    fn size_shape_accepts_one_digit() {
        assert!(is_size_shape("5%"));
    }

    #[test]
    fn size_shape_accepts_two_digits() {
        assert!(is_size_shape("60%"));
    }

    #[test]
    fn size_shape_accepts_three_digits() {
        assert!(is_size_shape("100%"));
    }

    #[test]
    fn size_shape_rejects_four_digits() {
        assert!(!is_size_shape("1000%"));
    }

    #[test]
    fn size_shape_rejects_missing_percent() {
        assert!(!is_size_shape("60"));
    }

    #[test]
    fn size_shape_rejects_empty_digits() {
        assert!(!is_size_shape("%"));
    }

    #[test]
    fn size_shape_rejects_non_digit() {
        assert!(!is_size_shape("6a%"));
    }

    #[test]
    fn size_shape_rejects_negative_sign() {
        assert!(!is_size_shape("-5%"));
    }

    // ---- pattern law: is_port_shape ----

    #[test]
    fn port_shape_accepts_four_digit_port() {
        assert!(is_port_shape("8142:wfe"));
    }

    #[test]
    fn port_shape_accepts_five_digit_port() {
        assert!(is_port_shape("10002:swarm"));
    }

    #[test]
    fn port_shape_rejects_three_digit_port() {
        assert!(!is_port_shape("814:wfe"));
    }

    #[test]
    fn port_shape_rejects_six_digit_port() {
        assert!(!is_port_shape("100020:swarm"));
    }

    #[test]
    fn port_shape_rejects_missing_colon() {
        assert!(!is_port_shape("wfe-on-8142"));
    }

    #[test]
    fn port_shape_rejects_non_kebab_service() {
        assert!(!is_port_shape("8142:WFE"));
    }

    #[test]
    fn port_shape_rejects_empty_service() {
        assert!(!is_port_shape("8142:"));
    }

    #[test]
    fn port_shape_rejects_non_digit_port() {
        assert!(!is_port_shape("814a:wfe"));
    }

    // ---- pattern law: is_seat_pane_shape ----

    #[test]
    fn seat_pane_shape_accepts_capitalized_tab_lowercase_role() {
        assert!(is_seat_pane_shape("Research/driver"));
    }

    #[test]
    fn seat_pane_shape_rejects_missing_slash() {
        assert!(!is_seat_pane_shape("Research-driver"));
    }

    #[test]
    fn seat_pane_shape_rejects_uppercase_role() {
        assert!(!is_seat_pane_shape("Research/Driver"));
    }

    #[test]
    fn seat_pane_shape_rejects_digit_in_role() {
        assert!(!is_seat_pane_shape("Research/driver2"));
    }

    #[test]
    fn seat_pane_shape_rejects_empty_pane_part() {
        assert!(!is_seat_pane_shape("/driver"));
    }

    #[test]
    fn seat_pane_shape_rejects_empty_role_part() {
        assert!(!is_seat_pane_shape("Research/"));
    }

    #[test]
    fn seat_pane_shape_rejects_extra_slash() {
        assert!(!is_seat_pane_shape("Research/driver/extra"));
    }

    // ---- pattern law: is_modules_shape ----

    #[test]
    fn modules_shape_accepts_single_word() {
        assert!(is_modules_shape("loom_core"));
    }

    #[test]
    fn modules_shape_accepts_comma_separated_list() {
        assert!(is_modules_shape("loom_core,orchestrator2"));
    }

    #[test]
    fn modules_shape_rejects_leading_digit() {
        assert!(!is_modules_shape("2loom"));
    }

    #[test]
    fn modules_shape_rejects_uppercase() {
        assert!(!is_modules_shape("Loom_Core"));
    }

    #[test]
    fn modules_shape_rejects_space() {
        assert!(!is_modules_shape("loom core"));
    }

    #[test]
    fn modules_shape_rejects_empty() {
        assert!(!is_modules_shape(""));
    }

    // ---- validate_shape: name / parent / version / description ----

    fn spec_from(json: &str) -> HabitatSpec {
        from_json_str(json).unwrap_or_else(|e| panic!("test fixture must parse: {e}"))
    }

    #[test]
    fn valid_research_fixture_has_no_shape_issues() {
        let json = r#"{"habitat":{"name":"ai-research","type":"research","version":3,"parent":"ai-research@2",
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
        let spec = spec_from(json);
        assert_eq!(validate_shape(&spec), Vec::new());
    }

    #[test]
    fn valid_testing_fixture_has_no_shape_issues() {
        let json = r#"{"habitat":{"name":"gate-arena","type":"testing","version":1,
            "description":"fleet testing habitat: gate panes plus arena dirs"},
           "tabs":[
            {"name":"Gate","focus":true,"panes":[
              {"role":"driver","command":"bash","cwd":"~/claude-code-workspace"},
              {"role":"tool","command":"bacon","cwd":"~/claude-code-workspace/habitat-zellij"}]},
            {"name":"Fleet-A","panes":[{"role":"driver","command":"claude"},{"role":"shell","command":"bash"}]}],
           "services":{"require":["8201:tierwright"]},
           "personas":{"seats":[{"pane":"Gate/driver","genome":"fleet-qa-tester"}]},
           "memory":{"recall":["gate discipline"]}}"#;
        let spec = spec_from(json);
        assert_eq!(validate_shape(&spec), Vec::new());
    }

    #[test]
    fn name_not_kebab_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"AI_Research","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let issues = validate_shape(&spec);
        assert!(issues.contains(&ValidationIssue::NameNotKebab {
            name: "AI_Research".to_owned()
        }));
    }

    #[test]
    fn parent_bad_shape_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":2,"parent":"x-v1","description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let issues = validate_shape(&spec);
        assert!(issues
            .iter()
            .any(|i| matches!(i, ValidationIssue::ParentShape { parent } if parent == "x-v1")));
    }

    #[test]
    fn parent_absent_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        assert!(!validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::ParentShape { .. })));
    }

    #[test]
    fn version_zero_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":0,"description":"versions start at 1"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        assert!(validate_shape(&spec).contains(&ValidationIssue::VersionTooLow { version: 0 }));
    }

    #[test]
    fn version_negative_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":-3,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        assert!(validate_shape(&spec).contains(&ValidationIssue::VersionTooLow { version: -3 }));
    }

    #[test]
    fn version_one_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        assert!(!validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::VersionTooLow { .. })));
    }

    #[test]
    fn description_empty_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":""},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        assert!(validate_shape(&spec).contains(&ValidationIssue::DescriptionEmpty));
    }

    // ---- validate_shape: cardinality ----

    #[test]
    fn empty_tabs_reports_no_tabs() {
        let spec = HabitatSpec {
            tabs: vec![],
            ..minimal_spec()
        };
        assert!(validate_shape(&spec).contains(&ValidationIssue::NoTabs));
    }

    #[test]
    fn empty_panes_reports_no_panes_with_tab_name() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"tab without panes"},
                "tabs":[{"name":"Empty","panes":[]}]}"#,
        );
        assert!(validate_shape(&spec).contains(&ValidationIssue::NoPanes {
            tab: "Empty".to_owned()
        }));
    }

    #[test]
    fn empty_tab_name_reports_issue_by_index() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        assert!(validate_shape(&spec).contains(&ValidationIssue::TabNameEmpty { index: 0 }));
    }

    // ---- validate_shape: size / plugin / modules pattern ----

    #[test]
    fn bad_size_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","size":"120"}]}]}"#,
        );
        assert!(validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::SizeShape { size, .. } if size == "120")));
    }

    #[test]
    fn good_size_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","size":"33%"}]}]}"#,
        );
        assert!(!validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::SizeShape { .. })));
    }

    #[test]
    fn bad_plugin_name_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"Habitat_Plugin"}]}]}"#,
        );
        assert!(validate_shape(&spec).iter().any(
            |i| matches!(i, ValidationIssue::PluginNameShape { plugin, .. } if plugin == "Habitat_Plugin")
        ));
    }

    #[test]
    fn bad_modules_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"habitat-plugin","modules":"Loom Core"}]}]}"#,
        );
        assert!(validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::ModulesShape { .. })));
    }

    // ---- validate_shape: role-conditional ----

    #[test]
    fn driver_without_command_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"driver pane must declare its command"},
                "tabs":[{"name":"T","panes":[{"role":"driver","cwd":"~"}]}]}"#,
        );
        assert!(
            validate_shape(&spec).contains(&ValidationIssue::DriverMissingCommand {
                tab: "T".to_owned(),
                index: 0
            })
        );
    }

    #[test]
    fn driver_with_command_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"driver","command":"claude"}]}]}"#,
        );
        assert!(!validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::DriverMissingCommand { .. })));
    }

    #[test]
    fn witness_without_plugin_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"witness"}]}]}"#,
        );
        assert!(
            validate_shape(&spec).contains(&ValidationIssue::WitnessMissingPlugin {
                tab: "T".to_owned(),
                index: 0
            })
        );
    }

    #[test]
    fn witness_with_plugin_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"habitat-plugin"}]}]}"#,
        );
        assert!(!validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::WitnessMissingPlugin { .. })));
    }

    #[test]
    fn tool_and_shell_roles_never_require_command_or_plugin() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"tool"},{"role":"shell"}]}]}"#,
        );
        let issues = validate_shape(&spec);
        assert!(!issues
            .iter()
            .any(|i| matches!(i, ValidationIssue::DriverMissingCommand { .. })));
        assert!(!issues
            .iter()
            .any(|i| matches!(i, ValidationIssue::WitnessMissingPlugin { .. })));
    }

    // ---- validate_shape: services ----

    #[test]
    fn bad_port_shape_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"malformed require entry"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "services":{"require":["wfe-on-8142"]}}"#,
        );
        assert!(validate_shape(&spec).iter().any(
            |i| matches!(i, ValidationIssue::ServicePortShape { entry } if entry == "wfe-on-8142")
        ));
    }

    #[test]
    fn duplicate_service_port_reports_exactly_one_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "services":{"require":["8142:wfe","8142:wfe"]}}"#,
        );
        let dup_count = validate_shape(&spec)
            .into_iter()
            .filter(|i| matches!(i, ValidationIssue::ServicePortDuplicate { .. }))
            .count();
        assert_eq!(dup_count, 1);
    }

    #[test]
    fn distinct_service_ports_report_no_duplicate_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "services":{"require":["8142:wfe","8200:lcm"]}}"#,
        );
        assert!(!validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::ServicePortDuplicate { .. })));
    }

    // ---- validate_shape: personas seats ----

    #[test]
    fn bad_seat_pane_shape_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "personas":{"seats":[{"pane":"T-shell","genome":"g"}]}}"#,
        );
        assert!(validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::SeatPaneShape { pane } if pane == "T-shell")));
    }

    #[test]
    fn empty_seat_genome_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "personas":{"seats":[{"pane":"T/shell","genome":""}]}}"#,
        );
        assert!(validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::SeatGenomeEmpty { .. })));
    }

    // ---- fail-closed: multiple simultaneous violations all surface ----

    #[test]
    fn multiple_violations_all_reported_in_one_pass() {
        let spec = spec_from(
            r#"{"habitat":{"name":"BAD_NAME","type":"coding","version":0,"description":""},
                "tabs":[{"name":"","panes":[]}]}"#,
        );
        let issues = validate_shape(&spec);
        assert!(issues.contains(&ValidationIssue::NameNotKebab {
            name: "BAD_NAME".to_owned()
        }));
        assert!(issues.contains(&ValidationIssue::VersionTooLow { version: 0 }));
        assert!(issues.contains(&ValidationIssue::DescriptionEmpty));
        assert!(issues.contains(&ValidationIssue::TabNameEmpty { index: 0 }));
        assert!(issues.contains(&ValidationIssue::NoPanes { tab: String::new() }));
        assert!(
            issues.len() >= 5,
            "expected >=5 issues, got {}",
            issues.len()
        );
    }

    // ---- helper: a structurally minimal valid spec (for direct-struct tests) ----

    fn minimal_spec() -> HabitatSpec {
        from_json_str(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        )
        .expect("minimal spec must parse")
    }

    // ---- referential law: test fakes ----

    struct FakePersonas(HashSet<&'static str>);
    impl PersonaSource for FakePersonas {
        fn has_persona(&self, genome: &str) -> bool {
            self.0.contains(genome)
        }
    }

    struct FakeWasm(HashSet<&'static str>);
    impl WasmSource for FakeWasm {
        fn has_wasm(&self, plugin: &str) -> bool {
            self.0.contains(plugin)
        }
    }

    #[test]
    fn known_persona_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"driver","command":"claude"}]}],
                "personas":{"seats":[{"pane":"T/driver","genome":"archon-7"}]}}"#,
        );
        let personas = FakePersonas(HashSet::from(["archon-7"]));
        let wasm = FakeWasm(HashSet::new());
        assert!(validate_referential(&spec, &personas, &wasm).is_empty());
    }

    #[test]
    fn unknown_persona_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"unknown persona seat"},
                "tabs":[{"name":"T","panes":[{"role":"driver","command":"claude"}]}],
                "personas":{"seats":[{"pane":"T/driver","genome":"totally-invented-genome"}]}}"#,
        );
        let personas = FakePersonas(HashSet::from(["archon-7"]));
        let wasm = FakeWasm(HashSet::new());
        let issues = validate_referential(&spec, &personas, &wasm);
        assert!(issues.iter().any(|i| matches!(
            i,
            ValidationIssue::UnknownPersona { genome } if genome == "totally-invented-genome"
        )));
    }

    #[test]
    fn known_wasm_reports_no_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"habitat-plugin"}]}]}"#,
        );
        let personas = FakePersonas(HashSet::new());
        let wasm = FakeWasm(HashSet::from(["habitat-plugin"]));
        assert!(validate_referential(&spec, &personas, &wasm).is_empty());
    }

    #[test]
    fn unknown_wasm_reports_issue() {
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"unknown wasm"},
                "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"nonexistent-plugin"}]}]}"#,
        );
        let personas = FakePersonas(HashSet::new());
        let wasm = FakeWasm(HashSet::from(["habitat-plugin"]));
        let issues = validate_referential(&spec, &personas, &wasm);
        assert!(issues.iter().any(|i| matches!(
            i,
            ValidationIssue::UnknownWasm { plugin } if plugin == "nonexistent-plugin"
        )));
    }

    #[test]
    fn non_witness_pane_plugin_not_referentially_checked() {
        // `plugin` on a non-witness pane is not part of the schema's
        // role-conditional contract; validate_referential only checks
        // witness panes, matching the schema's "then required: [plugin]"
        // scope (witness-only).
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let personas = FakePersonas(HashSet::new());
        let wasm = FakeWasm(HashSet::new());
        assert!(validate_referential(&spec, &personas, &wasm).is_empty());
    }

    #[test]
    fn empty_genome_not_double_reported_by_referential_law() {
        // An empty genome is already flagged by validate_shape's
        // SeatGenomeEmpty; validate_referential must not additionally
        // claim it is "unknown" (that would be a redundant, confusing
        // second issue for the same root cause).
        let spec = spec_from(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "personas":{"seats":[{"pane":"T/shell","genome":""}]}}"#,
        );
        let personas = FakePersonas(HashSet::new());
        let wasm = FakeWasm(HashSet::new());
        assert!(!validate_referential(&spec, &personas, &wasm)
            .iter()
            .any(|i| matches!(i, ValidationIssue::UnknownPersona { .. })));
    }

    #[test]
    fn validate_combines_shape_and_referential_issues() {
        let spec = spec_from(
            r#"{"habitat":{"name":"BAD_NAME","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"witness","plugin":"nonexistent-plugin"}]}]}"#,
        );
        let personas = FakePersonas(HashSet::new());
        let wasm = FakeWasm(HashSet::new());
        let issues = validate(&spec, &personas, &wasm);
        assert!(issues
            .iter()
            .any(|i| matches!(i, ValidationIssue::NameNotKebab { .. })));
        assert!(issues
            .iter()
            .any(|i| matches!(i, ValidationIssue::UnknownWasm { .. })));
    }

    // ---- FsPersonaSource / FsWasmSource: unit behavior via tempdir-free fixtures ----

    fn scratch_dir(name: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!("habfact-m2-test-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn fs_persona_source_loads_known_ids() {
        let dir = scratch_dir("persona-ok");
        let manifest = dir.join("PERSONA_MANIFEST.json");
        std::fs::write(
            &manifest,
            r#"{"personas":[{"id":"archon-7"},{"id":"fleet-qa-tester"}]}"#,
        )
        .expect("write manifest");
        let source = FsPersonaSource::load(&manifest).expect("must load");
        assert!(source.has_persona("archon-7"));
        assert!(source.has_persona("fleet-qa-tester"));
        assert!(!source.has_persona("totally-invented-genome"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_persona_source_missing_file_is_io_error() {
        let dir = scratch_dir("persona-missing");
        let missing = dir.join("does-not-exist.json");
        assert!(FsPersonaSource::load(&missing).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_persona_source_malformed_json_is_manifest_parse_error() {
        let dir = scratch_dir("persona-malformed");
        let manifest = dir.join("PERSONA_MANIFEST.json");
        std::fs::write(&manifest, "{not valid json").expect("write");
        assert!(FsPersonaSource::load(&manifest).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_persona_source_missing_personas_key_loads_empty() {
        let dir = scratch_dir("persona-no-key");
        let manifest = dir.join("PERSONA_MANIFEST.json");
        std::fs::write(&manifest, r#"{"other":true}"#).expect("write");
        let source = FsPersonaSource::load(&manifest).expect("must load");
        assert!(!source.has_persona("anything"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_persona_source_from_ids_convenience_constructor() {
        let source = FsPersonaSource::from_ids(vec!["a".to_owned(), "b".to_owned()]);
        assert!(source.has_persona("a"));
        assert!(!source.has_persona("c"));
    }

    #[test]
    fn fs_wasm_source_loads_wasm_stems_only() {
        let dir = scratch_dir("wasm-ok");
        std::fs::write(dir.join("habitat-plugin.wasm"), b"").expect("write wasm");
        std::fs::write(dir.join("notes.txt"), b"").expect("write txt");
        let source = FsWasmSource::load(&dir).expect("must load");
        assert!(source.has_wasm("habitat-plugin"));
        assert!(!source.has_wasm("notes"));
        assert!(!source.has_wasm("nonexistent-plugin"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_wasm_source_missing_dir_is_io_error() {
        let dir = scratch_dir("wasm-missing");
        let missing = dir.join("nope");
        assert!(FsWasmSource::load(&missing).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs_wasm_source_from_names_convenience_constructor() {
        let source = FsWasmSource::from_names(vec!["a".to_owned()]);
        assert!(source.has_wasm("a"));
        assert!(!source.has_wasm("b"));
    }

    // ---- lineage_check ----

    fn spec_with_lineage(name: &str, version: i64, parent: Option<&str>) -> HabitatSpec {
        let parent_json = parent.map_or_else(String::new, |p| format!(r#","parent":"{p}""#));
        let json = format!(
            r#"{{"habitat":{{"name":"{name}","type":"coding","version":{version}{parent_json},"description":"d"}},
                "tabs":[{{"name":"T","panes":[{{"role":"shell","command":"bash"}}]}}]}}"#
        );
        from_json_str(&json).expect("lineage fixture must parse")
    }

    #[test]
    fn lineage_check_empty_slice_has_no_issues() {
        assert!(lineage_check(&[]).is_empty());
    }

    #[test]
    fn lineage_check_single_rooted_spec_has_no_issues() {
        let specs = vec![spec_with_lineage("a", 1, None)];
        assert!(lineage_check(&specs).is_empty());
    }

    #[test]
    fn lineage_check_linear_chain_has_no_issues() {
        let specs = vec![
            spec_with_lineage("a", 1, None),
            spec_with_lineage("a", 2, Some("a@1")),
            spec_with_lineage("a", 3, Some("a@2")),
        ];
        assert!(lineage_check(&specs).is_empty());
    }

    #[test]
    fn lineage_check_self_parent_is_a_cycle() {
        let specs = vec![spec_with_lineage("a", 3, Some("a@3"))];
        let issues = lineage_check(&specs);
        assert_eq!(issues.len(), 1);
        assert!(matches!(issues[0], ValidationIssue::LineageCycle { .. }));
    }

    #[test]
    fn lineage_check_mutual_cycle_reports_exactly_one_issue() {
        // Mirrors crate-cases/lineage-cycle.json exactly.
        let specs = vec![
            spec_with_lineage("a", 3, Some("a@4")),
            spec_with_lineage("a", 4, Some("a@3")),
        ];
        let issues = lineage_check(&specs);
        assert_eq!(issues.len(), 1);
        let ValidationIssue::LineageCycle { cycle } = &issues[0] else {
            panic!("expected a LineageCycle issue");
        };
        assert!(cycle.contains("a@3"));
        assert!(cycle.contains("a@4"));
    }

    #[test]
    fn lineage_check_three_node_cycle_detected() {
        let specs = vec![
            spec_with_lineage("a", 1, Some("a@2")),
            spec_with_lineage("a", 2, Some("a@3")),
            spec_with_lineage("a", 3, Some("a@1")),
        ];
        let issues = lineage_check(&specs);
        assert_eq!(issues.len(), 1);
    }

    #[test]
    fn lineage_check_two_independent_cycles_both_reported() {
        let specs = vec![
            spec_with_lineage("a", 1, Some("a@2")),
            spec_with_lineage("a", 2, Some("a@1")),
            spec_with_lineage("b", 1, Some("b@2")),
            spec_with_lineage("b", 2, Some("b@1")),
        ];
        let issues = lineage_check(&specs);
        assert_eq!(issues.len(), 2);
    }

    #[test]
    fn lineage_check_parent_pointing_outside_the_slice_is_not_a_cycle() {
        // a@2's parent a@1 is not itself present in the slice as a node
        // with its own parent edge — no cycle, just an unresolved (but
        // structurally fine) pointer. Referential resolution of *whether*
        // a@1 exists is out of lineage_check's scope.
        let specs = vec![spec_with_lineage("a", 2, Some("a@1"))];
        assert!(lineage_check(&specs).is_empty());
    }

    #[test]
    fn lineage_check_reproduces_crate_case_fixture_file() {
        let path = fixtures_dir().join("crate-cases/lineage-cycle.json");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("crate-cases/lineage-cycle.json must be readable: {e}"));
        let value: serde_json::Value =
            serde_json::from_str(&text).expect("crate case must be valid JSON");
        let specs_value = value
            .get("specs")
            .expect("lineage-cycle.json must declare 'specs'")
            .as_array()
            .expect("'specs' must be an array");
        assert_eq!(specs_value.len(), 2);
        let specs: Vec<HabitatSpec> = specs_value
            .iter()
            .cloned()
            .map(|v| serde_json::from_value(v).expect("each embedded spec must parse"))
            .collect();
        let issues = lineage_check(&specs);
        assert!(
            !issues.is_empty(),
            "crate-cases/lineage-cycle.json MUST be refused by lineage_check"
        );
        assert!(issues
            .iter()
            .any(|i| matches!(i, ValidationIssue::LineageCycle { .. })));
    }

    // ---- crate-cases: unknown-persona / unknown-wasm (fakes) ----

    fn load_single_spec_case(path: &Path) -> HabitatSpec {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("case file '{}' must be readable: {e}", path.display()));
        let value: serde_json::Value =
            serde_json::from_str(&text).expect("case file must be valid JSON");
        let spec_value = value
            .get("spec")
            .expect("case file must declare 'spec'")
            .clone();
        serde_json::from_value(spec_value).expect("embedded spec must parse")
    }

    #[test]
    fn crate_case_unknown_persona_refused_with_fake_source() {
        let spec = load_single_spec_case(&fixtures_dir().join("crate-cases/unknown-persona.json"));
        let personas = FakePersonas(HashSet::from(["archon-7", "fleet-qa-tester"]));
        let wasm = FakeWasm(HashSet::new());
        let issues = validate_referential(&spec, &personas, &wasm);
        assert!(issues.iter().any(|i| matches!(
            i,
            ValidationIssue::UnknownPersona { genome } if genome == "totally-invented-genome"
        )));
    }

    #[test]
    fn crate_case_unknown_wasm_refused_with_fake_source() {
        let spec = load_single_spec_case(&fixtures_dir().join("crate-cases/unknown-wasm.json"));
        let personas = FakePersonas(HashSet::new());
        let wasm = FakeWasm(HashSet::from(["habitat-plugin"]));
        let issues = validate_referential(&spec, &personas, &wasm);
        assert!(issues.iter().any(|i| matches!(
            i,
            ValidationIssue::UnknownWasm { plugin } if plugin == "nonexistent-plugin"
        )));
    }

    // ---- crate-cases: unknown-persona / unknown-wasm (real filesystem sources) ----
    //
    // These exercise the production FsPersonaSource/FsWasmSource against the
    // actual repository files, per the brief's "run with fakes/real sources
    // as appropriate". Both real paths are present in this workspace.

    fn workspace_loom_dependencies_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../loom-dependencies")
    }

    #[test]
    fn crate_case_unknown_persona_refused_with_real_manifest() {
        let spec = load_single_spec_case(&fixtures_dir().join("crate-cases/unknown-persona.json"));
        let manifest_path =
            workspace_loom_dependencies_dir().join("personas/PERSONA_MANIFEST.json");
        let personas = FsPersonaSource::load(&manifest_path)
            .unwrap_or_else(|e| panic!("real persona manifest must load: {e}"));
        let wasm = FsWasmSource::from_names(Vec::<String>::new());
        let issues = validate_referential(&spec, &personas, &wasm);
        assert!(issues.iter().any(|i| matches!(
            i,
            ValidationIssue::UnknownPersona { genome } if genome == "totally-invented-genome"
        )));
    }

    #[test]
    fn crate_case_unknown_wasm_refused_with_real_plugins_dir() {
        let spec = load_single_spec_case(&fixtures_dir().join("crate-cases/unknown-wasm.json"));
        let home = std::env::var("HOME").expect("HOME must be set in this environment");
        let plugins_dir = PathBuf::from(home).join(".config/zellij/plugins");
        let wasm = FsWasmSource::load(&plugins_dir)
            .unwrap_or_else(|e| panic!("real plugins dir must load: {e}"));
        let personas = FsPersonaSource::from_ids(Vec::<String>::new());
        let issues = validate_referential(&spec, &personas, &wasm);
        assert!(issues.iter().any(|i| matches!(
            i,
            ValidationIssue::UnknownWasm { plugin } if plugin == "nonexistent-plugin"
        )));
    }

    #[test]
    fn real_persona_manifest_resolves_a_genuinely_known_genome() {
        // Guards against the real-source tests above passing vacuously
        // (e.g. an accidentally-empty manifest would make "unknown" true
        // for everything, including genuinely known ids).
        let manifest_path =
            workspace_loom_dependencies_dir().join("personas/PERSONA_MANIFEST.json");
        let personas = FsPersonaSource::load(&manifest_path)
            .unwrap_or_else(|e| panic!("real persona manifest must load: {e}"));
        assert!(personas.has_persona("zen-code-reviewer"));
    }

    #[test]
    fn real_plugins_dir_resolves_a_genuinely_installed_plugin() {
        let home = std::env::var("HOME").expect("HOME must be set in this environment");
        let plugins_dir = PathBuf::from(home).join(".config/zellij/plugins");
        let wasm = FsWasmSource::load(&plugins_dir)
            .unwrap_or_else(|e| panic!("real plugins dir must load: {e}"));
        assert!(wasm.has_wasm("habitat-plugin"));
    }

    // ---- fixture oracle: manifest.json (schema-level cases) ----

    fn fixtures_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../loom-dependencies/fixtures/habitat_spec")
    }

    /// Reproduces what `habfact validate` would decide for a manifest.json
    /// case: parse (m1) then shape-validate (m2); referential law is out of
    /// scope for these pure-schema fixtures.
    fn reproduces_pass(text: &str) -> bool {
        match from_json_str(text) {
            Ok(spec) => validate_shape(&spec).is_empty(),
            Err(_) => false,
        }
    }

    #[test]
    fn fixture_oracle_manifest_cases_all_reproduced() {
        let dir = fixtures_dir();
        let manifest_text = std::fs::read_to_string(dir.join("manifest.json"))
            .unwrap_or_else(|e| panic!("fixture manifest.json must be readable: {e}"));
        let manifest: serde_json::Value =
            serde_json::from_str(&manifest_text).expect("manifest.json must be valid JSON");
        let cases = manifest["cases"]
            .as_array()
            .expect("manifest.cases must be an array");
        assert!(!cases.is_empty(), "fixture manifest must declare cases");

        let mut reproduced = 0usize;
        for case in cases {
            let file = case["file"].as_str().expect("case.file must be a string");
            let expect_pass = case["expect"]
                .as_str()
                .expect("case.expect must be a string")
                == "pass";
            let case_text = std::fs::read_to_string(dir.join(file))
                .unwrap_or_else(|e| panic!("fixture case '{file}' must be readable: {e}"));
            let actually_passes = reproduces_pass(&case_text);
            assert_eq!(
                actually_passes, expect_pass,
                "fixture case '{file}': expected expect={expect_pass}, got pass={actually_passes}"
            );
            reproduced += 1;
        }
        assert_eq!(reproduced, cases.len());
        assert_eq!(
            reproduced, 8,
            "manifest.json currently declares exactly 8 cases; update this assertion if the fixture grows"
        );
    }

    #[test]
    fn fixture_oracle_valid_research_individually_passes() {
        let text = std::fs::read_to_string(fixtures_dir().join("valid-research.json"))
            .expect("fixture must be readable");
        assert!(reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_valid_testing_individually_passes() {
        let text = std::fs::read_to_string(fixtures_dir().join("valid-testing.json"))
            .expect("fixture must be readable");
        assert!(reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_bad_type_individually_refused() {
        let text = std::fs::read_to_string(fixtures_dir().join("bad-type.json"))
            .expect("fixture must be readable");
        assert!(!reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_env_smuggling_individually_refused() {
        let text = std::fs::read_to_string(fixtures_dir().join("env-smuggling.json"))
            .expect("fixture must be readable");
        assert!(!reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_missing_panes_individually_refused() {
        let text = std::fs::read_to_string(fixtures_dir().join("missing-panes.json"))
            .expect("fixture must be readable");
        assert!(!reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_bad_port_shape_individually_refused() {
        let text = std::fs::read_to_string(fixtures_dir().join("bad-port-shape.json"))
            .expect("fixture must be readable");
        assert!(!reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_driver_without_command_individually_refused() {
        let text = std::fs::read_to_string(fixtures_dir().join("driver-without-command.json"))
            .expect("fixture must be readable");
        assert!(!reproduces_pass(&text));
    }

    #[test]
    fn fixture_oracle_bad_version_individually_refused() {
        let text = std::fs::read_to_string(fixtures_dir().join("bad-version.json"))
            .expect("fixture must be readable");
        assert!(!reproduces_pass(&text));
    }

    // ---- TOML variant of the shape law (both formats feed the same validator) ----

    #[test]
    fn toml_authored_spec_hits_the_same_shape_law() {
        let toml_src = r#"
[habitat]
name = "BAD_NAME"
type = "coding"
version = 1
description = "d"

[[tabs]]
name = "T"
[[tabs.panes]]
role = "shell"
command = "bash"
"#;
        let spec = from_toml_str(toml_src).expect("must parse");
        assert!(validate_shape(&spec)
            .iter()
            .any(|i| matches!(i, ValidationIssue::NameNotKebab { .. })));
    }

    // ---- ValidationIssue Display content ----

    #[test]
    fn issue_display_names_the_offending_field() {
        let issue = ValidationIssue::NameNotKebab {
            name: "Bad_Name".to_owned(),
        };
        let rendered = issue.to_string();
        assert!(rendered.contains("habitat.name"));
        assert!(rendered.contains("Bad_Name"));
    }

    #[test]
    fn lineage_cycle_display_names_both_nodes() {
        let issue = ValidationIssue::LineageCycle {
            cycle: "a@3 -> a@4 -> a@3".to_owned(),
        };
        assert!(issue.to_string().contains("a@3"));
        assert!(issue.to_string().contains("a@4"));
    }

    #[test]
    fn validation_error_display_names_the_path() {
        let err = ValidationError::Io {
            path: "/nonexistent/path.json".to_owned(),
            detail: "not found".to_owned(),
        };
        assert!(err.to_string().contains("/nonexistent/path.json"));
    }
}
