//! Diagnostics. A question about one file is asked under the question's own hold on the state. A
//! question about everything is a task of the session: it may take minutes, a call that comes
//! later joins it, and a change of the files ends it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use reins_core::workspace::Workspace;
use reins_protocol::ident::RevisionId;
use reins_protocol::{ErrorCode, ErrorObject};
use reins_tools::objects::Kind;
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::answer::{File, Lines, Problem};
use crate::ask::{Stop, Turn};
use crate::events::{is_problem, Signals, When};
use crate::pool::Lease;
use crate::preset::{Diagnostics, Open};
use crate::session::lock;

/// How many files are asked about one by one.
const MAX_FILES: usize = 200;
/// How many of them under one hold on the state, which keeps changes waiting.
const BATCH: usize = 10;
/// A server may be silent about a file that is as clean as it was; longer than this after a change
/// is not waited.
const PUSH_LIMIT: Duration = Duration::from_secs(5);
/// A push may be followed by a better one that soon.
const PUSH_QUIET: Duration = Duration::from_secs(1);
/// How long `cargo check` may take to begin when the server is not well and may not start it.
const CHECK_START: Duration = Duration::from_secs(1);

/// The problems of everything the server handles, with what an answer shows of them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Report {
    pub problems: Vec<(Problem, Value)>,
    /// Why problems of any file may be missing.
    pub note: Option<String>,
    /// Which files were left out.
    pub left_out: Option<String>,
}

type Outcome = Option<Result<Arc<Report>, ErrorObject>>;

/// A check that goes on or is done. Its outcome is closed without a value when the files changed.
pub(crate) struct Check {
    outcome: watch::Receiver<Outcome>,
    task: AbortHandle,
}

impl Drop for Check {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A run of `cargo check` that was asked for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Run {
    /// How many runs have begun in all once this one has begun for every project.
    begun: u64,
    asked: Instant,
}

impl Run {
    /// Whether it has begun everywhere, or nothing begins because the server is not well.
    fn has_begun(self, signals: &Signals, now: Instant) -> When {
        let status = signals.status.as_ref();
        if signals.checks >= self.begun {
            When::Now
        } else if status.is_some_and(|status| status.trouble.is_some() || status.check.is_some()) {
            When::from(signals.heard.max(self.asked) + CHECK_START, now)
        } else {
            When::Event
        }
    }

    fn has_ended(self, signals: &Signals, now: Instant) -> When {
        if signals.checking() {
            When::Event
        } else {
            self.has_begun(signals, now)
        }
    }
}

impl Check {
    /// Join the check of the state `turn` is about, or start it. It is given up after `limit`.
    fn join(turn: &Turn, limit: Duration) -> watch::Receiver<Outcome> {
        // The state cannot change while the turn holds it, and a change drops the check.
        let mut check = lock(&turn.session().check);
        let check = check.get_or_insert_with(|| {
            let (sender, outcome) = watch::channel(None);
            let work = Work {
                lease: turn.lease.share(),
                workspace: turn.workspace.clone(),
                revision: turn.synced.revision.clone(),
                until: Instant::now() + limit,
            };
            let task = tokio::spawn(async move {
                let outcome = match work.check().await {
                    Ok(None) => return,
                    Ok(Some(report)) => Ok(report),
                    Err(Stop::Failed(error)) => Err(error),
                    Err(Stop::Note(note)) => Ok(Report {
                        note: Some(note),
                        ..Report::default()
                    }),
                };
                sender.send_replace(Some(outcome.map(Arc::new)));
            });
            Check {
                outcome,
                task: task.abort_handle(),
            }
        });
        check.outcome.clone()
    }

    /// Wait for the check of the state `turn` is about, which is let go: others may change it.
    pub async fn wait(turn: Turn, until: Instant, limit: Duration) -> Result<Joined, ErrorObject> {
        let mut outcome = Self::join(&turn, limit);
        let Turn { lease, synced, .. } = turn;
        drop(synced);
        let ended = async {
            outcome
                .wait_for(Option::is_some)
                .await
                .map(|ended| ended.clone())
        };
        let Ok(ended) = tokio::time::timeout_at(until, ended).await else {
            return Ok(Joined::Late);
        };
        match ended {
            Err(_) | Ok(None) => Ok(Joined::Changed),
            Ok(Some(Ok(report))) => Ok(Joined::Done(report)),
            Ok(Some(Err(error))) => {
                // The next question starts another one.
                let mut check = lock(&lease.session.check);
                check.take_if(|check| check.outcome.same_channel(&outcome));
                Err(error)
            }
        }
    }
}

/// How waiting for a check ended.
pub(crate) enum Joined {
    Done(Arc<Report>),
    /// It was given up because the files changed.
    Changed,
    Late,
}

/// What the task of a check needs. The lease keeps the server from being stopped meanwhile.
struct Work {
    lease: Lease,
    workspace: Arc<dyn Workspace>,
    revision: Option<RevisionId>,
    until: Instant,
}

impl Work {
    /// `None` when the files have changed.
    async fn check(&self) -> Result<Option<Report>, Stop> {
        match self.lease.session.server.traits.diagnostics {
            Diagnostics::Flycheck => self.cargo_check().await,
            _ => self.one_by_one().await,
        }
    }

    /// Hold the state this is about, with the files `open` open.
    async fn hold(&self, open: Vec<String>) -> Result<Option<Turn>, Stop> {
        let synced = self.lease.session.sync(&self.workspace, open).await?;
        let synced = synced.filter(|synced| synced.revision == self.revision);
        Ok(synced.map(|synced| Turn {
            synced,
            lease: self.lease.share(),
            workspace: self.workspace.clone(),
            until: self.until,
        }))
    }

    async fn one_by_one(&self) -> Result<Option<Report>, Stop> {
        let Some(turn) = self.hold(Vec::new()).await? else {
            return Ok(None);
        };
        let session = turn.session().clone();
        let traits = session.server.traits;
        let handled = |path: &&String| {
            session.server.language(path).is_some()
                && matches!(turn.synced.files.get(*path), Some((kind, _)) if *kind != Kind::Link)
        };
        let changed: BTreeSet<&String> = turn.synced.changed.iter().filter(handled).collect();
        let others = turn.synced.files.keys().filter(handled);
        let others = others.filter(|path| !changed.contains(path));
        let mut files: Vec<String> = changed.iter().copied().chain(others).cloned().collect();
        let left_out = files.len().saturating_sub(MAX_FILES);
        files.truncate(MAX_FILES);
        drop(turn);

        let opens = matches!(traits.open, Open::ForDiagnostics | Open::Always)
            && traits.diagnostics != Diagnostics::TsServer;
        let mut problems = Vec::new();
        let mut failed: Option<(usize, String)> = None;
        for batch in files.chunks(BATCH) {
            let open = if opens { batch.to_vec() } else { Vec::new() };
            let Some(turn) = self.hold(open).await? else {
                return Ok(None);
            };
            for path in batch {
                match turn.problems(path).await {
                    Ok(found) => problems.extend(found),
                    Err(Stop::Failed(error)) if session.end().is_none() => {
                        let first = || (0, format!("{path}: {}", error.message));
                        failed.get_or_insert_with(first).0 += 1;
                    }
                    Err(stop) => return Err(stop),
                }
            }
        }
        let Some(turn) = self.hold(Vec::new()).await? else {
            return Ok(None);
        };
        let left_out = match (left_out, turn.note(true)) {
            (0, Some(note)) => Some(note),
            (0, None) => turn.missed(|_| true).await?,
            (count, _) => {
                let what = "files were left out; ask about them with path";
                Some(format!("{count} {what}"))
            }
        };
        let failed = failed
            .map(|(count, first)| format!("{count} files could not be checked, such as {first}"));
        Ok(Some(Report {
            problems,
            note: None,
            left_out: left_out.or(failed),
        }))
    }

    /// Check the whole workspace with cargo. The compiler's errors are pushed; those of other files
    /// that a change broke are found by nothing else.
    async fn cargo_check(&self) -> Result<Option<Report>, Stop> {
        let session = &self.lease.session;
        let connection = &session.link().connection;
        let projects = session.synced.read().await.projects.len();
        let mut last = session.cargo_check.lock().await;
        if let Some(run) = *last {
            // It was about files that have changed since. It can be cut short once it has begun:
            // the server says nothing of one that is replaced before that, and what it says next
            // could be about either.
            self.wait(|signals, now| run.has_begun(signals, now))
                .await?;
            connection
                .notify("rust-analyzer/cancelFlycheck", json!({}))
                .await;
            self.wait(|signals, now| run.has_ended(signals, now))
                .await?;
        }
        let begun = session.events.signals.borrow().checks;
        let run = Run {
            begun: begun + projects.clamp(1, crate::sync::MAX_PROJECTS) as u64,
            asked: Instant::now(),
        };
        let params = json!({"textDocument": null});
        session
            .events
            .signals
            .send_modify(|signals| signals.unchecked = None);
        connection.notify("rust-analyzer/runFlycheck", params).await;
        // No other await in between: a check that is given up has asked for it and noted it, or
        // neither.
        *last = Some(run);
        self.wait(|signals, now| run.has_ended(signals, now))
            .await?;
        *last = None;
        drop(last);

        let Some(turn) = self.hold(Vec::new()).await? else {
            return Ok(None);
        };
        // The last push may come after the end of the run, but before the answer to a question.
        let handled = |path: &&String| session.server.language(path).is_some();
        if let Some(path) = turn.synced.files.keys().find(handled) {
            let params = json!({"textDocument": turn.document(path)});
            turn.ask("textDocument/documentSymbol", params).await?;
        }
        let pushed = session.events.signals.borrow().pushed.clone();
        let mut found = Vec::new();
        for (path, pushed) in &pushed {
            let file = turn.file_at(path);
            found.extend(
                pushed
                    .items
                    .iter()
                    .map(|item| Problem::parse(item, file.clone())),
            );
        }
        let failed = {
            let signals = session.events.signals.borrow();
            let status = signals.status.as_ref();
            let now = status.and_then(|status| status.check.clone());
            now.or(signals.unchecked.clone())
        };
        let note = if let Some(failed) = failed {
            let what = "only what the server finds by itself is listed";
            Some(format!("cargo check could not run ({failed}); {what}"))
        } else if found.iter().any(|problem| !problem.warning) {
            let what = "does not check code that depends on a crate with errors";
            Some(format!("cargo {what}; correct them and ask again"))
        } else {
            None
        };
        let left_out = match turn.note(true) {
            None => turn.missed(|_| true).await?,
            note => note,
        };
        Ok(Some(Report {
            problems: turn.shown(found).await?,
            note,
            left_out,
        }))
    }

    async fn wait(&self, when: impl Fn(&Signals, Instant) -> When) -> Result<(), Stop> {
        let session = &self.lease.session;
        let name = &session.server.name;
        match session.events.wait(self.until, when).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                let message = format!("{name} did not finish its check");
                Err(ErrorObject::new(ErrorCode::ToolFailed, message).into())
            }
            Err(end) => Err(end.into_error(name).into()),
        }
    }
}

impl Turn {
    /// The errors and warnings of the file `path`, as far as the server finds them by itself.
    pub async fn problems(&self, path: &str) -> Result<Vec<(Problem, Value)>, Stop> {
        let session = self.session();
        let mut found = Vec::new();
        let file = File::Inside(path.to_owned());
        let offered = || session.link().pulls || !session.events.signals.borrow().pulls.is_empty();
        match session.server.traits.diagnostics {
            Diagnostics::TsServer => {
                for command in ["syntacticDiagnosticsSync", "semanticDiagnosticsSync"] {
                    let arguments = json!({"file": self.absolute(path)});
                    let answer = self.tsserver(command, arguments).await?;
                    let items = answer.as_array().into_iter().flatten();
                    let problem = |item| Problem::from_tsserver(item, file.clone());
                    found.extend(items.filter_map(problem));
                }
            }
            Diagnostics::Offered if !offered() => {
                let items = self.pushed(path).await?;
                found.extend(items.iter().map(|item| Problem::parse(item, file.clone())));
            }
            _ => {
                let params = json!({"textDocument": self.document(path)});
                let answer = self.ask("textDocument/diagnostic", params).await?;
                let items = answer["items"].as_array().into_iter().flatten();
                let items = items.filter(|item| is_problem(item));
                found.extend(items.map(|item| Problem::parse(item, file.clone())));
            }
        }
        Ok(self.shown(found).await?)
    }

    /// What the server pushes for the open file `path`, once it has been silent about it for a
    /// moment.
    async fn pushed(&self, path: &str) -> Result<Vec<Value>, Stop> {
        let session = self.session();
        let since = self.synced.sent(path).unwrap_or(session.born);
        let at = self.absolute(path);
        let pushed = |signals: &Signals, now: Instant| match signals.pushed.get(&at) {
            Some(pushed) if pushed.at >= since => When::from(pushed.at + PUSH_QUIET, now),
            _ => When::from(since + PUSH_LIMIT, now),
        };
        let name = &session.server.name;
        let waited = session.events.wait(self.until, pushed).await;
        waited.map_err(|end| end.into_error(name))?;
        let signals = session.events.signals.borrow();
        Ok(signals
            .pushed
            .get(&at)
            .map(|pushed| pushed.items.clone())
            .unwrap_or_default())
    }

    /// The problems of files of the workspace, with what an answer shows of each.
    async fn shown(&self, problems: Vec<Problem>) -> Result<Vec<(Problem, Value)>, ErrorObject> {
        let mut lines = Lines::new(self);
        let mut shown = Vec::new();
        for problem in problems {
            if let Some(value) = lines.problem(&problem).await? {
                shown.push((problem, value));
            }
        }
        Ok(shown)
    }
}
