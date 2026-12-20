//! A conformance suite for [`WorkspaceProvider`] implementations: revisions across runs and
//! workspaces opened from another run's revision (section 10.10, revision 1.4).
//!
//! The suite checks what [`MemoryWorkspaces`](crate::workspace::MemoryWorkspaces) guarantees and
//! a directory provider must match:
//!
//! * equal content has equal revision identifiers in every run, the
//!   [`tree_revision`](crate::workspace::tree_revision) of its files
//!   ([`revision_of_files`](super::revision_of_files)), and a revision of another run of the
//!   provider can be read;
//! * a workspace opened from a [`RevisionSource`] belongs to the opening run, starts from exactly
//!   the source's content and revision, and never writes the source;
//! * opening it again is idempotent: it keeps its own current content;
//! * a source the provider cannot find fails with `not_found`, `data.revision` and `data.run`;
//! * the source revision stays readable by the opener after the source run is released;
//! * listing and reading at a past revision ([`Workspace::list_entries`],
//!   [`Workspace::read_at`]), bounded, with prefixes that match at `/` boundaries.
//!
//! A provider runs it from one of its tests with a factory that returns a fresh provider and a
//! specification that opens to exactly [`SEED`] (regular files, none executable):
//!
//! ```no_run
//! # async fn example() {
//! use std::sync::Arc;
//! use reins_core::testing::workspace_suite::{self, Subject, SEED};
//! use reins_core::workspace::MemoryWorkspaces;
//!
//! workspace_suite::assert_conforms(|| async {
//!     Subject::new(
//!         Arc::new(MemoryWorkspaces::new()),
//!         MemoryWorkspaces::spec(SEED, Vec::new()),
//!     )
//! })
//! .await;
//! # }
//! ```
//!
//! [`run`] returns the failures instead of panicking; each check runs in its own Tokio task.

use std::future::Future;
use std::sync::Arc;

use reins_protocol::common::WorkspaceSpec;
use reins_protocol::ident::{RevisionId, RunId, WorkspaceId};
use reins_protocol::{ErrorCode, ErrorObject};

use super::store_suite::Failure;
use crate::workspace::{
    EntryInfo, OpenWorkspace, RevisionSource, TreeKind, Workspace, WorkspaceProvider,
    MAX_LIST_ENTRIES,
};

/// The content a [`Subject`]'s specification opens to: path and UTF-8 text.
pub const SEED: &[(&str, &str)] = &[
    ("README.md", "# seed\n"),
    ("src/lib.rs", "pub fn seed() -> u32 {\n    1\n}\n"),
    ("src/main.rs", "fn main() {}\n"),
    ("srcx/b.txt", "b\n"),
];

/// The provider under test, for one check.
#[derive(Clone)]
pub struct Subject {
    /// A fresh provider.
    pub provider: Arc<dyn WorkspaceProvider>,
    /// A specification it opens to exactly [`SEED`].
    pub spec: WorkspaceSpec,
}

impl Subject {
    /// A provider and a specification of [`SEED`].
    pub fn new(provider: Arc<dyn WorkspaceProvider>, spec: WorkspaceSpec) -> Self {
        Self { provider, spec }
    }
}

/// The checks, in the order [`run`] runs them.
pub const CHECKS: &[&str] = &[
    "equal_content_has_equal_revisions_across_runs",
    "source_open",
    "source_open_is_idempotent",
    "source_not_found",
    "source_outlives_its_run",
    "listing_and_reading_at_a_revision",
];

/// Run every check, each on a provider from `factory`, and return the failures (empty when the
/// provider conforms).
pub async fn run<F, Fut>(mut factory: F) -> Vec<Failure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Subject>,
{
    let mut failures = Vec::new();
    for check in CHECKS {
        let subject = factory().await;
        let outcome = tokio::spawn(dispatch(check, subject)).await;
        let message = match outcome {
            Ok(Ok(())) => continue,
            Ok(Err(message)) => message,
            Err(error) if error.is_panic() => {
                let payload = error.into_panic();
                let text = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| {
                        payload
                            .downcast_ref::<&str>()
                            .map(|text| (*text).to_owned())
                    })
                    .unwrap_or_else(|| "a panic".to_owned());
                format!("panicked: {text}")
            }
            Err(error) => format!("did not finish: {error}"),
        };
        failures.push(Failure { check, message });
    }
    failures
}

/// Run every check and panic with the list of failures, if there is any.
pub async fn assert_conforms<F, Fut>(factory: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Subject>,
{
    let failures = run(factory).await;
    if !failures.is_empty() {
        let list: Vec<String> = failures.iter().map(Failure::to_string).collect();
        panic!(
            "the provider breaks {} of {} checks of the workspace suite:\n  {}",
            failures.len(),
            CHECKS.len(),
            list.join("\n  ")
        );
    }
}

async fn dispatch(check: &'static str, subject: Subject) -> Outcome {
    match check {
        "equal_content_has_equal_revisions_across_runs" => {
            equal_content_has_equal_revisions_across_runs(subject).await
        }
        "source_open" => source_open(subject).await,
        "source_open_is_idempotent" => source_open_is_idempotent(subject).await,
        "source_not_found" => source_not_found(subject).await,
        "source_outlives_its_run" => source_outlives_its_run(subject).await,
        "listing_and_reading_at_a_revision" => listing_and_reading_at_a_revision(subject).await,
        other => Err(format!("no check is named {other}")),
    }
}

type Outcome = Result<(), String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            return Err(format!($($message)+));
        }
    };
}

fn same<T: PartialEq + std::fmt::Debug>(actual: &T, expected: &T, what: &str) -> Outcome {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("{what}: expected {expected:?}, found {actual:?}"))
    }
}

fn ok<T>(result: Result<T, ErrorObject>, what: &str) -> Result<T, String> {
    result.map_err(|error| format!("{what} failed: {} {}", error.code, error.message))
}

/// The error of an operation that must fail with `code`.
fn fails<T: std::fmt::Debug>(
    result: Result<T, ErrorObject>,
    code: ErrorCode,
    what: &str,
) -> Result<ErrorObject, String> {
    match result {
        Err(error) if error.code == code => Ok(error),
        other => Err(format!("{what}: expected {code}, found {other:?}")),
    }
}

fn member(error: &ErrorObject, name: &str) -> Option<String> {
    error
        .data
        .as_ref()
        .and_then(|data| data.get(name))
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn run_id(text: &str) -> RunId {
    RunId::new(text).expect("a valid run ID")
}

fn ws(n: u64) -> WorkspaceId {
    WorkspaceId::new(format!("ws_{n}")).expect("a valid workspace ID")
}

/// [`SEED`] with `path` replaced (or added) with `content`.
fn seed_with(path: &'static str, content: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut files: Vec<(&str, &str)> = SEED
        .iter()
        .copied()
        .filter(|(existing, _)| *existing != path)
        .collect();
    files.push((path, content));
    files.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    files
}

async fn open(
    subject: &Subject,
    run: &RunId,
    id: WorkspaceId,
    source: Option<RevisionSource>,
) -> Result<Arc<dyn Workspace>, ErrorObject> {
    let mut request = OpenWorkspace::new(run.clone(), id, subject.spec.clone());
    request.source = source;
    subject.provider.open(request).await
}

async fn text(workspace: &dyn Workspace, path: &str) -> Result<Option<String>, String> {
    Ok(ok(workspace.read(path).await, &format!("read {path}"))?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

async fn revision(workspace: &dyn Workspace) -> Result<RevisionId, String> {
    ok(workspace.revision().await, "revision")
}

const CHANGED: &str = "pub fn seed() -> u32 {\n    2\n}\n";

async fn equal_content_has_equal_revisions_across_runs(subject: Subject) -> Outcome {
    let (a, b) = (run_id("suite_a"), run_id("suite_b"));
    let first = ok(open(&subject, &a, ws(1), None).await, "open in suite_a")?;
    let second = ok(open(&subject, &b, ws(1), None).await, "open in suite_b")?;
    let seed = super::revision_of_files(SEED);
    same(
        &revision(first.as_ref()).await?,
        &seed,
        "the seed's revision in suite_a",
    )?;
    same(
        &revision(second.as_ref()).await?,
        &seed,
        "the seed's revision in suite_b",
    )?;
    same(&first.base_revision(), &seed, "the base revision")?;
    let changed = ok(
        first
            .write("src/lib.rs", Some(CHANGED.as_bytes().to_vec()))
            .await,
        "write",
    )?;
    same(
        &changed,
        &super::revision_of_files(&seed_with("src/lib.rs", CHANGED)),
        "the revision of the changed content",
    )?;
    same(
        &ok(
            second
                .write("src/lib.rs", Some(CHANGED.as_bytes().to_vec()))
                .await,
            "write",
        )?,
        &changed,
        "the same change in another run",
    )?;
    let other = ok(
        second
            .write("src/lib.rs", Some(b"pub fn seed() {}\n".to_vec()))
            .await,
        "write",
    )?;
    ensure!(
        other != changed,
        "different content shares the revision {other}"
    );
    // A revision of another run of the same provider can be read.
    same(
        &ok(
            second.read_at(&changed, "src/lib.rs", 1_000).await,
            "read_at",
        )?
        .map(|(content, _)| content),
        &Some(CHANGED.as_bytes().to_vec()),
        "suite_b reads suite_a's revision",
    )?;
    Ok(())
}

async fn source_open(subject: Subject) -> Outcome {
    let (a, b) = (run_id("suite_source"), run_id("suite_opener"));
    let origin = ok(open(&subject, &a, ws(1), None).await, "open the source")?;
    let produced = ok(
        origin
            .write("src/lib.rs", Some(CHANGED.as_bytes().to_vec()))
            .await,
        "write",
    )?;
    let source = RevisionSource::new(a.clone(), ws(1), produced.clone());
    let opened = ok(
        open(&subject, &b, ws(1), Some(source)).await,
        "open from the source",
    )?;
    same(opened.id(), &ws(1), "the identifier in the opening run")?;
    same(&opened.base_revision(), &produced, "the base revision")?;
    same(
        &revision(opened.as_ref()).await?,
        &produced,
        "the first revision",
    )?;
    same(
        &ok(opened.list().await, "list")?,
        &ok(origin.list().await, "list")?,
        "the files",
    )?;
    same(
        &text(opened.as_ref(), "src/lib.rs").await?,
        &Some(CHANGED.to_owned()),
        "the changed file",
    )?;
    // The opener's changes stay its own: the source is only read.
    let edited = ok(
        opened
            .write("README.md", Some(b"# opener\n".to_vec()))
            .await,
        "write in the opener",
    )?;
    same(
        &revision(origin.as_ref()).await?,
        &produced,
        "the source's revision",
    )?;
    same(
        &text(origin.as_ref(), "README.md").await?,
        &Some("# seed\n".to_owned()),
        "the source's file",
    )?;
    let diff = ok(
        opened.diff(&produced).await,
        "diff from the source revision",
    )?;
    same(
        &diff.revision,
        &edited,
        "the diff leads to the opener's revision",
    )?;
    ensure!(
        diff.text.contains("+# opener"),
        "the diff from the source shows the opener's change: {}",
        diff.text
    );
    Ok(())
}

async fn source_open_is_idempotent(subject: Subject) -> Outcome {
    let (a, b) = (run_id("suite_source"), run_id("suite_opener"));
    let origin = ok(open(&subject, &a, ws(1), None).await, "open the source")?;
    let produced = revision(origin.as_ref()).await?;
    let source = RevisionSource::new(a.clone(), ws(1), produced.clone());
    let opened = ok(
        open(&subject, &b, ws(3), Some(source.clone())).await,
        "open from the source",
    )?;
    let edited = ok(
        opened.write("srcx/b.txt", Some(b"opener\n".to_vec())).await,
        "write",
    )?;
    drop(opened);
    for reopen in [false, true] {
        let mut request = OpenWorkspace::new(b.clone(), ws(3), subject.spec.clone());
        request.source = Some(source.clone());
        request.reopen = reopen;
        let again = ok(subject.provider.open(request).await, "open again")?;
        same(
            &revision(again.as_ref()).await?,
            &edited,
            &format!("opened again (reopen {reopen}): its own content, not the source's"),
        )?;
        same(&again.base_revision(), &produced, "the base revision stays")?;
        same(
            &text(again.as_ref(), "srcx/b.txt").await?,
            &Some("opener\n".to_owned()),
            "the opener's file",
        )?;
    }
    Ok(())
}

async fn source_not_found(subject: Subject) -> Outcome {
    let (a, b) = (run_id("suite_source"), run_id("suite_opener"));
    let origin = ok(open(&subject, &a, ws(1), None).await, "open the source")?;
    let produced = revision(origin.as_ref()).await?;
    let unknown = RevisionId::new(format!("rev_{}", "0".repeat(64))).expect("a revision");
    let cases = [
        (a.clone(), unknown.clone(), "a revision nobody produced"),
        (
            run_id("suite_never"),
            produced.clone(),
            "a run the provider never had",
        ),
    ];
    for (run, revision, what) in cases {
        let source = RevisionSource::new(run.clone(), ws(1), revision.clone());
        let error = fails(
            open(&subject, &b, ws(1), Some(source)).await,
            ErrorCode::NotFound,
            what,
        )?;
        same(
            &member(&error, "revision"),
            &Some(revision.as_str().to_owned()),
            &format!("data.revision of {what}"),
        )?;
        same(
            &member(&error, "run"),
            &Some(run.as_str().to_owned()),
            &format!("data.run of {what}"),
        )?;
    }
    // Nothing was created for the opener.
    let mut request = OpenWorkspace::new(b.clone(), ws(1), subject.spec.clone());
    request.reopen = true;
    ensure!(
        subject.provider.open(request).await.is_err(),
        "a failed source open left a workspace behind"
    );
    Ok(())
}

async fn source_outlives_its_run(subject: Subject) -> Outcome {
    let (a, b) = (run_id("suite_source"), run_id("suite_opener"));
    let origin = ok(open(&subject, &a, ws(1), None).await, "open the source")?;
    let produced = ok(
        origin
            .write("src/lib.rs", Some(CHANGED.as_bytes().to_vec()))
            .await,
        "write",
    )?;
    drop(origin);
    let source = RevisionSource::new(a.clone(), ws(1), produced.clone());
    let opened = ok(
        open(&subject, &b, ws(1), Some(source.clone())).await,
        "open from the source",
    )?;
    ok(
        subject.provider.release_run(&a).await,
        "release the source run",
    )?;
    let edited = ok(
        opened.write("README.md", Some(b"# later\n".to_vec())).await,
        "write after the release",
    )?;
    same(
        &ok(
            opened.read_at(&produced, "src/lib.rs", 1_000).await,
            "read_at",
        )?
        .map(|(content, _)| content),
        &Some(CHANGED.as_bytes().to_vec()),
        "the source revision, read by the opener",
    )?;
    let listing = ok(
        opened.list_entries(Some(&produced), "", 100).await,
        "list_entries at the source revision",
    )?;
    same(
        &listing.entries.len(),
        &SEED.len(),
        "the entries of the source revision",
    )?;
    let diff = ok(
        opened.diff(&produced).await,
        "diff from the source revision",
    )?;
    same(&diff.revision, &edited, "the diff's revision")?;
    drop(opened);
    let mut request = OpenWorkspace::new(b.clone(), ws(1), subject.spec.clone());
    request.source = Some(source);
    request.reopen = true;
    let again = ok(subject.provider.open(request).await, "reopen the opener")?;
    same(
        &revision(again.as_ref()).await?,
        &edited,
        "the opener's content",
    )?;
    same(
        &again.base_revision(),
        &produced,
        "the opener's base revision",
    )?;
    Ok(())
}

async fn listing_and_reading_at_a_revision(subject: Subject) -> Outcome {
    let run = run_id("suite_listing");
    let workspace = ok(open(&subject, &run, ws(1), None).await, "open")?;
    let seed = revision(workspace.as_ref()).await?;
    ok(
        workspace
            .write("src/lib.rs", Some(CHANGED.as_bytes().to_vec()))
            .await,
        "write",
    )?;
    ok(workspace.write("README.md", None).await, "delete")?;
    let sizes = |files: &[(&str, &str)]| -> Vec<EntryInfo> {
        files
            .iter()
            .map(|(path, content)| EntryInfo::new(*path, TreeKind::File, content.len() as u64))
            .collect()
    };
    // At the seed revision: the seed, whatever the workspace holds now.
    let past = ok(
        workspace.list_entries(Some(&seed), "", 100).await,
        "list_entries",
    )?;
    same(
        &past.entries,
        &sizes(SEED),
        "the entries at the seed revision",
    )?;
    ensure!(!past.truncated, "a complete listing is not truncated");
    let now = ok(workspace.list_entries(None, "", 100).await, "list_entries")?;
    let current = [
        ("src/lib.rs", CHANGED),
        ("src/main.rs", SEED[2].1),
        ("srcx/b.txt", SEED[3].1),
    ];
    same(&now.entries, &sizes(&current), "the current entries")?;
    // Reading at the seed revision.
    same(
        &ok(
            workspace.read_at(&seed, "src/lib.rs", 1_000).await,
            "read_at",
        )?,
        &Some((SEED[1].1.as_bytes().to_vec(), SEED[1].1.len() as u64)),
        "a file as it was",
    )?;
    same(
        &ok(workspace.read_at(&seed, "README.md", 3).await, "read_at")?,
        &Some((b"# s".to_vec(), SEED[0].1.len() as u64)),
        "the head of a deleted file, and its size",
    )?;
    same(
        &ok(workspace.read_at(&seed, "missing.txt", 10).await, "read_at")?,
        &None,
        "a file that did not exist",
    )?;
    // Bounded, with truncation.
    let first = ok(
        workspace.list_entries(Some(&seed), "", 1).await,
        "list_entries",
    )?;
    same(&first.entries, &sizes(&SEED[..1]), "the first entry")?;
    ensure!(first.truncated, "a listing cut at its limit is truncated");
    let exact = ok(
        workspace.list_entries(Some(&seed), "", SEED.len()).await,
        "list_entries",
    )?;
    ensure!(
        !exact.truncated,
        "a listing of exactly the limit is not truncated"
    );
    // Prefixes match at segment boundaries.
    for prefix in ["src", "src/"] {
        let listing = ok(
            workspace.list_entries(Some(&seed), prefix, 100).await,
            "list_entries",
        )?;
        same(
            &listing.entries,
            &sizes(&SEED[1..3]),
            &format!("the entries under {prefix:?} (not srcx/)"),
        )?;
    }
    let one = ok(
        workspace.list_entries(None, "src/lib.rs", 100).await,
        "list_entries",
    )?;
    same(
        &one.entries,
        &sizes(&[("src/lib.rs", CHANGED)]),
        "a prefix that names a file",
    )?;
    // Refusals.
    for limit in [0, MAX_LIST_ENTRIES + 1] {
        let error = fails(
            workspace.list_entries(None, "", limit).await,
            ErrorCode::ValidationFailed,
            &format!("a limit of {limit}"),
        )?;
        same(
            &member(&error, "stage"),
            &Some("input".to_owned()),
            "the stage",
        )?;
    }
    for prefix in ["../outside", "/etc", "src/../..", "a//b", "./src"] {
        fails(
            workspace.list_entries(None, prefix, 10).await,
            ErrorCode::ValidationFailed,
            &format!("the prefix {prefix:?}"),
        )?;
    }
    let unknown = RevisionId::new(format!("rev_{}", "f".repeat(64))).expect("a revision");
    for result in [
        workspace
            .list_entries(Some(&unknown), "", 10)
            .await
            .map(|_| ()),
        workspace
            .read_at(&unknown, "src/lib.rs", 10)
            .await
            .map(|_| ()),
    ] {
        let error = fails(result, ErrorCode::NotFound, "an unknown revision")?;
        same(
            &member(&error, "revision"),
            &Some(unknown.as_str().to_owned()),
            "data.revision",
        )?;
    }
    Ok(())
}
