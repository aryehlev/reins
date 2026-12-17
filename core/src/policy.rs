//! Policy: allow, deny or defer a tool action before it runs (specification section 10.4).
//!
//! The engine performs the permission check at execution time in a fixed order: an earlier
//! denial of the identical action, then the grants, then the policy. This module has the third
//! step: the [`Policy`] trait for policies served by the host (`config.policy` is
//! `{"kind": "host", "name": ...}`), and [`evaluate`], the exact algorithm of the static policy
//! of the run configuration (rule order, effect classes, path globs, most restrictive wins).

use async_trait::async_trait;
use reins_protocol::adapter::{PolicyDecision, PolicyQuery};

use crate::call::CancelToken;
use reins_protocol::common::{EffectClass, PolicyDecisionKind};
use reins_protocol::config::{PolicyRule, StaticPolicy};

/// A policy served by the host.
///
/// It decides; it cannot widen the grants of the run, which are checked before it is asked.
/// With `defer`, `deadline_ms` sets when the approval request expires.
#[async_trait]
pub trait Policy: Send + Sync {
    /// Decide about one tool action. The query carries the exact arguments, their hash, the
    /// declared effects, the workspace and its revision, and the paths and patch when known.
    async fn decide(&self, query: PolicyQuery) -> PolicyDecision;

    /// Decide, knowing how long the engine waits and when it stops waiting (section 7.8,
    /// revision 1.4). The engine calls this method, never [`decide`](Policy::decide) directly:
    /// `deadline_ms` is the time it waits for the decision, which can be shorter than
    /// `config.deadlines.decide_ms` when the run's `max_elapsed_ms` leaves less, and `cancel` is
    /// the query's own token, cancelled with its [reason](crate::call::StopReason) when the
    /// engine stops waiting (the deadline, or a cancellation of the run). A policy served by
    /// another process forwards both: the deadline as the query's `deadline_ms`, the
    /// cancellation as a `cancel`.
    ///
    /// The default calls [`decide`](Policy::decide), so a policy that answers at once needs
    /// nothing else.
    async fn decide_within(
        &self,
        query: PolicyQuery,
        deadline_ms: u64,
        cancel: CancelToken,
    ) -> PolicyDecision {
        let _ = (deadline_ms, cancel);
        self.decide(query).await
    }
}

/// A host policy made of a function.
pub struct FnPolicy<F>(pub F);

#[async_trait]
impl<F> Policy for FnPolicy<F>
where
    F: Fn(&PolicyQuery) -> PolicyDecision + Send + Sync,
{
    async fn decide(&self, query: PolicyQuery) -> PolicyDecision {
        (self.0)(&query)
    }
}

#[async_trait]
impl Policy for StaticPolicy {
    async fn decide(&self, query: PolicyQuery) -> PolicyDecision {
        evaluate(
            self,
            query.tool.as_str(),
            &query.effects,
            query.paths.as_deref(),
        )
        .decision
    }
}

/// The outcome of a static policy, with the index of the deciding rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticVerdict {
    /// The decision, its reason and, for `defer`, the deadline.
    pub decision: PolicyDecision,
    /// Index in `rules` of the rule that produced the decision; `None` when the default did.
    pub rule: Option<u64>,
}

fn restrictiveness(decision: PolicyDecisionKind) -> u8 {
    match decision {
        PolicyDecisionKind::Deny => 2,
        PolicyDecisionKind::Defer => 1,
        PolicyDecisionKind::Allow => 0,
    }
}

/// Evaluate a static policy for a tool with declared `effects` that touches `paths` (when the
/// tool can tell), exactly as section 10.4 defines it.
pub fn evaluate(
    policy: &StaticPolicy,
    tool: &str,
    effects: &[EffectClass],
    paths: Option<&[String]>,
) -> StaticVerdict {
    let rules: &[PolicyRule] = policy.rules.as_deref().unwrap_or(&[]);
    let classes: Vec<Option<EffectClass>> = if effects.is_empty() {
        vec![None]
    } else {
        effects.iter().copied().map(Some).collect()
    };
    // For each effect class: the first matching rule, or the default.
    let mut outcomes: Vec<(PolicyDecisionKind, Option<usize>)> = Vec::new();
    for class in classes {
        let found = rules
            .iter()
            .position(|rule| matches(rule, tool, class, paths));
        outcomes.push(match found {
            Some(index) => (rules[index].decision, Some(index)),
            None => (policy.default, None),
        });
    }
    let strictest = outcomes
        .iter()
        .map(|(decision, _)| *decision)
        .max_by_key(|decision| restrictiveness(*decision));
    let decision = strictest.unwrap_or(policy.default);
    let rule = outcomes
        .iter()
        .find(|(kind, _)| *kind == decision)
        .and_then(|(_, rule)| *rule);
    let deadline_ms = if decision == PolicyDecisionKind::Defer {
        outcomes
            .iter()
            .filter(|(kind, _)| *kind == PolicyDecisionKind::Defer)
            .filter_map(|(_, rule)| rule.and_then(|index| rules[index].deadline_ms))
            .min()
    } else {
        None
    };
    let reason = match rule {
        Some(index) => format!("rule {index} decides {decision} for {tool}"),
        None => format!("no rule matches {tool}; the default is {decision}"),
    };
    StaticVerdict {
        decision: PolicyDecision {
            decision,
            reason: Some(reason),
            deadline_ms,
        },
        rule: rule.map(|index| index as u64),
    }
}

fn matches(
    rule: &PolicyRule,
    tool: &str,
    class: Option<EffectClass>,
    paths: Option<&[String]>,
) -> bool {
    if let Some(pattern) = &rule.tool {
        if !glob(pattern, tool, false) {
            return false;
        }
    }
    if let Some(effect) = rule.effect {
        if class != Some(effect) {
            return false;
        }
    }
    if let Some(globs) = &rule.paths {
        let Some(paths) = paths.filter(|paths| !paths.is_empty()) else {
            return false;
        };
        if !paths
            .iter()
            .all(|path| globs.iter().any(|pattern| glob(pattern, path, true)))
        {
            return false;
        }
    }
    true
}

/// Match `text` against `pattern`, case-sensitively and over the whole text.
///
/// With `paths` true: `*` matches any run of characters except `/`, `**` any run including `/`,
/// and `?` one character except `/`. With `paths` false (tool names): `*` matches any run of
/// characters and nothing else is special.
pub fn glob(pattern: &str, text: &str, paths: bool) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    // Dynamic programming over (pattern position, text position).
    let mut reachable = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    reachable[0][0] = true;
    let mut p = 0;
    while p < pattern.len() {
        let (token_len, kind) = match pattern[p] {
            '*' if paths && pattern.get(p + 1) == Some(&'*') => (2, '#'),
            '*' => (1, '*'),
            '?' if paths => (1, '?'),
            other => (1, other),
        };
        for t in 0..=text.len() {
            if !reachable[p][t] {
                continue;
            }
            match kind {
                '#' => {
                    reachable[p + token_len][t..].fill(true);
                }
                '*' => {
                    let mut end = t;
                    reachable[p + 1][end] = true;
                    while end < text.len() && (!paths || text[end] != '/') {
                        end += 1;
                        reachable[p + 1][end] = true;
                    }
                }
                '?' => {
                    if t < text.len() && text[t] != '/' {
                        reachable[p + 1][t + 1] = true;
                    }
                }
                literal => {
                    if t < text.len() && text[t] == literal {
                        reachable[p + 1][t + 1] = true;
                    }
                }
            }
        }
        // `**` occupies two pattern positions; the second is skipped.
        if token_len == 2 {
            p += 2;
        } else {
            p += 1;
        }
    }
    reachable[pattern.len()][text.len()]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn policy(value: serde_json::Value) -> StaticPolicy {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn globs_follow_the_specification() {
        assert!(glob("src/**", "src/a/b.rs", true));
        assert!(glob("src/*.rs", "src/main.rs", true));
        assert!(!glob("src/*.rs", "src/a/main.rs", true));
        assert!(glob("**/*.rs", "a/b/c.rs", true));
        assert!(glob("?.py", "a.py", true));
        assert!(!glob("?.py", "/.py", true));
        assert!(!glob("SRC/**", "src/a", true));
        assert!(glob("workspace.*", "workspace.apply_patch", false));
        assert!(glob("*", "a/b", false));
        assert!(glob("shout.py", "shout.py", true));
        assert!(!glob("shout.py", "shout.pyc", true));
    }

    #[test]
    fn the_coding_loop_example() {
        let policy = policy(json!({"default": "deny", "rules": [
            {"effect": "fs.read", "decision": "allow"},
            {"tool": "workspace.apply_patch", "paths": ["src/**", "tests/**"], "decision": "defer", "deadline_ms": 900000},
            {"tool": "exec.check", "decision": "allow"},
            {"effect": "net", "decision": "deny"}
        ]}));
        let read = evaluate(&policy, "workspace.read", &[EffectClass::FsRead], None);
        assert_eq!(
            (read.decision.decision, read.rule),
            (PolicyDecisionKind::Allow, Some(0))
        );
        let paths = vec!["src/lib.rs".to_owned(), "tests/a.rs".to_owned()];
        let patch = evaluate(
            &policy,
            "workspace.apply_patch",
            &[EffectClass::FsRead, EffectClass::FsWrite],
            Some(&paths),
        );
        assert_eq!(
            (
                patch.decision.decision,
                patch.rule,
                patch.decision.deadline_ms
            ),
            (PolicyDecisionKind::Defer, Some(1), Some(900000))
        );
        let outside = vec!["README.md".to_owned()];
        let elsewhere = evaluate(
            &policy,
            "workspace.apply_patch",
            &[EffectClass::FsWrite],
            Some(&outside),
        );
        assert_eq!(
            (elsewhere.decision.decision, elsewhere.rule),
            (PolicyDecisionKind::Deny, None)
        );
        let unknown_paths = evaluate(
            &policy,
            "workspace.apply_patch",
            &[EffectClass::FsWrite],
            None,
        );
        assert_eq!(unknown_paths.decision.decision, PolicyDecisionKind::Deny);
        let check = evaluate(
            &policy,
            "exec.check",
            &[EffectClass::Exec, EffectClass::Net],
            None,
        );
        assert_eq!(
            (check.decision.decision, check.rule),
            (PolicyDecisionKind::Allow, Some(2)),
            "the first matching rule decides per class"
        );
        let pure = evaluate(&policy, "exec.check", &[], None);
        assert_eq!(pure.decision.decision, PolicyDecisionKind::Allow);
        let pure_other = evaluate(&policy, "format", &[], None);
        assert_eq!(
            pure_other.decision.decision,
            PolicyDecisionKind::Deny,
            "effect rules do not match a pure tool"
        );
    }

    #[test]
    fn the_example_policy_of_the_prototype() {
        let policy = policy(
            json!({"default": "deny", "rules": [{"tool": "check_patch", "paths": ["shout.py"], "decision": "defer"}]}),
        );
        let paths = vec!["shout.py".to_owned()];
        let verdict = evaluate(
            &policy,
            "check_patch",
            &[EffectClass::FsRead, EffectClass::Exec],
            Some(&paths),
        );
        assert_eq!(
            (
                verdict.decision.decision,
                verdict.rule,
                verdict.decision.deadline_ms
            ),
            (PolicyDecisionKind::Defer, Some(0), None)
        );
        let other = vec!["other.py".to_owned()];
        assert_eq!(
            evaluate(&policy, "check_patch", &[EffectClass::FsRead], Some(&other))
                .decision
                .decision,
            PolicyDecisionKind::Deny
        );
    }

    #[test]
    fn the_strictest_decision_wins_and_the_smallest_deadline() {
        let policy = policy(json!({"default": "allow", "rules": [
            {"effect": "fs.write", "decision": "defer", "deadline_ms": 50},
            {"effect": "exec", "decision": "defer", "deadline_ms": 20},
            {"effect": "net", "decision": "deny"}
        ]}));
        let verdict = evaluate(
            &policy,
            "t",
            &[EffectClass::FsWrite, EffectClass::Exec],
            None,
        );
        assert_eq!(
            (verdict.decision.decision, verdict.decision.deadline_ms),
            (PolicyDecisionKind::Defer, Some(20))
        );
        let denied = evaluate(
            &policy,
            "t",
            &[EffectClass::FsWrite, EffectClass::Net],
            None,
        );
        assert_eq!(
            (denied.decision.decision, denied.rule),
            (PolicyDecisionKind::Deny, Some(2))
        );
    }
}
