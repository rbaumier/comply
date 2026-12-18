use super::*;

use futures::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tower::{Service, ServiceExt};
use tower_lsp::jsonrpc::Request;

/// A buffer containing this marker makes `lint_text` panic.
pub(super) const PANIC_MARKER: &str = "__comply_lsp_test_panic__";

/// `items.push(1)` fires `RULE` on line 2; `CLEAN` fires nothing.
const VIOLATION: &str =
    "export function add(items: number[]): number[] {\n  items.push(1);\n  return items;\n}\n";
const CLEAN: &str = "export const answer = 1;\n";
const RULE: &str = "no-mutating-methods";

#[test]
fn comply_diag_maps_to_one_indexed_lsp_position() {
    let d = ComplyDiagnostic {
        path: std::sync::Arc::from(std::path::Path::new("/tmp/x.ts")),
        line: 10,
        column: 5,
        rule_id: "no-throw".into(),
        message: "uses throw".into(),
        severity: Severity::Error,
        span: None,
    };
    let lsp = comply_to_lsp_diagnostic(&d);
    assert_eq!(lsp.range.start.line, 9);
    assert_eq!(lsp.range.start.character, 4);
    assert_eq!(lsp.severity, Some(DiagnosticSeverity::ERROR));
}

#[test]
fn line_zero_does_not_underflow() {
    let d = ComplyDiagnostic {
        path: std::sync::Arc::from(std::path::Path::new("/tmp/x.ts")),
        line: 0,
        column: 0,
        rule_id: "x".into(),
        message: "y".into(),
        severity: Severity::Error,
        span: None,
    };
    let lsp = comply_to_lsp_diagnostic(&d);
    assert_eq!(lsp.range.start.line, 0);
    assert_eq!(lsp.range.start.character, 0);
}

#[test]
fn non_file_scheme_returns_none() {
    let url = Url::parse("untitled:Untitled-1").unwrap();
    assert!(uri_to_path(&url).is_none());
}

#[test]
fn workspace_relative_relativizes_under_anchor() {
    let anchor = Some(Path::new("/w"));
    assert_eq!(
        workspace_relative(Path::new("/w/src/a.ts"), anchor),
        Some(PathBuf::from("./src/a.ts"))
    );
    assert_eq!(workspace_relative(Path::new("/elsewhere/a.ts"), anchor), None);
    assert_eq!(workspace_relative(Path::new("/w/src/a.ts"), None), None);
}

fn uri(name: &str) -> Url {
    Url::parse(&format!("file:///w/{name}")).unwrap()
}

#[test]
fn a_newer_change_supersedes_the_previous_generation() {
    let mut table = DocTable::default();
    let opened = table.open(uri("a.ts"), 1, "a".into());
    let changed = table.change(uri("a.ts"), 2, "b".into()).unwrap();

    assert!(table.current(&uri("a.ts"), opened).is_none());
    let (text, version) = table.current(&uri("a.ts"), changed).unwrap();
    assert_eq!((&*text, version), ("b", 2));
}

#[test]
fn close_makes_every_generation_stale() {
    let mut table = DocTable::default();
    let opened = table.open(uri("a.ts"), 1, "a".into());
    let changed = table.change(uri("a.ts"), 2, "b".into()).unwrap();
    table.close(&uri("a.ts"));

    assert!(!table.is_open(&uri("a.ts")));
    assert!(table.current(&uri("a.ts"), opened).is_none());
    assert!(table.current(&uri("a.ts"), changed).is_none());
}

#[test]
fn reopen_never_reuses_a_generation_of_the_closed_incarnation() {
    let mut table = DocTable::default();
    let old = [
        table.open(uri("a.ts"), 1, "a".into()),
        table.change(uri("a.ts"), 2, "b".into()).unwrap(),
    ];
    table.close(&uri("a.ts"));
    let reopened = table.open(uri("a.ts"), 1, "c".into());

    assert!(!old.contains(&reopened));
    assert!(old.iter().all(|&g| table.current(&uri("a.ts"), g).is_none()));
}

#[test]
fn an_out_of_order_change_is_ignored() {
    let mut table = DocTable::default();
    table.open(uri("a.ts"), 1, "a".into());
    let latest = table.change(uri("a.ts"), 3, "c".into()).unwrap();

    assert_eq!(table.change(uri("a.ts"), 2, "b".into()), None);
    assert_eq!(table.change(uri("a.ts"), 3, "c again".into()), None);
    let (text, version) = table.current(&uri("a.ts"), latest).unwrap();
    assert_eq!((&*text, version), ("c", 3));
}

/// An in-process server driven through `LspService`. The workspace folder
/// does not exist, so `initialize` never moves the test process's cwd and
/// the document is linted with an absolute path and default config.
struct Harness {
    service: LspService<Backend>,
    /// Server-to-client messages. A task drains the `ClientSocket` into it
    /// so a handler that logs never blocks on the socket's bounded buffer.
    received: mpsc::UnboundedReceiver<Request>,
    uri: Url,
    _dir: TempDir,
}

impl Harness {
    async fn start() -> Self {
        let (service, mut socket) = LspService::new(Backend::new);
        let (forward, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(message) = socket.next().await {
                if forward.send(message).is_err() {
                    break;
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let workspace = Url::from_file_path(dir.path().join("missing")).unwrap();
        let uri = Url::from_file_path(dir.path().join("src/a.ts")).unwrap();
        let mut harness = Self {
            service,
            received,
            uri,
            _dir: dir,
        };
        let initialize = Request::build("initialize")
            .params(json!({
                "capabilities": {},
                "workspaceFolders": [{ "uri": workspace, "name": "w" }],
            }))
            .id(1)
            .finish();
        harness.send(initialize).await;
        harness.notify("initialized", json!({})).await;
        harness
    }

    async fn send(&mut self, request: Request) {
        self.service
            .ready()
            .await
            .unwrap()
            .call(request)
            .await
            .unwrap();
    }

    async fn notify(&mut self, method: &'static str, params: Value) {
        self.send(Request::build(method).params(params).finish()).await;
    }

    async fn open(&mut self, version: i32, text: &str) {
        let document = json!({
            "uri": self.uri, "languageId": "typescript", "version": version, "text": text,
        });
        self.notify("textDocument/didOpen", json!({ "textDocument": document }))
            .await;
    }

    async fn change(&mut self, version: i32, text: &str) {
        let params = json!({
            "textDocument": { "uri": self.uri, "version": version },
            "contentChanges": [{ "text": text }],
        });
        self.notify("textDocument/didChange", params).await;
    }

    async fn close(&mut self) {
        let params = json!({ "textDocument": { "uri": self.uri } });
        self.notify("textDocument/didClose", params).await;
    }

    /// Let every pending debounce and lint run to completion, then return
    /// the server-to-client messages they produced, skipping the startup
    /// log lines.
    async fn settle(&mut self) -> Vec<Request> {
        let mut messages = Vec::new();
        loop {
            // The paused clock jumps past every debounce once the runtime
            // is idle, including while a blocking lint thread runs.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let mut has_drained = false;
            while let Ok(message) = self.received.try_recv() {
                has_drained = true;
                messages.push(message);
            }
            if !has_drained {
                break;
            }
        }
        messages.retain(|m| !is_startup_log(m));
        messages
    }
}

fn is_startup_log(message: &Request) -> bool {
    message.method() == "window/logMessage"
        && message.params().and_then(|p| p["message"].as_str()).is_some_and(|text| {
            text.starts_with("comply: cannot enter workspace")
                || text.starts_with("comply: loaded config")
                || text == "comply LSP server initialized"
        })
}

/// The `(version, rule codes)` of a publishDiagnostics message.
fn published(message: &Request) -> (Option<i64>, Vec<String>) {
    assert_eq!(message.method(), "textDocument/publishDiagnostics", "{message}");
    let params = message.params().unwrap();
    let codes = params["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_string())
        .collect();
    (params["version"].as_i64(), codes)
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_changes_publishes_once_with_the_last_text() {
    let mut server = Harness::start().await;
    server.open(1, CLEAN).await;
    let opened = server.settle().await;
    assert_eq!(opened.len(), 1);
    assert!(!published(&opened[0]).1.contains(&RULE.to_string()));

    for version in 2..=5 {
        server.change(version, CLEAN).await;
        tokio::time::advance(Duration::from_millis(40)).await;
    }
    server.change(6, VIOLATION).await;
    let burst = server.settle().await;

    assert_eq!(burst.len(), 1, "one publish per burst: {burst:?}");
    let (version, codes) = published(&burst[0]);
    assert_eq!(version, Some(6));
    assert!(codes.contains(&RULE.to_string()), "{codes:?}");
}

#[tokio::test(start_paused = true)]
async fn a_violation_fixed_within_the_burst_is_never_published() {
    let mut server = Harness::start().await;
    server.open(1, CLEAN).await;
    server.settle().await;

    server.change(2, VIOLATION).await;
    for version in 3..=6 {
        tokio::time::advance(Duration::from_millis(40)).await;
        server.change(version, CLEAN).await;
    }
    let burst = server.settle().await;

    assert_eq!(burst.len(), 1, "one publish per burst: {burst:?}");
    let (version, codes) = published(&burst[0]);
    assert_eq!(version, Some(6));
    assert!(!codes.contains(&RULE.to_string()), "{codes:?}");
}

#[tokio::test(start_paused = true)]
async fn closing_before_the_debounce_publishes_only_the_clear() {
    let mut server = Harness::start().await;
    server.open(1, VIOLATION).await;
    server.change(2, VIOLATION).await;
    server.close().await;
    let messages = server.settle().await;

    // The open lint may already have started; whatever it published, the
    // clear comes last and nothing follows it.
    let last = published(messages.last().expect("the close publishes a clear"));
    assert_eq!(last, (None, Vec::new()));
    assert!(messages[..messages.len() - 1].iter().all(|m| published(m).0 == Some(1)));
}

#[tokio::test(start_paused = true)]
async fn reopening_publishes_the_reopened_text_last() {
    let mut server = Harness::start().await;
    server.open(1, VIOLATION).await;
    server.change(2, VIOLATION).await;
    server.close().await;
    server.open(1, CLEAN).await;
    let messages = server.settle().await;

    let (_, last_codes) = published(messages.last().expect("the reopened text is published"));
    assert!(!last_codes.contains(&RULE.to_string()), "{messages:?}");
}

#[tokio::test(start_paused = true)]
async fn a_panicking_lint_keeps_the_last_diagnostics_and_logs_a_warning() {
    let mut server = Harness::start().await;
    server.open(1, VIOLATION).await;
    server.settle().await;

    server
        .change(2, &format!("{VIOLATION}// {PANIC_MARKER}\n"))
        .await;
    let messages = server.settle().await;

    assert_eq!(messages.len(), 1, "no publish, one warning: {messages:?}");
    assert_eq!(messages[0].method(), "window/logMessage");
    let params = messages[0].params().unwrap();
    assert_eq!(params["type"], json!(2), "a WARNING");
    let text = params["message"].as_str().unwrap();
    assert!(text.contains("analysis panicked on") && text.ends_with("diagnostics not updated"));
    assert!(text.contains("a.ts"), "{text}");

    server.change(3, CLEAN).await;
    let next = server.settle().await;
    assert_eq!(next.len(), 1);
    assert_eq!(published(&next[0]).0, Some(3));
}
