use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::model::{PR_MAP_SCHEMA_VERSION, PrMap};

/// Map JSON and reviewed-chapter marks, one pair of files per repository, pull request and head.
#[derive(Debug, Clone)]
pub struct MapCache {
    directory: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ReviewedMarks {
    reviewed: Vec<String>,
}

impl MapCache {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// `$XDG_CACHE_HOME/ramo/maps`, falling back to `~/.cache/ramo/maps` on every platform.
    pub fn discover() -> Option<Self> {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| dirs::home_dir().map(|home| home.join(".cache")))?;
        Some(Self::new(base.join("ramo").join("maps")))
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn map_path(&self, repository: &str, number: u64, head_sha: &str) -> PathBuf {
        self.directory
            .join(format!("{}.json", stem(repository, number, head_sha)))
    }

    pub fn reviewed_path(&self, repository: &str, number: u64, head_sha: &str) -> PathBuf {
        self.directory.join(format!(
            "{}.reviewed.json",
            stem(repository, number, head_sha)
        ))
    }

    /// The chat conversation for this map, kept beside it so the two can be found together.
    pub fn chat_path(&self, repository: &str, number: u64, head_sha: &str) -> PathBuf {
        self.directory
            .join(format!("{}.chat.json", stem(repository, number, head_sha)))
    }

    /// A missing, unreadable or older-schema file is a miss, never an error.
    pub fn load_map(&self, repository: &str, number: u64, head_sha: &str) -> Option<PrMap> {
        let text = fs::read_to_string(self.map_path(repository, number, head_sha)).ok()?;
        let map: PrMap = serde_json::from_str(&text).ok()?;
        (map.schema_version == PR_MAP_SCHEMA_VERSION && map.head_sha == head_sha).then_some(map)
    }

    pub fn save_map(&self, map: &PrMap) -> io::Result<()> {
        let path = self.map_path(&map.repository, map.pull_request, &map.head_sha);
        let text = serde_json::to_string_pretty(map).map_err(io::Error::other)?;
        write_atomically(&path, text.as_bytes())
    }

    pub fn load_reviewed(&self, repository: &str, number: u64, head_sha: &str) -> Vec<String> {
        fs::read_to_string(self.reviewed_path(repository, number, head_sha))
            .ok()
            .and_then(|text| serde_json::from_str::<ReviewedMarks>(&text).ok())
            .map(|marks| marks.reviewed)
            .unwrap_or_default()
    }

    pub fn save_reviewed(
        &self,
        repository: &str,
        number: u64,
        head_sha: &str,
        reviewed: &[String],
    ) -> io::Result<()> {
        let marks = ReviewedMarks {
            reviewed: reviewed.to_vec(),
        };
        let text = serde_json::to_string_pretty(&marks).map_err(io::Error::other)?;
        write_atomically(
            &self.reviewed_path(repository, number, head_sha),
            text.as_bytes(),
        )
    }

    /// Chapter ids change when a map is regenerated, so marks for the old map are discarded.
    pub fn clear_reviewed(&self, repository: &str, number: u64, head_sha: &str) -> io::Result<()> {
        match fs::remove_file(self.reviewed_path(repository, number, head_sha)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

fn stem(repository: &str, number: u64, head_sha: &str) -> String {
    format!(
        "{}-{number}-{}",
        sanitize_component(repository),
        sanitize_component(head_sha)
    )
}

/// Makes `value` safe as one path component: anything but ASCII alphanumerics, `.`, `-` and `_`
/// becomes `_`, and leading dots are dropped.
pub fn sanitize_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_start_matches('.')
        .to_owned()
}

fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, path)
}
