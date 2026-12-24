//! The sandbox launcher prototype must not be reachable from production code.

use std::fs;
use std::path::{Path, PathBuf};

fn orchestrator_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            production_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn prototype_is_compiled_only_for_tests() {
    let src = orchestrator_dir().join("src");
    let mut sources = Vec::new();
    production_sources(&src, &mut sources);

    let gate = fs::read_to_string(src.join("sandbox/mod.rs")).unwrap();
    assert!(
        gate.matches("#[cfg(test)]").count() >= 1 && gate.contains("mod prototype;"),
        "the prototype module must be gated by #[cfg(test)]"
    );
    for source in &sources {
        if source.starts_with(src.join("sandbox/prototype")) || source.ends_with("sandbox/mod.rs") {
            continue;
        }
        let text = fs::read_to_string(source).unwrap();
        for marker in [
            "sandbox::prototype",
            "mod prototype",
            "launch_policy_only",
            "prototype::launch",
        ] {
            assert!(
                !text.contains(marker),
                "{} reaches the sandbox prototype via {marker:?}",
                source.display()
            );
        }
    }
}

#[test]
fn prototype_has_no_cargo_feature_or_dependency_path() {
    let manifest = fs::read_to_string(orchestrator_dir().join("Cargo.toml")).unwrap();
    assert!(
        !manifest.contains("sandbox"),
        "no feature may enable the prototype"
    );
    assert!(
        manifest.contains("landlock = \"=0.4.8\""),
        "landlock stays pinned"
    );
}

#[test]
fn production_ci_entry_points_are_unchanged() {
    // The Bubblewrap backend stays the production confinement; the prototype
    // is not mentioned next to it.
    let ci = fs::read_to_string(orchestrator_dir().join("src/ci.rs")).unwrap();
    assert!(ci.contains("Confinement::Bubblewrap"));
    assert!(ci.contains("run_ci_unconfined_for_tests"));
    assert!(
        !ci.contains("prototype"),
        "ci.rs must not reference the prototype"
    );
}
