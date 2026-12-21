//! The Streamable HTTP MCP fixture server of reins-mcp (`adapters/mcp/tests/fixtures/
//! http_server.py`), started on 127.0.0.1 with a port the system picks and killed (by its PID)
//! when dropped.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

pub struct McpHttpServer {
    child: Child,
    pub port: u16,
    pub dir: TempDir,
}

impl Drop for McpHttpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("adapters/mcp/tests/fixtures/http_server.py")
}

fn read_port(path: &Path) -> Option<u16> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

impl McpHttpServer {
    /// The server, with the bearer token in `token_file` when given.
    pub fn start(token_file: Option<&Path>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port_file = dir.path().join("port");
        let mut command = Command::new("python3");
        command
            .arg("-I")
            .arg(fixture())
            .arg("--port-file")
            .arg(&port_file)
            .arg("--record")
            .arg(dir.path())
            .stdin(Stdio::null());
        if let Some(token_file) = token_file {
            command.arg("--token-file").arg(token_file);
        }
        let child = command.spawn().unwrap();
        let mut server = Self {
            child,
            port: 0,
            dir,
        };
        for _ in 0..1000 {
            if let Some(port) = read_port(&port_file) {
                server.port = port;
                return server;
            }
            if let Ok(Some(status)) = server.child.try_wait() {
                panic!("the MCP HTTP fixture exited with {status}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the MCP HTTP fixture did not start within ten seconds");
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    /// What the server recorded (Authorization as "present" or "absent").
    pub fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("events.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}
