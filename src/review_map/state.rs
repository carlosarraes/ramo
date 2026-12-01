use std::collections::{HashMap, HashSet};

use ramo_core::review_map::{ReviewFileKind, ReviewMap, ReviewMapTotals};

use crate::pr_map::model::ChapterKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewMapAction {
    Move(i32),
    Select(String),
    Collapse,
    Expand,
    ToggleExpanded,
    SetFilter(String),
    OpenSelected,
    OpenHelp,
    ToggleTestChapters,
    ToggleChapterReviewed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewMapEffect {
    None,
    Redraw,
    OpenFile {
        file_id: String,
    },
    OpenHelp,
    /// Show the diff filtered to one chapter, optionally starting at one of its files.
    OpenChapter {
        chapter_id: String,
        path: Option<String>,
    },
    /// The full set of reviewed chapter ids after a change, for persisting.
    ChapterReviewedChanged {
        reviewed: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewMapRow {
    Group {
        id: String,
        label: String,
        kind: ReviewFileKind,
        additions: usize,
        deletions: usize,
        expanded: bool,
    },
    File {
        id: String,
        path: String,
        kind: ReviewFileKind,
        additions: usize,
        deletions: usize,
        reviewed: bool,
    },
    Chapter {
        id: String,
        title: String,
        why: String,
        kind: ChapterKind,
        hunk_count: usize,
        additions: usize,
        deletions: usize,
        expanded: bool,
        reviewed: bool,
    },
    ChapterFile {
        id: String,
        chapter_id: String,
        path: String,
        hunks: usize,
        additions: usize,
        deletions: usize,
    },
}

impl ReviewMapRow {
    pub fn id(&self) -> &str {
        match self {
            Self::Group { id, .. }
            | Self::File { id, .. }
            | Self::Chapter { id, .. }
            | Self::ChapterFile { id, .. } => id,
        }
    }
}

/// One AI chapter as the map pane lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterEntry {
    pub id: String,
    pub title: String,
    pub why: String,
    pub kind: ChapterKind,
    pub hunk_count: usize,
    pub additions: usize,
    pub deletions: usize,
    pub files: Vec<ChapterFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterFileEntry {
    pub path: String,
    pub hunks: usize,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterSummary {
    pub provider: String,
    pub total: usize,
    pub reviewed: usize,
    pub tests_hidden: bool,
}

#[derive(Debug, Clone)]
struct ChapterSource {
    entries: Vec<ChapterEntry>,
    reviewed: HashSet<String>,
    hide_tests: bool,
    provider: String,
}

fn chapter_file_row_id(chapter_id: &str, path: &str) -> String {
    format!("{chapter_id}:{path}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewMapSnapshot {
    pub totals: ReviewMapTotals,
    pub rows: Vec<ReviewMapRow>,
    pub selected_id: Option<String>,
    pub filter: String,
    pub reviewed_percent: u8,
    /// Present when the pane lists AI chapters instead of file groups.
    pub chapters: Option<ChapterSummary>,
}

#[derive(Debug, Clone)]
pub struct ReviewMapController {
    map: ReviewMap,
    selected_id: Option<String>,
    expansion_overrides: HashMap<String, bool>,
    filter: String,
    reviewed_paths: HashSet<String>,
    chapters: Option<ChapterSource>,
}

impl ReviewMapController {
    pub fn new(map: ReviewMap) -> Self {
        let mut controller = Self {
            map,
            selected_id: None,
            expansion_overrides: HashMap::new(),
            filter: String::new(),
            reviewed_paths: HashSet::new(),
            chapters: None,
        };
        controller.ensure_visible_selection();
        controller
    }

    pub fn apply(&mut self, action: ReviewMapAction) -> ReviewMapEffect {
        match action {
            ReviewMapAction::Move(delta) => {
                self.move_selection(delta);
                ReviewMapEffect::Redraw
            }
            ReviewMapAction::Select(id) => {
                if self.visible_rows().iter().any(|row| row.id() == id) {
                    self.selected_id = Some(id);
                }
                ReviewMapEffect::Redraw
            }
            ReviewMapAction::Collapse => self.set_selected_expanded(false),
            ReviewMapAction::Expand => self.set_selected_expanded(true),
            ReviewMapAction::ToggleExpanded => self.toggle_selected_expanded(),
            ReviewMapAction::SetFilter(filter) => {
                self.filter = filter;
                self.ensure_visible_selection();
                ReviewMapEffect::Redraw
            }
            ReviewMapAction::OpenSelected if self.chapters.is_some() => self
                .selected_chapter()
                .map(|(chapter_id, path)| ReviewMapEffect::OpenChapter { chapter_id, path })
                .unwrap_or(ReviewMapEffect::None),
            ReviewMapAction::OpenSelected => self
                .selected_file_id()
                .map(|file_id| ReviewMapEffect::OpenFile { file_id })
                .unwrap_or(ReviewMapEffect::None),
            ReviewMapAction::OpenHelp => ReviewMapEffect::OpenHelp,
            ReviewMapAction::ToggleTestChapters => {
                let Some(chapters) = self.chapters.as_mut() else {
                    return ReviewMapEffect::None;
                };
                chapters.hide_tests = !chapters.hide_tests;
                self.ensure_visible_selection();
                ReviewMapEffect::Redraw
            }
            ReviewMapAction::ToggleChapterReviewed => {
                let Some((chapter_id, _)) = self.selected_chapter() else {
                    return ReviewMapEffect::None;
                };
                let Some(chapters) = self.chapters.as_mut() else {
                    return ReviewMapEffect::None;
                };
                if !chapters.reviewed.remove(&chapter_id) {
                    chapters.reviewed.insert(chapter_id);
                }
                ReviewMapEffect::ChapterReviewedChanged {
                    reviewed: self.reviewed_chapters(),
                }
            }
        }
    }

    /// Switches the pane from file groups to AI chapters. Mechanical chapters start collapsed.
    pub fn attach_chapters(
        &mut self,
        entries: Vec<ChapterEntry>,
        reviewed: impl IntoIterator<Item = String>,
        provider: impl Into<String>,
    ) {
        let known = entries
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<HashSet<_>>();
        self.chapters = Some(ChapterSource {
            reviewed: reviewed
                .into_iter()
                .filter(|id| known.contains(id))
                .collect(),
            entries,
            hide_tests: false,
            provider: provider.into(),
        });
        self.selected_id = None;
        self.filter.clear();
        self.ensure_visible_selection();
    }

    /// Reviewed chapter ids in chapter order.
    pub fn reviewed_chapters(&self) -> Vec<String> {
        self.chapters
            .as_ref()
            .map(|chapters| {
                chapters
                    .entries
                    .iter()
                    .filter(|entry| chapters.reviewed.contains(&entry.id))
                    .map(|entry| entry.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The chapter owning the selected row, plus the file when a file row is selected.
    fn selected_chapter(&self) -> Option<(String, Option<String>)> {
        let selected = self.selected_id.as_deref()?;
        let chapters = self.chapters.as_ref()?;
        chapters.entries.iter().find_map(|entry| {
            if entry.id == selected {
                return Some((entry.id.clone(), None));
            }
            entry
                .files
                .iter()
                .find(|file| chapter_file_row_id(&entry.id, &file.path) == selected)
                .map(|file| (entry.id.clone(), Some(file.path.clone())))
        })
    }

    pub fn selected_id(&self) -> Option<&str> {
        self.selected_id.as_deref()
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn is_reviewed(&self, path: &str) -> bool {
        self.reviewed_paths.contains(path)
    }

    pub fn mark_reviewed(&mut self, path: &str) {
        if self.map.files.iter().any(|file| file.path == path) {
            self.reviewed_paths.insert(path.to_owned());
        }
    }

    pub fn mark_unreviewed(&mut self, path: &str) {
        self.reviewed_paths.remove(path);
    }

    pub fn reviewed_percent(&self) -> u8 {
        if let Some(chapters) = &self.chapters {
            let total = chapters.entries.len();
            if total == 0 {
                return 100;
            }
            return ((chapters.reviewed.len().saturating_mul(100) / total).min(100)) as u8;
        }
        let total = self.map.files.len();
        if total == 0 {
            return 100;
        }
        let reviewed = self
            .map
            .files
            .iter()
            .filter(|file| self.reviewed_paths.contains(&file.path))
            .count();
        ((reviewed.saturating_mul(100) / total).min(100)) as u8
    }

    pub fn snapshot(&self) -> ReviewMapSnapshot {
        ReviewMapSnapshot {
            totals: self.map.totals.clone(),
            rows: self.visible_rows(),
            selected_id: self.selected_id.clone(),
            filter: self.filter.clone(),
            reviewed_percent: self.reviewed_percent(),
            chapters: self.chapters.as_ref().map(|chapters| ChapterSummary {
                provider: chapters.provider.clone(),
                total: chapters.entries.len(),
                reviewed: chapters.reviewed.len(),
                tests_hidden: chapters.hide_tests,
            }),
        }
    }

    pub fn map(&self) -> &ReviewMap {
        &self.map
    }

    fn move_selection(&mut self, delta: i32) {
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.selected_id = None;
            return;
        }
        let current = self
            .selected_id
            .as_deref()
            .and_then(|id| rows.iter().position(|row| row.id() == id))
            .unwrap_or_default();
        let next = if delta.is_negative() {
            current.saturating_sub(delta.unsigned_abs() as usize)
        } else {
            current
                .saturating_add(delta as usize)
                .min(rows.len().saturating_sub(1))
        };
        self.selected_id = Some(rows[next].id().to_owned());
    }

    fn set_selected_expanded(&mut self, expanded: bool) -> ReviewMapEffect {
        let Some(group_id) = self.selected_group_id() else {
            return ReviewMapEffect::None;
        };
        self.expansion_overrides.insert(group_id, expanded);
        self.ensure_visible_selection();
        ReviewMapEffect::Redraw
    }

    fn toggle_selected_expanded(&mut self) -> ReviewMapEffect {
        let Some(group_id) = self.selected_group_id() else {
            return ReviewMapEffect::None;
        };
        let expanded = self.group_expanded(&group_id);
        self.expansion_overrides.insert(group_id, !expanded);
        self.ensure_visible_selection();
        ReviewMapEffect::Redraw
    }

    fn selected_group_id(&self) -> Option<String> {
        let selected = self.selected_id.as_deref()?;
        if let Some(chapters) = &self.chapters {
            return chapters
                .entries
                .iter()
                .find(|entry| entry.id == selected)
                .map(|entry| entry.id.clone());
        }
        self.map
            .groups
            .iter()
            .find(|group| group.id == selected)
            .map(|group| group.id.clone())
    }

    fn selected_file_id(&self) -> Option<String> {
        let selected = self.selected_id.as_deref()?;
        self.map
            .files
            .iter()
            .find(|file| file.id == selected)
            .map(|file| file.id.clone())
    }

    fn ensure_visible_selection(&mut self) {
        let rows = self.visible_rows();
        if self
            .selected_id
            .as_deref()
            .is_some_and(|id| rows.iter().any(|row| row.id() == id))
        {
            return;
        }
        self.selected_id = rows.first().map(|row| row.id().to_owned());
    }

    fn group_expanded(&self, group_id: &str) -> bool {
        self.expansion_overrides
            .get(group_id)
            .copied()
            .or_else(|| {
                self.chapters.as_ref().and_then(|chapters| {
                    chapters
                        .entries
                        .iter()
                        .find(|entry| entry.id == group_id)
                        .map(|entry| entry.kind != ChapterKind::Mechanical)
                })
            })
            .or_else(|| {
                self.map
                    .groups
                    .iter()
                    .find(|group| group.id == group_id)
                    .map(|group| !group.collapsed_by_default)
            })
            .unwrap_or(false)
    }

    fn visible_rows(&self) -> Vec<ReviewMapRow> {
        if let Some(chapters) = &self.chapters {
            return self.chapter_rows(chapters);
        }
        let query = self.filter.trim().to_lowercase();
        let by_id = self
            .map
            .files
            .iter()
            .map(|file| (file.id.as_str(), file))
            .collect::<HashMap<_, _>>();
        let mut rows = Vec::new();
        for group in &self.map.groups {
            let group_text = group.label.to_lowercase();
            let group_matches = query.is_empty() || group_text.contains(&query);
            let matching_files = group
                .file_ids
                .iter()
                .filter_map(|id| by_id.get(id.as_str()).copied())
                .filter(|file| group_matches || file.path.to_lowercase().contains(&query))
                .collect::<Vec<_>>();
            if !group_matches && matching_files.is_empty() {
                continue;
            }
            let expanded = self.group_expanded(&group.id);
            rows.push(ReviewMapRow::Group {
                id: group.id.clone(),
                label: group.label.clone(),
                kind: group.kind,
                additions: group.additions,
                deletions: group.deletions,
                expanded,
            });
            if expanded || !query.is_empty() {
                rows.extend(matching_files.into_iter().map(|file| ReviewMapRow::File {
                    id: file.id.clone(),
                    path: file.path.clone(),
                    kind: file.kind,
                    additions: file.additions,
                    deletions: file.deletions,
                    reviewed: self.reviewed_paths.contains(&file.path),
                }));
            }
        }
        rows
    }

    fn chapter_rows(&self, chapters: &ChapterSource) -> Vec<ReviewMapRow> {
        let query = self.filter.trim().to_lowercase();
        let mut rows = Vec::new();
        for entry in &chapters.entries {
            if chapters.hide_tests && entry.kind == ChapterKind::Tests {
                continue;
            }
            let chapter_matches = query.is_empty()
                || entry.title.to_lowercase().contains(&query)
                || entry.why.to_lowercase().contains(&query);
            let matching_files = entry
                .files
                .iter()
                .filter(|file| chapter_matches || file.path.to_lowercase().contains(&query))
                .collect::<Vec<_>>();
            if !chapter_matches && matching_files.is_empty() {
                continue;
            }
            let expanded = self.group_expanded(&entry.id);
            rows.push(ReviewMapRow::Chapter {
                id: entry.id.clone(),
                title: entry.title.clone(),
                why: entry.why.clone(),
                kind: entry.kind,
                hunk_count: entry.hunk_count,
                additions: entry.additions,
                deletions: entry.deletions,
                expanded,
                reviewed: chapters.reviewed.contains(&entry.id),
            });
            if expanded || !query.is_empty() {
                rows.extend(
                    matching_files
                        .into_iter()
                        .map(|file| ReviewMapRow::ChapterFile {
                            id: chapter_file_row_id(&entry.id, &file.path),
                            chapter_id: entry.id.clone(),
                            path: file.path.clone(),
                            hunks: file.hunks,
                            additions: file.additions,
                            deletions: file.deletions,
                        }),
                );
            }
        }
        rows
    }
}
