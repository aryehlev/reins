//! Identifiers, names and other strings with a fixed syntax.
//!
//! Each type here wraps a `String` that is known to satisfy the pattern its schema definition
//! states. A value can only be built through [`new`](Id::new), `FromStr`, `TryFrom` or
//! deserialization, all of which check the syntax, so a message built from these types cannot
//! carry a malformed identifier.
//!
//! The checks are written by hand and match the whole string. In particular a trailing line feed
//! is not tolerated, which some regular expression engines allow for `$`.

/// A string does not have the syntax its type requires.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} {value:?}: expected {expected}")]
pub struct SyntaxError {
    kind: &'static str,
    expected: &'static str,
    value: String,
}

impl SyntaxError {
    pub(crate) fn new(kind: &'static str, expected: &'static str, value: &str) -> Self {
        // Keep the message bounded: the offending value may be megabytes of untrusted input.
        let mut shown: String = value.chars().take(80).collect();
        if shown.len() < value.len() {
            shown.push('…');
        }
        Self {
            kind,
            expected,
            value: shown,
        }
    }

    /// What kind of string was expected, for example `"identifier"`.
    pub fn kind(&self) -> &'static str {
        self.kind
    }
}

/// Maximum length of an [`Id`], in characters (all of them ASCII).
pub const MAX_ID_LENGTH: usize = 200;

/// Maximum length of a [`Name`], in characters (all of them ASCII).
pub const MAX_NAME_LENGTH: usize = 128;

fn is_id(value: &str) -> bool {
    (1..=MAX_ID_LENGTH).contains(&value.len())
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn is_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= MAX_NAME_LENGTH
        && (first.is_ascii_alphanumeric() || *first == b'_')
        && rest
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

fn is_lower_word(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

fn is_capability_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= 64 && first.is_ascii_lowercase() && is_lower_word(rest)
}

/// `^x_[a-z0-9_]{1,62}$`: the syntax of application-defined error codes and of
/// implementation-defined workspace kinds.
pub(crate) fn is_extension_word(value: &str) -> bool {
    match value.as_bytes().strip_prefix(b"x_") {
        Some(rest) => (1..=62).contains(&rest.len()) && is_lower_word(rest),
        None => false,
    }
}

fn is_digest(value: &str) -> bool {
    match value.as_bytes().strip_prefix(b"sha256:") {
        Some(hex) => {
            hex.len() == 64
                && hex
                    .iter()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        }
        None => false,
    }
}

/// `^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]{1,9})?(Z|[+-][0-9]{2}:[0-9]{2})$`
fn is_timestamp(value: &str) -> bool {
    fn digits(bytes: &[u8], count: usize) -> Option<&[u8]> {
        if bytes.len() >= count && bytes[..count].iter().all(u8::is_ascii_digit) {
            Some(&bytes[count..])
        } else {
            None
        }
    }
    fn literal(bytes: &[u8], expected: u8) -> Option<&[u8]> {
        match bytes.split_first() {
            Some((first, rest)) if *first == expected => Some(rest),
            _ => None,
        }
    }
    fn parse(bytes: &[u8]) -> Option<()> {
        let rest = digits(bytes, 4)?;
        let rest = digits(literal(rest, b'-')?, 2)?;
        let rest = digits(literal(rest, b'-')?, 2)?;
        let rest = digits(literal(rest, b'T')?, 2)?;
        let rest = digits(literal(rest, b':')?, 2)?;
        let mut rest = digits(literal(rest, b':')?, 2)?;
        if let Some(fraction) = literal(rest, b'.') {
            let count = fraction
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if !(1..=9).contains(&count) {
                return None;
            }
            rest = &fraction[count..];
        }
        match rest.split_first()? {
            (b'Z', []) => Some(()),
            (b'+' | b'-', offset) => {
                let offset = digits(offset, 2)?;
                let offset = digits(literal(offset, b':')?, 2)?;
                offset.is_empty().then_some(())
            }
            _ => None,
        }
    }
    parse(value.as_bytes()).is_some()
}

macro_rules! checked_string {
    (
        $(#[$meta:meta])*
        $name:ident, kind = $kind:literal, expected = $expected:literal, check = $check:path
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Check the syntax of `value` and wrap it.
            pub fn new(value: impl Into<String>) -> Result<Self, $crate::ident::SyntaxError> {
                let value = value.into();
                if $check(&value) {
                    Ok(Self(value))
                } else {
                    Err($crate::ident::SyntaxError::new($kind, $expected, &value))
                }
            }

            /// Whether `value` has the syntax of this type.
            pub fn is_valid(value: &str) -> bool {
                $check(value)
            }

            /// The string.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Unwrap the string.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl ::std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                &self.0
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = $crate::ident::SyntaxError;

            fn from_str(value: &str) -> Result<Self, $crate::ident::SyntaxError> {
                Self::new(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = $crate::ident::SyntaxError;

            fn try_from(value: String) -> Result<Self, $crate::ident::SyntaxError> {
                Self::new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = $crate::ident::SyntaxError;

            fn try_from(value: &str) -> Result<Self, $crate::ident::SyntaxError> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> String {
                value.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0 == *other
            }
        }

        impl ::serde::Serialize for $name {
            fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = <String as ::serde::Deserialize>::deserialize(deserializer)?;
                Self::new(value).map_err(::serde::de::Error::custom)
            }
        }
    };
}

pub(crate) use checked_string;

checked_string! {
    /// An opaque identifier: 1 to 200 printable ASCII characters (U+0021 to U+007E, no space).
    ///
    /// Receivers must not parse identifiers or derive meaning from their content. The aliases
    /// below ([`RunId`], [`CallId`], ...) name the kinds of identifier the protocol uses; they are
    /// one type because the protocol itself equates them in places: the `id` of a `decide`
    /// request is the effect ID of the action its reply proposes, and the `id` of an `invoke`
    /// request is the call ID.
    Id, kind = "identifier", expected = "1 to 200 printable ASCII characters without spaces", check = is_id
}

/// Identifier that correlates a request with its reply and stream items.
pub type MessageId = Id;
/// Identifier of a run.
pub type RunId = Id;
/// Identifier of a pending approval or input request, unique within its run.
pub type RequestId = Id;
/// Identifier of one adapter invocation attempt, unique within its run: the `id` of the `invoke`
/// request, except on the host connection (section 8.12).
pub type CallId = Id;
/// Stable identifier of the effect of one accepted decision: the `id` of the `decide` request
/// whose reply proposed the action.
pub type EffectId = Id;
/// Identifier of an accepted signal, unique within its run.
pub type SignalId = Id;
/// Identifier of an event subscription on one host connection.
pub type SubscriptionId = Id;
/// Reference to an artifact stored by the runtime, scoped to the run that produced it.
pub type ArtifactId = Id;
/// Identifier of a workspace handle, scoped to a run.
pub type WorkspaceId = Id;
/// Identifier of one content state of a workspace.
pub type RevisionId = Id;
/// Identifier of a lease that gives one remote worker the right to answer one request
/// (specification section 11.6). Chosen by the runtime, unique across restarts, not guessable.
pub type LeaseId = Id;

checked_string! {
    /// Name of a controller, tool, model role, model provider, policy, worker, evidence item or
    /// custom event: 1 to 128 characters from `A-Z a-z 0-9 _ . -`, not starting with `.` or `-`.
    Name, kind = "name", expected = "1 to 128 characters from A-Z a-z 0-9 _ . - that do not start with . or -", check = is_name
}

checked_string! {
    /// Name of a protocol capability as it appears in `hello`: `^[a-z][a-z0-9_]{0,63}$`.
    ///
    /// This is any syntactically valid name, including names this crate does not know. The
    /// capabilities version 1 defines are [`Capability`](crate::capability::Capability).
    CapabilityName, kind = "capability name", expected = "a lowercase letter followed by up to 63 of a-z 0-9 _", check = is_capability_name
}

checked_string! {
    /// SHA-256 digest written as `sha256:` followed by 64 lowercase hexadecimal digits.
    Digest, kind = "digest", expected = "sha256: followed by 64 lowercase hexadecimal digits", check = is_digest
}

checked_string! {
    /// An RFC 3339 date-time such as `2026-12-14T09:30:00.250Z`.
    ///
    /// Only the syntax is checked, exactly as the schema does; the type does not interpret the
    /// instant.
    Timestamp, kind = "timestamp", expected = "an RFC 3339 date-time", check = is_timestamp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        for good in ["a", "one-pass/0", "run_42", "!~", &"x".repeat(200)] {
            assert!(Id::is_valid(good), "{good}");
        }
        for bad in [
            "",
            " ",
            "a b",
            "run\n",
            "\trun",
            "é",
            "run\u{7f}",
            &"x".repeat(201),
        ] {
            assert!(!Id::is_valid(bad), "{bad:?}");
            assert!(Id::new(bad).is_err());
        }
    }

    #[test]
    fn names() {
        for good in [
            "a",
            "_x",
            "0",
            "workspace.apply_patch",
            "one-pass",
            &"n".repeat(128),
        ] {
            assert!(Name::is_valid(good), "{good}");
        }
        for bad in [
            "",
            ".x",
            "-x",
            "a b",
            "a/b",
            "naïve",
            "tool\n",
            &"n".repeat(129),
        ] {
            assert!(!Name::is_valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn capability_names() {
        for good in [
            "model",
            "x_acme_tracing",
            "a",
            "tool_streams",
            &"a".repeat(64),
        ] {
            assert!(CapabilityName::is_valid(good), "{good}");
        }
        for bad in ["", "Model", "1a", "_a", "a-b", "a.b", &"a".repeat(65)] {
            assert!(!CapabilityName::is_valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn extension_words() {
        for good in [
            "x_a",
            "x_corpus_missing",
            "x_9",
            &format!("x_{}", "a".repeat(62)),
        ] {
            assert!(is_extension_word(good), "{good}");
        }
        for bad in [
            "x_",
            "x",
            "y_a",
            "x_A",
            "x_a-b",
            "X_a",
            &format!("x_{}", "a".repeat(63)),
        ] {
            assert!(!is_extension_word(bad), "{bad:?}");
        }
    }

    #[test]
    fn digests() {
        let hex = "090772cf4068973daad3f715eb788d39fe2c02be42efd86de81f0e59198d6237";
        assert!(Digest::is_valid(&format!("sha256:{hex}")));
        assert!(!Digest::is_valid(hex));
        assert!(!Digest::is_valid(&format!("sha256:{}", hex.to_uppercase())));
        assert!(!Digest::is_valid(&format!("sha256:{}", &hex[1..])));
        assert!(!Digest::is_valid(&format!("sha256:{hex}0")));
        assert!(!Digest::is_valid(&format!("sha512:{hex}")));
    }

    #[test]
    fn timestamps() {
        for good in [
            "2026-12-14T09:30:00Z",
            "2026-12-14T09:30:00.250Z",
            "2026-12-14T09:30:00.123456789Z",
            "2026-12-14T09:30:00+02:00",
            "2026-12-14T09:30:00.5-11:30",
        ] {
            assert!(Timestamp::is_valid(good), "{good}");
        }
        for bad in [
            "",
            "2026-12-14",
            "2026-12-14 09:30:00Z",
            "2026-12-14T09:30:00",
            "2026-12-14T09:30:00.Z",
            "2026-12-14T09:30:00.1234567890Z",
            "2026-12-14T09:30:00z",
            "2026-12-14T09:30:00+0200",
            "2026-12-14T09:30:00Z ",
            "2026-12-14T09:30:00+02:00:00",
            "26-12-14T09:30:00Z",
        ] {
            assert!(!Timestamp::is_valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn serde_checks_the_syntax() {
        let id: Id = serde_json::from_str("\"run_42\"").unwrap();
        assert_eq!(id, "run_42");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"run_42\"");
        assert!(serde_json::from_str::<Id>("\"run 42\"").is_err());
        assert!(serde_json::from_str::<Id>("42").is_err());
        assert!(serde_json::from_str::<Name>("\".hidden\"").is_err());
    }

    #[test]
    fn conversions() {
        let name: Name = "parity".parse().unwrap();
        assert_eq!(name.as_str(), "parity");
        assert_eq!(name.to_string(), "parity");
        assert_eq!(String::from(name.clone()), "parity");
        assert_eq!(Name::try_from("parity").unwrap(), name);
        assert_eq!(Name::try_from(String::from("parity")).unwrap(), name);
        let error = Name::new("not a name").unwrap_err();
        assert_eq!(error.kind(), "name");
        assert!(error.to_string().contains("not a name"));
        let long = Id::new("y ".repeat(500)).unwrap_err();
        assert!(long.to_string().len() < 400);
    }
}
