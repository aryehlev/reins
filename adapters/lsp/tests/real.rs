//! The tools with the four language servers of the presets, as they are installed: what each row of
//! `src/preset.rs` claims. They are looked up on the `PATH` and nothing is downloaded. Run them
//! with `cargo test -p reins-lsp --test real -- --ignored`, or those of one server with a filter
//! such as `real_gopls`.
//!
//! Every project has a function that is used in several files. What a server says about it is
//! compared with the words in the files, at once after each change: an answer that comes too early
//! is one that is wrong. The rounds differ in which question comes first.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use reins_core::call::{CancelToken, ProgressSink};
use reins_core::tool::ToolCall;
use reins_core::workspace::{OpenWorkspace, Workspace, WorkspaceProvider};
use reins_lsp::{LanguageServers, Options};
use reins_protocol::common::{EffectClass, WorkspaceKind};
use reins_protocol::ident::{RunId, WorkspaceId};
use reins_protocol::CompiledSchema;
use reins_tools::{DirWorkspaces, Executor};
use serde_json::{json, Value};
use tempfile::TempDir;

#[allow(dead_code)]
#[path = "../examples/find_uses.rs"]
mod find_uses;

/// Each of the four questions comes first once.
const ROUNDS: usize = 4;
/// The variable that every process of the servers of one test has, with a value of its own.
const MARK: &str = "REINS_LSP_TEST";

type Text = (&'static str, &'static str);

enum Edit {
    Write(&'static str, &'static str),
    Rename(&'static str, &'static str),
    Remove(&'static str),
}
use Edit::{Remove, Rename, Write};

/// A server, and a project in its language.
struct Language {
    preset: &'static str,
    /// The function, which is named in no comment.
    word: &'static str,
    files: &'static [Text],
    /// The file that declares it.
    declared: &'static str,
    /// A file of another package or directory that uses it.
    user: &'static str,
    /// Changes, one after the other, that end with [`files`](Self::files).
    steps: &'static [(&'static str, &'static [Edit])],
    /// The function gets another name in every file but [`user`](Self::user).
    broken: &'static [Edit],
    /// Whether the errors are all there are, or the first ones hide others.
    sees_past_errors: bool,
}

const LOCK: &str = "version = 3

[[package]]
name = \"a\"
version = \"0.1.0\"

[[package]]
name = \"b\"
version = \"0.1.0\"
dependencies = [
 \"a\",
]
";
const LOCK_WITH_C: &str = "version = 3

[[package]]
name = \"a\"
version = \"0.1.0\"

[[package]]
name = \"b\"
version = \"0.1.0\"
dependencies = [
 \"a\",
]

[[package]]
name = \"c\"
version = \"0.1.0\"
dependencies = [
 \"a\",
]
";
const RUST_CORE: &str = "\
pub mod inner;
pub fn shout(text: &str) -> String {
    text.to_uppercase()
}
";

static RUST: Language = Language {
    preset: "rust-analyzer",
    word: "shout",
    files: &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        ),
        ("Cargo.lock", LOCK),
        (
            "a/Cargo.toml",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("a/src/lib.rs", RUST_CORE),
        (
            "a/src/inner.rs",
            "pub fn twice() -> String {\n    crate::shout(\"a\") + &crate::shout(\"b\")\n}\n",
        ),
        (
            "b/Cargo.toml",
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\na = { path = \"../a\" }\n",
        ),
        (
            "b/src/lib.rs",
            "use a::shout;\n\npub fn blow() -> String {\n    shout(\"c\")\n}\n",
        ),
    ],
    declared: "a/src/lib.rs",
    user: "b/src/lib.rs",
    steps: &[
        (
            "a changed file",
            &[Write(
                "a/src/inner.rs",
                "\npub fn once() -> String {\n    crate::shout(\"a\")\n}\n",
            )],
        ),
        (
            "a new package",
            &[
                Write(
                    "c/Cargo.toml",
                    "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                     [dependencies]\na = { path = \"../a\" }\n",
                ),
                Write(
                    "c/src/lib.rs",
                    "pub fn call() -> String {\n    a::shout(\"d\")\n}\n",
                ),
                Write(
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n",
                ),
                Write("Cargo.lock", LOCK_WITH_C),
            ],
        ),
        (
            "a new file",
            &[
                Write(
                    "a/src/fresh.rs",
                    "pub fn fresh() -> String {\n    super::shout(\"e\")\n}\n",
                ),
                Write(
                    "a/src/lib.rs",
                    "pub mod fresh;\npub mod inner;\npub fn shout(text: &str) -> String {\n    \
                     text.to_uppercase()\n}\n",
                ),
            ],
        ),
        (
            "a new name",
            &[
                Rename("a/src/fresh.rs", "a/src/moved.rs"),
                Write(
                    "a/src/lib.rs",
                    "pub mod inner;\npub mod moved;\npub fn shout(text: &str) -> String {\n    \
                     text.to_uppercase()\n}\n",
                ),
            ],
        ),
        (
            "a removed file",
            &[Remove("a/src/moved.rs"), Write("a/src/lib.rs", RUST_CORE)],
        ),
        (
            "a removed package",
            &[
                Remove("c/src/lib.rs"),
                Remove("c/Cargo.toml"),
                Write(
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
                ),
                Write("Cargo.lock", LOCK),
            ],
        ),
    ],
    broken: &[
        Write(
            "a/src/lib.rs",
            "pub mod inner;\npub fn cry(text: &str) -> String {\n    text.to_uppercase()\n}\n",
        ),
        Write(
            "a/src/inner.rs",
            "pub fn twice() -> String {\n    crate::cry(\"a\")\n}\n",
        ),
    ],
    sees_past_errors: false,
};

static GO: Language = Language {
    preset: "gopls",
    word: "Shout",
    files: &[
        ("go.mod", "module example.com/m\n\ngo 1.21\n"),
        (
            "a/a.go",
            "package a\n\nimport \"strings\"\n\nfunc Shout(text string) string {\n\t\
             return strings.ToUpper(text)\n}\n",
        ),
        (
            "a/inner.go",
            "package a\n\nfunc Twice() string { return Shout(\"a\") + Shout(\"b\") }\n",
        ),
        (
            "b/b.go",
            "package b\n\nimport \"example.com/m/a\"\n\nfunc Blow() string { return a.Shout(\"c\") }\n",
        ),
    ],
    declared: "a/a.go",
    user: "b/b.go",
    steps: &[
        (
            "a changed file",
            &[Write(
                "a/inner.go",
                "package a\n\n\nfunc Once() string { return Shout(\"a\") }\n",
            )],
        ),
        (
            "a new package",
            &[Write(
                "c/deep/c.go",
                "package deep\n\nimport \"example.com/m/a\"\n\nvar C = a.Shout(\"d\")\n",
            )],
        ),
        (
            "a new file",
            &[Write(
                "a/fresh.go",
                "package a\n\nfunc Fresh() string { return Shout(\"e\") }\n",
            )],
        ),
        ("a new name", &[Rename("a/fresh.go", "a/moved.go")]),
        ("a removed file", &[Remove("a/moved.go")]),
        ("a removed package", &[Remove("c/deep/c.go")]),
    ],
    broken: &[
        Write(
            "a/a.go",
            "package a\n\nfunc Cry(text string) string {\n\treturn text\n}\n",
        ),
        Write(
            "a/inner.go",
            "package a\n\nfunc Twice() string { return Cry(\"a\") }\n",
        ),
    ],
    sees_past_errors: true,
};

static PYTHON: Language = Language {
    preset: "pyright",
    word: "shout",
    files: &[
        ("pkg/__init__.py", ""),
        (
            "pkg/core.py",
            "def shout(text: str) -> str:\n    return text.upper()\n",
        ),
        (
            "pkg/inner.py",
            "from .core import shout\n\n\ndef twice() -> str:\n    return shout('a') + shout('b')\n",
        ),
        (
            "app.py",
            "from pkg.core import shout\n\nprint(shout('c'))\n",
        ),
    ],
    declared: "pkg/core.py",
    user: "app.py",
    steps: &[
        (
            "a changed file",
            &[Write(
                "pkg/inner.py",
                "\nfrom .core import shout\n\nonce = shout('a')\n",
            )],
        ),
        (
            "a new package",
            &[
                Write("extra/__init__.py", ""),
                Write(
                    "extra/use.py",
                    "from pkg import core\n\ncore.shout('d')\n",
                ),
            ],
        ),
        (
            "a new file",
            &[Write(
                "pkg/fresh.py",
                "from pkg.core import shout\n\nshout('e')\n",
            )],
        ),
        ("a new name", &[Rename("pkg/fresh.py", "pkg/moved.py")]),
        ("a removed file", &[Remove("pkg/moved.py")]),
        (
            "a removed package",
            &[Remove("extra/use.py"), Remove("extra/__init__.py")],
        ),
    ],
    broken: &[
        Write(
            "pkg/core.py",
            "def cry(text: str) -> str:\n    return text\n",
        ),
        Write("pkg/inner.py", "from .core import cry\n\ntwice = cry('a')\n"),
    ],
    sees_past_errors: true,
};

static TYPESCRIPT: Language = Language {
    preset: "typescript-language-server",
    word: "shout",
    files: &[
        (
            "tsconfig.json",
            "{\"compilerOptions\": {\"strict\": true, \"noEmit\": true}, \"include\": [\"src\"]}\n",
        ),
        (
            "src/core.ts",
            "export function shout(text: string): string {\n  return text.toUpperCase();\n}\n",
        ),
        (
            "src/inner.ts",
            "import { shout } from \"./core\";\n\nexport const twice = shout(\"a\") + shout(\"b\");\n",
        ),
        (
            "src/deep/app.ts",
            "import { shout } from \"../core\";\n\nconsole.log(shout(\"c\"));\n",
        ),
    ],
    declared: "src/core.ts",
    user: "src/deep/app.ts",
    steps: &[
        (
            "a changed file",
            &[Write(
                "src/inner.ts",
                "\nimport { shout } from \"./core\";\n\nexport const once = shout(\"a\");\n",
            )],
        ),
        (
            "a new directory",
            &[Write(
                "src/extra/use.ts",
                "import * as core from \"../core\";\n\ncore.shout(\"d\");\n",
            )],
        ),
        (
            "a new file",
            &[Write(
                "src/fresh.ts",
                "import { shout } from \"./core\";\n\nshout(\"e\");\n",
            )],
        ),
        ("a new name", &[Rename("src/fresh.ts", "src/moved.ts")]),
        ("a removed file", &[Remove("src/moved.ts")]),
        ("a removed directory", &[Remove("src/extra/use.ts")]),
    ],
    broken: &[
        Write(
            "src/core.ts",
            "export function cry(text: string): string {\n  return text;\n}\n",
        ),
        Write(
            "src/inner.ts",
            "import { cry } from \"./core\";\n\nexport const twice = cry(\"a\");\n",
        ),
    ],
    sees_past_errors: true,
};

/// A workspace and the servers for it.
#[derive(Clone)]
struct Bench {
    language: &'static Language,
    root: PathBuf,
    provider: Arc<DirWorkspaces>,
    workspace: Arc<dyn Workspace>,
    servers: Arc<LanguageServers>,
    dir: Arc<TempDir>,
}

const GRANTS: [EffectClass; 3] = [EffectClass::FsRead, EffectClass::FsWrite, EffectClass::Exec];

impl Bench {
    /// The project of `language` in each of the directories `dirs` of a workspace.
    async fn new(language: &'static Language, dirs: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work space");
        for project in dirs {
            for (path, text) in language.files {
                write(&root.join(project).join(path), text);
            }
        }
        let provider = Arc::new(DirWorkspaces::new(dir.path().join("state")).unwrap());
        let spec = DirWorkspaces::spec(WorkspaceKind::Local, &root, GRANTS.into());
        let (run, id) = (RunId::new("run_1"), WorkspaceId::new("ws_1"));
        let open = OpenWorkspace::new(run.unwrap(), id.unwrap(), spec);
        let workspace = provider.open(open).await.unwrap();
        let mark = dir.path().to_str().unwrap();
        let options: Options = serde_json::from_value(json!({
            "servers": {"real": {"preset": language.preset, "env": {(MARK): mark}}},
        }))
        .unwrap();
        let servers = LanguageServers::with_log(options, Arc::new(Executor::new()), |line| {
            eprintln!("{line}");
        });
        Self {
            language,
            root,
            provider,
            workspace,
            servers: servers.unwrap(),
            dir: Arc::new(dir),
        }
    }

    fn edit(&self, edits: &[Edit]) {
        for edit in edits {
            match edit {
                Write(path, text) => write(&self.root.join(path), text),
                Rename(from, to) => {
                    std::fs::rename(self.root.join(from), self.root.join(to)).unwrap();
                }
                Remove(path) => std::fs::remove_file(self.root.join(path)).unwrap(),
            }
        }
    }

    /// Write the files as they were at the start.
    fn restore(&self) {
        for (path, text) in self.language.files {
            write(&self.root.join(path), text);
        }
    }

    /// The answer is about the files as they are, and the server has changed none of them.
    async fn ask(&self, tool: &str, args: Value) -> Value {
        let before = self.workspace.revision().await.unwrap();
        let mut tools = self.servers.tools().into_iter();
        let tool = tools.find(|here| here.spec().name.as_str() == format!("code.{tool}"));
        let tool = tool.unwrap();
        let spec = tool.spec();
        let mut call = ToolCall::for_test(spec.name, serde_json::from_value(args).unwrap());
        call.workspace = Some(self.workspace.clone());
        call.deadline_ms = 120_000;
        let answer = tool.invoke(call, ProgressSink::discard(), CancelToken::new());
        let answer = answer.await.unwrap().value;
        let schema = serde_json::to_value(spec.output_schema.unwrap()).unwrap();
        let schema = CompiledSchema::compile(&schema).unwrap();
        assert!(schema.validate(&answer).is_ok(), "{answer:#}");
        assert_eq!(answer["revision"], before.as_str());
        assert_eq!(self.workspace.revision().await.unwrap(), before);
        answer
    }

    /// The lines of the files below `dir` that name `word`, as `path:line`.
    fn truth(&self, dir: &str, word: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut dirs = vec![self.root.join(dir)];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // The output of cargo.
                    dirs.extend((!path.ends_with("target")).then_some(path));
                } else {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let path = path.strip_prefix(&self.root).unwrap();
                    let path = path.to_str().unwrap().replace('\\', "/");
                    let named = lines_with(&text, word);
                    found.extend(named.map(|line| format!("{path}:{line}")));
                }
            }
        }
        found
    }

    /// The first line of the file `path` that names the function.
    fn line(&self, path: &str) -> usize {
        let text = std::fs::read_to_string(self.root.join(path)).unwrap();
        let mut lines = lines_with(&text, self.language.word);
        lines.next().unwrap()
    }

    /// Every answer about the project in the directory `dir` is right and complete; the question
    /// number `first` is asked first.
    async fn agree(&self, dir: &str, first: usize, step: &str) {
        let Language { word, preset, .. } = self.language;
        let declared = format!("{dir}{}", self.language.declared);
        let place = format!("{declared}:{}", self.line(&declared));
        for number in 0..4 {
            let question = (first + number) % 4;
            let (tool, args, expected) = match question {
                0 => (
                    "references",
                    json!({"path": declared, "line": self.line(&declared), "symbol": word}),
                    self.truth(dir, word),
                ),
                1 => {
                    let user = format!("{dir}{}", self.language.user);
                    // The last line that names it calls it; the first may be the import.
                    let text = std::fs::read_to_string(self.root.join(&user)).unwrap();
                    let line = lines_with(&text, word).last().unwrap();
                    let args = json!({"path": user, "line": line, "symbol": word});
                    ("definition", args, [place.clone()].into())
                }
                2 => {
                    let args = json!({"path": declared});
                    ("symbols", args, [place.clone()].into())
                }
                _ => ("diagnostics", json!({}), BTreeSet::new()),
            };
            let answer = self.ask(tool, args).await;
            let what = format!("{preset}, {step}, question {number}: {tool} {answer:#}");
            let mut found = items(&answer).to_vec();
            if question == 2 {
                found.retain(|symbol| symbol["name"] == *word);
            }
            assert_eq!(places(&found), expected, "{what}");
            assert_eq!(answer["complete"], true, "{what}");
        }
    }

    /// The declarations of the function that a search by name finds.
    async fn search(&self, query: &str) -> BTreeSet<String> {
        let answer = self.ask("symbols", json!({"query": query})).await;
        assert_eq!(answer["complete"], true, "{answer:#}");
        let word = self.language.word;
        let mut found = items(&answer).to_vec();
        found.retain(|symbol| {
            // A server that says it of a method or an import says it with another kind.
            symbol["name"].as_str().unwrap().starts_with(word) && symbol["kind"] == "function"
        });
        places(&found)
    }

    /// Stop the servers: no process of theirs is left.
    async fn end(&self) {
        // Only here are the processes of others seen.
        if cfg!(target_os = "linux") {
            assert!(!self.processes().is_empty(), "the mark is not found");
        }
        self.servers.stop().await;
        assert_eq!(self.processes(), [""; 0]);
    }

    /// The command lines of the processes that have the mark.
    fn processes(&self) -> Vec<String> {
        let mark = format!("{MARK}={}", self.dir.path().display());
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let read = |name: &str| std::fs::read(entry.path().join(name)).unwrap_or_default();
            let environment = read("environ");
            let mut variables = environment.split(|byte| *byte == 0);
            if variables.any(|variable| variable == mark.as_bytes()) {
                found.push(String::from_utf8_lossy(&read("cmdline")).replace('\0', " "));
            }
        }
        found
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// The numbers of the lines that name `word`.
fn lines_with<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let names = move |line: &str| {
        let mut words = line.split(|c: char| !c.is_alphanumeric() && c != '_');
        words.any(|here| here == word)
    };
    let lines = text.lines().enumerate();
    lines.filter_map(move |(number, line)| names(line).then_some(number + 1))
}

/// The list of an answer.
fn items(answer: &Value) -> &[Value] {
    let lists = ["locations", "symbols", "diagnostics"].map(|name| answer[name].as_array());
    lists.into_iter().flatten().next().unwrap()
}

/// `path:line` of each item.
fn places(items: &[Value]) -> BTreeSet<String> {
    let place = |item: &Value| format!("{}:{}", item["path"].as_str().unwrap(), item["line"]);
    items.iter().map(place).collect()
}

// ----------------------------------------------------------------------------------------
// What is asked of every server

/// The first question comes before the server has loaded, and its answer is complete.
async fn the_first_answer_is_complete(language: &'static Language) {
    for first in 0..ROUNDS {
        let bench = Bench::new(language, &[""]).await;
        bench.agree("", first, "at the start").await;
        let declared = [format!(
            "{}:{}",
            language.declared,
            bench.line(language.declared)
        )];
        assert_eq!(bench.search(&language.word[..3]).await, declared.into());
        bench.end().await;
    }
}

async fn every_change_is_in_the_next_answer(language: &'static Language) {
    let bench = Bench::new(language, &[""]).await;
    for first in 0..ROUNDS {
        for (step, edits) in language.steps {
            bench.edit(edits);
            bench.agree("", first, step).await;
        }
        bench.restore();
        bench.agree("", first, "as it was").await;
    }
    bench.end().await;
}

/// A change breaks a file that nobody touches.
async fn a_broken_caller_is_found(language: &'static Language) {
    let bench = Bench::new(language, &[""]).await;
    let user = json!({"path": language.user});
    let questions = [user, json!({})];
    for round in 0..ROUNDS {
        bench.edit(language.broken);
        for number in 0..2 {
            let args = questions[(round + number) % 2].clone();
            let answer = bench.ask("diagnostics", args).await;
            let errors: Vec<Value> = items(&answer)
                .iter()
                .filter(|item| item["severity"] == "error")
                .cloned()
                .collect();
            let found = places(&errors);
            assert!(!found.is_empty(), "{answer:#}");
            let expected = bench.truth("", language.word);
            assert!(found.is_subset(&expected), "{answer:#}");
            assert_eq!(answer["complete"], language.sees_past_errors, "{answer:#}");
        }
        bench.restore();
        for number in 0..2 {
            let args = questions[(round + number) % 2].clone();
            let answer = bench.ask("diagnostics", args).await;
            assert_eq!(items(&answer), [Value::Null; 0], "{answer:#}");
            assert_eq!(answer["complete"], true, "{answer:#}");
        }
    }
    bench.end().await;
}

async fn projects_below_the_workspace_are_found(language: &'static Language) {
    let bench = Bench::new(language, &["one", "in/two"]).await;
    for (first, dir) in ["one/", "in/two/", "one/"].into_iter().enumerate() {
        bench.agree(dir, first, dir).await;
    }
    let declared = ["one", "in/two"].map(|dir| {
        let path = format!("{dir}/{}", language.declared);
        format!("{path}:{}", bench.line(&path))
    });
    assert_eq!(bench.search(language.word).await, declared.into());
    bench.end().await;
}

/// A copy has a server of its own, which ends before the copy is removed.
async fn a_copy_has_its_own_server(language: &'static Language) {
    let bench = Bench::new(language, &[""]).await;
    let guard = bench.servers.guard(bench.provider.clone());
    let spec = DirWorkspaces::spec(WorkspaceKind::Disposable, &bench.root, GRANTS.into());
    let run = RunId::new("run_2").unwrap();
    let id = WorkspaceId::new("ws_1").unwrap();
    let open = OpenWorkspace::new(run.clone(), id.clone(), spec);
    let copy = guard.open(open).await.unwrap();
    bench.agree("", 0, "the original").await;

    let copied = Bench {
        root: PathBuf::from(copy.root().unwrap()),
        workspace: copy,
        ..bench.clone()
    };
    copied.agree("", 0, "a copy").await;
    let (step, edits) = &language.steps[0];
    copied.edit(edits);
    assert_ne!(
        copied.truth("", language.word),
        bench.truth("", language.word)
    );
    copied.agree("", 0, step).await;
    bench
        .agree("", 0, "the original, after a change of the copy")
        .await;

    let both = bench.processes().len();
    guard.discard(&run, &id).await.unwrap();
    assert!(!copied.root.exists());
    if cfg!(target_os = "linux") {
        assert!(
            bench.processes().len() < both,
            "the server of the copy is left"
        );
    }
    bench.agree("", 0, "the original, after the copy").await;
    bench.end().await;
}

macro_rules! server {
    ($server:ident, $needs:literal, $language:ident, $($test:ident)*) => {
        mod $server {
            $(
                #[tokio::test]
                #[ignore = $needs]
                async fn $test() {
                    super::$test(&super::$language).await;
                }
            )*
        }
    };
    ($server:ident, $needs:literal, $language:ident) => {
        server! { $server, $needs, $language,
            the_first_answer_is_complete
            every_change_is_in_the_next_answer
            a_broken_caller_is_found
            projects_below_the_workspace_are_found
            a_copy_has_its_own_server
        }
    };
}
server!(real_rust_analyzer, "needs rust-analyzer", RUST);
server!(real_gopls, "needs gopls", GO);
server!(real_pyright, "needs pyright-langserver", PYTHON);
server!(
    real_typescript,
    "needs typescript-language-server",
    TYPESCRIPT
);

/// The files `apart` come with the changes `added`, are no part of what is built, and use the
/// function wrongly. The changes `built` make them right and a part of it.
async fn what_is_not_built_is_said(
    language: &'static Language,
    apart: &[&str],
    added: &[Edit],
    built: &[Edit],
) {
    let bench = Bench::new(language, &[""]).await;
    let Language { word, declared, .. } = *language;
    for first in 0..ROUNDS {
        bench.agree("", first, "before").await;
        bench.edit(added);
        let place = json!({"path": declared, "line": bench.line(declared), "symbol": word});
        let mut known = bench.truth("", word);
        known.retain(|place| !apart.iter().any(|path| place.starts_with(path)));
        let questions = [
            ("references", place),
            ("symbols", json!({"query": word[..3]})),
            ("diagnostics", json!({})),
        ];
        for number in 0..questions.len() {
            let (tool, args) = &questions[(first + number) % questions.len()];
            let answer = bench.ask(tool, args.clone()).await;
            let note = answer["note"].as_str().unwrap_or_default();
            let left_out = format!("left out {} files, such as ", apart.len());
            assert!(note.contains(&left_out), "{tool}: {answer:#}");
            if *tool == "references" {
                assert_eq!(places(items(&answer)), known, "{answer:#}");
            }
        }
        let answer = bench.ask("diagnostics", json!({"path": declared})).await;
        assert_eq!(answer["complete"], true, "{answer:#}");
        // A server knows some such files by themselves. Of the others nothing is said that looks
        // like an answer.
        for path in apart {
            let place = json!({"path": path, "line": bench.line(path), "symbol": word});
            for (tool, args) in [
                ("definition", place),
                ("diagnostics", json!({"path": path})),
            ] {
                let answer = bench.ask(tool, args).await;
                let nothing = items(&answer).is_empty();
                assert_eq!(answer["complete"], !nothing, "{path} {tool}: {answer:#}");
            }
        }
        bench.edit(built);
        bench.agree("", first, "built").await;
        for path in apart {
            let _ = std::fs::remove_file(bench.root.join(path));
        }
        bench.restore();
    }
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_says_what_is_not_built() {
    let wrong = "pub fn wrong() -> String {\n    crate::shout(1)\n}\n";
    let right = "pub fn right() -> String {\n    crate::shout(\"x\")\n}\n";
    let apart = ["a/src/elsewhere.rs", "a/src/forgotten.rs"];
    let declares = "pub mod inner;\n#[cfg(target_os = \"none\")]\nmod elsewhere;\n\
                    pub fn shout(text: &str) -> String {\n    text.to_uppercase()\n}\n";
    let includes = "pub mod inner;\npub mod elsewhere;\npub mod forgotten;\n\
                    pub fn shout(text: &str) -> String {\n    text.to_uppercase()\n}\n";
    let added = [
        Write(RUST.declared, declares),
        Write(apart[0], wrong),
        Write(apart[1], wrong),
    ];
    let built = [
        Write(RUST.declared, includes),
        Write(apart[0], right),
        Write(apart[1], right),
    ];
    what_is_not_built_is_said(&RUST, &apart, &added, &built).await;
}

#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_says_what_is_not_built() {
    // Two beside a package, one of them for another system, and two alone.
    let apart = ["a/gen.go", "a/x_plan9.go", "gen/main.go", "tool/tool.go"];
    let script = "//go:build ignore\n\npackage main\n\nimport \"example.com/m/a\"\n\n\
                  func main() { a.Shout(1) }\n";
    let added = [
        Write(apart[0], script),
        Write(apart[1], "package a\n\nvar X = Shout(1)\n"),
        Write(apart[2], script),
        Write(
            apart[3],
            "//go:build tools\n\npackage tool\n\nimport \"example.com/m/a\"\n\n\
             var T = a.Shout(1)\n",
        ),
    ];
    let built = [
        Write(apart[0], "package a\n\nvar Y = Shout(\"y\")\n"),
        Remove(apart[1]),
        Write(
            apart[2],
            "package main\n\nimport \"example.com/m/a\"\n\nfunc main() { a.Shout(\"m\") }\n",
        ),
        Write(
            apart[3],
            "package tool\n\nimport \"example.com/m/a\"\n\nvar T = a.Shout(\"t\")\n",
        ),
    ];
    what_is_not_built_is_said(&GO, &apart, &added, &built).await;
}

/// Cargo would have to write `Cargo.lock`, which is a file of the workspace.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_says_that_cargo_could_not_check() {
    let bench = Bench::new(&RUST, &[""]).await;
    bench.edit(&[Remove("Cargo.lock")]);
    for args in [json!({}), json!({"path": RUST.user})] {
        let answer = bench.ask("diagnostics", args).await;
        assert_eq!(answer["complete"], false, "{answer:#}");
        let note = answer["note"].as_str().unwrap();
        assert!(note.contains("cargo check could not run"), "{note}");
        assert!(note.contains("Cargo.lock"), "{note}");
    }
    bench.end().await;
}

/// The example does what the README shows.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_finds_the_uses_of_the_readme() {
    let dir = tempfile::tempdir().unwrap();
    let here = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/shapes");
    let shapes = dir.path().join("shapes");
    for path in ["Cargo.toml", "Cargo.lock", "src/lib.rs", "src/main.rs"] {
        write(
            &shapes.join(path),
            &std::fs::read_to_string(here.join(path)).unwrap(),
        );
    }
    let state = dir.path().join("state");
    let result = find_uses::find_uses(&shapes, &state).await.unwrap();
    let mut answer = result
        .output
        .unwrap_or_else(|| panic!("{:?}", result.error));
    let (_, shown) = include_str!("../README.md")
        .split_once("```json\n{\n  \"locations\"")
        .unwrap();
    let (shown, _) = shown.split_once("```").unwrap();
    let mut shown: Value = serde_json::from_str(&format!("{{\"locations\"{shown}")).unwrap();
    // It is about these files, and the README shows a part of it.
    let revision = answer["revision"].take();
    let part = shown["revision"].take();
    let part = part.as_str().unwrap().trim_end_matches('.');
    assert!(revision.as_str().unwrap().starts_with(part), "{revision}");
    assert_eq!(answer, shown);
}
