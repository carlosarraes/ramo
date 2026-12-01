//! A detached git worktree at a pull request's head commit, so language servers can read the
//! head version without touching the reviewer's branch or working tree.
//!
//! Layout: `<cache>/ramo/lsp/<sanitized repository>/<head sha>`, plus `<sha>.<pid>.lock` files
//! naming the ramo processes using a worktree and a `<sha>.last-used` stamp for age-based GC.
//!
//! Fetching never moves `HEAD`: the head lands in `refs/ramo/lsp/pr-<n>`. GitHub serves
//! `refs/pull/<n>/head`. Bitbucket Server serves `refs/pull-requests/<n>/from`; Bitbucket Cloud
//! has no pull request refs, so its source branch is fetched instead. A fetch of the bare commit
//! id is the last resort, which hosts allow for reachable full SHAs.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::pr_map::cache::sanitize_component;
use crate::pr_map::model::Forge;
use crate::process::command::{CaptureLimits, CommandExecutor, CommandRequest};

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Directories a language server needs but git does not track, linked from the main checkout.
const SHARED_DIRECTORIES: &[&str] = &[".venv", "node_modules"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestHead {
    /// Top level of the checkout ramo was launched from.
    pub repo_dir: PathBuf,
    pub forge: Forge,
    pub repository: String,
    pub number: u64,
    /// Full on GitHub, often a 12-character prefix on Bitbucket.
    pub head_sha: String,
    pub head_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Materialized {
    pub path: PathBuf,
    pub sha: String,
    pub reused: bool,
    pub linked: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeError {
    NoRemote,
    Fetch { head: String, detail: String },
    Git(String),
    Io(String),
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRemote => formatter.write_str("the repository has no git remote to fetch from"),
            Self::Fetch { head, detail } => {
                write!(formatter, "could not fetch the PR head {head}: {detail}")
            }
            Self::Git(detail) | Self::Io(detail) => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for WorktreeError {}

/// `$XDG_CACHE_HOME/ramo/lsp`, falling back to `~/.cache/ramo/lsp`.
pub fn lsp_cache_root() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| dirs::home_dir().map(|home| home.join(".cache")))?;
    Some(base.join("ramo").join("lsp"))
}

pub fn repository_cache_dir(cache_root: &Path, repository: &str) -> PathBuf {
    cache_root.join(sanitize_component(repository))
}

struct Git<'a> {
    executor: &'a mut dyn CommandExecutor,
}

const GIT_STDOUT_LIMIT: usize = 1024 * 1024;
/// Room for listing every tracked file of a large repository.
const FILE_LIST_LIMIT: usize = 64 * 1024 * 1024;

struct GitOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

impl Git<'_> {
    fn run(&mut self, directory: &Path, arguments: &[&str], timeout: Duration) -> GitOutput {
        self.run_limited(directory, arguments, timeout, GIT_STDOUT_LIMIT)
    }

    fn run_limited(
        &mut self,
        directory: &Path,
        arguments: &[&str],
        timeout: Duration,
        stdout_limit: usize,
    ) -> GitOutput {
        let mut argv = vec![
            OsString::from("git"),
            OsString::from("-C"),
            directory.as_os_str().to_owned(),
        ];
        argv.extend(arguments.iter().map(OsString::from));
        self.run_argv_limited(argv, timeout, stdout_limit)
    }

    fn run_argv(&mut self, argv: Vec<OsString>, timeout: Duration) -> GitOutput {
        self.run_argv_limited(argv, timeout, GIT_STDOUT_LIMIT)
    }

    /// Truncated output counts as a failure: a partial answer is never read as a whole one.
    fn run_argv_limited(
        &mut self,
        argv: Vec<OsString>,
        timeout: Duration,
        stdout_limit: usize,
    ) -> GitOutput {
        let result = self.executor.execute(CommandRequest {
            argv,
            // A fetch must fail rather than wait for credentials the TUI cannot collect.
            env: vec![("GIT_TERMINAL_PROMPT".into(), "0".into())],
            stdin: None,
            inherit_stdio: false,
            limits: Some(CaptureLimits::new(stdout_limit, 64 * 1024, timeout)),
        });
        match result {
            Ok(result) => GitOutput {
                success: result.code == Some(0) && !result.timed_out && !result.stdout_truncated,
                stdout: String::from_utf8_lossy(&result.stdout).trim().to_owned(),
                stderr: if result.timed_out {
                    "timed out".into()
                } else if result.stdout_truncated {
                    "output too large".into()
                } else {
                    String::from_utf8_lossy(&result.stderr).trim().to_owned()
                },
            },
            Err(error) => GitOutput {
                success: false,
                stdout: String::new(),
                stderr: error.to_string(),
            },
        }
    }

    fn resolve_commit(&mut self, directory: &Path, revision: &str) -> Option<String> {
        let spec = format!("{revision}^{{commit}}");
        let output = self.run(
            directory,
            &["rev-parse", "--verify", "--quiet", &spec],
            GIT_TIMEOUT,
        );
        (output.success && !output.stdout.is_empty()).then_some(output.stdout)
    }
}

fn pick_remote(git: &mut Git<'_>, repo_dir: &Path) -> Option<String> {
    let output = git.run(repo_dir, &["remote"], GIT_TIMEOUT);
    if !output.success {
        return None;
    }
    let remotes: Vec<&str> = output.stdout.lines().map(str::trim).collect();
    remotes
        .iter()
        .find(|name| **name == "origin")
        .or_else(|| remotes.first())
        .map(|name| (*name).to_owned())
}

/// The refspec sources to try, in order, for this forge.
pub fn fetch_sources(head: &PullRequestHead) -> Vec<String> {
    let mut sources = match head.forge {
        Forge::Github => vec![format!("refs/pull/{}/head", head.number)],
        Forge::Bitbucket => vec![format!("refs/pull-requests/{}/from", head.number)],
    };
    if !head.head_ref.trim().is_empty() {
        sources.push(format!("refs/heads/{}", head.head_ref.trim()));
    }
    sources
}

fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|character| character.is_ascii_hexdigit())
}

/// Makes sure the head commit exists locally, fetching only into `refs/ramo/lsp/`.
fn ensure_head_commit(git: &mut Git<'_>, head: &PullRequestHead) -> Result<String, WorktreeError> {
    let wanted = head.head_sha.trim();
    if let Some(sha) = git.resolve_commit(&head.repo_dir, wanted) {
        return Ok(sha);
    }
    let remote = pick_remote(git, &head.repo_dir).ok_or(WorktreeError::NoRemote)?;
    let local_ref = format!("refs/ramo/lsp/pr-{}", head.number);
    let mut last_error = String::from("no fetch attempted");
    for source in fetch_sources(head) {
        let refspec = format!("+{source}:{local_ref}");
        let output = git.run(
            &head.repo_dir,
            &["fetch", "--no-tags", "--quiet", &remote, &refspec],
            FETCH_TIMEOUT,
        );
        if !output.success {
            last_error = output.stderr;
            continue;
        }
        if let Some(sha) = git.resolve_commit(&head.repo_dir, wanted) {
            return Ok(sha);
        }
        last_error = format!("{source} no longer contains {wanted}");
    }
    if is_full_sha(wanted) {
        let output = git.run(
            &head.repo_dir,
            &["fetch", "--no-tags", "--quiet", &remote, wanted],
            FETCH_TIMEOUT,
        );
        if output.success
            && let Some(sha) = git.resolve_commit(&head.repo_dir, wanted)
        {
            return Ok(sha);
        }
        if !output.success {
            last_error = output.stderr;
        }
    }
    Err(WorktreeError::Fetch {
        head: wanted.to_owned(),
        detail: last_error,
    })
}

/// Fetches the head if needed, then reuses or creates the detached worktree for it.
pub fn materialize(
    head: &PullRequestHead,
    cache_root: &Path,
    executor: &mut dyn CommandExecutor,
) -> Result<Materialized, WorktreeError> {
    let mut git = Git { executor };
    let sha = ensure_head_commit(&mut git, head)?;
    let path = repository_cache_dir(cache_root, &head.repository).join(&sha);
    let mut reused = false;
    if path.exists() {
        let current = git.resolve_commit(&path, "HEAD");
        let toplevel = git.run(&path, &["rev-parse", "--show-toplevel"], GIT_TIMEOUT);
        let is_own_worktree = toplevel.success && same_path(Path::new(&toplevel.stdout), &path);
        if is_own_worktree && current.as_deref() == Some(sha.as_str()) {
            reused = true;
        } else if is_own_worktree {
            return Err(WorktreeError::Git(format!(
                "{} is not at {sha}; remove it and retry",
                path.display()
            )));
        } else {
            // A directory git no longer knows, such as one left by an interrupted add.
            git.run(&head.repo_dir, &["worktree", "prune"], GIT_TIMEOUT);
            remove_cache_dir(cache_root, &path)?;
        }
    }
    if !reused {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| WorktreeError::Io(error.to_string()))?;
        }
        let target = path.to_string_lossy().into_owned();
        let output = git.run(
            &head.repo_dir,
            &["worktree", "add", "--detach", "--quiet", &target, &sha],
            GIT_TIMEOUT,
        );
        if !output.success {
            return Err(WorktreeError::Git(format!(
                "git worktree add failed: {}",
                output.stderr
            )));
        }
    }
    let linked = link_shared_dirs(&head.repo_dir, &path);
    Ok(Materialized {
        path,
        sha,
        reused,
        linked,
    })
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Links `.venv` and `node_modules` from the main checkout into the worktree, at the top level
/// and one directory down. An existing entry in the worktree, real or a link, is left alone.
pub fn link_shared_dirs(main: &Path, worktree: &Path) -> Vec<PathBuf> {
    let mut parents = vec![PathBuf::new()];
    if let Ok(entries) = fs::read_dir(main) {
        let mut children: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| PathBuf::from(entry.file_name()))
            .filter(|name| {
                let name = name.to_string_lossy();
                !name.starts_with('.') && !SHARED_DIRECTORIES.contains(&name.as_ref())
            })
            .collect();
        children.sort();
        parents.extend(children);
    }
    let mut linked = Vec::new();
    for parent in parents {
        for name in SHARED_DIRECTORIES {
            let relative = parent.join(name);
            let source = main.join(&relative);
            let destination = worktree.join(&relative);
            // The head controls the worktree's contents: a committed symlink in place of a
            // parent directory must not lead the link outside the worktree.
            if !source.is_dir() || !is_real_dir_inside(worktree, &worktree.join(&parent)) {
                continue;
            }
            if fs::symlink_metadata(&destination).is_ok() {
                continue;
            }
            if symlink_dir(&source, &destination).is_ok() {
                linked.push(relative);
            }
        }
    }
    linked
}

fn is_real_dir_inside(root: &Path, directory: &Path) -> bool {
    let is_real_dir =
        fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_dir());
    let inside = match (root.canonicalize(), directory.canonicalize()) {
        (Ok(root), Ok(directory)) => directory.starts_with(root),
        _ => false,
    };
    is_real_dir && inside
}

#[cfg(unix)]
fn symlink_dir(source: &Path, destination: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(source, destination)
}

#[cfg(windows)]
fn symlink_dir(source: &Path, destination: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(source, destination)
}

/// File names rust-analyzer reads as its own configuration or project model, which can name
/// commands to run (`overrideCommand`, `rust-project.json` runnables).
const RUST_ANALYZER_CONFIG_NAMES: &[&str] = &[
    "rust-analyzer.toml",
    ".rust-analyzer.toml",
    "rust-project.json",
    ".rust-project.json",
];

/// An ASCII view of a path component for comparing against config names, as a
/// case-insensitive filesystem would see it. Letters fold to lowercase, including non-ASCII
/// characters whose case mapping is ASCII (`ſ` is `s`, the Kelvin sign is `k`), and the
/// trailing dots and spaces Windows ignores are dropped.
pub fn fold_component(component: &str) -> String {
    let folded: String = component
        .chars()
        .map(|character| {
            if character.is_ascii() {
                return character.to_ascii_lowercase();
            }
            character
                .to_lowercase()
                .chain(character.to_uppercase())
                .find(char::is_ascii)
                .map_or(character, |ascii| ascii.to_ascii_lowercase())
        })
        .collect();
    folded.trim_end_matches(['.', ' ']).to_owned()
}

/// Whether one tracked entry lets a head choose what rust-analyzer or its cargo runs. Any
/// symlink is refused: where it resolves cannot be judged from its name, and it could make a
/// config appear under a path the name check never sees.
pub fn is_rust_config_override(mode: &str, path: &str) -> bool {
    if mode == "120000" {
        return true;
    }
    let parts: Vec<String> = path.split('/').map(fold_component).collect();
    let name = parts.last().map(String::as_str).unwrap_or_default();
    let in_cargo_dir = parts.len() >= 2 && parts[parts.len() - 2] == ".cargo";
    (in_cargo_dir && (name == "config" || name == "config.toml"))
        || RUST_ANALYZER_CONFIG_NAMES.contains(&name)
}

/// Tracked entries in a head that let it choose what rust-analyzer's cargo runs: cargo config
/// (`build.rustc`, wrappers, credential providers, aliases) and rust-analyzer's own config and
/// project files. Environment pinning cannot cover all of these, so their presence keeps
/// rust-analyzer from starting on the head.
pub fn rust_config_overrides(
    worktree: &Path,
    executor: &mut dyn CommandExecutor,
) -> Result<Vec<String>, WorktreeError> {
    let mut git = Git { executor };
    let output = git.run_limited(
        worktree,
        &["ls-files", "-s", "-z"],
        GIT_TIMEOUT,
        FILE_LIST_LIMIT,
    );
    if !output.success {
        return Err(WorktreeError::Git(format!(
            "could not list the head's files: {}",
            output.stderr
        )));
    }
    // Each record is `<mode> <object> <stage>\t<path>`, NUL-terminated.
    let mut found: Vec<String> = output
        .stdout
        .split('\0')
        .filter_map(|record| {
            let (meta, path) = record.split_once('\t')?;
            let mode = meta.split_whitespace().next()?;
            is_rust_config_override(mode, path).then(|| path.to_owned())
        })
        .collect();
    found.dedup();
    Ok(found)
}

/// Deletes a directory only when it sits strictly inside the cache root.
fn remove_cache_dir(cache_root: &Path, path: &Path) -> Result<(), WorktreeError> {
    if !path.starts_with(cache_root) || path == cache_root {
        return Err(WorktreeError::Io(format!(
            "refusing to remove {} outside {}",
            path.display(),
            cache_root.display()
        )));
    }
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(WorktreeError::Io(error.to_string()))
        }
        _ => Ok(()),
    }
}

/// Marks a worktree as used by this process until dropped, so GC in another ramo skips it.
pub struct InUseGuard {
    lock: PathBuf,
}

impl Drop for InUseGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock);
    }
}

fn lock_path(worktree: &Path, pid: u32) -> Option<PathBuf> {
    let name = worktree.file_name()?.to_string_lossy().into_owned();
    Some(worktree.with_file_name(format!("{name}.{pid}.lock")))
}

fn stamp_path(worktree: &Path) -> Option<PathBuf> {
    let name = worktree.file_name()?.to_string_lossy().into_owned();
    Some(worktree.with_file_name(format!("{name}.last-used")))
}

pub fn mark_in_use(worktree: &Path) -> io::Result<InUseGuard> {
    let lock = lock_path(worktree, std::process::id())
        .ok_or_else(|| io::Error::other("worktree path has no name"))?;
    fs::write(&lock, std::process::id().to_string())?;
    if let Some(stamp) = stamp_path(worktree) {
        let _ = fs::write(stamp, "");
    }
    Ok(InUseGuard { lock })
}

/// True while any live ramo process holds a lock on the worktree.
pub fn in_use(worktree: &Path) -> bool {
    let (Some(parent), Some(name)) = (worktree.parent(), worktree.file_name()) else {
        return false;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = file_name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".lock"))
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            return false;
        };
        if process_alive(pid) {
            true
        } else {
            let _ = fs::remove_file(entry.path());
            false
        }
    })
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 checks existence without delivering anything; EPERM still means it exists.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn process_alive(_pid: u32) -> bool {
    true
}

fn worktree_dirs(repository_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(repository_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs
}

fn remove_worktree(git: &mut Git<'_>, cache_root: &Path, path: &Path) -> Result<(), WorktreeError> {
    if !path.starts_with(cache_root) || path == cache_root {
        return Err(WorktreeError::Io(format!(
            "refusing to remove {} outside {}",
            path.display(),
            cache_root.display()
        )));
    }
    let common = git.run(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        GIT_TIMEOUT,
    );
    if common.success {
        let target = path.as_os_str().to_owned();
        git.run_argv(
            vec![
                "git".into(),
                format!("--git-dir={}", common.stdout).into(),
                "worktree".into(),
                "remove".into(),
                "--force".into(),
                target,
            ],
            GIT_TIMEOUT,
        );
    }
    remove_cache_dir(cache_root, path)?;
    if let Some(stamp) = stamp_path(path) {
        let _ = fs::remove_file(stamp);
    }
    if common.success {
        git.run_argv(
            vec![
                "git".into(),
                format!("--git-dir={}", common.stdout).into(),
                "worktree".into(),
                "prune".into(),
            ],
            GIT_TIMEOUT,
        );
    }
    Ok(())
}

/// Removes this repository's worktrees for other head commits, unless another ramo uses them.
/// Called when a pull request is opened at `keep_sha`, since an older head is rarely revisited.
pub fn collect_previous_heads(
    cache_root: &Path,
    repository: &str,
    keep_sha: &str,
    executor: &mut dyn CommandExecutor,
) -> Vec<PathBuf> {
    let mut git = Git { executor };
    let mut removed = Vec::new();
    for path in worktree_dirs(&repository_cache_dir(cache_root, repository)) {
        if path.file_name().is_some_and(|name| name == keep_sha) || in_use(&path) {
            continue;
        }
        if remove_worktree(&mut git, cache_root, &path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

/// Removes cached worktrees of every repository that are orphaned (git lost track of them) or
/// unused for longer than `max_age`, skipping any held by a live ramo process.
pub fn collect_stale(
    cache_root: &Path,
    max_age: Duration,
    executor: &mut dyn CommandExecutor,
) -> Vec<PathBuf> {
    let mut git = Git { executor };
    let now = SystemTime::now();
    let mut removed = Vec::new();
    for repository_dir in worktree_dirs(cache_root) {
        for path in worktree_dirs(&repository_dir) {
            if in_use(&path) {
                continue;
            }
            let orphaned = !git
                .run(&path, &["rev-parse", "--git-dir"], GIT_TIMEOUT)
                .success;
            let last_used = stamp_path(&path)
                .and_then(|stamp| fs::metadata(stamp).ok())
                .or_else(|| fs::metadata(&path).ok())
                .and_then(|metadata| metadata.modified().ok());
            let expired = last_used
                .and_then(|time| now.duration_since(time).ok())
                .is_some_and(|age| age > max_age);
            if (orphaned || expired) && remove_worktree(&mut git, cache_root, &path).is_ok() {
                removed.push(path);
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(forge: Forge, head_ref: &str) -> PullRequestHead {
        PullRequestHead {
            repo_dir: PathBuf::from("/repo"),
            forge,
            repository: "acme/app".into(),
            number: 42,
            head_sha: "abc123".into(),
            head_ref: head_ref.into(),
        }
    }

    #[test]
    fn github_fetches_the_pull_ref_then_the_branch() {
        assert_eq!(
            fetch_sources(&head(Forge::Github, "feature")),
            ["refs/pull/42/head", "refs/heads/feature"]
        );
    }

    #[test]
    fn bitbucket_tries_server_refs_then_the_source_branch() {
        assert_eq!(
            fetch_sources(&head(Forge::Bitbucket, "feature/x")),
            ["refs/pull-requests/42/from", "refs/heads/feature/x"]
        );
        assert_eq!(
            fetch_sources(&head(Forge::Bitbucket, "")),
            ["refs/pull-requests/42/from"]
        );
    }

    #[test]
    fn rust_config_detection_covers_case_unicode_symlinks_and_project_files() {
        let file = "100644";
        for path in [
            ".cargo/config",
            "crates/a/.cargo/config.toml",
            ".Cargo/Config.TOML",
            ".cargo./config.toml ",
            "rust-analyzer.toml",
            "x/.rust-analyzer.toml",
            "rust-project.json",
            "Rust-Project.JSON",
            "ru\u{17f}t-project.json",
            ".cargo/config.toml\u{2e}",
        ] {
            assert!(is_rust_config_override(file, path), "{path}");
        }
        for path in [
            "Cargo.toml",
            "src/config.rs",
            "config.toml",
            "docs/cargo/config.md",
        ] {
            assert!(!is_rust_config_override(file, path), "{path}");
        }
        assert!(is_rust_config_override("120000", "docs/latest"));
        assert_eq!(fold_component("\u{212a}ey"), "key");
    }

    #[test]
    fn removal_is_refused_outside_the_cache_root() {
        let root = Path::new("/cache/ramo/lsp");
        assert!(remove_cache_dir(root, Path::new("/home/user/repo")).is_err());
        assert!(remove_cache_dir(root, root).is_err());
    }
}
