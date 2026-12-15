//! The Rust runner of the language-neutral compatibility suite (`conformance/`).
//!
//! It interprets every scenario of `conformance/scenarios` against the `reins-runtime` binary
//! that cargo builds for this test. Its host side is written against `reins_protocol::codec`
//! and the embedded schemas: every line the runtime writes is classified and validated as a
//! host must (protocol section 2.7), and anything a correct runtime never writes fails the
//! scenario. Scenarios run in parallel, each in a scratch directory of its own.
//!
//! * `REINS_CONFORMANCE_ONLY=name,name`: run only the scenarios whose names contain one of these.
//! * `REINS_CONFORMANCE_RESULTS=dir`: write `dir/rust.json` (`conformance/schema/result.schema.json`)
//!   for `conformance/tools/matrix.py`.

mod pattern;
mod peer;
mod scenario;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use reins_protocol::schema::CompiledSchema;
use serde_json::{json, Value};

/// This runner's name in results files and in `expected_failure.runners`.
const RUNNER: &str = "rust";

fn conformance_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the runtime crate is inside the repository")
        .join("conformance")
}

/// Every scenario file, checked against the scenario schema; sorted by name.
fn load_scenarios() -> Vec<(String, Value)> {
    let dir = conformance_dir();
    let schema_text = std::fs::read_to_string(dir.join("schema/scenario.schema.json"))
        .expect("conformance/schema/scenario.schema.json");
    let schema_json: Value =
        serde_json::from_str(&schema_text).expect("the scenario schema is JSON");
    let schema = CompiledSchema::compile(&schema_json).expect("the scenario schema compiles");
    let mut scenarios = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir.join("scenarios"))
        .expect("conformance/scenarios")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    entries.sort();
    for path in entries {
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let scenario: Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        if let Err(issues) = schema.validate(&scenario) {
            let issues: Vec<String> = issues.iter().map(|issue| format!("{issue:?}")).collect();
            panic!(
                "{} does not satisfy the scenario schema: {}",
                path.display(),
                issues.join("; ")
            );
        }
        assert_eq!(
            scenario["name"].as_str(),
            Some(stem.as_str()),
            "{}: the name must be the file's stem",
            path.display()
        );
        scenarios.push((stem, scenario));
    }
    assert!(!scenarios.is_empty(), "no scenarios in {}", dir.display());
    scenarios
}

#[test]
fn conformance() {
    let runtime = PathBuf::from(env!("CARGO_BIN_EXE_reins-runtime"));
    let only: Vec<String> = std::env::var("REINS_CONFORMANCE_ONLY")
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let scenarios: Vec<(String, Value)> = load_scenarios()
        .into_iter()
        .filter(|(name, _)| {
            only.is_empty() || only.iter().any(|wanted| name.contains(wanted.as_str()))
        })
        .collect();
    let results: Mutex<Vec<(String, &'static str, Option<String>)>> = Mutex::default();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(2)
        .clamp(1, 6);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((name, scenario)) = scenarios.get(index) else {
                    return;
                };
                let started = Instant::now();
                let outcome = scenario::run(scenario, &runtime);
                let expected_failure = scenario.get("expected_failure").is_some_and(|known| {
                    known["runners"]
                        .as_array()
                        .is_none_or(|runners| runners.iter().any(|runner| runner == RUNNER))
                });
                let (verdict, detail) = match (outcome, expected_failure) {
                    (Ok(()), false) => ("passed", None),
                    (Err(problem), false) => ("failed", Some(problem)),
                    (Err(problem), true) => ("expected_failure", Some(problem)),
                    (Ok(()), true) => (
                        "unexpected_pass",
                        Some("the scenario is marked expected_failure but passed".to_owned()),
                    ),
                };
                eprintln!(
                    "conformance {name}: {verdict} ({} ms){}",
                    started.elapsed().as_millis(),
                    detail
                        .as_ref()
                        .map(|detail| format!(": {detail}"))
                        .unwrap_or_default()
                );
                peer::lock(&results).push((name.clone(), verdict, detail));
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.0.cmp(&b.0));
    if let Ok(dir) = std::env::var("REINS_CONFORMANCE_RESULTS") {
        if only.is_empty() {
            write_results(Path::new(&dir), &results);
        } else {
            eprintln!("conformance: REINS_CONFORMANCE_ONLY is set, so no results file is written");
        }
    }
    let failed: Vec<String> = results
        .iter()
        .filter(|(_, verdict, _)| matches!(*verdict, "failed" | "unexpected_pass"))
        .map(|(name, _, detail)| format!("{name}: {}", detail.clone().unwrap_or_default()))
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} scenarios failed:\n{}",
        failed.len(),
        results.len(),
        failed.join("\n")
    );
}

fn write_results(dir: &Path, results: &[(String, &'static str, Option<String>)]) {
    let scenarios: Vec<Value> = results
        .iter()
        .map(|(name, verdict, detail)| {
            let mut item = json!({"name": name, "outcome": verdict});
            if let Some(detail) = detail {
                item["detail"] = json!(detail);
            }
            item
        })
        .collect();
    let report = json!({
        "format": 1,
        "runner": RUNNER,
        "package": "reins-runtime (binary) with a reins-protocol host",
        "version": env!("CARGO_PKG_VERSION"),
        "language": "Rust",
        "transports": ["pipes", "attach", "raw"],
        "scenarios": scenarios,
    });
    std::fs::create_dir_all(dir).expect("the results directory");
    let path = dir.join(format!("{RUNNER}.json"));
    let mut text = serde_json::to_string_pretty(&report).expect("the results serialize");
    text.push('\n');
    std::fs::write(&path, text).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    eprintln!("conformance: wrote {}", path.display());
}
