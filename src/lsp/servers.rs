//! Which language server handles a file, where its binary lives, and how it is started.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::rpc::{RpcClient, RpcError, ServerEvent};
use super::uri::path_to_uri;
use crate::process::command::{CaptureLimits, CommandExecutor, CommandRequest};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Python,
    TypeScript,
    Rust,
}

impl Language {
    pub fn for_path(path: &str) -> Option<Self> {
        let extension = Path::new(path)
            .extension()
            .and_then(OsStr::to_str)?
            .to_ascii_lowercase();
        match extension.as_str() {
            "py" | "pyi" => Some(Self::Python),
            "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Some(Self::TypeScript),
            "rs" => Some(Self::Rust),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Python => "Python",
            Self::TypeScript => "TypeScript/JavaScript",
            Self::Rust => "Rust",
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            Self::Python => "pyright-langserver",
            Self::TypeScript => "vtsls",
            Self::Rust => "rust-analyzer",
        }
    }

    pub fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Python | Self::TypeScript => &["--stdio"],
            Self::Rust => &[],
        }
    }

    /// The `languageId` sent with `textDocument/didOpen`.
    pub fn language_id(self, path: &str) -> &'static str {
        let extension = Path::new(path)
            .extension()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        match self {
            Self::Python => "python",
            Self::Rust => "rust",
            Self::TypeScript => match extension.as_str() {
                "tsx" => "typescriptreact",
                "jsx" => "javascriptreact",
                "js" | "mjs" | "cjs" => "javascript",
                _ => "typescript",
            },
        }
    }

    /// Files that mark a project root, nearest first.
    fn root_markers(self) -> &'static [&'static str] {
        match self {
            Self::Python => &[
                "pyproject.toml",
                "setup.cfg",
                "setup.py",
                "pyrightconfig.json",
            ],
            Self::TypeScript => &["tsconfig.json", "jsconfig.json", "package.json"],
            Self::Rust => &["Cargo.toml"],
        }
    }

    /// Settings served to `workspace/configuration` and pushed after `initialized`. Python
    /// mirrors the reviewer's editor setup so diagnostics stay limited to open files.
    ///
    /// Pull request heads are code someone else wrote, so their settings turn off what would
    /// run it: rust-analyzer build scripts, proc macros and `cargo check`, and tsserver plugins.
    pub fn settings(self, options: &ServerSettings) -> Value {
        match self {
            Self::Python => {
                let mut python = json!({
                    "analysis": {
                        "diagnosticMode": "openFilesOnly",
                        "typeCheckingMode": "basic",
                        "autoSearchPaths": true,
                        "useLibraryCodeForTypes": true,
                    }
                });
                if let Some(interpreter) = &options.python {
                    python["pythonPath"] = Value::String(interpreter.to_string_lossy().into());
                }
                json!({ "python": python })
            }
            Self::TypeScript if options.untrusted => json!({
                "typescript": {"tsserver": {"pluginPaths": []}},
                "vtsls": {"autoUseWorkspaceTsdk": false},
            }),
            Self::Rust if options.untrusted => json!({
                "rust-analyzer": {
                    "cargo": {"buildScripts": {"enable": false}},
                    "procMacro": {"enable": false},
                    "checkOnSave": false,
                }
            }),
            Self::TypeScript | Self::Rust => json!({}),
        }
    }

    /// rust-analyzer reads its configuration from `initializationOptions` before it asks for
    /// `workspace/configuration`, so the same section is sent there too.
    fn initialization_options(self, options: &ServerSettings) -> Value {
        match self {
            Self::Rust => self.settings(options)["rust-analyzer"].clone(),
            Self::Python | Self::TypeScript => Value::Null,
        }
    }

    /// Environment pinned for a pull request head. A `rust-toolchain.toml` (which may name a
    /// toolchain `path`) or `.cargo/config.toml` (`build.rustc`, wrappers) in the head would
    /// otherwise choose the binaries `cargo metadata` runs.
    fn environment(self, options: &ServerSettings) -> Vec<(String, String)> {
        if self != Self::Rust || !options.untrusted {
            return Vec::new();
        }
        let mut environment = vec![
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("CARGO_BUILD_RUSTC".into(), "rustc".into()),
            ("CARGO_BUILD_RUSTC_WRAPPER".into(), String::new()),
            ("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER".into(), String::new()),
            ("RUSTC_WRAPPER".into(), String::new()),
            ("RUSTC_WORKSPACE_WRAPPER".into(), String::new()),
        ];
        if let Some(toolchain) = &options.rust_toolchain {
            environment.push(("RUSTUP_TOOLCHAIN".into(), toolchain.clone()));
        }
        environment
    }
}

/// How a server is configured for one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerSettings {
    /// The workspace is a pull request head rather than the reviewer's own checkout.
    pub untrusted: bool,
    /// The interpreter pyright runs. Only ever taken from the reviewer's checkout.
    pub python: Option<PathBuf>,
    /// The reviewer's own active toolchain, pinned for rust-analyzer on a pull request head.
    pub rust_toolchain: Option<String>,
}

pub fn venv_python(root: &Path) -> Option<PathBuf> {
    let venv = root.join(".venv");
    [
        venv.join("bin").join("python"),
        venv.join("Scripts").join("python.exe"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// The project root a server should use for `file`: the nearest directory under `workspace`
/// holding one of the language's markers, or `workspace` itself. Rust takes the outermost
/// `Cargo.toml` so a workspace member does not hide the rest of the cargo workspace.
pub fn project_root(language: Language, workspace: &Path, file: &Path) -> PathBuf {
    let has_marker = |directory: &Path| {
        language
            .root_markers()
            .iter()
            .any(|marker| directory.join(marker).exists())
    };
    let mut ancestors = file
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(|directory| directory.starts_with(workspace));
    let found = if language == Language::Rust {
        ancestors.filter(|directory| has_marker(directory)).last()
    } else {
        ancestors.find(|directory| has_marker(directory))
    };
    found.map_or_else(|| workspace.to_path_buf(), Path::to_path_buf)
}

/// `~/.local/share/nvim/mason/bin`, where mason installs language servers for Neovim.
pub fn mason_bin_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| {
        home.join(".local")
            .join("share")
            .join("nvim")
            .join("mason")
            .join("bin")
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingServer {
    pub language: Language,
    pub searched_mason: Option<PathBuf>,
}

impl std::fmt::Display for MissingServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "No {} language server: `{}` was not found on PATH",
            self.language.name(),
            self.language.binary()
        )?;
        match &self.searched_mason {
            Some(directory) => write!(formatter, " or in {}", directory.display()),
            None => Ok(()),
        }
    }
}

/// Searches each directory of `path_env`, then `mason`, for the language's binary. `usable`
/// vets a candidate; it exists so a rustup proxy without the component can be skipped.
pub fn discover_server(
    language: Language,
    path_env: Option<&OsStr>,
    mason: Option<&Path>,
    usable: &mut dyn FnMut(&Path) -> bool,
) -> Result<PathBuf, MissingServer> {
    let directories = path_env
        .map(|value| std::env::split_paths(value).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(mason.map(Path::to_path_buf));
    for directory in directories {
        for name in executable_names(language.binary()) {
            let candidate = directory.join(&name);
            if candidate.is_file() && usable(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(MissingServer {
        language,
        searched_mason: mason.map(Path::to_path_buf),
    })
}

fn executable_names(binary: &str) -> Vec<OsString> {
    if cfg!(windows) {
        ["exe", "cmd", "bat"]
            .iter()
            .map(|extension| OsString::from(format!("{binary}.{extension}")))
            .collect()
    } else {
        vec![OsString::from(binary)]
    }
}

/// Rejects the rustup proxy that answers `Unknown binary 'rust-analyzer'` when the component is
/// not installed for the active toolchain. Other servers are trusted as found.
pub fn server_is_usable(
    language: Language,
    candidate: &Path,
    executor: &mut dyn CommandExecutor,
) -> bool {
    if language != Language::Rust {
        return true;
    }
    let Ok(result) = executor.execute(CommandRequest {
        argv: vec![candidate.as_os_str().to_owned(), "--version".into()],
        env: Vec::new(),
        stdin: None,
        inherit_stdio: false,
        limits: Some(CaptureLimits::new(
            16 * 1024,
            16 * 1024,
            Duration::from_secs(10),
        )),
    }) else {
        return false;
    };
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    rust_analyzer_version_is_real(result.code, &output)
}

pub fn rust_analyzer_version_is_real(code: Option<i32>, output: &str) -> bool {
    code == Some(0) && !output.contains("Unknown binary") && output.contains("rust-analyzer")
}

pub fn initialize_params(root: &Path, initialization_options: &Value) -> Value {
    let uri = path_to_uri(root);
    let name = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "workspace".into());
    let mut params = json!({
        "processId": std::process::id(),
        "clientInfo": {"name": "ramo", "version": env!("CARGO_PKG_VERSION")},
        "rootUri": uri,
        "rootPath": root.to_string_lossy(),
        "workspaceFolders": [{"uri": uri, "name": name}],
        "capabilities": {
            "general": {"positionEncodings": ["utf-16"]},
            "window": {"workDoneProgress": true},
            "workspace": {"configuration": true, "workspaceFolders": true},
            "textDocument": {
                "synchronization": {"didSave": false, "dynamicRegistration": false},
                "hover": {"contentFormat": ["plaintext", "markdown"]},
                "definition": {"linkSupport": true},
                "references": {},
            },
        },
    });
    if !initialization_options.is_null() {
        params["initializationOptions"] = initialization_options.clone();
    }
    params
}

/// A running, initialized language server.
pub struct LanguageServer {
    pub language: Language,
    pub root: PathBuf,
    options: ServerSettings,
    client: RpcClient,
    child: Option<Child>,
    opened: Vec<PathBuf>,
}

impl LanguageServer {
    pub fn spawn(
        language: Language,
        binary: &Path,
        root: &Path,
        options: &ServerSettings,
    ) -> io::Result<Self> {
        let mut child = Command::new(binary)
            .args(language.arguments())
            .envs(language.environment(options))
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let client = RpcClient::new(stdout, stdin, language.settings(options));
        Ok(Self {
            language,
            root: root.to_path_buf(),
            options: options.clone(),
            client,
            child: Some(child),
            opened: Vec::new(),
        })
    }

    /// For tests: a server already connected through `client`, with no process to manage.
    pub fn from_client(
        language: Language,
        root: &Path,
        options: &ServerSettings,
        client: RpcClient,
    ) -> Self {
        Self {
            language,
            root: root.to_path_buf(),
            options: options.clone(),
            client,
            child: None,
            opened: Vec::new(),
        }
    }

    pub fn initialize(&mut self, timeout: Duration) -> Result<(), RpcError> {
        let initialization_options = self.language.initialization_options(&self.options);
        self.client.request(
            "initialize",
            initialize_params(&self.root, &initialization_options),
            timeout,
        )?;
        self.client.notify("initialized", json!({}))?;
        let settings = self.language.settings(&self.options);
        if settings.as_object().is_some_and(|map| !map.is_empty()) {
            self.client.notify(
                "workspace/didChangeConfiguration",
                json!({"settings": settings}),
            )?;
        }
        Ok(())
    }

    /// Opens `path` once per session with the bytes currently on disk.
    pub fn ensure_open(&mut self, path: &Path, text: &str) -> Result<(), RpcError> {
        if self.opened.iter().any(|opened| opened == path) {
            return Ok(());
        }
        let display = path.to_string_lossy();
        self.client.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": path_to_uri(path),
                    "languageId": self.language.language_id(&display),
                    "version": 1,
                    "text": text,
                }
            }),
        )?;
        self.opened.push(path.to_path_buf());
        Ok(())
    }

    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.client.request(method, params, timeout)
    }

    pub fn drain_events(&self) -> Vec<ServerEvent> {
        self.client.drain_events()
    }

    /// `shutdown` then `exit`, and a kill for a process that outlives `grace`.
    pub fn shutdown(&mut self, grace: Duration) {
        let _ = self.client.request("shutdown", Value::Null, grace);
        let _ = self.client.notify("exit", Value::Null);
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for LanguageServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_follow_extensions() {
        assert_eq!(Language::for_path("a/b.py"), Some(Language::Python));
        assert_eq!(Language::for_path("x.TSX"), Some(Language::TypeScript));
        assert_eq!(Language::for_path("x.mjs"), Some(Language::TypeScript));
        assert_eq!(Language::for_path("src/lib.rs"), Some(Language::Rust));
        assert_eq!(Language::for_path("README.md"), None);
        assert_eq!(Language::TypeScript.language_id("a.jsx"), "javascriptreact");
    }

    #[test]
    fn rustup_proxy_without_component_is_rejected() {
        assert!(!rust_analyzer_version_is_real(
            Some(1),
            "error: Unknown binary 'rust-analyzer' in official toolchain 'stable'"
        ));
        assert!(!rust_analyzer_version_is_real(
            Some(0),
            "error: Unknown binary 'rust-analyzer'"
        ));
        assert!(rust_analyzer_version_is_real(
            Some(0),
            "rust-analyzer 1.97.0 (2d8144b 2026-07-07)"
        ));
    }

    #[test]
    fn pull_request_heads_disable_code_execution_in_servers() {
        let untrusted = ServerSettings {
            untrusted: true,
            python: None,
            rust_toolchain: Some("stable".into()),
        };
        let rust = Language::Rust.settings(&untrusted);
        assert_eq!(
            rust["rust-analyzer"]["cargo"]["buildScripts"]["enable"],
            false
        );
        assert_eq!(rust["rust-analyzer"]["procMacro"]["enable"], false);
        assert_eq!(rust["rust-analyzer"]["checkOnSave"], false);
        assert_eq!(
            Language::Rust.initialization_options(&untrusted),
            rust["rust-analyzer"]
        );
        let environment = Language::Rust.environment(&untrusted);
        assert!(environment.contains(&("RUSTUP_TOOLCHAIN".into(), "stable".into())));
        assert!(environment.contains(&("RUSTC_WRAPPER".into(), String::new())));
        assert!(environment.contains(&("CARGO_NET_OFFLINE".into(), "true".into())));
        assert_eq!(
            Language::TypeScript.settings(&untrusted)["typescript"]["tsserver"]["pluginPaths"],
            json!([])
        );
        let trusted = ServerSettings::default();
        assert_eq!(Language::Rust.settings(&trusted), json!({}));
        assert!(Language::Rust.environment(&trusted).is_empty());
    }

    #[test]
    fn python_settings_match_the_editor_setup() {
        let settings = Language::Python.settings(&ServerSettings::default());
        assert!(settings["python"].get("pythonPath").is_none());
        let analysis = &settings["python"]["analysis"];
        assert_eq!(analysis["diagnosticMode"], "openFilesOnly");
        assert_eq!(analysis["typeCheckingMode"], "basic");
        assert_eq!(analysis["autoSearchPaths"], true);
        assert_eq!(analysis["useLibraryCodeForTypes"], true);
    }
}
