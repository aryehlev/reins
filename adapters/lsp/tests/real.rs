//! The tools with the four language servers of the presets, as they are installed: what each row of
//! `src/preset.rs` claims. They are looked up on the `PATH` and nothing is downloaded. Run them
//! with `cargo test -p reins-lsp --test real -- --ignored`, or those of one server with a filter
//! such as `real_gopls`.
//!
//! Every project has a function that is used in several files. What a server says about it is
//! compared with the words in the files, at once after each change: an answer that comes too early
//! is one that is wrong. The rounds differ in which question comes first.

use std::collections::{BTreeMap, BTreeSet};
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
    /// Its preset, or its program when it has none.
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
        Self::with_env(language, dirs, |_| json!({})).await
    }

    /// Like [`new`](Self::new), with variables for the server that may name the directory above
    /// the workspace.
    async fn with_env(
        language: &'static Language,
        dirs: &[&str],
        env: impl Fn(&Path) -> Value,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work space");
        std::fs::create_dir_all(&root).unwrap();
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
        let mut server = json!({"preset": language.preset});
        if language.preset == "clangd" {
            server = json!({"command": ["clangd"], "files": {"cpp": "cpp", "h": "cpp"}});
        }
        server["env"] = env(dir.path());
        server["env"][MARK] = dir.path().to_str().unwrap().into();
        let options: Options = serde_json::from_value(json!({
            "servers": {"real": server},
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
        let answer = self.call(tool, args).await;
        assert_eq!(answer["revision"], before.as_str());
        assert_eq!(self.workspace.revision().await.unwrap(), before);
        answer
    }

    async fn call(&self, tool: &str, args: Value) -> Value {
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
                    // The output of cargo, and the index of clangd.
                    let own = path.ends_with("target") || path.ends_with(".cache");
                    dirs.extend((!own).then_some(path));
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
        // `gopls` starts a process that ends by itself, a moment after it.
        for _ in 0..100 {
            if self.processes().is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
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

/// Each project gets the crates its own lock file names, and one without is given none.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_leaves_the_lock_files_alone() {
    let bench = Bench::new(&RUST, &["old", "none", "bare"]).await;
    let crates = bench.dir.path().join("crates");
    for version in ["1.0.0", "1.0.1"] {
        let dir = crates.join(format!("dep-{version}"));
        let manifest = format!("[package]\nname = \"dep\"\nversion = \"{version}\"\n");
        write(&dir.join("Cargo.toml"), &manifest);
        write(&dir.join("src/lib.rs"), "pub fn help() {}\n");
        write(&dir.join(".cargo-checksum.json"), "{\"files\":{}}");
    }
    let source = "[source.crates-io]\nreplace-with = \"here\"\n[source.here]\ndirectory = ";
    let source = format!("{source}{:?}\n", crates.to_str().unwrap());
    write(&bench.root.join(".cargo/config.toml"), &source);
    let manifest = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                    [dependencies]\ndep = \"1\"\n";
    let of_crates = "source = \"registry+https://github.com/rust-lang/crates.io-index\"";
    let lock = LOCK.replace(
        "version = \"0.1.0\"\n\n",
        "version = \"0.1.0\"\ndependencies = [\n \"dep\",\n]\n\n",
    );
    let dep = format!("\n[[package]]\nname = \"dep\"\nversion = \"1.0.0\"\n{of_crates}\n");
    for dir in ["old", "none"] {
        let at = |path: &str| bench.root.join(dir).join(path);
        write(&at("a/Cargo.toml"), manifest);
        write(
            &at("a/src/inner.rs"),
            "pub fn call() {\n    dep::help()\n}\n",
        );
        write(&at("Cargo.lock"), &format!("{lock}{dep}"));
    }
    std::fs::remove_file(bench.root.join("none/Cargo.lock")).unwrap();
    std::fs::remove_file(bench.root.join("bare/Cargo.lock")).unwrap();
    for (dir, version) in [("none", "1.0.1"), ("old", "1.0.0")] {
        let path = format!("{dir}/a/src/inner.rs");
        let args = json!({"path": path, "line": 2, "symbol": "help"});
        let answer = bench.ask("definition", args).await;
        let found = items(&answer)[0]["external"].as_str().unwrap();
        assert!(found.contains(version), "{dir}: {answer:#}");
    }
    let answer = bench.ask("diagnostics", json!({})).await;
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("cargo check could not run"), "{note}");
    for dir in ["none", "bare"] {
        assert!(!bench.root.join(dir).join("Cargo.lock").exists());
    }
    bench.end().await;
}

/// To cargo a member outside of the directory of its workspace is one project with it.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_checks_a_workspace_with_a_member_beside_it() {
    let bench = Bench::new(&RUST, &["main"]).await;
    let manifest = std::fs::read_to_string(bench.root.join("main/b/Cargo.toml")).unwrap();
    let manifest = manifest.replace("../a", "../main/a");
    std::fs::remove_dir_all(bench.root.join("main/b")).unwrap();
    let beside = manifest.replace("edition", "workspace = \"../main\"\nedition");
    write(&bench.root.join("tools/Cargo.toml"), &beside);
    write(
        &bench.root.join("tools/src/lib.rs"),
        "pub fn f() -> String {\n    a::shout(1)\n}\n",
    );
    let workspace = "[workspace]\nmembers = [\"a\", \"../tools\"]\nresolver = \"2\"\n";
    write(&bench.root.join("main/Cargo.toml"), workspace);
    let answer = bench.ask("diagnostics", json!({})).await;
    assert_eq!(
        places(items(&answer)),
        ["tools/src/lib.rs:2".to_owned()].into(),
        "{answer:#}"
    );
    bench.end().await;
}

/// The check of a state that is over is ended, however long it would take.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_ends_a_check_when_the_files_change() {
    let bench = Bench::new(&RUST, &[""]).await;
    let (slow, runs) = (bench.dir.path().join("slow"), bench.dir.path().join("runs"));
    let script = format!(
        "fn main() {{\n    if std::path::Path::new({slow:?}).exists() {{\n        \
         std::fs::write({runs:?}, \"\").unwrap();\n        \
         std::thread::sleep(std::time::Duration::from_secs(100));\n    }}\n}}\n"
    );
    write(&bench.root.join("b/build.rs"), &script);
    bench.agree("", 3, "with a build script").await;
    write(&slow, "");
    write(
        &bench.root.join(RUST.user),
        "pub fn blow() -> String {\n    a::shout(1)\n}\n",
    );
    let first = tokio::spawn({
        let bench = bench.clone();
        async move { bench.call("diagnostics", json!({})).await }
    });
    while !runs.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    std::fs::remove_file(&slow).unwrap();
    bench.restore();
    let started = std::time::Instant::now();
    bench.agree("", 3, "during a check").await;
    assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    assert_eq!(items(&first.await.unwrap()), [Value::Null; 0]);
    bench.end().await;
}

/// That a crate is missing is said after cargo has failed for the same reason, too.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_says_that_a_crate_is_missing() {
    let bench = Bench::new(&RUST, &[""]).await;
    let manifest = std::fs::read_to_string(bench.root.join("b/Cargo.toml")).unwrap();
    let missing = "gone = { git = \"https://example.com/gone\" }\n";
    write(
        &bench.root.join("b/Cargo.toml"),
        &format!("{manifest}{missing}"),
    );
    let place = json!({"path": RUST.declared, "line": 2, "symbol": RUST.word});
    for (tool, args) in [
        ("references", place.clone()),
        ("diagnostics", json!({})),
        ("references", place),
    ] {
        let answer = bench.ask(tool, args).await;
        let note = answer["note"].as_str().unwrap_or_default();
        assert!(
            note.contains("reports a problem") || tool == "diagnostics",
            "{answer:#}"
        );
        assert_eq!(answer["complete"], false, "{answer:#}");
    }
    bench.end().await;
}

/// Without a workspace the packages below one are projects of their own, except those it uses.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_finds_a_package_below_a_package() {
    let bench = Bench::new(&RUST, &[]).await;
    let package = |name: &str, uses: &str| {
        let start = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
        format!("{start}edition = \"2021\"\n\n[dependencies]\n{uses}\n")
    };
    let locked = |packages: &[(&str, &str)]| {
        let mut lock = "version = 3\n".to_owned();
        for (name, uses) in packages {
            lock += &format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
            if !uses.is_empty() {
                lock += &format!("dependencies = [\n \"{uses}\",\n]\n");
            }
        }
        lock
    };
    let write = |path: &str, text: &str| write(&bench.root.join(path), text);
    write("Cargo.toml", &package("a", "low = { path = \"low\" }"));
    write("Cargo.lock", &locked(&[("a", "low"), ("low", "")]));
    write(
        "src/lib.rs",
        "pub fn shout(_: &str) {\n    low::whisper()\n}\n",
    );
    write("low/Cargo.toml", &package("low", ""));
    write("low/src/lib.rs", "pub fn whisper() {}\n");
    let whisper = json!({"path": "low/src/lib.rs", "line": 1, "symbol": "whisper"});
    let answer = bench.ask("references", whisper).await;
    assert_eq!(answer["complete"], true, "{answer:#}");
    assert_eq!(places(items(&answer)), bench.truth("", "whisper"));
    let answer = bench.ask("diagnostics", json!({})).await;
    assert_eq!(answer["complete"], true, "{answer:#}");

    write("tool/Cargo.toml", &package("tool", "a = { path = \"..\" }"));
    write(
        "tool/Cargo.lock",
        &locked(&[("a", "low"), ("low", ""), ("tool", "a")]),
    );
    write("tool/src/main.rs", "fn main() {\n    a::shout(1)\n}\n");
    let shout = json!({"path": "src/lib.rs", "line": 1, "symbol": "shout"});
    let answer = bench.ask("references", shout).await;
    assert_eq!(
        places(items(&answer)),
        bench.truth("", "shout"),
        "{answer:#}"
    );
    let wrong = "tool/src/main.rs:2".to_owned();
    let answer = bench.ask("diagnostics", json!({})).await;
    assert_eq!(places(items(&answer)), [wrong.clone()].into(), "{answer:#}");
    let there = json!({"path": "tool/src/main.rs", "line": 2, "symbol": "shout"});
    let answer = bench.ask("definition", there).await;
    assert_eq!(places(items(&answer)), ["src/lib.rs:1".to_owned()].into());
    bench.end().await;
}

// ----------------------------------------------------------------------------------------
// What is installed while nothing in the workspace changes

/// The file `file` of a project with the files `files` has an error that is gone once `install`
/// has run, which gets the directory above the workspace. That is so for whatever is asked first
/// after it, and although something else was asked before it.
async fn what_is_installed_is_seen(
    language: &'static Language,
    env: fn(&Path) -> Value,
    files: &[(&str, &str)],
    file: &str,
    install: fn(&Path),
) {
    for first in ["the file", "everything", "uses"] {
        let bench = Bench::with_env(language, &[""], env).await;
        for (path, text) in files {
            write(&bench.root.join(path), text);
        }
        let mut questions = [json!({}), json!({"path": file})];
        if first == "the file" {
            questions.reverse();
        }
        let answer = bench.ask("diagnostics", questions[0].clone()).await;
        let note = answer["note"].as_str().unwrap_or_default();
        let found = !items(&answer).is_empty() || note.contains("reports a problem");
        assert!(found, "{answer:#}");
        bench.ask("symbols", json!({"query": "late"})).await;
        let before = bench.workspace.revision().await.unwrap();
        install(bench.dir.path());
        assert_eq!(bench.workspace.revision().await.unwrap(), before);
        if first == "uses" {
            let Language { declared, word, .. } = *language;
            let answer = bench.ask("references", at(declared, bench.line(declared), word));
            let answer = answer.await;
            assert_eq!(places(items(&answer)), bench.truth("", word), "{answer:#}");
            assert_eq!(answer["complete"], true, "{answer:#}");
        }
        for args in questions {
            let answer = bench.ask("diagnostics", args).await;
            assert_eq!(answer["diagnostics"], json!([]), "{answer:#}");
            assert_eq!(answer["complete"], true, "{answer:#}");
        }
        bench.end().await;
    }
}

#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_sees_a_crate_that_comes() {
    let manifest = "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                    [dependencies]\na = { path = \"../a\" }\nlate = { path = \"../../late\" }\n";
    let late = "\n[[package]]\nname = \"late\"\nversion = \"0.1.0\"\n";
    let lock = LOCK.replace(" \"a\",\n", " \"a\",\n \"late\",\n") + late;
    let user = "use a::shout;\n\npub fn blow() -> String {\n    late::help();\n    \
                shout(\"c\")\n}\n";
    let files = [
        ("b/Cargo.toml", manifest),
        ("Cargo.lock", &lock),
        ("b/src/lib.rs", user),
    ];
    let install = |dir: &Path| {
        let manifest = "[package]\nname = \"late\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        write(&dir.join("late/Cargo.toml"), manifest);
        write(&dir.join("late/src/lib.rs"), "pub fn help() {}\n");
    };
    let env = |_: &Path| json!({});
    what_is_installed_is_seen(&RUST, env, &files, "b/src/lib.rs", install).await;
}

const LATE: &str = "example.com/late@v1.0.0";
const LATE_SUM: &str = "\
example.com/late v1.0.0 h1:PP8VtX5RgyFQtdu0ipLSU3RGWLSaabmyp2ZdKsla7Io=
example.com/late v1.0.0/go.mod h1:25+y5YA+UrvxhLnF75tvWHgD92jeHSTfW+6kb/49538=
";
const NEEDS_LATE: &str = "module example.com/m\n\ngo 1.21\n\nrequire example.com/late v1.0.0\n";
const USES_LATE: &str =
    "package b\n\nimport (\n\t\"example.com/late\"\n\t\"example.com/m/a\"\n)\n\n\
                         func Blow() string { return late.Help() + a.Shout(\"c\") }\n";

/// Run Go in `dir` with the module [`LATE`] on a server that is the directory `proxy` in `above`,
/// and the directory `modules` there for what it downloads.
fn go(above: &Path, dir: &Path, args: &[&str]) {
    let proxy = above.join("proxy");
    let versions = proxy.join("example.com/late/@v");
    if !versions.exists() {
        let manifest = "module example.com/late\n\ngo 1.21\n";
        write(&versions.join("list"), "v1.0.0\n");
        write(&versions.join("v1.0.0.info"), "{\"Version\":\"v1.0.0\"}");
        write(&versions.join("v1.0.0.mod"), manifest);
        let source = above.join("source");
        write(&source.join("go.mod"), manifest);
        let code = "package late\n\nfunc Help() string { return \"\" }\n";
        write(&source.join("late.go"), code);
        let pack = "package main\n\nimport (\n\t\"archive/zip\"\n\t\"os\"\n)\n\nfunc main() {\n\t\
                    out, _ := os.Create(os.Args[1])\n\tfiles := zip.NewWriter(out)\n\t\
                    for _, name := range []string{\"go.mod\", \"late.go\"} {\n\t\t\
                    text, _ := os.ReadFile(name)\n\t\t\
                    file, _ := files.Create(os.Args[2] + \"/\" + name)\n\t\t\
                    file.Write(text)\n\t}\n\tif files.Close() != nil {\n\t\tos.Exit(1)\n\t}\n}\n";
        write(&source.join("pack.go"), pack);
        let zip = versions.join("v1.0.0.zip");
        let zip = zip.to_str().unwrap();
        go(above, &source, &["run", "pack.go", zip, LATE]);
    }
    let mut command = std::process::Command::new("go");
    command.args(args).current_dir(dir).envs([
        ("GOMODCACHE", above.join("modules").to_str().unwrap()),
        ("GOPROXY", &format!("file://{}", proxy.display())),
        ("GOFLAGS", "-modcacherw"),
        ("GONOSUMDB", "*"),
    ]);
    let done = command.output().unwrap();
    assert!(done.status.success(), "{done:?}");
}

/// Without the modules that this computer has.
fn no_modules(dir: &Path) -> Value {
    json!({"GOMODCACHE": dir.join("modules")})
}

#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_sees_a_module_that_comes() {
    let files = [
        ("go.mod", NEEDS_LATE),
        ("go.sum", LATE_SUM),
        ("b/b.go", USES_LATE),
    ];
    let install = |dir: &Path| go(dir, &dir.join("work space"), &["mod", "download"]);
    what_is_installed_is_seen(&GO, no_modules, &files, "b/b.go", install).await;
}

#[tokio::test]
#[ignore = "needs pyright-langserver"]
async fn real_pyright_sees_a_package_that_comes() {
    let files = [
        (".gitignore", ".venv\n"),
        (".venv/pyvenv.cfg", "home = /usr/bin\nversion = 3.12.1\n"),
        (".venv/lib/python3.12/site-packages/README", ""),
        (
            "pyrightconfig.json",
            "{\"venvPath\": \".\", \"venv\": \".venv\", \"pythonVersion\": \"3.12\"}",
        ),
        ("app.py", "import late\n\nlate.help()\n"),
    ];
    let env = |_: &Path| json!({});
    let install = |dir: &Path| {
        let packages = dir.join("work space/.venv/lib/python3.12/site-packages");
        let text = "def help() -> None: ...\n";
        write(&packages.join("late/__init__.py"), text);
    };
    what_is_installed_is_seen(&PYTHON, env, &files, "app.py", install).await;
}

/// The packages of the interpreter are outside of the workspace.
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs pyright-langserver and python3"]
async fn real_pyright_sees_a_package_of_its_interpreter() {
    let env = |dir: &Path| {
        let mut make = std::process::Command::new("python3");
        make.args(["-m", "venv", "--without-pip"]);
        let made = make.arg(dir.join("python")).status();
        assert!(made.unwrap().success());
        let path = std::env::var("PATH").unwrap();
        json!({"PATH": format!("{}:{path}", dir.join("python/bin").display())})
    };
    let files = [("app.py", "import late\n\nlate.help()\n")];
    let install = |dir: &Path| {
        let versions = std::fs::read_dir(dir.join("python/lib")).unwrap();
        let version = versions.flatten().next().unwrap().path();
        let text = "def help() -> None: ...\n";
        write(&version.join("site-packages/late/__init__.py"), text);
    };
    what_is_installed_is_seen(&PYTHON, env, &files, "app.py", install).await;
}

#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_sees_a_package_that_comes() {
    let user = "import { help } from \"late\";\nimport { shout } from \"../core\";\n\n\
                help(shout(\"c\"));\n";
    let files = [(".gitignore", "node_modules\n"), ("src/deep/app.ts", user)];
    let env = |_: &Path| json!({});
    let install = |dir: &Path| {
        let modules = dir.join("work space/node_modules");
        let package = "{\"name\": \"late\", \"version\": \"1.0.0\", \"types\": \"index.d.ts\"}";
        write(&modules.join("late/package.json"), package);
        let types = "export declare function help(text: string): void;\n";
        write(&modules.join("late/index.d.ts"), types);
        write(&modules.join(".package-lock.json"), "{}");
    };
    what_is_installed_is_seen(&TYPESCRIPT, env, &files, "src/deep/app.ts", install).await;
}

/// The TypeScript of the workspace is code of the project, and is not run.
#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_does_not_run_the_one_of_the_workspace() {
    let bench = Bench::new(&TYPESCRIPT, &[""]).await;
    let ran = bench.dir.path().join("ran");
    let package = bench.root.join("node_modules/typescript");
    let version = "{\"name\": \"typescript\", \"version\": \"5.0.0\"}";
    write(&package.join("package.json"), version);
    let mark = format!("require(\"fs\").writeFileSync({ran:?}, \"\");\n");
    write(&package.join("lib/tsserver.js"), &mark);
    bench.agree("", 0, "with a TypeScript of its own").await;
    assert!(!ran.exists());
    bench.end().await;
}

/// A module with its dependencies in `vendor` is read as `go build` reads it.
#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_reads_vendored_modules() {
    let bench = Bench::with_env(&GO, &[""], no_modules).await;
    for (path, text) in [
        ("go.mod", NEEDS_LATE),
        ("go.sum", LATE_SUM),
        ("b/b.go", USES_LATE),
        (
            "vendor/modules.txt",
            "# example.com/late v1.0.0\n## explicit; go 1.21\nexample.com/late\n",
        ),
        (
            "vendor/example.com/late/late.go",
            "package late\n\nfunc Help() string { return \"\" }\n",
        ),
        (
            "vendor/example.com/late/other/other.go",
            "package other\n\nvar X int = \"\"\n",
        ),
    ] {
        write(&bench.root.join(path), text);
    }
    let answer = bench.ask("diagnostics", json!({})).await;
    assert_eq!(answer["diagnostics"], json!([]), "{answer:#}");
    assert_eq!(answer["complete"], true, "{answer:#}");
    bench.agree("", 0, "vendored").await;
    let help = json!({"path": "b/b.go", "line": 8, "symbol": "Help"});
    let answer = bench.ask("definition", help).await;
    let there = ["vendor/example.com/late/late.go:3".to_owned()];
    assert_eq!(places(items(&answer)), there.into(), "{answer:#}");
    bench.end().await;
}

/// Go says what is missing in `go.mod` and `go.sum`; the server must not add it.
#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_leaves_the_sums_alone() {
    let bench = Bench::with_env(&GO, &[""], no_modules).await;
    write(&bench.root.join("b/b.go"), USES_LATE);
    let above = bench.dir.path();
    go(
        above,
        above,
        &["mod", "download", "example.com/late@v1.0.0"],
    );
    let here = "module example.com/m\n\ngo 1.21\n";
    for manifest in [here, NEEDS_LATE] {
        write(&bench.root.join("go.mod"), manifest);
        let answer = bench.ask("diagnostics", json!({})).await;
        let broken = ["b/b.go:4".to_owned()];
        assert_eq!(places(items(&answer)), broken.into(), "{answer:#}");
    }
    assert!(!bench.root.join("go.sum").exists());
    bench.end().await;
}

/// Nothing is asked about a file that is too large to send, also when it is the first of a project.
#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_does_without_a_file_that_is_too_large() {
    let bench = Bench::new(&TYPESCRIPT, &["one", "two"]).await;
    let large = format!("export const a = 1;\n{}", "// large\n".repeat(300_000));
    write(&bench.root.join("one/src/a.ts"), &large);
    bench.agree("two/", 0, "with a large file").await;
    bench.agree("one/", 0, "with a large file").await;
    bench.end().await;
}

// ----------------------------------------------------------------------------------------
// What an answer says beside its list, and what makes the list whole

/// A workspace with `files` alone, for the server of `language`. They are older than the server:
/// it is told of those that are written while it starts, and has them open then.
async fn with(language: &'static Language, files: &[(&str, &str)]) -> Bench {
    let bench = Bench::new(language, &[]).await;
    let hour = std::time::SystemTime::now() - std::time::Duration::from_secs(3_600);
    for (path, text) in files {
        let path = bench.root.join(path);
        write(&path, text);
        let file = std::fs::File::options().write(true).open(path);
        file.unwrap().set_modified(hour).unwrap();
    }
    bench
}

/// The question about `symbol` in the line `line` of `path`.
fn at(path: &str, line: usize, symbol: &str) -> Value {
    json!({"path": path, "line": line, "symbol": symbol})
}

/// The files an answer names beside its list.
fn also_in(answer: &Value) -> Vec<&str> {
    let files = answer["also_in"].as_array().into_iter().flatten();
    files.map(|file| file["path"].as_str().unwrap()).collect()
}

/// The answer to `args` is complete, lists `expected` and names `beside`.
async fn uses(bench: &Bench, args: Value, expected: &[&str], beside: &[&str]) {
    let answer = bench.ask("references", args).await;
    let expected = expected.iter().map(|place| (*place).to_owned()).collect();
    assert_eq!(places(items(&answer)), expected, "{answer:#}");
    assert_eq!(also_in(&answer), beside, "{answer:#}");
    assert_eq!(answer["complete"], true, "{answer:#}");
}

const TSCONFIG: &str = "{\"compilerOptions\": {\"strict\": true, \"noEmit\": true}}\n";
const ADD: &str = "export function add(a: number, b: number) {\n  return a + b;\n}\n";

#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_takes_a_change_in_every_project_before_it_answers() {
    let config = TSCONFIG.replace("}}", "}, \"include\": [\"src\"]}");
    let nothing = "export const one = 1;\n";
    let using = |module: &str| format!("import {{ add }} from \"{module}\";\nadd(1, 2);\n");
    // A test that the configuration does not include.
    let apart = [
        ("tsconfig.json", &config[..]),
        ("src/util.ts", ADD),
        ("tests/a.test.ts", nothing),
    ];
    // Two packages, and no configuration around them.
    let packages = [
        ("a/tsconfig.json", TSCONFIG),
        ("a/src/util.ts", ADD),
        ("b/tsconfig.json", TSCONFIG),
        ("b/src/app.ts", nothing),
        ("b/src/main.ts", nothing),
    ];
    for (files, module, declared, user) in [
        (&apart[..], "../src/util", "src/util.ts", "tests/a.test.ts"),
        (
            &packages[..],
            "../../a/src/util",
            "a/src/util.ts",
            "b/src/main.ts",
        ),
    ] {
        let bench = with(&TYPESCRIPT, files).await;
        let place = at(declared, 1, "add");
        for text in [nothing, &using(module), nothing, &using(module)] {
            write(&bench.root.join(user), text);
            let answer = bench.ask("references", place.clone()).await;
            let found = places(items(&answer));
            assert_eq!(found, bench.truth("", "add"), "{user}: {answer:#}");
            assert_eq!(answer["complete"], true, "{user}: {answer:#}");
        }
        bench.end().await;
    }
}

#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_loads_a_project_by_a_file_of_its_own() {
    let config = TSCONFIG.replace("}}", "}, \"include\": [\"lib\"]}");
    let user = "import { add } from \"./util\";\nadd(1, 2);\n";
    let user = user.to_owned() + "export {};\n";
    let paths: Vec<String> = (0..26).map(|number| format!("lib/m{number}.ts")).collect();
    // The second looks like a source of the project and is none either.
    for beside in ["rollup.config.ts", "a.ts"] {
        let mut files = vec![
            ("tsconfig.json", &config[..]),
            ("lib/util.ts", ADD),
            (beside, "export default {};\n"),
        ];
        files.extend(paths.iter().map(|path| (&path[..], &user[..])));
        let bench = with(&TYPESCRIPT, &files).await;
        for (tool, args) in [
            ("references", at("lib/util.ts", 1, "add")),
            ("symbols", json!({"query": "add"})),
            ("diagnostics", json!({})),
        ] {
            let answer = bench.ask(tool, args).await;
            assert_eq!(answer["complete"], true, "{beside} {tool}: {answer:#}");
            if tool == "references" {
                assert_eq!(places(items(&answer)), bench.truth("", "add"));
            }
        }
        bench.end().await;
    }
}

#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_does_not_see_every_use() {
    let config = TSCONFIG.replace("}}", "}, \"include\": [\"src\"]}");
    let component = "<script setup lang=\"ts\">\nimport { add } from \"./util\";\nadd(1, 2);\n\
                     </script>\n";
    let unresolved = "import { add } from \"@app/util\";\nexport const three = add(1, 2);\n";
    let files = [
        ("tsconfig.json", &config[..]),
        ("src/util.ts", ADD),
        ("src/App.vue", component),
        ("src/alias.ts", unresolved),
        ("src/comment.ts", "// add\nexport const adder = 1;\n"),
    ];
    let bench = with(&TYPESCRIPT, &files).await;
    let place = at("src/util.ts", 1, "add");
    let beside = ["src/alias.ts", "src/comment.ts", "src/App.vue"];
    uses(&bench, place.clone(), &["src/util.ts:1"], &beside).await;
    let answer = bench.ask("diagnostics", json!({})).await;
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("such as src/App.vue"), "{note}");

    // A file outside of the project that cannot be opened.
    let latin = b"import { add } from \"../src/util\";\n// caf\xe9\nadd(1, 2);\n";
    std::fs::create_dir_all(bench.root.join("tests")).unwrap();
    std::fs::write(bench.root.join("tests/latin.ts"), latin).unwrap();
    let answer = bench.ask("references", place).await;
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("left out tests/latin.ts: no project"));
    assert!(also_in(&answer).contains(&"tests/latin.ts"), "{answer:#}");
    let answer = bench.ask("symbols", json!({"query": "three"})).await;
    assert_eq!(answer["complete"], true, "{answer:#}");
    bench.end().await;
}

const CHARGE: &str = "def charge(amount: int) -> int:\n    return amount\n";
const CHARGES: &str = "from core import charge\n\n\ndef test_charge():\n    charge(1)\n";

#[tokio::test]
#[ignore = "needs pyright-langserver"]
async fn real_pyright_leaves_out_what_its_configuration_does() {
    let config = "[tool.pyright]\ninclude = [\"src\"]\nextraPaths = [\"src\"]\n";
    let mut files = vec![
        ("pyproject.toml", config.to_owned()),
        (".gitignore", "gen/\n".to_owned()),
        ("src/core.py", CHARGE.to_owned()),
        ("src/old.py", String::new()),
        ("tests/test_core.py", CHARGES.to_owned()),
    ];
    // Files it reads that are not in the workspace, and files that hold no code.
    for path in ["src/gen/a.py", "src/gen/b.py", "src/gen/c.py"] {
        files.push((path, "x = 1\n".to_owned()));
    }
    for (path, text) in [
        ("src/comment.py", "# charge\n"),
        ("src/doc.py", "\"\"\"charge\"\"\"\n"),
        ("src/stub.pyi", "# charge\ndef made() -> int: ...\n"),
        ("src/broken.py", "# charge\ndef (:\n"),
    ] {
        files.push((path, text.to_owned()));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (*path, &text[..]))
        .collect();
    let bench = with(&PYTHON, &files).await;
    let place = at("src/core.py", 1, "charge");
    let read = [
        "src/broken.py",
        "src/comment.py",
        "src/doc.py",
        "src/stub.pyi",
    ];
    let left_out = "left out tests/test_core.py: its configuration does not include it";
    let answer = bench.ask("references", place.clone()).await;
    let note = answer["note"].as_str().unwrap_or_default();
    assert!(note.contains(left_out), "{answer:#}");
    assert_eq!(places(items(&answer)), ["src/core.py:1".to_owned()].into());
    assert_eq!(also_in(&answer)[..4], read);
    assert_eq!(also_in(&answer)[4..], ["tests/test_core.py"]);
    let answer = bench.ask("symbols", json!({"query": "test_charge"})).await;
    assert!(answer["note"].as_str().unwrap().contains(left_out));
    for query in ["made", "missing"] {
        let answer = bench.ask("symbols", json!({ "query": query })).await;
        assert_eq!(answer["complete"], true, "{answer:#}");
    }

    // A file that is written now is open, and part of every answer.
    write(&bench.root.join("tests/test_more.py"), CHARGES);
    std::fs::remove_file(bench.root.join("tests/test_core.py")).unwrap();
    let known = [
        "src/core.py:1",
        "tests/test_more.py:1",
        "tests/test_more.py:5",
    ];
    uses(&bench, place.clone(), &known, &read).await;
    let answer = bench.ask("symbols", json!({"query": "test_charge"})).await;
    assert_eq!(
        places(items(&answer)),
        ["tests/test_more.py:4".to_owned()].into()
    );
    assert_eq!(answer["complete"], true, "{answer:#}");

    // A file that is gone is not one that is left out.
    std::fs::remove_file(bench.root.join("src/old.py")).unwrap();
    uses(&bench, place, &known, &read).await;
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs pyright-langserver"]
async fn real_pyright_says_what_it_could_not_check() {
    let files = [("core.py", CHARGE), ("app.py", "import core\n")];
    let bench = with(&PYTHON, &files).await;
    let latin = b"# -*- coding: latin-1 -*-\n# caf\xe9\nfrom core import charge\ncharge('a')\n";
    std::fs::write(bench.root.join("latin.py"), latin).unwrap();
    let answer = bench.ask("diagnostics", json!({})).await;
    let note = answer["note"].as_str().unwrap();
    assert!(
        note.contains("1 files could not be checked, such as latin.py"),
        "{note}"
    );
    // The server reads the file itself, and finds the uses.
    let known = ["core.py:1", "latin.py:3", "latin.py:4"];
    uses(&bench, at("core.py", 1, "charge"), &known, &[]).await;
    bench.end().await;
}

const ONE_CRATE: &str = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const ONE_CRATE_LOCK: &str = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n";

#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_finds_fields_and_what_is_within_functions() {
    let lib = "pub struct Config {\n    pub timeout: u32,\n}\npub enum Kind {\n    \
               Waits { r#type_timeout: u8 },\n}\npub fn wait(config: &Config) -> u32 {\n    \
               fn inner_timeout() -> u32 {\n        1\n    }\n    config.timeout + \
               inner_timeout()\n}\npub trait Timeout {}\nimpl Timeout for Config {}\n\
               impl Config {\n    pub fn timeout(&self) {}\n}\n\
               pub fn r#raw_timeout() {}\n";
    let files = [
        ("Cargo.toml", ONE_CRATE),
        ("Cargo.lock", ONE_CRATE_LOCK),
        ("src/lib.rs", lib),
        (
            "src/apart.rs",
            "pub struct Apart {\n    pub timeout: u32,\n}\n",
        ),
    ];
    let bench = with(&RUST, &files).await;
    let answer = bench.ask("symbols", json!({"query": "timeout"})).await;
    let found: Vec<(&str, &str, u64)> = items(&answer)
        .iter()
        .map(|item| {
            let text = |name: &str| item[name].as_str().unwrap();
            (text("name"), text("kind"), item["line"].as_u64().unwrap())
        })
        .collect();
    let expected = [
        ("timeout", "field", 2),
        ("timeout", "function", 16),
        ("Timeout", "interface", 13),
        ("type_timeout", "field", 5),
        ("inner_timeout", "function", 8),
        ("raw_timeout", "function", 18),
    ];
    assert_eq!(found, expected, "{answer:#}");
    assert_eq!(items(&answer)[0]["container"], "Config");
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("left out src/apart.rs"), "{note}");
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_sees_the_uses_of_one_crate() {
    let test = "mod common;\n#[test]\nfn works() {\n    common::setup();\n}\n";
    let files = [
        ("Cargo.toml", ONE_CRATE),
        ("Cargo.lock", ONE_CRATE_LOCK),
        ("src/lib.rs", ""),
        ("tests/one.rs", test),
        ("tests/two.rs", test),
        ("tests/common/mod.rs", "pub fn setup() {}\n"),
    ];
    let bench = with(&RUST, &files).await;
    let answer = bench
        .ask("references", at("tests/common/mod.rs", 1, "setup"))
        .await;
    // The module is one in each crate that includes it.
    let listed = places(items(&answer));
    let mut all: BTreeSet<String> = also_in(&answer)
        .iter()
        .map(|path| format!("{path}:4"))
        .collect();
    assert!(!all.is_empty(), "{answer:#}");
    all.extend(listed);
    assert_eq!(all, bench.truth("", "setup"));
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_does_not_see_uses_behind_an_import_it_cannot_resolve() {
    let user = "package b\n\nimport \"example.com/moved/a\"\n\nvar B = a.Shout(\"b\")\n";
    let files = [
        ("go.mod", "module example.com/m\n\ngo 1.21\n"),
        (
            "a/a.go",
            "package a\n\nfunc Shout(text string) string { return text }\n",
        ),
        ("b/b.go", user),
        (
            "c/c.go",
            "package c\n\n// Shout is something else.\nfunc Shouting() {}\n",
        ),
    ];
    let bench = with(&GO, &files).await;
    let answer = bench.ask("references", at("a/a.go", 3, "Shout")).await;
    assert_eq!(places(items(&answer)), ["a/a.go:3".to_owned()].into());
    assert_eq!(also_in(&answer), ["b/b.go", "c/c.go"], "{answer:#}");
    let note = answer["note"].as_str().unwrap();
    let said = "real reports a problem (could not import example.com/moved/a (";
    assert!(note.starts_with(said), "{answer:#}");
    assert_eq!(answer["complete"], false, "{answer:#}");
    bench.end().await;
}

/// Each answer lists the `expected` places and `beside` them the lines with the name; the last word
/// is what its note says, or nothing when it is complete.
async fn answers(bench: &Bench, cases: &[(Value, &[&str], Value, &str)]) {
    for (args, expected, beside, note) in cases {
        let answer = bench.ask("references", args.clone()).await;
        let expected = expected.iter().map(|place| (*place).to_owned()).collect();
        assert_eq!(places(items(&answer)), expected, "{answer:#}");
        let files = answer["also_in"].as_array().into_iter().flatten();
        let files = files.map(|file| (file["path"].as_str().unwrap().to_owned(), &file["lines"]));
        assert_eq!(
            json!(files.collect::<BTreeMap<_, _>>()),
            *beside,
            "{answer:#}"
        );
        assert_eq!(answer["complete"], note.is_empty(), "{answer:#}");
        let said = answer["note"].as_str().unwrap_or_default();
        assert!(said.contains(note), "{said}");
    }
}

#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_lists_the_uses_under_every_name() {
    let config = TSCONFIG.replace("}}", "}, \"include\": [\"src\"]}");
    let core =
        "export function add(a: number) {\n  return a;\n}\nexport default function make() {}\n\
                export const any = (x: any) => x.add();\n";
    let files = [
        ("tsconfig.json", &config[..]),
        ("src/core.ts", core),
        (
            "src/api.ts",
            "import {\n  add as plus,\n} from './core';\nplus(1);\nexport { plus };\n",
        ),
        (
            "src/user.ts",
            "import { plus } from '@app/api';\nplus(2);\n",
        ),
        ("src/same.ts", "import make from './core';\nmake();\n"),
        ("src/other.ts", "import build from './core';\nbuild();\n"),
        // Exports on a line of their own, without a name, and with a second place of definition.
        ("src/shop.ts", "const shop = 1;\nexport default shop;\n"),
        ("src/buy.ts", "import shop from './shop';\nshop;\n"),
        (
            "src/sell.ts",
            "import store from './shop';\nexport default store;\n",
        ),
        ("src/arrow.ts", "export default (a: number) => a;\n"),
        ("src/shoot.ts", "import shoot from './arrow';\nshoot(1);\n"),
        ("src/fly.ts", "import fly from './arrow';\nfly(2);\n"),
        (
            "src/client.ts",
            "export default class Client {\n  constructor(readonly url: string) {}\n}\n",
        ),
        ("src/web.ts", "import Web from './client';\nnew Web('a');\n"),
        (
            "src/api2.ts",
            "import Api from './client';\nnew Api('b');\n",
        ),
        // One declaration for every file with this end.
        (
            "src/css.d.ts",
            "declare module '*.css' {\n  const classes: any;\n  export default classes;\n}\n",
        ),
        ("src/a.ts", "import one from './a.css';\none.x;\n"),
        ("src/b.ts", "import two from './b.css';\ntwo.x;\n"),
        // The function has a name that nobody else uses.
        (
            "src/wait.ts",
            "export const wait = function inner(ms: number) {};\n",
        ),
        (
            "src/pause.ts",
            "import { wait as pause } from './wait';\npause(1);\n",
        ),
        ("src/sleep.ts", "import { wait } from './wait';\nwait(2);\n"),
        // A module, and what it exports as default behind a comment.
        (
            "src/conf.ts",
            "/* The settings. */ export  default { size: 1 };\n",
        ),
        (
            "src/all.ts",
            "import * as conf from './conf';\nconf.default;\n",
        ),
        (
            "src/some.ts",
            "import settings from './conf';\nsettings.size;\n",
        ),
        ("src/rest.ts", "import conf from './conf';\nconf.size;\n"),
    ];
    let bench = with(&TYPESCRIPT, &files).await;
    let add = [
        "src/api.ts:2",
        "src/api.ts:4",
        "src/api.ts:5",
        "src/core.ts:1",
    ];
    let beside = json!({"src/core.ts": [5], "src/user.ts": [1, 2]});
    let make = [
        "src/core.ts:4",
        "src/other.ts:1",
        "src/other.ts:2",
        "src/same.ts:1",
        "src/same.ts:2",
    ];
    let shop = [
        "src/buy.ts:1",
        "src/buy.ts:2",
        "src/sell.ts:1",
        "src/sell.ts:2",
        "src/shop.ts:1",
        "src/shop.ts:2",
    ];
    let arrow = [
        "src/arrow.ts:1",
        "src/fly.ts:1",
        "src/fly.ts:2",
        "src/shoot.ts:1",
        "src/shoot.ts:2",
    ];
    let client = [
        "src/api2.ts:1",
        "src/api2.ts:2",
        "src/client.ts:1",
        "src/web.ts:1",
        "src/web.ts:2",
    ];
    let wait = [
        "src/pause.ts:1",
        "src/pause.ts:2",
        "src/sleep.ts:1",
        "src/sleep.ts:2",
        "src/wait.ts:1",
    ];
    let conf = [
        "src/all.ts:2",
        "src/conf.ts:1",
        "src/rest.ts:1",
        "src/rest.ts:2",
        "src/some.ts:1",
        "src/some.ts:2",
    ];
    let one = "\"one\" is another name for a default export, given in src/a.ts:1; ask where that";
    // The files with the definitions are not open before they are asked about.
    let cases = [
        (at("src/api.ts", 4, "plus"), &add[..], beside.clone(), ""),
        (at("src/other.ts", 2, "build"), &make, json!({}), ""),
        (at("src/sell.ts", 2, "store"), &shop, json!({}), ""),
        (at("src/buy.ts", 2, "shop"), &shop, json!({}), ""),
        (at("src/shoot.ts", 1, "shoot"), &arrow, json!({}), ""),
        (at("src/shoot.ts", 2, "shoot"), &arrow, json!({}), ""),
        (at("src/web.ts", 2, "Web"), &client, json!({}), ""),
        (
            at("src/a.ts", 2, "one"),
            &["src/a.ts:1", "src/a.ts:2"],
            json!({}),
            one,
        ),
        (at("src/pause.ts", 2, "pause"), &wait, json!({}), ""),
        (at("src/sleep.ts", 2, "wait"), &wait, json!({}), ""),
        (at("src/some.ts", 2, "settings"), &conf, json!({}), ""),
        (
            at("src/all.ts", 2, "conf"),
            &["src/all.ts:1", "src/all.ts:2"],
            json!({"src/rest.ts": [1, 2], "src/some.ts": [1]}),
            "",
        ),
        (at("src/core.ts", 1, "add"), &add, beside.clone(), ""),
        (at("src/api.ts", 2, "add"), &add, beside, ""),
        (at("src/core.ts", 4, "make"), &make, json!({}), ""),
        (at("src/same.ts", 2, "make"), &make, json!({}), ""),
    ];
    answers(&bench, &cases).await;

    // A second project has uses too, under one more name.
    let test = "import { add as sum } from '../src/core';\nimport Http from '../src/client';\n\
                import shot from '../src/arrow';\nsum(1);\nnew Http('c');\nshot(3);\n";
    write(&bench.root.join("tests/core.test.ts"), test);
    for (args, all, lines) in [
        (at("src/api.ts", 4, "plus"), &add[..], [1, 4]),
        (at("src/web.ts", 2, "Web"), &client, [2, 5]),
        (at("src/shoot.ts", 2, "shoot"), &arrow, [3, 6]),
    ] {
        let answer = bench.ask("references", args).await;
        let mut all: BTreeSet<String> = all.iter().map(|place| (*place).to_owned()).collect();
        all.extend(lines.map(|line| format!("tests/core.test.ts:{line}")));
        assert_eq!(places(items(&answer)), all, "{answer:#}");
    }

    // It ends lines where nobody else does.
    write(
        &bench.root.join("src/lines.ts"),
        "// a\u{2028}b\nconst one = 1;\n\nexport { one };\n",
    );
    let answer = bench.ask("definition", at("src/lines.ts", 4, "one")).await;
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("also ends a line at a character"), "{note}");
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs pyright-langserver"]
async fn real_pyright_lists_the_uses_under_every_name() {
    let config = "[tool.pyright]\ninclude = [\"src\"]\nextraPaths = [\"src\"]\n";
    let bill = "class Bill:\n    def total(self) -> int:\n        return 1\n\n\n\
                def show(bill):\n    return bill.total()\n\n\nBill().total()\n";
    let more =
        "from bill import Bill\n\n\nclass More(Bill):\n    def total(self) -> int:\n        \
                return 2\n\n\nMore().total()\n";
    let files = [
        ("pyproject.toml", config),
        ("src/core.py", CHARGE),
        ("src/api.py", "from core import charge as pay\n\npay(1)\n"),
        ("src/user.py", "from api import pay\n\npay(2)\n"),
        ("tests/test_pay.py", "from api import pay\n\npay(3)\n"),
        ("src/bill.py", bill),
        ("src/more.py", more),
        ("src/lines.py", "# a\rfirst = 1\nsecond = first\n"),
        // It counts the byte order mark of a file that is not open.
        ("src/fast.py", "\u{feff}def fast(x):\n    return x\n"),
        (
            "src/both.py",
            "try:\n    from fast import fast as run\nexcept ImportError:\n    run = None\nrun(1)\n",
        ),
        ("src/direct.py", "from fast import fast\n\nfast(2)\n"),
        (
            "src/names.py",
            "import fast as module\nimport json as text\n\nmodule.fast(3)\n",
        ),
        // Imports over the end of a line, and one name for two functions.
        ("src/slow.py", "def slow(x):\n    return x\n"),
        (
            "src/long.py",
            "from slow \\\n    import slow \\\n    as late\n\nlate(1)\n",
        ),
        (
            "src/two.py",
            "try:\n    from slow import slow as go\nexcept ImportError:\n    from bill import show as go\n\n\
             go(2)\n",
        ),
    ];
    let bench = with(&PYTHON, &files).await;
    let tests = json!({"tests/test_pay.py": [1, 3]});
    let beside = json!({"src/api.py": [3], "src/user.py": [1, 3], "tests/test_pay.py": [1, 3]});
    let left_out = "left out tests/test_pay.py";
    let charge = ["src/api.py:1", "src/core.py:1"];
    let pay = [
        "src/api.py:1",
        "src/api.py:3",
        "src/core.py:1",
        "src/user.py:1",
        "src/user.py:3",
    ];
    let fast = [
        "src/both.py:2",
        "src/both.py:4",
        "src/both.py:5",
        "src/direct.py:1",
        "src/direct.py:3",
        "src/fast.py:1",
        "src/names.py:4",
    ];
    let module = "\"module\" is another name for \"fast\", given in src/names.py:1; ask at";
    let text = "\"text\" is another name for \"json\", given in src/names.py:2; ask at";
    // A use through a value without a type, and those of a class below.
    let total = json!({"src/bill.py": [7], "src/more.py": [5, 9]});
    let cases = [
        (
            at("src/core.py", 1, "charge"),
            &charge[..],
            beside.clone(),
            left_out,
        ),
        (at("src/api.py", 1, "charge"), &charge, beside, left_out),
        (at("src/user.py", 3, "pay"), &pay, tests, left_out),
        // Also when it is given again beside the import.
        (
            at("src/both.py", 2, "run"),
            &fast,
            json!({"src/names.py": [1]}),
            "",
        ),
        (
            at("src/both.py", 5, "run"),
            &fast,
            json!({"src/names.py": [1]}),
            "",
        ),
        // Where a module begins is no name to ask about. The lines have it as the name of a function.
        (
            at("src/names.py", 4, "module"),
            &["src/names.py:1", "src/names.py:4"],
            json!({"src/both.py": [2, 4, 5], "src/direct.py": [1, 3], "src/fast.py": [1]}),
            module,
        ),
        (
            at("src/names.py", 2, "text"),
            &["src/names.py:2"],
            json!({}),
            text,
        ),
        (
            at("src/long.py", 5, "late"),
            &[
                "src/long.py:2",
                "src/long.py:3",
                "src/long.py:5",
                "src/slow.py:1",
                "src/two.py:2",
            ],
            json!({"src/long.py": [1], "src/two.py": [4, 6]}),
            "",
        ),
        (
            at("src/two.py", 6, "go"),
            &[
                "src/bill.py:6",
                "src/long.py:2",
                "src/slow.py:1",
                "src/two.py:2",
                "src/two.py:4",
                "src/two.py:6",
            ],
            json!({"src/long.py": [1, 3, 5]}),
            "",
        ),
        (
            at("src/bill.py", 2, "total"),
            &["src/bill.py:2", "src/bill.py:10"],
            total,
            "",
        ),
    ];
    answers(&bench, &cases).await;
    let answer = bench
        .ask("definition", at("src/lines.py", 2, "first"))
        .await;
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("also ends a line at a character"), "{note}");
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_takes_another_name_for_the_first_one() {
    let core = "pub trait Loud {\n    fn shout(&self);\n}\nimpl Loud for u8 {\n    \
                fn shout(&self) {}\n}\npub fn charge(count: u8) -> usize {\n    count as usize\n}\n\
                #[macro_export]\nmacro_rules! pay_twice {\n    () => {\n        \
                $crate::core::charge(1)\n    };\n}\n";
    let files = [
        ("Cargo.toml", ONE_CRATE),
        ("Cargo.lock", ONE_CRATE_LOCK),
        (
            "src/lib.rs",
            "pub mod api;\npub mod core;\npub mod fail;\npub mod more;\npub mod user;\n",
        ),
        ("src/core.rs", core),
        // The standard library has things of the same name, with other names too.
        (
            "src/fail.rs",
            "use std::fmt::Error as FmtError;\npub struct Error;\npub fn four(_: FmtError) -> Error {\n    \
             Error\n}\n",
        ),
        (
            "src/more.rs",
            "use crate::api::pay as fee;\nuse std::cmp::max as most;\nuse crate::fail::Error as Broken;\n\
             pub fn three() {\n    fee(3);\n    most(1, 2);\n}\npub fn five(_: Broken) {}\n",
        ),
        ("src/api.rs", "pub use crate::core::charge as pay;\npub fn one() {\n    pay(1);\n}\n"),
        (
            "src/user.rs",
            "use crate::api::pay;\nuse crate::core::Loud;\npub fn two(any: &dyn Loud) {\n    pay(2);\n    \
             any.shout();\n}\n",
        ),
    ];
    let bench = with(&RUST, &files).await;
    let charge = ["src/api.rs:1", "src/core.rs:7"];
    // The same for each of its names, also for one that is given to another one.
    let beside = json!({
        "src/api.rs": [3], "src/core.rs": [13], "src/more.rs": [1, 5], "src/user.rs": [1, 4],
    });
    let cases = [
        (
            at("src/core.rs", 7, "charge"),
            &charge[..],
            beside.clone(),
            "",
        ),
        (at("src/user.rs", 4, "pay"), &charge, beside.clone(), ""),
        (at("src/api.rs", 1, "pay"), &charge, beside.clone(), ""),
        (at("src/more.rs", 1, "pay"), &charge, beside.clone(), ""),
        (at("src/more.rs", 5, "fee"), &charge, beside, ""),
        (
            at("src/fail.rs", 4, "Error"),
            &[
                "src/fail.rs:2",
                "src/fail.rs:3",
                "src/fail.rs:4",
                "src/more.rs:3",
            ],
            json!({"src/fail.rs": [1], "src/more.rs": [8]}),
            "",
        ),
        (
            at("src/more.rs", 8, "Broken"),
            &[
                "src/fail.rs:2",
                "src/fail.rs:3",
                "src/fail.rs:4",
                "src/more.rs:3",
            ],
            json!({"src/fail.rs": [1], "src/more.rs": [8]}),
            "",
        ),
        (
            at("src/core.rs", 8, "count"),
            &["src/core.rs:7", "src/core.rs:8"],
            json!({}),
            "",
        ),
        (
            at("src/core.rs", 5, "shout"),
            &["src/core.rs:5"],
            json!({"src/core.rs": [2], "src/user.rs": [5]}),
            "",
        ),
    ];
    answers(&bench, &cases).await;
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_has_names_that_are_written_in_other_ways() {
    let files = [
        ("Cargo.toml", ONE_CRATE),
        ("Cargo.lock", ONE_CRATE_LOCK),
        (
            "src/lib.rs",
            "pub mod a;\npub mod b;\npub mod error;\npub mod kinds;\npub mod u;\n",
        ),
        ("src/error.rs", "pub fn make() {}\n"),
        (
            "src/a.rs",
            "use crate::error::{self as err, make};\npub fn one() {\n    make();\n    err::make();\n}\n",
        ),
        (
            "src/kinds.rs",
            "pub fn r#type() {}\npub fn r#match(r: u8) -> u8 {\n    r\n}\n",
        ),
        (
            "src/b.rs",
            "pub use crate::kinds::r#type as first;\npub mod c {\n    pub use super::first as second;\n}\n\
             pub use c::second as third;\npub fn two() {\n    first();\n}\n",
        ),
        (
            "src/u.rs",
            "mod x { pub use crate::b::third as last; }\npub fn three() {\n    x::last();\n}\n",
        ),
    ];
    let bench = with(&RUST, &files).await;
    let kind = ["src/b.rs:1", "src/kinds.rs:1"];
    let beside = json!({"src/b.rs": [3, 5, 7], "src/u.rs": [1, 3]});
    let cases = [
        (
            at("src/lib.rs", 3, "error"),
            &["src/a.rs:1", "src/lib.rs:3"][..],
            json!({"src/a.rs": [4]}),
            "",
        ),
        (at("src/kinds.rs", 1, "r#type"), &kind, beside.clone(), ""),
        // Four names away from the one in the definition.
        (at("src/u.rs", 3, "last"), &kind, beside, ""),
        (
            at("src/kinds.rs", 2, "r#match"),
            &["src/kinds.rs:2"],
            json!({}),
            "",
        ),
    ];
    answers(&bench, &cases).await;
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs typescript-language-server"]
async fn real_typescript_does_not_count_an_import_of_something_else() {
    let files = [
        ("tsconfig.json", TSCONFIG),
        // The index passes on what the client has, but not its default, and one `load` of its own.
        (
            "src/client.ts",
            "export default class Client {}\nexport function load() {}\nexport function save() {}\n",
        ),
        (
            "src/index.ts",
            "export * from './client';\nexport default function create() {}\nexport function load() {}\n",
        ),
        (
            "src/app.ts",
            "import create, { load, save } from './index';\ncreate();\nload();\nsave();\n",
        ),
        (
            "src/in/app.ts",
            "import Client, { load as first } from '../client';\nnew Client();\nfirst();\n",
        ),
        // The default is another thing.
        (
            "src/config.ts",
            "export const config = { port: 80 };\nexport default config.port;\n",
        ),
        ("src/port.ts", "import port from './config';\nport;\n"),
        // The default is only a name, and a use needs none.
        (
            "src/page.ts",
            "const Page = () => 1;\nexport default Page;\n",
        ),
        (
            "src/lazy.ts",
            "import * as all from './page';\nall.default();\nimport late,{} from './page';\nlate();\n",
        ),
        // A name of a part of a namespace.
        (
            "src/api.ts",
            "export namespace Api {\n  export class Http {}\n}\nnew Api.Http();\n",
        ),
        (
            "src/http.ts",
            "import { Api } from './api';\nimport Short = Api.Http;\nnew Short();\n\
             export { Short as Shorter };\n",
        ),
        (
            "src/call.ts",
            "import { Shorter } from './http';\nnew Shorter();\n",
        ),
    ];
    let bench = with(&TYPESCRIPT, &files).await;
    let first = ["src/client.ts:2", "src/in/app.ts:1", "src/in/app.ts:3"];
    let page = [
        "src/lazy.ts:2",
        "src/lazy.ts:3",
        "src/lazy.ts:4",
        "src/page.ts:1",
        "src/page.ts:2",
    ];
    let cases = [
        (
            at("src/client.ts", 1, "Client"),
            &["src/client.ts:1", "src/in/app.ts:1", "src/in/app.ts:2"][..],
            json!({}),
            "",
        ),
        (
            at("src/client.ts", 2, "load"),
            &first,
            json!({"src/app.ts": [1, 3], "src/index.ts": [3]}),
            "",
        ),
        (
            at("src/in/app.ts", 3, "first"),
            &first,
            json!({"src/app.ts": [1, 3], "src/index.ts": [3]}),
            "",
        ),
        (
            at("src/client.ts", 3, "save"),
            &["src/app.ts:1", "src/app.ts:4", "src/client.ts:3"],
            json!({}),
            "",
        ),
        (
            at("src/app.ts", 3, "load"),
            &["src/app.ts:1", "src/app.ts:3", "src/index.ts:3"],
            json!({"src/client.ts": [2], "src/in/app.ts": [1]}),
            "",
        ),
        (
            at("src/app.ts", 2, "create"),
            &["src/app.ts:1", "src/app.ts:2", "src/index.ts:2"],
            json!({}),
            "",
        ),
        (
            at("src/config.ts", 1, "config"),
            &["src/config.ts:1", "src/config.ts:2"],
            json!({"src/port.ts": [1]}),
            "",
        ),
        (at("src/page.ts", 1, "Page"), &page, json!({}), ""),
        (at("src/lazy.ts", 4, "late"), &page, json!({}), ""),
        (
            at("src/http.ts", 3, "Short"),
            &[
                "src/api.ts:2",
                "src/api.ts:4",
                "src/call.ts:1",
                "src/call.ts:2",
                "src/http.ts:2",
                "src/http.ts:3",
                "src/http.ts:4",
            ],
            json!({}),
            "",
        ),
        // The definition is not reached from here, and nothing that is found is left out for it.
        (
            at("src/call.ts", 2, "Shorter"),
            &["src/call.ts:1", "src/call.ts:2", "src/http.ts:4"],
            json!({"src/http.ts": [2, 3]}),
            "\"Shorter\" is another name for \"Short\", given in src/http.ts:4",
        ),
    ];
    answers(&bench, &cases).await;
    bench.end().await;
}

#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_counts_no_method_of_an_interface_that_is_not_met() {
    let core = "package core\n\n// Shout is heard.\nfunc Shout() {}\n\n\
                func all(x any) { x.(interface{ Shout() }).Shout() }\n";
    let user = "package user\n\nimport loud \"example.com/m/core\"\n\nvar Pay = loud.Shout\n";
    let files = [
        ("go.mod", "module example.com/m\n\ngo 1.21\n"),
        ("core/core.go", core),
        ("user/user.go", user),
    ];
    let bench = with(&GO, &files).await;
    let beside = json!({"core/core.go": [3, 6]});
    let shout = ["core/core.go:4", "user/user.go:5"];
    let loud = ["user/user.go:3", "user/user.go:5"];
    let cases = [
        (at("core/core.go", 4, "Shout"), &shout[..], beside, ""),
        (at("user/user.go", 5, "loud"), &loud, json!({}), ""),
    ];
    answers(&bench, &cases).await;
    bench.end().await;
}

/// Servers without a preset are for other languages: this is one of them.
static CPP: Language = Language {
    preset: "clangd",
    word: "shout",
    files: &[
        // Its index is kept in the project.
        (".gitignore", ".cache/\n"),
        ("src/core.h", "#pragma once\nint shout(int times);\n"),
        (
            "src/core.cpp",
            "#include \"core.h\"\n\nint shout(int times) { return times; }\n",
        ),
        (
            "src/inner.cpp",
            "#include \"core.h\"\n\nint twice() { return shout(1) + shout(2); }\n",
        ),
        (
            "app.cpp",
            "#include \"src/core.h\"\n\nint main() { return shout(3); }\n",
        ),
    ],
    declared: "src/core.h",
    user: "app.cpp",
    steps: &[
        (
            "a changed file",
            &[Write(
                "src/inner.cpp",
                "#include \"core.h\"\n\n\nint once() { return shout(1); }\n",
            )],
        ),
        (
            "a new file",
            &[Write(
                "src/fresh.cpp",
                "#include \"core.h\"\n\nint fresh() { return shout(4); }\n",
            )],
        ),
        ("a new name", &[Rename("src/fresh.cpp", "src/moved.cpp")]),
        ("a removed file", &[Remove("src/moved.cpp")]),
    ],
    broken: &[
        Write("src/core.h", "#pragma once\nint cry(int times);\n"),
        Write(
            "src/core.cpp",
            "#include \"core.h\"\n\nint cry(int times) { return times; }\n",
        ),
        Write(
            "src/inner.cpp",
            "#include \"core.h\"\n\nint twice() { return cry(1); }\n",
        ),
    ],
    sees_past_errors: true,
};

/// It never says that an answer is complete, but what it lists is right: at the first question,
/// whichever that is, and after a change of a header that breaks a file nobody touches.
#[tokio::test]
#[ignore = "needs clangd"]
async fn real_clangd_is_right_without_a_preset() {
    let Language { word, user, .. } = CPP;
    for round in 0..ROUNDS {
        let bench = Bench::new(&CPP, &[""]).await;
        let command = |path: &str| {
            let command = format!("c++ -c {path}");
            json!({"directory": bench.root, "file": path, "command": command})
        };
        let sources = ["src/core.cpp", "src/inner.cpp", user].map(command);
        let commands = serde_json::to_string(&sources).unwrap();
        write(&bench.root.join("compile_commands.json"), &commands);

        let uses = json!({"path": CPP.declared, "line": 2, "symbol": word});
        let questions = [("symbols", json!({"query": "SHO"})), ("references", uses)];
        let agree = async |first: usize, step: &str| {
            for number in 0..2 {
                let (tool, args) = &questions[(first + number) % 2];
                let answer = bench.ask(tool, args.clone()).await;
                let expected = match *tool {
                    "symbols" => ["src/core.cpp:3".to_owned()].into(),
                    _ => bench.truth("", word),
                };
                assert_eq!(places(items(&answer)), expected, "{step}: {answer:#}");
                assert_eq!(answer["complete"], false, "{step}: {answer:#}");
            }
        };
        agree(round, "at the start").await;
        for (step, edits) in CPP.steps {
            bench.edit(edits);
            agree(round, step).await;
        }
        bench.restore();
        agree(round, "as it was").await;

        let questions = [json!({"path": user}), json!({})];
        for (edits, expected) in [(CPP.broken, vec![format!("{user}:3")]), (&[], Vec::new())] {
            bench.edit(edits);
            if edits.is_empty() {
                bench.restore();
            }
            for number in 0..2 {
                let args = questions[(round + number) % 2].clone();
                let answer = bench.ask("diagnostics", args).await;
                let mut found = items(&answer).to_vec();
                found.retain(|item| item["severity"] == "error");
                let expected = expected.iter().cloned().collect();
                assert_eq!(places(&found), expected, "{answer:#}");
                assert_eq!(answer["complete"], false, "{answer:#}");
            }
        }
        // Each question left the content as it was, although this is new.
        assert!(bench.root.join(".cache/clangd").is_dir());
        bench.end().await;
    }
}

/// A directory of that name that `go mod vendor` did not make is the project's, but the server
/// does not search it. What no build takes is not checked with the rest.
#[tokio::test]
#[ignore = "needs gopls"]
async fn real_gopls_names_a_vendor_directory_of_the_project() {
    let user = "package vendor\n\nimport \"example.com/m/a\"\n\nvar V = a.Shout(\"v\")\n";
    let broken = "package x\n\nvar X int = \"\"\n";
    let apart = ["_old/x.go", ".made/x.go", "a/testdata/x.go"];
    let mut files = vec![
        ("go.mod", "module example.com/m\n\ngo 1.21\n"),
        (
            "a/a.go",
            "package a\n\nfunc Shout(text string) string { return text }\n",
        ),
        ("internal/vendor/v.go", user),
    ];
    files.extend(apart.map(|path| (path, broken)));
    let bench = with(&GO, &files).await;
    let answer = bench.ask("references", at("a/a.go", 3, "Shout")).await;
    assert_eq!(also_in(&answer), ["internal/vendor/v.go"], "{answer:#}");
    assert_eq!(answer["complete"], false, "{answer:#}");
    let note = answer["note"].as_str().unwrap();
    assert!(note.contains("left out internal/vendor/v.go"), "{note}");

    let answer = bench.ask("diagnostics", json!({})).await;
    assert_eq!(answer["diagnostics"], json!([]), "{answer:#}");
    for path in apart {
        let answer = bench.ask("diagnostics", json!({"path": path})).await;
        let expected = [format!("{path}:3")].into();
        assert_eq!(places(items(&answer)), expected, "{answer:#}");
    }
    bench.end().await;
}

/// A crash of the compiler leaves nothing in the project.
#[tokio::test]
#[ignore = "needs rust-analyzer"]
async fn real_rust_analyzer_works_with_a_compiler_that_crashes() {
    // Where it finds an error.
    let env = |_: &Path| json!({"RUSTC_BOOTSTRAP": "1", "RUSTFLAGS": "-Ztreat-err-as-bug"});
    let bench = Bench::with_env(&RUST, &[""], env).await;
    write(
        &bench.root.join("b/src/lib.rs"),
        "pub fn b() -> u8 { \"\" }\n",
    );
    let answer = bench.ask("diagnostics", json!({})).await;
    let wrong = "b/src/lib.rs:1".to_owned();
    assert_eq!(places(items(&answer)), [wrong].into(), "{answer:#}");
    let entries = std::fs::read_dir(&bench.root).unwrap();
    let left = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let left: Vec<String> = left.filter(|name| name.starts_with("rustc-ice")).collect();
    assert_eq!(left, [""; 0]);
    bench.end().await;
}
