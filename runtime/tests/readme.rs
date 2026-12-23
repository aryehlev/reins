//! What `runtime/README.md` and `docs/reference/runtime.md` say, held against the runtime: the two
//! shell sessions of the README are played line by line against the binary and answer as shown; the
//! run configurations start (or are refused with the error the reference shows); every settings
//! example loads; and every flag and setting is in the tables of the reference, with the default
//! and the bounds that the code has.

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use reins_protocol::config::RunConfig;
use reins_protocol::host::StartParams;
use reins_runtime::settings::USAGE;
use reins_runtime::Settings;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const README: &str = include_str!("../README.md");
const WAIT: Duration = Duration::from_secs(30);

fn reference() -> String {
    let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/reference/runtime.md");
    std::fs::read_to_string(page).unwrap().replace("\r\n", "\n")
}

/// The code blocks of `page` that start with `fence`, like "```json".
fn blocks(page: &str, fence: &str) -> Vec<String> {
    let page = page.replace("\r\n", "\n");
    let mut found = Vec::new();
    let mut block: Option<(bool, String)> = None;
    for line in page.lines() {
        match (&mut block, line.starts_with("```")) {
            (None, true) => block = Some((line == fence, String::new())),
            (Some(_), true) => {
                if let Some((true, text)) = block.take() {
                    found.push(text);
                }
            }
            (Some((_, text)), false) => {
                text.push_str(line);
                text.push('\n');
            }
            (None, false) => {}
        }
    }
    found
}

/// The one shell block of the README that holds `text`.
fn session(text: &str) -> String {
    let mut found = blocks(README, "```sh");
    found.retain(|block| block.contains(text));
    assert_eq!(found.len(), 1, "one session with {text:?}");
    found.remove(0)
}

/// Write the files a session makes with `cat > NAME <<'EOF'` into `dir`.
fn write_files(session: &str, dir: &Path) {
    let mut lines = session.lines();
    let mut written = 0;
    while let Some(line) = lines.next() {
        if let Some(name) = line
            .strip_prefix("cat > ")
            .and_then(|rest| rest.strip_suffix(" <<'EOF'"))
        {
            let text: Vec<&str> = lines.by_ref().take_while(|line| *line != "EOF").collect();
            std::fs::write(dir.join(name), text.join("\n") + "\n").unwrap();
            written += 1;
        }
    }
    assert!(written > 0, "the session writes files");
}

/// What the `echo` commands of a session print: their quoted words, joined by spaces.
fn echoed(session: &str, dir: &Path) -> Vec<Value> {
    const FILE: &str = "\"$(tr -d '\\n' < ";
    session
        .replace("\\\n", " ")
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("echo "))
        .map(|words| {
            let mut words = words.trim();
            let mut printed = Vec::new();
            while !words.is_empty() {
                let (word, rest) = if let Some(rest) = words.strip_prefix(FILE) {
                    let (name, rest) = rest.split_once(")\"").unwrap();
                    let text = std::fs::read_to_string(dir.join(name)).unwrap();
                    (text.replace('\n', ""), rest)
                } else {
                    let rest = words.strip_prefix('\'').expect("a word in single quotes");
                    let (word, rest) = rest.split_once('\'').unwrap();
                    (word.to_owned(), rest)
                };
                printed.push(word);
                words = rest.trim_start();
            }
            serde_json::from_str(&printed.join(" ")).expect("a JSON message")
        })
        .collect()
}

/// The arguments of the one command line of `session` that starts with `reins-runtime`.
fn runtime_arguments(session: &str) -> Vec<String> {
    let line = session
        .lines()
        .find_map(|line| {
            line.trim_start_matches("} | ")
                .strip_prefix("reins-runtime ")
        })
        .expect("the session starts the runtime");
    line.trim_end_matches(" &")
        .split(' ')
        .map(str::to_owned)
        .collect()
}

/// `value` without the member that differs from run to run.
fn without_elapsed(mut value: Value) -> Value {
    let elapsed = value
        .pointer_mut("/usage")
        .and_then(Value::as_object_mut)
        .and_then(|usage| usage.remove("elapsed_ms"));
    assert!(elapsed.is_some_and(|elapsed| elapsed.is_u64()));
    value
}

/// The result of the run `demo` that the README shows.
fn shown_reply() -> Value {
    let shown: Vec<Value> = json_blocks(README)
        .into_iter()
        .filter(|block| block.get("id").is_some())
        .collect();
    assert_eq!(shown.len(), 1);
    shown[0].clone()
}

fn json_blocks(page: &str) -> Vec<Value> {
    blocks(page, "```json")
        .iter()
        .map(|block| serde_json::from_str(block).unwrap_or_else(|error| panic!("{error}: {block}")))
        .collect()
}

struct Runtime {
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
}

impl Runtime {
    fn spawn(dir: &Path, arguments: &[String], environment: &[(&str, &str)]) -> Runtime {
        let mut child = Command::new(env!("CARGO_BIN_EXE_reins-runtime"))
            .args(arguments)
            .envs(environment.iter().copied())
            // Its own temporary directory goes away with `dir`, also when it is killed.
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, dir)))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Runtime {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()).lines(),
            _child: child,
        }
    }

    /// Send a request and read its reply. Nothing is subscribed or provided here, so the next line
    /// is the reply.
    async fn ask(&mut self, request: &Value) -> Value {
        self.stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();
        let line = tokio::time::timeout(WAIT, self.stdout.next_line())
            .await
            .expect("a reply")
            .unwrap()
            .expect("the output is open");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], request["id"], "{reply}");
        reply
    }

    async fn request(&mut self, id: &str, op: &str, params: Value) -> Value {
        self.ask(&json!({"v": 1, "id": id, "op": op, "params": params}))
            .await
    }
}

#[tokio::test]
async fn the_first_session_of_the_readme_answers_as_shown() {
    let dir = tempfile::tempdir().unwrap();
    let session = session("| reins-runtime");
    write_files(&session, dir.path());
    let requests = echoed(&session, dir.path());
    let ops: Vec<&str> = requests.iter().filter_map(|r| r["op"].as_str()).collect();
    assert_eq!(ops, ["hello", "start", "result"]);

    let mut runtime = Runtime::spawn(dir.path(), &runtime_arguments(&session), &[]);
    let hello = runtime.ask(&requests[0]).await;
    assert_eq!(hello["result"]["protocol"], 1, "{hello}");
    let start = runtime.ask(&requests[1]).await;
    assert_eq!(start["result"]["status"], "running", "{start}");
    // The session sleeps here; the test waits for the run.
    let waited = runtime
        .request("wait", "result", json!({"run": "demo", "wait_ms": 20_000}))
        .await;
    assert_eq!(waited["result"]["status"], "completed", "{waited}");
    let result = runtime.ask(&requests[2]).await;
    let shown = shown_reply();
    assert_eq!(shown["id"], result["id"]);
    assert_eq!(
        without_elapsed(result["result"].clone()),
        without_elapsed(shown["result"].clone())
    );
}

#[tokio::test]
async fn the_http_session_of_the_readme_answers_as_shown() {
    let dir = tempfile::tempdir().unwrap();
    write_files(&session("| reins-runtime"), dir.path());
    let session = session("curl");
    write_files(&session, dir.path());
    // `openssl rand -hex 32` in the session.
    let token = support::http::fake_token("readme");
    std::fs::write(dir.path().join("ci.token"), format!("{token}\n")).unwrap();

    let mut arguments = runtime_arguments(&session);
    arguments.extend(["--http", "127.0.0.1:0", "--http-address-file", "address"].map(String::from));
    let _runtime = Runtime::spawn(dir.path(), &arguments, &[]);
    let mut address = None;
    for _ in 0..400 {
        if let Ok(text) = std::fs::read_to_string(dir.path().join("address")) {
            address = text.trim().parse().ok();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let address = address.expect("the runtime listens");

    let mut replies = Vec::new();
    for command in session.replace("\\\n", " ").lines() {
        let Some(words) = command.strip_prefix("curl -s ") else {
            continue;
        };
        assert!(words.contains("-H \"Authorization: Bearer $(cat ci.token)\""));
        let authorization = format!("Bearer {token}");
        let mut headers = vec![("Authorization", authorization.as_str())];
        let (_, target) = words.split_once("http://127.0.0.1:8411").unwrap();
        let target = target.trim_end_matches('\'');
        let body = words.split_once("-d @").map(|(_, rest)| {
            let (name, _) = rest.split_once(' ').unwrap();
            std::fs::read(dir.path().join(name)).unwrap()
        });
        if words.contains("-H 'Content-Type: application/json'") {
            headers.push(("Content-Type", "application/json"));
        }
        let method = if body.is_some() { "POST" } else { "GET" };
        let reply = support::http::send(address, method, target, &headers, body.as_deref()).await;
        assert_eq!(reply.status, 200, "{method} {target}: {reply:?}");
        replies.push(reply.json());
    }
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["status"], "running");
    assert_eq!(
        without_elapsed(replies[1].clone()),
        without_elapsed(shown_reply()["result"].clone())
    );
}

/// The runs of "Give it a model" start, with a model endpoint that nobody listens on; the one that
/// names an endpoint of its own only with the flag of the README, and otherwise fails with the
/// error of the reference.
#[tokio::test]
async fn the_runs_with_a_live_model_start_as_the_readme_says() {
    const NOWHERE: &str = "http://127.0.0.1:1/v1";
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = \"fix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(project.join("src/lib.rs"), "").unwrap();

    let shown = json_blocks(README);
    let mut start = shown
        .iter()
        .find(|block| block.get("run").is_some())
        .unwrap()
        .clone();
    start["task"]["workspace"]["root"] = json!(project);
    let models = shown
        .iter()
        .find(|block| block.get("coder").is_some())
        .unwrap();
    let endpoint = models["coder"]["options"]["base_url"].as_str().unwrap();
    let mut other = start.clone();
    other["run"] = json!("fix-2");
    other["config"]["models"] = models.clone();
    other["config"]["models"]["coder"]["options"]["base_url"] = json!(NOWHERE);

    let flags: Vec<String> = runtime_arguments(&session("--allow-endpoint-key"))
        .iter()
        .map(|argument| argument.replace(endpoint, NOWHERE))
        .collect();
    assert!(flags[1].ends_with(NOWHERE), "{flags:?}");
    let environment = [
        ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1"),
        ("ANTHROPIC_API_KEY", "fake-test-key"),
        ("LLM_KEY", "fake-test-key"),
    ];
    let hello = json!({"protocol": {"min": 1, "max": 1}, "capabilities": ["model", "finish"],
        "host": {"name": "test", "version": "0"}});

    let mut runtime = Runtime::spawn(dir.path(), &flags, &environment);
    runtime.request("a", "hello", hello.clone()).await;
    for start in [&start, &other] {
        let reply = runtime.request("b", "start", start.clone()).await;
        assert_eq!(reply["result"]["status"], "running", "{reply}");
        let cancel = json!({"run": start["run"], "reason": "the test is over"});
        runtime.request("c", "cancel", cancel).await;
    }

    let mut runtime = Runtime::spawn(dir.path(), &[], &environment);
    runtime.request("a", "hello", hello).await;
    let refused = runtime.request("b", "start", other).await;
    let shown = json_blocks(&reference())
        .into_iter()
        .find(|block| block.get("code").is_some())
        .unwrap();
    assert_eq!(refused["error"], shown);
}

/// Load `settings`, checked where the platform can enforce the limits in the examples.
fn load(settings: &Value) -> Result<Settings, String> {
    if cfg!(windows) {
        return serde_json::from_value(settings.clone()).map_err(|error| error.to_string());
    }
    Settings::from_json(&settings.to_string())
}

#[test]
fn the_json_examples_are_what_they_are_shown_as() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = 0;
    for block in json_blocks(README)
        .into_iter()
        .chain(json_blocks(&reference()))
    {
        // Without a policy a run may call none of its tools.
        let config = block.get("config").unwrap_or(&block);
        if config.get("tools").is_some_and(Value::is_array) {
            assert!(config.get("policy").is_some(), "{config}");
        }
        if block.get("version").is_some() {
            serde_json::from_value::<RunConfig>(block).unwrap();
        } else if block.get("run").is_some() {
            serde_json::from_value::<StartParams>(block).unwrap();
        } else if block.get("key").is_some() {
            let file = dir.path().join("replay.jsonl");
            std::fs::write(&file, format!("{block}\n")).unwrap();
            reins_models::ReplayProvider::from_file(&file).unwrap();
        } else if ["id", "code", "coder"]
            .iter()
            .all(|member| block.get(member).is_none())
        {
            load(&block).unwrap_or_else(|error| panic!("{error}: {block}"));
            settings += 1;
        }
    }
    assert_eq!(
        settings, 4,
        "the README has three settings files, the reference one"
    );
}

/// The rows of the tables between the headings `from` and `to`, as cells.
fn rows(page: &str, from: &str, to: &str) -> Vec<Vec<String>> {
    let (_, section) = page.split_once(&format!("\n{from}\n")).unwrap();
    let (section, _) = section.split_once(&format!("\n{to}\n")).unwrap();
    section
        .lines()
        .filter(|line| line.starts_with("| ") && !line.starts_with("| --"))
        .map(|line| {
            line.trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_owned())
                .collect()
        })
        .collect()
}

/// What stands between the first two backticks of `cell`.
fn code(cell: &str) -> Option<&str> {
    let (_, rest) = cell.split_once('`')?;
    rest.split_once('`').map(|(code, _)| code)
}

#[test]
fn every_flag_is_in_the_reference() {
    let flags = |text: &str| -> BTreeSet<String> {
        text.split(|c: char| !(c.is_ascii_lowercase() || c == '-'))
            .filter(|word| word.starts_with("--") && word.len() > 2)
            .map(str::to_owned)
            .collect()
    };
    let (syntax, _) = USAGE.split_once("\n\n").unwrap();
    let known = flags(syntax);
    assert!(known.len() > 12, "{known:?}");
    let page = reference();
    let table: String = rows(&page, "### Flags", "### Exit status")
        .iter()
        .map(|row| row[0].clone() + "\n")
        .collect();
    assert_eq!(flags(&table), known);
    let shown = blocks(&page, "```text");
    let words =
        |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_owned).collect() };
    assert_eq!(
        words(&shown[0]),
        words(syntax.strip_prefix("usage:").unwrap())
    );
}

/// `value` at the dotted `path`, over a copy of `base`.
fn with(base: &Value, path: &str, value: Value) -> Value {
    let mut settings = base.clone();
    let mut place = &mut settings;
    for name in path.split('.') {
        place = place
            .as_object_mut()
            .unwrap()
            .entry(name)
            .or_insert_with(|| Value::Object(Map::new()));
    }
    *place = value;
    settings
}

/// The least and the greatest value of the type cell of a setting, as far as it bounds it.
fn bounds(cell: &str) -> (Option<u64>, Option<u64>) {
    let number = |text: &str| text.parse::<u64>().ok();
    if let Some((least, greatest)) = cell.split_once("..") {
        return (number(least), number(greatest));
    }
    if cell == "> 0" {
        return (Some(1), None);
    }
    (cell.strip_prefix("≥ ").and_then(number), None)
}

/// Every setting is in the reference. Leaving one out is the same as giving it the default of its
/// row, and the bounds of its row are those of the code: both ends are accepted, one step beyond is
/// not.
#[test]
fn the_settings_tables_say_what_the_code_does() {
    let page = reference();
    let base = json!({
        "mcp": {"servers": {"s": {"command": ["server"]}}},
        "lsp": {"servers": {"l": {"preset": "gopls"}}},
        "http": {"principals": {"p": {"tokens": [{"file": "p.token"}]}}},
    });
    let mut documented = BTreeSet::new();
    let (mut defaults, mut ranges) = (0, 0);
    let mut rows = rows(&page, "### Process and storage", "### HTTP limits");
    for mut row in self::rows(&page, "### HTTP limits", "### Children") {
        let least = if row[0].ends_with('*') {
            "≥ 16"
        } else {
            "> 0"
        };
        let name = format!("`http.limits.{}`", code(&row[0]).unwrap_or_default());
        row.splice(0..1, [name, least.to_owned()]);
        rows.push(row);
    }
    rows.extend(self::rows(
        &page,
        "### Children",
        "## Model endpoints and keys",
    ));
    for row in self::rows(&page, "### Resource limits", "### Credentials") {
        let member = code(&row[0]).unwrap_or_default().to_owned();
        documented.insert(member.clone());
        if cfg!(target_os = "linux") && !member.is_empty() {
            for owner in ["tools", "workers"] {
                let name = format!("`{owner}.limits.{member}`");
                rows.push(vec![name, row[1].clone(), String::new(), row[2].clone()]);
            }
        }
    }
    for row in &rows {
        let Some(name) = code(&row[0]) else {
            assert!(row[0] == "Setting", "{row:?}");
            continue;
        };
        if name == "http.limits." {
            continue;
        }
        let path = name
            .strip_prefix("S.")
            .map(|rest| format!("mcp.servers.s.{rest}"))
            .or(name
                .strip_prefix("L.")
                .map(|rest| format!("lsp.servers.l.{rest}")))
            .or(name
                .strip_prefix("P.")
                .map(|rest| format!("http.principals.p.{rest}")))
            .unwrap_or(name.to_owned());
        documented.extend(path.split('.').map(str::to_owned));
        // One decide request may carry both, so the two are bounded together.
        let base = if path == "controllers.run_info_bytes" {
            with(&base, "children.join_bytes", json!(65_536))
        } else {
            base.clone()
        };
        let absent = Settings::from_json(&base.to_string()).unwrap();
        let default = match row[2].parse::<u64>() {
            Ok(number) => Some(json!(number)),
            Err(_) => code(&row[2]).map(|text| {
                serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
            }),
        };
        // The first three are kept as "not given", and the engine and the MCP client know the
        // default; the servers and principals of `base` are not the default.
        const NOT_COMPARED: [&str; 6] = [
            "lease_ms",
            "mcp.servers.s.idempotent",
            "mcp.servers.s.input_rounds",
            "mcp.servers",
            "lsp.servers",
            "http.principals",
        ];
        let compared = !NOT_COMPARED.contains(&path.as_str());
        if let (Some(default), true) = (default, compared) {
            let explicit = Settings::from_json(&with(&base, &path, default.clone()).to_string())
                .unwrap_or_else(|error| panic!("{path} {default}: {error}"));
            assert_eq!(explicit, absent, "{path} is {default} by default");
            defaults += 1;
        }
        let (least, greatest) = bounds(&row[1]);
        for (value, accepted) in [
            (least, true),
            (greatest, true),
            (least.and_then(|least| least.checked_sub(1)), false),
            (greatest.map(|greatest| greatest + 1), false),
        ] {
            let Some(value) = value else { continue };
            let loaded = Settings::from_json(&with(&base, &path, json!(value)).to_string());
            assert_eq!(loaded.is_ok(), accepted, "{path} {value}: {loaded:?}");
            ranges += 1;
        }
    }
    assert!(
        defaults > 60 && ranges > 150,
        "{defaults} defaults, {ranges} bounds"
    );
    let engine = reins_core::engine::DEFAULT_LEASE_MS.to_string();
    let lease = rows.iter().find(|row| row[0] == "`lease_ms`").unwrap();
    assert_eq!(lease[2], engine);
    let rounds = rows
        .iter()
        .find(|row| row[0] == "`S.input_rounds`")
        .unwrap();
    assert_eq!(rounds[2], reins_mcp::DEFAULT_INPUT_ROUNDS.to_string());

    // Every member the settings have, by the names in their debug form.
    let cors = with(
        &base,
        "http.cors.origins",
        json!(["https://console.example"]),
    );
    let settings = Settings::from_json(&cors.to_string()).unwrap();
    let missing: Vec<String> = format!("{settings:#?}")
        .lines()
        .filter_map(|line| {
            line.trim_start()
                .split_once(": ")
                .map(|(name, _)| name.to_owned())
        })
        .filter(|name| name.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
        .filter(|name| !documented.contains(name))
        .collect();
    assert!(missing.is_empty(), "not in the reference: {missing:?}");
}

/// The program of "Embedding in Rust" is the example of the crate's documentation, which is
/// compiled as a doctest.
#[test]
fn the_rust_program_of_the_reference_is_the_example_of_the_crate() {
    let documentation: String = include_str!("../src/lib.rs")
        .lines()
        .take_while(|line| line.starts_with("//!"))
        .map(|line| {
            let line = line.trim_start_matches("//!");
            line.strip_prefix(' ').unwrap_or(line).to_owned() + "\n"
        })
        .collect();
    let programs = blocks(&reference(), "```rust");
    assert_eq!(programs.len(), 1);
    assert_eq!(blocks(&documentation, "```no_run"), programs);
}
