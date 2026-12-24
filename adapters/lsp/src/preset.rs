//! What is different from server to server. Every line was observed with the real one; none of it
//! can be configured, because a wrong value makes answers that are wrong without a sign of it.

use serde::{Deserialize, Serialize};

/// A language server this crate knows: how it is started, when it is ready, and how it is asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    /// `rust-analyzer`, for Rust.
    #[serde(rename = "rust-analyzer")]
    RustAnalyzer,
    /// `gopls`, for Go.
    #[serde(rename = "gopls")]
    Gopls,
    /// `pyright-langserver`, for Python.
    #[serde(rename = "pyright")]
    Pyright,
    /// `typescript-language-server`, for TypeScript and JavaScript.
    #[serde(rename = "typescript-language-server")]
    TypeScript,
}

/// When a server that has answered `initialize` can be asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ready {
    /// At once: it answers when it has loaded.
    Waits,
    /// When its last `experimental/serverStatus` said `quiescent`. Before that, answers are empty
    /// or partial without a sign.
    Status,
    /// When it has logged how many source files it found.
    Log,
    /// Like `Status` if it sends one, else when no work it reports is going on and nothing was
    /// reported for a moment. That is a guess.
    Quiet,
}

/// What a project of the server is. Code of a project it does not know is missing in answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Projects {
    /// The workspace directory.
    Root,
    /// The workspace directory, whose configuration says which files are its sources.
    Python,
    /// A cargo workspace or a package outside of one.
    Cargo,
    /// A Go workspace or a module outside of one.
    Go,
    /// A directory with a `tsconfig.json` or `jsconfig.json`.
    TypeScript,
}

/// Which documents are opened: the text of a file, sent to the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Open {
    /// None. An open file for another system gets an answer about that system, and one about the
    /// others leaves it out without a sign.
    Never,
    /// Those that have changed: to be told that they did is not enough.
    Changed,
    /// Also the file whose diagnostics are asked for.
    ForDiagnostics,
    /// Also the file a question is about.
    Always,
}

/// How diagnostics are asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostics {
    /// `textDocument/diagnostic`, file by file.
    Pull,
    /// The server's own errors by `textDocument/diagnostic`, the compiler's by a run of
    /// `cargo check`, which are pushed.
    Flycheck,
    /// The commands of the TypeScript server behind it.
    TsServer,
    /// `textDocument/diagnostic` if the server offers it, else what it pushes for an open file.
    Offered,
}

/// How a server is treated.
#[derive(Debug)]
pub(crate) struct Traits {
    pub command: &'static [&'static str],
    pub files: &'static [(&'static str, &'static str)],
    /// Files it does not read although they are sources with code in its language.
    pub unread: &'static [&'static str],
    /// Other files it does not read that may hold such code.
    pub mixed: &'static [&'static str],
    pub env: &'static [(&'static str, &'static str)],
    /// `initializationOptions`, JSON.
    pub options: Option<&'static str>,
    pub ready: Ready,
    pub projects: Projects,
    /// Project files: a change of one makes the server load again.
    pub project_files: &'static [&'static str],
    /// A change of a project file makes it necessary to start the server again: nothing tells when
    /// it has loaded again.
    pub restarts: bool,
    pub open: Open,
    pub diagnostics: Diagnostics,
    /// The requests it is not told to give up, because it takes harm from that.
    pub kept: &'static [&'static str],
    /// How many symbols a search returns at most, without saying that it left some out.
    pub symbol_limit: usize,
    /// Whether its search for a name leaves out what the outline of a file has: fields and what is
    /// within a function, or the code of a file that is no source of the project but is open or
    /// imported by one.
    pub outlines: bool,
}

impl Traits {
    /// Whether nothing is known of the server, because it has no preset.
    pub fn unknown(&self) -> bool {
        self.ready == Ready::Quiet
    }
}

/// A server without a preset.
pub(crate) static GENERIC: Traits = Traits {
    command: &[],
    files: &[],
    unread: &[],
    mixed: &[],
    env: &[],
    options: None,
    ready: Ready::Quiet,
    projects: Projects::Root,
    project_files: &[],
    restarts: false,
    open: Open::Always,
    diagnostics: Diagnostics::Offered,
    kept: &[],
    symbol_limit: usize::MAX,
    outlines: false,
};

/// Build scripts and procedural macros stay on: without them the code they make is missing in
/// answers. `--locked`, because a check must not write `Cargo.lock`, a file of the workspace; it
/// needs the project's own, not the one [the server is given](crate::session::Session).
static RUST_ANALYZER: Traits = Traits {
    command: &["rust-analyzer"],
    files: &[("rs", "rust")],
    unread: &[],
    mixed: &[],
    // A crate that is not here is reported at once instead of asked for in the network, and a
    // toolchain the project names is not installed. A compiler that crashes would write a file into
    // the project, for which the server loads everything again, and so on.
    env: &[
        ("CARGO_NET_OFFLINE", "true"),
        ("RUSTUP_AUTO_INSTALL", "0"),
        ("RUSTC_ICE", "0"),
    ],
    options: Some(
        r#"{
            "checkOnSave": false,
            "cargo": {"targetDir": true},
            "check": {
                "extraArgs": ["--locked"],
                "extraEnv": {"CARGO_RESOLVER_LOCKFILE_PATH": null}
            },
            "workspace": {"symbol": {"search": {"kind": "all_symbols", "limit": 1000}}}
        }"#,
    ),
    ready: Ready::Status,
    projects: Projects::Cargo,
    project_files: &[
        "Cargo.toml",
        "Cargo.lock",
        "rust-analyzer.toml",
        "config.toml",
    ],
    restarts: false,
    open: Open::Changed,
    diagnostics: Diagnostics::Flycheck,
    kept: &[],
    symbol_limit: 1000,
    outlines: true,
};

/// `standaloneTags` is empty because the uses in a file with such a tag would be missing in answers
/// without a sign; without it such a file is one that is [left out](crate::ask::Turn::covers).
static GOPLS: Traits = Traits {
    command: &["gopls"],
    files: &[("go", "go")],
    unread: &[],
    mixed: &[],
    env: &[("GOTOOLCHAIN", "local"), ("GOPROXY", "off")],
    options: Some(
        r#"{
            "pullDiagnostics": true,
            "diagnosticsDelay": "10ms",
            "symbolScope": "workspace",
            "standaloneTags": []
        }"#,
    ),
    ready: Ready::Waits,
    projects: Projects::Go,
    project_files: &["go.mod", "go.work"],
    restarts: false,
    open: Open::Never,
    diagnostics: Diagnostics::Pull,
    kept: &[],
    symbol_limit: 100,
    outlines: false,
};

static PYRIGHT: Traits = Traits {
    command: &["pyright-langserver", "--stdio"],
    files: &[("py", "python"), ("pyi", "python")],
    unread: &[],
    mixed: &["ipynb", "pyx"],
    env: &[],
    options: None,
    ready: Ready::Log,
    projects: Projects::Python,
    project_files: &["pyrightconfig.json", "pyproject.toml"],
    restarts: true,
    // Diagnostics of a file that is not open are empty without a sign.
    open: Open::ForDiagnostics,
    diagnostics: Diagnostics::Pull,
    // One that is cancelled while it begins makes it refuse all that come after it. A new one
    // ends the one before by itself.
    kept: &["textDocument/references"],
    symbol_limit: usize::MAX,
    outlines: true,
};

/// Without `useSyntaxServer` `never` it answers from the open files alone while it loads; with
/// `disableAutomaticTypingAcquisition` it does not run npm; `useClientFileWatcher` makes it take
/// changes from us, at once. `tsserver.path` is added when the server is started.
static TYPESCRIPT: Traits = Traits {
    command: &["typescript-language-server", "--stdio"],
    files: &[
        ("ts", "typescript"),
        ("mts", "typescript"),
        ("cts", "typescript"),
        ("tsx", "typescriptreact"),
        ("js", "javascript"),
        ("mjs", "javascript"),
        ("cjs", "javascript"),
        ("jsx", "javascriptreact"),
    ],
    unread: &["vue", "svelte", "astro"],
    mixed: &["html", "mdx"],
    env: &[],
    options: Some(
        r#"{
            "disableAutomaticTypingAcquisition": true,
            "tsserver": {"useSyntaxServer": "never", "useClientFileWatcher": true}
        }"#,
    ),
    ready: Ready::Waits,
    projects: Projects::TypeScript,
    project_files: &["tsconfig.json", "jsconfig.json"],
    restarts: false,
    open: Open::Always,
    diagnostics: Diagnostics::TsServer,
    kept: &[],
    symbol_limit: 1000,
    outlines: false,
};

impl Preset {
    pub(crate) fn traits(self) -> &'static Traits {
        match self {
            Preset::RustAnalyzer => &RUST_ANALYZER,
            Preset::Gopls => &GOPLS,
            Preset::Pyright => &PYRIGHT,
            Preset::TypeScript => &TYPESCRIPT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reference page is not in a published package.
    #[test]
    fn the_reference_says_what_the_presets_set() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/reference/lsp.md");
        let Ok(page) = std::fs::read_to_string(path) else {
            return;
        };
        let presets = [
            Preset::RustAnalyzer,
            Preset::Gopls,
            Preset::Pyright,
            Preset::TypeScript,
        ];
        for preset in presets {
            let name = serde_json::to_value(preset).unwrap();
            let start = format!("| `{}` |", name.as_str().unwrap());
            let rows: Vec<&str> = page.lines().filter(|row| row.starts_with(&start)).collect();
            let traits = preset.traits();
            let command = traits.command.join(" ");
            let files = traits.files.iter().map(|(name, _)| (*name).to_owned());
            let env = traits
                .env
                .iter()
                .map(|(name, value)| format!("{name}={value}"));
            for word in files.chain(env).chain([command]) {
                let word = format!("`{word}`");
                assert!(
                    rows.iter().any(|row| row[start.len()..].contains(&word)),
                    "{word}"
                );
            }
        }
    }
}
