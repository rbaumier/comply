//! E2E tests for `comply lsp`: the server lints an opened buffer the way a
//! CLI run from the workspace root lints the file. Each server runs from a
//! cwd that is not the workspace, as an editor may spawn it.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

/// Upper bound for one server reply; a lint takes well under a second.
const REPLY_WAIT: Duration = Duration::from_secs(60);

/// `items.push(1)` fires `no-mutating-methods` on line 2.
const MUTATION: &str =
    "export function add(items: number[]): number[] {\n  items.push(1);\n  return items;\n}\n";

struct LspServer {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    /// `window/logMessage` texts received so far.
    logs: Vec<String>,
}

impl LspServer {
    /// Start `comply lsp` from a scratch cwd and initialize it on `workspace`.
    fn start(workspace: &Path) -> (Self, TempDir) {
        let cwd = TempDir::new().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_comply"))
            .arg("lsp")
            .current_dir(cwd.path())
            .env("HOME", env!("CARGO_TARGET_TMPDIR"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn comply lsp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Some(message) = read_frame(&mut reader) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            messages,
            logs: Vec::new(),
        };
        let workspace_uri = file_uri(workspace);
        server.send(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "capabilities": {},
                "workspaceFolders": [{ "uri": workspace_uri, "name": "w" }],
            },
        }));
        server.wait_for(|m| m["id"] == json!(1));
        server.send(&json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
        (server, cwd)
    }

    fn send(&mut self, message: &Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn wait_for(&mut self, mut is_wanted: impl FnMut(&Value) -> bool) -> Value {
        loop {
            let message = self
                .messages
                .recv_timeout(REPLY_WAIT)
                .expect("comply lsp replied in time");
            if message["method"] == "window/logMessage" {
                self.logs
                    .push(message["params"]["message"].as_str().unwrap().to_string());
            }
            if is_wanted(&message) {
                return message;
            }
        }
    }

    /// Open `path` with `text` and return the rule ids published for it.
    fn open(&mut self, path: &Path, text: &str) -> Vec<String> {
        let uri = file_uri(path);
        self.send(&json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": {
                "uri": uri, "languageId": "typescript", "version": 1, "text": text,
            }},
        }));
        let published = self.wait_for(|m| {
            m["method"] == "textDocument/publishDiagnostics" && m["params"]["uri"] == json!(uri)
        });
        published["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["code"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for LspServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_frame(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length: ") {
            length = value.parse::<usize>().ok();
        }
    }
    let mut body = vec![0; length?];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn file_uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// A workspace dir at `root/rel` holding `files`, canonicalized so the
/// URIs the test sends spell the same path the server's cwd resolves to.
fn workspace(root: &Path, rel: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = root.join(rel);
    for (name, content) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    dir.canonicalize().unwrap()
}

/// The rule ids a CLI run from `dir` reports for `file` (relative to `dir`).
fn cli_rule_ids(dir: &Path, file: &str) -> Vec<String> {
    let output = common::comply()
        .current_dir(dir)
        .arg("--json")
        .output()
        .unwrap();
    let diagnostics: Vec<Value> = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&output.stderr)));
    let wanted = Path::new(".").join(file);
    diagnostics
        .iter()
        .filter(|d| Path::new(d["path"].as_str().unwrap()) == wanted)
        .map(|d| d["ruleId"].as_str().unwrap().to_string())
        .collect()
}

fn has(ids: &[String], rule: &str) -> bool {
    ids.iter().any(|id| id == rule)
}

#[test]
fn comply_ignore_comment_suppresses_the_rule() {
    let root = TempDir::new().unwrap();
    let suppressed = MUTATION.replace(
        "  items.push(1);",
        "  // comply-ignore: no-mutating-methods — fixture\n  items.push(1);",
    );
    let ws = workspace(root.path(), "ws", &[("src/a.ts", MUTATION), ("src/b.ts", &suppressed)]);
    let (mut server, _cwd) = LspServer::start(&ws);

    assert!(has(&server.open(&ws.join("src/a.ts"), MUTATION), "no-mutating-methods"));
    assert!(!has(&server.open(&ws.join("src/b.ts"), &suppressed), "no-mutating-methods"));
}

#[test]
fn override_glob_matches_when_the_server_cwd_is_elsewhere() {
    let root = TempDir::new().unwrap();
    let config = "[overrides.\"src/x.ts\"]\ndisable = [\"no-mutating-methods\"]\n";
    let ws = workspace(
        root.path(),
        "ws",
        &[("comply.toml", config), ("src/x.ts", MUTATION), ("src/y.ts", MUTATION)],
    );
    let (mut server, _cwd) = LspServer::start(&ws);

    assert!(!has(&server.open(&ws.join("src/x.ts"), MUTATION), "no-mutating-methods"));
    assert!(has(&server.open(&ws.join("src/y.ts"), MUTATION), "no-mutating-methods"));
    assert!(
        server.logs.iter().any(|l| l.starts_with("comply: loaded config")),
        "{:?}",
        server.logs
    );
    assert!(
        !server.logs.iter().any(|l| l.contains("config load failed")),
        "{:?}",
        server.logs
    );
}

const ZOD_SOURCE: &str =
    "import { z } from \"zod\";\n\nexport const Name = z.string().min(1);\n";
const ZOD_PACKAGE: &str = r#"{ "name": "w", "dependencies": { "zod": "^3.23.0" } }"#;

#[test]
fn framework_rules_follow_the_workspace_package_json() {
    let root = TempDir::new().unwrap();
    let with_zod = workspace(
        root.path(),
        "with",
        &[("package.json", ZOD_PACKAGE), ("src/a.ts", ZOD_SOURCE)],
    );
    let without_zod = workspace(
        root.path(),
        "without",
        &[("package.json", r#"{ "name": "w" }"#), ("src/a.ts", ZOD_SOURCE)],
    );

    let (mut server, _cwd) = LspServer::start(&with_zod);
    assert!(has(&server.open(&with_zod.join("src/a.ts"), ZOD_SOURCE), "zod-trim-before-min"));
    let (mut server, _cwd) = LspServer::start(&without_zod);
    assert!(!has(&server.open(&without_zod.join("src/a.ts"), ZOD_SOURCE), "zod-trim-before-min"));
}

#[test]
fn project_root_does_not_climb_above_the_workspace() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("package.json"), ZOD_PACKAGE).unwrap();
    let inner = workspace(root.path(), "inner", &[("a.ts", ZOD_SOURCE)]);
    let (mut server, _cwd) = LspServer::start(&inner);

    let lsp = server.open(&inner.join("a.ts"), ZOD_SOURCE);

    assert!(!has(&lsp, "zod-trim-before-min"), "{lsp:?}");
    assert!(!has(&cli_rule_ids(&inner, "a.ts"), "zod-trim-before-min"));
}

const IMG: &str = "export function Logo() {\n  return <img src=\"/logo.png\" />;\n}\n";

#[test]
fn directories_above_the_workspace_do_not_make_it_test_code() {
    let root = TempDir::new().unwrap();
    let ws = workspace(root.path(), "tests/ws", &[("src/a.tsx", IMG)]);
    let (mut server, _cwd) = LspServer::start(&ws);

    let lsp = server.open(&ws.join("src/a.tsx"), IMG);

    assert!(has(&cli_rule_ids(&ws, "src/a.tsx"), "a11y-alt-text"));
    assert!(has(&lsp, "a11y-alt-text"), "{lsp:?}");
}
