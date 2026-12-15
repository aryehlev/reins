//! The three literal JSON examples of the project plan.
//!
//! The text below is copied from the plan, character for character. Each example must validate
//! against its schema definition, deserialize into its Rust type, and serialize back to the same
//! JSON value. The specification pins the same three texts as fixtures; the files must hold
//! exactly this text followed by one line feed.

mod common;

use reins_protocol::capability::CapabilitySet;
use reins_protocol::codec::{self, MessageClass, Receiver};
use reins_protocol::controller::{Action, ControllerEvent, DecideReply, DecideRequest};
use reins_protocol::events::{AnyEvent, ApprovalRequested, Event};
use reins_protocol::schema::Definition;
use reins_protocol::{
    parse_decide_reply, parse_decide_request, parse_decide_response, parse_event, Response,
};
use serde_json::{json, Value};

/// Plan, section 2: the event the SDK emits when a policy defers a workspace edit.
const APPROVAL_REQUESTED: &str = r#"{
  "type": "approval.requested",
  "run": "run_42",
  "seq": 17,
  "id": "req_8",
  "tool": "workspace.apply_patch",
  "workspace_revision": "rev_5",
  "patch_ref": "diff_21"
}"#;

/// Plan, section 4: the first request of the one-pass exchange.
const DECIDE_REQUEST: &str = r#"{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Return an empty string if the input is empty."},"state":{},"event":{"type":"start"}}"#;

/// Plan, section 4: the reply to it.
const DECIDE_REPLY: &str = r#"{"v":1,"id":"one-pass/0","state":{"attempt":1},"action":{"type":"model","name":"coder","args":{"task":"Return an empty string if the input is empty."}}}"#;

fn value(text: &str) -> Value {
    serde_json::from_str(text).expect("the plan's example is JSON")
}

#[test]
fn the_approval_event_is_a_valid_typed_event() {
    let example = value(APPROVAL_REQUESTED);
    Definition::find(Definition::EVENT.schema(), "ApprovalRequested")
        .expect("the events schema defines ApprovalRequested")
        .validate(&example)
        .expect("the plan's approval event validates as ApprovalRequested");
    Definition::EVENT
        .validate(&example)
        .expect("the plan's approval event validates as Event");
    Definition::ANY_EVENT
        .validate(&example)
        .expect("the plan's approval event validates as AnyEvent");

    let event: ApprovalRequested = serde_json::from_str(APPROVAL_REQUESTED).unwrap();
    assert_eq!(event.run, "run_42");
    assert_eq!(event.seq, 17);
    assert_eq!(event.id, "req_8");
    assert_eq!(event.tool, "workspace.apply_patch");
    assert_eq!(event.workspace_revision.as_ref().unwrap(), "rev_5");
    assert_eq!(event.patch_ref.as_ref().unwrap(), "diff_21");
    assert_eq!(event.ts, None);
    assert_eq!(event.args, None);
    assert!(event.extensions.is_empty());
    assert_eq!(serde_json::to_value(&event).unwrap(), example);

    // The same text through the two wider types a host reads events with.
    let any: Event = serde_json::from_str(APPROVAL_REQUESTED).unwrap();
    assert_eq!(any, Event::ApprovalRequested(event.clone()));
    assert_eq!(any.event_type(), "approval.requested");
    assert_eq!(serde_json::to_value(&any).unwrap(), example);
    let parsed = parse_event(APPROVAL_REQUESTED).unwrap();
    assert_eq!(parsed, AnyEvent::Known(any));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), example);

    // Built from code, the event is the plan's example.
    let mut built = ApprovalRequested::new(
        "run_42".parse().unwrap(),
        17,
        "req_8".parse().unwrap(),
        "workspace.apply_patch".parse().unwrap(),
    );
    built.workspace_revision = Some("rev_5".parse().unwrap());
    built.patch_ref = Some("diff_21".parse().unwrap());
    assert_eq!(built, event);
}

#[test]
fn the_decide_request_is_a_valid_typed_request() {
    let example = value(DECIDE_REQUEST);
    Definition::DECIDE_REQUEST
        .validate(&example)
        .expect("the plan's request validates");
    // It uses nothing beyond the base capabilities.
    Definition::DECIDE_REQUEST_BASE
        .validate(&example)
        .expect("the plan's request fits the base profile");
    CapabilitySet::base()
        .check_decide_request_value(&example)
        .unwrap();

    let request = parse_decide_request(DECIDE_REQUEST).unwrap();
    assert_eq!(request.id, "one-pass/0");
    assert_eq!(request.run, "one-pass");
    // The plan's line omits `op`, which a decide request may do when it has `event`.
    assert_eq!(request.op, None);
    assert_eq!(request.controller, None);
    assert_eq!(
        request.input,
        json!({"task": "Return an empty string if the input is empty."})
    );
    assert!(request.state.is_empty());
    assert_eq!(request.event, ControllerEvent::Start);
    assert_eq!(request.signals, None);
    assert_eq!(request.budget, None);
    CapabilitySet::base()
        .check_decide_request(&request)
        .unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), example);
    // Member for member in the plan's order, so the text itself is reproduced.
    assert_eq!(serde_json::to_string(&request).unwrap(), DECIDE_REQUEST);
    assert_eq!(
        serde_json::from_str::<DecideRequest>(DECIDE_REQUEST).unwrap(),
        request
    );

    // A worker classifies the line as a request with the operation `decide`.
    let frame = codec::decode(DECIDE_REQUEST.as_bytes(), Receiver::Worker)
        .unwrap()
        .unwrap();
    assert_eq!(frame.class(), MessageClass::Request);
    assert_eq!(frame.op(), Some("decide"));
    assert_eq!(frame.id().unwrap(), "one-pass/0");
    assert_eq!(frame.definition(), Some(Definition::DECIDE_REQUEST));
    let decoded: DecideRequest = frame.decode(Definition::DECIDE_REQUEST).unwrap();
    assert_eq!(decoded, request);
}

#[test]
fn the_decide_reply_is_a_valid_typed_reply() {
    let example = value(DECIDE_REPLY);
    Definition::DECIDE_REPLY
        .validate(&example)
        .expect("the plan's reply validates");
    Definition::DECIDE_REPLY_BASE
        .validate(&example)
        .expect("the plan's reply fits the base profile");
    CapabilitySet::base()
        .check_decide_reply_value(&example)
        .unwrap();

    let reply = parse_decide_reply(DECIDE_REPLY).unwrap();
    assert_eq!(reply.id, "one-pass/0");
    assert_eq!(Value::Object(reply.state.clone()), json!({"attempt": 1}));
    let Action::Model { name, args } = &reply.action else {
        panic!(
            "the plan's reply proposes a model action, not {:?}",
            reply.action
        );
    };
    assert_eq!(name, "coder");
    assert_eq!(
        Value::Object(args.clone()),
        json!({"task": "Return an empty string if the input is empty."})
    );
    assert_eq!(reply.emit, None);
    CapabilitySet::base().check_decide_reply(&reply).unwrap();
    assert_eq!(serde_json::to_value(&reply).unwrap(), example);
    assert_eq!(serde_json::to_string(&reply).unwrap(), DECIDE_REPLY);
    assert_eq!(
        serde_json::from_str::<DecideReply>(DECIDE_REPLY).unwrap(),
        reply
    );
    assert_eq!(
        parse_decide_response(DECIDE_REPLY).unwrap(),
        Response::Ok(reply.clone())
    );

    // The runtime classifies the line as a reply; a worker, which receives no replies, refuses it.
    let frame = codec::decode(DECIDE_REPLY.as_bytes(), Receiver::RuntimeFromWorker)
        .unwrap()
        .unwrap();
    assert_eq!(frame.class(), MessageClass::Reply);
    assert_eq!(frame.op(), None);
    assert_eq!(frame.id().unwrap(), "one-pass/0");
    assert!(!frame.is_error_reply());
    let decoded: DecideReply = frame.decode(Definition::DECIDE_REPLY).unwrap();
    assert_eq!(decoded, reply);
    assert!(codec::decode(DECIDE_REPLY.as_bytes(), Receiver::Worker).is_err());

    // Built from code and written as a line, the reply is the plan's line.
    let request = parse_decide_request(DECIDE_REQUEST).unwrap();
    let mut state = request.state;
    state.insert("attempt".to_owned(), json!(1));
    let built = DecideReply::new(
        request.id,
        state,
        Action::model("coder".parse().unwrap(), args.clone()),
    );
    assert_eq!(built, reply);
    assert_eq!(codec::encode(&built).unwrap(), format!("{DECIDE_REPLY}\n"));
}

#[test]
fn the_request_and_the_reply_belong_together() {
    let request = parse_decide_request(DECIDE_REQUEST).unwrap();
    let reply = parse_decide_reply(DECIDE_REPLY).unwrap();
    assert_eq!(request.id, reply.id);
    // The reply hands the task on to the model unchanged.
    assert_eq!(
        Some(&Value::Object(reply.action_args().clone())),
        Some(&request.input)
    );
}

/// The specification stores the same three examples as fixtures, "byte for byte followed by one
/// line feed". The copies in this file and the files on disk must not drift apart.
#[test]
fn the_pinned_fixtures_hold_the_plan_text() {
    let pinned = [
        (
            "fixtures/valid/events/ApprovalRequested/plan-example.json",
            APPROVAL_REQUESTED,
        ),
        (
            "fixtures/valid/controller/DecideRequest/plan-one-pass-0.json",
            DECIDE_REQUEST,
        ),
        (
            "fixtures/valid/controller/DecideReply/plan-one-pass-0.json",
            DECIDE_REPLY,
        ),
    ];
    let manifest = common::manifest();
    for (path, text) in pinned {
        assert_eq!(common::read_text(path), format!("{text}\n"), "{path}");
        let entry = &manifest["fixtures"][path];
        assert_eq!(entry["expected"], json!("valid"), "{path}");
        assert!(
            entry["sha256"].is_string(),
            "{path} is pinned by digest in the manifest"
        );
    }
    // The first two lines of the recorded one-pass exchange are the plan's request and reply.
    let exchange = common::read_text("fixtures/exchanges/one-pass.jsonl");
    let mut lines = exchange.lines();
    assert_eq!(lines.next(), Some(DECIDE_REQUEST));
    assert_eq!(lines.next(), Some(DECIDE_REPLY));
}

trait ActionArgs {
    fn action_args(&self) -> &serde_json::Map<String, Value>;
}

impl ActionArgs for DecideReply {
    fn action_args(&self) -> &serde_json::Map<String, Value> {
        match &self.action {
            Action::Model { args, .. } | Action::Tool { args, .. } => args,
            other => panic!("{other:?} has no arguments"),
        }
    }
}
