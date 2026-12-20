//! Principals and bearer tokens (protocol section 11.2).
//!
//! Tokens are read once, at startup, from the files and environment variables the settings
//! name; only their SHA-256 digests are kept. A presented token is hashed and compared with
//! every configured digest in constant time, whatever the outcome, so the time of a check does
//! not depend on the content of any token. No token, digest or `Authorization` header ever
//! reaches a message, a log line or an error.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::sync::Arc;

use reins_protocol::http::{is_valid_token, UnauthorizedReason};
use sha2::{Digest, Sha256};

use crate::ops::Caller;
use crate::settings::{HttpSettings, TokenSource};

/// A principal: who a token belongs to and what it may do.
#[derive(Debug)]
pub(crate) struct Principal {
    /// Its name: the identity of `resolve` and of log lines.
    pub name: String,
    /// The host role.
    pub host: bool,
    /// The remote worker names it serves.
    pub workers: BTreeSet<String>,
    /// Whether `resolve` may record another identity.
    pub act_for_others: bool,
    /// What its host operations may do with runs: which runs they may name, and which workers
    /// the runs it starts may name.
    pub caller: Arc<Caller>,
}

/// The principals of the endpoint and the digests of their tokens.
pub(crate) struct Principals {
    /// The digest of each token and the index of its principal.
    digests: Vec<([u8; 32], usize)>,
    principals: Vec<Arc<Principal>>,
}

impl std::fmt::Debug for Principals {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Principals")
            .field("principals", &self.principals)
            .field("tokens", &self.digests.len())
            .finish()
    }
}

fn digest(token: &[u8]) -> [u8; 32] {
    Sha256::digest(token).into()
}

/// 1 when `left` and `right` are equal, 0 otherwise, in time that depends on neither.
fn equal(left: &[u8; 32], right: &[u8; 32]) -> usize {
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    let difference = std::hint::black_box(difference);
    // 0 → 1, anything else → 0, without a branch.
    usize::from(((u16::from(difference)).wrapping_sub(1) >> 8) as u8 & 1)
}

impl Principals {
    /// Read the tokens of the settings. `environment` reads the runtime's environment.
    /// Refuses a token outside the bounds of section 11.2, an unreadable source, and a token
    /// configured twice.
    pub(crate) fn load(
        settings: &HttpSettings,
        environment: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let mut digests: Vec<([u8; 32], usize)> = Vec::new();
        let mut principals = Vec::new();
        for (index, (name, setting)) in settings.principals.iter().enumerate() {
            for source in &setting.tokens {
                let (token, place) = match source {
                    TokenSource::File(path) => {
                        let text = std::fs::read_to_string(path).map_err(|error| {
                            format!(
                                "http.principals.{name}: cannot read the token file {}: {}",
                                path.display(),
                                error.kind()
                            )
                        })?;
                        (
                            text.trim().to_owned(),
                            format!("the file {}", path.display()),
                        )
                    }
                    TokenSource::Env(variable) => {
                        let value = environment(variable).ok_or_else(|| {
                            format!("http.principals.{name}: the variable {variable} is not set")
                        })?;
                        let value = value.into_string().map_err(|_| {
                            format!("http.principals.{name}: the variable {variable} is not UTF-8")
                        })?;
                        (value.trim().to_owned(), format!("the variable {variable}"))
                    }
                };
                if !is_valid_token(&token) {
                    return Err(format!(
                        "http.principals.{name}: the token in {place} is not a bearer token of {} to {} characters of the b64token syntax (RFC 6750)",
                        reins_protocol::http::MIN_TOKEN_CHARS,
                        reins_protocol::http::MAX_TOKEN_CHARS
                    ));
                }
                let digest = digest(token.as_bytes());
                if let Some((_, other)) = digests.iter().find(|(known, _)| *known == digest) {
                    let other = settings
                        .principals
                        .keys()
                        .nth(*other)
                        .map_or("", String::as_str);
                    return Err(format!(
                        "http.principals.{name}: the token in {place} is configured more than once (also for {other}); every token belongs to one principal"
                    ));
                }
                digests.push((digest, index));
            }
            principals.push(Arc::new(Principal {
                name: name.clone(),
                host: setting.host,
                workers: setting.workers.iter().cloned().collect(),
                act_for_others: setting.act_for_others,
                caller: Arc::new(Caller {
                    name: name.clone(),
                    runs: setting.runs,
                    remote_workers: setting
                        .remote_workers
                        .as_ref()
                        .map(|names| names.iter().cloned().collect()),
                    process_workers: setting.process_workers,
                }),
            }));
        }
        Ok(Self {
            digests,
            principals,
        })
    }

    /// The principal of an `Authorization` header (its raw value), or why there is none.
    pub(crate) fn authenticate(
        &self,
        header: Option<&[u8]>,
    ) -> Result<Arc<Principal>, UnauthorizedReason> {
        let token = header
            .and_then(bearer_token)
            .ok_or(UnauthorizedReason::TokenMissing)?;
        let presented = digest(token);
        // Every configured digest is examined, whatever matched: the index of the match plus
        // one, or 0.
        let mut found = 0usize;
        for (known, index) in &self.digests {
            found |= equal(&presented, known) * (index + 1);
        }
        let found = std::hint::black_box(found);
        if found == 0 {
            return Err(UnauthorizedReason::TokenInvalid);
        }
        self.principals
            .get(found - 1)
            .cloned()
            .ok_or(UnauthorizedReason::TokenInvalid)
    }
}

/// The token of `Bearer <token>`: the scheme in any case, exactly one space, then a token of
/// the b64token syntax and of an allowed length. Anything else is no credential.
fn bearer_token(header: &[u8]) -> Option<&[u8]> {
    if header.len() < 7 || !header[..6].eq_ignore_ascii_case(b"Bearer") || header[6] != b' ' {
        return None;
    }
    let token = &header[7..];
    let text = std::str::from_utf8(token).ok()?;
    is_valid_token(text).then_some(token)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::settings::PrincipalSetting;

    fn token(seed: char) -> String {
        std::iter::repeat_n(seed, 40).collect()
    }

    fn settings(entries: &[(&str, &str, bool)]) -> HttpSettings {
        let mut principals = BTreeMap::new();
        for (name, variable, host) in entries {
            principals.insert(
                (*name).to_owned(),
                PrincipalSetting {
                    tokens: vec![TokenSource::Env((*variable).to_owned())],
                    host: *host,
                    workers: vec![],
                    act_for_others: false,
                    process_workers: false,
                    runs: crate::settings::RunScope::All,
                    remote_workers: None,
                },
            );
        }
        HttpSettings {
            principals,
            ..HttpSettings::default()
        }
    }

    #[test]
    fn tokens_map_to_their_principal() {
        let (a, b) = (token('a'), token('b'));
        let environment = |name: &str| match name {
            "A_TOKEN" => Some(OsString::from(format!("{a}\n"))),
            "B_TOKEN" => Some(OsString::from(b.clone())),
            _ => None,
        };
        let principals = Principals::load(
            &settings(&[("alice", "A_TOKEN", true), ("bob", "B_TOKEN", false)]),
            &environment,
        )
        .unwrap();
        let header = |token: &str| format!("Bearer {token}").into_bytes();
        assert_eq!(
            principals.authenticate(Some(&header(&a))).unwrap().name,
            "alice"
        );
        assert_eq!(
            principals.authenticate(Some(&header(&b))).unwrap().name,
            "bob"
        );
        let lower = format!("bearer {b}").into_bytes();
        assert_eq!(principals.authenticate(Some(&lower)).unwrap().name, "bob");
        assert_eq!(
            principals
                .authenticate(Some(&header(&token('c'))))
                .unwrap_err(),
            UnauthorizedReason::TokenInvalid
        );
        for malformed in [
            format!("Bearer  {a}"),
            format!("Basic {a}"),
            format!("Bearer {a} "),
            "Bearer".to_owned(),
            format!("Bearer {}", &a[..10]),
        ] {
            assert_eq!(
                principals
                    .authenticate(Some(malformed.as_bytes()))
                    .unwrap_err(),
                UnauthorizedReason::TokenMissing,
                "{malformed:?}"
            );
        }
        assert_eq!(
            principals.authenticate(None).unwrap_err(),
            UnauthorizedReason::TokenMissing
        );
        // Nothing of a token is kept but its digest, and the debug form shows none.
        assert!(!format!("{principals:?}").contains(&a));
    }

    #[test]
    fn bad_tokens_refuse_to_start_without_showing_them() {
        let short = "too-short".to_owned();
        let environment = |_: &str| Some(OsString::from(short.clone()));
        let error =
            Principals::load(&settings(&[("alice", "A_TOKEN", true)]), &environment).unwrap_err();
        assert!(
            error.contains("A_TOKEN") && !error.contains(&short),
            "{error}"
        );
        let same = token('s');
        let environment = |_: &str| Some(OsString::from(same.clone()));
        let error = Principals::load(
            &settings(&[("alice", "A_TOKEN", true), ("bob", "B_TOKEN", true)]),
            &environment,
        )
        .unwrap_err();
        assert!(
            error.contains("more than once") && !error.contains(&same),
            "{error}"
        );
        let error =
            Principals::load(&settings(&[("alice", "A_TOKEN", true)]), &|_| None).unwrap_err();
        assert!(error.contains("not set"), "{error}");
    }

    #[test]
    fn equality_is_exact() {
        let a = digest(b"one");
        let mut b = a;
        assert_eq!(equal(&a, &b), 1);
        b[31] ^= 1;
        assert_eq!(equal(&a, &b), 0);
        b = a;
        b[0] ^= 0x80;
        assert_eq!(equal(&a, &b), 0);
    }
}
