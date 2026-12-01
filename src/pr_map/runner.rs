use std::ffi::OsString;
use std::io;
use std::time::Duration;

use crate::input::sanitize_terminal_text;
use crate::process::command::{CaptureLimits, CommandExecutor, CommandRequest};

use super::MapError;
use super::model::Provider;

const MODEL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MODEL_STDOUT_LIMIT: usize = 2 * 1024 * 1024;
const MODEL_STDERR_LIMIT: usize = 64 * 1024;
const STDERR_TAIL_CHARS: usize = 2_000;

/// Sends one prompt to a model and returns its final reply text.
pub trait ModelRunner {
    fn complete(&mut self, prompt: &str) -> Result<String, MapError>;
}

/// Runs the model through the account-routing launchers: `cs` for Claude and `cx` for Codex.
/// The prompt always goes through stdin so large hunk indexes never hit argv limits.
pub struct CliModelRunner<E> {
    provider: Provider,
    executor: E,
}

impl<E> CliModelRunner<E> {
    pub fn new(provider: Provider, executor: E) -> Self {
        Self { provider, executor }
    }

    pub fn into_executor(self) -> E {
        self.executor
    }
}

pub fn model_argv(provider: Provider) -> Vec<&'static str> {
    match provider {
        // The PR title, body and diff are untrusted, so Claude gets no built-in tools and no MCP
        // servers: the task is text in, JSON out.
        Provider::Claude => vec![
            "cs",
            "run",
            "-p",
            "--output-format",
            "text",
            "--tools",
            "",
            "--strict-mcp-config",
        ],
        Provider::Codex => vec![
            "cx",
            "run",
            "--",
            "exec",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "-",
        ],
    }
}

impl<E: CommandExecutor> ModelRunner for CliModelRunner<E> {
    fn complete(&mut self, prompt: &str) -> Result<String, MapError> {
        let argv = model_argv(self.provider);
        let tool = argv[0];
        let result = self
            .executor
            .execute(CommandRequest {
                argv: argv.iter().map(OsString::from).collect(),
                env: Vec::new(),
                stdin: Some(prompt.as_bytes().to_vec()),
                inherit_stdio: false,
                limits: Some(CaptureLimits::new(
                    MODEL_STDOUT_LIMIT,
                    MODEL_STDERR_LIMIT,
                    MODEL_TIMEOUT,
                )),
            })
            .map_err(|source| {
                if source.kind() == io::ErrorKind::NotFound {
                    MapError::MissingTool {
                        tool,
                        purpose: provider_purpose(self.provider),
                    }
                } else {
                    MapError::Model {
                        provider: self.provider,
                        detail: source.to_string(),
                    }
                }
            })?;
        let stderr = stderr_tail(&result.stderr);
        if result.timed_out {
            return Err(MapError::Model {
                provider: self.provider,
                detail: format!(
                    "timed out after {} seconds{stderr}",
                    MODEL_TIMEOUT.as_secs()
                ),
            });
        }
        if result.stdout_truncated {
            return Err(MapError::Model {
                provider: self.provider,
                detail: "reply exceeded the output limit".into(),
            });
        }
        if result.code != Some(0) {
            let status = result
                .code
                .map_or_else(|| "signal".into(), |code| code.to_string());
            return Err(MapError::Model {
                provider: self.provider,
                detail: format!("`{tool}` exited with status {status}{stderr}"),
            });
        }
        String::from_utf8(result.stdout).map_err(|_| MapError::Model {
            provider: self.provider,
            detail: "reply was not valid UTF-8".into(),
        })
    }
}

fn provider_purpose(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "runs Claude for --provider claude",
        Provider::Codex => "runs Codex for --provider codex",
    }
}

fn stderr_tail(stderr: &[u8]) -> String {
    let text = sanitize_terminal_text(&String::from_utf8_lossy(stderr), false);
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let count = text.chars().count();
    let tail = text
        .chars()
        .skip(count.saturating_sub(STDERR_TAIL_CHARS))
        .collect::<String>();
    format!(": {tail}")
}
