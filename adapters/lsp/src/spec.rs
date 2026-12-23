//! What a model and a policy are told about the tools.

use reins_protocol::common::{EffectClass, IsolationLevel, JsonSchema, ToolSpec};
use reins_protocol::ident::Name;
use serde_json::json;

use crate::tools::{Question, MAX_LIMIT};

/// What every description ends with.
const PROMISE: &str = "The answer is about the files as they are now. complete is false when \
                       something may be missing; note says why and what to do instead.";

pub(crate) fn spec(question: Question) -> ToolSpec {
    let path = json!({"type": "string", "minLength": 1, "description": "A file of the workspace."});
    let limit = json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT});
    let line = json!({
        "type": "integer",
        "minimum": 1,
        "description": "The line the symbol is on, counted from 1 as workspace.search does."
    });
    let symbol = json!({
        "type": "string",
        "minLength": 1,
        "description": "The name as it stands on that line. Its first place there as a whole word \
                        counts; for a later one put what is directly before it in front: \"= name\"."
    });
    let place = json!({
        "path": {"type": "string"},
        "line": {"type": "integer", "minimum": 1},
        "column": {"type": "integer", "minimum": 1},
        "text": {"type": "string"},
        "external": {"type": "string"}
    });
    let (name, about, input, required, list, item, always) = match question {
        Question::Definition => (
            "code.definition",
            "Find where the symbol on a line is defined, with a language server.",
            json!({"path": path, "line": line, "symbol": symbol}),
            json!(["path", "line", "symbol"]),
            "locations",
            place,
            json!(["line"]),
        ),
        Question::References => (
            "code.references",
            "Find the uses of the symbol on a line, its definition included, with a language \
             server. Unlike a search it finds only this symbol, not others of the same name. Uses \
             through untyped values, in macros, included files and code that is switched off \
             (cfg) may be missing. Ask about a method at its trait, interface or base class too. \
             also_in has the lines with the name, or one an import gives it, that are not \
             counted, at most 10 of a file: another symbol, a comment, or a use the server cannot \
             see. Look there before you rename or remove the symbol.",
            json!({"path": path, "line": line, "symbol": symbol, "limit": limit}),
            json!(["path", "line", "symbol"]),
            "locations",
            place,
            json!(["line"]),
        ),
        Question::Symbols => (
            "code.symbols",
            "List the symbols a file defines (path), or find the definitions in the workspace \
             whose name contains a text (query, ignoring case). Give exactly one of the two.",
            json!({
                "path": path,
                "query": {"type": "string", "minLength": 1},
                "limit": limit,
            }),
            json!([]),
            "symbols",
            json!({
                "name": {"type": "string"},
                "kind": {"type": "string"},
                "container": {"type": "string"},
                "path": {"type": "string"},
                "line": {"type": "integer", "minimum": 1},
                "end_line": {"type": "integer", "minimum": 1}
            }),
            json!(["name", "kind", "path", "line"]),
        ),
        Question::Diagnostics => (
            "code.diagnostics",
            "The errors and warnings of a file, or of the whole workspace without a path, from \
             language servers. A hint while you work: only a check proves that the code is right.",
            json!({"path": path, "limit": limit}),
            json!([]),
            "diagnostics",
            json!({
                "path": {"type": "string"},
                "line": {"type": "integer", "minimum": 1},
                "column": {"type": "integer", "minimum": 1},
                "severity": {"enum": ["error", "warning"]},
                "message": {"type": "string"},
                "code": {"type": "string"},
                "source": {"type": "string"}
            }),
            json!(["path", "line", "column", "severity", "message"]),
        ),
    };
    let input = json!({
        "type": "object",
        "properties": input,
        "required": required,
        "additionalProperties": false,
    });
    let item = json!({
        "type": "object",
        "properties": item,
        "required": always,
        "additionalProperties": false,
    });
    let mut output = json!({
        "type": "object",
        "properties": {
            list: {"type": "array", "items": item},
            "complete": {"type": "boolean"},
            "note": {"type": "string"},
            "more": {"type": "boolean"},
            "revision": {"type": "string"},
        },
        "required": [list, "complete", "revision"],
        "additionalProperties": false,
    });
    if question == Question::References {
        output["properties"]["also_in"] = json!({
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "lines": {"type": "array", "items": {"type": "integer", "minimum": 1}},
                    "more": {"type": "boolean"}
                },
                "required": ["path", "lines"],
                "additionalProperties": false
            },
            "description": "Lines with the name but no place of the list. more: the file has others."
        });
        output["properties"]["also_in_count"] = json!({
            "type": "integer",
            "description": "How many such files there are, when not all are listed."
        });
    }
    // The places of a symbol are in files that the arguments do not name, so a rule with `paths`
    // must not take the path for all that the call touches.
    let whole = matches!(question, Question::Symbols | Question::Diagnostics);
    ToolSpec {
        name: Name::new(name).expect("it is a valid name"),
        description: format!("{about} {PROMISE}"),
        input_schema: JsonSchema::new(input).expect("it is an object"),
        output_schema: Some(JsonSchema::new(output).expect("it is an object")),
        effects: vec![EffectClass::FsRead, EffectClass::Exec],
        idempotent: true,
        isolation: Some(IsolationLevel::Process),
        path_args: whole.then(|| vec!["/path".to_owned()]),
    }
}
