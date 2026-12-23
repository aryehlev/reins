//! Diagnostics. A question about one file is asked under the question's own hold on the state. A
//! question about everything is a task of the session: it may take minutes, a call that comes
//! later joins it, and a change of the files ends it.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use reins_core::workspace::Workspace;
use reins_protocol::{ErrorCode, ErrorObject};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::answer::{File, Lines, Problem};
use crate::ask::{Stop, Turn, INSTEAD};
use crate::events::{is_problem, Signals, When};
use crate::pool::Lease;
use crate::preset::{Diagnostics, Open, Projects};
use crate::session::lock;
use crate::sync::{MAX_OPEN, MAX_PROJECTS, UNREADABLE};
use crate::text::{cut, one_line};

/// How many files are asked about one by one.
const MAX_FILES: usize = 200;
/// How many of them under one hold on the state, which keeps changes waiting.
const BATCH: usize = 10;
/// The same for a server that pushes what it finds. It may say nothing of a clean file, so they
/// are waited for together. All of them can be open at the same time.
const PUSH_BATCH: usize = MAX_OPEN - 10;
/// A server may be silent about a file that is as clean as it was; longer than this after a
/// change, or after it pushed something for another file, is not waited.
const PUSH_LIMIT: Duration = Duration::from_secs(5);
/// A push may be followed by a better one that soon.
const PUSH_QUIET: Duration = Duration::from_secs(1);
/// How long after the first run of `cargo check` the one of another project may begin, and how long
/// the first may take when the server is not well and may not start it.
const CHECK_START: Duration = Duration::from_secs(1);

/// The problems of everything the server handles, with what an answer shows of them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Report {
    pub problems: Vec<(Problem, Value)>,
    /// Why problems of any file may be missing.
    pub note: Option<String>,
    /// Which files were left out.
    pub left_out: Option<String>,
    /// Whether something was missing that may come without a change in the workspace.
    pub missing: bool,
}

/// What a note repeats of `problem`: it may be long.
fn first_line(problem: &Problem) -> String {
    one_line(problem.message.lines().next().unwrap_or_default())
}

impl Report {
    /// Take the errors out of `found`, which is what the server finds by itself in a file, when
    /// cargo finds none anywhere: the server is wrong, or cargo has not built the file, as with an
    /// example that needs a feature. The note says so.
    pub fn doubt(&self, found: &mut Vec<(Problem, Value)>) -> Option<String> {
        if self.note.is_some() {
            return None;
        }
        let first = found
            .iter()
            .find(|(problem, _)| !problem.warning)?
            .0
            .clone();
        found.retain(|(problem, _)| problem.warning);
        let (line, says) = (first.spot.line + 1, cut(&one_line(&first.message), 300));
        let what = "it is wrong, or cargo does not build this file";
        Some(format!(
            "cargo finds no error, but the server does in line {line} ({says}): {what}; {INSTEAD}"
        ))
    }
}

type Outcome = Option<Result<Arc<Report>, Stop>>;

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
    /// How many runs had begun in all before it.
    before: u64,
    /// How many begin, one for each project. The server may have fewer: a package can belong to a
    /// workspace beside it.
    projects: u64,
    asked: Instant,
}

impl Run {
    /// Whether it has begun everywhere, or nothing begins because the server is not well.
    fn has_begun(self, signals: &Signals, now: Instant) -> When {
        let status = signals.status.as_ref();
        let begun = signals.checks - self.before;
        let last = if begun >= self.projects {
            return When::Now;
        } else if begun > 0 {
            signals.began
        } else if status.is_some_and(|status| status.trouble.is_some() || status.check.is_some()) {
            signals.heard
        } else {
            return When::Event;
        };
        When::from(last.max(self.asked) + CHECK_START, now)
    }

    fn has_ended(self, signals: &Signals, now: Instant) -> When {
        if signals.checking() {
            When::Event
        } else {
            self.has_begun(signals, now)
        }
    }
}

/// When it is no longer waited for what a server pushes for the file `path` after `since`.
fn pushed(signals: &Signals, path: &str, since: Instant, now: Instant) -> When {
    match signals.pushed.get(path) {
        Some(pushed) if pushed.at >= since => When::from(pushed.at + PUSH_QUIET, now),
        _ => {
            let last = signals.pushed.values().map(|pushed| pushed.at).max();
            When::from(last.map_or(since, |last| last.max(since)) + PUSH_LIMIT, now)
        }
    }
}

impl Check {
    /// Whether it goes on.
    pub fn running(&self) -> bool {
        self.outcome.has_changed().is_ok() && self.outcome.borrow().is_none()
    }

    /// Join the check of the state `turn` is about, or start it. It is given up after `limit`.
    fn join(turn: &Turn, limit: Duration) -> watch::Receiver<Outcome> {
        // The state cannot change while the turn holds it, and a change drops the check.
        let mut check = lock(&turn.session().check);
        let check = check.get_or_insert_with(|| {
            let (sender, outcome) = watch::channel(None);
            let work = Work {
                lease: turn.lease.share(),
                workspace: turn.workspace.clone(),
                until: Instant::now() + limit,
            };
            let task = tokio::spawn(async move {
                let outcome = match work.check().await {
                    Ok(None) => return,
                    Ok(Some(report)) => Ok(Arc::new(report)),
                    Err(stop) => Err(stop),
                };
                sender.send_replace(Some(outcome));
            });
            Check {
                outcome,
                task: task.abort_handle(),
            }
        });
        check.outcome.clone()
    }

    /// Wait for the check of the state `turn` is about, which is let go: others may change it.
    pub async fn wait(turn: Turn, until: Instant, limit: Duration) -> Result<Joined, Stop> {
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
        let Ok(Some(ended)) = ended else {
            return Ok(Joined::Changed);
        };
        if ended.as_ref().map_or(true, |report| report.missing) {
            // The next question starts another one.
            let mut check = lock(&lease.session.check);
            check.take_if(|check| check.outcome.same_channel(&outcome));
        }
        ended.map(Joined::Done)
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

    /// Hold the state this is about, with the files `open` open. There is no other: whoever takes
    /// note of a change ends this task before the state is another one.
    async fn hold(&self, open: Vec<String>) -> Result<Option<Turn>, Stop> {
        let synced = self
            .lease
            .session
            .sync(&self.workspace, open, false)
            .await?;
        Ok(synced.map(|synced| Turn {
            synced,
            lease: self.lease.share(),
            workspace: self.workspace.clone(),
            wait: self.until,
            until: self.until,
        }))
    }

    async fn one_by_one(&self) -> Result<Option<Report>, Stop> {
        let Some(turn) = self.hold(Vec::new()).await? else {
            return Ok(None);
        };
        let session = turn.session().clone();
        let traits = session.server.traits;
        let changed = |path: &String| turn.synced.changed.contains(path);
        let sources = session.built(&turn.synced.files).cloned();
        let (mut files, others): (Vec<String>, Vec<String>) = sources.partition(changed);
        files.extend(others);
        let left_out = files.len().saturating_sub(MAX_FILES);
        files.truncate(MAX_FILES);
        drop(turn);

        let opens = matches!(traits.open, Open::ForDiagnostics | Open::Always)
            && traits.diagnostics != Diagnostics::TsServer;
        let mut problems = Vec::new();
        let mut failed: Option<(usize, String)> = None;
        let pushes = session.pushes();
        let mut silent = Vec::new();
        for batch in files.chunks(if pushes { PUSH_BATCH } else { BATCH }) {
            let open = if opens { batch.to_vec() } else { Vec::new() };
            let Some(turn) = self.hold(open).await? else {
                return Ok(None);
            };
            for path in batch {
                if opens && !turn.synced.is_open(path) {
                    let first = || (0, format!("{path}: it {UNREADABLE}"));
                    failed.get_or_insert_with(first).0 += 1;
                    continue;
                }
                match turn.problems(path).await {
                    Ok(found) => problems.extend(found),
                    Err(Stop::Failed(error)) if session.end().is_none() => {
                        let first = || (0, format!("{path}: {}", error.message));
                        failed.get_or_insert_with(first).0 += 1;
                    }
                    Err(stop) => return Err(stop),
                }
                if turn.is_silent(path) {
                    silent.push(path);
                }
            }
        }
        let Some(turn) = self.hold(Vec::new()).await? else {
            return Ok(None);
        };
        let silent = silent.first().map(|first| match silent.len() {
            1 => turn.silent(first),
            count => turn.silent(&format!("{count} files, such as {first}")),
        });
        let failed = failed
            .map(|(count, first)| format!("{count} files could not be checked, such as {first}"));
        // What is said of every server without a preset says less than these.
        let said = failed.clone().or(silent).filter(|_| traits.unknown());
        let left_out = match (left_out, said.or_else(|| turn.note(true))) {
            (0, Some(note)) => Some(note),
            // The answer about an open file is one about its code in any case.
            (0, None) if opens => None,
            (0, None) => turn.missed_of_all().await?.or_else(|| turn.broken()),
            (count, _) => {
                let what = "files were left out; ask about them with path";
                Some(format!("{count} {what}"))
            }
        };
        Ok(Some(Report {
            problems,
            note: None,
            left_out: left_out.or(failed),
            missing: session.missing().is_some(),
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
            let over = async {
                self.wait(|signals, now| run.has_begun(signals, now))
                    .await?;
                // Refused when it has parameters.
                connection
                    .notify("rust-analyzer/cancelFlycheck", Value::Null)
                    .await;
                self.wait(|signals, now| run.has_ended(signals, now)).await
            };
            let over = over.await;
            *last = None;
            over?;
        }
        let run = Run {
            before: session.events.signals.borrow().checks,
            projects: projects.clamp(1, MAX_PROJECTS) as u64,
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
        let ended = self.wait(|signals, now| run.has_ended(signals, now)).await;
        // Also when it is given up, so that the next one does not wait for it too.
        *last = None;
        drop(last);
        ended?;

        let Some(turn) = self.hold(Vec::new()).await? else {
            return Ok(None);
        };
        // The last push may come after the end of the run, but before the answer to a question.
        if let Some(path) = session.sources(&turn.synced.files).next() {
            let params = json!({"textDocument": turn.document(path)});
            // Refused when no project could be loaded.
            turn.try_to("textDocument/documentSymbol", params).await?;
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
        let missing = failed.is_some() || session.missing().is_some();
        let note = if let Some(failed) = failed {
            let what = "only what the server finds by itself is listed";
            Some(format!("cargo check could not run ({failed}); {what}"))
        } else if let Some(error) = found.iter().find(|problem| !problem.warning) {
            let what = "does not check code that depends on a crate with errors";
            // It may be in a file that is not in the list, because it is not in the workspace.
            let (File::Inside(path) | File::Outside(path)) = &error.spot.file;
            let says = first_line(error);
            Some(format!(
                "cargo {what} ({path}: {says}); correct them and ask again"
            ))
        } else {
            None
        };
        let left_out = match turn.note(true) {
            None => turn.missed_of_all().await?,
            note => note,
        };
        Ok(Some(Report {
            problems: turn.shown(found).await?,
            note,
            left_out,
            missing,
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
    /// Have a Go server say what it finds in every module, so that it is known what is
    /// [missing](Session::missing). By itself it does so a while after a change.
    pub async fn find_missing(&self, until: Instant) {
        let session = self.session();
        if session.server.traits.projects != Projects::Go {
            return;
        }
        // The name of a file stands for the module it would be in, whether there is one or not.
        let file = |dir: &String| session.uri(format!("{dir}/any.go").trim_start_matches('/'));
        let files: Vec<String> = self.synced.projects.iter().map(file).collect();
        let command = "gopls.diagnose_files";
        let params = json!({"command": command, "arguments": [{"Files": files}]});
        let said = self.try_to("workspace/executeCommand", params);
        // What it does not say in time may still come.
        let _ = tokio::time::timeout_at(until, said).await;
    }

    /// The errors and warnings of the file `path`, as far as the server finds them by itself.
    pub async fn problems(&self, path: &str) -> Result<Vec<(Problem, Value)>, Stop> {
        let session = self.session();
        let mut found = Vec::new();
        let file = File::Inside(path.to_owned());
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
            Diagnostics::Offered if session.pushes() => {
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
        let pushed = |signals: &Signals, now: Instant| pushed(signals, &at, since, now);
        let name = &session.server.name;
        let waited = session.events.wait(self.wait, pushed).await;
        waited.map_err(|end| end.into_error(name))?;
        session.answered.store(true, Ordering::Relaxed);
        let signals = session.events.signals.borrow();
        Ok(signals
            .pushed
            .get(&at)
            .map(|pushed| pushed.items.clone())
            .unwrap_or_default())
    }

    /// Whether the server has pushed nothing for the file `path` since it was last told something.
    pub fn is_silent(&self, path: &str) -> bool {
        let session = self.session();
        if !session.pushes() {
            return false;
        }
        let signals = session.events.signals.borrow();
        let pushed = signals.pushed.get(&self.absolute(path));
        pushed.is_none_or(|pushed| Some(pushed.at) < self.synced.sent(path))
    }

    /// The note for `what` the server [is silent](Self::is_silent) about.
    pub fn silent(&self, what: &str) -> String {
        let name = &self.session().server.name;
        let what = match self.synced.told {
            Some(_) => {
                format!("since the last change about {what}, so what is listed may be older")
            }
            None => format!("about {what}, so there may be errors that are not listed"),
        };
        format!("{name} has said nothing {what}; {INSTEAD}")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{Events, Pushed, Status};

    #[test]
    fn a_server_that_pushes_is_waited_for_while_it_works() {
        let events = Events::new(Value::Null);
        let since = Instant::now();
        let second = Duration::from_secs(1);
        let when = |path| {
            let signals = events.signals.borrow();
            pushed(&signals, path, since, since)
        };
        let push = |path: &str, at| {
            let items = Vec::new();
            events.signals.send_modify(|signals| {
                signals.pushed.insert(path.to_owned(), Pushed { at, items });
            });
        };
        assert_eq!(when("a"), When::At(since + PUSH_LIMIT));
        // What was pushed before the change does not count.
        let long_ago = since.checked_sub(second).unwrap();
        push("a", long_ago);
        assert_eq!(when("a"), When::At(since + PUSH_LIMIT));
        // It goes through the files one after the other.
        push("b", since + 4 * second);
        assert_eq!(when("a"), When::At(since + 4 * second + PUSH_LIMIT));
        push("a", since + 6 * second);
        assert_eq!(when("a"), When::At(since + 6 * second + PUSH_QUIET));
    }

    #[test]
    fn a_run_of_cargo_begins_soon_after_it_was_asked_for_or_after_the_last_one() {
        let events = Events::new(Value::Null);
        let second = Duration::from_secs(1);
        let long_ago = Instant::now();
        let asked = long_ago + 60 * second;
        let run = Run {
            before: 0,
            projects: 2,
            asked,
        };
        let ended = |now| run.has_ended(&events.signals.borrow(), now);
        assert_eq!(ended(asked), When::Event);
        // It may not begin, because the server is not well, which it said long ago.
        events.signals.send_modify(|signals| {
            signals.heard = long_ago;
            signals.status = Some(Status {
                quiescent: true,
                trouble: Some("no".to_owned()),
                check: None,
            });
        });
        assert_eq!(ended(asked), When::At(asked + second));
        // The one of the other project may begin soon after the first.
        let began = asked + 5 * second;
        events.signals.send_modify(|signals| {
            signals.checks = 1;
            signals.began = began;
        });
        assert_eq!(ended(began), When::At(began + second));
        assert_eq!(ended(began + second), When::Now);
        events.signals.send_modify(|signals| signals.checks = 2);
        assert_eq!(ended(began), When::Now);
    }
}
