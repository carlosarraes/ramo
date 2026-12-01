use std::ffi::OsString;
use std::io;
use std::time::Duration;

use serde::Deserialize;

use crate::github::{GithubCli, GithubError, GithubPullRequestSource};
use crate::input::sanitize_terminal_text;
use crate::process::command::{CaptureLimits, CommandExecutor, CommandRequest};
use crate::remote_review::PullRequestReviewContext;

use super::MapError;
use super::forge::ForgeRemote;
use super::model::Forge;

const BT_METADATA_LIMIT: usize = 1024 * 1024;
const BT_DIFF_LIMIT: usize = 32 * 1024 * 1024;
const BT_STDERR_LIMIT: usize = 8 * 1024;
const BT_METADATA_TIMEOUT: Duration = Duration::from_secs(30);
const BT_DIFF_TIMEOUT: Duration = Duration::from_secs(60);

/// Everything `ramo map` needs from the forge for one pull request.
#[derive(Debug, Clone)]
pub struct PrSnapshot {
    pub forge: Forge,
    pub repository: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub head_sha: String,
    pub base_ref: String,
    pub head_ref: String,
    pub diff: String,
    /// Present for GitHub, where the review UI can fetch file context through `gh`.
    pub github: Option<PullRequestReviewContext>,
}

pub fn load_snapshot(
    remote: &ForgeRemote,
    number: u64,
    executor: &mut dyn CommandExecutor,
) -> Result<PrSnapshot, MapError> {
    match remote.forge {
        Forge::Github => load_github(number, executor),
        Forge::Bitbucket => load_bitbucket(remote, number, executor),
    }
}

fn load_github(number: u64, executor: &mut dyn CommandExecutor) -> Result<PrSnapshot, MapError> {
    let mut github = GithubCli::new(executor);
    let context = github.resolve_pr(number).map_err(github_error)?;
    let diff = github.load_diff(number).map_err(github_error)?;
    Ok(PrSnapshot {
        forge: Forge::Github,
        repository: context.repository.clone(),
        number,
        title: context.title.clone(),
        body: context.body.clone(),
        head_sha: context.captured_revision.clone(),
        base_ref: context.base_ref.clone(),
        head_ref: context.head_ref.clone(),
        diff,
        github: Some(context),
    })
}

fn github_error(error: GithubError) -> MapError {
    match error {
        GithubError::MissingCli => MapError::MissingTool {
            tool: "gh",
            purpose: "loads GitHub pull requests (install GitHub CLI and run `gh auth login`)",
        },
        error => MapError::Forge(error.to_string()),
    }
}

#[derive(Deserialize)]
struct BtView {
    pull_request: BtPullRequest,
}

#[derive(Deserialize)]
struct BtPullRequest {
    title: String,
    #[serde(default)]
    description: Option<String>,
    source: BtEndpoint,
    destination: BtEndpoint,
}

#[derive(Deserialize)]
struct BtEndpoint {
    #[serde(default)]
    commit: Option<BtCommit>,
    #[serde(default)]
    branch: Option<BtBranch>,
}

#[derive(Deserialize)]
struct BtCommit {
    hash: String,
}

#[derive(Deserialize)]
struct BtBranch {
    name: String,
}

fn load_bitbucket(
    remote: &ForgeRemote,
    number: u64,
    executor: &mut dyn CommandExecutor,
) -> Result<PrSnapshot, MapError> {
    let id = number.to_string();
    let view = run_bt(
        executor,
        &["pr", "view", &id, "-o", "json"],
        BT_METADATA_LIMIT,
        BT_METADATA_TIMEOUT,
        "view the Bitbucket pull request",
    )?;
    let view: BtView = serde_json::from_str(&view)
        .map_err(|error| MapError::Forge(format!("`bt pr view` returned invalid JSON: {error}")))?;
    let pull_request = view.pull_request;
    let head_sha = pull_request
        .source
        .commit
        .map(|commit| commit.hash)
        .filter(|hash| !hash.trim().is_empty())
        .ok_or_else(|| {
            MapError::Forge("`bt pr view` did not report the source commit hash".into())
        })?;
    let base_ref = pull_request
        .destination
        .branch
        .map(|branch| branch.name)
        .unwrap_or_default();
    let head_ref = pull_request
        .source
        .branch
        .map(|branch| branch.name)
        .unwrap_or_default();
    let diff = run_bt(
        executor,
        &["pr", "diff", &id, "--no-color", "--include-tests"],
        BT_DIFF_LIMIT,
        BT_DIFF_TIMEOUT,
        "load the Bitbucket pull request diff",
    )?;
    Ok(PrSnapshot {
        forge: Forge::Bitbucket,
        repository: remote.slug.clone(),
        number,
        title: pull_request.title,
        body: pull_request.description.unwrap_or_default(),
        head_sha,
        base_ref,
        head_ref,
        diff,
        github: None,
    })
}

fn run_bt(
    executor: &mut dyn CommandExecutor,
    arguments: &[&str],
    stdout_limit: usize,
    timeout: Duration,
    operation: &str,
) -> Result<String, MapError> {
    let mut argv = vec![OsString::from("bt")];
    argv.extend(arguments.iter().map(OsString::from));
    let result = executor
        .execute(CommandRequest {
            argv,
            env: Vec::new(),
            stdin: None,
            inherit_stdio: false,
            limits: Some(CaptureLimits::new(stdout_limit, BT_STDERR_LIMIT, timeout)),
        })
        .map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                MapError::MissingTool {
                    tool: "bt",
                    purpose: "loads Bitbucket pull requests",
                }
            } else {
                MapError::Io(source)
            }
        })?;
    if result.timed_out {
        return Err(MapError::Forge(format!("failed to {operation}: timed out")));
    }
    if result.stdout_truncated {
        return Err(MapError::Forge(format!(
            "failed to {operation}: output too large"
        )));
    }
    if result.code != Some(0) {
        let stderr = sanitize_terminal_text(&String::from_utf8_lossy(&result.stderr), false);
        return Err(MapError::Forge(format!(
            "failed to {operation} (`bt` exited with status {}): {}",
            result
                .code
                .map_or_else(|| "signal".into(), |code| code.to_string()),
            stderr.trim()
        )));
    }
    String::from_utf8(result.stdout)
        .map_err(|_| MapError::Forge(format!("failed to {operation}: invalid UTF-8")))
}
