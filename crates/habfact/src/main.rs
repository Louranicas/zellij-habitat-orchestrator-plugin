//! Thin CLI for `habfact` (S1009146 HF-P0/P1): `validate`, `emit`, `diff`,
//! and `catalog`.
//!
//! * `habfact validate <path>` — reads a `HabitatSpec` document (TOML by
//!   extension, JSON for a `.json` extension), runs the shape law
//!   ([`m2_validate::validate_shape`]), and — best-effort, never a false
//!   refusal on its own account — the referential law against the real
//!   filesystem sources (`loom-dependencies/personas/PERSONA_MANIFEST.json`
//!   and `~/.config/zellij/plugins/*.wasm`) when they can be located from
//!   the current working directory. Prints every itemized
//!   [`ValidationIssue`] it finds.
//! * `habfact emit <path> [--out-root <dir>]` — validates (shape law
//!   only), then compiles the spec into its Tier-0 artifact set under
//!   `<out-root>/<name>@<version>/` ([`m3_emit::emit`]).
//! * `habfact diff <pathA> <pathB>` — prints every typed spec-level delta
//!   between two `HabitatSpec` documents ([`m3_emit::diff`]).
//! * `habfact catalog [--dir <dir>]` — scans a directory of `*.toml`
//!   specs and prints every entry plus every lineage problem found
//!   ([`m4_catalog::catalog`]).
//! * `habfact seed-handoff <name>@<version> [--out-root <dir>]` — reads a
//!   previously emitted habitat's `seatmap.json` + `receipt.json` and
//!   seeds one HSC `handoff` packet per seat, writing ONLY through the
//!   governor (`bin/hsc put`) — see [`m5_handoff`].
//!
//! Every subcommand exits `0` clean / `1` refused / `2` on a usage error.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use habfact::m1_spec::{self, HabitatSpec, SpecFormat};
use habfact::m2_validate::{
    self, FsPersonaSource, FsWasmSource, PersonaSource, ValidationIssue, WasmSource,
};
use habfact::m3_emit;
use habfact::m4_catalog;

mod m5_handoff;

/// Default `emit` output root when `--out-root` is not given.
const DEFAULT_OUT_ROOT: &str = "/home/louranicas/claude-code-workspace/habfact-out";

/// Default `catalog` scan directory when `--dir` is not given.
const DEFAULT_CATALOG_DIR: &str = "/home/louranicas/claude-code-workspace/habitat-specs";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    run(&args)
}

/// Runs the CLI against an argv slice (including `argv[0]`), returning the
/// process exit code. Split out from `main` so the dispatch logic is a
/// plain, directly testable function.
fn run(args: &[String]) -> ExitCode {
    let Some(subcommand) = args.get(1) else {
        print_usage();
        return ExitCode::from(2);
    };
    match subcommand.as_str() {
        "validate" => run_validate(args),
        "emit" => run_emit(args),
        "diff" => run_diff(args),
        "catalog" => run_catalog(args),
        "seed-handoff" => run_seed_handoff(args),
        _ => {
            print_usage();
            ExitCode::from(2)
        }
    }
}

/// Prints the top-level usage summary (every subcommand's shape) to
/// stderr.
fn print_usage() {
    eprintln!("usage: habfact <validate|emit|diff|catalog> ...");
    eprintln!("  habfact validate <path>");
    eprintln!("  habfact emit <path> [--out-root <dir>]");
    eprintln!("  habfact diff <pathA> <pathB>");
    eprintln!("  habfact catalog [--dir <dir>]");
    eprintln!("  habfact seed-handoff <name>@<version> [--out-root <dir>]");
}

/// Reads and parses `path` as a `HabitatSpec`, printing this CLI's
/// standard error framing on failure (`error: cannot read ...` for an I/O
/// failure, `REFUSED: ...` for a parse failure) and returning the exit
/// code the caller should propagate.
fn read_and_parse(path: &Path) -> Result<HabitatSpec, ExitCode> {
    let format = SpecFormat::from_path(path);
    let text = std::fs::read_to_string(path).map_err(|err| {
        eprintln!("error: cannot read '{}': {err}", path.display());
        ExitCode::from(1)
    })?;
    m1_spec::parse(&text, format).map_err(|err| {
        eprintln!("REFUSED: {err}");
        ExitCode::from(1)
    })
}

/// `habfact validate <path>`.
fn run_validate(args: &[String]) -> ExitCode {
    if args.len() != 3 {
        eprintln!("usage: habfact validate <path>");
        return ExitCode::from(2);
    }

    let path = Path::new(&args[2]);
    let spec = match read_and_parse(path) {
        Ok(spec) => spec,
        Err(code) => return code,
    };

    let mut issues = m2_validate::validate_shape(&spec);
    issues.extend(referential_issues(&spec));

    if issues.is_empty() {
        println!("OK: '{}' is a valid HabitatSpec", path.display());
        ExitCode::from(0)
    } else {
        for issue in &issues {
            println!("REFUSED: {issue}");
        }
        ExitCode::from(1)
    }
}

/// `habfact emit <path> [--out-root <dir>]`. Runs the shape law first
/// (HF-B1: no partial emit on a refused spec) and only calls
/// [`m3_emit::emit`] when it comes back clean.
fn run_emit(args: &[String]) -> ExitCode {
    let (spec_path, out_root) = match args.len() {
        3 => (args[2].as_str(), PathBuf::from(DEFAULT_OUT_ROOT)),
        5 if args[3] == "--out-root" => (args[2].as_str(), PathBuf::from(&args[4])),
        _ => {
            eprintln!("usage: habfact emit <path> [--out-root <dir>]");
            return ExitCode::from(2);
        }
    };

    let path = Path::new(spec_path);
    let spec = match read_and_parse(path) {
        Ok(spec) => spec,
        Err(code) => return code,
    };

    let issues = m2_validate::validate_shape(&spec);
    if !issues.is_empty() {
        for issue in &issues {
            println!("REFUSED: {issue}");
        }
        return ExitCode::from(1);
    }

    match m3_emit::emit(&spec, &out_root) {
        Ok(report) => {
            println!(
                "OK: emitted '{}' ({} files, spec_sha {})",
                report.out_dir.display(),
                report.files.len(),
                report.spec_sha
            );
            ExitCode::from(0)
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

/// `habfact diff <pathA> <pathB>`.
fn run_diff(args: &[String]) -> ExitCode {
    if args.len() != 4 {
        eprintln!("usage: habfact diff <pathA> <pathB>");
        return ExitCode::from(2);
    }

    let spec_a = match read_and_parse(Path::new(&args[2])) {
        Ok(spec) => spec,
        Err(code) => return code,
    };
    let spec_b = match read_and_parse(Path::new(&args[3])) {
        Ok(spec) => spec,
        Err(code) => return code,
    };

    let rows = m3_emit::diff(&spec_a, &spec_b);
    if rows.is_empty() {
        println!("no differences");
    } else {
        for row in &rows {
            println!("{row}");
        }
    }
    ExitCode::from(0)
}

/// Resolves the directory `habfact catalog [--dir <dir>]` should scan from
/// its argv shape: the true [`DEFAULT_CATALOG_DIR`] when `--dir` is
/// omitted, the given directory when it is, or the usage-error exit code
/// for any other shape. Pure argument-shape logic — it never touches the
/// filesystem, which keeps it testable independent of whatever the real
/// (host-mutable) default catalog directory happens to contain right now.
fn resolve_catalog_dir(args: &[String]) -> Result<PathBuf, ExitCode> {
    match args.len() {
        2 => Ok(PathBuf::from(DEFAULT_CATALOG_DIR)),
        4 if args[2] == "--dir" => Ok(PathBuf::from(&args[3])),
        _ => {
            eprintln!("usage: habfact catalog [--dir <dir>]");
            Err(ExitCode::from(2))
        }
    }
}

/// `habfact catalog [--dir <dir>]`.
fn run_catalog(args: &[String]) -> ExitCode {
    let dir = match resolve_catalog_dir(args) {
        Ok(dir) => dir,
        Err(code) => return code,
    };

    let result = m4_catalog::catalog(&dir);
    for entry in &result.entries {
        let lineage = entry
            .parent
            .as_ref()
            .map_or_else(String::new, |p| format!(" <- {p}"));
        println!("{} ({}){lineage}", entry.node_id(), entry.habitat_type);
    }

    if result.issues.is_empty() {
        println!("OK: {} entries, 0 issues", result.entries.len());
        ExitCode::from(0)
    } else {
        for issue in &result.issues {
            println!("REFUSED: {issue}");
        }
        ExitCode::from(1)
    }
}

/// `habfact seed-handoff <name>@<version> [--out-root <dir>]`. Reads a
/// previously emitted habitat's `seatmap.json` + `receipt.json` and seeds
/// one HSC `handoff` packet per seat, writing ONLY through the governor
/// (`bin/hsc put`, resolved via [`m5_handoff::resolve_hsc_bin`]) —
/// see [`m5_handoff`]. Prints one itemized line per seat and exits `1` if
/// any seat failed (fail-closed, complete worklist — every seat is still
/// attempted even after an earlier seat's failure).
fn run_seed_handoff(args: &[String]) -> ExitCode {
    let (identity, out_root) = match args.len() {
        3 => (args[2].as_str(), PathBuf::from(DEFAULT_OUT_ROOT)),
        5 if args[3] == "--out-root" => (args[2].as_str(), PathBuf::from(&args[4])),
        _ => {
            eprintln!("usage: habfact seed-handoff <name>@<version> [--out-root <dir>]");
            return ExitCode::from(2);
        }
    };

    let hsc_bin = m5_handoff::resolve_hsc_bin();
    match m5_handoff::seed_handoff(identity, &out_root, &hsc_bin) {
        Ok(outcome) => {
            println!(
                "habitat '{}' ({} seat(s)) — artifacts at '{}'",
                outcome.habitat,
                outcome.seats.len(),
                outcome.out_dir.display()
            );
            for seat in &outcome.seats {
                match &seat.result {
                    Ok(summary) => println!("OK: seeded {} (pane '{}', {summary})", seat.key, seat.pane),
                    Err(err) => println!("REFUSED: {} (pane '{}') — {err}", seat.key, seat.pane),
                }
            }
            if outcome.seats.is_empty() {
                println!(
                    "note: '{}' declares 0 seats in seatmap.json — nothing to hand off",
                    outcome.habitat
                );
            }
            if outcome.all_ok() {
                ExitCode::from(0)
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("REFUSED: {err}");
            ExitCode::from(1)
        }
    }
}

/// Best-effort referential validation. Skipped entirely (never contributes
/// a false refusal) when the persona manifest or the plugin directory
/// cannot be located — the CLI does not assume a specific working
/// directory or host layout; the library's [`m2_validate::validate_referential`]
/// is the tested, authoritative surface, this is a production convenience.
fn referential_issues(spec: &HabitatSpec) -> Vec<ValidationIssue> {
    let Some(root) = find_workspace_root() else {
        return Vec::new();
    };
    let manifest_path = root.join("loom-dependencies/personas/PERSONA_MANIFEST.json");
    let Ok(personas) = FsPersonaSource::load(&manifest_path) else {
        return Vec::new();
    };

    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let plugins_dir = PathBuf::from(home).join(".config/zellij/plugins");
    let Ok(wasm) = FsWasmSource::load(&plugins_dir) else {
        return Vec::new();
    };

    m2_validate::validate_referential(
        spec,
        &personas as &dyn PersonaSource,
        &wasm as &dyn WasmSource,
    )
}

/// Walks up from the current working directory looking for a
/// `loom-dependencies/` directory, bounded to avoid an unbounded filesystem
/// walk when invoked outside this workspace.
fn find_workspace_root() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    for _ in 0..8 {
        if dir.join("loom-dependencies").is_dir() {
            return Some(dir);
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::run;
    use std::path::PathBuf;
    use std::process::ExitCode;

    fn write_scratch(name: &str, ext: &str, contents: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "habfact-main-test-{name}-{}.{ext}",
            std::process::id()
        ));
        std::fs::write(&path, contents).expect("write scratch fixture");
        path
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "habfact-main-test-dir-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).expect("create scratch dir");
        path
    }

    const MINIMAL_JSON: &str = r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
        "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#;

    #[test]
    fn usage_error_on_missing_args() {
        let code = run(&["habfact".to_owned()]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn usage_error_on_unknown_subcommand() {
        let code = run(&["habfact".to_owned(), "plan".to_owned(), "x".to_owned()]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn usage_error_on_too_many_args() {
        let code = run(&[
            "habfact".to_owned(),
            "validate".to_owned(),
            "x".to_owned(),
            "y".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn refuses_on_unreadable_path() {
        let code = run(&[
            "habfact".to_owned(),
            "validate".to_owned(),
            "/nonexistent/path/habitat.toml".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
    }

    #[test]
    fn refuses_on_parse_error() {
        let path = write_scratch("parse-error", "json", "{not valid json");
        let code = run(&[
            "habfact".to_owned(),
            "validate".to_owned(),
            path.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn refuses_on_shape_violation() {
        let path = write_scratch(
            "shape-violation",
            "json",
            r#"{"habitat":{"name":"BAD_NAME","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let code = run(&[
            "habfact".to_owned(),
            "validate".to_owned(),
            path.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn accepts_a_clean_toml_spec() {
        let path = write_scratch(
            "clean",
            "toml",
            "[habitat]\nname = \"x\"\ntype = \"coding\"\nversion = 1\ndescription = \"d\"\n\n[[tabs]]\nname = \"T\"\n[[tabs.panes]]\nrole = \"shell\"\ncommand = \"bash\"\n",
        );
        let code = run(&[
            "habfact".to_owned(),
            "validate".to_owned(),
            path.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn accepts_a_clean_json_spec() {
        let path = write_scratch(
            "clean-json",
            "json",
            r#"{"habitat":{"name":"x","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let code = run(&[
            "habfact".to_owned(),
            "validate".to_owned(),
            path.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        let _ = std::fs::remove_file(&path);
    }

    // ==================================================================
    // emit
    // ==================================================================

    #[test]
    fn emit_usage_error_on_missing_path() {
        let code = run(&["habfact".to_owned(), "emit".to_owned()]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn emit_usage_error_on_malformed_out_root_flag() {
        let path = write_scratch("emit-badflag", "json", MINIMAL_JSON);
        let code = run(&[
            "habfact".to_owned(),
            "emit".to_owned(),
            path.display().to_string(),
            "--bogus-flag".to_owned(),
            "/tmp/x".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn emit_refuses_on_unreadable_path() {
        let code = run(&[
            "habfact".to_owned(),
            "emit".to_owned(),
            "/nonexistent/path/habitat.toml".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
    }

    #[test]
    fn emit_refuses_on_shape_violation() {
        let path = write_scratch(
            "emit-shape",
            "json",
            r#"{"habitat":{"name":"BAD_NAME","type":"coding","version":1,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let out_root = scratch_dir("emit-shape-out");
        let code = run(&[
            "habfact".to_owned(),
            "emit".to_owned(),
            path.display().to_string(),
            "--out-root".to_owned(),
            out_root.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&out_root);
    }

    #[test]
    fn emit_succeeds_with_explicit_out_root() {
        let path = write_scratch("emit-ok", "json", MINIMAL_JSON);
        let out_root = scratch_dir("emit-ok-out");
        let code = run(&[
            "habfact".to_owned(),
            "emit".to_owned(),
            path.display().to_string(),
            "--out-root".to_owned(),
            out_root.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        assert!(out_root.join("x@1/layout.kdl").is_file());
        assert!(out_root.join("x@1/receipt.json").is_file());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&out_root);
    }

    // ==================================================================
    // diff
    // ==================================================================

    #[test]
    fn diff_usage_error_on_wrong_arg_count() {
        let code = run(&[
            "habfact".to_owned(),
            "diff".to_owned(),
            "only-one".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn diff_refuses_when_first_path_unreadable() {
        let path_b = write_scratch("diff-b", "json", MINIMAL_JSON);
        let code = run(&[
            "habfact".to_owned(),
            "diff".to_owned(),
            "/nonexistent/a.json".to_owned(),
            path_b.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
        let _ = std::fs::remove_file(&path_b);
    }

    #[test]
    fn diff_succeeds_on_two_valid_specs() {
        let path_a = write_scratch("diff-a", "json", MINIMAL_JSON);
        let path_b = write_scratch(
            "diff-b2",
            "json",
            r#"{"habitat":{"name":"x","type":"coding","version":2,"description":"d"},
                "tabs":[{"name":"T","panes":[{"role":"shell","command":"bash"}]}]}"#,
        );
        let code = run(&[
            "habfact".to_owned(),
            "diff".to_owned(),
            path_a.display().to_string(),
            path_b.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        let _ = std::fs::remove_file(&path_a);
        let _ = std::fs::remove_file(&path_b);
    }

    #[test]
    fn diff_of_identical_specs_still_exits_ok() {
        let path_a = write_scratch("diff-same-a", "json", MINIMAL_JSON);
        let path_b = write_scratch("diff-same-b", "json", MINIMAL_JSON);
        let code = run(&[
            "habfact".to_owned(),
            "diff".to_owned(),
            path_a.display().to_string(),
            path_b.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        let _ = std::fs::remove_file(&path_a);
        let _ = std::fs::remove_file(&path_b);
    }

    // ==================================================================
    // catalog
    // ==================================================================

    #[test]
    fn catalog_usage_error_on_malformed_dir_flag() {
        let code = run(&[
            "habfact".to_owned(),
            "catalog".to_owned(),
            "--bogus".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn catalog_of_empty_dir_is_ok() {
        let dir = scratch_dir("catalog-empty");
        let code = run(&[
            "habfact".to_owned(),
            "catalog".to_owned(),
            "--dir".to_owned(),
            dir.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_with_unresolvable_parent_refuses() {
        let dir = scratch_dir("catalog-badparent");
        std::fs::write(
            dir.join("child.toml"),
            "[habitat]\nname = \"child\"\ntype = \"coding\"\nversion = 2\nparent = \"ghost@1\"\ndescription = \"d\"\n\n[[tabs]]\nname = \"T\"\n[[tabs.panes]]\nrole = \"shell\"\ncommand = \"bash\"\n",
        )
        .expect("write spec");
        let code = run(&[
            "habfact".to_owned(),
            "catalog".to_owned(),
            "--dir".to_owned(),
            dir.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_with_valid_spec_is_ok() {
        let dir = scratch_dir("catalog-valid");
        std::fs::write(
            dir.join("a.toml"),
            "[habitat]\nname = \"a\"\ntype = \"coding\"\nversion = 1\ndescription = \"d\"\n\n[[tabs]]\nname = \"T\"\n[[tabs.panes]]\nrole = \"shell\"\ncommand = \"bash\"\n",
        )
        .expect("write spec");
        let code = run(&[
            "habfact".to_owned(),
            "catalog".to_owned(),
            "--dir".to_owned(),
            dir.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(0)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_default_dir_flag_form_uses_two_args() {
        // Argument-shape only: omitting `--dir` must resolve to the true
        // default catalog directory, never a usage error. Checked against
        // `resolve_catalog_dir` directly (no filesystem access) rather than
        // the full `run()` dispatch — `DEFAULT_CATALOG_DIR` is a real,
        // human-authored, host-mutable directory (`habitat-specs/`), so a
        // test asserting a specific *scan outcome* (exit 0 vs 1) against it
        // is inherently environment-dependent: it silently flips as soon as
        // that directory gains any real spec content (verified: this exact
        // assertion regressed once real fixtures landed there). The actual
        // scan-outcome behavior (empty dir -> 0, unresolvable parent -> 1,
        // valid spec -> 0) is already covered hermetically via `--dir
        // <tempdir>` by `catalog_of_empty_dir_is_ok`,
        // `catalog_with_unresolvable_parent_refuses`, and
        // `catalog_with_valid_spec_is_ok` above.
        use super::resolve_catalog_dir;
        let resolved = resolve_catalog_dir(&["habfact".to_owned(), "catalog".to_owned()])
            .expect("omitting --dir must resolve to the default dir, not a usage error");
        assert_eq!(resolved, PathBuf::from(super::DEFAULT_CATALOG_DIR));
    }

    // ==================================================================
    // seed-handoff — argv-shape only (never reaches the governor: these
    // assert the usage-error / bad-identity refusal paths, which return
    // before `m5_handoff::resolve_hsc_bin()`'s result is ever invoked, so
    // no real HSC state is touched by this crate's own test suite).
    // ==================================================================

    #[test]
    fn seed_handoff_usage_error_on_missing_identity() {
        let code = run(&["habfact".to_owned(), "seed-handoff".to_owned()]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn seed_handoff_usage_error_on_too_many_args() {
        let code = run(&[
            "habfact".to_owned(),
            "seed-handoff".to_owned(),
            "x@1".to_owned(),
            "y".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn seed_handoff_usage_error_on_malformed_out_root_flag() {
        let code = run(&[
            "habfact".to_owned(),
            "seed-handoff".to_owned(),
            "x@1".to_owned(),
            "--bogus-flag".to_owned(),
            "/tmp/x".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn seed_handoff_refuses_on_invalid_identity() {
        // Identity validation happens before any filesystem or governor
        // access, so this exercises the refusal path with no risk of
        // touching real HSC state.
        let code = run(&[
            "habfact".to_owned(),
            "seed-handoff".to_owned(),
            "BAD_NAME@1".to_owned(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
    }

    #[test]
    fn seed_handoff_accepts_explicit_out_root_flag_shape() {
        // Points --out-root at a directory with no such habitat emitted —
        // this must reach (and fail at) the seatmap-read stage, proving
        // the 5-arg `--out-root` shape is accepted (not a usage error),
        // while still never touching real HSC state (seatmap read fails
        // first).
        let out_root = scratch_dir("seed-handoff-shape");
        let code = run(&[
            "habfact".to_owned(),
            "seed-handoff".to_owned(),
            "x@1".to_owned(),
            "--out-root".to_owned(),
            out_root.display().to_string(),
        ]);
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(1)));
        let _ = std::fs::remove_dir_all(&out_root);
    }
}
