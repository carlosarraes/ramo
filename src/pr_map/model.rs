use serde::{Deserialize, Serialize};

/// Bumped whenever a field is removed or changes meaning. Adding optional fields keeps the version.
pub const PR_MAP_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Forge {
    Github,
    Bitbucket,
}

impl Forge {
    pub fn label(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Bitbucket => "Bitbucket",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Pi,
    Claude,
    Codex,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChapterKind {
    Core,
    Support,
    Tests,
    Mechanical,
}

impl ChapterKind {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "core" => Self::Core,
            "tests" | "test" => Self::Tests,
            "mechanical" => Self::Mechanical,
            _ => Self::Support,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Support => "support",
            Self::Tests => "tests",
            Self::Mechanical => "mechanical",
        }
    }
}

/// One reviewable unit of the diff. `hunk_index` is the position of the hunk inside its file in
/// the unified diff; it is `None` for a file that has no hunks (binary, pure rename, mode change),
/// which is mapped as a single whole-file entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkRef {
    pub id: String,
    pub file: String,
    pub previous_file: Option<String>,
    pub hunk_index: Option<usize>,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub id: String,
    pub title: String,
    pub why: String,
    pub kind: ChapterKind,
    pub hunk_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrMap {
    pub schema_version: u32,
    pub forge: Forge,
    pub repository: String,
    pub pull_request: u64,
    pub title: String,
    pub head_sha: String,
    pub base_ref: String,
    pub provider: Provider,
    pub generated_at: String,
    pub chapters: Vec<Chapter>,
    pub hunks: Vec<HunkRef>,
}

impl PrMap {
    pub fn hunk(&self, id: &str) -> Option<&HunkRef> {
        self.hunks.iter().find(|hunk| hunk.id == id)
    }

    pub fn chapter(&self, id: &str) -> Option<&Chapter> {
        self.chapters.iter().find(|chapter| chapter.id == id)
    }
}
