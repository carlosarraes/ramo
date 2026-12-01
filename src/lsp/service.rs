//! The review UI's handle on language servers. All blocking work (fetching a pull request head,
//! creating its worktree, starting and querying servers) happens on one background thread; the
//! UI submits queries and polls for [`LspEvent`]s from its event loop.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::position::{HeadCursor, lsp_position};
use super::rpc::{RpcError, ServerEvent};
use super::servers::{
    Language, LanguageServer, ServerSettings, discover_server, mason_bin_dir, project_root,
    server_is_usable, venv_python,
};
use super::uri::{path_to_uri, uri_to_path};
use super::worktree::{
    InUseGuard, PullRequestHead, collect_previous_heads, collect_stale, lsp_cache_root,
    mark_in_use, materialize, rust_config_overrides,
};
use crate::process::command::SystemCommandExecutor;

/// Worktrees untouched for this long are removed when another pull request is opened.
const STALE_WORKTREE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const SNIPPET_CHARS: usize = 160;

/// Where the head version of the reviewed files lives on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspWorkspace {
    /// A local diff: the files are already checked out under `root`.
    Local { root: PathBuf },
    /// A pull request: the head is materialized in a cached worktree on first use.
    PullRequest(PullRequestHead),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspQuery {
    Hover,
    Definition,
    References,
}

impl LspQuery {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hover => "hover",
            Self::Definition => "definition",
            Self::References => "references",
        }
    }

    fn method(self) -> &'static str {
        match self {
            Self::Hover => "textDocument/hover",
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspTimeouts {
    pub initialize: Duration,
    pub request: Duration,
    pub shutdown: Duration,
}

impl Default for LspTimeouts {
    fn default() -> Self {
        Self {
            initialize: Duration::from_secs(45),
            request: Duration::from_secs(5),
            shutdown: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    pub path: PathBuf,
    /// The path relative to the workspace root with `/` separators, when it is inside it.
    pub relative: Option<String>,
    /// 1-based, like diff line numbers.
    pub line: u32,
    pub snippet: String,
}

impl LspLocation {
    pub fn display_path(&self) -> String {
        self.relative
            .clone()
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspEvent {
    /// Work in progress, such as fetching the head or a server indexing.
    Status(String),
    Hover {
        id: u64,
        text: String,
    },
    Locations {
        id: u64,
        query: LspQuery,
        locations: Vec<LspLocation>,
    },
    /// The server answered with nothing, such as hover on whitespace.
    Empty {
        id: u64,
        message: String,
    },
    Failed {
        id: u64,
        message: String,
    },
}

/// Starts the process for a language. Tests substitute servers that talk over in-memory pipes.
pub trait ServerLauncher: Send {
    fn launch(
        &mut self,
        language: Language,
        root: &Path,
        options: &ServerSettings,
    ) -> Result<LanguageServer, String>;
}

/// Finds the server on `PATH` or in mason's bin directory and spawns it.
pub struct SystemLauncher;

impl ServerLauncher for SystemLauncher {
    fn launch(
        &mut self,
        language: Language,
        root: &Path,
        options: &ServerSettings,
    ) -> Result<LanguageServer, String> {
        let path = std::env::var_os("PATH");
        let mason = mason_bin_dir();
        let mut executor = SystemCommandExecutor;
        let binary = discover_server(language, path.as_deref(), mason.as_deref(), &mut |path| {
            server_is_usable(language, path, &mut executor)
        })
        .map_err(|missing| missing.to_string())?;
        LanguageServer::spawn(language, &binary, root, options)
            .map_err(|error| format!("could not start {}: {error}", binary.display()))
    }
}

enum Command {
    Query {
        id: u64,
        query: LspQuery,
        cursor: HeadCursor,
    },
    Shutdown,
}

struct Pending {
    workspace: LspWorkspace,
    launcher: Box<dyn ServerLauncher>,
    timeouts: LspTimeouts,
}

pub struct LspService {
    pending: Option<Pending>,
    commands: Option<Sender<Command>>,
    events: Option<Receiver<LspEvent>>,
    worker: Option<JoinHandle<()>>,
    next_id: u64,
}

impl LspService {
    pub fn new(workspace: LspWorkspace) -> Self {
        Self::with_launcher(workspace, Box::new(SystemLauncher), LspTimeouts::default())
    }

    /// Nothing runs until the first query: no thread, no fetch, no server.
    pub fn with_launcher(
        workspace: LspWorkspace,
        launcher: Box<dyn ServerLauncher>,
        timeouts: LspTimeouts,
    ) -> Self {
        Self {
            pending: Some(Pending {
                workspace,
                launcher,
                timeouts,
            }),
            commands: None,
            events: None,
            worker: None,
            next_id: 1,
        }
    }

    pub fn submit(&mut self, query: LspQuery, cursor: HeadCursor) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        if let Some(pending) = self.pending.take() {
            let (commands, command_receiver) = mpsc::channel();
            let (event_sender, events) = mpsc::channel();
            let worker = std::thread::Builder::new()
                .name("ramo-lsp".into())
                .spawn(move || {
                    Worker::new(pending, event_sender).run(command_receiver);
                })
                .expect("spawn the language server worker");
            self.commands = Some(commands);
            self.events = Some(events);
            self.worker = Some(worker);
        }
        if let Some(commands) = &self.commands {
            let _ = commands.send(Command::Query { id, query, cursor });
        }
        id
    }

    /// False once a started worker has exited, which outside shutdown means it panicked.
    pub fn is_running(&self) -> bool {
        self.pending.is_some()
            || self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
    }

    pub fn poll(&mut self) -> Vec<LspEvent> {
        self.events
            .as_ref()
            .map(|events| events.try_iter().collect())
            .unwrap_or_default()
    }

    /// Asks every server to shut down and waits up to `wait` for the worker to finish. A worker
    /// stuck in a long request is abandoned; its servers die with their pipes.
    pub fn shutdown(&mut self, wait: Duration) {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(Command::Shutdown);
        }
        let Some(worker) = self.worker.take() else {
            return;
        };
        let deadline = Instant::now() + wait;
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
}

impl Drop for LspService {
    fn drop(&mut self) {
        self.shutdown(Duration::from_secs(3));
    }
}

enum ServerSlot {
    Ready(Box<LanguageServer>),
    Failed(String),
}

struct Worker {
    workspace: LspWorkspace,
    launcher: Box<dyn ServerLauncher>,
    timeouts: LspTimeouts,
    events: Sender<LspEvent>,
    root: Option<Result<PathBuf, String>>,
    guard: Option<InUseGuard>,
    servers: HashMap<Language, ServerSlot>,
}

impl Worker {
    fn new(pending: Pending, events: Sender<LspEvent>) -> Self {
        Self {
            workspace: pending.workspace,
            launcher: pending.launcher,
            timeouts: pending.timeouts,
            events,
            root: None,
            guard: None,
            servers: HashMap::new(),
        }
    }

    fn run(mut self, commands: Receiver<Command>) {
        while let Ok(command) = commands.recv() {
            match command {
                Command::Query { id, query, cursor } => {
                    let event = match self.answer(id, query, &cursor) {
                        Ok(event) => event,
                        Err(message) => LspEvent::Failed { id, message },
                    };
                    let _ = self.events.send(event);
                }
                Command::Shutdown => break,
            }
        }
        for slot in self.servers.values_mut() {
            if let ServerSlot::Ready(server) = slot {
                server.shutdown(self.timeouts.shutdown);
            }
        }
        self.servers.clear();
        self.guard = None;
    }

    fn status(&self, text: impl Into<String>) {
        let _ = self.events.send(LspEvent::Status(text.into()));
    }

    fn workspace_root(&mut self) -> Result<PathBuf, String> {
        if let Some(root) = &self.root {
            return root.clone();
        }
        let root = match &self.workspace {
            LspWorkspace::Local { root } => Ok(canonical(root)),
            LspWorkspace::PullRequest(head) => {
                let head = head.clone();
                self.materialize_head(&head)
            }
        };
        self.root = Some(root.clone());
        root
    }

    fn materialize_head(&mut self, head: &PullRequestHead) -> Result<PathBuf, String> {
        let cache_root =
            lsp_cache_root().ok_or_else(|| "no cache directory for the LSP worktree".to_owned())?;
        self.status(format!(
            "LSP: preparing PR #{} head in a cache worktree…",
            head.number
        ));
        let mut executor = SystemCommandExecutor;
        let materialized = materialize(head, &cache_root, &mut executor)
            .map_err(|error| format!("LSP worktree unavailable: {error}"))?;
        self.guard = mark_in_use(&materialized.path).ok();
        collect_previous_heads(
            &cache_root,
            &head.repository,
            &materialized.sha,
            &mut executor,
        );
        collect_stale(&cache_root, STALE_WORKTREE_AGE, &mut executor);
        Ok(canonical(&materialized.path))
    }

    /// Settings for a server rooted at `root` inside `workspace`. On a pull request head the
    /// Python interpreter comes from the same directory of the reviewer's own checkout, never
    /// from the head, because pyright executes it.
    fn server_settings(&self, workspace: &Path, root: &Path) -> ServerSettings {
        match &self.workspace {
            LspWorkspace::Local { .. } => ServerSettings {
                untrusted: false,
                python: venv_python(root).or_else(|| venv_python(workspace)),
                rust_toolchain: None,
            },
            LspWorkspace::PullRequest(head) => {
                let relative = root.strip_prefix(workspace).unwrap_or(Path::new(""));
                ServerSettings {
                    untrusted: true,
                    python: venv_python(&head.repo_dir.join(relative))
                        .or_else(|| venv_python(&head.repo_dir)),
                    rust_toolchain: active_rust_toolchain(&head.repo_dir),
                }
            }
        }
    }

    fn server(
        &mut self,
        language: Language,
        workspace: &Path,
        root: &Path,
    ) -> Result<&mut LanguageServer, String> {
        if !self.servers.contains_key(&language) {
            self.status(format!("{}: starting…", language.binary()));
            let options = self.server_settings(workspace, root);
            let refusal = if language == Language::Rust && options.untrusted {
                untrusted_rust_refusal(workspace, &options)
            } else {
                None
            };
            let slot =
                match refusal.map_or_else(|| self.launcher.launch(language, root, &options), Err) {
                    Ok(mut server) => {
                        self.status(format!("{}: indexing…", language.binary()));
                        match server.initialize(self.timeouts.initialize) {
                            Ok(()) => ServerSlot::Ready(Box::new(server)),
                            Err(error) => {
                                server.shutdown(self.timeouts.shutdown);
                                ServerSlot::Failed(format!(
                                    "{} failed to initialize: {}",
                                    language.binary(),
                                    describe(&error, self.timeouts.initialize)
                                ))
                            }
                        }
                    }
                    Err(message) => ServerSlot::Failed(message),
                };
            self.servers.insert(language, slot);
        }
        match self.servers.get_mut(&language) {
            Some(ServerSlot::Ready(server)) => Ok(server),
            Some(ServerSlot::Failed(message)) => Err(message.clone()),
            None => Err("language server unavailable".into()),
        }
    }

    fn answer(
        &mut self,
        id: u64,
        query: LspQuery,
        cursor: &HeadCursor,
    ) -> Result<LspEvent, String> {
        let workspace = self.workspace_root()?;
        let language = Language::for_path(&cursor.path).ok_or_else(|| {
            format!(
                "No language server for {}: ramo supports Python, TypeScript/JavaScript and Rust",
                cursor.path
            )
        })?;
        let file = workspace.join(&cursor.path);
        let text = fs::read_to_string(&file)
            .map_err(|error| format!("Cannot read {}: {error}", file.display()))?;
        let root = project_root(language, &workspace, &file);
        let request_timeout = self.timeouts.request;
        let server = self.server(language, &workspace, &root)?;
        server
            .ensure_open(&file, &text)
            .map_err(|error| format!("{}: {error}", language.binary()))?;
        let position = lsp_position(cursor);
        let mut params = json!({
            "textDocument": {"uri": path_to_uri(&file)},
            "position": {"line": position.line, "character": position.character},
        });
        if query == LspQuery::References {
            params["context"] = json!({"includeDeclaration": false});
        }
        let result = match server.request(query.method(), params, request_timeout) {
            Ok(result) => result,
            // ContentModified and RequestCancelled: the server is still indexing.
            Err(RpcError::Server {
                code: -32801 | -32800,
                ..
            }) => {
                return Ok(LspEvent::Empty {
                    id,
                    message: format!("{} is still indexing; try again", language.binary()),
                });
            }
            Err(error) => {
                return Err(format!(
                    "{} {}: {}",
                    language.binary(),
                    query.label(),
                    describe(&error, request_timeout)
                ));
            }
        };
        for event in server.drain_events() {
            if let ServerEvent::Progress(text) = event {
                self.status(format!("{}: {text}", language.binary()));
            }
        }
        match query {
            LspQuery::Hover => Ok(match hover_text(&result) {
                Some(text) => LspEvent::Hover { id, text },
                None => LspEvent::Empty {
                    id,
                    message: "no hover information here".into(),
                },
            }),
            LspQuery::Definition | LspQuery::References => {
                let locations = parse_locations(&result, &workspace);
                Ok(if locations.is_empty() {
                    LspEvent::Empty {
                        id,
                        message: format!("no {} found", query.label()),
                    }
                } else {
                    LspEvent::Locations {
                        id,
                        query,
                        locations,
                    }
                })
            }
        }
    }
}

/// Resolves symlinks so server-reported paths compare equal to ours. Windows is left alone:
/// its canonical form is a `\\?\` verbatim path that does not belong in a `file://` URI.
/// Why rust-analyzer must not start on a pull request head, if it must not. Fails closed: an
/// unknown toolchain or an unreadable file list is a refusal too.
fn untrusted_rust_refusal(workspace: &Path, options: &ServerSettings) -> Option<String> {
    if options.rust_toolchain.is_none() {
        return Some(
            "rust-analyzer was not started on this pull request head: your own rustup \
             toolchain could not be determined, so the head's rust-toolchain file could choose \
             what runs"
                .into(),
        );
    }
    match rust_config_overrides(workspace, &mut SystemCommandExecutor) {
        Ok(files) if files.is_empty() => None,
        Ok(files) => Some(format!(
            "rust-analyzer was not started on this pull request head: it contains {}, which can \
             make cargo run code from the pull request. Check it out yourself to navigate it",
            files.join(", ")
        )),
        Err(error) => Some(format!(
            "rust-analyzer was not started on this pull request head: {error}"
        )),
    }
}

/// The toolchain rustup picks in the reviewer's checkout, e.g. `stable-x86_64-unknown-linux-gnu`.
fn active_rust_toolchain(directory: &Path) -> Option<String> {
    let output = std::process::Command::new("rustup")
        .args(["show", "active-toolchain"])
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let name = text.split_whitespace().next()?.to_owned();
    (output.status.success() && !name.is_empty()).then_some(name)
}

fn canonical(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return path.to_path_buf();
    }
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn describe(error: &RpcError, timeout: Duration) -> String {
    match error {
        RpcError::Timeout => format!(
            "no answer within {}s (the server may still be indexing)",
            timeout.as_secs()
        ),
        other => other.to_string(),
    }
}

/// Flattens `Hover.contents` into plain text: markdown fences are dropped, sections joined
/// with a blank line.
pub fn hover_text(result: &Value) -> Option<String> {
    if result.is_null() {
        return None;
    }
    let hover: lsp_types::Hover = serde_json::from_value(result.clone()).ok()?;
    let marked = |marked: lsp_types::MarkedString| match marked {
        lsp_types::MarkedString::String(text) => text,
        lsp_types::MarkedString::LanguageString(code) => code.value,
    };
    let sections = match hover.contents {
        lsp_types::HoverContents::Scalar(value) => vec![marked(value)],
        lsp_types::HoverContents::Array(values) => values.into_iter().map(marked).collect(),
        lsp_types::HoverContents::Markup(markup) => vec![markup.value],
    };
    let text = sections
        .iter()
        .map(|section| {
            section
                .lines()
                .filter(|line| !line.trim_start().starts_with("```"))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned()
        })
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

/// Locations from a definition (`Location`, `Location[]` or `LocationLink[]`) or references
/// result, deduplicated, with a one-line snippet read from disk.
pub fn parse_locations(result: &Value, workspace: &Path) -> Vec<LspLocation> {
    let mut raw: Vec<(String, u32)> = Vec::new();
    let mut push = |item: &Value| {
        let uri = item
            .get("targetUri")
            .or_else(|| item.get("uri"))
            .and_then(Value::as_str);
        let range = item
            .get("targetSelectionRange")
            .or_else(|| item.get("range"));
        let line = range
            .and_then(|range| range.get("start"))
            .and_then(|start| start.get("line"))
            .and_then(Value::as_u64);
        if let (Some(uri), Some(line)) = (uri, line) {
            raw.push((uri.to_owned(), line as u32));
        }
    };
    match result {
        Value::Array(items) => items.iter().for_each(&mut push),
        Value::Object(_) => push(result),
        _ => {}
    }
    let mut files: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    let mut locations: Vec<LspLocation> = Vec::new();
    for (uri, line) in raw {
        let Some(path) = uri_to_path(&uri) else {
            continue;
        };
        let line = line.saturating_add(1);
        if locations
            .iter()
            .any(|location| location.path == path && location.line == line)
        {
            continue;
        }
        let lines = files.entry(path.clone()).or_insert_with(|| {
            fs::read_to_string(&path)
                .ok()
                .map(|text| text.lines().map(str::to_owned).collect())
        });
        let snippet = lines
            .as_ref()
            .and_then(|lines| lines.get(line as usize - 1))
            .map(|text| text.trim().chars().take(SNIPPET_CHARS).collect())
            .unwrap_or_default();
        locations.push(LspLocation {
            relative: relative_path(workspace, &path),
            path,
            line,
            snippet,
        });
    }
    locations
}

fn relative_path(workspace: &Path, path: &Path) -> Option<String> {
    let relative = path
        .strip_prefix(workspace)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| {
            canonical(path)
                .strip_prefix(workspace)
                .ok()
                .map(Path::to_path_buf)
        })?;
    let parts: Vec<String> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_hover_drops_fences() {
        let result = json!({"contents": {"kind": "markdown", "value": "```python\ndef load(path: str) -> int\n```\n---\nLoads it."}});
        assert_eq!(
            hover_text(&result).unwrap(),
            "def load(path: str) -> int\n---\nLoads it."
        );
        assert_eq!(hover_text(&Value::Null), None);
    }

    #[test]
    fn marked_string_arrays_are_joined() {
        let result =
            json!({"contents": [{"language": "rust", "value": "fn main()"}, "Entry point"]});
        assert_eq!(hover_text(&result).unwrap(), "fn main()\n\nEntry point");
    }

    #[cfg(unix)]
    #[test]
    fn locations_accept_links_and_relativize() {
        let workspace = Path::new("/work/repo");
        let result = json!([
            {"targetUri": "file:///work/repo/src/a.py", "targetRange": {}, "targetSelectionRange": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 6}}},
            {"uri": "file:///usr/lib/python3/os.py", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}},
            {"uri": "file:///work/repo/src/a.py", "range": {"start": {"line": 4, "character": 9}, "end": {"line": 4, "character": 10}}}
        ]);
        let locations = parse_locations(&result, workspace);
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].relative.as_deref(), Some("src/a.py"));
        assert_eq!(locations[0].line, 5);
        assert_eq!(locations[1].relative, None);
        assert_eq!(locations[1].display_path(), "/usr/lib/python3/os.py");
    }
}
