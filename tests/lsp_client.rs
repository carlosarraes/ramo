//! A fake language server on in-memory pipes. Its framing is written by hand rather than with
//! `ramo::lsp::rpc`, so these tests check the client's encoding against an independent reader.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ramo::app::App;
use ramo::config::ResolvedConfig;
use ramo::diff::model::{
    DiffFile, DiffLine, FileChangeKind, FileStats, Hunk, LineType, SourceSpec,
};
use ramo::lsp::rpc::{RpcClient, RpcError};
use ramo::lsp::servers::{Language, LanguageServer, ServerSettings, discover_server};
use ramo::lsp::service::{LspTimeouts, ServerLauncher};
use ramo::lsp::uri::path_to_uri;
use ramo::lsp::{HeadCursor, LspEvent, LspQuery, LspService, LspWorkspace};
use ramo::review::Viewport;
use ramo::ui::input::InputMode;
use serde_json::{Value, json};

fn read_frame(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = value.parse::<usize>().ok();
        }
    }
    let mut body = vec![0; length?];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn write_frame(writer: &mut impl Write, value: &Value) {
    let body = value.to_string();
    let _ = write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len());
    let _ = writer.flush();
}

type Handler = Box<dyn FnMut(&Value) -> Vec<Value> + Send>;

/// Every message the fake received, in order.
type Log = Arc<Mutex<Vec<Value>>>;

struct FakeServer {
    log: Log,
    thread: JoinHandle<()>,
}

impl FakeServer {
    fn methods(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|message| message.get("method")?.as_str().map(str::to_owned))
            .collect()
    }
}

/// Starts the fake and returns a client connected to it. `handler` returns the messages to
/// send back for each message received; the fake stops after `exit`.
fn spawn_fake(handler: Handler) -> (RpcClient, FakeServer) {
    let (client_reader, server_writer) = std::io::pipe().unwrap();
    let (server_reader, client_writer) = std::io::pipe().unwrap();
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let thread = {
        let log = Arc::clone(&log);
        let mut handler = handler;
        std::thread::spawn(move || {
            let mut reader = BufReader::new(server_reader);
            let mut writer = server_writer;
            while let Some(message) = read_frame(&mut reader) {
                log.lock().unwrap().push(message.clone());
                for reply in handler(&message) {
                    write_frame(&mut writer, &reply);
                }
                if message.get("method").and_then(Value::as_str) == Some("exit") {
                    break;
                }
            }
        })
    };
    let client = RpcClient::new(
        client_reader,
        client_writer,
        Language::Python.settings(&ServerSettings::default()),
    );
    (client, FakeServer { log, thread })
}

fn reply(message: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": message["id"], "result": result})
}

fn method(message: &Value) -> &str {
    message.get("method").and_then(Value::as_str).unwrap_or("")
}

/// Answers the lifecycle, hover, definition and references like a cooperative server.
fn cooperative(root: PathBuf) -> Handler {
    Box::new(move |message| {
        let uri = path_to_uri(&root.join("src/app.py"));
        match method(message) {
            "initialize" => vec![reply(
                message,
                json!({"capabilities": {"hoverProvider": true}}),
            )],
            "textDocument/hover" => vec![reply(
                message,
                json!({"contents": {"kind": "markdown", "value": "```python\ndef load(path: str) -> int\n```"}}),
            )],
            "textDocument/definition" => vec![reply(
                message,
                json!({"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 8}}}),
            )],
            "textDocument/references" => vec![reply(
                message,
                json!([
                    {"uri": uri, "range": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 8}}},
                    {"uri": uri, "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 8}}}
                ]),
            )],
            "shutdown" => vec![reply(message, Value::Null)],
            _ => Vec::new(),
        }
    })
}

#[test]
fn requests_are_framed_and_matched_to_their_own_reply() {
    let (mut client, server) = spawn_fake(Box::new(|message| {
        if method(message) != "textDocument/hover" {
            return Vec::new();
        }
        vec![
            // Noise first: a notification, an answer to nobody, and a server request.
            json!({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": "hi"}}),
            json!({"jsonrpc": "2.0", "id": 999, "result": "stale"}),
            json!({"jsonrpc": "2.0", "id": "cfg-1", "method": "workspace/configuration", "params": {"items": [{"section": "python.analysis"}]}}),
            reply(message, json!({"echo": message["params"]["position"]})),
        ]
    }));
    let timeout = Duration::from_secs(5);
    let first = client
        .request(
            "textDocument/hover",
            json!({"position": {"line": 1, "character": 2}}),
            timeout,
        )
        .unwrap();
    assert_eq!(first, json!({"echo": {"line": 1, "character": 2}}));
    let second = client
        .request(
            "textDocument/hover",
            json!({"position": {"line": 7, "character": 0}}),
            timeout,
        )
        .unwrap();
    assert_eq!(second, json!({"echo": {"line": 7, "character": 0}}));

    // The client answered the configuration pull with the pyright settings.
    let deadline = Instant::now() + timeout;
    let configuration = loop {
        let answer = server
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|message| message["id"] == "cfg-1")
            .cloned();
        if let Some(answer) = answer {
            break answer;
        }
        assert!(Instant::now() < deadline, "no configuration answer");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        configuration["result"][0]["diagnosticMode"],
        "openFilesOnly"
    );
    assert_eq!(configuration["result"][0]["typeCheckingMode"], "basic");
    let requests: Vec<_> = server
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|message| method(message) == "textDocument/hover")
        .map(|message| message["id"].clone())
        .collect();
    assert_eq!(requests, [json!(1), json!(2)]);
}

#[test]
fn an_initialize_that_never_answers_times_out() {
    let (client, server) = spawn_fake(Box::new(|_| Vec::new()));
    let mut language_server = LanguageServer::from_client(
        Language::Rust,
        Path::new("/w"),
        &ServerSettings::default(),
        client,
    );
    let started = Instant::now();
    assert_eq!(
        language_server.initialize(Duration::from_millis(200)),
        Err(RpcError::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    let methods = server.methods();
    assert_eq!(methods.first().map(String::as_str), Some("initialize"));
    // A failed initialize is never followed by `initialized`; the timed-out request may be
    // cancelled with `$/cancelRequest`.
    assert!(
        methods
            .iter()
            .all(|method| method == "initialize" || method == "$/cancelRequest"),
        "{methods:?}"
    );
}

#[test]
fn a_slow_request_times_out_and_the_late_reply_is_ignored() {
    let held: Arc<Mutex<Option<Value>>> = Arc::default();
    let (mut client, _server) = spawn_fake({
        let held = Arc::clone(&held);
        Box::new(move |message| match method(message) {
            // Hold the first hover; release it together with the reply to the second.
            "textDocument/hover" if message["id"] == 1 => {
                *held.lock().unwrap() = Some(message.clone());
                Vec::new()
            }
            "textDocument/hover" => {
                let late = held.lock().unwrap().take().unwrap();
                vec![reply(&late, json!("late")), reply(message, json!("fresh"))]
            }
            _ => Vec::new(),
        })
    });
    assert_eq!(
        client.request("textDocument/hover", json!({}), Duration::from_millis(150)),
        Err(RpcError::Timeout)
    );
    assert_eq!(
        client.request("textDocument/hover", json!({}), Duration::from_secs(5)),
        Ok(json!("fresh"))
    );
}

#[test]
fn shutdown_sends_shutdown_then_exit() {
    let (client, server) = spawn_fake(cooperative(PathBuf::from("/w")));
    let mut language_server = LanguageServer::from_client(
        Language::Python,
        Path::new("/w"),
        &ServerSettings::default(),
        client,
    );
    language_server.initialize(Duration::from_secs(5)).unwrap();
    language_server.shutdown(Duration::from_secs(2));
    server.thread.join().unwrap();
    let methods = server.log.lock().unwrap().clone();
    let names: Vec<&str> = methods.iter().map(method).collect();
    assert_eq!(
        names,
        [
            "initialize",
            "initialized",
            "workspace/didChangeConfiguration",
            "shutdown",
            "exit"
        ]
    );
    assert_eq!(
        methods[0]["params"]["capabilities"]["general"]["positionEncodings"],
        json!(["utf-16"])
    );
}

#[test]
fn a_dead_server_fails_pending_requests_instead_of_hanging() {
    // The fake answers nothing and closes both pipes once it reads `exit`.
    let (mut client, server) = spawn_fake(Box::new(|_| Vec::new()));
    client.notify("exit", Value::Null).unwrap();
    server.thread.join().unwrap();
    let started = Instant::now();
    let result = client.request("textDocument/hover", json!({}), Duration::from_secs(5));
    assert!(
        matches!(result, Err(RpcError::Closed | RpcError::Io(_))),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(4));
}

/// Hands out fake servers instead of processes, counting launches.
struct FakeLauncher {
    root: PathBuf,
    launches: Arc<Mutex<Vec<Language>>>,
    servers: Arc<Mutex<Vec<FakeServer>>>,
}

impl ServerLauncher for FakeLauncher {
    fn launch(
        &mut self,
        language: Language,
        root: &Path,
        options: &ServerSettings,
    ) -> Result<LanguageServer, String> {
        self.launches.lock().unwrap().push(language);
        if language == Language::Rust {
            return Err(
                "No Rust language server: `rust-analyzer` was not found on PATH or in /mason/bin"
                    .into(),
            );
        }
        let (client, server) = spawn_fake(cooperative(self.root.clone()));
        self.servers.lock().unwrap().push(server);
        Ok(LanguageServer::from_client(language, root, options, client))
    }
}

fn workspace() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("src")).unwrap();
    std::fs::write(
        temp.path().join("src/app.py"),
        "def load(path):\n    return 1\n\nx = load('a')\n",
    )
    .unwrap();
    std::fs::write(temp.path().join("src/lib.rs"), "fn main() {}\n").unwrap();
    temp
}

fn wait_for(service: &mut LspService, id: u64) -> LspEvent {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for event in service.poll() {
            match &event {
                LspEvent::Hover { id: got, .. }
                | LspEvent::Locations { id: got, .. }
                | LspEvent::Empty { id: got, .. }
                | LspEvent::Failed { id: got, .. }
                    if *got == id =>
                {
                    return event;
                }
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "no answer for query {id}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn cursor(path: &str, line: u32, content: &str) -> HeadCursor {
    HeadCursor {
        path: path.into(),
        line,
        content: content.into(),
        click_cell: None,
    }
}

#[cfg(unix)]
#[test]
fn the_service_starts_one_server_per_language_lazily_and_answers_queries() {
    let temp = workspace();
    let root = temp.path().canonicalize().unwrap();
    let launches = Arc::new(Mutex::new(Vec::new()));
    let servers = Arc::new(Mutex::new(Vec::new()));
    let mut service = LspService::with_launcher(
        LspWorkspace::Local { root: root.clone() },
        Box::new(FakeLauncher {
            root: root.clone(),
            launches: Arc::clone(&launches),
            servers: Arc::clone(&servers),
        }),
        LspTimeouts::default(),
    );
    assert!(service.poll().is_empty());
    assert!(launches.lock().unwrap().is_empty(), "servers start lazily");

    let id = service.submit(LspQuery::Hover, cursor("src/app.py", 4, "x = load('a')"));
    assert_eq!(
        wait_for(&mut service, id),
        LspEvent::Hover {
            id,
            text: "def load(path: str) -> int".into()
        }
    );
    let id = service.submit(
        LspQuery::Definition,
        cursor("src/app.py", 4, "x = load('a')"),
    );
    let LspEvent::Locations { locations, .. } = wait_for(&mut service, id) else {
        panic!("expected a definition");
    };
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].relative.as_deref(), Some("src/app.py"));
    assert_eq!(locations[0].line, 1);
    assert_eq!(locations[0].snippet, "def load(path):");
    let id = service.submit(
        LspQuery::References,
        cursor("src/app.py", 1, "def load(path):"),
    );
    let LspEvent::Locations {
        locations, query, ..
    } = wait_for(&mut service, id)
    else {
        panic!("expected references");
    };
    assert_eq!(query, LspQuery::References);
    assert_eq!(
        locations
            .iter()
            .map(|location| location.line)
            .collect::<Vec<_>>(),
        [1, 4]
    );
    assert_eq!(*launches.lock().unwrap(), [Language::Python]);

    // The opened file was read from the workspace on disk, once.
    let server = servers.lock().unwrap().remove(0);
    let log = server.log.lock().unwrap().clone();
    let opens: Vec<&Value> = log
        .iter()
        .filter(|message| method(message) == "textDocument/didOpen")
        .collect();
    assert_eq!(opens.len(), 1);
    assert_eq!(
        opens[0]["params"]["textDocument"]["text"],
        "def load(path):\n    return 1\n\nx = load('a')\n"
    );
    let hover = log
        .iter()
        .find(|message| method(message) == "textDocument/hover")
        .unwrap();
    assert_eq!(
        hover["params"]["position"],
        json!({"line": 3, "character": 0})
    );

    // A missing server is reported by language, binary and mason directory, and not retried.
    let id = service.submit(LspQuery::Hover, cursor("src/lib.rs", 1, "fn main() {}"));
    let LspEvent::Failed { message, .. } = wait_for(&mut service, id) else {
        panic!("expected a failure");
    };
    assert!(message.contains("Rust") && message.contains("rust-analyzer"));
    assert!(message.contains("mason"));
    let id = service.submit(LspQuery::Hover, cursor("src/lib.rs", 1, "fn main() {}"));
    assert!(matches!(
        wait_for(&mut service, id),
        LspEvent::Failed { .. }
    ));
    assert_eq!(
        *launches.lock().unwrap(),
        [Language::Python, Language::Rust]
    );

    service.shutdown(Duration::from_secs(5));
    let methods = {
        let log = Arc::clone(&server.log);
        server.thread.join().unwrap();
        let log = log.lock().unwrap();
        log.iter()
            .map(|message| method(message).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(methods[methods.len() - 2..], ["shutdown", "exit"]);
}

#[test]
fn unsupported_files_fail_without_starting_anything() {
    let temp = workspace();
    std::fs::write(temp.path().join("notes.md"), "# hi\n").unwrap();
    let launches = Arc::new(Mutex::new(Vec::new()));
    let mut service = LspService::with_launcher(
        LspWorkspace::Local {
            root: temp.path().to_path_buf(),
        },
        Box::new(FakeLauncher {
            root: temp.path().to_path_buf(),
            launches: Arc::clone(&launches),
            servers: Arc::default(),
        }),
        LspTimeouts::default(),
    );
    let id = service.submit(LspQuery::Hover, cursor("notes.md", 1, "# hi"));
    let LspEvent::Failed { message, .. } = wait_for(&mut service, id) else {
        panic!("expected a failure");
    };
    assert!(
        message.contains("No language server for notes.md"),
        "{message}"
    );
    assert!(launches.lock().unwrap().is_empty());
}

#[test]
fn discovery_searches_path_then_mason_and_names_what_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let path_dir = temp.path().join("bin");
    let mason = temp.path().join("mason/bin");
    std::fs::create_dir_all(&path_dir).unwrap();
    std::fs::create_dir_all(&mason).unwrap();
    let binary = if cfg!(windows) { "vtsls.cmd" } else { "vtsls" };
    std::fs::write(mason.join(binary), "").unwrap();
    let path_env = std::env::join_paths([&path_dir]).unwrap();
    let found = discover_server(
        Language::TypeScript,
        Some(&path_env),
        Some(&mason),
        &mut |_| true,
    )
    .unwrap();
    assert_eq!(found, mason.join(binary));

    // A rejected PATH candidate (like a rustup proxy) falls through to mason.
    let rust = if cfg!(windows) {
        "rust-analyzer.exe"
    } else {
        "rust-analyzer"
    };
    std::fs::write(path_dir.join(rust), "").unwrap();
    std::fs::write(mason.join(rust), "").unwrap();
    let found = discover_server(Language::Rust, Some(&path_env), Some(&mason), &mut |path| {
        !path.starts_with(&path_dir)
    })
    .unwrap();
    assert_eq!(found, mason.join(rust));

    let missing = discover_server(Language::Python, Some(&path_env), Some(&mason), &mut |_| {
        true
    })
    .unwrap_err()
    .to_string();
    assert!(missing.contains("Python"), "{missing}");
    assert!(missing.contains("pyright-langserver"), "{missing}");
    assert!(missing.contains(&mason.display().to_string()), "{missing}");
}

fn python_diff() -> DiffFile {
    DiffFile {
        id: "file:src/app.py".into(),
        path: "src/app.py".into(),
        previous_path: None,
        summary: None,
        agent: None,
        patch: String::new(),
        hunks: vec![Hunk {
            old_start: 1,
            new_start: 1,
            header: "@@ -1,4 +1,4 @@".into(),
            lines: vec![
                DiffLine {
                    kind: LineType::Addition,
                    content: "def load(path):".into(),
                    old_lineno: None,
                    new_lineno: Some(1),
                    moved: None,
                },
                DiffLine {
                    kind: LineType::Context,
                    content: "    return 1".into(),
                    old_lineno: Some(1),
                    new_lineno: Some(2),
                    moved: None,
                },
                DiffLine {
                    kind: LineType::Context,
                    content: "".into(),
                    old_lineno: Some(2),
                    new_lineno: Some(3),
                    moved: None,
                },
                DiffLine {
                    kind: LineType::Context,
                    content: "x = load('a')".into(),
                    old_lineno: Some(3),
                    new_lineno: Some(4),
                    moved: None,
                },
            ],
        }],
        change_kind: FileChangeKind::Modified,
        is_binary: false,
        is_untracked: false,
        is_too_large: false,
        stats_truncated: false,
        language: Some("py".into()),
        stats: FileStats {
            additions: 1,
            deletions: 0,
        },
        old_source: SourceSpec::File(PathBuf::from("old")),
        new_source: SourceSpec::File(PathBuf::from("new")),
    }
}

fn press(app: &mut App, code: KeyCode, view: Viewport) {
    app.handle_ui_key(KeyEvent::new(code, KeyModifiers::NONE), view);
}

fn settle(app: &mut App, view: Viewport) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.pending_lsp_query().is_some() {
        app.poll_lsp(view);
        assert!(Instant::now() < deadline, "the query never finished");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn review_keys_drive_hover_definition_and_references_end_to_end() {
    let temp = workspace();
    let root = temp.path().canonicalize().unwrap();
    let mut app = App::new_with_config(vec![python_diff()], &ResolvedConfig::default(), false);
    app.attach_lsp(LspService::with_launcher(
        LspWorkspace::Local { root: root.clone() },
        Box::new(FakeLauncher {
            root,
            launches: Arc::default(),
            servers: Arc::default(),
        }),
        LspTimeouts::default(),
    ));
    let view = Viewport {
        width: 160,
        height: 20,
    };
    // Cursor to `x = load('a')`, the last line.
    press(&mut app, KeyCode::Char('G'), view);

    press(&mut app, KeyCode::Char('K'), view);
    assert_eq!(app.pending_lsp_query(), Some(LspQuery::Hover));
    settle(&mut app, view);
    assert_eq!(app.input_mode(), InputMode::Hover);
    assert_eq!(app.hover_text(), Some("def load(path: str) -> int"));
    press(&mut app, KeyCode::Esc, view);
    assert_eq!(app.input_mode(), InputMode::Normal);

    // `gd` lands on the definition, which is a row of this diff.
    press(&mut app, KeyCode::Char('g'), view);
    press(&mut app, KeyCode::Char('d'), view);
    settle(&mut app, view);
    assert_eq!(app.input_mode(), InputMode::Normal);
    let position = app
        .review_controller
        .snapshot(view)
        .selected_position
        .clone()
        .unwrap();
    assert_eq!(position.new_line, Some(1));

    // `gr` with two results opens the list; Enter jumps to the selected one.
    press(&mut app, KeyCode::Char('g'), view);
    press(&mut app, KeyCode::Char('r'), view);
    settle(&mut app, view);
    assert_eq!(app.input_mode(), InputMode::References);
    let entries = app.reference_entries().unwrap().to_vec();
    assert_eq!(entries[0].0, "src/app.py:1");
    assert_eq!(entries[1], ("src/app.py:4".into(), "x = load('a')".into()));
    press(&mut app, KeyCode::Char('j'), view);
    press(&mut app, KeyCode::Enter, view);
    assert_eq!(app.input_mode(), InputMode::Normal);
    let position = app
        .review_controller
        .snapshot(view)
        .selected_position
        .clone()
        .unwrap();
    assert_eq!(position.new_line, Some(4));
}

#[test]
fn lsp_keys_without_a_source_tree_explain_instead_of_hanging() {
    let mut app = App::new_with_config(vec![python_diff()], &ResolvedConfig::default(), false);
    let view = Viewport {
        width: 160,
        height: 20,
    };
    press(&mut app, KeyCode::Char('K'), view);
    assert_eq!(app.input_mode(), InputMode::Message);
    assert_eq!(
        app.lsp_message().map(|(title, _)| title.as_str()),
        Some("Language server unavailable")
    );
    press(&mut app, KeyCode::Enter, view);
    assert_eq!(app.input_mode(), InputMode::Normal);
    assert_eq!(app.lsp_message(), None);
}
