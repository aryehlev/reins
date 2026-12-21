//! Structured model calls (section 7.7, revision 1.4): the compiled schemas of `structured`
//! requests, cached per engine, and the check of the answer.

use std::collections::VecDeque;
use std::sync::Mutex;

use reins_protocol::{CompiledSchema, ErrorCode, ErrorObject};
use serde_json::Value;

use crate::error::errors;

/// How many compiled schemas an engine keeps (least recently used first out).
pub(crate) const CAPACITY: usize = 64;

/// The compiled schemas of `structured` requests, keyed by the SHA-256 of the schema's RFC 8785
/// form, at most [`CAPACITY`] of them.
#[derive(Default)]
pub(crate) struct Schemas {
    entries: Mutex<VecDeque<(String, CompiledSchema)>>,
}

impl Schemas {
    /// The compiled `schema`. A schema that does not compile fails the call before it is made:
    /// `validation_failed`, stage `input`, path `/structured/schema`.
    pub(crate) fn compile(&self, schema: &Value) -> Result<CompiledSchema, ErrorObject> {
        let key = crate::hash::sha256_hex(crate::hash::canonical_json(schema).as_bytes());
        {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(index) = entries.iter().position(|(known, _)| *known == key) {
                let entry = entries.remove(index).expect("the index is in range");
                let compiled = entry.1.clone();
                entries.push_back(entry);
                return Ok(compiled);
            }
        }
        let compiled = CompiledSchema::compile(schema).map_err(|reason| {
            errors::validation_failed_at(
                "input",
                "/structured/schema",
                format!("the schema of structured does not compile: {reason}"),
            )
        })?;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !entries.iter().any(|(known, _)| *known == key) {
            if entries.len() >= CAPACITY {
                entries.pop_front();
            }
            entries.push_back((key, compiled.clone()));
        }
        Ok(compiled)
    }

    /// How many schemas are cached.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Check the answer of a call that asked for `structured`: the output must have a member
/// `structured` (else `model_failed`, `data.reason` `no_structured_output`, which fallback
/// bindings retry) that satisfies the schema (else `validation_failed`, stage `output`,
/// `data.path` under `/structured`).
pub(crate) fn check(output: &Value, schema: &CompiledSchema) -> Result<(), ErrorObject> {
    let Some(answer) = output.get("structured") else {
        return Err(ErrorObject::new(
            ErrorCode::ModelFailed,
            "the request asked for a structured answer and the output has none",
        )
        .with_data("reason", "no_structured_output"));
    };
    match schema.validate(answer) {
        Ok(()) => Ok(()),
        Err(issues) => {
            let issue = &issues[0];
            Err(errors::validation_failed_at(
                "output",
                &format!("/structured{}", issue.path),
                format!(
                    "the structured answer does not satisfy its schema: {}",
                    issue.message
                ),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_cache_is_bounded_and_keyed_by_canonical_form() {
        let schemas = Schemas::default();
        for index in 0..(CAPACITY + 10) {
            schemas
                .compile(&json!({"type": "object", "title": format!("s{index}")}))
                .unwrap();
        }
        assert_eq!(schemas.len(), CAPACITY);
        // Member order does not make another entry.
        let before = schemas.len();
        schemas
            .compile(&json!({"title": format!("s{}", CAPACITY + 9), "type": "object"}))
            .unwrap();
        assert_eq!(schemas.len(), before);
    }

    #[test]
    fn answers_are_checked() {
        let schemas = Schemas::default();
        let schema = schemas
            .compile(&json!({"type": "object", "properties": {"verdict": {"enum": ["ok", "bad"]}}, "required": ["verdict"]}))
            .unwrap();
        assert!(check(&json!({"structured": {"verdict": "ok"}}), &schema).is_ok());
        let missing = check(&json!({"text": "ok"}), &schema).unwrap_err();
        assert_eq!(missing.code, ErrorCode::ModelFailed);
        assert_eq!(
            missing.data_member("reason"),
            Some(&json!("no_structured_output"))
        );
        let wrong = check(&json!({"structured": {"verdict": "maybe"}}), &schema).unwrap_err();
        assert_eq!(wrong.code, ErrorCode::ValidationFailed);
        assert_eq!(wrong.data_member("stage"), Some(&json!("output")));
        assert_eq!(
            wrong.data_member("path"),
            Some(&json!("/structured/verdict"))
        );
        let bad = schemas.compile(&json!({"$ref": "https://example.invalid/s.json"}));
        let bad = bad.unwrap_err();
        assert_eq!(bad.data_member("path"), Some(&json!("/structured/schema")));
    }
}
