//! Rust types, embedded schemas and a line codec for the Reins protocol, version 1.
//!
//! Reins is a headless SDK for building coding harnesses. Its parts talk to each other through
//! one wire protocol, specified in `protocol/README.md` of the repository. The protocol has
//! three contracts:
//!
//! * **host and runtime** ([`host`], [`events`], [`config`]): the embedding program starts runs,
//!   follows their events, resolves approvals and reads results;
//! * **runtime and controller** ([`controller`]): the harness logic, as one function
//!   `decide(input, state, event) → (next_state, action)`;
//! * **runtime and adapter** ([`adapter`], [`model`]): tools, model providers and policies,
//!   invoked by name.
//!
//! This crate is the protocol in Rust and nothing else. It does not run anything.
//!
//! # What is here
//!
//! * A type for every message and every shared data type, with serde implementations that match
//!   the wire exactly. Free-form slots (`input`, `state`, `args`, `value`, ...) are
//!   [`serde_json::Value`]. Extension members (names that start with `x_`) are kept in
//!   [`Extensions`] wherever the specification allows them, so a message that is read and
//!   written again is unchanged.
//! * The JSON Schemas, embedded as text ([`schema`]), and [`validate`], which checks a value
//!   against a [`Definition`] without touching the network or the file system.
//! * The framing rules ([`codec`]): splitting a stream into lines, checking that a line is
//!   well-formed, telling requests, replies, stream items and notifications apart, and producing
//!   the error the specification prescribes for bad input.
//! * Capability negotiation ([`capability`]) and the checks that keep a message inside the
//!   negotiated set.
//! * The error registry ([`ErrorCode`]) and the error object ([`ErrorObject`]).
//! * The HTTP binding ([`http`]): operations, paths, statuses and limits of section 11, with the
//!   bodies in [`host`] and [`adapter`] (for example [`Lease`] and [`ErrorBody`]).
//!
//! # Reading and writing messages
//!
//! A controller in a worker process reads `decide` requests from its standard input and writes
//! decisions to its standard output, one JSON object per line:
//!
//! ```
//! use reins_protocol::controller::{Action, ControllerEvent, DecideReply};
//! use reins_protocol::{codec, parse_decide_request};
//!
//! let line = r#"{"v":1,"id":"one-pass/0","run":"one-pass","input":{"task":"Say hello."},"state":{},"event":{"type":"start"}}"#;
//! let request = parse_decide_request(line).expect("a valid decide request");
//! assert_eq!(request.event, ControllerEvent::Start);
//!
//! let reply = DecideReply::new(request.id, request.state, Action::finish("hello".into()));
//! assert_eq!(
//!     codec::encode(&reply).unwrap(),
//!     "{\"v\":1,\"id\":\"one-pass/0\",\"state\":{},\"action\":{\"type\":\"finish\",\"output\":\"hello\"}}\n"
//! );
//! ```
//!
//! Bad input is reported with the error object of the protocol, ready to be sent back:
//!
//! ```
//! use reins_protocol::{parse_decide_reply, ErrorCode};
//!
//! let error = parse_decide_reply(r#"{"v":1,"id":"r/0","state":{},"action":{"type":"tool","args":{}}}"#).unwrap_err();
//! assert_eq!(error.code, ErrorCode::InvalidMessage);
//! assert_eq!(error.data_member("path").unwrap(), "/action/name");
//!
//! let error = parse_decide_reply(r#"{"v":2,"id":"r/0","state":{},"action":{"type":"finish"}}"#).unwrap_err();
//! assert_eq!(error.code, ErrorCode::UnsupportedVersion);
//! ```
//!
//! # Typed messages and the schemas
//!
//! The schemas are the authority on what is valid. The typed messages enforce most of it by
//! construction: unknown members are errors, identifiers and names have their syntax, enumerations
//! are closed. A few rules that relate several members to each other (exactly one of `value` and
//! `value_ref`, `worker` present exactly when `kind` is `worker`, uniqueness of array items,
//! string lengths) are checked by the schema only. The `parse_*` functions, [`Definition::parse`]
//! and [`codec::Frame::decode`] validate first and build the typed message second; prefer them
//! over `serde_json::from_str` for anything that arrives from a peer.
//!
//! Integer members are read leniently in one respect, as JSON Schema reads them: `17.0` is the
//! integer 17. They are always written as integers.
//!
//! # Limits
//!
//! The crate must not be built with the `arbitrary_precision` feature of `serde_json`: that
//! feature changes how numbers pass through the buffering that tagged enums and flattened
//! members rely on, and typed messages with numbers inside actions or events would stop
//! deserializing.

pub mod adapter;
pub mod capability;
pub mod codec;
pub mod common;
pub mod config;
pub mod controller;
pub mod depth;
pub mod envelope;
pub mod error;
pub mod events;
pub mod host;
pub mod http;
pub mod ident;
pub mod journal;
pub mod model;
pub mod schema;
mod schema_cost;
mod serde_util;

/// The protocol major version this crate speaks: the value of the member `v` of every message.
pub const PROTOCOL_VERSION: u32 = 1;

pub use crate::adapter::{
    CancelNotification, InvokeDelta, InvokeReply, InvokeRequest, Lease, LeaseRenewal,
    LeasedRequest, WorkerAnnouncement, WorkerHelloReply, WorkerHelloRequest,
};
pub use crate::capability::{
    select_version, Capability, CapabilitySet, HostCapability, WorkerCapability,
};
pub use crate::codec::{
    Disposition, Frame, LineBuffer, LineError, MessageClass, Receiver, Rejection, MAX_LINE_BYTES,
};
pub use crate::common::{AdapterCapability, ProtocolRange};
pub use crate::config::RunConfig;
pub use crate::controller::{Action, ControllerEvent, DecideReply, DecideRequest};
pub use crate::envelope::{
    Empty, ErrorBody, ErrorReply, Extensions, Reply, Request, Response, Version,
};
pub use crate::error::{ErrorCode, ErrorObject};
pub use crate::events::{AnyEvent, Event};
pub use crate::host::HostRequest;
pub use crate::ident::{Id, Name};
pub use crate::schema::{
    parse_cancel_notification, parse_decide_reply, parse_decide_request, parse_decide_response,
    parse_error_reply, parse_event, parse_host_request, parse_invoke_delta, parse_invoke_reply,
    parse_invoke_request, parse_invoke_response, parse_response, parse_run_config,
    parse_worker_hello_request, validate, CompiledSchema, Definition, SchemaFile, ValidationIssue,
    SCHEMA_BASE,
};
