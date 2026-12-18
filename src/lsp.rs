//! Language Server Protocol implementation: `comply lsp` runs comply
//! as an LSP server on stdio so editors can show diagnostics inline
//! while the user types.
//!
//! Scope:
//!   - Every in-process rule runs (oxc, tree-sitter and text backends),
//!     with the CLI's per-file post-passes and `comply-ignore` handling.
//!     Oxlint, clippy, the type-aware checkers and cross-file rules (they
//!     need the whole-project import index) do not run in the editor.
//!   - Edits are debounced: a lint starts once the buffer has been quiet
//!     for `LINT_DEBOUNCE`, and a result superseded by a newer edit is
//!     dropped, so the last edit always wins. `didOpen` lints at once.
//!   - Config is loaded once at `initialize` from the workspace root;
//!     editing `comply.toml` mid-session needs a server restart. Project
//!     facts (package.json, tsconfig, frameworks) are re-read on every
//!     lint, so manifest edits apply on the next lint.
//!
//! On save, run `comply --working-tree` from an editor task: it lints the
//! files with unstaged changes, with whole-project context and every
//! delegated tool. It only sees `git diff` (unstaged changes to tracked
//! files): an untracked file is skipped until `git add`, and a staged file
//! with no further edit is covered by `comply --staged` (pre-commit).
//! Keep the full `comply` run for CI. `comply <file>` is not a substitute:
//! project-level rules then see only that file and report false positives.
//!
//! Wire format: stdio is the canonical LSP transport. Editors that
//! prefer TCP can wrap us in `socat` if needed; we don't ship a TCP
//! mode because every editor we care about supports stdio.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use rustc_hash::FxHashMap;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tower_lsp::jsonrpc::Result as LspResult;
use tower_lsp::lsp_types::{
    Diagnostic as LspDiagnostic, DiagnosticSeverity, DidChangeTextDocumentParams,
    DidCloseTextDocumentParams, DidOpenTextDocumentParams, DidSaveTextDocumentParams,
    InitializeParams, InitializeResult, InitializedParams, MessageType, Position, Range,
    ServerCapabilities, ServerInfo, TextDocumentSyncCapability, TextDocumentSyncKind, Url,
};
use tower_lsp::{Client, LanguageServer, LspService, Server};

use crate::config::Config;
use crate::diagnostic::{Diagnostic as ComplyDiagnostic, Severity};
use crate::engine::{self, LangDispatch};
use crate::files::Language;
use crate::ignore_comments;
use crate::project::ProjectCtx;

/// Quiet period after the last `didChange` before the buffer is linted.
const LINT_DEBOUNCE: Duration = Duration::from_millis(200);

/// Lints running at once. Caps the blocking threads an editor restoring
/// many tabs (one `didOpen` each) can start.
const LINT_CONCURRENCY_MAX: usize = 2;

/// Spin up the LSP server on stdio. Blocks until the editor closes
/// the channel; called from `main` when the user runs `comply lsp`.
pub async fn run() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let (service, socket) = LspService::new(Backend::new);
    Server::new(stdin, stdout, socket).serve(service).await;
}

struct Backend {
    inner: Arc<Inner>,
}

/// State shared by the LSP handlers and the lint tasks they spawn.
struct Inner {
    client: Client,
    session: RwLock<Arc<Session>>,
    /// Messages produced during `initialize`, when tower-lsp still drops
    /// client notifications; sent from `initialized`.
    startup_log: Mutex<Vec<(MessageType, String)>>,
    /// Built once per language and set of detected frameworks: the
    /// framework gate is the only project input of `LangDispatch::build`.
    dispatch_cache: Mutex<FxHashMap<DispatchKey, Arc<LangDispatch<'static>>>>,
    docs: Mutex<DocTable>,
    /// Serializes every publish for a URI. Kept across close and reopen so
    /// a task of a closed incarnation still orders with the reopened one.
    uri_locks: Mutex<FxHashMap<Url, Arc<tokio::sync::Mutex<()>>>>,
    lint_slots: Semaphore,
    /// Debounce, lint and clear tasks. Each spawn reaps the finished ones,
    /// so a panic outside the lint's own isolation still reaches stderr.
    tasks: Mutex<JoinSet<()>>,
}

type DispatchKey = (Language, Vec<&'static str>);

/// Settings fixed at `initialize`.
struct Session {
    config: Config,
    /// The workspace root the process cwd was moved to. `None` when the
    /// move failed: paths then stay absolute and no project facts load.
    anchor: Option<PathBuf>,
}

/// Latest text of every open document, stamped with a session-wide
/// generation so a lint task can tell whether its text is still current.
#[derive(Default)]
struct DocTable {
    docs: FxHashMap<Url, DocState>,
    next_generation: u64,
}

struct DocState {
    generation: u64,
    version: i32,
    text: Arc<str>,
}

impl DocTable {
    /// Store the opened text and return its generation.
    fn open(&mut self, uri: Url, version: i32, text: String) -> u64 {
        self.store(uri, version, text)
    }

    /// Store the changed text and return its generation, or `None` when
    /// `version` is not newer than the stored one (an out-of-order change).
    fn change(&mut self, uri: Url, version: i32, text: String) -> Option<u64> {
        if self.docs.get(&uri).is_some_and(|doc| version <= doc.version) {
            return None;
        }
        Some(self.store(uri, version, text))
    }

    fn close(&mut self, uri: &Url) {
        self.docs.remove(uri);
    }

    fn is_open(&self, uri: &Url) -> bool {
        self.docs.contains_key(uri)
    }

    /// The text and version stored under `generation`, if no later edit
    /// or close replaced them.
    fn current(&self, uri: &Url, generation: u64) -> Option<(Arc<str>, i32)> {
        let doc = self.docs.get(uri).filter(|doc| doc.generation == generation)?;
        Some((Arc::clone(&doc.text), doc.version))
    }

    fn store(&mut self, uri: Url, version: i32, text: String) -> u64 {
        self.next_generation += 1;
        let generation = self.next_generation;
        self.docs.insert(
            uri,
            DocState {
                generation,
                version,
                text: Arc::from(text),
            },
        );
        generation
    }
}

impl Backend {
    fn new(client: Client) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                session: RwLock::new(Arc::new(Session {
                    config: Config::default(),
                    anchor: None,
                })),
                startup_log: Mutex::new(Vec::new()),
                dispatch_cache: Mutex::new(FxHashMap::default()),
                docs: Mutex::new(DocTable::default()),
                uri_locks: Mutex::new(FxHashMap::default()),
                lint_slots: Semaphore::new(LINT_CONCURRENCY_MAX),
                tasks: Mutex::new(JoinSet::new()),
            }),
        }
    }

    /// Spawn the lint of `generation` after `delay`. The handlers call it
    /// right after their synchronous bookkeeping, so generations follow the
    /// order the editor sent the notifications in.
    fn schedule_lint(&self, uri: Url, generation: u64, delay: Duration) {
        let inner = Arc::clone(&self.inner);
        self.inner.spawn(async move {
            tokio::time::sleep(delay).await;
            inner.lint_if_current(uri, generation).await;
        });
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
        let mut log = Vec::new();
        let (root, anchor) = match workspace_anchor(&params) {
            // Lint paths take the CLI's `./rel` shape, which only resolves
            // against the right files once the cwd is the workspace root.
            Some(root) => match std::env::set_current_dir(&root) {
                Ok(()) => (root.clone(), Some(root)),
                Err(e) => {
                    log.push((
                        MessageType::WARNING,
                        format!(
                            "comply: cannot enter workspace {} ({e}); paths stay absolute and project facts are not loaded",
                            root.display()
                        ),
                    ));
                    (root, None)
                }
            },
            None => match std::env::current_dir() {
                Ok(cwd) => (cwd.clone(), Some(cwd)),
                Err(_) => (PathBuf::new(), None),
            },
        };
        let config = match Config::load_from(&root) {
            Ok(cfg) => {
                log.push((
                    MessageType::INFO,
                    format!("comply: loaded config from {}", root.display()),
                ));
                cfg
            }
            Err(e) => {
                log.push((
                    MessageType::WARNING,
                    format!("comply: config load failed ({e:#}); using defaults"),
                ));
                Config::default()
            }
        };
        *write_lock(&self.inner.session) = Arc::new(Session { config, anchor });
        lock(&self.inner.dispatch_cache).clear();
        lock(&self.inner.startup_log).extend(log);

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "comply".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                ..ServerCapabilities::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let startup_log = std::mem::take(&mut *lock(&self.inner.startup_log));
        for (kind, message) in startup_log {
            self.inner.client.log_message(kind, message).await;
        }
        self.inner
            .client
            .log_message(MessageType::INFO, "comply LSP server initialized")
            .await;
    }

    async fn shutdown(&self) -> LspResult<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let doc = params.text_document;
        let generation = lock(&self.inner.docs).open(doc.uri.clone(), doc.version, doc.text);
        self.schedule_lint(doc.uri, generation, Duration::ZERO);
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        // FULL sync: each entry is the whole text, the last one is current.
        let Some(change) = params.content_changes.into_iter().last() else {
            return;
        };
        let doc = params.text_document;
        let generation = lock(&self.inner.docs).change(doc.uri.clone(), doc.version, change.text);
        if let Some(generation) = generation {
            self.schedule_lint(doc.uri, generation, LINT_DEBOUNCE);
        }
    }

    async fn did_save(&self, _: DidSaveTextDocumentParams) {
        // didChange already linted the saved text from the buffer.
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        lock(&self.inner.docs).close(&uri);
        let inner = Arc::clone(&self.inner);
        self.inner.spawn(async move { inner.clear_if_closed(uri).await });
    }
}

impl Inner {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = lock(&self.tasks);
        while let Some(outcome) = tasks.try_join_next() {
            if let Err(e) = outcome
                && e.is_panic()
            {
                eprintln!("comply lsp: a background task panicked: {e}");
            }
        }
        tasks.spawn(task);
    }

    fn session(&self) -> Arc<Session> {
        Arc::clone(&self.session.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn uri_lock(&self, uri: &Url) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.uri_locks).entry(uri.clone()).or_default())
    }

    /// Lint and publish the text stored under `generation`, unless a later
    /// edit or a close supersedes it before the publish.
    async fn lint_if_current(self: Arc<Self>, uri: Url, generation: u64) {
        if lock(&self.docs).current(&uri, generation).is_none() {
            return;
        }
        let Some(abs) = uri_to_path(&uri) else { return };
        let Some(language) = Language::from_path(&abs) else {
            return;
        };
        let uri_lock = self.uri_lock(&uri);
        let _publish_order = uri_lock.lock().await;
        let Ok(_slot) = self.lint_slots.acquire().await else {
            return;
        };
        let Some((text, version)) = lock(&self.docs).current(&uri, generation) else {
            return;
        };
        let inner = Arc::clone(&self);
        let lint_file = abs.clone();
        let outcome =
            tokio::task::spawn_blocking(move || inner.lint_text(&lint_file, language, &text))
                .await;
        let Ok(Some(diagnostics)) = outcome else {
            self.client
                .log_message(
                    MessageType::WARNING,
                    format!(
                        "comply: analysis panicked on {}; diagnostics not updated",
                        abs.display()
                    ),
                )
                .await;
            return;
        };
        if lock(&self.docs).current(&uri, generation).is_none() {
            return;
        }
        self.client
            .publish_diagnostics(uri, diagnostics, Some(version))
            .await;
    }

    /// Lint `text` as the file at `abs` sees it in a CLI run from the
    /// workspace root. `None` means the analysis panicked.
    fn lint_text(&self, abs: &Path, language: Language, text: &str) -> Option<Vec<LspDiagnostic>> {
        #[cfg(test)]
        assert!(!text.contains(tests::PANIC_MARKER), "test-induced lint panic");
        let session = self.session();
        let relative = workspace_relative(abs, session.anchor.as_deref());
        // Project facts belong to the anchor: a file outside it (another
        // root, another repo) keeps the empty context, as before.
        let project = match relative {
            Some(_) => {
                ProjectCtx::load_root(ProjectCtx::detect_root_from(Path::new(".")), &session.config)
            }
            None => ProjectCtx::empty(),
        };
        let path = relative.unwrap_or_else(|| abs.to_path_buf());
        let dispatch = self.dispatch_for(language, &session.config, &project);
        let diagnostics = engine::lint_in_memory_with_dispatch(
            &path,
            language,
            text,
            &session.config,
            &dispatch,
            Some(&project),
        )?;
        let diagnostics = if ignore_comments::has_suppression_marker(text) {
            ignore_comments::apply_suppressions(diagnostics, &path, text)
        } else {
            diagnostics
        };
        Some(diagnostics.iter().map(comply_to_lsp_diagnostic).collect())
    }

    fn dispatch_for(
        &self,
        language: Language,
        config: &Config,
        project: &ProjectCtx,
    ) -> Arc<LangDispatch<'static>> {
        let frameworks = project
            .detected_frameworks
            .iter()
            .map(|f| -> &'static str { &f.name })
            .collect();
        Arc::clone(
            lock(&self.dispatch_cache)
                .entry((language, frameworks))
                .or_insert_with(|| {
                    Arc::new(engine::build_dispatch_for_lsp(language, config, project))
                }),
        )
    }

    /// Clear the diagnostics of a closed document. Waits out a lint that
    /// already passed its last check, and skips the clear when the editor
    /// reopened the document meanwhile (its own lint publishes next).
    async fn clear_if_closed(self: Arc<Self>, uri: Url) {
        let uri_lock = self.uri_lock(&uri);
        let _publish_order = uri_lock.lock().await;
        if lock(&self.docs).is_open(&uri) {
            return;
        }
        self.client.publish_diagnostics(uri, Vec::new(), None).await;
    }
}

/// The `./rel` path the CLI walker would give `abs` when run from
/// `anchor`, or `None` when `abs` lies outside it. With that path,
/// `[overrides]` globs match against the workspace root and path
/// heuristics see only project-relative segments.
///
/// The match is textual: an editor spelling the workspace and the
/// document through different symlinks (`/tmp` vs `/private/tmp`) gets
/// `None`, the outside-the-anchor behaviour.
fn workspace_relative(abs: &Path, anchor: Option<&Path>) -> Option<PathBuf> {
    let rel = abs.strip_prefix(anchor?).ok()?;
    Some(Path::new(".").join(rel))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn write_lock<T>(rw: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(PoisonError::into_inner)
}

/// Pull the workspace root out of the LSP `initialize` params,
/// preferring the modern `workspace_folders` field over the legacy
/// `root_uri`. Returns `None` when the editor passed neither — the
/// caller falls back to the cwd.
fn workspace_anchor(params: &InitializeParams) -> Option<PathBuf> {
    if let Some(folders) = &params.workspace_folders
        && let Some(first) = folders.first()
    {
        return uri_to_path(&first.uri);
    }
    #[allow(deprecated)]
    if let Some(root) = &params.root_uri {
        return uri_to_path(root);
    }
    None
}

/// Convert a `file://` URL into a local filesystem path. Returns
/// `None` for non-file schemes (`untitled:`, `vscode:`, etc.) so the
/// LSP gracefully ignores buffers it can't lint.
fn uri_to_path(uri: &Url) -> Option<PathBuf> {
    if uri.scheme() != "file" {
        return None;
    }
    uri.to_file_path().ok()
}

/// Translate a comply Diagnostic to the LSP wire format. We map
/// 1-based (line, column) coordinates back to LSP's 0-based and use
/// a one-character range — the editor highlights the column where
/// comply pointed, which is precise enough for the rules we have.
fn comply_to_lsp_diagnostic(d: &ComplyDiagnostic) -> LspDiagnostic {
    let line = u32::try_from(d.line.saturating_sub(1)).unwrap_or(u32::MAX);
    let column = u32::try_from(d.column.saturating_sub(1)).unwrap_or(u32::MAX);
    LspDiagnostic {
        range: Range {
            start: Position {
                line,
                character: column,
            },
            end: Position {
                line,
                character: column + 1,
            },
        },
        severity: Some(match d.severity {
            Severity::Error => DiagnosticSeverity::ERROR,
        }),
        code: Some(tower_lsp::lsp_types::NumberOrString::String(
            d.rule_id.clone().into_owned(),
        )),
        source: Some("comply".to_string()),
        message: d.message.clone(),
        ..LspDiagnostic::default()
    }
}

#[cfg(test)]
mod tests;
