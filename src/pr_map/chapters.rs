use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;

use super::model::{Chapter, ChapterKind, HunkRef};

const BODY_LIMIT: usize = 4_000;
const TITLE_LIMIT: usize = 120;
const WHY_LIMIT: usize = 240;

pub const OTHER_CHAPTER_TITLE: &str = "Other";

pub fn build_prompt(title: &str, body: &str, hunk_index: &str) -> String {
    let body = truncate_chars(body.trim(), BODY_LIMIT);
    format!(
        r#"You are preparing a guided review of a pull request. Group its hunks into chapters that a reviewer reads in order, like the chapters of a story.

Reply with JSON only, no prose and no code fences, in exactly this shape:
{{"chapters":[{{"title":"...","why":"...","hunk_ids":["h1","h2"],"kind":"core|support|tests|mechanical"}}]}}

Rules:
- Order chapters for review: types, schemas and contracts first; then the core change; then callers and consequences; then tests.
- Put mechanical changes (imports, formatting, renames and pure moves, lockfiles, generated files) in chapters of kind "mechanical", last.
- "why" is one short line saying why this chapter exists.
- Use only hunk ids from the index below. Put every hunk in exactly one chapter.
- Prefer 3 to 9 chapters. Keep titles under 60 characters.

Pull request title: {title}

Pull request description:
{body}

Hunk index (id, file, old/new line ranges, added/removed counts, changed-line excerpt):
{hunk_index}"#
    )
}

pub fn corrective_prompt(original: &str, problem: &str) -> String {
    format!(
        "{original}\n\nYour previous reply could not be used: {problem}. Reply again with only the JSON object described above."
    )
}

#[derive(Debug, Deserialize)]
pub struct RawResponse {
    pub chapters: Vec<RawChapter>,
}

#[derive(Debug, Deserialize)]
pub struct RawChapter {
    #[serde(default)]
    pub title: Value,
    #[serde(default)]
    pub why: Value,
    #[serde(default)]
    pub hunk_ids: Vec<Value>,
    #[serde(default)]
    pub kind: Value,
}

/// Finds the first balanced JSON object with a `chapters` array, ignoring code fences and any
/// prose the model wrapped around it.
pub fn parse_response(text: &str) -> Result<RawResponse, String> {
    let mut last_error = None;
    for (start, _) in text.match_indices('{') {
        let Some(end) = balanced_object_end(&text[start..]) else {
            continue;
        };
        match serde_json::from_str::<RawResponse>(&text[start..start + end]) {
            Ok(response) => return Ok(response),
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    Err(last_error.map_or_else(
        || "the reply contained no JSON object".to_owned(),
        |error| format!("the reply was not the expected JSON ({error})"),
    ))
}

fn balanced_object_end(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if in_string {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Turns the model's proposal into chapters that cover every hunk exactly once: unknown ids are
/// dropped, a repeated id stays in its first chapter, empty chapters disappear, mechanical
/// chapters move to the end, and anything left over lands in a final "Other" chapter.
pub fn validate_chapters(response: RawResponse, hunks: &[HunkRef]) -> Vec<Chapter> {
    let known = hunks
        .iter()
        .map(|hunk| hunk.id.as_str())
        .collect::<HashSet<_>>();
    let mut assigned = HashSet::new();
    let mut chapters = Vec::new();
    for raw in response.chapters {
        let mut hunk_ids = Vec::new();
        for value in &raw.hunk_ids {
            let Some(id) = hunk_id(value) else {
                continue;
            };
            if known.contains(id.as_str()) && assigned.insert(id.clone()) {
                hunk_ids.push(id);
            }
        }
        if hunk_ids.is_empty() {
            continue;
        }
        let title = truncate_chars(text(&raw.title).trim(), TITLE_LIMIT);
        chapters.push(Chapter {
            id: String::new(),
            title: if title.is_empty() {
                format!("Chapter {}", chapters.len() + 1)
            } else {
                title
            },
            why: truncate_chars(first_line(&text(&raw.why)), WHY_LIMIT),
            kind: ChapterKind::parse(&text(&raw.kind)),
            hunk_ids,
        });
    }
    let (mut ordered, mechanical): (Vec<_>, Vec<_>) = chapters
        .into_iter()
        .partition(|chapter| chapter.kind != ChapterKind::Mechanical);
    ordered.extend(mechanical);
    let leftover = hunks
        .iter()
        .filter(|hunk| !assigned.contains(&hunk.id))
        .map(|hunk| hunk.id.clone())
        .collect::<Vec<_>>();
    if !leftover.is_empty() {
        ordered.push(Chapter {
            id: String::new(),
            title: OTHER_CHAPTER_TITLE.into(),
            why: "Changes the model did not place in a chapter.".into(),
            kind: ChapterKind::Support,
            hunk_ids: leftover,
        });
    }
    for (index, chapter) in ordered.iter_mut().enumerate() {
        chapter.id = format!("c{}", index + 1);
    }
    ordered
}

fn hunk_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) => Some(id.trim().to_owned()),
        Value::Number(number) => number.as_u64().map(|number| format!("h{number}")),
        _ => None,
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn first_line(value: &str) -> &str {
    value.trim().lines().next().unwrap_or_default().trim()
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut output = value.chars().take(limit).collect::<String>();
    output.push('…');
    output
}
