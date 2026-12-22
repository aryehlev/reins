//! The Rust runner of the language-neutral compatibility suite (`conformance/`).
//!
//! It interprets every scenario of `conformance/scenarios` against the `reins-runtime` binary
//! that cargo builds for this test. Its host side is written against `reins_protocol::codec`
//! and the embedded schemas: every line the runtime writes is classified and validated as a
//! host must (protocol section 2.7), and anything a correct runtime never writes fails the
//! scenario. Every scenario is played twice: over its own transport (`pipes` for transport
//! `runtime`, `attach` for `fake`, `raw`) and over HTTP (protocol section 11, [`http`]), unless
//! it declares the transport `not_applicable`, which is then reported with the reason. Scenarios
//! run in parallel, each in a scratch directory of its own.
//!
//! * `REINS_RUNTIME=path`: run the scenarios against this binary instead of the one cargo built.
//! * `REINS_CONFORMANCE_ONLY=name,name`: run only the scenarios whose names contain one of these.
//! * `REINS_CONFORMANCE_RESULTS=dir`: write `dir/rust.json` (`conformance/schema/result.schema.json`)
//!   for `conformance/tools/matrix.py`.
//!
//! `mutants_are_caught` runs chosen scenarios against deliberately broken runtimes
//! ([`mutant`]): each must fail them, and the same scenarios must pass through the unchanged
//! relay.

mod files;
mod http;
mod mutant;
mod pattern;
mod peer;
mod scenario;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use reins_protocol::schema::CompiledSchema;
use serde_json::{json, Value};

/// Scenarios that run at once, as in the other runners. They wait more than they compute, so the
/// number does not depend on the processors.
const PARALLEL: usize = 8;

/// This runner's name in results files and in `expected_failure.runners`.
const RUNNER: &str = "rust";

fn conformance_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the runtime crate is inside the repository")
        .join("conformance")
}

/// The digest of a scenario file in the results file: the SHA-256 of its text with every CR LF
/// turned into LF, in lowercase hex (conformance/README.md). `matrix.py` marks a result whose
/// digest is not the scenario's as stale.
fn digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.replace("\r\n", "\n").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Every scenario file, checked against the scenario schema, with its digest; sorted by name.
fn load_scenarios() -> Vec<(String, Value, String)> {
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
        scenarios.push((stem, scenario, digest(&text)));
    }
    assert!(!scenarios.is_empty(), "no scenarios in {}", dir.display());
    scenarios
}

/// The runtime under test: `REINS_RUNTIME` when set (as for the other runners, for example to
/// check that the suite fails a deliberately broken build), else the binary cargo built.
fn runtime_under_test() -> PathBuf {
    std::env::var_os("REINS_RUNTIME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_reins-runtime")))
}

/// The transport a scenario is played over besides HTTP, by its `transport`.
fn native_transport(scenario: &Value) -> &'static str {
    match scenario["transport"].as_str() {
        Some("fake") => "attach",
        Some("raw") => "raw",
        _ => "pipes",
    }
}

/// The scenario's reason why it cannot be played over `transport`, if it declares one.
fn not_applicable(scenario: &Value, transport: &str) -> Option<String> {
    let key = if transport == "http" { "http" } else { "pipes" };
    scenario["not_applicable"][key].as_str().map(str::to_owned)
}

#[test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
fn conformance() {
    let runtime = runtime_under_test();
    let only: Vec<String> = std::env::var("REINS_CONFORMANCE_ONLY")
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut scenarios: Vec<(String, Value, String, &str)> = load_scenarios()
        .into_iter()
        .filter(|(name, _, _)| {
            only.is_empty() || only.iter().any(|wanted| name.contains(wanted.as_str()))
        })
        .flat_map(|(name, scenario, digest)| {
            let native = native_transport(&scenario);
            [native, "http"]
                .map(|transport| (name.clone(), scenario.clone(), digest.clone(), transport))
        })
        .collect();
    // Those that wait for a lease to be renewed or to expire first: at the end they would hold the
    // suite up alone.
    scenarios.sort_by_key(|(_, scenario, _, _)| scenario["runtime"]["http_lease_ms"].is_null());
    let results: Mutex<Vec<Verdict>> = Mutex::default();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((name, scenario, digest, transport)) = scenarios.get(index) else {
                    return;
                };
                if let Some(reason) = not_applicable(scenario, transport) {
                    eprintln!("conformance {name} over {transport}: not_applicable: {reason}");
                    peer::lock(&results).push(Verdict {
                        name: name.clone(),
                        transport,
                        digest: digest.clone(),
                        outcome: "not_applicable",
                        detail: Some(reason),
                    });
                    continue;
                }
                let started = Instant::now();
                let outcome = scenario::run(scenario, &runtime, *transport == "http");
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
                    "conformance {name} over {transport}: {verdict} ({} ms){}",
                    started.elapsed().as_millis(),
                    detail
                        .as_ref()
                        .map(|detail| format!(": {detail}"))
                        .unwrap_or_default()
                );
                peer::lock(&results).push(Verdict {
                    name: name.clone(),
                    transport,
                    digest: digest.clone(),
                    outcome: verdict,
                    detail,
                });
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| (&a.name, a.transport).cmp(&(&b.name, b.transport)));
    if let Ok(dir) = std::env::var("REINS_CONFORMANCE_RESULTS") {
        if only.is_empty() {
            write_results(Path::new(&dir), &results);
        } else {
            eprintln!("conformance: REINS_CONFORMANCE_ONLY is set, so no results file is written");
        }
    }
    let failed: Vec<String> = results
        .iter()
        .filter(|verdict| matches!(verdict.outcome, "failed" | "unexpected_pass"))
        .map(|verdict| {
            format!(
                "{} over {}: {}",
                verdict.name,
                verdict.transport,
                verdict.detail.clone().unwrap_or_default()
            )
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{} of {} scenario plays failed:\n{}",
        failed.len(),
        results.len(),
        failed.join("\n")
    );
}

/// The outcome of one scenario over one transport.
struct Verdict {
    name: String,
    /// `pipes`, `attach`, `raw` or `http`.
    transport: &'static str,
    /// The digest of the scenario file that was run.
    digest: String,
    outcome: &'static str,
    detail: Option<String>,
}

fn write_results(dir: &Path, results: &[Verdict]) {
    let scenarios: Vec<Value> = results
        .iter()
        .map(|verdict| {
            let mut item = json!({
                "name": verdict.name,
                "transport": verdict.transport,
                "digest": verdict.digest,
                "outcome": verdict.outcome,
            });
            if let Some(detail) = &verdict.detail {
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
        "transports": ["pipes", "attach", "raw", "http"],
        "scenarios": scenarios,
    });
    std::fs::create_dir_all(dir).expect("the results directory");
    let path = dir.join(format!("{RUNNER}.json"));
    let mut text = serde_json::to_string_pretty(&report).expect("the results serialize");
    text.push('\n');
    // Written whole, then renamed into place: a reader (matrix.py, or the test of the suite's
    // files running at the same time) never sees half a file.
    let partial = dir.join(format!(".{RUNNER}.json.partial"));
    std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, &path))
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    eprintln!("conformance: wrote {}", path.display());
}

#[test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
fn mutants_are_caught() {
    let runtime = PathBuf::from(env!("CARGO_BIN_EXE_reins-runtime"));
    let scenarios = load_scenarios();
    let find = |wanted: &str| {
        scenarios
            .iter()
            .find(|(name, _, _)| name == wanted)
            .map(|(_, scenario, _)| scenario.clone())
            .unwrap_or_else(|| panic!("no scenario {wanted}"))
    };
    let mut cases: Vec<(&str, &str, mutant::Mutation, bool)> = Vec::new();
    for mutant in mutant::MUTANTS {
        for scenario in mutant.kills {
            cases.push((mutant.name, scenario, mutant.mutation, true));
            cases.push(("the unchanged relay", scenario, mutant::identity, false));
        }
    }
    let problems: Mutex<Vec<String>> = Mutex::default();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((mutant, name, mutation, must_fail)) = cases.get(index) else {
                    return;
                };
                let outcome = scenario::run_mutated(&find(name), &runtime, Some(*mutation));
                eprintln!("mutant \"{mutant}\" on {name}: {outcome:?}");
                match (outcome, *must_fail) {
                    (Ok(()), true) => peer::lock(&problems)
                        .push(format!("{name} passed against a runtime that {mutant}")),
                    (Err(problem), false) => peer::lock(&problems)
                        .push(format!("{name} failed through {mutant}: {problem}")),
                    _ => {}
                }
            });
        }
    });
    let problems = problems.into_inner().unwrap();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
