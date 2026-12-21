//! Artifacts of a call (specification section 7.10): the handle a tool, or a controller, uses to
//! read and create artifacts of its run while its call is in flight.
//!
//! The engine gives every tool call an [`Artifacts`] handle in [`ToolCall::artifacts`] and every
//! decide call a read-only one in [`DecideCall::artifacts`]. Both have [`Scope::Run`]: the run of
//! the call and its descendants. The runtime serves wire peers (workers, a host's tools) with a
//! handle derived from them with [`Artifacts::referenced`], whose [`Scope::Referenced`] lets a
//! peer read only what the request it was sent names ([`collect_refs`]) or what the same call
//! created.
//!
//! The rules are the same for every peer:
//!
//! * **Kinds.** [`PutKind`] has no `diff`: a diff artifact is a verified change the engine
//!   produces from a workspace, and a peer-made one would be indistinguishable from it. `json`
//!   content must be one JSON text, `text` and `log` content UTF-8.
//! * **References are content-addressed** ([`ArtifactRecord::new`]): the same content put twice
//!   gives the same reference and one stored record.
//! * **When.** Only while the call is in flight: after [`Artifacts::close`] every use answers
//!   `conflict`, `data.reason` `not_in_flight`, `data.invoke` the call. A read-only handle (a
//!   decide call's) refuses `put` the same way.
//! * **Bounds** ([`ArtifactLimits`]): bytes per put, puts, bytes and reads per call, and bytes
//!   per run and activation. Over one, `validation_failed`, `data.stage` `input`, `data.reason`
//!   `too_large` or `too_many`, `data.limit`, `data.bound` (the runtime setting) and `data.size`.
//! * **Durability.** A put returns only once [`Store::put_artifact`] has returned, so a reference
//!   the call reports is stored before any commit can name it. A put is outside commits and
//!   idempotent; after a crash the artifact of a call whose completion was not committed is an
//!   orphan, readable by the host and reclaimed with the run.
//!
//! [`ToolCall::artifacts`]: crate::tool::ToolCall::artifacts
//! [`DecideCall::artifacts`]: crate::controller::DecideCall::artifacts

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use reins_protocol::common::{ArtifactPut, ArtifactRef, PutKind};
use reins_protocol::host::{ArtifactEncoding, ArtifactResult};
use reins_protocol::ident::{ArtifactId, RunId};
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::Value;

use crate::error::errors;
use crate::store::{ArtifactRecord, Store};

/// The bounds of what one call may do with artifacts (section 7.10). The engine clamps every
/// member into its bounds ([`clamped`](Self::clamped)) when it is built. The names of the members
/// are the runtime settings `artifacts.<member>`, which is also what `data.bound` of an error
/// says.
///
/// ```
/// use reins_core::artifacts::ArtifactLimits;
///
/// let limits = ArtifactLimits::default().with_call_puts(0).clamped();
/// assert_eq!(limits.call_puts, 1);
/// assert_eq!(limits.put_bytes, ArtifactLimits::DEFAULT_PUT_BYTES);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArtifactLimits {
    /// The bytes of one put (`artifacts.put_bytes`).
    pub put_bytes: u64,
    /// Puts per call (`artifacts.call_puts`).
    pub call_puts: u32,
    /// Bytes put per call (`artifacts.call_bytes`).
    pub call_bytes: u64,
    /// Reads per call (`artifacts.call_reads`); also how many references [`collect_refs`] takes
    /// from a request.
    pub call_reads: u32,
    /// Bytes put per run and activation (`artifacts.run_bytes`). The counter is not durable: it
    /// starts again when a run becomes active in an engine (a durable counter would be a store
    /// write per put), and activations are limited by leases and budgets.
    pub run_bytes: u64,
}

impl Default for ArtifactLimits {
    fn default() -> Self {
        Self {
            put_bytes: Self::DEFAULT_PUT_BYTES,
            call_puts: Self::DEFAULT_CALL_PUTS,
            call_bytes: Self::DEFAULT_CALL_BYTES,
            call_reads: Self::DEFAULT_CALL_READS,
            run_bytes: Self::DEFAULT_RUN_BYTES,
        }
    }
}

impl ArtifactLimits {
    /// Default of [`put_bytes`](Self::put_bytes): 4 MiB.
    pub const DEFAULT_PUT_BYTES: u64 = 4_194_304;
    /// Bounds of [`put_bytes`](Self::put_bytes): base64 of 8 MiB stays under the line limit.
    pub const PUT_BYTES: RangeInclusive<u64> = 4_096..=8_388_608;
    /// Default of [`call_puts`](Self::call_puts).
    pub const DEFAULT_CALL_PUTS: u32 = 64;
    /// Bounds of [`call_puts`](Self::call_puts).
    pub const CALL_PUTS: RangeInclusive<u32> = 1..=1_024;
    /// Default of [`call_bytes`](Self::call_bytes): 32 MiB.
    pub const DEFAULT_CALL_BYTES: u64 = 33_554_432;
    /// Bounds of [`call_bytes`](Self::call_bytes).
    pub const CALL_BYTES: RangeInclusive<u64> = 1_048_576..=268_435_456;
    /// Default of [`call_reads`](Self::call_reads).
    pub const DEFAULT_CALL_READS: u32 = 1_024;
    /// Bounds of [`call_reads`](Self::call_reads).
    pub const CALL_READS: RangeInclusive<u32> = 1..=65_536;
    /// Default of [`run_bytes`](Self::run_bytes): 256 MiB.
    pub const DEFAULT_RUN_BYTES: u64 = 268_435_456;
    /// Bounds of [`run_bytes`](Self::run_bytes).
    pub const RUN_BYTES: RangeInclusive<u64> = 1_048_576..=4_294_967_296;

    /// The runtime setting of [`put_bytes`](Self::put_bytes), as `data.bound` names it.
    pub const PUT_BOUND: &'static str = "artifacts.put_bytes";
    /// The runtime setting of [`call_puts`](Self::call_puts).
    pub const CALL_PUTS_BOUND: &'static str = "artifacts.call_puts";
    /// The runtime setting of [`call_bytes`](Self::call_bytes).
    pub const CALL_BYTES_BOUND: &'static str = "artifacts.call_bytes";
    /// The runtime setting of [`call_reads`](Self::call_reads).
    pub const CALL_READS_BOUND: &'static str = "artifacts.call_reads";
    /// The runtime setting of [`run_bytes`](Self::run_bytes).
    pub const RUN_BOUND: &'static str = "artifacts.run_bytes";

    /// The same limits with `put_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_put_bytes(mut self, bytes: u64) -> Self {
        self.put_bytes = bytes;
        self
    }

    /// The same limits with `call_puts` set (clamped when the engine is built).
    #[must_use]
    pub fn with_call_puts(mut self, puts: u32) -> Self {
        self.call_puts = puts;
        self
    }

    /// The same limits with `call_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_call_bytes(mut self, bytes: u64) -> Self {
        self.call_bytes = bytes;
        self
    }

    /// The same limits with `call_reads` set (clamped when the engine is built).
    #[must_use]
    pub fn with_call_reads(mut self, reads: u32) -> Self {
        self.call_reads = reads;
        self
    }

    /// The same limits with `run_bytes` set (clamped when the engine is built).
    #[must_use]
    pub fn with_run_bytes(mut self, bytes: u64) -> Self {
        self.run_bytes = bytes;
        self
    }

    /// Every limit moved into its bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            put_bytes: self
                .put_bytes
                .clamp(*Self::PUT_BYTES.start(), *Self::PUT_BYTES.end()),
            call_puts: self
                .call_puts
                .clamp(*Self::CALL_PUTS.start(), *Self::CALL_PUTS.end()),
            call_bytes: self
                .call_bytes
                .clamp(*Self::CALL_BYTES.start(), *Self::CALL_BYTES.end()),
            call_reads: self
                .call_reads
                .clamp(*Self::CALL_READS.start(), *Self::CALL_READS.end()),
            run_bytes: self
                .run_bytes
                .clamp(*Self::RUN_BYTES.start(), *Self::RUN_BYTES.end()),
        }
    }
}

/// The bytes put by the calls of one run since it became active in this engine.
#[derive(Debug, Default)]
pub struct RunUsage {
    bytes: AtomicU64,
}

impl RunUsage {
    /// A fresh counter.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The bytes put so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }
}

/// What one call has done: shared by every handle derived from the call's handle, so that the
/// bounds hold whatever handle a put or a read comes through.
struct CallUsage {
    invoke: String,
    puts: AtomicU32,
    bytes: AtomicU64,
    reads: AtomicU32,
    put: Mutex<BTreeSet<ArtifactId>>,
    closed: AtomicBool,
    /// The store while the call is in flight. Closing the call lets it go, so that a handle a
    /// tool or a test kept after the call holds no store (the engine that owns it can be dropped
    /// and the store with it).
    store: Mutex<Option<Arc<dyn Store>>>,
}

/// What a handle may read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The run of the call and its descendants: the handle of an in-process tool or controller.
    Run,
    /// By reference: the artifacts whose references the request in flight names, and those the
    /// same call created. The handle the runtime serves a wire peer with.
    Referenced(Arc<BTreeSet<ArtifactId>>),
}

/// The artifacts handle of one call. See the [module documentation](self).
///
/// Clones share the call's counters and its in-flight state. Two handles are equal when they are
/// for the same run with the same scope and the same rights; the store and the counters are not
/// compared.
#[derive(Clone)]
pub struct Artifacts {
    run: RunId,
    scope: Scope,
    writable: bool,
    limits: ArtifactLimits,
    call: Arc<CallUsage>,
    run_usage: Arc<RunUsage>,
}

impl std::fmt::Debug for Artifacts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Artifacts")
            .field("run", &self.run)
            .field("invoke", &self.call.invoke)
            .field("scope", &self.scope)
            .field("writable", &self.writable)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Artifacts {
    fn eq(&self, other: &Self) -> bool {
        self.run == other.run && self.scope == other.scope && self.writable == other.writable
    }
}

impl Artifacts {
    /// A handle for one call of `run`, named `invoke` in errors, with [`Scope::Run`], that may
    /// read and create artifacts. `run_usage` is the run's counter of
    /// [`run_bytes`](ArtifactLimits::run_bytes); pass [`RunUsage::new`] for a handle of its own.
    pub fn new(
        store: Arc<dyn Store>,
        run: RunId,
        invoke: impl Into<String>,
        limits: ArtifactLimits,
        run_usage: Arc<RunUsage>,
    ) -> Self {
        Self {
            run,
            scope: Scope::Run,
            writable: true,
            limits: limits.clamped(),
            call: Arc::new(CallUsage {
                invoke: invoke.into(),
                puts: AtomicU32::new(0),
                bytes: AtomicU64::new(0),
                reads: AtomicU32::new(0),
                put: Mutex::new(BTreeSet::new()),
                closed: AtomicBool::new(false),
                store: Mutex::new(Some(store)),
            }),
            run_usage,
        }
    }

    /// The same handle, read only: `put` answers `conflict` `not_in_flight`, as for a decide
    /// request (a controller creates nothing).
    #[must_use]
    pub fn read_only(&self) -> Self {
        Self {
            writable: false,
            ..self.clone()
        }
    }

    /// A handle for a wire peer, with [`Scope::Referenced`]: it reads only the references in
    /// `refs` (collect them from the request with [`collect_refs`]) and what the call created.
    /// It shares this handle's counters, rights and in-flight state.
    #[must_use]
    pub fn referenced(&self, refs: BTreeSet<ArtifactId>) -> Self {
        Self {
            scope: Scope::Referenced(Arc::new(refs)),
            ..self.clone()
        }
    }

    /// The run of the call.
    pub fn run(&self) -> &RunId {
        &self.run
    }

    /// The call, as errors name it in `data.invoke`.
    pub fn invoke(&self) -> &str {
        &self.call.invoke
    }

    /// What the handle may read.
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// Whether the handle may create artifacts.
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// The bounds it applies.
    pub fn limits(&self) -> ArtifactLimits {
        self.limits
    }

    /// End the call: every later use of this handle, and of every handle derived from it,
    /// answers `conflict` `not_in_flight`, and the handles hold the store no longer. The engine
    /// closes a call's handle when the call returns or is dropped.
    pub fn close(&self) {
        self.call.closed.store(true, Ordering::SeqCst);
        self.call
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    /// The store, while the call is in flight.
    fn store(&self) -> Result<Arc<dyn Store>, ErrorObject> {
        self.call
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| self.not_in_flight())
    }

    /// Whether the call is still in flight.
    pub fn is_open(&self) -> bool {
        !self.call.closed.load(Ordering::SeqCst)
    }

    /// The references the call created so far, in order.
    pub fn created(&self) -> Vec<ArtifactId> {
        self.call
            .put
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    fn not_in_flight(&self) -> ErrorObject {
        ErrorObject::new(
            ErrorCode::Conflict,
            format!(
                "the call {} is not in flight, or does not allow this",
                self.call.invoke
            ),
        )
        .with_data("reason", "not_in_flight")
        .with_data("invoke", self.call.invoke.as_str())
    }

    /// Create an artifact of the call's run from raw bytes: `json` content must be one JSON
    /// text, `text` and `log` content UTF-8. Returns once the store holds it.
    pub async fn put(
        &self,
        kind: PutKind,
        media_type: Option<&str>,
        content: Vec<u8>,
    ) -> Result<ArtifactRef, ErrorObject> {
        if !self.writable || !self.is_open() {
            return Err(self.not_in_flight());
        }
        let store = self.store()?;
        let size = content.len() as u64;
        if size > self.limits.put_bytes {
            return Err(too_large(
                "/content",
                self.limits.put_bytes,
                ArtifactLimits::PUT_BOUND,
                size,
            ));
        }
        match kind {
            PutKind::Json => {
                if let Err(error) = serde_json::from_slice::<Value>(&content) {
                    return Err(errors::validation_failed_at(
                        "input",
                        "/content",
                        format!("json content is not one JSON text: {error}"),
                    ));
                }
            }
            PutKind::Text | PutKind::Log => {
                if std::str::from_utf8(&content).is_err() {
                    return Err(errors::validation_failed_at(
                        "input",
                        "/content",
                        format!("{} content is not UTF-8", kind.as_str()),
                    ));
                }
            }
            PutKind::Binary => {}
        }
        // Count before the write, so that concurrent puts never exceed a bound together; give
        // the counts back when the put is refused or fails.
        let puts = self.call.puts.fetch_add(1, Ordering::SeqCst) + 1;
        if puts > self.limits.call_puts {
            self.call.puts.fetch_sub(1, Ordering::SeqCst);
            return Err(too_many(
                self.limits.call_puts,
                ArtifactLimits::CALL_PUTS_BOUND,
                u64::from(puts),
            ));
        }
        let call_bytes = self.call.bytes.fetch_add(size, Ordering::SeqCst) + size;
        if call_bytes > self.limits.call_bytes {
            self.call.bytes.fetch_sub(size, Ordering::SeqCst);
            self.call.puts.fetch_sub(1, Ordering::SeqCst);
            return Err(too_large(
                "/content",
                self.limits.call_bytes,
                ArtifactLimits::CALL_BYTES_BOUND,
                call_bytes,
            ));
        }
        let run_bytes = self.run_usage.bytes.fetch_add(size, Ordering::SeqCst) + size;
        if run_bytes > self.limits.run_bytes {
            self.run_usage.bytes.fetch_sub(size, Ordering::SeqCst);
            self.call.bytes.fetch_sub(size, Ordering::SeqCst);
            self.call.puts.fetch_sub(1, Ordering::SeqCst);
            return Err(too_large(
                "/content",
                self.limits.run_bytes,
                ArtifactLimits::RUN_BOUND,
                run_bytes,
            ));
        }
        let record = ArtifactRecord::new(kind.artifact_kind(), media_type, content);
        let descriptor = record.descriptor.clone();
        if let Err(error) = store.put_artifact(&self.run, record).await {
            self.run_usage.bytes.fetch_sub(size, Ordering::SeqCst);
            self.call.bytes.fetch_sub(size, Ordering::SeqCst);
            self.call.puts.fetch_sub(1, Ordering::SeqCst);
            return Err(errors::internal(format!(
                "the store failed to keep the artifact: {error}"
            )));
        }
        self.call
            .put
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(descriptor.reference.clone());
        Ok(descriptor)
    }

    /// Create an artifact from the wire form (`PutArtifactParams` without `invoke`, the body of
    /// the lease step `artifact_put`): `content` decoded as `encoding` says. `binary` requires
    /// `base64`; base64 that is not valid fails with `validation_failed` at `/content`.
    pub async fn put_wire(&self, put: &ArtifactPut) -> Result<ArtifactRef, ErrorObject> {
        let content = match put.encoding() {
            ArtifactEncoding::Utf8 => {
                if put.kind == PutKind::Binary {
                    return Err(errors::validation_failed_at(
                        "input",
                        "/encoding",
                        "binary content needs the encoding base64",
                    ));
                }
                put.content.clone().into_bytes()
            }
            ArtifactEncoding::Base64 => decode_base64(&put.content).ok_or_else(|| {
                errors::validation_failed_at("input", "/content", "content is not valid base64")
            })?,
        };
        self.put(put.kind, put.media_type.as_deref(), content).await
    }

    /// Read a chunk of an artifact, as the host operation `artifact` does (section 8.11):
    /// `limit` defaults to 65 536 and is at most 1 048 576. `run` defaults to the call's run and
    /// may name a descendant. An artifact outside the handle's scope, a reference that begins
    /// with `x-` and one that does not exist all answer `not_found` with `data.ref`.
    pub async fn read(
        &self,
        run: Option<&RunId>,
        reference: &ArtifactId,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<ArtifactResult, ErrorObject> {
        let record = self.load(run, reference).await?;
        crate::engine::chunk(&record, offset, limit.unwrap_or(65_536).min(1_048_576))
            .map_err(crate::error::Error::into_object)
    }

    /// Read a whole artifact in scope, counted as one read, under the same rules as
    /// [`read`](Self::read). For the engine's own use (the media sources of a model call) and for
    /// tools that want the bytes at once.
    pub async fn read_all(
        &self,
        run: Option<&RunId>,
        reference: &ArtifactId,
    ) -> Result<ArtifactRecord, ErrorObject> {
        self.load(run, reference).await
    }

    async fn load(
        &self,
        run: Option<&RunId>,
        reference: &ArtifactId,
    ) -> Result<ArtifactRecord, ErrorObject> {
        if !self.is_open() {
            return Err(self.not_in_flight());
        }
        let store = self.store()?;
        let reads = self.call.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if reads > self.limits.call_reads {
            self.call.reads.fetch_sub(1, Ordering::SeqCst);
            return Err(too_many(
                self.limits.call_reads,
                ArtifactLimits::CALL_READS_BOUND,
                u64::from(reads),
            ));
        }
        let missing = || errors::not_found("ref", "artifact", reference.as_str());
        if reference.as_str().starts_with("x-") {
            return Err(missing());
        }
        let target = run.unwrap_or(&self.run);
        if let Scope::Referenced(refs) = &self.scope {
            let created = self
                .call
                .put
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(reference);
            if !refs.contains(reference) && !(created && target == &self.run) {
                return Err(missing());
            }
        }
        if target != &self.run {
            let inside = crate::store::is_descendant(store.as_ref(), &self.run, target)
                .await
                .map_err(|error| {
                    errors::internal(format!("the store failed to read a run: {error}"))
                })?;
            if !inside {
                return Err(missing());
            }
        }
        match store.artifact(target, reference.as_str()).await {
            Ok(Some(record)) => Ok(record),
            Ok(None) | Err(crate::store::StoreError::NotFound(_)) => Err(missing()),
            Err(error) => Err(errors::internal(format!(
                "the store failed to read the artifact: {error}"
            ))),
        }
    }
}

fn too_large(path: &str, limit: u64, bound: &str, size: u64) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("the artifact exceeds {bound} ({size} bytes, at most {limit})"),
    )
    .with_data("stage", "input")
    .with_data("path", path)
    .with_data("reason", "too_large")
    .with_data("limit", limit)
    .with_data("bound", bound)
    .with_data("size", size)
}

fn too_many(limit: u32, bound: &str, size: u64) -> ErrorObject {
    ErrorObject::new(
        ErrorCode::ValidationFailed,
        format!("the call exceeds {bound} (at most {limit})"),
    )
    .with_data("stage", "input")
    .with_data("reason", "too_many")
    .with_data("limit", limit)
    .with_data("bound", bound)
    .with_data("size", size)
}

/// The strings of `value` that have the form of an artifact reference (an `ArtifactId`, not
/// beginning with `x-`), in the order a depth-first walk meets them (object members in their
/// order, array items in order), without repeats, at most `max` of them. Only string values
/// count, not member names. This is how the runtime collects what a wire peer may read from the
/// request it sends (section 7.10).
pub fn collect_refs(value: &Value, max: usize) -> BTreeSet<ArtifactId> {
    let mut found = BTreeSet::new();
    let mut stack = vec![value];
    while let Some(current) = stack.pop() {
        if found.len() >= max {
            break;
        }
        match current {
            Value::String(text) => {
                if !text.starts_with("x-") && ArtifactId::is_valid(text) {
                    if let Ok(reference) = ArtifactId::new(text.as_str()) {
                        found.insert(reference);
                    }
                }
            }
            Value::Array(items) => stack.extend(items.iter().rev()),
            Value::Object(members) => stack.extend(members.values().rev()),
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    found
}

/// Strict RFC 4648 base64 with padding (the alphabet `A-Z a-z 0-9 + /`, `=` only at the end, a
/// length that is a multiple of 4, and no bits set after the last byte): `None` for anything
/// else.
pub fn decode_base64(text: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        Some(u32::from(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    }
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let groups = bytes.len() / 4;
    for (index, group) in bytes.chunks(4).enumerate() {
        let last = index + 1 == groups;
        let padding = group.iter().rev().take_while(|byte| **byte == b'=').count();
        if padding > 2 || (padding > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (position, byte) in group.iter().enumerate() {
            let digit = if position >= 4 - padding {
                0
            } else {
                value(*byte)?
            };
            n = (n << 6) | digit;
        }
        let decoded = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        match padding {
            0 => out.extend_from_slice(&decoded),
            1 => {
                if decoded[2] != 0 {
                    return None;
                }
                out.extend_from_slice(&decoded[..2]);
            }
            _ => {
                if decoded[1] != 0 || decoded[2] != 0 {
                    return None;
                }
                out.push(decoded[0]);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;
    use serde_json::json;

    async fn store_with(runs: &[&str]) -> Arc<dyn Store> {
        let store = Arc::new(MemoryStore::new());
        for run in runs {
            store
                .create(crate::store::Commit {
                    run: crate::ids::id(*run),
                    owner: "test".into(),
                    expected_version: 0,
                    now_ms: 0,
                    record: json!({"run": run}),
                    events: Vec::new(),
                    effects: Vec::new(),
                    artifacts: Vec::new(),
                    lease: crate::store::LeaseChange::Release,
                    force: false,
                })
                .await
                .unwrap();
        }
        store
    }

    trait DataStr {
        fn data_str(&self, member: &str) -> Option<&str>;
    }

    impl DataStr for ErrorObject {
        fn data_str(&self, member: &str) -> Option<&str> {
            self.data_member(member).and_then(Value::as_str)
        }
    }

    fn handle(store: &Arc<dyn Store>, run: &str, limits: ArtifactLimits) -> Artifacts {
        Artifacts::new(
            store.clone(),
            crate::ids::id(run),
            format!("{run}/call_1"),
            limits,
            RunUsage::new(),
        )
    }

    #[tokio::test]
    async fn put_is_content_addressed_and_idempotent() {
        let store = store_with(&["r"]).await;
        let artifacts = handle(&store, "r", ArtifactLimits::default());
        let first = artifacts
            .put(PutKind::Log, Some("text/plain"), b"same bytes".to_vec())
            .await
            .unwrap();
        let second = artifacts
            .put(PutKind::Log, Some("text/plain"), b"same bytes".to_vec())
            .await
            .unwrap();
        assert_eq!(first, second);
        assert!(first.reference.as_str().starts_with("log_"));
        let stored = store
            .artifact(&crate::ids::id("r"), first.reference.as_str())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.content, b"same bytes");
        let read = artifacts
            .read(None, &first.reference, 0, None)
            .await
            .unwrap();
        assert_eq!(read.content, "same bytes");
        assert!(read.eof);
    }

    #[tokio::test]
    async fn diff_cannot_be_put() {
        // PutKind has no diff: the wire form refuses it when it is parsed.
        let parsed: Result<ArtifactPut, _> =
            serde_json::from_value(json!({"kind": "diff", "content": "--- a\n+++ b\n"}));
        assert!(parsed.is_err());
        let parsed: Result<PutKind, _> = serde_json::from_value(json!("diff"));
        assert!(parsed.is_err());
    }

    #[tokio::test]
    async fn json_must_parse() {
        let store = store_with(&["r"]).await;
        let artifacts = handle(&store, "r", ArtifactLimits::default());
        let error = artifacts
            .put(PutKind::Json, None, b"{\"a\":".to_vec())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ValidationFailed);
        assert_eq!(error.data_str("stage"), Some("input"));
        assert_eq!(error.data_str("path"), Some("/content"));
        assert!(artifacts
            .put(PutKind::Json, None, b"{\"a\":1}".to_vec())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn text_must_be_utf8() {
        let store = store_with(&["r"]).await;
        let artifacts = handle(&store, "r", ArtifactLimits::default());
        for kind in [PutKind::Text, PutKind::Log] {
            let error = artifacts
                .put(kind, None, vec![0xff, 0xfe])
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::ValidationFailed);
        }
        assert!(artifacts
            .put(PutKind::Binary, None, vec![0xff, 0xfe])
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn call_bounds() {
        let store = store_with(&["r"]).await;
        let artifacts = handle(&store, "r", ArtifactLimits::default());
        for index in 0..64 {
            artifacts
                .put(PutKind::Text, None, format!("item {index}").into_bytes())
                .await
                .unwrap();
        }
        let error = artifacts
            .put(PutKind::Text, None, b"one more".to_vec())
            .await
            .unwrap_err();
        assert_eq!(error.data_str("reason"), Some("too_many"));
        assert_eq!(error.data_member("limit"), Some(&json!(64)));
        assert_eq!(error.data_str("bound"), Some("artifacts.call_puts"));
        // One put over put_bytes.
        let small = handle(&store, "r", ArtifactLimits::default().with_put_bytes(4_096));
        let error = small
            .put(PutKind::Binary, None, vec![0; 4_097])
            .await
            .unwrap_err();
        assert_eq!(error.data_str("reason"), Some("too_large"));
        assert_eq!(error.data_str("bound"), Some("artifacts.put_bytes"));
        assert_eq!(error.data_member("size"), Some(&json!(4_097)));
        // Reads.
        let reads = handle(&store, "r", ArtifactLimits::default().with_call_reads(1));
        let made = reads.put(PutKind::Text, None, b"x".to_vec()).await.unwrap();
        reads.read(None, &made.reference, 0, None).await.unwrap();
        let error = reads
            .read(None, &made.reference, 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.data_str("reason"), Some("too_many"));
        assert_eq!(error.data_str("bound"), Some("artifacts.call_reads"));
    }

    #[tokio::test]
    async fn run_bytes_bound() {
        let store = store_with(&["r"]).await;
        let limits = ArtifactLimits::default()
            .with_run_bytes(1_048_576)
            .with_put_bytes(8_388_608);
        let usage = RunUsage::new();
        let first = Artifacts::new(
            store.clone(),
            crate::ids::id("r"),
            "r/call_1",
            limits,
            usage.clone(),
        );
        first
            .put(PutKind::Binary, None, vec![1; 700_000])
            .await
            .unwrap();
        // Another call of the same run shares the run's counter.
        let second = Artifacts::new(
            store,
            crate::ids::id("r"),
            "r/call_2",
            limits,
            usage.clone(),
        );
        let error = second
            .put(PutKind::Binary, None, vec![2; 700_000])
            .await
            .unwrap_err();
        assert_eq!(error.data_str("reason"), Some("too_large"));
        assert_eq!(error.data_str("bound"), Some("artifacts.run_bytes"));
        assert_eq!(usage.bytes(), 700_000);
    }

    #[tokio::test]
    async fn a_put_the_store_refuses_counts_nothing() {
        let store = store_with(&["r"]).await;
        let faulty: Arc<dyn Store> = Arc::new(crate::testing::FaultyStore::new(
            store.clone(),
            1,
            crate::testing::Fault::Fail,
        ));
        let usage = RunUsage::new();
        let limits = ArtifactLimits::default().with_call_puts(1);
        let artifacts = Artifacts::new(
            faulty,
            crate::ids::id("r"),
            "r/call_1",
            limits,
            usage.clone(),
        );
        let error = artifacts
            .put(PutKind::Text, None, b"lost".to_vec())
            .await
            .unwrap_err();
        assert_eq!(error.code.as_str(), "internal");
        assert!(error.message.contains("store"), "{}", error.message);
        // Nothing is counted for it: the run's bytes are given back and the reference is not
        // the call's; the run can still put that many bytes.
        assert_eq!(usage.bytes(), 0);
        assert!(artifacts.created().is_empty());
        let retry = Artifacts::new(
            store,
            crate::ids::id("r"),
            "r/call_1",
            limits,
            usage.clone(),
        );
        retry
            .put(PutKind::Text, None, b"kept".to_vec())
            .await
            .unwrap();
        assert_eq!(usage.bytes(), 4);
    }

    #[tokio::test]
    async fn referenced_scope_refuses_unlisted_refs() {
        let store = store_with(&["r"]).await;
        let artifacts = handle(&store, "r", ArtifactLimits::default());
        let listed = artifacts
            .put(PutKind::Text, None, b"listed".to_vec())
            .await
            .unwrap();
        // Put by another call of the run: real, but not named in this call's request.
        let unlisted = handle(&store, "r", ArtifactLimits::default())
            .put(PutKind::Text, None, b"unlisted".to_vec())
            .await
            .unwrap();
        let other = handle(&store, "r", ArtifactLimits::default());
        let request = json!({"args": {"baseline": listed.reference, "n": 3}});
        let wire = other.referenced(collect_refs(&request, 1_024));
        wire.read(None, &listed.reference, 0, None).await.unwrap();
        let error = wire
            .read(None, &unlisted.reference, 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert_eq!(error.data_str("ref"), Some(unlisted.reference.as_str()));
        // What the same call created is readable.
        let made = wire
            .put(PutKind::Text, None, b"made".to_vec())
            .await
            .unwrap();
        wire.read(None, &made.reference, 0, None).await.unwrap();
        // A closed call answers not_in_flight.
        other.close();
        let error = wire
            .read(None, &listed.reference, 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(error.data_str("reason"), Some("not_in_flight"));
        assert_eq!(error.data_str("invoke"), Some("r/call_1"));
    }

    #[tokio::test]
    async fn x_refs_are_never_readable() {
        let store = store_with(&["r"]).await;
        let run = crate::ids::id("r");
        let private = ArtifactRecord {
            descriptor: ArtifactRef {
                reference: crate::ids::id("x-origin"),
                kind: reins_protocol::common::ArtifactKind::Json,
                bytes: 2,
                media_type: None,
                digest: None,
            },
            content: b"{}".to_vec(),
        };
        store.put_artifact(&run, private).await.unwrap();
        let artifacts = handle(&store, "r", ArtifactLimits::default());
        let error = artifacts
            .read(None, &crate::ids::id("x-origin"), 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        let wire = artifacts.referenced(collect_refs(&json!(["x-origin"]), 10));
        let error = wire
            .read(None, &crate::ids::id("x-origin"), 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn read_only_handles_refuse_puts() {
        let store = store_with(&["r"]).await;
        let artifacts = handle(&store, "r", ArtifactLimits::default()).read_only();
        let error = artifacts
            .put(PutKind::Text, None, b"x".to_vec())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
        assert_eq!(error.data_str("reason"), Some("not_in_flight"));
    }

    #[test]
    fn base64_round_trips_and_refuses_bad_input() {
        for bytes in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            let encoded = crate::engine::base64(bytes);
            assert_eq!(decode_base64(&encoded).as_deref(), Some(bytes));
        }
        for bad in ["Zm9", "Zm9v!", "Zg=a", "Zh==", "Zm9=Zm9v", "Z===", "Zm 9v"] {
            assert_eq!(decode_base64(bad), None, "{bad}");
        }
    }

    #[test]
    fn collect_refs_takes_artifact_shaped_strings_in_order() {
        let value = json!({"b": ["art_1", {"c": "x-origin"}], "a": "with space", "d": "art_1", "e": "log_2"});
        let refs = collect_refs(&value, 10);
        assert!(refs.contains(&crate::ids::id("art_1")));
        assert!(refs.contains(&crate::ids::id("log_2")));
        assert!(!refs.iter().any(|r| r.as_str().starts_with("x-")));
        assert!(!refs.iter().any(|r| r.as_str() == "with space"));
        assert_eq!(collect_refs(&value, 1).len(), 1);
    }
}
