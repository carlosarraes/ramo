use std::ffi::OsString;
use std::io;
use std::time::Duration;

use crate::process::command::{CaptureLimits, CommandExecutor, CommandRequest};

use super::MapError;
use super::model::Forge;

const SSH_G_TIMEOUT: Duration = Duration::from_secs(3);
const SSH_G_STDOUT_LIMIT: usize = 64 * 1024;
const SSH_G_STDERR_LIMIT: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeRemote {
    pub forge: Forge,
    pub remote: String,
    pub host: String,
    pub slug: String,
}

/// Splits a git remote URL into `(host, owner/repo)`. Handles scp-style ssh
/// (`git@host:owner/repo.git`) and URL forms (`ssh://`, `https://`, `git://`) with optional
/// user and port.
pub fn parse_remote_url(url: &str) -> Option<(String, String)> {
    let url = url.trim();
    let (authority, path) = if let Some((_, rest)) = url.split_once("://") {
        rest.split_once('/')?
    } else {
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        (authority, path)
    };
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?.to_ascii_lowercase();
    let slug = path
        .trim_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    if host.is_empty() || slug.is_empty() || !slug.contains('/') {
        return None;
    }
    Some((host, slug.to_owned()))
}

pub fn forge_for_host(host: &str) -> Option<Forge> {
    match host {
        "github.com" | "ssh.github.com" | "www.github.com" => Some(Forge::Github),
        "bitbucket.org" | "www.bitbucket.org" => Some(Forge::Bitbucket),
        _ => None,
    }
}

/// Reads the `hostname` line from `ssh -G` output. Fail closed on a missing or empty value.
pub fn hostname_from_ssh_g(output: &str) -> Option<String> {
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if !key.eq_ignore_ascii_case("hostname") {
            continue;
        }
        let host = parts.next()?.trim_matches('"').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        return Some(host);
    }
    None
}

fn is_safe_ssh_host_alias(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Resolves an SSH config host alias with `ssh -G`. Fail closed on any error, timeout, unsafe
/// host string, or missing hostname line.
pub fn resolve_ssh_hostname(host: &str, executor: &mut dyn CommandExecutor) -> Option<String> {
    if !is_safe_ssh_host_alias(host) {
        return None;
    }
    let result = executor
        .execute(CommandRequest {
            argv: ["ssh", "-G", host].map(OsString::from).to_vec(),
            env: Vec::new(),
            stdin: None,
            inherit_stdio: false,
            limits: Some(CaptureLimits::new(
                SSH_G_STDOUT_LIMIT,
                SSH_G_STDERR_LIMIT,
                SSH_G_TIMEOUT,
            )),
        })
        .ok()?;
    if result.timed_out || result.code != Some(0) || result.stdout_truncated {
        return None;
    }
    hostname_from_ssh_g(&String::from_utf8_lossy(&result.stdout))
}

/// Picks `origin` when it exists, otherwise the first listed remote, and resolves its forge.
pub fn detect_forge(remotes: &[(String, String)]) -> Result<ForgeRemote, MapError> {
    detect_forge_with(remotes, |_| None)
}

/// Like [`detect_forge`], but when the remote host is not a known forge host, `resolve_host` can
/// map an SSH config alias (for example `github-tenkaha`) to `github.com` or `bitbucket.org`.
/// Returning `None` or an unknown hostname is a closed failure: the original host is reported.
pub fn detect_forge_with(
    remotes: &[(String, String)],
    mut resolve_host: impl FnMut(&str) -> Option<String>,
) -> Result<ForgeRemote, MapError> {
    let (name, url) = remotes
        .iter()
        .find(|(name, _)| name == "origin")
        .or_else(|| remotes.first())
        .ok_or(MapError::NoRemote)?;
    let (host, slug) = parse_remote_url(url).ok_or_else(|| MapError::UnknownForge {
        remote: name.clone(),
        host: url.clone(),
    })?;
    let (forge, host) = if let Some(forge) = forge_for_host(&host) {
        (forge, host)
    } else if let Some(resolved) = resolve_host(&host) {
        match forge_for_host(&resolved) {
            Some(forge) => (forge, resolved),
            None => {
                return Err(MapError::UnknownForge {
                    remote: name.clone(),
                    host,
                });
            }
        }
    } else {
        return Err(MapError::UnknownForge {
            remote: name.clone(),
            host,
        });
    };
    Ok(ForgeRemote {
        forge,
        remote: name.clone(),
        host,
        slug,
    })
}

/// Lists `(name, fetch URL)` pairs in the order `git remote -v` prints them.
pub fn list_remotes(executor: &mut dyn CommandExecutor) -> Result<Vec<(String, String)>, MapError> {
    let result = executor
        .execute(CommandRequest {
            argv: ["git", "remote", "-v"].map(OsString::from).to_vec(),
            env: Vec::new(),
            stdin: None,
            inherit_stdio: false,
            limits: Some(CaptureLimits::new(
                256 * 1024,
                8 * 1024,
                Duration::from_secs(10),
            )),
        })
        .map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                MapError::MissingTool {
                    tool: "git",
                    purpose: "reads the repository remotes",
                }
            } else {
                MapError::Io(source)
            }
        })?;
    if result.code != Some(0) {
        return Err(MapError::NoRemote);
    }
    let text = String::from_utf8_lossy(&result.stdout);
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(url)) = (fields.next(), fields.next()) else {
            continue;
        };
        if fields.next() == Some("(push)") || remotes.iter().any(|(known, _)| known == name) {
            continue;
        }
        remotes.push((name.to_owned(), url.to_owned()));
    }
    Ok(remotes)
}
