use std::ffi::OsString;
use std::io;
use std::time::Duration;

use crate::process::command::{CaptureLimits, CommandExecutor, CommandRequest};

use super::MapError;
use super::model::Forge;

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

/// Picks `origin` when it exists, otherwise the first listed remote, and resolves its forge.
pub fn detect_forge(remotes: &[(String, String)]) -> Result<ForgeRemote, MapError> {
    let (name, url) = remotes
        .iter()
        .find(|(name, _)| name == "origin")
        .or_else(|| remotes.first())
        .ok_or(MapError::NoRemote)?;
    let (host, slug) = parse_remote_url(url).ok_or_else(|| MapError::UnknownForge {
        remote: name.clone(),
        host: url.clone(),
    })?;
    let forge = forge_for_host(&host).ok_or_else(|| MapError::UnknownForge {
        remote: name.clone(),
        host: host.clone(),
    })?;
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
