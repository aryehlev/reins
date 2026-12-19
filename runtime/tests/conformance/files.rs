//! The suite's own files: every scenario and every committed results file satisfies its schema,
//! and broken ones are rejected; every committed result is for the scenario file as it is now
//! (its digest); `conformance/tools/matrix.py` is deterministic (the same inputs in any order,
//! under any hash seed or locale, give the same MATRIX.md), the committed MATRIX.md is what it
//! generates, results for another version of a scenario are stale, and its exit status tells an
//! outdated matrix or stale results (1) from malformed inputs (2).

use std::path::{Path, PathBuf};
use std::process::Command;

use reins_protocol::schema::CompiledSchema;
use serde_json::{json, Value};

use crate::{conformance_dir, digest};

fn schema(name: &str) -> CompiledSchema {
    let path = conformance_dir().join("schema").join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    CompiledSchema::compile(&serde_json::from_str(&text).unwrap()).unwrap()
}

/// The JSON files of `dir`, by name.
fn files(dir: &Path) -> Vec<(String, Value)> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("{dir:?}: {error}"))
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            let value = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            (
                path.file_stem().unwrap().to_string_lossy().into_owned(),
                value,
            )
        })
        .collect()
}

#[test]
fn scenario_and_result_files_satisfy_their_schemas() {
    let scenarios = schema("scenario.schema.json");
    let found = files(&conformance_dir().join("scenarios"));
    assert!(found.len() >= 30, "{} scenarios", found.len());
    for (stem, scenario) in &found {
        if let Err(issues) = scenarios.validate(scenario) {
            panic!("{stem}: {issues:?}");
        }
        assert_eq!(scenario["name"], stem.as_str());
    }
    let results = schema("result.schema.json");
    let mut names: Vec<&str> = found.iter().map(|(stem, _)| stem.as_str()).collect();
    names.sort_unstable();
    let digests: std::collections::HashMap<&str, String> = names
        .iter()
        .map(|name| {
            let path = conformance_dir()
                .join("scenarios")
                .join(format!("{name}.json"));
            (*name, digest(&std::fs::read_to_string(path).unwrap()))
        })
        .collect();
    let reports = files(&conformance_dir().join("results"));
    assert_eq!(
        reports
            .iter()
            .map(|(stem, _)| stem.as_str())
            .collect::<Vec<_>>(),
        ["go", "python", "rust", "typescript"]
    );
    let by_name: std::collections::HashMap<&str, &Value> = found
        .iter()
        .map(|(stem, scenario)| (stem.as_str(), scenario))
        .collect();
    let mut pairs: Vec<(&str, &str)> = names
        .iter()
        .flat_map(|name| {
            [
                (*name, crate::native_transport(by_name[name])),
                (*name, "http"),
            ]
        })
        .collect();
    pairs.sort_unstable();
    for (stem, report) in &reports {
        if let Err(issues) = results.validate(report) {
            panic!("results/{stem}.json: {issues:?}");
        }
        assert_eq!(report["runner"], stem.as_str());
        assert_eq!(
            report["transports"],
            json!(["pipes", "attach", "raw", "http"]),
            "results/{stem}.json: every runner plays every transport"
        );
        // Every scenario has a result over its own transport and one over HTTP, and every
        // result a scenario.
        let mut reported: Vec<(&str, &str)> = report["scenarios"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["name"].as_str().unwrap(),
                    item["transport"].as_str().unwrap(),
                )
            })
            .collect();
        reported.sort_unstable();
        assert_eq!(reported, pairs, "results/{stem}.json");
        // A pair is not applicable exactly when its scenario declares it, for the reason the
        // scenario gives.
        for item in report["scenarios"].as_array().unwrap() {
            let name = item["name"].as_str().unwrap();
            let transport = item["transport"].as_str().unwrap();
            match crate::not_applicable(by_name[name], transport) {
                Some(reason) => {
                    assert_eq!(
                        item["outcome"], "not_applicable",
                        "results/{stem}.json: {name} over {transport}"
                    );
                    assert_eq!(
                        item["detail"],
                        reason.as_str(),
                        "results/{stem}.json: {name}"
                    );
                }
                None => assert_ne!(
                    item["outcome"], "not_applicable",
                    "results/{stem}.json: {name} over {transport} applies"
                ),
            }
        }
        // ... for the scenario file as it is now.
        for item in report["scenarios"].as_array().unwrap() {
            let name = item["name"].as_str().unwrap();
            assert_eq!(
                item["digest"].as_str(),
                Some(digests[name].as_str()),
                "results/{stem}.json: the result of {name} is for another version of the \
                 scenario; run the {stem} runner again"
            );
        }
    }
}

/// `value` with `change` applied to a copy.
fn changed(value: &Value, change: impl FnOnce(&mut Value)) -> Value {
    let mut copy = value.clone();
    change(&mut copy);
    copy
}

#[test]
fn broken_scenarios_and_results_are_rejected() {
    let scenarios = schema("scenario.schema.json");
    let found = files(&conformance_dir().join("scenarios"));
    let (_, good) = found
        .iter()
        .find(|(stem, _)| stem == "results-events-cursor")
        .unwrap();
    assert!(scenarios.is_valid(good));
    let broken = [
        (
            "no steps",
            changed(good, |s| drop(s.as_object_mut().unwrap().remove("steps"))),
        ),
        ("format 2", changed(good, |s| s["format"] = json!(2))),
        (
            "an unknown op",
            changed(good, |s| s["steps"][0]["op"] = json!("teleport")),
        ),
        (
            "an unknown member of a step",
            changed(good, |s| s["steps"][1]["wait"] = json!(1)),
        ),
        (
            "expect and error at once",
            changed(good, |s| s["steps"][2]["error"] = json!({"code": "x"})),
        ),
        (
            "an unknown capability",
            changed(good, |s| s["capabilities"] = json!(["telepathy"])),
        ),
        (
            "an unknown category",
            changed(good, |s| s["category"] = json!("misc")),
        ),
        (
            "an unknown transport",
            changed(good, |s| s["transport"] = json!("carrier-pigeon")),
        ),
        (
            "a name that is not one",
            changed(good, |s| s["name"] = json!("Not A Name")),
        ),
        (
            "a negative cursor",
            changed(good, |s| s["steps"][2]["after"] = json!(-1)),
        ),
        (
            "a timeout of zero",
            changed(good, |s| s["steps"][1]["timeout_ms"] = json!(0)),
        ),
        (
            "an unknown member",
            changed(good, |s| s["skip"] = json!(true)),
        ),
        (
            "an unknown worker package",
            changed(good, |s| s["worker_packages"] = json!(["cobol"])),
        ),
        (
            "no worker package",
            changed(good, |s| s["worker_packages"] = json!([])),
        ),
    ];
    for (what, scenario) in broken {
        assert!(
            !scenarios.is_valid(&scenario),
            "a scenario with {what} is accepted"
        );
    }

    let results = schema("result.schema.json");
    let (_, report) = files(&conformance_dir().join("results"))
        .into_iter()
        .find(|(stem, _)| stem == "rust")
        .unwrap();
    assert!(results.is_valid(&report));
    let broken = [
        (
            "an unknown outcome",
            changed(&report, |r| r["scenarios"][0]["outcome"] = json!("maybe")),
        ),
        (
            "no runner",
            changed(&report, |r| {
                drop(r.as_object_mut().unwrap().remove("runner"))
            }),
        ),
        (
            "an unknown transport",
            changed(&report, |r| r["transports"] = json!(["smoke"])),
        ),
        (
            "a repeated transport",
            changed(&report, |r| r["transports"] = json!(["raw", "raw"])),
        ),
        (
            "a detail that is not text",
            changed(&report, |r| r["scenarios"][0]["detail"] = json!(1)),
        ),
        (
            "an unknown member",
            changed(&report, |r| r["scenarios"][0]["ms"] = json!(1)),
        ),
        ("format 2", changed(&report, |r| r["format"] = json!(2))),
        (
            "no digest",
            changed(&report, |r| {
                drop(r["scenarios"][0].as_object_mut().unwrap().remove("digest"))
            }),
        ),
        (
            "a digest that is not one",
            changed(&report, |r| {
                r["scenarios"][0]["digest"] = json!("SHA256:0123456789abcdef")
            }),
        ),
        (
            "a result without its transport",
            changed(&report, |r| {
                drop(
                    r["scenarios"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("transport"),
                )
            }),
        ),
        (
            "a result over an unknown transport",
            changed(&report, |r| {
                r["scenarios"][0]["transport"] = json!("carrier-pigeon")
            }),
        ),
        (
            "not_applicable without the reason",
            changed(&report, |r| {
                let item = r["scenarios"][0].as_object_mut().unwrap();
                item.insert("outcome".into(), json!("not_applicable"));
                item.remove("detail");
            }),
        ),
    ];
    for (what, report) in broken {
        assert!(
            !results.is_valid(&report),
            "results with {what} are accepted"
        );
    }
}

/// A copy of the generator's inputs in a scratch directory, laid out as `conformance/` is.
struct Copy {
    dir: tempfile::TempDir,
}

impl Copy {
    fn new() -> Copy {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["scenarios", "results", "tools"] {
            std::fs::create_dir(dir.path().join(sub)).unwrap();
            for entry in std::fs::read_dir(conformance_dir().join(sub)).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    std::fs::copy(&path, dir.path().join(sub).join(path.file_name().unwrap()))
                        .unwrap();
                }
            }
        }
        Copy { dir }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    /// Run the generator with `args` and `env`: its exit status and standard error.
    fn generate(&self, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
        let output = Command::new("python3")
            .arg(self.path("tools/matrix.py"))
            .args(args)
            .envs(env.iter().copied())
            .env_remove("PYTHONHASHSEED")
            .output()
            .expect("python3 runs");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn matrix(&self) -> String {
        std::fs::read_to_string(self.path("MATRIX.md")).unwrap()
    }

    fn write(&self, relative: &str, value: &Value, pretty: bool) {
        let text = if pretty {
            serde_json::to_string_pretty(value).unwrap()
        } else {
            value.to_string()
        };
        std::fs::write(self.path(relative), text).unwrap();
    }
}

/// `value` with the members of every object in reverse order (serde_json keeps the order it
/// reads; this writes them back reversed) and every array of results reversed.
fn shuffled(value: &Value) -> Value {
    match value {
        Value::Object(members) => {
            let mut reversed = serde_json::Map::new();
            for (key, member) in members.iter().rev() {
                reversed.insert(key.clone(), shuffled(member));
            }
            Value::Object(reversed)
        }
        Value::Array(items) => Value::Array(items.iter().rev().map(shuffled).collect()),
        other => other.clone(),
    }
}

fn python() -> bool {
    let installed = Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !installed && std::env::var("REINS_SKIP_PYTHON_TESTS").as_deref() != Ok("1") {
        panic!(
            "the matrix generator needs python3; install it, or set REINS_SKIP_PYTHON_TESTS=1 \
             to skip this test explicitly"
        );
    }
    installed
}

#[test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
fn the_matrix_generator_is_deterministic() {
    if !python() {
        return;
    }
    let copy = Copy::new();
    let (status, stderr) = copy.generate(&[], &[]);
    assert_eq!(status, 0, "{stderr}");
    let first = copy.matrix();
    // The committed matrix is the one the committed inputs give.
    let committed = std::fs::read_to_string(conformance_dir().join("MATRIX.md")).unwrap();
    assert!(
        committed == first,
        "conformance/MATRIX.md is not what conformance/tools/matrix.py generates; run it"
    );
    // Again, under other hash seeds and locales.
    for env in [
        vec![("PYTHONHASHSEED", "1")],
        vec![("PYTHONHASHSEED", "4242"), ("LC_ALL", "C")],
        vec![
            ("PYTHONHASHSEED", "0"),
            ("LC_ALL", "C.UTF-8"),
            ("TZ", "Pacific/Kiritimati"),
        ],
    ] {
        let (status, stderr) = copy.generate(&[], &env);
        assert_eq!(status, 0, "{stderr}");
        assert!(copy.matrix() == first, "the matrix changed under {env:?}");
        let (status, stderr) = copy.generate(&["--check"], &env);
        assert_eq!(status, 0, "{stderr}");
    }
    // The same results, written in another order and layout.
    for (stem, report) in files(&copy.path("results")) {
        copy.write(
            &format!("results/{stem}.json"),
            &shuffled(&report),
            stem == "go",
        );
    }
    let (status, stderr) = copy.generate(&["--check"], &[]);
    assert_eq!(
        status, 0,
        "the order of the inputs changed the matrix: {stderr}"
    );

    // A scenario that changed after the runs (here, the layout of its file): the results for it
    // are stale. --check fails (1) and names them, the matrix shows **STALE** instead of their
    // outcome and counts them, until the runners run again (here, the file is restored).
    let changed_scenario = "scenarios/results-events-cursor.json";
    let original = std::fs::read(copy.path(changed_scenario)).unwrap();
    let value: Value = serde_json::from_slice(&original).unwrap();
    copy.write(changed_scenario, &value, true);
    let (status, stderr) = copy.generate(&["--check"], &[]);
    assert_eq!(status, 1, "a changed scenario left its results current");
    assert!(
        stderr.contains("8 stale results")
            && stderr.contains("go: results-events-cursor (pipes)")
            && stderr.contains("go: results-events-cursor (http)"),
        "{stderr}"
    );
    let (status, stderr) = copy.generate(&[], &[]);
    assert_eq!(status, 0, "{stderr}");
    let stale = copy.matrix();
    let row = stale
        .lines()
        .find(|line| line.starts_with("| [`results-events-cursor`]"))
        .unwrap();
    assert!(
        row.ends_with(
            "| **STALE** · **STALE** | **STALE** · **STALE** | **STALE** · **STALE** \
             | **STALE** · **STALE** |"
        ),
        "{row}"
    );
    assert!(stale.contains("## Stale results"));
    assert!(stale.contains("* `python`: `results-events-cursor (pipes)`"));
    assert!(stale.contains("* `python`: `results-events-cursor (http)`"));
    let (status, _) = copy.generate(&["--check"], &[]);
    assert_eq!(status, 1, "--check passed with stale results");
    // Line endings do not change a digest: the same file with CR LF is current.
    let crlf = String::from_utf8(original.clone())
        .unwrap()
        .replace('\n', "\r\n");
    std::fs::write(copy.path(changed_scenario), crlf).unwrap();
    let (status, _) = copy.generate(&[], &[]);
    assert_eq!(status, 0);
    assert!(
        copy.matrix() == first,
        "CR LF line endings made results stale"
    );
    std::fs::write(copy.path(changed_scenario), &original).unwrap();
    let (status, stderr) = copy.generate(&[], &[]);
    assert_eq!(status, 0, "{stderr}");
    assert!(copy.matrix() == first);

    // A scenario of transport `raw` tests the runtime, not the runner's package: its outcome is
    // marked † and counted in the runtime-only column, never in the package's counts.
    let go: Value =
        serde_json::from_str(&std::fs::read_to_string(copy.path("results/go.json")).unwrap())
            .unwrap();
    let raw_failed = changed(&go, |report| {
        for item in report["scenarios"].as_array_mut().unwrap() {
            if item["name"] == "version-mismatch" && item["transport"] == "raw" {
                item["outcome"] = json!("failed");
                item["detail"] = json!("the runtime answered wrongly");
            }
        }
    });
    copy.write("results/go.json", &raw_failed, true);
    let (status, stderr) = copy.generate(&[], &[]);
    assert_eq!(status, 0, "{stderr}");
    let matrix = copy.matrix();
    let header: Vec<&str> = matrix
        .lines()
        .find(|line| line.starts_with("| Runner | Package |"))
        .unwrap()
        .split(" | ")
        .collect();
    let row: Vec<&str> = matrix
        .lines()
        .find(|line| line.starts_with("| `go` |"))
        .unwrap()
        .split(" | ")
        .collect();
    let column = |name: &str| {
        let index = header
            .iter()
            .position(|cell| cell.trim_end_matches(" |") == name)
            .unwrap_or_else(|| panic!("no column {name} in {header:?}"));
        row[index].trim_end_matches(" |")
    };
    assert_eq!(
        column("failed"),
        "0",
        "a raw scenario counted as the package's"
    );
    assert_eq!(column("runtime only (`raw`)"), "2/3 (1 FAIL)");
    assert!(
        !header.contains(&"`raw`"),
        "raw is not a transport of a package"
    );
    let cells = matrix
        .lines()
        .find(|line| line.starts_with("| [`version-mismatch`]"))
        .unwrap();
    assert!(
        cells.ends_with("| pass · n/a† | **FAIL** · n/a† | pass · n/a† | pass · n/a† |"),
        "{cells}"
    );
    copy.write("results/go.json", &go, true);
    let (status, _) = copy.generate(&[], &[]);
    assert_eq!(status, 0);
    assert!(copy.matrix() == first);

    // A changed outcome: --check says the matrix is out of date (1), and regenerating changes it.
    let path = "results/go.json";
    let report: Value =
        serde_json::from_str(&std::fs::read_to_string(copy.path(path)).unwrap()).unwrap();
    let mut broken = report.clone();
    broken["scenarios"][0]["outcome"] = json!("failed");
    broken["scenarios"][0]["detail"] = json!("a | pipe and\na line feed");
    copy.write(path, &broken, true);
    let (status, _) = copy.generate(&["--check"], &[]);
    assert_eq!(status, 1);
    let (status, _) = copy.generate(&[], &[]);
    assert_eq!(status, 0);
    let regenerated = copy.matrix();
    assert_ne!(regenerated, first);
    assert!(
        regenerated.contains("a \\| pipe and a line feed"),
        "the detail is escaped"
    );
    copy.write(path, &report, true);

    // Malformed inputs are errors (2), whatever the matrix says, and nothing is written.
    let scenario_path = "scenarios/results-events-cursor.json";
    let scenario: Value =
        serde_json::from_str(&std::fs::read_to_string(copy.path(scenario_path)).unwrap()).unwrap();
    let cases: Vec<(&str, Value)> = vec![
        (
            "no title",
            changed(&scenario, |s| {
                drop(s.as_object_mut().unwrap().remove("title"))
            }),
        ),
        (
            "no steps",
            changed(&scenario, |s| {
                drop(s.as_object_mut().unwrap().remove("steps"))
            }),
        ),
        (
            "a step without an op",
            changed(&scenario, |s| s["steps"][0] = json!({})),
        ),
        (
            "no transport",
            changed(&scenario, |s| {
                drop(s.as_object_mut().unwrap().remove("transport"))
            }),
        ),
        (
            "another name",
            changed(&scenario, |s| s["name"] = json!("elsewhere")),
        ),
    ];
    for (what, value) in cases {
        copy.write(scenario_path, &value, true);
        let before = copy.matrix();
        for args in [&[][..], &["--check"][..]] {
            let (status, stderr) = copy.generate(args, &[]);
            assert_eq!(status, 2, "a scenario with {what}, {args:?}: {stderr}");
            assert!(stderr.starts_with("matrix.py: "), "{what}: {stderr}");
        }
        assert!(copy.matrix() == before, "{what}: the matrix was written");
    }
    copy.write(scenario_path, &scenario, true);
    let mut no_digest = report.clone();
    no_digest["scenarios"][1]["digest"] = json!("not a digest");
    copy.write(path, &no_digest, true);
    let (status, stderr) = copy.generate(&["--check"], &[]);
    assert_eq!(status, 2, "{stderr}");
    assert!(stderr.contains("digest is not a SHA-256"), "{stderr}");
    std::fs::write(copy.path("results/go.json"), "{\"format\": 1,").unwrap();
    let (status, stderr) = copy.generate(&["--check"], &[]);
    assert_eq!(status, 2, "{stderr}");
}
