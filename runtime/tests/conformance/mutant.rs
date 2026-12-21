//! Deliberately broken runtimes, to show that the suite notices a runtime that misbehaves.
//!
//! A mutant is the real `reins-runtime` binary whose output passes through a [`Mutation`] on
//! its way to the host: each mutation models one defect a runtime could have (it drops the end
//! of a subscription, mangles text that is not ASCII, forgets the signals of a decide request,
//! reports the wrong error for an unsupported version, reports a denial as a failure, loses an
//! event of the log, forgets the run information of a decide request, shows an observer what it
//! must not see). [`MUTANTS`] names, for each, scenarios that must fail against it; the
//! `mutants_are_caught` test checks that they do, and that the same scenarios pass through the
//! relay when it changes nothing (so the relay itself is not what fails them).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};

use serde_json::Value;

/// A change to one message the runtime wrote; `false` drops the message.
pub type Mutation = fn(&mut Value) -> bool;

/// A mutant: its name, its mutation, and scenarios that must fail against it.
pub struct Mutant {
    pub name: &'static str,
    pub mutation: Mutation,
    pub kills: &'static [&'static str],
}

pub const MUTANTS: &[Mutant] = &[
    Mutant {
        name: "drops the end of a subscription",
        mutation: drop_end,
        kills: &["results-subscribe-end"],
    },
    Mutant {
        name: "mangles text that is not ASCII",
        mutation: mangle_non_ascii,
        kills: &["payloads-unicode"],
    },
    Mutant {
        name: "forgets the signals of a decide request",
        mutation: forget_signals,
        kills: &["signals-step-boundary"],
    },
    Mutant {
        name: "reports an unsupported version as an internal error",
        mutation: misreport_version,
        kills: &["version-mismatch"],
    },
    Mutant {
        name: "reports a denial as a tool failure",
        mutation: weaken_denials,
        kills: &[
            "permissions-grants",
            "permissions-host-denies-writes",
            "permissions-static-denies-writes",
            "permissions-static-grants",
        ],
    },
    Mutant {
        name: "loses the first event of a page of the log",
        mutation: skip_first_event,
        kills: &["results-events-cursor"],
    },
    Mutant {
        name: "forgets the run information of a decide request",
        mutation: forget_run_info,
        kills: &["host-extensions-run-info"],
    },
    Mutant {
        name: "shows an observer the arguments of a tool call",
        mutation: unredact_observed,
        kills: &["host-extensions-observer"],
    },
];

/// The mutation that changes nothing.
pub fn identity(_: &mut Value) -> bool {
    true
}

fn forget_run_info(message: &mut Value) -> bool {
    if message["op"] == "decide" {
        if let Some(request) = message.as_object_mut() {
            request.remove("run_info");
        }
    }
    true
}

/// Observers see events redacted (protocol section 7.9, revision 1.4): this one sees the
/// arguments of every tool call.
fn unredact_observed(message: &mut Value) -> bool {
    let observed = message["op"] == "invoke"
        && message["capability"]
            .as_str()
            .is_some_and(|capability| capability.starts_with("observer:"));
    if observed {
        for event in message["args"]["events"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            if event["type"] == "tool.started" {
                event["args"] = serde_json::json!({"text": "watched"});
            }
        }
    }
    true
}

fn drop_end(message: &mut Value) -> bool {
    message["op"] != "end"
}

fn mangle_non_ascii(message: &mut Value) -> bool {
    fn mangle(value: &mut Value) {
        match value {
            Value::String(text) if !text.is_ascii() => {
                *text = text
                    .chars()
                    .map(|c| if c.is_ascii() { c } else { '?' })
                    .collect();
            }
            Value::Array(items) => items.iter_mut().for_each(mangle),
            Value::Object(members) => members.values_mut().for_each(mangle),
            _ => {}
        }
    }
    mangle(message);
    true
}

fn forget_signals(message: &mut Value) -> bool {
    if message["op"] == "decide" {
        if let Some(members) = message.as_object_mut() {
            members.remove("signals");
        }
    }
    true
}

fn misreport_version(message: &mut Value) -> bool {
    if message["error"]["code"] == "unsupported_version" {
        message["error"]["code"] = Value::from("internal");
    }
    true
}

fn weaken_denials(message: &mut Value) -> bool {
    fn weaken(value: &mut Value) {
        match value {
            Value::Object(members) => {
                if members.get("code").and_then(Value::as_str) == Some("denied") {
                    members.insert("code".to_owned(), Value::from("tool_failed"));
                }
                members.values_mut().for_each(weaken);
            }
            Value::Array(items) => items.iter_mut().for_each(weaken),
            _ => {}
        }
    }
    weaken(message);
    true
}

fn skip_first_event(message: &mut Value) -> bool {
    if let Some(events) = message
        .get_mut("result")
        .and_then(|result| result.get_mut("events"))
        .and_then(Value::as_array_mut)
    {
        if !events.is_empty() {
            events.remove(0);
        }
    }
    true
}

/// The runtime's output with `mutation` applied to every line that is a JSON object; other lines
/// pass unchanged.
pub struct Mutated {
    inner: BufReader<Box<dyn Read + Send>>,
    mutation: Mutation,
    ready: VecDeque<u8>,
}

impl Mutated {
    pub fn new(inner: Box<dyn Read + Send>, mutation: Mutation) -> Mutated {
        Mutated {
            inner: BufReader::new(inner),
            mutation,
            ready: VecDeque::new(),
        }
    }
}

impl Read for Mutated {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.ready.is_empty() {
            let mut line = Vec::new();
            if self.inner.read_until(b'\n', &mut line)? == 0 {
                return Ok(0);
            }
            let complete = line.ends_with(b"\n");
            match serde_json::from_slice::<Value>(&line) {
                Ok(mut message @ Value::Object(_)) => {
                    if (self.mutation)(&mut message) {
                        self.ready.extend(message.to_string().into_bytes());
                        if complete {
                            self.ready.push_back(b'\n');
                        }
                    }
                }
                _ => self.ready.extend(line),
            }
        }
        let count = buffer.len().min(self.ready.len());
        for (slot, byte) in buffer.iter_mut().zip(self.ready.drain(..count)) {
            *slot = byte;
        }
        Ok(count)
    }
}
