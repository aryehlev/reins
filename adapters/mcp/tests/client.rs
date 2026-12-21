//! The MCP client against the fixture server: version detection, the tool listing, results,
//! errors, cancellation, deadlines, progress and servers that misbehave.

mod support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reins_core::call::{CancelToken, DeltaSink};
use reins_core::store::Store;
use reins_core::tool::Tool;
use reins_mcp::{Era, PROTOCOL_VERSION};
use reins_protocol::common::EffectClass;
use reins_protocol::schema::CompiledSchema;
use reins_protocol::ErrorCode;
use serde_json::{json, Value};
use support::*;

fn text_of(value: &Value) -> &str {
    value["content"][0]["text"].as_str().unwrap()
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_modern_server_is_spoken_to_statelessly_and_its_tools_are_offered() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let info = fx.server.info().unwrap();
    assert_eq!(info.era, Era::Modern);
    assert_eq!(info.protocol_version, PROTOCOL_VERSION);
    assert_eq!(info.server.unwrap()["name"], "fixture");
    assert_eq!(info.instructions.as_deref(), Some("Use echo to test."));

    let names: BTreeSet<String> = fx
        .server
        .tools()
        .iter()
        .map(|tool| tool.spec().name.as_str().to_owned())
        .collect();
    assert!(names.contains("mcp.fx.echo"));
    assert!(names.contains("mcp.fx.dotted.name"), "{names:?}");
    let skipped: BTreeSet<String> = fx
        .server
        .skipped()
        .into_iter()
        .map(|skipped| skipped.name)
        .collect();
    assert_eq!(
        skipped,
        ["bad name!", "dup", "remote_ref", "not_object", "no_schema"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
    );
    assert!(names.iter().all(|name| !name.contains("dup")));
    assert!(fx.said("does not offer the tool remote_ref"));

    // The specification: the server's description and schema, every effect class, not
    // idempotent, and an output schema of the whole value whose `structured` is the server's
    // output schema (which the adapter checks too).
    let echo = fx.tool("echo");
    let spec = echo.spec();
    assert_eq!(spec.description, "Echo the text back.");
    assert_eq!(
        spec.input_schema.as_value(),
        &json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]})
    );
    assert_eq!(spec.effects, EffectClass::ALL.to_vec());
    assert!(!spec.idempotent);
    let output = spec.output_schema.as_ref().unwrap().as_value();
    assert_eq!(
        output["$defs"]["mcp_output"],
        json!({"type": "object", "properties": {"echo": {"type": "string"}}, "required": ["echo"]})
    );
    assert_eq!(
        output["properties"]["structured"]["$ref"],
        "#/$defs/mcp_output"
    );
    assert!(fx.tool("add").spec().output_schema.is_none());
    assert_eq!(fx.tool("titled").spec().description, "Only a title");

    // Annotations are kept, and change nothing.
    let peek = fx.tool("peek");
    assert_eq!(peek.annotations().unwrap()["readOnlyHint"], true);
    assert_eq!(peek.spec().effects, EffectClass::ALL.to_vec());

    // Every request carries the protocol metadata of 2026-07-28; there is no initialize.
    assert_eq!(
        invoke(&echo, json!({"text": "hi"})).await.unwrap()["structured"],
        json!({"echo": "hi"})
    );
    assert!(fx.requests("initialize").is_empty());
    for method in ["server/discover", "tools/list", "tools/call"] {
        let requests = fx.requests(method);
        assert!(!requests.is_empty(), "{method}");
        for request in requests {
            let meta = &request["meta"];
            assert_eq!(
                meta["io.modelcontextprotocol/protocolVersion"],
                PROTOCOL_VERSION
            );
            assert_eq!(
                meta["io.modelcontextprotocol/clientCapabilities"],
                json!({})
            );
            assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "reins");
        }
    }
    let call = &fx.requests("tools/call")[0];
    assert_eq!(call["params"]["name"], "echo");
    assert_eq!(call["params"]["arguments"], json!({"text": "hi"}));
    assert_eq!(call["meta"]["progressToken"], call["id"]);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_legacy_server_gets_initialize_once_the_probe_fails() {
    if !python() {
        return;
    }
    let fx = started(&["--era", "legacy"]).await;
    let info = fx.server.info().unwrap();
    assert_eq!(info.era, Era::Legacy);
    assert_eq!(info.protocol_version, "2025-11-25");
    assert_eq!(info.server.unwrap()["name"], "fixture-legacy");
    assert_eq!(info.instructions.as_deref(), Some("Legacy instructions."));
    let order: Vec<String> = fx
        .events()
        .iter()
        .filter_map(|event| event["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        order,
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list"
        ]
    );
    let initialize = &fx.requests("initialize")[0]["params"];
    assert_eq!(initialize["protocolVersion"], "2025-11-25");
    assert_eq!(initialize["capabilities"], json!({}));
    assert_eq!(initialize["clientInfo"]["name"], "reins");
    // Legacy requests carry no metadata of the modern revision.
    let value = invoke(&fx.tool("add"), json!({"a": 2, "b": 3}))
        .await
        .unwrap();
    assert_eq!(text_of(&value), "5");
    let call = &fx.requests("tools/call")[0];
    let meta = call["meta"].as_object().unwrap();
    assert_eq!(meta.keys().collect::<Vec<_>>(), ["progressToken"]);
    assert!(fx.said("a legacy server; sending initialize"));
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_legacy_server_that_ignores_the_probe_is_detected_by_the_timeout() {
    if !python() {
        return;
    }
    let fx = server_with(
        &["--era", "legacy", "--probe", "silent"],
        json!({}),
        |options| {
            options.probe_ms = 300;
        },
    );
    fx.server.start().await.unwrap();
    assert_eq!(fx.server.info().unwrap().era, Era::Legacy);
    assert!(fx.said("no answer within 300 ms"));
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_legacy_server_that_exits_on_the_probe_is_started_again_for_initialize() {
    if !python() {
        return;
    }
    let fx = started(&["--era", "legacy", "--probe", "exit"]).await;
    assert_eq!(fx.server.info().unwrap().era, Era::Legacy);
    assert_eq!(fx.server.starts(), 2);
    assert_eq!(
        text_of(
            &invoke(&fx.tool("add"), json!({"a": 1, "b": 1}))
                .await
                .unwrap()
        ),
        "2"
    );
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn every_legacy_revision_is_accepted_and_others_are_refused() {
    if !python() {
        return;
    }
    for version in ["2025-06-18", "2025-03-26", "2024-11-05"] {
        let fx = started(&["--era", "legacy", "--legacy-version", version]).await;
        assert_eq!(fx.server.info().unwrap().protocol_version, version);
        fx.server.stop().await;
    }
    let fx = server(&["--era", "legacy", "--legacy-version", "2023-01-01"]);
    let error = fx.server.start().await.unwrap_err();
    assert!(error.message.contains("2023-01-01"), "{error}");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_modern_server_without_this_revision_is_not_asked_for_initialize() {
    if !python() {
        return;
    }
    // The probe is refused with UnsupportedProtocolVersionError.
    let fx = server(&[
        "--era",
        "dual",
        "--probe",
        "unsupported",
        "--supported",
        "2026-11-18",
    ]);
    let error = fx.server.start().await.unwrap_err();
    assert!(
        error.message.contains("does not support MCP 2026-07-28"),
        "{error}"
    );
    assert!(error.message.contains("2026-11-18"), "{error}");
    assert!(fx.requests("initialize").is_empty());
    // The probe is answered, without this revision.
    let fx = server(&["--era", "dual", "--supported", "2026-11-18"]);
    let error = fx.server.start().await.unwrap_err();
    assert!(error.message.contains("2026-11-18"), "{error}");
    assert!(fx.requests("initialize").is_empty());
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_tool_listing_is_read_page_by_page() {
    if !python() {
        return;
    }
    let paged = started(&["--page-size", "3"]).await;
    let whole = started(&[]).await;
    assert_eq!(paged.server.tools().len(), whole.server.tools().len());
    assert!(paged.requests("tools/list").len() > 5);
    paged.server.stop().await;
    whole.server.stop().await;

    let repeating = server(&["--repeat-cursor"]);
    let error = repeating.server.start().await.unwrap_err();
    assert!(error.message.contains("came back again"), "{error}");

    let refusing = server(&["--list-error"]);
    let error = refusing.server.start().await.unwrap_err();
    assert!(error.message.contains("refused tools/list"), "{error}");

    let toolless = started(&["--no-tools"]).await;
    assert!(toolless.server.tools().is_empty());
    assert!(toolless.requests("tools/list").is_empty());
    toolless.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn content_blocks_become_the_value() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let value = invoke(&fx.tool("echo"), json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(
        value,
        json!({"content": [{"type": "text", "text": "hi"}], "structured": {"echo": "hi"}})
    );
    let value = invoke(&fx.tool("unicode"), json!({})).await.unwrap();
    assert_eq!(
        text_of(&value),
        "h\u{e9}llo \u{2028} \u{65e5}\u{672c} \u{1F600}"
    );
    let value = invoke(&fx.tool("resource"), json!({})).await.unwrap();
    assert_eq!(
        value["content"],
        json!([
            {"type": "resource", "uri": "file:///notes.txt", "media_type": "text/plain", "text": "notes"},
            {"type": "resource", "uri": "file:///blob.bin", "data": "AAE="},
            {
                "type": "resource_link", "uri": "file:///src/main.rs", "name": "main.rs",
                "description": "Entry point", "media_type": "text/x-rust", "size": 1234,
                "annotations": {"last_modified": "2026-01-01T00:00:00Z"}
            }
        ])
    );
    let value = invoke(&fx.tool("image"), json!({"bytes": 256}))
        .await
        .unwrap();
    let image = &value["content"][0];
    assert_eq!(image["type"], "image");
    assert_eq!(image["media_type"], "image/png");
    assert_eq!(image["data"].as_str().unwrap().len(), 344);
    assert_eq!(
        image["annotations"],
        json!({"audience": ["user"], "priority": 0.5})
    );
    let value = invoke(&fx.tool("unknown_block"), json!({})).await.unwrap();
    assert_eq!(
        value["content"],
        json!([{"type": "x_custom", "payload": {"a": 1}}])
    );
    fx.server.stop().await;
}

/// The deprecated store of `McpOptions::artifacts`, for a call without an artifacts handle.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[allow(deprecated)]
async fn large_content_goes_behind_artifacts() {
    if !python() {
        return;
    }
    let store = store_with_run().await;
    let fx = server_with(&[], json!({}), |options| {
        options.artifacts = Some(store.clone() as Arc<dyn Store>);
        options.max_inline_bytes = 4096;
    });
    fx.server.start().await.unwrap();
    let value = invoke(&fx.tool("big"), json!({"bytes": 100_000}))
        .await
        .unwrap();
    let block = &value["content"][0];
    assert_eq!(block["truncated"], true);
    assert_eq!(block["bytes"], 100_000);
    assert_eq!(block["text"].as_str().unwrap(), "x".repeat(1024));
    assert_eq!(block["artifact"]["kind"], "text");
    let reference = block["artifact"]["ref"].as_str().unwrap();
    let stored = store.artifact(&run(), reference).await.unwrap().unwrap();
    assert_eq!(stored.content, "x".repeat(100_000).into_bytes());

    let value = invoke(&fx.tool("image"), json!({"bytes": 8192}))
        .await
        .unwrap();
    let image = &value["content"][0];
    assert!(image.get("data").is_none());
    assert_eq!(image["bytes"], 8192);
    assert_eq!(image["artifact"]["kind"], "binary");
    assert_eq!(image["artifact"]["media_type"], "image/png");
    let reference = image["artifact"]["ref"].as_str().unwrap();
    let stored = store.artifact(&run(), reference).await.unwrap().unwrap();
    let expected: Vec<u8> = (0..=255u8).cycle().take(8192).collect();
    assert_eq!(stored.content, expected);

    // Small content stays inline.
    let value = invoke(&fx.tool("echo"), json!({"text": "short"}))
        .await
        .unwrap();
    assert_eq!(
        value["content"][0],
        json!({"type": "text", "text": "short"})
    );
    // Structured content is placed first; when it does not fit, it is an artifact too.
    let long = "y".repeat(5000);
    let value = invoke(&fx.tool("echo"), json!({"text": long}))
        .await
        .unwrap();
    assert!(value.get("structured").is_none());
    assert_eq!(value["structured_artifact"]["kind"], "json");
    let reference = value["structured_artifact"]["ref"].as_str().unwrap();
    let stored = store.artifact(&run(), reference).await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&stored.content).unwrap(),
        json!({"echo": long})
    );
    assert_eq!(value["content"][0]["truncated"], true);
    fx.server.stop().await;

    // A store that refuses the artifact: the content stays inline.
    let empty = Arc::new(reins_core::store::MemoryStore::new());
    let fx = server_with(&[], json!({}), |options| {
        options.artifacts = Some(empty.clone() as Arc<dyn Store>);
        options.max_inline_bytes = 4096;
    });
    fx.server.start().await.unwrap();
    let value = invoke(&fx.tool("big"), json!({"bytes": 10_000}))
        .await
        .unwrap();
    assert_eq!(value["content"][0]["text"].as_str().unwrap().len(), 10_000);
    assert!(fx.said("could not be stored as an artifact"));
    fx.server.stop().await;

    // Without a store, everything stays inline.
    let fx = server_with(&[], json!({}), |options| options.max_inline_bytes = 4096);
    fx.server.start().await.unwrap();
    let value = invoke(&fx.tool("big"), json!({"bytes": 100_000}))
        .await
        .unwrap();
    assert_eq!(value["content"][0]["text"].as_str().unwrap().len(), 100_000);
    fx.server.stop().await;
}

/// Revision 1.4 (S4): large content goes through the call's artifacts handle
/// (`ToolCall::artifacts`), preferred over the deprecated `McpOptions::artifacts` store, and the
/// handle's bounds apply: content over `artifacts.put_bytes` stays inline, with a diagnostic.
#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
#[allow(deprecated)]
async fn large_result_spills_through_the_call_handle() {
    use reins_core::artifacts::{ArtifactLimits, Artifacts, RunUsage};

    if !python() {
        return;
    }
    let store = store_with_run().await;
    // The deprecated store has no run, so an artifact put there would fail: the handle is used.
    let unused = Arc::new(reins_core::store::MemoryStore::new());
    let fx = server_with(&[], json!({}), |options| {
        options.artifacts = Some(unused.clone() as Arc<dyn Store>);
        options.max_inline_bytes = 4096;
    });
    fx.server.start().await.unwrap();
    let handle = |limits: ArtifactLimits| {
        Artifacts::new(
            store.clone() as Arc<dyn Store>,
            run(),
            "call_1",
            limits,
            RunUsage::new(),
        )
    };
    let tool = fx.tool("big");
    let artifacts = handle(ArtifactLimits::default());
    let mut spilled = call(&tool, json!({"bytes": 100_000}), 30_000);
    spilled.artifacts = Some(artifacts.clone());
    let value = tool
        .invoke(spilled, DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap()
        .value;
    let block = &value["content"][0];
    assert_eq!(block["truncated"], true);
    assert_eq!(block["artifact"]["kind"], "text");
    let reference = block["artifact"]["ref"].as_str().unwrap();
    assert_eq!(
        artifacts
            .created()
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>(),
        [reference]
    );
    let stored = store.artifact(&run(), reference).await.unwrap().unwrap();
    assert_eq!(stored.content, "x".repeat(100_000).into_bytes());
    assert!(!fx.said("could not be stored as an artifact"));

    // The handle's bounds: 100 000 bytes are over a put_bytes of 4096.
    let small = handle(ArtifactLimits::default().with_put_bytes(4096));
    let mut bounded = call(&tool, json!({"bytes": 100_000}), 30_000);
    bounded.artifacts = Some(small.clone());
    let value = tool
        .invoke(bounded, DeltaSink::discard(), CancelToken::new())
        .await
        .unwrap()
        .value;
    assert_eq!(value["content"][0]["text"].as_str().unwrap().len(), 100_000);
    assert!(small.created().is_empty());
    assert!(fx.said("could not be stored as an artifact"));
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn output_schema_wraps_the_servers_schema() {
    if !python() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // The server's schema refers to its own definitions, to an anchor and to its root.
    let server_schema = json!({
        "$id": "https://example.com/report.json",
        "type": "object",
        "$defs": {
            "finding": {
                "type": "object",
                "properties": {"line": {"type": "integer"}, "tags": {"type": "array", "items": {"$ref": "#tag"}}},
                "required": ["line"],
            },
            "tag": {"$anchor": "tag", "type": "string", "maxLength": 8},
        },
        "properties": {
            "findings": {"type": "array", "items": {"$ref": "#/$defs/finding"}},
            "previous": {"$ref": "#"},
        },
        "required": ["findings"],
    });
    let tools = json!([{"name": "structured", "inputSchema": {"type": "object"}, "outputSchema": server_schema}]);
    let file = listing(dir.path(), &tools);
    let fx = hostile(&["--tools", &file]);
    fx.server.start().await.unwrap();
    let tool = fx.tool("structured");
    let declared = tool.spec().output_schema.clone().expect("an output schema");
    let compiled = CompiledSchema::compile(declared.as_value()).unwrap();
    assert!(compiled.reports_details());

    // A real value of the tool satisfies it.
    let structured = json!({
        "findings": [{"line": 3, "tags": ["style"]}],
        "previous": {"findings": [{"line": 1}]},
    });
    let value = invoke(&tool, json!({"value": structured})).await.unwrap();
    assert_eq!(value["structured"], structured);
    assert_eq!(compiled.validate(&value), Ok(()));

    // A value whose structured content breaks the server's schema does not, wherever the
    // break is: in a definition, behind the anchor, or one level down through the root.
    for (pointer, broken) in [
        ("/structured/findings/0/line", json!("three")),
        ("/structured/findings/0/tags/0", json!("far too long")),
        ("/structured/previous/findings", json!("none")),
    ] {
        let mut wrong = value.clone();
        *wrong.pointer_mut(pointer).unwrap() = broken;
        let issues = compiled.validate(&wrong).unwrap_err();
        assert!(
            issues
                .iter()
                .all(|issue| issue.path.starts_with("/structured")),
            "{pointer}: {issues:?}"
        );
    }
    // Members the adapter never returns are refused; content is required.
    let mut extra = value.clone();
    extra["other"] = json!(1);
    assert!(!compiled.is_valid(&extra));
    assert!(!compiled.is_valid(&json!({"structured": structured})));
    // A spilled structured content or more content is accepted as an object.
    assert!(compiled.is_valid(&json!({"content": [], "structured_artifact": {"artifact": "x"}, "more_content": {"blocks": 2}})));

    // The adapter still checks the structured content itself.
    let error = invoke(&tool, json!({"value": {"findings": [{"line": "x"}]}}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed, "{error:?}");
    assert_eq!(error.data.as_ref().unwrap()["path"], "/findings/0/line");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn tool_errors_carry_the_servers_words() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let error = invoke(&fx.tool("fail"), json!({"path": "/missing.txt"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert!(
        error
            .message
            .contains("the file does not exist: /missing.txt"),
        "{}",
        error.message
    );
    assert_eq!(error.data_member("server").unwrap(), "fx");
    assert_eq!(error.data_member("tool").unwrap(), "fail");
    assert_eq!(
        error.data_member("content").unwrap(),
        &json!([{"type": "text", "text": "the file does not exist: /missing.txt"}])
    );

    let error = invoke(&fx.tool("rpc_error"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert!(
        error.message.contains("the backend is down"),
        "{}",
        error.message
    );
    assert_eq!(
        error.data_member("rpc_error").unwrap(),
        &json!({"code": -32000, "message": "the backend is down", "data": {"retry_after": 5}})
    );

    let error = invoke(&fx.tool("bad_args"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ValidationFailed);
    assert_eq!(error.data_member("stage").unwrap(), "input");
    assert!(
        error.message.contains("argument path must be absolute"),
        "{}",
        error.message
    );

    for tool in ["bad_structured", "no_structured"] {
        let error = invoke(&fx.tool(tool), json!({})).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed, "{tool}");
        assert_eq!(error.data_member("stage").unwrap(), "output", "{tool}");
    }

    for tool in ["bad_result", "bad_base64", "both"] {
        let error = invoke(&fx.tool(tool), json!({})).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ToolFailed, "{tool}");
        let cause = error.cause().unwrap();
        assert_eq!(cause.code, ErrorCode::InvalidMessage, "{tool}");
    }

    // It keeps answering with an InputRequiredResult that asks for nothing but holds a request
    // state: the call is made again with the state, at most input_rounds (8) times.
    let error = invoke(&fx.tool("input_required"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(
        error.data_member("reason").unwrap(),
        "input_rounds_exceeded"
    );
    assert_eq!(error.data_member("limit").unwrap(), 8);
    assert_eq!(
        error.data_member("bound").unwrap(),
        "mcp.servers.fx.input_rounds"
    );

    // None of this stopped the server.
    assert_eq!(fx.server.starts(), 1);
    assert_eq!(
        invoke(&fx.tool("echo"), json!({"text": "still"}))
            .await
            .unwrap()["structured"],
        json!({"echo": "still"})
    );
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_cancelled_call_is_cancelled_at_the_server() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let slow = fx.tool("slow");
    let cancel = CancelToken::new();
    let calling = {
        let (slow, cancel) = (slow.clone(), cancel.clone());
        tokio::spawn(async move {
            slow.invoke(
                call(&slow, json!({"ms": 60000}), 60_000),
                DeltaSink::discard(),
                cancel,
            )
            .await
        })
    };
    eventually("the call reaches the server", || {
        !fx.requests("tools/call").is_empty()
    })
    .await;
    let began = Instant::now();
    cancel.cancel();
    let error = calling.await.unwrap().unwrap_err();
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_eq!(error.code, ErrorCode::Cancelled);
    let id = fx.requests("tools/call")[0]["id"].clone();
    eventually("the server stops the call", || {
        fx.events()
            .iter()
            .any(|event| event["event"] == "stopped" && event["id"] == id)
    })
    .await;
    let cancelled: Vec<Value> = fx
        .events()
        .into_iter()
        .filter(|event| event["event"] == "cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["id"], id);
    assert_eq!(cancelled[0]["reason"], "the call was cancelled");
    // The server goes on serving.
    assert_eq!(
        text_of(
            &invoke(&fx.tool("add"), json!({"a": 1, "b": 2}))
                .await
                .unwrap()
        ),
        "3"
    );
    assert_eq!(fx.server.starts(), 1);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_call_past_its_deadline_is_cancelled_and_fails() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let slow = fx.tool("slow");
    let began = Instant::now();
    let error = slow
        .invoke(
            call(&slow, json!({"ms": 60000}), 300),
            DeltaSink::discard(),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
    assert!(began.elapsed() >= Duration::from_millis(300));
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    assert_eq!(error.data_member("deadline_ms").unwrap(), 300);
    eventually("the server hears of it", || {
        fx.events().iter().any(|event| {
            event["event"] == "cancelled" && event["reason"] == "the deadline of the call passed"
        })
    })
    .await;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn progress_notifications_reach_the_progress_sink() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let tool = fx.tool("progress");
    let deltas = Arc::new(Mutex::new(Vec::new()));
    let sink = {
        let deltas = deltas.clone();
        DeltaSink::new(move |delta| deltas.lock().unwrap().push(delta))
    };
    let value = tool
        .invoke(call(&tool, json!({}), 30_000), sink, CancelToken::new())
        .await
        .unwrap()
        .value;
    assert_eq!(text_of(&value), "progressed");
    assert_eq!(
        *deltas.lock().unwrap(),
        vec![
            json!({"progress": 1, "total": 3, "message": "step 1"}),
            json!({"progress": 2, "total": 3, "message": "step 2"}),
            json!({"progress": 3, "total": 3, "message": "step 3"}),
        ]
    );
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn requests_from_the_server_are_answered_and_notifications_logged() {
    if !python() {
        return;
    }
    let fx = started(&["--era", "legacy"]).await;
    let value = invoke(&fx.tool("server_request"), json!({})).await.unwrap();
    let answers: Value = serde_json::from_str(text_of(&value)).unwrap();
    assert_eq!(answers["s1"]["error"]["code"], -32601);
    assert_eq!(answers["s2"]["result"], json!({}));
    assert!(fx.said("sent the request \"roots/list\""));

    assert_eq!(
        text_of(&invoke(&fx.tool("log"), json!({})).await.unwrap()),
        "logged"
    );
    assert!(fx.said("log warning fx: careful"), "{:?}", fx.lines());

    assert_eq!(
        text_of(&invoke(&fx.tool("late"), json!({})).await.unwrap()),
        "on time"
    );
    assert!(fx.said("discarded a response for the id 999999"));
    assert_eq!(fx.server.starts(), 1);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn batches_are_accepted_from_2025_03_26_servers_only() {
    if !python() {
        return;
    }
    let fx = started(&[
        "--era",
        "legacy",
        "--legacy-version",
        "2025-03-26",
        "--batch",
    ])
    .await;
    assert_eq!(
        text_of(
            &invoke(&fx.tool("add"), json!({"a": 1, "b": 1}))
                .await
                .unwrap()
        ),
        "2"
    );
    fx.server.stop().await;

    let fx = started(&["--era", "legacy", "--batch"]).await;
    let error = invoke(&fx.tool("add"), json!({"a": 1, "b": 1}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    assert!(
        error
            .message
            .contains("batches exist only in MCP 2025-03-26"),
        "{}",
        error.message
    );
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn garbage_on_stdout_ends_the_connection() {
    if !python() {
        return;
    }
    // Not idempotent: whether the call took effect is unknown.
    let fx = started(&[]).await;
    let first = fx.server.pid().await.unwrap();
    let error = invoke(&fx.tool("garbage"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    assert!(
        error.message.contains("not a JSON-RPC message"),
        "{}",
        error.message
    );
    #[cfg(target_os = "linux")]
    eventually("the server is killed", || gone(first)).await;
    // The next call starts a new process.
    assert_eq!(
        text_of(
            &invoke(&fx.tool("add"), json!({"a": 1, "b": 1}))
                .await
                .unwrap()
        ),
        "2"
    );
    assert_eq!(fx.server.starts(), 2);
    assert_ne!(fx.server.pid().await.unwrap(), first);
    fx.server.stop().await;

    // Idempotent: sent once more, then given up.
    let fx = server_with(&[], json!({"idempotent": true}), |_| {});
    fx.server.start().await.unwrap();
    let error = invoke(&fx.tool("garbage"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ToolFailed);
    assert_eq!(error.data_member("reason").unwrap(), "server_exited");
    assert!(error.is_retryable());
    assert_eq!(fx.server.starts(), 2);
    fx.server.stop().await;

    // Garbage before the handshake: the server cannot be started.
    let fx = server(&["--noise"]);
    let error = fx.server.start().await.unwrap_err();
    assert!(error.message.contains("not a JSON-RPC message"), "{error}");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_server_that_dies_during_a_call() {
    if !python() {
        return;
    }
    // Not idempotent: unknown_outcome, and the next call gets a new process.
    let fx = started(&[]).await;
    let error = invoke(&fx.tool("crash"), json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    assert!(error.message.contains("exited"), "{}", error.message);
    assert_eq!(
        text_of(
            &invoke(&fx.tool("add"), json!({"a": 2, "b": 2}))
                .await
                .unwrap()
        ),
        "4"
    );
    assert_eq!(fx.server.starts(), 2);
    fx.server.stop().await;

    // Idempotent: the call is sent again to a new process, and succeeds there.
    let fx = server_with(
        &[],
        json!({"tools": {"crash_once": {"idempotent": true}}}),
        |_| {},
    );
    fx.server.start().await.unwrap();
    assert!(fx.tool("crash_once").spec().idempotent);
    assert!(!fx.tool("crash").spec().idempotent);
    assert_eq!(
        text_of(&invoke(&fx.tool("crash_once"), json!({})).await.unwrap()),
        "survived"
    );
    assert_eq!(fx.server.starts(), 2);
    fx.server.stop().await;

    // A server that closes its output in the middle of a call.
    let fx = started(&[]).await;
    #[cfg(target_os = "linux")]
    let first = fx.server.pid().await.unwrap();
    let error = invoke(&fx.tool("exit_stdout"), json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UnknownOutcome);
    #[cfg(target_os = "linux")]
    eventually("the server that closed its output is ended", || gone(first)).await;
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_server_that_cannot_start() {
    if !python() {
        return;
    }
    let lines = Arc::new(Mutex::new(Vec::new()));
    let config = serde_json::from_value(json!({"command": ["python3", "-c", "import sys; sys.stderr.write('no luck\\n'); sys.exit(4)"]})).unwrap();
    let server = reins_mcp::McpServer::new("dead", config, options(&lines)).unwrap();
    let error = server.start().await.unwrap_err();
    assert!(error.message.contains("exited"), "{error}");
    eventually("its standard error is passed on", || {
        lines
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("stderr: no luck"))
    })
    .await;

    let fx = server_with(&["--start-delay-ms", "5000"], json!({}), |options| {
        options.init_ms = 300
    });
    let began = Instant::now();
    let error = fx.server.start().await.unwrap_err();
    assert!(
        error.message.contains("did not start within 300 ms"),
        "{error}"
    );
    assert!(began.elapsed() < Duration::from_secs(3));

    let config = serde_json::from_value(json!({"command": ["no-such-program-of-reins"]})).unwrap();
    let error = reins_mcp::McpServer::new("missing", config, options(&lines)).unwrap_err();
    assert_eq!(error.path, "/command/0");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn calls_run_concurrently_on_one_process() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let mut calls = Vec::new();
    for index in 0..8 {
        let echo = fx.tool("echo");
        let slow = fx.tool("slow");
        calls.push(tokio::spawn(async move {
            let slept = invoke(&slow, json!({"ms": 200})).await.unwrap();
            let echoed = invoke(&echo, json!({"text": format!("call {index}")}))
                .await
                .unwrap();
            (slept, echoed)
        }));
    }
    let began = Instant::now();
    for (index, call) in calls.into_iter().enumerate() {
        let (slept, echoed) = call.await.unwrap();
        assert_eq!(text_of(&slept), "done");
        assert_eq!(echoed["structured"]["echo"], format!("call {index}"));
    }
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the slow calls overlapped"
    );
    assert_eq!(fx.server.starts(), 1);
    fx.server.stop().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn a_stopped_server_takes_no_calls() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let slow = fx.tool("slow");
    let calling = {
        let slow = slow.clone();
        tokio::spawn(async move { invoke(&slow, json!({"ms": 60000})).await })
    };
    eventually("the call reaches the server", || {
        !fx.requests("tools/call").is_empty()
    })
    .await;
    fx.server.stop().await;
    let error = calling.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    let error = invoke(&fx.tool("echo"), json!({"text": "x"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(fx.server.start().await.is_err());
    assert!(
        fx.events().iter().any(|event| event["event"] == "eof"),
        "the input was closed"
    );
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn the_program_gets_its_arguments_verbatim_and_only_the_baseline_environment() {
    if !python() {
        return;
    }
    let path = std::env::var_os("PATH").unwrap();
    let fx = server_with(
        &["--", "$HOME; echo injected | cat", "*", "`id`"],
        json!({"env": {"LITERAL": "one two", "COPIED": {"from": "SOURCE_ONLY"}, "HOME": "/override"}}),
        move |options| {
            *options = options.clone().with_environment(move |name| match name {
                "PATH" => Some(path.clone()),
                "HOME" => Some("/home/nobody".into()),
                "LANG" => Some("C.UTF-8".into()),
                "LC_ALL" => Some("C.UTF-8".into()),
                "SOURCE_ONLY" => Some("copied value".into()),
                "UNRELATED" => Some("must not leak".into()),
                _ => None,
            });
        },
    );
    fx.server.start().await.unwrap();
    let value = invoke(&fx.tool("env"), json!({})).await.unwrap();
    let reported: Value = serde_json::from_str(text_of(&value)).unwrap();
    let argv: Vec<&str> = reported["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        &argv[argv.len() - 3..],
        ["$HOME; echo injected | cat", "*", "`id`"]
    );
    let env = reported["env"].as_object().unwrap();
    let mut keys: BTreeSet<&str> = env.keys().map(String::as_str).collect();
    // macOS sets it in every process.
    keys.remove("__CF_USER_TEXT_ENCODING");
    assert_eq!(
        keys,
        BTreeSet::from(["PATH", "HOME", "LANG", "LC_ALL", "LITERAL", "COPIED"]),
        "{env:?}"
    );
    assert_eq!(env["HOME"], "/override");
    assert_eq!(env["LITERAL"], "one two");
    assert_eq!(env["COPIED"], "copied value");
    fx.server.stop().await;

    let lines = Arc::new(Mutex::new(Vec::new()));
    let config = serde_json::from_value(json!({
        "command": ["python3", "-c", "pass"],
        "env": {"X": {"from": "REINS_MCP_TEST_SURELY_UNSET"}}
    }))
    .unwrap();
    let error = reins_mcp::McpServer::new("fx", config, options(&lines)).unwrap_err();
    assert_eq!(error.path, "/env/X");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_a_server_ends_its_whole_process_group() {
    if !python() {
        return;
    }
    // Processes the server started.
    let fx = started(&[]).await;
    let server = fx.server.pid().await.unwrap();
    let value = invoke(&fx.tool("spawn_child"), json!({})).await.unwrap();
    let child = serde_json::from_str::<Value>(text_of(&value)).unwrap()["child"]
        .as_u64()
        .unwrap() as u32;
    assert!(!gone(child));
    fx.server.stop().await;
    assert!(gone(server));
    eventually("the server's child is killed", || gone(child)).await;

    // A server that keeps running after its input is closed gets SIGTERM.
    let fx = started(&["--linger"]).await;
    let pid = fx.server.pid().await.unwrap();
    let began = Instant::now();
    fx.server.stop().await;
    assert!(gone(pid));
    assert!(began.elapsed() >= Duration::from_millis(500));
    assert!(fx.events().iter().any(|event| event["event"] == "eof"));

    // One that ignores SIGTERM too gets SIGKILL.
    let fx = started(&["--linger", "--ignore-term"]).await;
    let pid = fx.server.pid().await.unwrap();
    let began = Instant::now();
    fx.server.stop().await;
    assert!(gone(pid));
    assert!(began.elapsed() >= Duration::from_millis(1000));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "python3 fixtures (Windows installs python or py)")]
async fn dropping_the_server_kills_its_process() {
    if !python() {
        return;
    }
    let fx = started(&[]).await;
    let pid = fx.server.pid().await.unwrap();
    drop(fx.server);
    #[cfg(target_os = "linux")]
    eventually("the process is killed", || gone(pid)).await;
    let _ = pid;
}
