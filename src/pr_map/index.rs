use std::collections::HashSet;
use std::fmt::Write as _;

use crate::diff::model::{DiffFile, Hunk, LineType};

use super::model::HunkRef;

/// Upper bound for the hunk index text sent to the model.
pub const DEFAULT_INDEX_BUDGET: usize = 60 * 1024;

const EXCERPT_CAPS: [usize; 4] = [2_000, 800, 300, 120];
const EXCERPT_LINE_CHARS: usize = 160;

/// Assigns `h1..hN` in diff order. Files without hunks get one whole-file entry so every change
/// can be placed in a chapter.
pub fn build_hunk_refs(files: &[DiffFile]) -> Vec<HunkRef> {
    let mut refs = Vec::new();
    for file in files {
        if file.hunks.is_empty() {
            refs.push(HunkRef {
                id: format!("h{}", refs.len() + 1),
                file: file.path.clone(),
                previous_file: file.previous_path.clone(),
                hunk_index: None,
                old_start: 0,
                old_lines: 0,
                new_start: 0,
                new_lines: 0,
                additions: file.stats.additions,
                deletions: file.stats.deletions,
            });
            continue;
        }
        for (index, hunk) in file.hunks.iter().enumerate() {
            let (additions, deletions, old_lines, new_lines) = hunk_counts(hunk);
            refs.push(HunkRef {
                id: format!("h{}", refs.len() + 1),
                file: file.path.clone(),
                previous_file: file.previous_path.clone(),
                hunk_index: Some(index),
                old_start: hunk.old_start,
                old_lines,
                new_start: hunk.new_start,
                new_lines,
                additions,
                deletions,
            });
        }
    }
    refs
}

fn hunk_counts(hunk: &Hunk) -> (usize, usize, u32, u32) {
    let mut additions = 0;
    let mut deletions = 0;
    let mut old_lines = 0;
    let mut new_lines = 0;
    for line in &hunk.lines {
        match line.kind {
            LineType::Addition => {
                additions += 1;
                new_lines += 1;
            }
            LineType::Deletion => {
                deletions += 1;
                old_lines += 1;
            }
            LineType::Context => {
                old_lines += 1;
                new_lines += 1;
            }
        }
    }
    (additions, deletions, old_lines, new_lines)
}

/// Renders the compact index the model reads. Excerpts shrink first; when even the smallest
/// excerpts exceed `budget`, the largest files lose their excerpts one at a time.
pub fn render_hunk_index(files: &[DiffFile], refs: &[HunkRef], budget: usize) -> String {
    let mut text = String::new();
    for cap in EXCERPT_CAPS {
        text = render(files, refs, cap, &HashSet::new());
        if text.len() <= budget {
            return text;
        }
    }
    let smallest = EXCERPT_CAPS[EXCERPT_CAPS.len() - 1];
    let mut by_size = files.iter().collect::<Vec<_>>();
    by_size.sort_by_key(|file| std::cmp::Reverse(file.stats.additions + file.stats.deletions));
    let mut dropped = HashSet::new();
    for file in by_size {
        dropped.insert(file.path.as_str());
        text = render(files, refs, smallest, &dropped);
        if text.len() <= budget {
            break;
        }
    }
    text
}

fn render(files: &[DiffFile], refs: &[HunkRef], cap: usize, dropped: &HashSet<&str>) -> String {
    let mut text = String::new();
    for hunk_ref in refs {
        let rename = hunk_ref
            .previous_file
            .as_deref()
            .map(|previous| format!(" (renamed from {previous})"))
            .unwrap_or_default();
        let range = match hunk_ref.hunk_index {
            Some(_) => format!(
                " @@ -{},{} +{},{} @@",
                hunk_ref.old_start, hunk_ref.old_lines, hunk_ref.new_start, hunk_ref.new_lines
            ),
            None => " (whole file, no text hunks)".to_owned(),
        };
        let _ = writeln!(
            text,
            "### {} {}{rename}{range} +{} -{}",
            hunk_ref.id, hunk_ref.file, hunk_ref.additions, hunk_ref.deletions
        );
        let Some(hunk_index) = hunk_ref.hunk_index else {
            continue;
        };
        if dropped.contains(hunk_ref.file.as_str()) {
            text.push_str("(excerpt omitted)\n");
            continue;
        }
        let hunk = files
            .iter()
            .find(|file| file.path == hunk_ref.file)
            .and_then(|file| file.hunks.get(hunk_index));
        if let Some(hunk) = hunk {
            text.push_str(&excerpt(hunk, cap));
        }
    }
    text
}

fn excerpt(hunk: &Hunk, cap: usize) -> String {
    let mut output = String::new();
    for line in hunk
        .lines
        .iter()
        .filter(|line| line.kind != LineType::Context)
    {
        let content = line
            .content
            .trim_end_matches(['\n', '\r'])
            .chars()
            .take(EXCERPT_LINE_CHARS)
            .collect::<String>();
        let rendered = format!("{}{content}\n", line.kind.prefix());
        if output.len() + rendered.len() > cap {
            output.push_str("…\n");
            break;
        }
        output.push_str(&rendered);
    }
    output
}
