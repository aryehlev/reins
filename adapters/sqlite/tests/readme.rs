//! The examples of `README.md` do what it says. Its first Rust block is `examples/two_processes.rs`,
//! which runs here as two processes; every other one is a function of this file, which the tests
//! call. That each block also compiles on its own is checked as a documentation test
//! (`src/lib.rs`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use reins_core::store::{ArtifactRecord, Commit, LeaseChange, Store};
use reins_protocol::common::ArtifactKind;
use reins_protocol::ident::RunId;
use reins_sqlite::{Durability, SqliteStore};
use serde_json::json;

const README: &str = include_str!("../README.md");
const EXAMPLE: &str = include_str!("../examples/two_processes.rs");

mod retention {
    use reins_core::store::{Store, StoreError};
    use reins_sqlite::SqliteStore;

    /// Delete the runs that ended before `time` (milliseconds since 1970).
    pub async fn delete_old_runs(store: &SqliteStore, time: u64) -> Result<(), StoreError> {
        loop {
            let old = store.final_runs(time, None, 100).await?.runs;
            if old.is_empty() {
                break;
            }
            for run in old {
                store.delete_run(&run).await?;
            }
        }
        store.reclaim(u32::MAX).await?; // give the free space back to the file system
        Ok(())
    }
}

mod options {
    use reins_protocol::ErrorObject;
    use reins_sqlite::{Durability, SqliteOptions, SqliteStore};

    pub async fn open_fast(path: &str) -> Result<SqliteStore, ErrorObject> {
        let options = SqliteOptions::default().with_durability(Durability::Normal);
        SqliteStore::open_with(path, options).await
    }
}

#[test]
fn every_rust_block_is_code_that_runs() {
    let blocks = blocks("rust");
    let (_, example) = EXAMPLE
        .split_once("\n\n")
        .expect("a comment heads the file");
    assert_eq!(blocks[0].trim_end(), unix(example).trim_end());
    let here = unix(include_str!("readme.rs")).replace("\n    ", "\n");
    for block in &blocks[1..] {
        assert!(
            here.contains(block.trim_end()),
            "not in this file:\n{block}"
        );
    }
    assert_eq!(blocks.len(), 3);
}

#[test]
fn a_second_process_answers_what_the_first_one_asked() {
    let directory = tempfile::tempdir().unwrap();
    let program = example();
    let printed: String = (0..2)
        .map(|_| {
            let output = Command::new(&program)
                .current_dir(directory.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            unix(&String::from_utf8(output.stdout).unwrap())
        })
        .collect();
    assert_eq!(printed, blocks("text")[0]);
}

#[tokio::test]
async fn old_runs_are_deleted_and_the_file_shrinks() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runs.db");
    let store = SqliteStore::open(&path).await.unwrap();
    for (run, ended_ms) in [
        ("run_old", Some(1_000)),
        ("run_new", Some(9_000)),
        ("run_active", None),
    ] {
        store
            .create(run_with_an_artifact(run, ended_ms))
            .await
            .unwrap();
    }
    let size = || fs::metadata(&path).unwrap().len();
    // The artifacts are still in the write-ahead log: `compact` writes them into the file.
    drop(store);
    SqliteStore::compact(&path, Default::default())
        .await
        .unwrap();
    let before = size();

    let store = SqliteStore::open(&path).await.unwrap();
    retention::delete_old_runs(&store, 5_000).await.unwrap();
    let left: Vec<String> = store
        .runs()
        .await
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(left, ["run_active", "run_new"]);
    assert!(before - size() > 900_000, "{before} bytes, then {}", size());
}

#[tokio::test]
async fn the_options_reach_the_store() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("runs.db");
    let store = options::open_fast(path.to_str().unwrap()).await.unwrap();
    assert_eq!(store.options().durability, Durability::Normal);
}

/// The first commit of a run that holds an artifact of 1 MiB.
fn run_with_an_artifact(run: &str, ended_ms: Option<u64>) -> Commit {
    let record = match ended_ms {
        Some(ended_ms) => json!({"status": "completed", "ended_ms": ended_ms}),
        None => json!({"status": "running"}),
    };
    Commit {
        run: RunId::new(run).unwrap(),
        owner: "engine_a".into(),
        expected_version: 0,
        now_ms: 0,
        record,
        events: Vec::new(),
        effects: Vec::new(),
        artifacts: vec![ArtifactRecord::new(
            ArtifactKind::Log,
            None,
            vec![b'x'; 1 << 20],
        )],
        lease: LeaseChange::Keep,
        force: false,
    }
}

/// The program of `examples/two_processes.rs`. `cargo test` builds it into `<target>/<profile>/examples`, and
/// this test somewhere below `<target>/<profile>`. `cargo test --test readme` builds no examples; then, or
/// when the example is newer than the program, cargo builds it here.
fn example() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let test = env::current_exe().unwrap();
    let name = format!("two_processes{}", env::consts::EXE_SUFFIX);
    let modified = |path: &Path| fs::metadata(path).and_then(|file| file.modified()).ok();
    let source = modified(&root.join("examples/two_processes.rs"));
    let built = || {
        test.ancestors()
            .map(|directory| directory.join("examples").join(&name))
            .find(|program| modified(program) >= source)
    };
    built().unwrap_or_else(|| {
        let profile = if cfg!(debug_assertions) {
            "dev"
        } else {
            "release"
        };
        let status = Command::new(env!("CARGO"))
            .args([
                "build",
                "--quiet",
                "--example",
                "two_processes",
                "--profile",
                profile,
            ])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(status.success(), "the example does not build");
        built().expect("the example is in the target directory of this test")
    })
}

/// The README's fenced blocks in one language.
fn blocks(language: &str) -> Vec<String> {
    let readme = unix(README);
    let mut blocks = Vec::new();
    let mut lines = readme.lines();
    while let Some(line) = lines.next() {
        if let Some(info) = line.strip_prefix("```") {
            let body: String = lines
                .by_ref()
                .take_while(|line| *line != "```")
                .flat_map(|line| [line, "\n"])
                .collect();
            if info.split(',').next() == Some(language) {
                blocks.push(body);
            }
        }
    }
    blocks
}

/// Text with the line ends of Unix.
fn unix(text: &str) -> String {
    text.replace("\r\n", "\n")
}
