//! Files marked viewed with `v`, kept across restarts for one review target.
//!
//! Each target (repository + branch + diff spec) owns one JSON file, so two ramo instances on
//! different branches never write the same file. A file stays viewed only while its diff hashes
//! the same as when it was marked; line numbers and blob ids are left out of the hash so a
//! rebase that shifts hunks without touching their lines keeps the mark.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::core::input::{ReviewInput, VcsId};
use crate::diff::model::{DiffFile, FileChangeKind, LineType};
use crate::input::ReloadPlan;

pub const VIEWED_STORE_VERSION: u32 = 1;
const MAX_ENTRY_BYTES: u64 = 4 * 1024 * 1024;
const STALE_AFTER: Duration = Duration::from_secs(90 * 24 * 60 * 60);
const SLUG_MAX: usize = 60;

static TEMPORARY_ID: AtomicU64 = AtomicU64::new(0);

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a, because the std hasher is allowed to change between Rust releases and these hashes
/// are written to disk.
#[derive(Debug, Clone, Copy)]
struct Fnv1a(u64);

impl Fnv1a {
    fn new() -> Self {
        Self(FNV_OFFSET)
    }

    fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
        self
    }

    /// Length-prefixed so that ("ab", "c") and ("a", "bc") hash differently.
    fn field(&mut self, text: &str) -> &mut Self {
        self.bytes(&(text.len() as u64).to_le_bytes())
            .bytes(text.as_bytes())
    }

    fn hex(self) -> String {
        format!("{:016x}", self.0)
    }
}

pub fn fnv1a_hex(text: &str) -> String {
    let mut hasher = Fnv1a::new();
    hasher.bytes(text.as_bytes());
    hasher.hex()
}

/// Identifies what the reviewer saw of one file: its paths, change kind and every hunk line's
/// kind and text in order. Hunk positions, headers and blob ids are deliberately excluded.
pub fn file_fingerprint(file: &DiffFile) -> String {
    let mut hasher = Fnv1a::new();
    hasher
        .field(&file.path)
        .field(file.previous_path.as_deref().unwrap_or(""))
        .field(match file.change_kind {
            FileChangeKind::Modified => "modified",
            FileChangeKind::Added => "added",
            FileChangeKind::Deleted => "deleted",
            FileChangeKind::Renamed => "renamed",
            FileChangeKind::Copied => "copied",
        })
        .field(if file.is_binary { "binary" } else { "text" });
    for hunk in &file.hunks {
        hasher.field("@@");
        for line in &hunk.lines {
            hasher
                .field(match line.kind {
                    LineType::Context => " ",
                    LineType::Addition => "+",
                    LineType::Deletion => "-",
                })
                .field(&line.content);
        }
    }
    hasher.hex()
}

/// Which review a viewed record belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewedTarget {
    pub repo: String,
    pub target: String,
}

impl ViewedTarget {
    /// Only git reviews rooted in a repository, plus GitHub pull requests opened from inside
    /// one, have a stable identity worth remembering. Everything else returns `None`.
    pub fn for_review(
        input: &ReviewInput,
        reload_plan: &ReloadPlan,
        cwd: &Path,
        pager_mode: bool,
    ) -> Option<Self> {
        if pager_mode {
            return None;
        }
        match (input, reload_plan) {
            (
                _,
                ReloadPlan::Vcs {
                    input,
                    repo_root,
                    vcs: VcsId::Git,
                },
            ) => {
                let spec = review_spec(input)?;
                let branch = current_branch(repo_root);
                Some(Self::new(repo_root, format!("{branch} {spec}").trim_end()))
            }
            (ReviewInput::PullRequest { number, .. }, _) => {
                let root = git_output(cwd, &["rev-parse", "--show-toplevel"])?;
                Some(Self::new(Path::new(&root), &format!("pr-{number}")))
            }
            _ => None,
        }
    }

    fn new(repo_root: &Path, target: &str) -> Self {
        let repo = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        Self {
            repo: repo.display().to_string(),
            target: target.to_owned(),
        }
    }

    pub fn file_name(&self) -> String {
        let repo_name = Path::new(&self.repo)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let slug = slugify(&format!("{repo_name} {}", self.target));
        let key = fnv1a_hex(&format!("{}\0{}", self.repo, self.target));
        format!("{slug}-{key}.json")
    }
}

fn review_spec(input: &ReviewInput) -> Option<String> {
    let mut parts = Vec::new();
    let pathspecs = match input {
        ReviewInput::VcsDiff {
            range,
            staged,
            pathspecs,
            ..
        } => {
            parts.extend(range.clone());
            if *staged {
                parts.push("--staged".to_owned());
            }
            pathspecs
        }
        ReviewInput::Show {
            reference,
            pathspecs,
            ..
        } => {
            parts.push("show".to_owned());
            parts.push(reference.clone().unwrap_or_else(|| "HEAD".to_owned()));
            pathspecs
        }
        ReviewInput::StashShow { reference, .. } => {
            parts.push("stash".to_owned());
            parts.extend(reference.clone());
            &Vec::new()
        }
        _ => return None,
    };
    if !pathspecs.is_empty() {
        parts.push("--".to_owned());
        parts.extend(pathspecs.iter().cloned());
    }
    Some(parts.join(" "))
}

fn current_branch(repo_root: &Path) -> String {
    git_output(repo_root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .unwrap_or_else(|| "detached".to_owned())
}

fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (output.status.success() && !text.is_empty()).then(|| text.to_owned())
}

fn slugify(text: &str) -> String {
    let mut slug = String::new();
    for character in text.chars() {
        if character.is_ascii_alphanumeric() || character == '.' || character == '_' {
            slug.push(character);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= SLUG_MAX {
            break;
        }
    }
    let slug = slug.trim_matches(['-', '.']);
    if slug.is_empty() {
        "review".to_owned()
    } else {
        slug.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredViewed {
    pub version: u32,
    pub repo: String,
    pub target: String,
    /// Path to the fingerprint the file had when it was marked viewed.
    pub files: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ViewedStore {
    directory: PathBuf,
    target: ViewedTarget,
}

impl ViewedStore {
    /// `RAMO_STATE_DIR` stands in for `$XDG_STATE_HOME/ramo` so tests never touch real state.
    pub fn open(target: ViewedTarget) -> Option<Self> {
        let root = match std::env::var_os("RAMO_STATE_DIR").filter(|value| !value.is_empty()) {
            Some(root) => PathBuf::from(root),
            None => dirs::state_dir()
                .or_else(dirs::data_local_dir)?
                .join("ramo"),
        };
        Some(Self::with_directory(root.join("viewed"), target))
    }

    pub fn with_directory(directory: PathBuf, target: ViewedTarget) -> Self {
        Self { directory, target }
    }

    pub fn target(&self) -> &ViewedTarget {
        &self.target
    }

    pub fn path(&self) -> PathBuf {
        self.directory.join(self.target.file_name())
    }

    /// A missing file is an empty record. Anything else that cannot be read is reported so the
    /// reviewer learns why their marks are gone; the file is left for the next save to replace.
    pub fn load(&self) -> Result<BTreeMap<String, String>, String> {
        let path = self.path();
        let unreadable = || {
            format!(
                "viewed state unreadable ({}), starting fresh",
                path.display()
            )
        };
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new());
            }
            Err(_) => return Err(unreadable()),
        };
        if metadata.len() > MAX_ENTRY_BYTES {
            return Err(unreadable());
        }
        let bytes = std::fs::read(&path).map_err(|_| unreadable())?;
        let stored: StoredViewed = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        if stored.version != VIEWED_STORE_VERSION {
            return Err(unreadable());
        }
        // A different target under the same name is a hash collision, not this review's marks.
        if stored.repo != self.target.repo || stored.target != self.target.target {
            return Ok(BTreeMap::new());
        }
        Ok(stored.files)
    }

    pub fn save(&self, files: &BTreeMap<String, String>) -> std::io::Result<()> {
        create_private_dir(&self.directory)?;
        let stored = StoredViewed {
            version: VIEWED_STORE_VERSION,
            repo: self.target.repo.clone(),
            target: self.target.target.clone(),
            files: files.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&stored).map_err(std::io::Error::other)?;
        let path = self.path();
        let temporary = self.directory.join(format!(
            ".{}.{}.{}.tmp",
            self.target.file_name(),
            std::process::id(),
            TEMPORARY_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::File::create(&temporary).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        });
        if let Err(error) = written.and_then(|()| std::fs::rename(&temporary, &path)) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        prune_stale(&self.directory, &path);
        Ok(())
    }
}

fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}

/// Best effort: targets nobody has opened in 90 days are dropped so the directory stays small.
fn prune_stale(directory: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > STALE_AFTER);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::model::{DiffLine, Hunk};

    fn line(kind: LineType, content: &str) -> DiffLine {
        DiffLine {
            kind,
            content: content.into(),
            old_lineno: None,
            new_lineno: None,
            moved: None,
        }
    }

    fn file_with_hunk(old_start: u32, new_start: u32, added: &str) -> DiffFile {
        let mut file = DiffFile::for_test("src/lib.rs", FileChangeKind::Modified, 0, 0);
        file.patch =
            format!("index 1111111..2222222 100644\n@@ -{old_start},3 +{new_start},3 @@\n");
        file.hunks = vec![Hunk {
            old_start,
            new_start,
            header: format!("@@ -{old_start},3 +{new_start},3 @@ fn main()"),
            lines: vec![
                line(LineType::Context, "fn main() {"),
                line(LineType::Deletion, "    old();"),
                line(LineType::Addition, added),
            ],
        }];
        file
    }

    #[test]
    fn fnv1a_matches_reference_vectors() {
        assert_eq!(fnv1a_hex(""), "cbf29ce484222325");
        assert_eq!(fnv1a_hex("a"), "af63dc4c8601ec8c");
        assert_eq!(fnv1a_hex("foobar"), "85944171f73967e8");
    }

    #[test]
    fn shifted_hunk_keeps_the_fingerprint() {
        let before = file_with_hunk(10, 10, "    new();");
        let mut after = file_with_hunk(42, 45, "    new();");
        after.patch = after.patch.replace("1111111..2222222", "3333333..4444444");
        assert_eq!(file_fingerprint(&before), file_fingerprint(&after));
    }

    #[test]
    fn one_changed_line_changes_the_fingerprint() {
        let before = file_with_hunk(10, 10, "    new();");
        let after = file_with_hunk(10, 10, "    newer();");
        assert_ne!(file_fingerprint(&before), file_fingerprint(&after));
    }

    #[test]
    fn line_kind_and_path_are_part_of_the_fingerprint() {
        let base = file_with_hunk(1, 1, "    new();");
        let mut flipped = base.clone();
        flipped.hunks[0].lines[2].kind = LineType::Context;
        let mut renamed = base.clone();
        renamed.path = "src/other.rs".into();
        assert_ne!(file_fingerprint(&base), file_fingerprint(&flipped));
        assert_ne!(file_fingerprint(&base), file_fingerprint(&renamed));
    }

    fn target(spec: &str) -> ViewedTarget {
        ViewedTarget {
            repo: "/work/ramo".into(),
            target: spec.into(),
        }
    }

    #[test]
    fn file_name_is_readable_and_distinct_per_target() {
        let a = target("main origin/development...HEAD").file_name();
        let b = target("feature origin/development...HEAD").file_name();
        assert!(a.starts_with("ramo-main-origin-development...HEAD-"), "{a}");
        assert!(a.ends_with(".json"));
        assert_ne!(a, b);
    }

    #[test]
    fn save_then_load_round_trips_and_missing_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = ViewedStore::with_directory(dir.path().join("viewed"), target("main"));
        assert_eq!(store.load(), Ok(BTreeMap::new()));
        let files = BTreeMap::from([("a.rs".to_owned(), "00000000000000ff".to_owned())]);
        store.save(&files).unwrap();
        assert_eq!(store.load(), Ok(files));
    }

    #[test]
    fn saving_prunes_review_files_untouched_for_90_days() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old-0000000000000000.json");
        let recent = dir.path().join("recent-0000000000000001.json");
        for path in [&old, &recent] {
            std::fs::write(path, "{}").unwrap();
        }
        let long_ago = SystemTime::now() - Duration::from_secs(91 * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        let store = ViewedStore::with_directory(dir.path().to_path_buf(), target("main"));
        store.save(&BTreeMap::new()).unwrap();
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(store.path().exists());
    }

    #[test]
    fn corrupt_or_foreign_version_reports_once_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = ViewedStore::with_directory(dir.path().to_path_buf(), target("main"));
        std::fs::write(store.path(), "{not json").unwrap();
        let error = store.load().unwrap_err();
        assert!(error.starts_with("viewed state unreadable ("), "{error}");
        assert!(store.path().exists());

        std::fs::write(
            store.path(),
            r#"{"version":99,"repo":"/work/ramo","target":"main","files":{}}"#,
        )
        .unwrap();
        assert!(store.load().is_err());
    }
}
