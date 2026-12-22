//! The settings, the recording, the prices and the fallback models that
//! `docs/reference/models.md` shows are the ones the code reads and has. (The examples of the
//! README are documentation tests of the crate.)

use std::collections::BTreeMap;
use std::path::Path;

use reins_core::model::ModelCall;
use reins_models::anthropic::{DEFAULT_BASE_URL, DEFAULT_MODEL, FALLBACK_BETA, FALLBACK_MODELS};
use reins_models::price::{anthropic_price, cost, Tokens, ANTHROPIC_CACHE};
use reins_models::record::{call_key, Recording};
use reins_models::{AnthropicProvider, Env, OpenAiProvider, Price, ReplayProvider};
use reins_protocol::config::ModelBinding;
use reins_protocol::ident::Name;
use serde_json::{json, Map, Value};

fn reference() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference/models.md");
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The JSON blocks of the page.
fn json_blocks(page: &str) -> Vec<Value> {
    page.replace("\r\n", "\n")
        .split("```json\n")
        .skip(1)
        .map(|rest| rest.split("```").next().unwrap())
        .map(|text| serde_json::from_str(text).unwrap_or_else(|error| panic!("{error}: {text}")))
        .collect()
}

/// The one JSON block of the page that has `member`.
fn block_with(page: &str, member: &str) -> Value {
    let mut found = json_blocks(page)
        .into_iter()
        .filter(|block| block.get(member).is_some());
    let block = found.next().unwrap_or_else(|| panic!("no {member}"));
    assert!(found.next().is_none(), "two blocks have {member}");
    block
}

fn call(
    provider: &Name,
    model: Option<String>,
    args: Map<String, Value>,
    options: Option<Map<String, Value>>,
) -> ModelCall {
    ModelCall {
        call: "call_1".parse().unwrap(),
        effect: "run_1/0".parse().unwrap(),
        run: "run_1".parse().unwrap(),
        role: "coder".parse().unwrap(),
        provider: provider.clone(),
        model,
        args,
        options,
        deadline_ms: 1000,
        attempt: 1,
    }
}

#[test]
fn every_json_block_is_checked_here() {
    assert_eq!(json_blocks(&reference()).len(), 3);
}

#[test]
fn the_binding_and_its_options_are_accepted() {
    let models: BTreeMap<Name, ModelBinding> =
        serde_json::from_value(block_with(&reference(), "models")["models"].clone()).unwrap();
    let binding = &models[&"coder".parse::<Name>().unwrap()];
    let args = json!({"messages": [{"role": "user", "content": "Say hello."}]});
    let args = args.as_object().unwrap().clone();

    let first = call(
        &binding.provider,
        binding.model.clone(),
        args.clone(),
        binding.options.clone(),
    );
    let prepared = AnthropicProvider::new()
        .env(Env::from_pairs([("TEAM_KEY", "a key")]))
        .prepare(&first)
        .unwrap();
    assert_eq!(prepared.url, format!("{DEFAULT_BASE_URL}/v1/messages"));
    assert_eq!(prepared.body["output_config"], json!({"effort": "high"}));
    assert_eq!(prepared.api_key_env.as_deref(), Some("TEAM_KEY"));
    assert_eq!(prepared.max_retries, Some(4));

    let next = &binding.fallback.as_ref().unwrap()[0];
    let next = call(
        &next.provider,
        next.model.clone(),
        args,
        next.options.clone(),
    );
    let prepared = OpenAiProvider::new().prepare(&next).unwrap();
    assert_eq!(prepared.url, "http://127.0.0.1:8000/v1/chat/completions");
}

#[test]
fn the_price_option_is_accepted() {
    let prices = block_with(&reference(), "prices");
    let price = Price::from_json(&prices["prices"]["MODEL"]).unwrap();
    let expected = Price::new(3.0, 15.0)
        .with_cache_read(0.3)
        .with_long_context(200_000, 6.0, 22.5);
    assert_eq!(price, expected);
}

#[test]
fn the_recorded_line_can_be_replayed() {
    let line = block_with(&reference(), "v").to_string();
    assert_eq!(ReplayProvider::from_jsonl(&line).unwrap().unused(), 1);
    let recording: Recording = serde_json::from_str(&line).unwrap();
    let call = call(
        &recording.provider.parse().unwrap(),
        recording.model.clone(),
        recording.args.clone(),
        recording.options.clone(),
    );
    assert_eq!(recording.key, call_key(&call));
}

/// The first cells of a table row, without the spaces around them.
fn cells(row: &str) -> Vec<&str> {
    row.trim_matches('|').split('|').map(str::trim).collect()
}

/// The model names in backquotes in `text`.
fn models(text: &str) -> Vec<&str> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter(|name| name.starts_with("claude-"))
        .collect()
}

#[test]
fn the_price_table_is_the_one_in_the_code() {
    let page = reference();
    let mut rows = 0;
    for row in page.lines().filter(|line| line.starts_with("| `claude-")) {
        let cells = cells(row);
        let read = |index: usize| cells[index].parse::<f64>().unwrap();
        // The price of a prompt of a million tokens is one of long prompts where there is one.
        let million = |input: u64, output: u64, cache_read: u64| Tokens {
            input,
            output,
            cache_read,
            ..Tokens::default()
        };
        for model in models(cells[0]) {
            let mut price =
                anthropic_price(model).unwrap_or_else(|| panic!("{model} has no price"));
            match (price.long_context, cells[0].contains("longer prompts")) {
                (Some(_), true) => {}
                (_, false) => price.long_context = None,
                (None, true) => panic!("{model} has one price for every prompt"),
            }
            // Output alone is no long prompt, so its price is read from the table of the code.
            let output = match price.long_context {
                Some(long) => long.output,
                None => cost(&price, &million(0, 1_000_000, 0), ANTHROPIC_CACHE),
            };
            let input = cost(&price, &million(1_000_000, 0, 0), ANTHROPIC_CACHE);
            let cached = cost(&price, &million(0, 0, 1_000_000), ANTHROPIC_CACHE);
            assert_eq!(
                [input, output, cached],
                [read(1), read(2), read(3)],
                "{model}"
            );
        }
        rows += 1;
    }
    assert_eq!(rows, 11);
}

#[test]
fn the_models_with_a_refusal_fallback_are_the_ones_in_the_code() {
    let page = reference();
    let section = page.split("### Refusal fallbacks").nth(1).unwrap();
    let section = section.split("\n### ").next().unwrap();
    assert_eq!(models(section), FALLBACK_MODELS);
    assert!(section.contains(FALLBACK_BETA));
    assert!(page.contains(&format!("`{DEFAULT_MODEL}`")));
}
