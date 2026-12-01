//! `ramo map`: an AI "chapters" map of a pull request. The map is a serializable artifact
//! ([`model::PrMap`]) kept separate from rendering; the review UI and `--json` both consume it.

pub mod cache;
pub mod chapters;
pub mod forge;
pub mod index;
pub mod model;
pub mod runner;
pub mod source;

use std::collections::HashMap;
use std::fmt;
use std::io;

use crate::diff::model::{DiffFile, FileStats, LineType};
use crate::diff::parser::parse_unified_diff;
use crate::process::command::CommandExecutor;
use crate::review_map::{ChapterEntry, ChapterFileEntry};

use cache::MapCache;
use model::{Chapter, HunkRef, PR_MAP_SCHEMA_VERSION, PrMap, Provider};
use runner::ModelRunner;
use source::PrSnapshot;

#[derive(Debug)]
pub enum MapError {
    NoRemote,
    UnknownForge {
        remote: String,
        host: String,
    },
    MissingTool {
        tool: &'static str,
        purpose: &'static str,
    },
    Forge(String),
    EmptyDiff {
        number: u64,
    },
    InvalidDiff {
        number: u64,
    },
    Model {
        provider: Provider,
        detail: String,
    },
    InvalidModelReply {
        provider: Provider,
        detail: String,
    },
    Io(io::Error),
}

impl fmt::Display for MapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRemote => formatter.write_str(
                "no git remote found; run `ramo map` inside a clone of a GitHub or Bitbucket repository",
            ),
            Self::UnknownForge { remote, host } => write!(
                formatter,
                "remote `{remote}` points at `{host}`, which is not a supported forge; `ramo map` supports github.com and bitbucket.org"
            ),
            Self::MissingTool { tool, purpose } => write!(
                formatter,
                "`{tool}` was not found on PATH; it {purpose}. Install it and retry"
            ),
            Self::Forge(message) => formatter.write_str(message),
            Self::EmptyDiff { number } => write!(formatter, "pull request #{number} has no diff"),
            Self::InvalidDiff { number } => {
                write!(
                    formatter,
                    "pull request #{number} returned a diff with no files"
                )
            }
            Self::Model { provider, detail } => {
                write!(formatter, "mapping with {} failed: {detail}", provider.name())
            }
            Self::InvalidModelReply { provider, detail } => write!(
                formatter,
                "{} did not return a usable chapter map after one retry: {detail}",
                provider.name()
            ),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for MapError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapRequest {
    pub number: u64,
    pub provider: Provider,
    pub refresh: bool,
}

#[derive(Debug, Clone)]
pub struct PreparedMap {
    pub snapshot: PrSnapshot,
    pub files: Vec<DiffFile>,
    pub map: PrMap,
    pub reviewed: Vec<String>,
    /// False when the map came from the cache and no model ran.
    pub generated: bool,
}

/// Loads the pull request from the forge of the current repository, then reuses the cached map
/// for its head commit or asks the model for a new one. `status` receives progress lines meant
/// for stderr.
pub fn prepare_map(
    request: MapRequest,
    executor: &mut dyn CommandExecutor,
    runner: &mut dyn ModelRunner,
    cache: Option<&MapCache>,
    status: &mut dyn FnMut(&str),
) -> Result<PreparedMap, MapError> {
    let remotes = forge::list_remotes(executor)?;
    let remote =
        forge::detect_forge_with(&remotes, |host| forge::resolve_ssh_hostname(host, executor))?;
    let snapshot = source::load_snapshot(&remote, request.number, executor)?;
    if snapshot.diff.trim().is_empty() {
        return Err(MapError::EmptyDiff {
            number: request.number,
        });
    }
    let files = parse_unified_diff(&snapshot.diff);
    if files.is_empty() {
        return Err(MapError::InvalidDiff {
            number: request.number,
        });
    }
    let hunks = index::build_hunk_refs(&files);

    if !request.refresh
        && let Some(cache) = cache
        && let Some(map) = cache.load_map(&snapshot.repository, snapshot.number, &snapshot.head_sha)
        && map.hunks == hunks
    {
        let reviewed =
            cache.load_reviewed(&snapshot.repository, snapshot.number, &snapshot.head_sha);
        return Ok(PreparedMap {
            snapshot,
            files,
            map,
            reviewed,
            generated: false,
        });
    }

    status(&format!(
        "mapping {} PR #{} with {}...",
        snapshot.forge.label(),
        snapshot.number,
        request.provider.name()
    ));
    let chapters = generate_chapters(runner, request.provider, &snapshot, &files, &hunks)?;
    let map = PrMap {
        schema_version: PR_MAP_SCHEMA_VERSION,
        forge: snapshot.forge,
        repository: snapshot.repository.clone(),
        pull_request: snapshot.number,
        title: snapshot.title.clone(),
        head_sha: snapshot.head_sha.clone(),
        base_ref: snapshot.base_ref.clone(),
        provider: request.provider,
        generated_at: crate::session::session_timestamp(),
        chapters,
        hunks,
    };
    if let Some(cache) = cache {
        let saved = cache.save_map(&map).and_then(|()| {
            cache.clear_reviewed(&snapshot.repository, snapshot.number, &snapshot.head_sha)
        });
        if let Err(error) = saved {
            status(&format!(
                "could not write the map cache in {}: {error}",
                cache.directory().display()
            ));
        }
    }
    Ok(PreparedMap {
        snapshot,
        files,
        map,
        reviewed: Vec::new(),
        generated: true,
    })
}

fn generate_chapters(
    runner: &mut dyn ModelRunner,
    provider: Provider,
    snapshot: &PrSnapshot,
    files: &[DiffFile],
    hunks: &[HunkRef],
) -> Result<Vec<Chapter>, MapError> {
    let hunk_index = index::render_hunk_index(files, hunks, index::DEFAULT_INDEX_BUDGET);
    let prompt = chapters::build_prompt(&snapshot.title, &snapshot.body, &hunk_index);
    let reply = runner.complete(&prompt)?;
    let response = match chapters::parse_response(&reply) {
        Ok(response) => response,
        Err(problem) => {
            let retry = runner.complete(&chapters::corrective_prompt(&prompt, &problem))?;
            chapters::parse_response(&retry)
                .map_err(|detail| MapError::InvalidModelReply { provider, detail })?
        }
    };
    Ok(chapters::validate_chapters(response, hunks))
}

/// The JSON printed by `ramo map --json`.
pub fn render_json(map: &PrMap) -> String {
    serde_json::to_string_pretty(map).expect("a PrMap always serializes")
}

/// Chapter rows for the Review Map pane, with per-file children in chapter order.
pub fn chapter_entries(map: &PrMap) -> Vec<ChapterEntry> {
    map.chapters
        .iter()
        .map(|chapter| {
            let mut files: Vec<ChapterFileEntry> = Vec::new();
            for hunk in chapter.hunk_ids.iter().filter_map(|id| map.hunk(id)) {
                let entry = match files.iter_mut().find(|file| file.path == hunk.file) {
                    Some(entry) => entry,
                    None => {
                        files.push(ChapterFileEntry {
                            path: hunk.file.clone(),
                            hunks: 0,
                            additions: 0,
                            deletions: 0,
                        });
                        files.last_mut().expect("just pushed")
                    }
                };
                entry.hunks += 1;
                entry.additions += hunk.additions;
                entry.deletions += hunk.deletions;
            }
            ChapterEntry {
                id: chapter.id.clone(),
                title: chapter.title.clone(),
                why: chapter.why.clone(),
                kind: chapter.kind,
                hunk_count: chapter.hunk_ids.len(),
                additions: files.iter().map(|file| file.additions).sum(),
                deletions: files.iter().map(|file| file.deletions).sum(),
                files,
            }
        })
        .collect()
}

/// The diff restricted to one chapter: files in the order the chapter first touches them, each
/// keeping only the chapter's hunks (in diff order) with stats recomputed from those hunks.
pub fn chapter_files(map: &PrMap, files: &[DiffFile], chapter_id: &str) -> Vec<DiffFile> {
    let Some(chapter) = map.chapter(chapter_id) else {
        return Vec::new();
    };
    let mut order: Vec<&str> = Vec::new();
    let mut selected: HashMap<&str, (bool, Vec<usize>)> = HashMap::new();
    for hunk in chapter.hunk_ids.iter().filter_map(|id| map.hunk(id)) {
        let entry = selected.entry(hunk.file.as_str()).or_insert_with(|| {
            order.push(hunk.file.as_str());
            (false, Vec::new())
        });
        match hunk.hunk_index {
            Some(index) => entry.1.push(index),
            None => entry.0 = true,
        }
    }
    order
        .into_iter()
        .filter_map(|path| {
            let file = files.iter().find(|file| file.path == path)?;
            let (whole, mut indices) = selected.remove(path)?;
            let mut file = file.clone();
            if !whole {
                indices.sort_unstable();
                indices.dedup();
                file.hunks = indices
                    .into_iter()
                    .filter_map(|index| file.hunks.get(index).cloned())
                    .collect();
                file.stats = hunk_stats(&file);
            }
            Some(file)
        })
        .collect()
}

fn hunk_stats(file: &DiffFile) -> FileStats {
    let mut stats = FileStats::default();
    for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
        match line.kind {
            LineType::Addition => stats.additions += 1,
            LineType::Deletion => stats.deletions += 1,
            LineType::Context => {}
        }
    }
    stats
}

/// What the review UI keeps for `ramo map`: the full diff, the map, and where reviewed-chapter
/// marks are persisted.
pub struct ChapterSession {
    pub map: PrMap,
    pub files: Vec<DiffFile>,
    pub cache: Option<MapCache>,
}

impl ChapterSession {
    pub fn save_reviewed(&self, reviewed: &[String]) -> io::Result<()> {
        match &self.cache {
            Some(cache) => cache.save_reviewed(
                &self.map.repository,
                self.map.pull_request,
                &self.map.head_sha,
                reviewed,
            ),
            None => Ok(()),
        }
    }
}
