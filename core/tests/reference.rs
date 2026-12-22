//! The run configuration and the settings that `docs/reference/core.md` shows are the ones the
//! engine takes and has.

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::Arc;

use reins_core::artifacts::ArtifactLimits;
use reins_core::engine::{ChildSettings, Engine, EngineBuilder, MediaLimits, ResultLimits};
use reins_core::model::ScriptedProvider;
use reins_core::reference::Repair;
use reins_core::tool::{ScriptedTool, ToolOutput};
use reins_core::workspace::MemoryWorkspaces;
use reins_protocol::common::{EffectClass, RunStatus};
use reins_protocol::host::{StartParams, Task};
use serde_json::json;

fn reference() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/reference/core.md");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .replace("\r\n", "\n")
}

/// The run configuration of the page runs the reference loop to its end.
#[tokio::test]
async fn the_run_configuration_starts_a_run() {
    let page = reference();
    let mut blocks = page.split("```json\n").skip(1);
    let config = blocks.next().unwrap().split("```").next().unwrap();
    assert!(blocks.next().is_none(), "a block that no test reads");

    let check = ScriptedTool::new("check_patch", vec![EffectClass::FsRead], true).then(
        ToolOutput::new(json!({"passed": true})).with_evidence(
            "tests".parse().unwrap(),
            true,
            None,
        ),
    );
    let engine = Engine::builder()
        .controller("repair", Arc::new(Repair))
        .model_provider(
            "scripted",
            Arc::new(ScriptedProvider::new().respond_value("coder", json!({"patch": "a patch"}))),
        )
        .tool(Arc::new(check))
        .build()
        .unwrap();
    let mut task = Task::new(json!({"task": "Fix it."}));
    task.workspace = Some(MemoryWorkspaces::spec(
        &[("a.txt", "a\n")],
        vec![EffectClass::FsRead],
    ));
    let started = engine
        .start(StartParams {
            task,
            config: serde_json::from_str(config).unwrap(),
            run: None,
        })
        .await
        .unwrap();
    let result = engine.result(&started.run, Some(60_000)).await.unwrap();
    assert_eq!(result.status, RunStatus::Completed, "{result:?}");
    assert_eq!(
        result.output,
        Some(json!({"patch": "a patch", "attempts": 1}))
    );
}

/// Every row of the table of settings, and no other, with its default and its bounds.
#[test]
fn the_settings_have_the_defaults_and_bounds_of_the_page() {
    fn grouped(number: u64) -> String {
        let digits = number.to_string();
        let mut text = String::new();
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index) % 3 == 0 {
                text.push(',');
            }
            text.push(digit);
        }
        text
    }
    fn row(name: &str, default: u64, bounds: RangeInclusive<u64>) -> (String, String, String) {
        let bounds = format!("{} to {}", grouped(*bounds.start()), grouped(*bounds.end()));
        (format!("`{name}`"), grouped(default), bounds)
    }
    fn small(bounds: RangeInclusive<u32>) -> RangeInclusive<u64> {
        u64::from(*bounds.start())..=u64::from(*bounds.end())
    }
    let results = ResultLimits::default();
    let children = ChildSettings::default();
    let artifacts = ArtifactLimits::default();
    let media = MediaLimits::default();
    let expected = [
        row(
            ResultLimits::EVIDENCE_ITEM_BOUND,
            results.evidence_item_bytes,
            ResultLimits::EVIDENCE_ITEM_BYTES,
        ),
        row(
            ResultLimits::REVISION_EVIDENCE_BOUND,
            results.revision_evidence_bytes,
            ResultLimits::REVISION_EVIDENCE_BYTES,
        ),
        row(
            ResultLimits::DIFF_FILES_BOUND,
            results.diff_files_bytes,
            ResultLimits::DIFF_FILES_BYTES,
        ),
        row(
            ResultLimits::RESULT_BOUND,
            results.result_bytes,
            ResultLimits::RESULT_BYTES,
        ),
        row(
            ChildSettings::PER_SPAWN_BOUND,
            children.per_spawn,
            ChildSettings::PER_SPAWN,
        ),
        row(
            ChildSettings::PER_RUN_BOUND,
            children.per_run,
            ChildSettings::PER_RUN,
        ),
        row(
            ChildSettings::DEPTH_BOUND,
            children.depth,
            ChildSettings::DEPTH,
        ),
        row(
            "children.concurrency",
            children.concurrency,
            ChildSettings::CONCURRENCY,
        ),
        row(
            "children.engine_active",
            children.engine_active,
            ChildSettings::ENGINE_ACTIVE,
        ),
        row(
            ChildSettings::OUTPUT_BOUND,
            children.output_bytes,
            ChildSettings::OUTPUT_BYTES,
        ),
        row(
            ChildSettings::JOIN_BOUND,
            children.join_bytes,
            ChildSettings::JOIN_BYTES,
        ),
        row(
            EngineBuilder::RUN_INFO_BOUND,
            EngineBuilder::DEFAULT_RUN_INFO_BYTES,
            EngineBuilder::RUN_INFO_BYTES,
        ),
        row(
            EngineBuilder::CONTEXT_ITEMS_BOUND,
            EngineBuilder::DEFAULT_CONTEXT_ITEMS as u64,
            *EngineBuilder::CONTEXT_ITEMS.start() as u64
                ..=*EngineBuilder::CONTEXT_ITEMS.end() as u64,
        ),
        row(
            ArtifactLimits::PUT_BOUND,
            artifacts.put_bytes,
            ArtifactLimits::PUT_BYTES,
        ),
        row(
            ArtifactLimits::CALL_PUTS_BOUND,
            artifacts.call_puts.into(),
            small(ArtifactLimits::CALL_PUTS),
        ),
        row(
            ArtifactLimits::CALL_BYTES_BOUND,
            artifacts.call_bytes,
            ArtifactLimits::CALL_BYTES,
        ),
        row(
            ArtifactLimits::CALL_READS_BOUND,
            artifacts.call_reads.into(),
            small(ArtifactLimits::CALL_READS),
        ),
        row(
            ArtifactLimits::RUN_BOUND,
            artifacts.run_bytes,
            ArtifactLimits::RUN_BYTES,
        ),
        row(
            MediaLimits::ITEM_BOUND,
            media.item_bytes,
            MediaLimits::ITEM_BYTES,
        ),
        row(
            MediaLimits::CALL_BOUND,
            media.call_bytes,
            MediaLimits::CALL_BYTES,
        ),
    ];

    let page = reference();
    let table = page
        .split("| Setting | Set with | Default | Bounds |\n")
        .nth(1)
        .unwrap()
        .split("\n\n")
        .next()
        .unwrap();
    let shown: Vec<_> = table
        .lines()
        .skip(1)
        .map(|line| {
            let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
            (
                cells[0].to_owned(),
                cells[2].to_owned(),
                cells[3].to_owned(),
            )
        })
        .collect();
    assert_eq!(shown, expected);
}
