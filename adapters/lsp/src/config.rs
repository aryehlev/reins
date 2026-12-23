//! Which servers there are (their configuration) and how they are run (the options). Everything
//! is checked when [`LanguageServers`](crate::LanguageServers) is made, except that the programs
//! are installed: a server that is missing is reported by the tools when they need it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::sync::Arc;

use reins_protocol::config::{EnvName, EnvValue};
use reins_tools::exec::looks_like_credential;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::preset::{Preset, Traits, GENERIC};

/// The most a time of [`Options`] may be: one hour, in milliseconds.
pub const MAX_MS: u64 = 3_600_000;
/// The most [`Options::max_running`] may be.
pub const MAX_RUNNING: usize = 64;

/// One language server: a [`preset`](Self::preset), or a [`command`](Self::command) and the
/// [`files`](Self::files) it handles. What is given replaces what the preset says, or is merged
/// into it where that is said below.
///
/// ```json
/// {"preset": "gopls", "env": {"GOFLAGS": "-tags=integration"}}
/// ```
///
/// ```json
/// {"command": ["zls"], "files": {"zig": "zig"}}
/// ```
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// A server this crate knows. A server without a preset is asked too, but never gives an
    /// answer that is called complete: nothing shows that it has read the whole project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<Preset>,
    /// Program and arguments, never run through a shell. Default: the preset's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The files the server handles: file name extension to language identifier of the protocol,
    /// `{"zig": "zig"}`. An extension belongs to one server. Default: the preset's.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    /// Variables added to those every command gets and to the preset's: literals, or
    /// `{"from": NAME}` for a variable of the caller's environment, which must be set. Names that
    /// look like credentials are refused: a server runs code of the project, which could read them.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<EnvName, EnvValue>,
    /// `initializationOptions` of the server, merged into the preset's, object by object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initialization_options: Option<Value>,
    /// What the server gets when it asks for its settings (`workspace/configuration`): the section
    /// `a.b` is the member `b` of the member `a`, and `null` when there is none. A server without
    /// a preset is also sent all of them once after its start
    /// (`workspace/didChangeConfiguration`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
}

/// The servers and how they are run. Times are in milliseconds, 1 to [`MAX_MS`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    /// The servers by name: 1 to 64 characters from `A-Z a-z 0-9 _ - .`.
    pub servers: BTreeMap<String, ServerConfig>,
    /// How long a server may take from its start until it has answered `initialize`.
    pub init_ms: u64,
    /// How long a call waits for a server that is still loading or checking, and never beyond the
    /// call's own deadline less two seconds.
    pub wait_ms: u64,
    /// How long a server has to answer `shutdown`, to exit after that, and to exit after SIGTERM.
    pub stop_ms: u64,
    /// A server nobody asked for that long is stopped.
    pub idle_ms: u64,
    /// How many servers run at the same time, 1 to [`MAX_RUNNING`]. One server of the
    /// configuration runs once for each workspace directory.
    pub max_running: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            init_ms: 30_000,
            wait_ms: 60_000,
            stop_ms: 2_000,
            idle_ms: 600_000,
            max_running: 4,
        }
    }
}

/// A configuration that cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    /// A JSON Pointer into the [`Options`]: `/servers/go/command/0`, `/wait_ms`, ...
    pub path: String,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// A configured server with everything filled in.
#[derive(Debug)]
pub(crate) struct Server {
    pub name: String,
    pub traits: &'static Traits,
    pub command: Vec<String>,
    pub files: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub options: Option<Value>,
    pub settings: Value,
}

impl Server {
    /// The language identifier of the file `path`, when the server handles it.
    pub fn language(&self, path: &str) -> Option<&str> {
        self.files.get(extension(path)?).map(String::as_str)
    }

    /// What a name in the file `path` may have beside letters, digits and `_`.
    pub fn marks(&self, path: &str) -> &'static str {
        match self.language(path) {
            Some("javascript" | "javascriptreact" | "typescript" | "typescriptreact") => "$",
            _ => "",
        }
    }

    /// `rust (.rs)`: the server and its files in messages.
    pub fn describe(&self) -> String {
        let files: Vec<String> = self.files.keys().map(|name| format!(".{name}")).collect();
        format!("{} ({})", self.name, files.join(", "))
    }
}

/// The extension of the file `path`.
pub(crate) fn extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    name.rsplit_once('.').map(|(_, extension)| extension)
}

impl Options {
    /// Check everything but the variables that `{"from": NAME}` copies.
    pub fn check(&self) -> Result<(), ConfigError> {
        self.resolve(&|_| Some(OsString::new())).map(drop)
    }

    /// The servers with their presets filled in; `environment` reads the caller's variables.
    pub(crate) fn resolve(
        &self,
        environment: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Vec<Arc<Server>>, ConfigError> {
        for (name, value) in [
            ("init_ms", self.init_ms),
            ("wait_ms", self.wait_ms),
            ("stop_ms", self.stop_ms),
            ("idle_ms", self.idle_ms),
        ] {
            if !(1..=MAX_MS).contains(&value) {
                return Err(refuse(
                    format!("/{name}"),
                    format!("{name} must be between 1 and {MAX_MS} (milliseconds), not {value}"),
                ));
            }
        }
        if !(1..=MAX_RUNNING).contains(&self.max_running) {
            return Err(refuse(
                "/max_running".to_owned(),
                format!(
                    "max_running must be between 1 and {MAX_RUNNING}, not {}",
                    self.max_running
                ),
            ));
        }
        let mut owners: BTreeMap<String, &str> = BTreeMap::new();
        let mut servers = Vec::new();
        for (name, config) in &self.servers {
            let at = format!("/servers/{}", name.replace('~', "~0").replace('/', "~1"));
            let server = config
                .resolve(name, environment)
                .map_err(|(member, message)| refuse(format!("{at}{member}"), message))?;
            for extension in server.files.keys() {
                if let Some(owner) = owners.insert(extension.clone(), name) {
                    return Err(refuse(
                        format!("{at}/files"),
                        format!(
                            ".{extension} files belong to the server {owner} and to {name}; one \
                             server handles them: set files for one of the two"
                        ),
                    ));
                }
            }
            servers.push(Arc::new(server));
        }
        Ok(servers)
    }
}

fn refuse(path: String, message: String) -> ConfigError {
    ConfigError { path, message }
}

impl ServerConfig {
    /// The error is the pointer of the member and what is wrong with it.
    fn resolve(
        &self,
        name: &str,
        environment: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Server, (String, String)> {
        let fail = |member: &str, message: String| Err((member.to_owned(), message));
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte);
        if name.is_empty() || name.len() > 64 || !name.bytes().all(plain) {
            let rule = "1 to 64 characters from A-Z a-z 0-9 _ - .";
            return fail("", format!("{name:?} is not a server name: {rule}"));
        }
        let traits = self.preset.map_or(&GENERIC, Preset::traits);
        let or_preset = |given: &[String], preset: &[&str]| -> Vec<String> {
            if given.is_empty() {
                preset.iter().map(|item| (*item).to_owned()).collect()
            } else {
                given.to_vec()
            }
        };
        let command = or_preset(&self.command, traits.command);
        let files = if self.files.is_empty() {
            let owned = |(extension, language): &(&str, &str)| {
                ((*extension).to_owned(), (*language).to_owned())
            };
            traits.files.iter().map(owned).collect()
        } else {
            self.files.clone()
        };
        if command.is_empty() || files.is_empty() {
            let member = if command.is_empty() {
                "/command"
            } else {
                "/files"
            };
            let rule = "needs a preset, or a command and files";
            return fail(member, format!("the server {name} {rule}"));
        }
        if command[0].is_empty() {
            return fail("/command/0", "the program is an empty string".to_owned());
        }
        if let Some(index) = command.iter().position(|item| item.contains('\0')) {
            return fail(
                &format!("/command/{index}"),
                "it holds a NUL character".to_owned(),
            );
        }
        for (extension, language) in &files {
            if extension.is_empty() || extension.contains(['.', '/', '\\']) || language.is_empty() {
                let rule = "files maps an extension without its dot to a language identifier";
                return fail("/files", format!("{rule}, as {{\"zig\": \"zig\"}} does"));
            }
        }
        let mut env: BTreeMap<String, String> = traits
            .env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        for (key, value) in &self.env {
            let member = format!("/env/{key}");
            let source = match value {
                EnvValue::Literal(_) => key,
                EnvValue::FromEnvironment(from) => from,
            };
            if let Some(name) = [key, source]
                .into_iter()
                .find(|name| looks_like_credential(name.as_str()))
            {
                let reason = "looks like a credential; a language server runs code of the \
                              project, which could read it";
                return fail(&member, format!("the variable {name} {reason}"));
            }
            let value = match value {
                EnvValue::Literal(value) if value.contains('\0') => {
                    return fail(&member, "the value holds a NUL character".to_owned())
                }
                EnvValue::Literal(value) => value.clone(),
                EnvValue::FromEnvironment(from) => {
                    let Some(value) = environment(from.as_str()) else {
                        let what = format!("the variable {from} that {key} is copied from");
                        return fail(&member, format!("{what} is not set"));
                    };
                    let Ok(value) = value.into_string() else {
                        return fail(&member, format!("the variable {from} is not UTF-8 text"));
                    };
                    value
                }
            };
            env.insert(key.as_str().to_owned(), value);
        }
        let given = [
            ("/initialization_options", &self.initialization_options),
            ("/settings", &self.settings),
        ];
        for (member, value) in given {
            if value.as_ref().is_some_and(|value| !value.is_object()) {
                return fail(member, "must be an object".to_owned());
            }
        }
        let mut options = traits
            .options
            .map(|text| serde_json::from_str(text).expect("the options of a preset are JSON"));
        if let Some(given) = &self.initialization_options {
            merge(options.get_or_insert(Value::Null), given);
        }
        Ok(Server {
            name: name.to_owned(),
            traits,
            command,
            files,
            env,
            options,
            settings: self.settings.clone().unwrap_or(Value::Null),
        })
    }
}

/// Put `over` into `base`: objects member by member, anything else replaces what is there.
pub(crate) fn merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (name, value) in over {
                merge(base.entry(name.clone()).or_insert(Value::Null), value);
            }
        }
        (base, over) => *base = over.clone(),
    }
}

/// The part of `settings` a server asks for with `section` (`a.b`), or all of it, which some ask
/// for with an empty name.
pub(crate) fn section(settings: &Value, section: Option<&str>) -> Value {
    let mut found = settings;
    let section = section.filter(|section| !section.is_empty());
    for name in section.into_iter().flat_map(|section| section.split('.')) {
        match found.get(name) {
            Some(value) => found = value,
            None => return Value::Null,
        }
    }
    found.clone()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn options(value: Value) -> Options {
        serde_json::from_value(value).unwrap()
    }

    /// The pointer and the message of the error of `servers`.
    fn refused(servers: Value) -> (String, String) {
        let error = options(json!({ "servers": servers }))
            .resolve(&|name| (name == "SET").then(|| "value".into()))
            .unwrap_err();
        (error.path, error.message)
    }

    #[test]
    fn a_preset_is_enough_and_what_is_given_replaces_or_extends_it() {
        let servers = options(json!({"servers": {
            "rust": {"preset": "rust-analyzer"},
            "go": {
                "preset": "gopls",
                "command": ["/opt/gopls", "serve"],
                "env": {"GOFLAGS": "-tags=x", "GOPRIVATE": {"from": "SET"}},
                "initialization_options": {"symbolScope": "all", "hints": {"a": true}},
                "settings": {"a": {"b": 1}}
            },
            "zig": {"command": ["zls"], "files": {"zig": "zig"}},
        }}))
        .resolve(&|_| Some("value".into()))
        .unwrap();
        let [go, rust, zig] = &servers[..] else {
            panic!("{servers:?}");
        };
        assert_eq!(rust.command, ["rust-analyzer"]);
        assert_eq!(rust.language("src/lib.rs"), Some("rust"));
        assert_eq!(rust.language("src/rs"), None);
        assert_eq!(go.command, ["/opt/gopls", "serve"]);
        assert_eq!(go.env["GOFLAGS"], "-tags=x");
        assert_eq!(go.env["GOPRIVATE"], "value");
        assert_eq!(go.env["GOPROXY"], "off");
        let options = go.options.as_ref().unwrap();
        assert_eq!(options["symbolScope"], "all");
        assert_eq!(options["pullDiagnostics"], true);
        assert_eq!(options["hints"], json!({"a": true}));
        assert_eq!(section(&go.settings, Some("a.b")), 1);
        assert_eq!(section(&go.settings, Some("a.c")), Value::Null);
        for all in [None, Some("")] {
            assert_eq!(section(&go.settings, all), json!({"a": {"b": 1}}));
        }
        assert_eq!(zig.describe(), "zig (.zig)");
        assert_eq!(zig.options, None);
    }

    #[test]
    fn a_mistake_is_found_at_construction_and_says_where() {
        let zig = json!({"command": ["zls"], "files": {"zig": "zig"}});
        for (servers, path, message) in [
            (json!({"a b": zig}), "/servers/a b", "is not a server name"),
            (json!({"x": {}}), "/servers/x/command", "needs a preset"),
            (
                json!({"x": {"command": ["zls"]}}),
                "/servers/x/files",
                "a command and files",
            ),
            (
                json!({"x": {"preset": "gopls", "command": [""]}}),
                "/servers/x/command/0",
                "empty",
            ),
            (
                json!({"x": {"command": ["zls"], "files": {".zig": "zig"}}}),
                "/servers/x/files",
                "without its dot",
            ),
            (
                json!({"a": zig, "b": zig}),
                "/servers/b/files",
                "belong to the server a and to b",
            ),
            (
                json!({"x": {"preset": "gopls", "env": {"A": {"from": "UNSET"}}}}),
                "/servers/x/env/A",
                "UNSET",
            ),
            (
                json!({"x": {"preset": "gopls", "env": {"API_TOKEN": "x"}}}),
                "/servers/x/env/API_TOKEN",
                "credential",
            ),
            (
                json!({"x": {"preset": "gopls", "env": {"A": {"from": "API_TOKEN"}}}}),
                "/servers/x/env/A",
                "API_TOKEN looks like a credential",
            ),
            (
                json!({"x": {"preset": "gopls", "initialization_options": []}}),
                "/servers/x/initialization_options",
                "must be an object",
            ),
            (
                json!({"x": {"preset": "gopls", "settings": "x"}}),
                "/servers/x/settings",
                "must be an object",
            ),
        ] {
            let (at, what) = refused(servers);
            assert_eq!(at, path);
            assert!(what.contains(message), "{at}: {what}");
        }
        for (member, value) in [("wait_ms", 0), ("idle_ms", MAX_MS + 1), ("max_running", 0)] {
            let error = options(json!({ member: value })).check().unwrap_err();
            assert_eq!(error.path, format!("/{member}"));
            assert!(error.message.contains("must be between 1 and"), "{error}");
        }
        assert!(serde_json::from_value::<Options>(json!({"server": {}})).is_err());
        let unset = json!({"x": {"preset": "gopls", "env": {"A": {"from": "UNSET"}}}});
        options(json!({ "servers": unset })).check().unwrap();
    }

    #[test]
    fn options_are_merged_object_by_object() {
        let mut base = json!({"a": {"b": 1, "c": [1]}, "d": 1});
        merge(
            &mut base,
            &json!({"a": {"c": [2], "e": null}, "d": {"f": 1}}),
        );
        assert_eq!(
            base,
            json!({"a": {"b": 1, "c": [2], "e": null}, "d": {"f": 1}})
        );
    }
}
