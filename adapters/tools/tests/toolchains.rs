//! The built-in checks of Rust and Go projects with the real toolchains, on every platform: a
//! command gets only the baseline variables, and these must be enough for a compiler, its linker
//! and its caches. Offline: the projects have no dependencies.

use std::path::Path;
use std::time::Duration;

use reins_core::call::CancelToken;
use reins_tools::profiles::detect;
use reins_tools::{Command, ExecConfig, Executor};

/// Writes `files`, then runs the detected checks called `names`, in this order.
async fn run_checks(files: &[(&str, &str)], names: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    for (path, text) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let paths: Vec<String> = files.iter().map(|(path, _)| (*path).to_owned()).collect();
    let profiles = detect(&paths);
    let executor = Executor::with_config(ExecConfig::default()).unwrap();
    for name in names {
        let profile = profiles
            .iter()
            .find(|profile| profile.name == *name)
            .unwrap_or_else(|| panic!("{name} is not detected"));
        let mut command = Command::new(profile.argv.clone(), Path::new(dir.path()));
        command.env = profile.env.clone();
        command.timeout = Duration::from_secs(300);
        let output = executor
            .run(command, &CancelToken::new())
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(
            output.success(),
            "{name}: {:?}\n{}\n{}",
            output.code,
            output.stdout.text(),
            output.stderr.text()
        );
    }
}

#[tokio::test]
async fn cargo_builds_and_tests_with_the_baseline_environment() {
    let manifest = "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let library = "#[test]\nfn adds() {\n    assert_eq!(2 + 3, 5);\n}\n";
    run_checks(
        &[("Cargo.toml", manifest), ("src/lib.rs", library)],
        &["cargo.build", "cargo.test"],
    )
    .await;
}

#[tokio::test]
async fn go_builds_and_tests_with_the_baseline_environment() {
    let test = "package calc\n\nimport \"testing\"\n\nfunc TestAdds(t *testing.T) {\n\t\
                if 2+3 != 5 {\n\t\tt.Fatal(\"wrong\")\n\t}\n}\n";
    run_checks(
        &[
            ("go.mod", "module example.com/calc\n\ngo 1.21\n"),
            ("calc.go", "package calc\n"),
            ("calc_test.go", test),
        ],
        &["go.build", "go.test", "go.vet", "go.fmt"],
    )
    .await;
}
