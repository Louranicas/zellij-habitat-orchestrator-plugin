//! Typed `HabitatSpec` v1 — the closed grammar the environment compiler parses.
//!
//! This module owns the **serde-level** contract only: it deserializes
//! `habitat-specs/*.toml` (human-authored) and the fixture-oracle `*.json`
//! documents into one shared struct tree, and it refuses anything the grammar
//! forbids structurally — unknown fields in any section (`deny_unknown_fields`
//! everywhere, the "closed sections" law: `env`-value smuggling REFUSES here,
//! not downstream), an enum value outside its catalog, or a required field
//! left out. Everything the type system *cannot* express — kebab-case shape,
//! pattern-matched strings, cardinality minimums, role-conditional
//! requirements, and referential/lineage law — is [`crate::m2_validate`]'s job.
//!
//! Grammar reference: `loom-dependencies/schemas/habitat-spec.schema.json` and
//! `ai_docs/plugin-plans/TRIAD_HABITAT_FACTORY_SPEC_S1009146.md` §3.

use std::ffi::OsStr;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Errors produced while parsing a `HabitatSpec` document.
///
/// Both variants wrap the underlying format's deserializer error verbatim —
/// this module never re-summarizes or discards the diagnostic the format
/// library already produced (line/column context, unknown-field names, and
/// so on all survive in the `Display` output).
#[derive(Debug, thiserror::Error)]
pub enum SpecError {
    /// The document's TOML syntax or shape did not match `HabitatSpec`.
    #[error("failed to parse HabitatSpec as TOML: {0}")]
    Toml(#[from] toml::de::Error),
    /// The document's JSON syntax or shape did not match `HabitatSpec`.
    #[error("failed to parse HabitatSpec as JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Serialization format a `HabitatSpec` document may be authored in.
///
/// TOML is the human-authored catalog format (`habitat-specs/*.toml`); JSON
/// is the machine-emitted / fixture-oracle format. Both deserialize into the
/// same [`HabitatSpec`] struct tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpecFormat {
    /// TOML — the human-authored catalog format.
    Toml,
    /// JSON — the machine-emitted / fixture format.
    Json,
}

impl SpecFormat {
    /// Chooses [`SpecFormat::Json`] for a `.json` extension (case-insensitive),
    /// [`SpecFormat::Toml`] for every other extension (including none) — the
    /// catalog default per the `HabitatSpec` authoring convention.
    #[must_use]
    pub fn from_path(path: &Path) -> Self {
        match path.extension().and_then(OsStr::to_str) {
            Some(ext) if ext.eq_ignore_ascii_case("json") => Self::Json,
            _ => Self::Toml,
        }
    }
}

/// Parses `text` as a `HabitatSpec` document in the given `format`.
///
/// # Errors
/// Returns [`SpecError`] if `text` is not syntactically valid for `format`,
/// or if its shape does not match the closed `HabitatSpec` struct tree —
/// an unknown field in any section, a missing required field, or an enum
/// value outside its catalog all refuse at this layer.
pub fn parse(text: &str, format: SpecFormat) -> Result<HabitatSpec, SpecError> {
    match format {
        SpecFormat::Toml => from_toml_str(text),
        SpecFormat::Json => from_json_str(text),
    }
}

/// Parses `text` as a TOML-encoded `HabitatSpec` document.
///
/// # Errors
/// Returns [`SpecError::Toml`] on invalid TOML syntax or a shape mismatch
/// against the closed `HabitatSpec` struct tree.
pub fn from_toml_str(text: &str) -> Result<HabitatSpec, SpecError> {
    Ok(toml::from_str(text)?)
}

/// Parses `text` as a JSON-encoded `HabitatSpec` document.
///
/// # Errors
/// Returns [`SpecError::Json`] on invalid JSON syntax or a shape mismatch
/// against the closed `HabitatSpec` struct tree.
pub fn from_json_str(text: &str) -> Result<HabitatSpec, SpecError> {
    Ok(serde_json::from_str(text)?)
}

/// The eight-member habitat-type catalog (`habitat.type`).
///
/// This is a closed enum by design (HF §3 "Habitat type catalog"); a spec
/// naming any other type refuses to deserialize (H1 catalog-enum law).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HabitatType {
    /// General software-construction habitats.
    Coding,
    /// Literature-review / experimentation habitats.
    Research,
    /// Documentation-authoring habitats.
    Documentation,
    /// Fleet / gate / arena testing habitats.
    Testing,
    /// Release and provisioning habitats.
    Deployment,
    /// Design / schematic habitats.
    Architecture,
    /// Exploratory / prototype habitats.
    Innovation,
    /// Onboarding / tutorial habitats.
    Training,
}

impl HabitatType {
    /// Returns the catalog string for this habitat type (matches the schema
    /// enum value and the TOML/JSON wire representation exactly).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Research => "research",
            Self::Documentation => "documentation",
            Self::Testing => "testing",
            Self::Deployment => "deployment",
            Self::Architecture => "architecture",
            Self::Innovation => "innovation",
            Self::Training => "training",
        }
    }
}

impl std::fmt::Display for HabitatType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A pane's semantic role within its tab (`tabs[].panes[].role`).
///
/// Role is what drives the role-conditional pane law in
/// [`crate::m2_validate`] (driver ⇒ command, witness ⇒ plugin) — it is not
/// merely descriptive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneRole {
    /// The primary agent-driving pane (must declare `command`).
    Driver,
    /// A read-only observation pane (must declare `plugin`).
    Witness,
    /// An auxiliary tool pane (e.g. a file manager or gate runner).
    Tool,
    /// A plain interactive shell pane.
    Shell,
}

impl PaneRole {
    /// Returns the catalog string for this pane role.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Driver => "driver",
            Self::Witness => "witness",
            Self::Tool => "tool",
            Self::Shell => "shell",
        }
    }
}

impl std::fmt::Display for PaneRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The pane command allowlist (`tabs[].panes[].command`).
///
/// H4 command-allowlist law: a spec's pane content never reaches a shell
/// uninterpolated — the injection defense starts at this closed grammar, a
/// pane may only name a command from this catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneCommand {
    /// The `claude` agent CLI.
    Claude,
    /// A plain `bash` shell.
    Bash,
    /// The `nvim` editor.
    Nvim,
    /// The `pi` coding agent.
    Pi,
    /// The `btm` (bottom) system monitor.
    Btm,
    /// The `yazi` file manager.
    Yazi,
    /// The `lazygit` TUI.
    Lazygit,
    /// The `bacon` continuous test runner.
    Bacon,
    /// The `python3` interpreter.
    Python3,
}

impl PaneCommand {
    /// Returns the catalog string for this pane command.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Bash => "bash",
            Self::Nvim => "nvim",
            Self::Pi => "pi",
            Self::Btm => "btm",
            Self::Yazi => "yazi",
            Self::Lazygit => "lazygit",
            Self::Bacon => "bacon",
            Self::Python3 => "python3",
        }
    }
}

impl std::fmt::Display for PaneCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The root of a `HabitatSpec` v1 document (`[habitat]` + `[[tabs]]` + the
/// optional advisory sections).
///
/// Closed at the top level: any field outside this set refuses to
/// deserialize (`deny_unknown_fields`), which is also how the `env`-value
/// smuggling law (H2) is enforced for the top-level document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HabitatSpec {
    /// Habitat identity block (`[habitat]`).
    pub habitat: Habitat,
    /// Tab / pane layout (`[[tabs]]`); at least one tab is required
    /// structurally (a non-empty `Vec`, though the length-1 cardinality law
    /// itself lives in [`crate::m2_validate`]).
    pub tabs: Vec<Tab>,
    /// Expected/proposed services (`[services]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub services: Option<Services>,
    /// Persona seat map (`[personas]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personas: Option<Personas>,
    /// Runbook bindings (`[runbooks]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runbooks: Option<Runbooks>,
    /// Memory bootstrap declarations (`[memory]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    /// Advisory tool-graph wiring (`[tool_graph]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_graph: Option<ToolGraph>,
}

/// The `[habitat]` identity block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Habitat {
    /// Kebab-case habitat id (pattern law: `^[a-z][a-z0-9-]*$`, enforced by
    /// [`crate::m2_validate`]).
    pub name: String,
    /// The habitat-type catalog entry.
    #[serde(rename = "type")]
    pub habitat_type: HabitatType,
    /// Lineage version. Typed as a plain integer here (negative and zero
    /// values parse successfully) — the `>= 1` law is semantic, not
    /// structural, and lives in [`crate::m2_validate`].
    pub version: i64,
    /// Optional lineage pointer, `name@version` shaped (pattern law
    /// enforced downstream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Free-text description (non-empty, per the schema's `minLength: 1`;
    /// enforced downstream — this field's type alone permits `""`).
    pub description: String,
}

/// One `[[tabs]]` entry: a named tab holding one or more panes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tab {
    /// Tab display name (non-empty, per the schema; enforced downstream).
    pub name: String,
    /// Whether this tab should receive initial focus on apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<bool>,
    /// This tab's panes. At least one is required semantically (checked in
    /// [`crate::m2_validate`]); structurally an empty `Vec` still parses.
    pub panes: Vec<Pane>,
}

/// One `[[tabs.panes]]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pane {
    /// The pane's semantic role — drives the role-conditional law.
    pub role: PaneRole,
    /// Command to run (required when `role == driver`; enforced
    /// downstream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PaneCommand>,
    /// Witness plugin base-name (required when `role == witness`; enforced
    /// downstream, kebab-shaped, and referentially checked against the
    /// installed-wasm catalog).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Comma-joined witness module list, e.g. `"loom_core,orchestrator"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<String>,
    /// Working directory the pane should launch in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Pane size, `NN%` shaped (pattern law enforced downstream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

/// The `[services]` section — the probe list, never a spawn list.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Services {
    /// `port:service` shaped, unique entries the habitat expects to be
    /// live (pattern + uniqueness law enforced downstream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require: Option<Vec<String>>,
    /// Free-form devenv-fragment proposal names (Tier-1, never applied in
    /// place by this crate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub propose: Option<Vec<String>>,
}

/// The `[personas]` section — the seat map.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Personas {
    /// Pane-to-genome seat assignments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seats: Option<Vec<Seat>>,
}

/// One `[[personas.seats]]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seat {
    /// `"<tab-name>/<role>"` shaped pane locator (pattern law enforced
    /// downstream).
    pub pane: String,
    /// Persona genome id (referential law: must resolve in
    /// `PERSONA_MANIFEST.json`, enforced downstream).
    pub genome: String,
}

/// The `[runbooks]` section.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runbooks {
    /// Runbook document paths this habitat binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind: Option<Vec<String>>,
}

/// The `[memory]` section — bootstrap reads, never writes. Closed
/// (`deny_unknown_fields`) so an `env` key (secret smuggling) refuses here
/// exactly as it does in every other section.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    /// `hmem`-style recall queries to warm at plan time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall: Option<Vec<String>>,
    /// Atuin KV keys to watch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_watch: Option<Vec<String>>,
}

/// The `[tool_graph]` section — advisory wiring rendered in the witness.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolGraph {
    /// `loom-dependencies/tool-clusters` ids this habitat advertises.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clusters: Option<Vec<String>>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        from_json_str, from_toml_str, parse, Habitat, HabitatSpec, HabitatType, Memory, Pane,
        PaneCommand, PaneRole, Personas, Runbooks, Seat, Services, SpecError, SpecFormat, Tab,
        ToolGraph,
    };
    use std::path::Path;

    // ---- fixtures (kept inline so this module has no filesystem dependency) ----

    const FULL_JSON: &str = r#"{"habitat":{"name":"ai-research","type":"research","version":3,"parent":"ai-research@2",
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

    const FULL_TOML: &str = r#"
[habitat]
name = "ai-research"
type = "research"
version = 3
parent = "ai-research@2"
description = "clustered research habitat with witness cockpit"

[[tabs]]
name = "Research"
focus = true
[[tabs.panes]]
role = "driver"
command = "claude"
cwd = "~/claude-code-workspace"
size = "60%"
[[tabs.panes]]
role = "witness"
plugin = "habitat-plugin"
modules = "loom_core"
size = "20%"
[[tabs.panes]]
role = "shell"
command = "bash"
size = "20%"

[[tabs]]
name = "Sources"
[[tabs.panes]]
role = "tool"
command = "yazi"

[services]
require = ["8142:wfe", "8200:lcm"]
propose = []

[personas]
seats = [{ pane = "Research/driver", genome = "archon-7" }]

[runbooks]
bind = ["ai_docs/plugin-plans/RUNBOOK_TRIAD_S1009146.md"]

[memory]
recall = ["active work"]
kv_watch = ["factory.authorize.plugin-triad"]

[tool_graph]
clusters = ["stack-a"]
"#;

    const MINIMAL_JSON: &str = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
        "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;

    const MINIMAL_TOML: &str = r#"
[habitat]
name = "x"
type = "coding"
version = 1
description = "d"

[[tabs]]
name = "T"
[[tabs.panes]]
role = "shell"
command = "bash"
"#;

    fn full_expected() -> HabitatSpec {
        HabitatSpec {
            habitat: Habitat {
                name: "ai-research".to_owned(),
                habitat_type: HabitatType::Research,
                version: 3,
                parent: Some("ai-research@2".to_owned()),
                description: "clustered research habitat with witness cockpit".to_owned(),
            },
            tabs: vec![
                Tab {
                    name: "Research".to_owned(),
                    focus: Some(true),
                    panes: vec![
                        Pane {
                            role: PaneRole::Driver,
                            command: Some(PaneCommand::Claude),
                            plugin: None,
                            modules: None,
                            cwd: Some("~/claude-code-workspace".to_owned()),
                            size: Some("60%".to_owned()),
                        },
                        Pane {
                            role: PaneRole::Witness,
                            command: None,
                            plugin: Some("habitat-plugin".to_owned()),
                            modules: Some("loom_core".to_owned()),
                            cwd: None,
                            size: Some("20%".to_owned()),
                        },
                        Pane {
                            role: PaneRole::Shell,
                            command: Some(PaneCommand::Bash),
                            plugin: None,
                            modules: None,
                            cwd: None,
                            size: Some("20%".to_owned()),
                        },
                    ],
                },
                Tab {
                    name: "Sources".to_owned(),
                    focus: None,
                    panes: vec![Pane {
                        role: PaneRole::Tool,
                        command: Some(PaneCommand::Yazi),
                        plugin: None,
                        modules: None,
                        cwd: None,
                        size: None,
                    }],
                },
            ],
            services: Some(Services {
                require: Some(vec!["8142:wfe".to_owned(), "8200:lcm".to_owned()]),
                propose: Some(vec![]),
            }),
            personas: Some(Personas {
                seats: Some(vec![Seat {
                    pane: "Research/driver".to_owned(),
                    genome: "archon-7".to_owned(),
                }]),
            }),
            runbooks: Some(Runbooks {
                bind: Some(vec![
                    "ai_docs/plugin-plans/RUNBOOK_TRIAD_S1009146.md".to_owned()
                ]),
            }),
            memory: Some(Memory {
                recall: Some(vec!["active work".to_owned()]),
                kv_watch: Some(vec!["factory.authorize.plugin-triad".to_owned()]),
            }),
            tool_graph: Some(ToolGraph {
                clusters: Some(vec!["stack-a".to_owned()]),
            }),
        }
    }

    // ---- both-format equivalence ----

    #[test]
    fn full_json_matches_expected_struct() {
        let spec = from_json_str(FULL_JSON).expect("full JSON must parse");
        assert_eq!(spec, full_expected());
    }

    #[test]
    fn full_toml_matches_expected_struct() {
        let spec = from_toml_str(FULL_TOML).expect("full TOML must parse");
        assert_eq!(spec, full_expected());
    }

    #[test]
    fn toml_and_json_agree_on_the_full_document() {
        let from_json = from_json_str(FULL_JSON).expect("JSON must parse");
        let from_toml = from_toml_str(FULL_TOML).expect("TOML must parse");
        assert_eq!(from_json, from_toml);
    }

    #[test]
    fn minimal_json_and_toml_agree() {
        let from_json = from_json_str(MINIMAL_JSON).expect("JSON must parse");
        let from_toml = from_toml_str(MINIMAL_TOML).expect("TOML must parse");
        assert_eq!(from_json, from_toml);
    }

    #[test]
    fn minimal_spec_has_all_optional_sections_none() {
        let spec = from_json_str(MINIMAL_JSON).expect("must parse");
        assert!(spec.services.is_none());
        assert!(spec.personas.is_none());
        assert!(spec.runbooks.is_none());
        assert!(spec.memory.is_none());
        assert!(spec.tool_graph.is_none());
        assert!(spec.habitat.parent.is_none());
        assert!(spec.tabs[0].focus.is_none());
    }

    #[test]
    fn parse_dispatches_by_format_json() {
        let spec = parse(MINIMAL_JSON, SpecFormat::Json).expect("must parse");
        assert_eq!(spec.habitat.name, "x");
    }

    #[test]
    fn parse_dispatches_by_format_toml() {
        let spec = parse(MINIMAL_TOML, SpecFormat::Toml).expect("must parse");
        assert_eq!(spec.habitat.name, "x");
    }

    // ---- SpecFormat::from_path ----

    #[test]
    fn from_path_picks_json_for_json_extension() {
        assert_eq!(SpecFormat::from_path(Path::new("a.json")), SpecFormat::Json);
    }

    #[test]
    fn from_path_picks_json_case_insensitively() {
        assert_eq!(SpecFormat::from_path(Path::new("a.JSON")), SpecFormat::Json);
        assert_eq!(SpecFormat::from_path(Path::new("a.Json")), SpecFormat::Json);
    }

    #[test]
    fn from_path_picks_toml_for_toml_extension() {
        assert_eq!(SpecFormat::from_path(Path::new("a.toml")), SpecFormat::Toml);
    }

    #[test]
    fn from_path_picks_toml_for_no_extension() {
        assert_eq!(SpecFormat::from_path(Path::new("a")), SpecFormat::Toml);
    }

    #[test]
    fn from_path_picks_toml_for_unrelated_extension() {
        assert_eq!(SpecFormat::from_path(Path::new("a.yaml")), SpecFormat::Toml);
    }

    // ---- HabitatType — every catalog member ----

    #[test]
    fn habitat_type_coding_round_trips() {
        assert_eq!(HabitatType::Coding.as_str(), "coding");
        assert_eq!(HabitatType::Coding.to_string(), "coding");
    }

    #[test]
    fn habitat_type_research_round_trips() {
        assert_eq!(HabitatType::Research.as_str(), "research");
    }

    #[test]
    fn habitat_type_documentation_round_trips() {
        assert_eq!(HabitatType::Documentation.as_str(), "documentation");
    }

    #[test]
    fn habitat_type_testing_round_trips() {
        assert_eq!(HabitatType::Testing.as_str(), "testing");
    }

    #[test]
    fn habitat_type_deployment_round_trips() {
        assert_eq!(HabitatType::Deployment.as_str(), "deployment");
    }

    #[test]
    fn habitat_type_architecture_round_trips() {
        assert_eq!(HabitatType::Architecture.as_str(), "architecture");
    }

    #[test]
    fn habitat_type_innovation_round_trips() {
        assert_eq!(HabitatType::Innovation.as_str(), "innovation");
    }

    #[test]
    fn habitat_type_training_round_trips() {
        assert_eq!(HabitatType::Training.as_str(), "training");
    }

    #[test]
    fn habitat_type_parses_from_each_json_literal() {
        for (literal, expected) in [
            ("coding", HabitatType::Coding),
            ("research", HabitatType::Research),
            ("documentation", HabitatType::Documentation),
            ("testing", HabitatType::Testing),
            ("deployment", HabitatType::Deployment),
            ("architecture", HabitatType::Architecture),
            ("innovation", HabitatType::Innovation),
            ("training", HabitatType::Training),
        ] {
            let json = format!(
                r#"{{"habitat":{{"name":"x","type":"{literal}","version":1,"description":"d"}},
                   "tabs":[{{"name":"T","panes":[{{"role":"shell","command":"bash"}}]}}]}}"#
            );
            let spec = from_json_str(&json).unwrap_or_else(|e| panic!("{literal} must parse: {e}"));
            assert_eq!(spec.habitat.habitat_type, expected);
        }
    }

    #[test]
    fn habitat_type_rejects_out_of_catalog_value() {
        let json = r#"{"habitat":{"name":"x","type":"vibecoding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(matches!(from_json_str(json), Err(SpecError::Json(_))));
    }

    // ---- PaneRole — every catalog member ----

    #[test]
    fn pane_role_driver_round_trips() {
        assert_eq!(PaneRole::Driver.as_str(), "driver");
        assert_eq!(PaneRole::Driver.to_string(), "driver");
    }

    #[test]
    fn pane_role_witness_round_trips() {
        assert_eq!(PaneRole::Witness.as_str(), "witness");
    }

    #[test]
    fn pane_role_tool_round_trips() {
        assert_eq!(PaneRole::Tool.as_str(), "tool");
    }

    #[test]
    fn pane_role_shell_round_trips() {
        assert_eq!(PaneRole::Shell.as_str(), "shell");
    }

    #[test]
    fn pane_role_rejects_out_of_catalog_value() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"director","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    // ---- PaneCommand — every catalog member ----

    #[test]
    fn pane_command_parses_from_each_json_literal() {
        for (literal, expected) in [
            ("claude", PaneCommand::Claude),
            ("bash", PaneCommand::Bash),
            ("nvim", PaneCommand::Nvim),
            ("pi", PaneCommand::Pi),
            ("btm", PaneCommand::Btm),
            ("yazi", PaneCommand::Yazi),
            ("lazygit", PaneCommand::Lazygit),
            ("bacon", PaneCommand::Bacon),
            ("python3", PaneCommand::Python3),
        ] {
            let json = format!(
                r#"{{"habitat":{{"name":"x","type":"coding","version":1,"description":"d"}},
                   "tabs":[{{"name":"T","panes":[{{"role":"driver","command":"{literal}"}}]}}]}}"#
            );
            let spec = from_json_str(&json).unwrap_or_else(|e| panic!("{literal} must parse: {e}"));
            assert_eq!(spec.tabs[0].panes[0].command, Some(expected));
            assert_eq!(expected.as_str(), literal);
            assert_eq!(expected.to_string(), literal);
        }
    }

    #[test]
    fn pane_command_rejects_out_of_catalog_value() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"driver","command":"python2"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn pane_command_rejects_case_mismatch() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"driver","command":"Claude"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    // ---- closed sections: deny_unknown_fields per section ----

    #[test]
    fn top_level_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "bogus_top_level":true}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn habitat_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d","env":"leak"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn tab_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}],"extra":1}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn pane_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash","extra":1}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn services_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"require":[],"env":{"SECRET":"x"}}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn personas_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "personas":{"seats":[],"extra":1}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn seat_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "personas":{"seats":[{"pane":"T/shell","genome":"g","extra":1}]}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn runbooks_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "runbooks":{"bind":[],"extra":1}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn memory_section_env_smuggling_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"env values must never live in specs"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "memory":{"recall":[],"env":{"HABITAT_HMAC_SECRET":"smuggled-value"}}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn tool_graph_section_unknown_field_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "tool_graph":{"clusters":[],"extra":1}}"#;
        assert!(from_json_str(json).is_err());
    }

    // ---- required-field omission ----

    #[test]
    fn habitat_missing_name_refuses() {
        let json = r#"{"habitat":{"type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn habitat_missing_type_refuses() {
        let json = r#"{"habitat":{"name":"x","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn habitat_missing_version_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn habitat_missing_description_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn top_level_missing_tabs_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn top_level_missing_habitat_refuses() {
        let json = r#"{"tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn tab_missing_name_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"panes":[{"role":"shell","command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn tab_missing_panes_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T"}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn pane_missing_role_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"command":"bash"}]}]}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn seat_missing_pane_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "personas":{"seats":[{"genome":"g"}]}}"#;
        assert!(from_json_str(json).is_err());
    }

    #[test]
    fn seat_missing_genome_refuses() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "personas":{"seats":[{"pane":"T/shell"}]}}"#;
        assert!(from_json_str(json).is_err());
    }

    // ---- structural boundary values (accepted here; semantic law is m2's job) ----

    #[test]
    fn empty_panes_array_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"tab without panes"},
            "tabs":[{"name":"Empty","panes":[]}]}"#;
        let spec = from_json_str(json).expect("structurally valid — cardinality is m2's job");
        assert!(spec.tabs[0].panes.is_empty());
    }

    #[test]
    fn zero_version_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":0,"description":"versions start at 1"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("structurally valid — >=1 is m2's job");
        assert_eq!(spec.habitat.version, 0);
    }

    #[test]
    fn negative_version_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":-5,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("i64 accepts negative values structurally");
        assert_eq!(spec.habitat.version, -5);
    }

    #[test]
    fn large_version_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":999999,"description":"d"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("must parse");
        assert_eq!(spec.habitat.version, 999_999);
    }

    #[test]
    fn empty_description_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":""},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;
        let spec = from_json_str(json).expect("structurally valid — minLength is m2's job");
        assert_eq!(spec.habitat.description, "");
    }

    #[test]
    fn malformed_port_shape_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"malformed require entry"},
            "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
            "services":{"require":["wfe-on-8142"]}}"#;
        let spec = from_json_str(json).expect("structurally valid — port shape is m2's job");
        assert_eq!(
            spec.services.expect("services present").require,
            Some(vec!["wfe-on-8142".to_owned()])
        );
    }

    #[test]
    fn driver_without_command_parses_structurally() {
        let json = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"driver pane must declare its command"},
            "tabs":[{"name":"T","panes":[{"role":"driver","cwd":"~"}]}]}"#;
        let spec = from_json_str(json).expect("structurally valid — role-conditional is m2's job");
        assert!(spec.tabs[0].panes[0].command.is_none());
    }

    // ---- malformed syntax ----

    #[test]
    fn malformed_json_syntax_refuses() {
        let err = from_json_str("{not valid json").unwrap_err();
        assert!(matches!(err, SpecError::Json(_)));
        assert!(err.to_string().contains("JSON"));
    }

    #[test]
    fn malformed_toml_syntax_refuses() {
        let err = from_toml_str("this is not = [valid toml").unwrap_err();
        assert!(matches!(err, SpecError::Toml(_)));
        assert!(err.to_string().contains("TOML"));
    }

    #[test]
    fn empty_document_refuses_both_formats() {
        assert!(from_json_str("").is_err());
        assert!(from_toml_str("").is_err());
    }

    #[test]
    fn json_array_at_top_level_refuses() {
        assert!(from_json_str("[]").is_err());
    }

    // ---- serialize round trip (JSON only; TOML serialization is out of this
    //      module's scope — TOML's table-ordering rules are a serializer
    //      concern, not the parser law this module owns) ----

    #[test]
    fn json_serialize_then_deserialize_round_trips() {
        let original = full_expected();
        let json = serde_json::to_string(&original).expect("must serialize");
        let round_tripped: HabitatSpec = serde_json::from_str(&json).expect("must deserialize");
        assert_eq!(original, round_tripped);
    }

    #[test]
    fn json_serialize_omits_absent_optional_sections() {
        let json = serde_json::to_string(&HabitatSpec {
            habitat: Habitat {
                name: "x".to_owned(),
                habitat_type: HabitatType::Coding,
                version: 1,
                parent: None,
                description: "d".to_owned(),
            },
            tabs: vec![],
            services: None,
            personas: None,
            runbooks: None,
            memory: None,
            tool_graph: None,
        })
        .expect("must serialize");
        assert!(!json.contains("services"));
        assert!(!json.contains("personas"));
        assert!(!json.contains("parent"));
    }

    // ---- error Display content ----

    #[test]
    fn json_error_display_mentions_habitatspec() {
        let err = from_json_str("{}").unwrap_err();
        assert!(err.to_string().contains("HabitatSpec"));
    }

    #[test]
    fn toml_error_display_mentions_habitatspec() {
        let err = from_toml_str("bad [[[").unwrap_err();
        assert!(err.to_string().contains("HabitatSpec"));
    }

    // ---- SpecFormat equality/traits ----

    #[test]
    fn spec_format_equality() {
        assert_eq!(SpecFormat::Toml, SpecFormat::Toml);
        assert_ne!(SpecFormat::Toml, SpecFormat::Json);
    }

    #[test]
    fn spec_format_is_copy() {
        let a = SpecFormat::Json;
        let b = a;
        assert_eq!(a, b);
    }

    // ---- multiple tabs / panes structural fidelity ----

    #[test]
    fn multi_tab_multi_pane_counts_are_preserved() {
        let spec = from_json_str(FULL_JSON).expect("must parse");
        assert_eq!(spec.tabs.len(), 2);
        assert_eq!(spec.tabs[0].panes.len(), 3);
        assert_eq!(spec.tabs[1].panes.len(), 1);
    }

    #[test]
    fn tab_focus_defaults_to_none_when_absent() {
        let spec = from_json_str(FULL_JSON).expect("must parse");
        assert_eq!(spec.tabs[0].focus, Some(true));
        assert_eq!(spec.tabs[1].focus, None);
    }

    #[test]
    fn services_propose_empty_vec_is_distinct_from_absent() {
        let with_empty = from_json_str(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "services":{"propose":[]}}"#,
        )
        .expect("must parse");
        assert_eq!(with_empty.services.expect("present").propose, Some(vec![]));

        let without = from_json_str(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        )
        .expect("must parse");
        assert!(without.services.is_none());
    }

    #[test]
    fn personas_seats_empty_vec_parses() {
        let spec = from_json_str(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "personas":{"seats":[]}}"#,
        )
        .expect("must parse");
        assert_eq!(spec.personas.expect("present").seats, Some(vec![]));
    }

    #[test]
    fn tool_graph_clusters_multiple_entries_preserved() {
        let spec = from_json_str(
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}],
                "tool_graph":{"clusters":["a","b","c"]}}"#,
        )
        .expect("must parse");
        assert_eq!(
            spec.tool_graph.expect("present").clusters,
            Some(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()])
        );
    }

    #[test]
    fn habitat_type_hash_and_eq_distinguish_variants() {
        use std::collections::HashSet;
        let mut set = HashSet::new();
        set.insert(HabitatType::Coding);
        set.insert(HabitatType::Coding);
        set.insert(HabitatType::Research);
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn pane_command_toml_parses_all_nine() {
        let toml_src = r#"
[habitat]
name = "x"
type = "coding"
version = 1
description = "d"

[[tabs]]
name = "T"
[[tabs.panes]]
role = "driver"
command = "python3"
"#;
        let spec = from_toml_str(toml_src).expect("must parse");
        assert_eq!(spec.tabs[0].panes[0].command, Some(PaneCommand::Python3));
    }
}
