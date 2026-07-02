//! The `HabitatSpec` v1 **catalog** — scans a directory of `*.toml` specs
//! into an entry list, detects lineage problems, and reconstructs lineage
//! chains (S1009146 HF-S4).
//!
//! [`catalog`] walks a directory tree (bounded depth, symlink-cycle safe)
//! collecting every `*.toml` file, parses each as a `HabitatSpec`
//! ([`crate::m1_spec::parse`]), and reports every entry plus every problem
//! found — a malformed file, an unresolvable `parent` pointer, or a
//! lineage cycle (the last reusing [`crate::m2_validate::lineage_check`]
//! rather than re-implementing cycle detection). Nothing in this module
//! ever panics: an unreadable file, a parse failure, or a broken lineage
//! pointer becomes a [`CatalogIssue`] in the result, never an abort.
//!
//! Grounding: `ai_docs/plugin-plans/TRIAD_HABITAT_FACTORY_SPEC_S1009146.md`
//! §7, `TRIAD_HABITAT_FACTORY_SCHEMATICS_S1009146.md` HF-S4.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::m1_spec::{self, HabitatSpec, HabitatType, SpecFormat};
use crate::m2_validate::{self, ValidationIssue};

/// Recursion depth bound for [`catalog`]'s directory walk — guards against
/// a symlink cycle or a pathologically deep tree turning a scan into an
/// unbounded walk.
const MAX_WALK_DEPTH: usize = 16;

/// One scanned catalog entry: a spec's lineage identity, independent of
/// its tabs/panes/services content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    /// `habitat.name`.
    pub name: String,
    /// `habitat.type`.
    pub habitat_type: HabitatType,
    /// `habitat.version`.
    pub version: i64,
    /// `habitat.parent`, if declared.
    pub parent: Option<String>,
    /// The file this entry was read from.
    pub path: PathBuf,
}

impl CatalogEntry {
    /// This entry's lineage node id: `"<name>@<version>"` — the same shape
    /// `habitat.parent` pointers use.
    #[must_use]
    pub fn node_id(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

/// A problem found while scanning the catalog. Never a panic — every
/// failure mode this module can hit becomes one of these instead.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogIssue {
    /// A discovered `*.toml` file could not be read.
    #[error("failed to read '{path}': {detail}")]
    Unreadable {
        /// The path that could not be read.
        path: String,
        /// The underlying OS error, rendered for diagnostics.
        detail: String,
    },
    /// A discovered `*.toml` file did not parse as a `HabitatSpec`.
    #[error("failed to parse '{path}' as a HabitatSpec: {detail}")]
    ParseError {
        /// The path that failed to parse.
        path: String,
        /// The underlying parser error, rendered for diagnostics.
        detail: String,
    },
    /// A catalog entry's `parent` pointer does not resolve to any entry
    /// present in this catalog scan.
    #[error("'{node}' names parent '{parent}', which is not present in this catalog scan")]
    UnknownParent {
        /// The entry naming the unresolved parent.
        node: String,
        /// The unresolved parent pointer.
        parent: String,
    },
    /// A lineage cycle was found among this catalog's `parent` pointers
    /// (delegates detection to [`m2_validate::lineage_check`]).
    #[error(transparent)]
    Lineage(#[from] ValidationIssue),
}

/// The result of scanning a directory of `HabitatSpec` documents.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CatalogResult {
    /// Every successfully parsed entry, in deterministic (sorted-path)
    /// scan order.
    pub entries: Vec<CatalogEntry>,
    /// Every problem found (fail-open on collection: one bad file never
    /// hides the rest of the catalog).
    pub issues: Vec<CatalogIssue>,
}

impl CatalogResult {
    /// Reconstructs every lineage chain in this catalog, root-first: for
    /// every entry that is nobody's parent (a lineage "leaf"), walks its
    /// `parent` pointers back to the root (or to the first unresolvable /
    /// already-visited pointer, whichever comes first — cycle-safe) and
    /// returns that chain in root -> leaf order. A catalog with a fork
    /// (one node with two children) yields one chain per leaf, each
    /// sharing the common root prefix. Chains are sorted for determinism.
    #[must_use]
    pub fn lineage_chains(&self) -> Vec<Vec<String>> {
        let parent_of: std::collections::HashMap<String, String> = self
            .entries
            .iter()
            .filter_map(|e| e.parent.as_ref().map(|p| (e.node_id(), p.clone())))
            .collect();

        let all_ids: HashSet<String> = self.entries.iter().map(CatalogEntry::node_id).collect();
        let has_children: HashSet<&String> = parent_of.values().collect();
        let mut leaves: Vec<&String> = all_ids
            .iter()
            .filter(|id| !has_children.contains(id))
            .collect();
        leaves.sort();

        let mut chains: Vec<Vec<String>> = Vec::new();
        for leaf in leaves {
            let mut chain = vec![leaf.clone()];
            let mut visited: HashSet<String> = HashSet::new();
            visited.insert(leaf.clone());
            let mut current = leaf.clone();
            while let Some(parent) = parent_of.get(&current) {
                if !visited.insert(parent.clone()) {
                    break;
                }
                chain.push(parent.clone());
                current = parent.clone();
            }
            chain.reverse();
            chains.push(chain);
        }
        chains.sort();
        chains
    }
}

/// Scans `dir` recursively (bounded depth, `*.toml` only) and parses every
/// discovered file as a `HabitatSpec` (TOML — the catalog's authoring
/// format). A missing or unreadable `dir` yields an empty, issue-free
/// result (best-effort, matching the CLI's referential-check convention —
/// never a false refusal on its own account); a missing or unreadable
/// *file inside* an otherwise-readable `dir` becomes a
/// [`CatalogIssue::Unreadable`].
#[must_use]
pub fn catalog(dir: &Path) -> CatalogResult {
    let mut files = Vec::new();
    walk_toml_files(dir, 0, &mut files);
    files.sort();

    let mut entries = Vec::new();
    let mut issues = Vec::new();
    let mut specs_for_lineage: Vec<HabitatSpec> = Vec::new();

    for path in &files {
        match std::fs::read_to_string(path) {
            Ok(text) => match m1_spec::parse(&text, SpecFormat::Toml) {
                Ok(spec) => {
                    entries.push(CatalogEntry {
                        name: spec.habitat.name.clone(),
                        habitat_type: spec.habitat.habitat_type,
                        version: spec.habitat.version,
                        parent: spec.habitat.parent.clone(),
                        path: path.clone(),
                    });
                    specs_for_lineage.push(spec);
                }
                Err(err) => issues.push(CatalogIssue::ParseError {
                    path: path.display().to_string(),
                    detail: err.to_string(),
                }),
            },
            Err(err) => issues.push(CatalogIssue::Unreadable {
                path: path.display().to_string(),
                detail: err.to_string(),
            }),
        }
    }

    let known: HashSet<String> = entries.iter().map(CatalogEntry::node_id).collect();
    for entry in &entries {
        if let Some(parent) = &entry.parent {
            if !known.contains(parent) {
                issues.push(CatalogIssue::UnknownParent {
                    node: entry.node_id(),
                    parent: parent.clone(),
                });
            }
        }
    }

    issues.extend(
        m2_validate::lineage_check(&specs_for_lineage)
            .into_iter()
            .map(CatalogIssue::from),
    );

    CatalogResult { entries, issues }
}

/// Recursively collects every `*.toml` file under `dir` into `out`,
/// bounded to [`MAX_WALK_DEPTH`]. Silently stops descending into a
/// directory it cannot read (matches [`catalog`]'s best-effort contract —
/// never a panic, never a hard refusal on a permission-denied subtree).
fn walk_toml_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_toml_files(&path, depth + 1, out);
        } else if path.extension().and_then(std::ffi::OsStr::to_str) == Some("toml") {
            out.push(path);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{catalog, CatalogIssue};
    use crate::m1_spec::HabitatType;
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};

    // ---- a minimal std-only tempdir helper (no new deps) ----

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "habfact-m4-test-{label}-{}-{:?}",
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

        fn write(&self, rel: &str, content: &str) -> PathBuf {
            let full = self.path.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).expect("create parent dirs");
            }
            std::fs::write(&full, content).expect("write fixture file");
            full
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn spec_toml(name: &str, version: i64, parent: Option<&str>) -> String {
        let parent_line = parent.map_or_else(String::new, |p| format!("parent = \"{p}\"\n"));
        format!(
            "[habitat]\nname = \"{name}\"\ntype = \"coding\"\nversion = {version}\n{parent_line}description = \"d\"\n\n[[tabs]]\nname = \"T\"\n[[tabs.panes]]\nrole = \"shell\"\ncommand = \"bash\"\n"
        )
    }

    // ==================================================================
    // CatalogEntry::node_id
    // ==================================================================

    #[test]
    fn node_id_formats_name_at_version() {
        let tmp = TempDir::new("nodeid");
        tmp.write("a.toml", &spec_toml("ai-research", 3, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries[0].node_id(), "ai-research@3");
    }

    #[test]
    fn node_id_reflects_negative_version_verbatim() {
        // structurally parseable (m1's job); m4 must not panic formatting it.
        let tmp = TempDir::new("negver");
        tmp.write("a.toml", &spec_toml("x", -1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries[0].node_id(), "x@-1");
    }

    // ==================================================================
    // basic scanning
    // ==================================================================

    #[test]
    fn catalog_of_empty_dir_has_no_entries_or_issues() {
        let tmp = TempDir::new("empty");
        let result = catalog(tmp.path());
        assert!(result.entries.is_empty());
        assert!(result.issues.is_empty());
    }

    #[test]
    fn catalog_of_nonexistent_dir_has_no_entries_and_does_not_panic() {
        let missing = std::env::temp_dir().join("habfact-m4-does-not-exist-xyz");
        let result = catalog(&missing);
        assert!(result.entries.is_empty());
        assert!(result.issues.is_empty());
    }

    #[test]
    fn catalog_finds_a_single_valid_spec() {
        let tmp = TempDir::new("single");
        tmp.write("ai-research.toml", &spec_toml("ai-research", 1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].name, "ai-research");
        assert_eq!(result.entries[0].version, 1);
        assert_eq!(result.entries[0].habitat_type, HabitatType::Coding);
        assert!(result.entries[0].parent.is_none());
    }

    #[test]
    fn catalog_entry_path_points_at_the_source_file() {
        let tmp = TempDir::new("path");
        let written = tmp.write("ai-research.toml", &spec_toml("ai-research", 1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries[0].path, written);
    }

    #[test]
    fn catalog_finds_specs_in_nested_subdirectories() {
        let tmp = TempDir::new("nested");
        tmp.write("top.toml", &spec_toml("top", 1, None));
        tmp.write("sub/deep.toml", &spec_toml("deep", 1, None));
        tmp.write("sub/sub2/deeper.toml", &spec_toml("deeper", 1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 3);
        let names: Vec<&str> = result.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"top"));
        assert!(names.contains(&"deep"));
        assert!(names.contains(&"deeper"));
    }

    #[test]
    fn catalog_ignores_non_toml_files() {
        let tmp = TempDir::new("nontoml");
        tmp.write("ai-research.toml", &spec_toml("ai-research", 1, None));
        tmp.write("README.md", "not a spec");
        tmp.write("fixture.json", "{}");
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 1);
    }

    #[test]
    fn catalog_entries_are_sorted_by_path_deterministically() {
        let tmp = TempDir::new("sorted");
        tmp.write("zzz.toml", &spec_toml("zzz", 1, None));
        tmp.write("aaa.toml", &spec_toml("aaa", 1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries[0].name, "aaa");
        assert_eq!(result.entries[1].name, "zzz");
    }

    #[test]
    fn catalog_is_deterministic_across_repeated_scans() {
        let tmp = TempDir::new("determinism");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        tmp.write("b.toml", &spec_toml("b", 2, Some("a@1")));
        let first = catalog(tmp.path());
        let second = catalog(tmp.path());
        assert_eq!(first, second);
    }

    // ==================================================================
    // malformed / unreadable files -> issues, never panics
    // ==================================================================

    #[test]
    fn catalog_malformed_toml_becomes_parse_error_issue() {
        let tmp = TempDir::new("malformed");
        tmp.write("bad.toml", "this is not [[[ valid toml");
        let result = catalog(tmp.path());
        assert!(result.entries.is_empty());
        assert_eq!(result.issues.len(), 1);
        assert!(matches!(result.issues[0], CatalogIssue::ParseError { .. }));
    }

    #[test]
    fn catalog_toml_missing_required_field_becomes_parse_error_issue() {
        let tmp = TempDir::new("missingfield");
        tmp.write(
            "bad.toml",
            "[habitat]\nname = \"x\"\ntype = \"coding\"\ndescription = \"d\"\n",
        );
        let result = catalog(tmp.path());
        assert!(matches!(result.issues[0], CatalogIssue::ParseError { .. }));
    }

    #[test]
    fn catalog_empty_toml_file_becomes_parse_error_issue() {
        let tmp = TempDir::new("emptyfile");
        tmp.write("empty.toml", "");
        let result = catalog(tmp.path());
        assert_eq!(result.issues.len(), 1);
        assert!(matches!(result.issues[0], CatalogIssue::ParseError { .. }));
    }

    #[test]
    fn catalog_one_bad_file_does_not_hide_valid_entries() {
        let tmp = TempDir::new("partial");
        tmp.write("good.toml", &spec_toml("good", 1, None));
        tmp.write("bad.toml", "not [[ valid");
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].name, "good");
        assert_eq!(result.issues.len(), 1);
    }

    #[test]
    #[cfg_attr(any(target_os = "windows"), ignore)]
    fn catalog_unreadable_file_becomes_unreadable_issue() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("unreadable");
        let path = tmp.write("locked.toml", &spec_toml("locked", 1, None));
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&path, perms).expect("chmod 000");

        let result = catalog(tmp.path());

        // restore perms so TempDir::drop can clean up regardless of outcome
        let mut restore = std::fs::metadata(&path).map_or_else(
            |_| {
                std::fs::metadata(tmp.path())
                    .expect("dir metadata")
                    .permissions()
            },
            |m| m.permissions(),
        );
        restore.set_mode(0o644);
        let _ = std::fs::set_permissions(&path, restore);

        // running as root (some CI/sandboxes) can bypass the permission bit —
        // only assert the failure mode when the read genuinely failed.
        if result.entries.is_empty() {
            assert!(matches!(result.issues[0], CatalogIssue::Unreadable { .. }));
        }
    }

    // ==================================================================
    // unknown-parent detection
    // ==================================================================

    #[test]
    fn catalog_unknown_parent_becomes_issue_not_panic() {
        let tmp = TempDir::new("unknownparent");
        tmp.write("child.toml", &spec_toml("child", 2, Some("ghost@1")));
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 1);
        assert!(result.issues.iter().any(
            |i| matches!(i, CatalogIssue::UnknownParent { parent, .. } if parent == "ghost@1")
        ));
    }

    #[test]
    fn catalog_unknown_parent_issue_names_the_offending_node() {
        let tmp = TempDir::new("unknownparentnode");
        tmp.write("child.toml", &spec_toml("child", 2, Some("ghost@1")));
        let result = catalog(tmp.path());
        assert!(result
            .issues
            .iter()
            .any(|i| matches!(i, CatalogIssue::UnknownParent { node, .. } if node == "child@2")));
    }

    #[test]
    fn catalog_known_parent_resolved_in_catalog_produces_no_unknown_parent_issue() {
        let tmp = TempDir::new("knownparent");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        tmp.write("b.toml", &spec_toml("b", 2, Some("a@1")));
        let result = catalog(tmp.path());
        assert!(!result
            .issues
            .iter()
            .any(|i| matches!(i, CatalogIssue::UnknownParent { .. })));
    }

    #[test]
    fn catalog_multiple_unknown_parents_all_reported() {
        let tmp = TempDir::new("multiunknown");
        tmp.write("a.toml", &spec_toml("a", 2, Some("ghost1@1")));
        tmp.write("b.toml", &spec_toml("b", 2, Some("ghost2@1")));
        let result = catalog(tmp.path());
        let unknown_count = result
            .issues
            .iter()
            .filter(|i| matches!(i, CatalogIssue::UnknownParent { .. }))
            .count();
        assert_eq!(unknown_count, 2);
    }

    // ==================================================================
    // lineage cycle detection (reuses m2_validate::lineage_check)
    // ==================================================================

    #[test]
    fn catalog_detects_mutual_parent_cycle() {
        let tmp = TempDir::new("cycle");
        tmp.write("a.toml", &spec_toml("a", 1, Some("b@1")));
        tmp.write("b.toml", &spec_toml("b", 1, Some("a@1")));
        let result = catalog(tmp.path());
        assert!(result
            .issues
            .iter()
            .any(|i| matches!(i, CatalogIssue::Lineage(_))));
    }

    #[test]
    fn catalog_detects_self_parent_cycle() {
        let tmp = TempDir::new("selfcycle");
        tmp.write("a.toml", &spec_toml("a", 1, Some("a@1")));
        let result = catalog(tmp.path());
        assert!(result
            .issues
            .iter()
            .any(|i| matches!(i, CatalogIssue::Lineage(_))));
    }

    #[test]
    fn catalog_acyclic_lineage_has_no_lineage_issue() {
        let tmp = TempDir::new("acyclic");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        tmp.write("b.toml", &spec_toml("b", 2, Some("a@1")));
        tmp.write("c.toml", &spec_toml("c", 3, Some("b@2")));
        let result = catalog(tmp.path());
        assert!(!result
            .issues
            .iter()
            .any(|i| matches!(i, CatalogIssue::Lineage(_))));
    }

    #[test]
    fn catalog_cycle_does_not_prevent_a_third_independent_valid_entry() {
        let tmp = TempDir::new("cycleplusvalid");
        tmp.write("a.toml", &spec_toml("a", 1, Some("b@1")));
        tmp.write("b.toml", &spec_toml("b", 1, Some("a@1")));
        tmp.write("standalone.toml", &spec_toml("standalone", 1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 3);
        assert!(result.entries.iter().any(|e| e.name == "standalone"));
    }

    // ==================================================================
    // lineage_chains()
    // ==================================================================

    #[test]
    fn lineage_chains_single_node_with_no_parent_is_its_own_chain() {
        let tmp = TempDir::new("singlechain");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        let result = catalog(tmp.path());
        assert_eq!(result.lineage_chains(), vec![vec!["a@1".to_owned()]]);
    }

    #[test]
    fn lineage_chains_two_generation_chain_is_root_first() {
        let tmp = TempDir::new("twogen");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        tmp.write("b.toml", &spec_toml("b", 1, Some("a@1")));
        let result = catalog(tmp.path());
        let chains = result.lineage_chains();
        assert_eq!(chains, vec![vec!["a@1".to_owned(), "b@1".to_owned()]]);
    }

    #[test]
    fn lineage_chains_multi_generation_chain_full_ancestry() {
        let tmp = TempDir::new("multigen");
        tmp.write("a.toml", &spec_toml("ai-research", 1, None));
        tmp.write(
            "b.toml",
            &spec_toml("ai-research", 2, Some("ai-research@1")),
        );
        tmp.write(
            "c.toml",
            &spec_toml("ai-research", 3, Some("ai-research@2")),
        );
        let result = catalog(tmp.path());
        let chains = result.lineage_chains();
        assert_eq!(
            chains,
            vec![vec![
                "ai-research@1".to_owned(),
                "ai-research@2".to_owned(),
                "ai-research@3".to_owned()
            ]]
        );
    }

    #[test]
    fn lineage_chains_fork_produces_two_chains_sharing_root_prefix() {
        let tmp = TempDir::new("fork");
        tmp.write("a.toml", &spec_toml("ai-research", 2, None));
        tmp.write(
            "b.toml",
            &spec_toml("ai-research", 3, Some("ai-research@2")),
        );
        tmp.write(
            "c.toml",
            &spec_toml("ai-research-lite", 1, Some("ai-research@2")),
        );
        let result = catalog(tmp.path());
        let chains = result.lineage_chains();
        assert_eq!(chains.len(), 2);
        assert!(chains
            .iter()
            .any(|c| c == &vec!["ai-research@2".to_owned(), "ai-research@3".to_owned()]));
        assert!(chains
            .iter()
            .any(|c| c == &vec!["ai-research@2".to_owned(), "ai-research-lite@1".to_owned()]));
    }

    #[test]
    fn lineage_chains_are_sorted_deterministically() {
        let tmp = TempDir::new("chainsort");
        tmp.write("z.toml", &spec_toml("zzz", 1, None));
        tmp.write("a.toml", &spec_toml("aaa", 1, None));
        let result = catalog(tmp.path());
        let chains = result.lineage_chains();
        assert_eq!(chains[0], vec!["aaa@1".to_owned()]);
        assert_eq!(chains[1], vec!["zzz@1".to_owned()]);
    }

    #[test]
    fn lineage_chains_pure_cycle_has_no_leaves_so_no_chains() {
        let tmp = TempDir::new("purecycle");
        tmp.write("a.toml", &spec_toml("a", 1, Some("b@1")));
        tmp.write("b.toml", &spec_toml("b", 1, Some("a@1")));
        let result = catalog(tmp.path());
        // every node here is somebody's parent (a<->b), so there is no leaf
        // to trace a chain from — an empty result is the correct,
        // non-panicking outcome, not a bug.
        assert!(result.lineage_chains().is_empty());
    }

    #[test]
    fn lineage_chains_terminates_when_a_leaf_traces_into_a_cycle() {
        let tmp = TempDir::new("leafintocycle");
        tmp.write("a.toml", &spec_toml("a", 1, Some("b@1")));
        tmp.write("b.toml", &spec_toml("b", 1, Some("a@1")));
        tmp.write("c.toml", &spec_toml("c", 1, Some("a@1")));
        let result = catalog(tmp.path());
        // c is the only leaf (a and b are each other's parent); the walk
        // from c into the a<->b cycle must terminate via the visited-set
        // guard (test itself would hang otherwise) rather than looping.
        let chains = result.lineage_chains();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].last(), Some(&"c@1".to_owned()));
    }

    #[test]
    fn lineage_chains_empty_catalog_has_no_chains() {
        let tmp = TempDir::new("nochains");
        let result = catalog(tmp.path());
        assert!(result.lineage_chains().is_empty());
    }

    // ==================================================================
    // CatalogIssue Display
    // ==================================================================

    #[test]
    fn unreadable_issue_display_mentions_path() {
        let issue = CatalogIssue::Unreadable {
            path: "/nonexistent/x.toml".to_owned(),
            detail: "boom".to_owned(),
        };
        assert!(issue.to_string().contains("/nonexistent/x.toml"));
    }

    #[test]
    fn parse_error_issue_display_mentions_path_and_habitatspec() {
        let issue = CatalogIssue::ParseError {
            path: "/x/bad.toml".to_owned(),
            detail: "boom".to_owned(),
        };
        let text = issue.to_string();
        assert!(text.contains("/x/bad.toml"));
        assert!(text.contains("HabitatSpec"));
    }

    #[test]
    fn unknown_parent_issue_display_mentions_node_and_parent() {
        let issue = CatalogIssue::UnknownParent {
            node: "child@2".to_owned(),
            parent: "ghost@1".to_owned(),
        };
        let text = issue.to_string();
        assert!(text.contains("child@2"));
        assert!(text.contains("ghost@1"));
    }

    #[test]
    fn lineage_issue_display_delegates_to_validation_issue() {
        let tmp = TempDir::new("lineagedisplay");
        tmp.write("a.toml", &spec_toml("a", 1, Some("a@1")));
        let result = catalog(tmp.path());
        let lineage_issue = result
            .issues
            .iter()
            .find(|i| matches!(i, CatalogIssue::Lineage(_)))
            .expect("lineage issue present");
        assert!(lineage_issue.to_string().contains("cycle"));
    }

    // ==================================================================
    // walk depth bound — no panic on a deep (but finite) tree
    // ==================================================================

    #[test]
    fn catalog_walk_does_not_panic_on_a_deep_directory_tree() {
        let tmp = TempDir::new("deepwalk");
        let mut rel = String::new();
        for i in 0..20 {
            let _ = write!(rel, "d{i}/");
        }
        rel.push_str("deep.toml");
        tmp.write(&rel, &spec_toml("deep-entry", 1, None));
        // beyond MAX_WALK_DEPTH — must not panic; presence/absence of the
        // entry is a secondary concern to "did not crash".
        let result = catalog(tmp.path());
        let _ = result.entries.len();
    }

    #[test]
    fn catalog_walk_finds_entries_within_the_depth_bound() {
        let tmp = TempDir::new("shallowwalk");
        tmp.write("d1/d2/shallow.toml", &spec_toml("shallow-entry", 1, None));
        let result = catalog(tmp.path());
        assert!(result.entries.iter().any(|e| e.name == "shallow-entry"));
    }

    /// Builds `d0/d1/.../d(depth_dirs - 1)/<filename>` under `tmp` and
    /// writes `content` there, returning the written path — a helper for
    /// pinning [`MAX_WALK_DEPTH`]'s exact boundary (as opposed to
    /// `catalog_walk_does_not_panic_on_a_deep_directory_tree`, which only
    /// proves the walk terminates, not that the bound is enforced).
    fn write_nested(tmp: &TempDir, depth_dirs: usize, filename: &str, content: &str) -> PathBuf {
        let mut rel = String::new();
        for i in 0..depth_dirs {
            let _ = write!(rel, "d{i}/");
        }
        rel.push_str(filename);
        tmp.write(&rel, content)
    }

    #[test]
    fn catalog_walk_depth_exactly_at_bound_is_found() {
        // super::MAX_WALK_DEPTH nested directories: the file's containing
        // directory is read at depth == MAX_WALK_DEPTH, the inclusive edge
        // of the bound.
        let tmp = TempDir::new("depth-at-bound");
        write_nested(
            &tmp,
            super::MAX_WALK_DEPTH,
            "at-bound.toml",
            &spec_toml("at-bound", 1, None),
        );
        let result = catalog(tmp.path());
        assert!(
            result.entries.iter().any(|e| e.name == "at-bound"),
            "a spec exactly at MAX_WALK_DEPTH must still be catalogued"
        );
        assert!(result.issues.is_empty());
    }

    #[test]
    fn catalog_walk_depth_one_past_bound_is_excluded() {
        // super::MAX_WALK_DEPTH + 1 nested directories pushes the file's
        // containing directory to depth MAX_WALK_DEPTH + 1, one past the
        // bound — `walk_toml_files` returns before ever reading it, so the
        // spec is silently excluded (never a `CatalogIssue`: the bound is
        // a walk-time law, not a per-file problem).
        let tmp = TempDir::new("depth-past-bound");
        write_nested(
            &tmp,
            super::MAX_WALK_DEPTH + 1,
            "past-bound.toml",
            &spec_toml("past-bound", 1, None),
        );
        let result = catalog(tmp.path());
        assert!(
            !result.entries.iter().any(|e| e.name == "past-bound"),
            "a spec one level past MAX_WALK_DEPTH must never be catalogued"
        );
        assert!(result.issues.is_empty());
    }

    #[test]
    fn catalog_walk_far_beyond_bound_is_excluded_and_completes_quickly() {
        // A chain far deeper than the bound (not just one level past it)
        // must still terminate promptly — proving the depth check actually
        // short-circuits the recursion rather than merely happening to
        // return before a slow directory read.
        let tmp = TempDir::new("depth-far-beyond");
        write_nested(&tmp, 50, "buried.toml", &spec_toml("buried", 1, None));

        let start = std::time::Instant::now();
        let result = catalog(tmp.path());
        let elapsed = start.elapsed();

        assert!(!result.entries.iter().any(|e| e.name == "buried"));
        assert!(result.issues.is_empty());
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "a depth-bounded walk must complete quickly, took {elapsed:?}"
        );
    }

    // ==================================================================
    // entry field fidelity against a realistic multi-section spec
    // ==================================================================

    #[test]
    fn catalog_entry_type_reflects_every_habitat_type() {
        for (literal, expected) in [
            ("coding", HabitatType::Coding),
            ("research", HabitatType::Research),
            ("testing", HabitatType::Testing),
            ("deployment", HabitatType::Deployment),
        ] {
            let tmp = TempDir::new(&format!("type-{literal}"));
            let toml = format!(
                "[habitat]\nname = \"x\"\ntype = \"{literal}\"\nversion = 1\ndescription = \"d\"\n\n[[tabs]]\nname = \"T\"\n[[tabs.panes]]\nrole = \"shell\"\ncommand = \"bash\"\n"
            );
            tmp.write("a.toml", &toml);
            let result = catalog(tmp.path());
            assert_eq!(result.entries[0].habitat_type, expected);
        }
    }

    #[test]
    fn catalog_entry_parent_is_none_when_absent() {
        let tmp = TempDir::new("noparent");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        let result = catalog(tmp.path());
        assert!(result.entries[0].parent.is_none());
    }

    #[test]
    fn catalog_entry_parent_is_some_when_present() {
        let tmp = TempDir::new("hasparent");
        tmp.write("a.toml", &spec_toml("a", 1, None));
        tmp.write("b.toml", &spec_toml("b", 2, Some("a@1")));
        let result = catalog(tmp.path());
        let b_entry = result
            .entries
            .iter()
            .find(|e| e.name == "b")
            .expect("b present");
        assert_eq!(b_entry.parent.as_deref(), Some("a@1"));
    }

    #[test]
    fn catalog_scans_many_files_without_cross_contamination() {
        let tmp = TempDir::new("many");
        for i in 0..12 {
            tmp.write(
                &format!("spec-{i}.toml"),
                &spec_toml(&format!("habitat-{i}"), 1, None),
            );
        }
        let result = catalog(tmp.path());
        assert_eq!(result.entries.len(), 12);
        let unique_names: std::collections::HashSet<String> =
            result.entries.iter().map(|e| e.name.clone()).collect();
        assert_eq!(unique_names.len(), 12);
    }
}
