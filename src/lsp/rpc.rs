//! A small synchronous JSON-RPC client for the Language Server Protocol over any byte stream.
//!
//! The server's stdout is read on a dedicated thread. Responses are routed to the request that
//! is waiting for them through a per-request channel, so a caller blocks only on its own reply
//! and can give up after a timeout without leaving the reader stuck.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

pub fn write_message(writer: &mut dyn Write, value: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(value).map_err(io::Error::other)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Reads one framed message. `Ok(None)` is a clean end of stream between messages.
pub fn read_message(reader: &mut dyn BufRead) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return if saw_header {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream ended inside a message header",
                ))
            } else {
                Ok(None)
            };
        }
        saw_header = true;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = Some(value.trim().parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
            })?);
        }
    }
    let length = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "message without Content-Length")
    })?;
    if length > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message larger than the client accepts",
        ));
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    Timeout,
    Closed,
    Server { code: i64, message: String },
    Io(String),
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => formatter.write_str("timed out"),
            Self::Closed => formatter.write_str("the language server exited"),
            Self::Server { code, message } => write!(formatter, "{message} (code {code})"),
            Self::Io(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for RpcError {}

/// What the server said on its own, outside any request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerEvent {
    /// A `$/progress` title or message, used to explain why a request is slow.
    Progress(String),
    Closed,
}

type PendingMap = HashMap<i64, Sender<Result<Value, RpcError>>>;

pub struct RpcClient {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    pending: Arc<Mutex<PendingMap>>,
    closed: Arc<AtomicBool>,
    next_id: i64,
    events: Receiver<ServerEvent>,
    reader: Option<JoinHandle<()>>,
}

impl RpcClient {
    /// `configuration` answers the server's `workspace/configuration` pulls: each requested
    /// `section` is looked up as a dotted path inside it.
    pub fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        configuration: Value,
    ) -> Self {
        let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(writer)));
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let (events_sender, events) = mpsc::channel();
        let reader = {
            let writer = Arc::clone(&writer);
            let pending = Arc::clone(&pending);
            let closed = Arc::clone(&closed);
            std::thread::Builder::new()
                .name("ramo-lsp-reader".into())
                .spawn(move || {
                    read_loop(
                        BufReader::new(reader),
                        &writer,
                        &pending,
                        &events_sender,
                        &configuration,
                    );
                    // Mark closed before failing the pending requests, so a request registered
                    // after the drain sees the flag instead of waiting for its timeout.
                    closed.store(true, Ordering::SeqCst);
                    fail_pending(&pending, &events_sender);
                })
                .expect("spawn the language server reader thread")
        };
        Self {
            writer,
            pending,
            closed,
            next_id: 1,
            events,
            reader: Some(reader),
        }
    }

    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let (sender, receiver) = mpsc::channel();
        self.pending
            .lock()
            .map_err(|_| RpcError::Closed)?
            .insert(id, sender);
        if self.closed.load(Ordering::SeqCst) {
            self.forget(id);
            return Err(RpcError::Closed);
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = self.send(&message) {
            self.forget(id);
            return Err(error);
        }
        match receiver.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                self.forget(id);
                let _ = self.notify("$/cancelRequest", json!({"id": id}));
                Err(RpcError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(RpcError::Closed),
        }
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    pub fn drain_events(&self) -> Vec<ServerEvent> {
        self.events.try_iter().collect()
    }

    fn send(&self, message: &Value) -> Result<(), RpcError> {
        let mut writer = self.writer.lock().map_err(|_| RpcError::Closed)?;
        write_message(writer.as_mut(), message).map_err(|error| match error.kind() {
            io::ErrorKind::BrokenPipe => RpcError::Closed,
            _ => RpcError::Io(error.to_string()),
        })
    }

    fn forget(&self, id: i64) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&id);
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        // The reader ends once the server closes its stdout. Joining here would hang on a server
        // that ignores `exit`, so the thread is detached and the owner kills the process.
        drop(self.reader.take());
    }
}

fn read_loop(
    mut reader: impl BufRead,
    writer: &Mutex<Box<dyn Write + Send>>,
    pending: &Mutex<PendingMap>,
    events: &Sender<ServerEvent>,
    configuration: &Value,
) {
    while let Ok(Some(message)) = read_message(&mut reader) {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").cloned();
        match (method, id) {
            (Some(method), Some(id)) => {
                let result = answer_server_request(method, message.get("params"), configuration);
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                if let Ok(mut writer) = writer.lock() {
                    let _ = write_message(writer.as_mut(), &reply);
                }
            }
            (Some(method), None) => {
                if method == "$/progress"
                    && let Some(text) = progress_text(message.get("params"))
                {
                    let _ = events.send(ServerEvent::Progress(text));
                }
            }
            (None, Some(id)) => {
                let Some(id) = id.as_i64() else { continue };
                let sender = pending.lock().ok().and_then(|mut map| map.remove(&id));
                if let Some(sender) = sender {
                    let result = match message.get("error") {
                        Some(error) => Err(RpcError::Server {
                            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                            message: error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("request failed")
                                .to_owned(),
                        }),
                        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = sender.send(result);
                }
            }
            (None, None) => {}
        }
    }
}

fn fail_pending(pending: &Mutex<PendingMap>, events: &Sender<ServerEvent>) {
    if let Ok(mut pending) = pending.lock() {
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(RpcError::Closed));
        }
    }
    let _ = events.send(ServerEvent::Closed);
}

/// Servers ask the client for settings and for permission to show progress. Anything else gets
/// a `null` result, which every request ramo might receive accepts.
fn answer_server_request(method: &str, params: Option<&Value>, configuration: &Value) -> Value {
    match method {
        "workspace/configuration" => {
            let items = params
                .and_then(|params| params.get("items"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let section = item.get("section").and_then(Value::as_str).unwrap_or("");
                        configuration_section(configuration, section)
                    })
                    .collect(),
            )
        }
        "workspace/workspaceFolders" => Value::Array(Vec::new()),
        _ => Value::Null,
    }
}

pub fn configuration_section(configuration: &Value, section: &str) -> Value {
    if section.is_empty() {
        return configuration.clone();
    }
    section
        .split('.')
        .try_fold(configuration, |value, key| value.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

fn progress_text(params: Option<&Value>) -> Option<String> {
    let value = params?.get("value")?;
    let kind = value.get("kind").and_then(Value::as_str)?;
    if kind == "end" {
        return None;
    }
    let title = value.get("title").and_then(Value::as_str);
    let message = value.get("message").and_then(Value::as_str);
    let text = match (title, message) {
        (Some(title), Some(message)) => format!("{title}: {message}"),
        (Some(text), None) | (None, Some(text)) => text.to_owned(),
        (None, None) => return None,
    };
    Some(match value.get("percentage").and_then(Value::as_u64) {
        Some(percentage) => format!("{text} ({percentage}%)"),
        None => text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buffer = Vec::new();
        write_message(&mut buffer, &json!({"jsonrpc": "2.0", "id": 1})).unwrap();
        assert!(buffer.starts_with(b"Content-Length: 24\r\n\r\n"));
        let mut reader = io::Cursor::new(buffer);
        assert_eq!(
            read_message(&mut reader).unwrap(),
            Some(json!({"jsonrpc": "2.0", "id": 1}))
        );
        assert_eq!(read_message(&mut reader).unwrap(), None);
    }

    #[test]
    fn extra_headers_are_ignored() {
        let body = br#"{"id":3}"#;
        let mut frame = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        frame.extend_from_slice(body);
        let mut reader = io::Cursor::new(frame);
        assert_eq!(read_message(&mut reader).unwrap(), Some(json!({"id": 3})));
    }

    #[test]
    fn truncated_header_is_an_error() {
        let mut reader = io::Cursor::new(b"Content-Length: 4\r\n".to_vec());
        assert!(read_message(&mut reader).is_err());
    }

    #[test]
    fn configuration_sections_follow_dotted_paths() {
        let configuration = json!({"python": {"analysis": {"typeCheckingMode": "basic"}}});
        assert_eq!(
            configuration_section(&configuration, "python.analysis"),
            json!({"typeCheckingMode": "basic"})
        );
        assert_eq!(
            configuration_section(&configuration, "missing"),
            Value::Null
        );
    }

    #[test]
    fn progress_reports_title_message_and_percentage() {
        let params = json!({"token": 1, "value": {"kind": "report", "title": "Indexing", "message": "crates", "percentage": 40}});
        assert_eq!(
            progress_text(Some(&params)).as_deref(),
            Some("Indexing: crates (40%)")
        );
        let end = json!({"token": 1, "value": {"kind": "end"}});
        assert_eq!(progress_text(Some(&end)), None);
    }
}
