use std::collections::{BTreeMap, HashMap, HashSet};

use unicode_width::UnicodeWidthStr;

use crate::annotations::model::Annotation;
use crate::core::input::LayoutMode;
use crate::diff::model::DiffFile;
use crate::input::sanitize_terminal_text;
use crate::lsp::position::{CursorRefusal, HeadCursor, head_line, step_symbol};
use crate::notes::{
    AskDraft, AskNote, AskNoteState, ClearedSessionNotes, HumanNote, HumanNoteDraft, LineRange,
    LiveNote, LiveNoteInput, NoteAnchorSide, NoteConfidence, NoteSource, NoteTarget, ReviewNote,
    annotated_hunks, note_box_layout, resolve_ranges_target,
};
use crate::remote_review::{GithubReviewThread, InlineCommentTarget, RemoteLineSide};

use super::anchor::{capture_viewport_anchor, restore_viewport_anchor};
use super::context::{
    ContextSourceLoader, FileContextState, GapKey, LoadedContextSource, SourceFailure,
    derive_collapsed_gaps, select_gap_for_toggle, source_for_context,
};
use super::geometry::{
    GeometryOptions, PlannedFile, ReviewGeometry, RowBounds, RowOwner, build_review_geometry,
    resolve_responsive_layout, split_columns, stack_columns,
};
use super::github_threads::{GithubThreadPlacement, place_github_threads};
use super::navigation::{signed_offset, wrapping_index};
use super::progress::ReviewProgress;
use super::row::{
    CellKind, EffectiveLayout, NotePlanOptions, ReviewRow, ReviewRowKey, ReviewRowKind, RowPlan,
    build_row_plan_with_notes, compacted_file_plan, github_trailer_plan,
};
use super::selection::{
    SelectionPoint, SelectionRow, project_selection, project_selection_with_markers,
};
use super::test_files::TestFileMatcher;
use super::viewed_store::file_fingerprint;

const DEFAULT_SIDEBAR_WIDTH: u16 = 34;
const MIN_SIDEBAR_WIDTH: u16 = 20;
const MIN_CONTENT_WIDTH: u16 = 40;
const SIDEBAR_DIVIDER_WIDTH: u16 = 1;

fn line_range(lines: impl Iterator<Item = u32>) -> Option<LineRange> {
    let lines = lines.collect::<Vec<_>>();
    Some(LineRange {
        start: *lines.iter().min()?,
        end: *lines.iter().max()?,
    })
}

fn remote_side_name(side: RemoteLineSide) -> &'static str {
    match side {
        RemoteLineSide::Left => "LEFT",
        RemoteLineSide::Right => "RIGHT",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkTarget {
    pub file_id: String,
    pub hunk_index: usize,
}

impl HunkTarget {
    pub fn new(file_id: impl Into<String>, hunk_index: usize) -> Self {
        Self {
            file_id: file_id.into(),
            hunk_index,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewOptions {
    pub layout: LayoutMode,
    pub show_sidebar: bool,
    pub line_numbers: bool,
    pub wrap_lines: bool,
    pub hunk_headers: bool,
    pub agent_notes: bool,
    pub copy_decorations: bool,
    pub pager_mode: bool,
    pub annotated_hunks: Vec<HunkTarget>,
    pub test_file_patterns: Vec<String>,
    pub tests_last: bool,
}

impl Default for ReviewOptions {
    fn default() -> Self {
        Self {
            layout: LayoutMode::Stack,
            show_sidebar: true,
            line_numbers: true,
            wrap_lines: false,
            hunk_headers: true,
            agent_notes: false,
            copy_decorations: false,
            pager_mode: false,
            annotated_hunks: Vec::new(),
            test_file_patterns: Vec::new(),
            tests_last: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollUnit {
    Step,
    HalfPage,
    Page,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewSide {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineTargetError {
    NoDiffLine,
    CrossFile,
    CrossSide,
    EmptySide(RemoteLineSide),
    Discontinuous(RemoteLineSide),
}

impl std::fmt::Display for InlineTargetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDiffLine => formatter.write_str("Select at least one diff line."),
            Self::CrossFile => {
                formatter.write_str("GitHub comments cannot cross files; split the selection.")
            }
            Self::CrossSide => {
                formatter.write_str("GitHub comments cannot cross diff sides; split the selection.")
            }
            Self::EmptySide(side) => write!(
                formatter,
                "The selection has no line on the {} side; split the selection.",
                remote_side_name(*side)
            ),
            Self::Discontinuous(side) => write!(
                formatter,
                "The {}-side lines are not contiguous; split the selection.",
                remote_side_name(*side)
            ),
        }
    }
}

impl std::error::Error for InlineTargetError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewAction {
    Scroll {
        delta: i32,
        unit: ScrollUnit,
    },
    ScrollHorizontal(i32),
    MoveCursor(i32),
    /// Moves the column on the cursor row to the next (positive) or previous symbol.
    MoveSymbol(i32),
    FocusSide(ReviewSide),
    JumpTop,
    JumpBottom,
    MoveHunk(i32),
    MoveFile(i32),
    MoveAnnotatedHunk(i32),
    SelectFile(String),
    SelectNote(String),
    SetFilter(String),
    SetLayout(LayoutMode),
    ToggleSidebar,
    ToggleLineNumbers,
    ToggleWrap,
    ToggleHunkHeaders,
    ToggleAgentNotes,
    ToggleTestFiles,
    ToggleFileViewed,
    ExpandSelectedFile,
    ExpandCompactedFile(String),
    FocusFilter,
    OpenHelp,
    OpenThemeSelector,
    StartNote,
    StartAsk,
    EditSelectedFile,
    Reload,
    Quit,
}

/// Outcome of opening the ask box. `ThreadPending` is distinct from `Unavailable` so the
/// caller can explain the refusal instead of silently doing nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskStart {
    Started(String),
    ThreadPending,
    Unavailable,
}

impl AskStart {
    pub fn started(self) -> Option<String> {
        match self {
            Self::Started(id) => Some(id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewEffect {
    None,
    Redraw,
    FileViewedChanged { path: String, viewed: bool },
    FocusFilter,
    OpenHelp,
    OpenThemeSelector,
    StartNote,
    StartAsk,
    EditFile { path: String, line: Option<u32> },
    Reload,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewFileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    Binary,
    TooLarge,
    Untracked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewFileSnapshot {
    pub id: String,
    pub path: String,
    pub previous_path: Option<String>,
    pub additions: usize,
    pub deletions: usize,
    pub stats_truncated: bool,
    pub status: ReviewFileStatus,
    pub compacted: bool,
    /// Marked viewed earlier, but its diff no longer matches what was viewed.
    pub changed_since_viewed: bool,
    pub github_thread_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarEntrySnapshot {
    Group {
        id: String,
        label: String,
    },
    File {
        id: String,
        name: String,
        annotations_text: Option<String>,
        additions_text: Option<String>,
        deletions_text: Option<String>,
        status: ReviewFileStatus,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPosition {
    pub file_id: String,
    pub hunk_index: Option<usize>,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewViewPreferences {
    pub layout: LayoutMode,
    pub show_sidebar: bool,
    pub line_numbers: bool,
    pub wrap_lines: bool,
    pub hunk_headers: bool,
    pub agent_notes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewPoint {
    pub x: u16,
    pub y: u16,
}

impl ReviewPoint {
    pub const fn new(x: u16, y: u16) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewHit {
    SidebarFile(String),
    SidebarDivider,
    Scrollbar,
    Collapsed(GapKey),
    Note(String),
    CompactedFile(String),
    Diff(SelectionPoint),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewSnapshot {
    pub total_files: usize,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub reviewed_lines: usize,
    pub total_changed_lines: usize,
    pub reviewed_percent: u8,
    pub viewed_files: usize,
    pub visible_files: Vec<ReviewFileSnapshot>,
    pub sidebar_entries: Vec<SidebarEntrySnapshot>,
    pub selected_file_id: Option<String>,
    pub selected_hunk_index: Option<usize>,
    pub selected_position: Option<ReviewPosition>,
    pub focused_side: ReviewSide,
    pub layout: LayoutMode,
    pub show_sidebar: bool,
    pub sidebar_width: u16,
    pub line_numbers: bool,
    pub wrap_lines: bool,
    pub hunk_headers: bool,
    pub agent_notes: bool,
    pub pager_mode: bool,
    pub filter: String,
    pub scroll_top: usize,
    pub total_height: usize,
    pub max_scroll_top: usize,
    pub horizontal_offset: usize,
    pub note_count: usize,
}

pub struct ReviewController {
    files: Vec<DiffFile>,
    options: ReviewOptions,
    filter: String,
    visible_indices: Vec<usize>,
    selected_file_id: Option<String>,
    selected_hunk_index: Option<usize>,
    selected_row_key: Option<ReviewRowKey>,
    last_click: Option<(ReviewRowKey, usize)>,
    focused_side: ReviewSide,
    scroll_top: usize,
    horizontal_offset: usize,
    sidebar_override: Option<bool>,
    sidebar_width: u16,
    geometry: Option<ReviewGeometry>,
    planned_files: Vec<PlannedFile>,
    trailer_plan: Option<RowPlan>,
    github_threads: GithubThreadPlacement,
    github_thread_source: Vec<GithubReviewThread>,
    effective_layout: EffectiveLayout,
    actual_sidebar: bool,
    last_viewport: Option<Viewport>,
    dirty: bool,
    snapshot: ReviewSnapshot,
    contexts: HashMap<String, FileContextState>,
    human_notes: Vec<HumanNote>,
    live_notes: Vec<LiveNote>,
    human_note_draft: Option<HumanNoteDraft>,
    next_human_note_id: u64,
    test_file_matcher: TestFileMatcher,
    test_files_compacted: bool,
    expanded_test_files: HashSet<String>,
    viewed_files: HashSet<String>,
    /// Path to the fingerprint each file had when marked viewed. Entries whose fingerprint no
    /// longer matches stay here so the file keeps its `changed since viewed` marker.
    viewed_record: BTreeMap<String, String>,
    changed_since_viewed: HashSet<String>,
    ask_notes: Vec<AskNote>,
    ask_draft: Option<AskDraft>,
    next_ask_id: u64,
    progress: ReviewProgress,
}

pub(crate) struct ReviewRenderView<'a> {
    pub files: &'a [DiffFile],
    pub visible_indices: &'a [usize],
    pub planned_files: &'a [PlannedFile],
    pub trailer_plan: Option<&'a RowPlan>,
    pub geometry: &'a ReviewGeometry,
    pub snapshot: &'a ReviewSnapshot,
    pub cursor_key: Option<&'a ReviewRowKey>,
    /// Column on the cursor row set by a click or symbol motion, relative to the head text.
    pub cursor_cell: Option<usize>,
    pub focused_side: ReviewSide,
}

impl ReviewController {
    pub fn is_file_reviewed(&self, file_id: &str) -> bool {
        self.progress.is_file_reviewed(file_id)
    }

    pub fn new(mut files: Vec<DiffFile>, options: ReviewOptions) -> Self {
        let test_file_matcher = TestFileMatcher::new(&options.test_file_patterns)
            .expect("test file patterns must be validated before review construction");
        if options.tests_last {
            order_tests_last(&test_file_matcher, &mut files);
        }
        let selected_file_id = files.first().map(|file| file.id.clone());
        let progress = ReviewProgress::new(&files);
        Self {
            files,
            options,
            filter: String::new(),
            visible_indices: Vec::new(),
            selected_file_id,
            selected_hunk_index: Some(0),
            selected_row_key: None,
            last_click: None,
            focused_side: ReviewSide::Left,
            scroll_top: 0,
            horizontal_offset: 0,
            sidebar_override: None,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            geometry: None,
            planned_files: Vec::new(),
            trailer_plan: None,
            github_threads: GithubThreadPlacement::default(),
            github_thread_source: Vec::new(),
            effective_layout: EffectiveLayout::Stack,
            actual_sidebar: false,
            last_viewport: None,
            dirty: true,
            snapshot: empty_snapshot(),
            contexts: HashMap::new(),
            human_notes: Vec::new(),
            live_notes: Vec::new(),
            human_note_draft: None,
            next_human_note_id: 1,
            test_file_matcher,
            test_files_compacted: false,
            expanded_test_files: HashSet::new(),
            viewed_files: HashSet::new(),
            viewed_record: BTreeMap::new(),
            changed_since_viewed: HashSet::new(),
            ask_notes: Vec::new(),
            ask_draft: None,
            next_ask_id: 1,
            progress,
        }
    }

    pub fn human_notes(&self) -> &[HumanNote] {
        &self.human_notes
    }

    pub fn live_notes(&self) -> &[LiveNote] {
        &self.live_notes
    }

    pub fn files(&self) -> &[DiffFile] {
        &self.files
    }

    pub fn attach_github_threads(&mut self, threads: Vec<GithubReviewThread>, viewport: Viewport) {
        self.github_thread_source = threads;
        self.github_threads = place_github_threads(&self.files, self.github_thread_source.clone());
        self.dirty = true;
        self.rebuild(viewport, true);
    }

    pub fn toggle_agent_notes(&mut self, visible: bool, viewport: Viewport) {
        if self.options.agent_notes != visible {
            self.options.agent_notes = visible;
            self.dirty = true;
            self.rebuild(viewport, true);
        }
    }

    pub fn note_markup_width(&mut self, viewport: Viewport, side: NoteAnchorSide) -> u16 {
        self.ensure_geometry(viewport);
        note_box_layout(
            self.snapshot.layout,
            Some(side),
            self.content_width(viewport),
        )
        .content_width
    }

    pub fn add_live_note(
        &mut self,
        input: LiveNoteInput,
        viewport: Viewport,
    ) -> Result<LiveNote, String> {
        const MAX_FIELD_BYTES: usize = 64 * 1024;
        if input.line == 0 {
            return Err("live note lines are positive and 1-based".into());
        }
        if self
            .live_notes
            .iter()
            .any(|note| note.note.id.as_deref() == Some(&input.id))
        {
            return Err(format!("live note id {} already exists", input.id));
        }
        let summary = sanitize_terminal_text(&input.summary, false)
            .trim()
            .to_owned();
        if summary.is_empty() {
            return Err("live note summary cannot be empty".into());
        }
        if summary.len() > MAX_FIELD_BYTES
            || input
                .rationale
                .as_ref()
                .is_some_and(|value| value.len() > MAX_FIELD_BYTES)
            || input
                .markup
                .as_ref()
                .is_some_and(|value| value.len() > MAX_FIELD_BYTES)
        {
            return Err(format!(
                "live note fields cannot exceed {MAX_FIELD_BYTES} bytes"
            ));
        }
        let target = {
            let file = self
                .files
                .iter()
                .find(|file| {
                    file.id == input.file_path
                        || file.path == input.file_path
                        || file.previous_path.as_deref() == Some(input.file_path.as_str())
                })
                .ok_or_else(|| format!("file {} is not part of this review", input.file_path))?;
            let matching_hunk = file.hunks.iter().enumerate().find(|(index, hunk)| {
                input.hunk_index.is_none_or(|requested| requested == *index)
                    && hunk.lines.iter().any(|line| match input.side {
                        NoteAnchorSide::Old => line.old_lineno == Some(input.line),
                        NoteAnchorSide::New => line.new_lineno == Some(input.line),
                    })
            });
            let (hunk_index, _) = matching_hunk.ok_or_else(|| {
                format!(
                    "line {} ({}) is not part of {}{}",
                    input.line,
                    match input.side {
                        NoteAnchorSide::Old => "old",
                        NoteAnchorSide::New => "new",
                    },
                    file.path,
                    input
                        .hunk_index
                        .map_or_else(String::new, |index| format!(" hunk {}", index + 1))
                )
            })?;
            let range = LineRange {
                start: input.line,
                end: input.line,
            };
            let mut target = resolve_ranges_target(
                file,
                (input.side == NoteAnchorSide::Old).then_some(range),
                (input.side == NoteAnchorSide::New).then_some(range),
            );
            target.hunk_index = Some(hunk_index);
            target
        };
        let rationale = input
            .rationale
            .map(|value| sanitize_terminal_text(&value, false));
        let markup = input
            .markup
            .map(|value| sanitize_terminal_text(&value, false));
        let markup_width = self.note_markup_width(viewport, input.side);
        let markup_notes = markup.as_deref().map_or_else(Vec::new, |markup| {
            crate::markup::layout_stml(markup, markup_width).errors
        });
        let note = ReviewNote {
            id: Some(input.id),
            old_range: target.old_range,
            new_range: target.new_range,
            summary,
            rationale,
            markup,
            tags: vec!["session".into()],
            confidence: None::<NoteConfidence>,
            source: NoteSource::Agent,
            title: None,
            author: input
                .author
                .map(|value| sanitize_terminal_text(&value, false)),
            created_at: Some(input.created_at),
            updated_at: None,
            editable: false,
        };
        let live = LiveNote {
            target,
            note,
            markup_width,
            markup_notes,
        };
        self.live_notes.push(live.clone());
        self.dirty = true;
        self.rebuild(viewport, true);
        Ok(live)
    }

    pub fn clear_session_notes(
        &mut self,
        file: Option<&str>,
        include_user: bool,
        viewport: Viewport,
    ) -> ClearedSessionNotes {
        let files = &self.files;
        let matches_file = |file_id: &str| {
            file.is_none_or(|requested| {
                files.iter().any(|candidate| {
                    candidate.id == file_id
                        && (candidate.id == requested
                            || candidate.path == requested
                            || candidate.previous_path.as_deref() == Some(requested))
                })
            })
        };
        let before_live = self.live_notes.len();
        self.live_notes
            .retain(|note| !matches_file(&note.target.file_id));
        let before_user = self.human_notes.len();
        if include_user {
            self.human_notes
                .retain(|note| !matches_file(&note.target.file_id));
        }
        let result = ClearedSessionNotes {
            removed_live: before_live.saturating_sub(self.live_notes.len()),
            removed_user: before_user.saturating_sub(self.human_notes.len()),
        };
        if result.removed_live > 0 || result.removed_user > 0 {
            self.dirty = true;
            self.rebuild(viewport, true);
        }
        result
    }

    pub fn remove_session_note(
        &mut self,
        note_id: &str,
        viewport: Viewport,
    ) -> Result<&'static str, String> {
        if let Some(index) = self
            .live_notes
            .iter()
            .position(|note| note.note.id.as_deref() == Some(note_id))
        {
            self.live_notes.remove(index);
            self.dirty = true;
            self.rebuild(viewport, true);
            return Ok("agent");
        }
        if let Some(index) = self.human_notes.iter().position(|note| note.id == note_id) {
            self.human_notes.remove(index);
            self.dirty = true;
            self.rebuild(viewport, true);
            return Ok("user");
        }
        Err(format!("No live or user comment matches id {note_id}."))
    }

    pub fn validate_session_file(&self, requested: &str) -> Result<(), String> {
        self.files
            .iter()
            .any(|file| {
                file.id == requested
                    || file.path == requested
                    || file.previous_path.as_deref() == Some(requested)
            })
            .then_some(())
            .ok_or_else(|| format!("No diff file matches {requested}."))
    }

    pub fn navigate_session_target(
        &mut self,
        file_path: Option<&str>,
        hunk_index: Option<usize>,
        side: Option<NoteAnchorSide>,
        line: Option<u32>,
        comment_delta: Option<i32>,
        viewport: Viewport,
    ) -> Result<(String, String, usize), String> {
        let (file_id, target_hunk) = if let Some(delta) = comment_delta {
            let targets = self
                .annotated_hunk_targets()
                .into_iter()
                .filter(|target| {
                    self.visible_indices.iter().any(|index| {
                        self.files[*index].id == target.file_id
                            && target.hunk_index < self.files[*index].hunks.len()
                    })
                })
                .collect::<Vec<_>>();
            if targets.is_empty() {
                return Err("No annotated hunks found in the current review.".into());
            }
            let current = targets
                .iter()
                .position(|target| {
                    Some(target.file_id.as_str()) == self.selected_file_id.as_deref()
                        && Some(target.hunk_index) == self.selected_hunk_index
                })
                .unwrap_or_else(|| if delta < 0 { 0 } else { targets.len() - 1 });
            let next = wrapping_index(current, targets.len(), delta)
                .ok_or_else(|| "No annotated hunks found in the current review.".to_owned())?;
            (targets[next].file_id.clone(), targets[next].hunk_index)
        } else {
            let requested = file_path.ok_or_else(|| {
                "navigate requires --file when not using comment navigation".to_owned()
            })?;
            let file = self
                .files
                .iter()
                .find(|file| {
                    file.id == requested
                        || file.path == requested
                        || file.previous_path.as_deref() == Some(requested)
                })
                .ok_or_else(|| format!("No diff file matches {requested}."))?;
            let target_hunk = if let Some(index) = hunk_index {
                index
            } else {
                let (side, line) = side
                    .zip(line)
                    .ok_or_else(|| "navigate requires a hunk or both side and line".to_owned())?;
                file.hunks
                    .iter()
                    .position(|hunk| {
                        hunk.lines.iter().any(|candidate| match side {
                            NoteAnchorSide::Old => candidate.old_lineno == Some(line),
                            NoteAnchorSide::New => candidate.new_lineno == Some(line),
                        })
                    })
                    .ok_or_else(|| {
                        format!("No diff hunk in {requested} matches the requested target.")
                    })?
            };
            if target_hunk >= file.hunks.len() {
                return Err(format!(
                    "No diff hunk in {requested} matches the requested target."
                ));
            }
            (file.id.clone(), target_hunk)
        };
        self.select_target(file_id.clone(), target_hunk, viewport);
        let file = self
            .files
            .iter()
            .find(|file| file.id == file_id)
            .expect("selected session file exists");
        Ok((file.id.clone(), file.path.clone(), target_hunk))
    }

    pub fn export_annotations(&self) -> Vec<Annotation> {
        self.human_notes
            .iter()
            .filter_map(|note| {
                let file = self
                    .files
                    .iter()
                    .find(|file| file.id == note.target.file_id)?;
                Some(Annotation {
                    file: file.path.clone(),
                    flat_start: 0,
                    flat_end: 0,
                    display_range: target_display_range(&note.target),
                    diff_context: target_diff_context(file, &note.target),
                    comment: note.body.clone(),
                })
            })
            .collect()
    }

    pub fn human_note_draft(&self) -> Option<&HumanNoteDraft> {
        self.human_note_draft.as_ref()
    }

    pub fn human_note_draft_annotation(&self) -> Option<Annotation> {
        let draft = self.human_note_draft.as_ref()?;
        let file = self
            .files
            .iter()
            .find(|file| file.id == draft.target.file_id)?;
        Some(Annotation {
            file: file.path.clone(),
            flat_start: 0,
            flat_end: 0,
            display_range: target_display_range(&draft.target),
            diff_context: target_diff_context(file, &draft.target),
            comment: draft.body.clone(),
        })
    }

    pub fn begin_human_note(
        &mut self,
        selection: Option<(SelectionPoint, SelectionPoint)>,
        viewport: Viewport,
    ) -> Option<String> {
        self.ensure_geometry(viewport);
        let target = self.note_target_for_selection(selection)?;
        let id = format!("draft:{}", self.next_human_note_id);
        self.next_human_note_id = self.next_human_note_id.saturating_add(1);
        self.human_note_draft = Some(HumanNoteDraft {
            id: id.clone(),
            target,
            remote_target: None,
            body: String::new(),
            caret: 0,
            editing: None,
        });
        self.dirty = true;
        self.rebuild(viewport, true);
        Some(id)
    }

    pub fn begin_ask(
        &mut self,
        selection: Option<(SelectionPoint, SelectionPoint)>,
        viewport: Viewport,
    ) -> AskStart {
        self.ensure_geometry(viewport);
        let thread = self.ask_thread_root(selection).map(|root| {
            (
                root.id.clone(),
                root.target.clone(),
                self.thread_is_pending(&root.id),
            )
        });
        // A follow-up with nothing to build on would be a question about an answer that
        // does not exist yet, so refuse rather than silently starting a bare thread.
        if let Some((_, _, true)) = thread {
            return AskStart::ThreadPending;
        }
        // A follow-up reuses the root's target verbatim. Deriving it from the cursor would
        // collapse a multi-line question to its first line, because a note row's key
        // carries only the range starts.
        let (thread_id, target) = match thread {
            Some((root_id, root_target, _)) => (Some(root_id), root_target),
            None => (
                None,
                match self.note_target_for_selection(selection) {
                    Some(target) => target,
                    None => return AskStart::Unavailable,
                },
            ),
        };
        let id = format!("ask:{}", self.next_ask_id);
        self.next_ask_id = self.next_ask_id.saturating_add(1);
        self.ask_draft = Some(AskDraft {
            thread_id: thread_id.unwrap_or_else(|| id.clone()),
            id: id.clone(),
            target,
            question: String::new(),
            caret: 0,
        });
        self.dirty = true;
        self.rebuild(viewport, true);
        AskStart::Started(id)
    }

    /// The root question whose thread a new question at `selection` should join: either the
    /// answer card the cursor is parked on, or the most recent question whose lines contain
    /// the anchor row. `None` starts a fresh thread.
    fn ask_thread_root(
        &self,
        selection: Option<(SelectionPoint, SelectionPoint)>,
    ) -> Option<&AskNote> {
        let geometry = self.geometry.as_ref()?;
        let index = match selection {
            Some((anchor, focus)) => anchor.row.min(focus.row),
            None => {
                let selected = self.selected_row_key.as_ref()?;
                geometry
                    .rows
                    .iter()
                    .position(|bound| &bound.key == selected)?
            }
        };
        let key = &geometry.rows.get(index)?.key;
        let matched = key
            .note_id
            .as_deref()
            .and_then(|note_id| self.ask_notes.iter().find(|note| note.id == note_id))
            .or_else(|| {
                self.ask_notes
                    .iter()
                    .rev()
                    .find(|note| note.target.covers(&key.file_id, key.old_line, key.new_line))
            })?;
        let thread_id = matched.thread_id.as_str();
        self.ask_notes.iter().find(|note| note.id == thread_id)
    }

    fn thread_is_pending(&self, thread_id: &str) -> bool {
        self.ask_notes
            .iter()
            .rfind(|note| note.thread_id == thread_id)
            .is_some_and(|note| note.state == AskNoteState::Pending)
    }

    /// Every answered turn of a thread, oldest first, as `(question, answer)`. Pending and
    /// failed turns are skipped: neither carries anything the next question can build on.
    pub fn ask_thread_history(&self, thread_id: &str) -> Vec<(String, String)> {
        self.ask_notes
            .iter()
            .filter(|note| note.thread_id == thread_id)
            .filter_map(|note| match &note.state {
                AskNoteState::Answered(answer) => Some((note.question.clone(), answer.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn update_ask_draft(&mut self, question: &str, viewport: Viewport) {
        let Some(draft) = self.ask_draft.as_mut() else {
            return;
        };
        draft.question = sanitize_terminal_text(question, false);
        draft.caret = draft.caret.min(draft.question.chars().count());
        self.dirty = true;
        self.rebuild(viewport, true);
    }

    /// Moves the caret of whichever draft is open. Kept separate from the text setters so a
    /// pure motion never re-sanitizes or re-wraps the body.
    pub fn set_draft_caret(&mut self, caret: usize, viewport: Viewport) {
        let moved = if let Some(draft) = self.ask_draft.as_mut() {
            let clamped = caret.min(draft.question.chars().count());
            std::mem::replace(&mut draft.caret, clamped) != clamped
        } else if let Some(draft) = self.human_note_draft.as_mut() {
            let clamped = caret.min(draft.body.chars().count());
            std::mem::replace(&mut draft.caret, clamped) != clamped
        } else {
            false
        };
        if moved {
            self.dirty = true;
            self.rebuild(viewport, true);
        }
    }

    pub fn cancel_ask_draft(&mut self, viewport: Viewport) {
        if self.ask_draft.take().is_some() {
            self.dirty = true;
            self.rebuild(viewport, true);
        }
    }

    /// Moves the draft into the pending list and returns what the caller needs to build
    /// the provider request: the note id, the file it is anchored to, and the target.
    pub fn commit_ask_draft(&mut self, viewport: Viewport) -> Option<AskNote> {
        let draft = self.ask_draft.take()?;
        let question = draft.question.trim().to_owned();
        if question.is_empty() {
            self.dirty = true;
            self.rebuild(viewport, true);
            return None;
        }
        let note = AskNote {
            id: draft.id,
            thread_id: draft.thread_id,
            target: draft.target,
            question,
            state: AskNoteState::Pending,
        };
        self.ask_notes.push(note.clone());
        self.dirty = true;
        self.rebuild(viewport, true);
        Some(note)
    }

    pub fn resolve_ask(&mut self, id: &str, state: AskNoteState, viewport: Viewport) -> bool {
        let state = match state {
            AskNoteState::Answered(body) => AskNoteState::Answered(clamp_answer(&body)),
            other => other,
        };
        let Some(note) = self.ask_notes.iter_mut().find(|note| note.id == id) else {
            return false;
        };
        note.state = state;
        self.dirty = true;
        self.rebuild(viewport, true);
        true
    }

    pub fn ask_notes(&self) -> &[AskNote] {
        &self.ask_notes
    }

    /// The note card the cursor currently sits on, if any.
    pub fn selected_note_id(&self) -> Option<&str> {
        self.selected_row_key
            .as_ref()
            .and_then(|key| key.note_id.as_deref())
    }

    pub fn begin_remote_human_note(
        &mut self,
        selection: Option<(SelectionPoint, SelectionPoint)>,
        viewport: Viewport,
    ) -> Result<Option<InlineCommentTarget>, InlineTargetError> {
        self.ensure_geometry(viewport);
        let geometry = self
            .geometry
            .as_ref()
            .ok_or(InlineTargetError::NoDiffLine)?;
        let (start, end) = if let Some((anchor, focus)) = selection {
            (anchor.row.min(focus.row), anchor.row.max(focus.row))
        } else {
            let selected = self
                .selected_row_key
                .as_ref()
                .ok_or(InlineTargetError::NoDiffLine)?;
            let index = geometry
                .rows
                .iter()
                .position(|bound| &bound.key == selected)
                .ok_or(InlineTargetError::NoDiffLine)?;
            (index, index)
        };
        let rows = geometry
            .rows
            .get(start..=end.min(geometry.rows.len().saturating_sub(1)))
            .ok_or(InlineTargetError::NoDiffLine)?;
        let file_id = rows
            .first()
            .map(|row| row.key.file_id.as_str())
            .ok_or(InlineTargetError::NoDiffLine)?;
        if rows.iter().any(|row| row.key.file_id != file_id) {
            return Err(InlineTargetError::CrossFile);
        }

        let mut selected_side = None;
        let mut lines = Vec::with_capacity(rows.len());
        for bound in rows {
            let RowOwner::File { file_index } = bound.owner else {
                return Err(InlineTargetError::NoDiffLine);
            };
            let row = self
                .planned_files
                .get(file_index)
                .and_then(|file| file.plan.rows.get(bound.row_index))
                .ok_or(InlineTargetError::NoDiffLine)?;
            let (side, line) = match (self.effective_layout, row) {
                (EffectiveLayout::Split, super::row::ReviewRow::Split { left, right, .. }) => {
                    match self.focused_side {
                        ReviewSide::Left => (
                            RemoteLineSide::Left,
                            (left.kind != super::row::CellKind::Empty)
                                .then_some(left.old_line)
                                .flatten(),
                        ),
                        ReviewSide::Right => (
                            RemoteLineSide::Right,
                            (right.kind != super::row::CellKind::Empty)
                                .then_some(right.new_line)
                                .flatten(),
                        ),
                    }
                }
                (EffectiveLayout::Stack, super::row::ReviewRow::Stack { cell, .. }) => {
                    match cell.kind {
                        super::row::CellKind::Addition => (RemoteLineSide::Right, cell.new_line),
                        super::row::CellKind::Deletion => (RemoteLineSide::Left, cell.old_line),
                        super::row::CellKind::Context => (RemoteLineSide::Right, cell.new_line),
                        super::row::CellKind::Empty => {
                            return Err(InlineTargetError::NoDiffLine);
                        }
                    }
                }
                _ => return Err(InlineTargetError::NoDiffLine),
            };
            if selected_side.is_some_and(|selected| selected != side) {
                return Err(InlineTargetError::CrossSide);
            }
            selected_side = Some(side);
            lines.push(line.ok_or(InlineTargetError::EmptySide(side))?);
        }
        let side = selected_side.ok_or(InlineTargetError::NoDiffLine)?;
        lines.dedup();
        if lines.is_empty() {
            return Err(InlineTargetError::EmptySide(side));
        }
        if lines.windows(2).any(|pair| pair[1] != pair[0] + 1) {
            return Err(InlineTargetError::Discontinuous(side));
        }
        let file = self
            .files
            .iter()
            .find(|file| file.id == file_id)
            .ok_or(InlineTargetError::NoDiffLine)?;
        let start_line = lines[0];
        let end_line = *lines.last().expect("nonempty lines");
        let remote_target = InlineCommentTarget {
            path: file.path.clone(),
            side,
            start_line,
            end_line,
        };
        let range = Some(LineRange {
            start: start_line,
            end: end_line,
        });
        let target = match side {
            RemoteLineSide::Left => resolve_ranges_target(file, range, None),
            RemoteLineSide::Right => resolve_ranges_target(file, None, range),
        };
        let id = format!("draft:{}", self.next_human_note_id);
        self.next_human_note_id = self.next_human_note_id.saturating_add(1);
        self.human_note_draft = Some(HumanNoteDraft {
            id,
            target,
            remote_target: Some(remote_target.clone()),
            body: String::new(),
            caret: 0,
            editing: None,
        });
        self.dirty = true;
        self.rebuild(viewport, true);
        Ok(Some(remote_target))
    }

    /// The lines Ask would anchor on for `selection`, or for the cursor row when there is none.
    pub fn target_at(
        &mut self,
        selection: Option<(SelectionPoint, SelectionPoint)>,
        viewport: Viewport,
    ) -> Option<NoteTarget> {
        self.ensure_geometry(viewport);
        self.note_target_for_selection(selection)
    }

    fn note_target_for_selection(
        &self,
        selection: Option<(SelectionPoint, SelectionPoint)>,
    ) -> Option<NoteTarget> {
        let geometry = self.geometry.as_ref()?;
        let (start, end) = if let Some((anchor, focus)) = selection {
            (anchor.row.min(focus.row), anchor.row.max(focus.row))
        } else {
            let selected = self.selected_row_key.as_ref()?;
            let index = geometry
                .rows
                .iter()
                .position(|bound| &bound.key == selected)?;
            (index, index)
        };
        let anchor = geometry.rows.get(start)?;
        let file = self
            .files
            .iter()
            .find(|file| file.id == anchor.key.file_id)?;
        let rows = geometry
            .rows
            .get(start..=end.min(geometry.rows.len().saturating_sub(1)))?;
        let matching = rows
            .iter()
            .filter(|row| row.key.file_id == anchor.key.file_id);
        let old_range = line_range(matching.clone().filter_map(|row| row.key.old_line));
        let new_range = line_range(matching.filter_map(|row| row.key.new_line));
        Some(resolve_ranges_target(file, old_range, new_range))
    }

    pub fn update_human_note_draft(&mut self, body: &str, viewport: Viewport) -> bool {
        let Some(draft) = &mut self.human_note_draft else {
            return false;
        };
        draft.body = sanitize_terminal_text(body, false);
        draft.caret = draft.caret.min(draft.body.chars().count());
        self.dirty = true;
        self.rebuild(viewport, true);
        true
    }

    pub fn cancel_human_note_draft(&mut self, viewport: Viewport) -> bool {
        let cancelled = self.human_note_draft.take().is_some();
        if cancelled {
            self.dirty = true;
            self.rebuild(viewport, true);
        }
        cancelled
    }

    pub fn save_human_note_draft(&mut self, viewport: Viewport) -> Option<String> {
        let draft = self.human_note_draft.take()?;
        let body = draft.body.trim().to_owned();
        let id = if let Some(editing) = draft.editing {
            if body.is_empty() {
                self.human_notes.retain(|note| note.id != editing);
            } else if let Some(note) = self.human_notes.iter_mut().find(|note| note.id == editing) {
                note.body = body;
            }
            editing
        } else if body.is_empty() {
            self.dirty = true;
            self.rebuild(viewport, true);
            return None;
        } else {
            let id = draft.id.replacen("draft:", "human:", 1);
            self.human_notes.push(HumanNote {
                id: id.clone(),
                target: draft.target,
                remote_target: draft.remote_target,
                body,
                created_at: None,
                updated_at: None,
            });
            id
        };
        self.dirty = true;
        self.rebuild(viewport, true);
        Some(id)
    }

    pub fn edit_human_note(&mut self, id: &str, viewport: Viewport) -> bool {
        let Some(note) = self.human_notes.iter().find(|note| note.id == id).cloned() else {
            return false;
        };
        // Reopening a saved note puts the caret at the end, where a reviewer resumes typing.
        let caret = note.body.chars().count();
        self.human_note_draft = Some(HumanNoteDraft {
            id: format!("draft:{id}"),
            target: note.target,
            remote_target: note.remote_target,
            body: note.body,
            caret,
            editing: Some(note.id),
        });
        self.dirty = true;
        self.rebuild(viewport, true);
        true
    }

    pub fn add_human_note(
        &mut self,
        file_path: &str,
        new_range: Option<LineRange>,
        old_range: Option<LineRange>,
        body: &str,
        viewport: Viewport,
    ) -> String {
        let Some(file) = self.files.iter().find(|file| {
            file.id == file_path
                || file.path == file_path
                || file.previous_path.as_deref() == Some(file_path)
        }) else {
            return String::new();
        };
        let id = format!("human:{}", self.next_human_note_id);
        self.next_human_note_id = self.next_human_note_id.saturating_add(1);
        self.human_notes.push(HumanNote {
            id: id.clone(),
            target: resolve_ranges_target(file, old_range, new_range),
            remote_target: None,
            body: sanitize_terminal_text(body, false),
            created_at: None,
            updated_at: None,
        });
        self.dirty = true;
        self.rebuild(viewport, true);
        id
    }

    pub fn remove_human_note(&mut self, id: &str, viewport: Viewport) -> bool {
        let initial = self.human_notes.len();
        self.human_notes.retain(|note| note.id != id);
        let removed = self.human_notes.len() != initial;
        if removed {
            self.dirty = true;
            self.rebuild(viewport, true);
        }
        removed
    }

    pub fn clear_human_notes(&mut self, file: Option<&str>, viewport: Viewport) -> usize {
        let initial = self.human_notes.len();
        self.human_notes.retain(|note| {
            file.is_some_and(|file| {
                note.target.file_id != file
                    && self.files.iter().any(|candidate| {
                        candidate.id == note.target.file_id
                            && candidate.path != file
                            && candidate.previous_path.as_deref() != Some(file)
                    })
            })
        });
        let removed = initial.saturating_sub(self.human_notes.len());
        if removed > 0 {
            self.dirty = true;
            self.rebuild(viewport, true);
        }
        removed
    }

    pub fn snapshot(&mut self, viewport: Viewport) -> &ReviewSnapshot {
        self.ensure_geometry(viewport);
        self.observe_viewport_progress(viewport);
        &self.snapshot
    }

    pub fn view_preferences(&self) -> ReviewViewPreferences {
        ReviewViewPreferences {
            layout: self.options.layout,
            show_sidebar: self.sidebar_override.unwrap_or(self.options.show_sidebar),
            line_numbers: self.options.line_numbers,
            wrap_lines: self.options.wrap_lines,
            hunk_headers: self.options.hunk_headers,
            agent_notes: self.options.agent_notes,
        }
    }

    pub(crate) fn render_view(&mut self, viewport: Viewport) -> ReviewRenderView<'_> {
        self.ensure_geometry(viewport);
        self.observe_viewport_progress(viewport);
        ReviewRenderView {
            files: &self.files,
            visible_indices: &self.visible_indices,
            planned_files: &self.planned_files,
            trailer_plan: self.trailer_plan.as_ref(),
            geometry: self
                .geometry
                .as_ref()
                .expect("geometry exists after ensure_geometry"),
            snapshot: &self.snapshot,
            cursor_key: self.selected_row_key.as_ref(),
            cursor_cell: self.cursor_cell(),
            focused_side: self.focused_side,
        }
    }

    pub fn hit_test(&mut self, point: ReviewPoint, viewport: Viewport) -> Option<ReviewHit> {
        self.ensure_geometry(viewport);
        if point.x >= viewport.width || point.y >= viewport.height {
            return None;
        }
        if point.x == viewport.width.saturating_sub(1)
            && self.snapshot.total_height > usize::from(viewport.height)
        {
            return Some(ReviewHit::Scrollbar);
        }
        let content_x = if self.actual_sidebar {
            if point.x < self.sidebar_width {
                return self
                    .snapshot
                    .sidebar_entries
                    .get(usize::from(point.y))
                    .and_then(|entry| match entry {
                        SidebarEntrySnapshot::File { id, .. } => {
                            Some(ReviewHit::SidebarFile(id.clone()))
                        }
                        SidebarEntrySnapshot::Group { .. } => None,
                    });
            }
            if point.x == self.sidebar_width {
                return Some(ReviewHit::SidebarDivider);
            }
            self.sidebar_width.saturating_add(SIDEBAR_DIVIDER_WIDTH)
        } else {
            0
        };
        let relative_x = usize::from(point.x.saturating_sub(content_x));
        let absolute_y = self.scroll_top.saturating_add(usize::from(point.y));
        let geometry = self.geometry.as_ref()?;
        let row_index = geometry
            .rows
            .partition_point(|row| row.top.saturating_add(row.height) <= absolute_y);
        let bound = geometry.rows.get(row_index)?;
        if absolute_y < bound.top || absolute_y >= bound.top.saturating_add(bound.height) {
            return None;
        }
        let plan = match bound.owner {
            RowOwner::File { file_index } => &self.planned_files.get(file_index)?.plan,
            RowOwner::Trailer => self.trailer_plan.as_ref()?,
        };
        let row = plan.rows.get(bound.row_index)?;
        match row {
            ReviewRow::Collapsed { gap, .. } => Some(ReviewHit::Collapsed(gap.key.clone())),
            ReviewRow::Note { card, .. } => Some(ReviewHit::Note(card.id.clone())),
            ReviewRow::CompactedFile { key } => Some(ReviewHit::CompactedFile(key.file_id.clone())),
            ReviewRow::Stack { .. } => {
                let columns = stack_columns(
                    self.content_width(viewport),
                    plan.line_number_digits,
                    self.options.line_numbers,
                );
                let local = relative_x.checked_sub(columns.text_cell)?;
                if local >= columns.code_width {
                    return None;
                }
                let wrap_line = absolute_y.saturating_sub(bound.top);
                let offset = if self.options.wrap_lines {
                    wrap_line.saturating_mul(columns.code_width)
                } else {
                    self.horizontal_offset
                };
                Some(ReviewHit::Diff(SelectionPoint::new(
                    row_index,
                    columns
                        .text_cell
                        .saturating_add(offset)
                        .saturating_add(local),
                )))
            }
            ReviewRow::Split { .. } => {
                let columns = split_columns(
                    self.content_width(viewport),
                    plan.line_number_digits,
                    self.options.line_numbers,
                );
                let (text_cell, code_width) = if relative_x < columns.divider_cell {
                    (columns.left_text_cell, columns.left_code_width)
                } else if relative_x > columns.divider_cell {
                    (columns.right_text_cell, columns.right_code_width)
                } else {
                    return None;
                };
                let local = relative_x.checked_sub(text_cell)?;
                if local >= code_width {
                    return None;
                }
                let wrap_line = absolute_y.saturating_sub(bound.top);
                let offset = if self.options.wrap_lines {
                    wrap_line.saturating_mul(code_width)
                } else {
                    self.horizontal_offset
                };
                Some(ReviewHit::Diff(SelectionPoint::new(
                    row_index,
                    text_cell.saturating_add(offset).saturating_add(local),
                )))
            }
            ReviewRow::HunkHeader { .. } | ReviewRow::Placeholder { .. } => None,
        }
    }

    /// Remembers where the reviewer clicked code, so a language-server query on that row can
    /// use the clicked character. The cell is stored relative to the head text, keyed by the
    /// row, so re-layout or resizing cannot point it at another row.
    pub fn note_click(&mut self, point: SelectionPoint, viewport: Viewport) {
        self.ensure_geometry(viewport);
        self.last_click = self.geometry.as_ref().and_then(|geometry| {
            let bound = geometry.rows.get(point.row)?;
            let RowOwner::File { file_index } = bound.owner else {
                return None;
            };
            let plan = &self.planned_files.get(file_index)?.plan;
            let row = plan.rows.get(bound.row_index)?;
            let cell = self
                .head_text_cells(row, plan.line_number_digits, viewport)
                .into_iter()
                .find(|(start, end)| point.cell >= *start && point.cell < *end)
                .map(|(start, _)| point.cell - start)?;
            Some((bound.key.clone(), cell))
        });
    }

    /// Cell ranges that show head-version code on `row`: the stack text, the right split
    /// column, and the left one too when it shows context.
    fn head_text_cells(
        &self,
        row: &ReviewRow,
        line_number_digits: usize,
        viewport: Viewport,
    ) -> Vec<(usize, usize)> {
        let content_width = self.content_width(viewport);
        match row {
            ReviewRow::Stack { .. } => {
                let columns =
                    stack_columns(content_width, line_number_digits, self.options.line_numbers);
                vec![(columns.text_cell, usize::MAX)]
            }
            ReviewRow::Split { left, right, .. } => {
                let columns =
                    split_columns(content_width, line_number_digits, self.options.line_numbers);
                let mut cells = Vec::new();
                if right.new_line.is_some() {
                    cells.push((columns.right_text_cell, usize::MAX));
                }
                if left.kind == CellKind::Context {
                    cells.push((columns.left_text_cell, columns.divider_cell));
                }
                cells
            }
            _ => Vec::new(),
        }
    }

    /// The head-version line under the cursor, for language-server queries. A row of only
    /// removed code is refused; so is the removed half of a split pair when the left side has
    /// focus. The column comes from the last click when it was on this row.
    pub fn head_cursor(&mut self, viewport: Viewport) -> Result<HeadCursor, CursorRefusal> {
        self.ensure_geometry(viewport);
        let key = self
            .selected_row_key
            .as_ref()
            .ok_or(CursorRefusal::NoCodeLine)?;
        let bound = self
            .geometry
            .as_ref()
            .and_then(|geometry| geometry.row_by_key(key))
            .ok_or(CursorRefusal::NoCodeLine)?;
        let RowOwner::File { file_index } = bound.owner else {
            return Err(CursorRefusal::NoCodeLine);
        };
        let row = &self.planned_files[file_index].plan.rows[bound.row_index];
        let (old_line, new_line) = match row {
            ReviewRow::Stack { .. } | ReviewRow::Split { .. } => {
                row.cursor_lines(self.focused_side == ReviewSide::Right)
            }
            _ => return Err(CursorRefusal::NoCodeLine),
        };
        let line = head_line(old_line, new_line)?;
        let row_text = match row {
            ReviewRow::Stack { cell, .. } => cell.text(),
            ReviewRow::Split { right, .. } if right.new_line == Some(line) => right.text(),
            ReviewRow::Split { left, .. } => left.text(),
            _ => String::new(),
        };
        let file = self
            .files
            .iter()
            .find(|file| file.id == key.file_id)
            .ok_or(CursorRefusal::NoCodeLine)?;
        // The diff keeps raw text; rows expanded from file context only have display text.
        let content = file
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .find(|candidate| candidate.new_lineno == Some(line))
            .map_or(row_text, |candidate| candidate.content.clone());
        let click_cell = self.cursor_cell();
        Ok(HeadCursor {
            path: file.path.clone(),
            line,
            content,
            click_cell,
        })
    }

    /// The stored column when it belongs to the cursor row; any other row falls back to its
    /// first identifier.
    fn cursor_cell(&self) -> Option<usize> {
        self.last_click
            .as_ref()
            .filter(|(clicked, _)| Some(clicked) == self.selected_row_key.as_ref())
            .map(|(_, cell)| *cell)
    }

    /// Moves the column on the cursor row to the next or previous symbol, staying put when there
    /// is none that way or the row has no head-version code.
    fn move_symbol(&mut self, forward: bool, viewport: Viewport) {
        let Ok(cursor) = self.head_cursor(viewport) else {
            return;
        };
        let Some(cell) = step_symbol(&cursor.content, cursor.click_cell, forward) else {
            return;
        };
        if let Some(key) = self.selected_row_key.clone() {
            self.last_click = Some((key, cell));
        }
    }

    /// Moves the cursor to head line `line` of `path` when that line is a row of the current
    /// diff. Returns false when the file is not in the diff, is filtered out or compacted, or the
    /// line sits outside its hunks.
    pub fn select_head_line(&mut self, path: &str, line: u32, viewport: Viewport) -> bool {
        self.ensure_geometry(viewport);
        let Some(file_id) = self
            .files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.id.clone())
        else {
            return false;
        };
        let target = self.selectable_indices().find(|index| {
            self.geometry
                .as_ref()
                .and_then(|geometry| geometry.rows.get(*index))
                .filter(|bound| bound.key.file_id == file_id)
                .and_then(|bound| {
                    row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound)
                })
                .is_some_and(|row| row.cursor_lines(true).1 == Some(line))
        });
        let Some(index) = target else {
            return false;
        };
        self.set_cursor_index(index);
        let has_right = self
            .selected_row_key
            .as_ref()
            .and_then(|key| self.geometry.as_ref()?.row_by_key(key))
            .and_then(|bound| row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound))
            .is_some_and(|row| row.available_sides().1);
        if has_right {
            self.focused_side = ReviewSide::Right;
        }
        self.ensure_cursor_visible(viewport);
        self.refresh_snapshot();
        true
    }

    pub fn selection_text(
        &mut self,
        anchor: SelectionPoint,
        focus: SelectionPoint,
        viewport: Viewport,
    ) -> String {
        self.ensure_geometry(viewport);
        let rows = self.selection_rows(viewport, self.options.copy_decorations);
        project_selection(&rows, anchor, focus)
    }

    /// Copies the same selection as [`Self::selection_text`] as code only, each line
    /// prefixed with its unified-diff marker. Ignores `copy_decorations`: the gutter
    /// already carries a sign, so mixing both would double it.
    pub fn selection_text_with_markers(
        &mut self,
        anchor: SelectionPoint,
        focus: SelectionPoint,
        viewport: Viewport,
    ) -> String {
        self.ensure_geometry(viewport);
        project_selection_with_markers(&self.selection_rows(viewport, false), anchor, focus)
    }

    pub fn selected_line_range(
        &mut self,
        viewport: Viewport,
    ) -> Option<(SelectionPoint, SelectionPoint)> {
        self.ensure_geometry(viewport);
        let geometry = self.geometry.as_ref()?;
        let selected = self.selected_row_key.as_ref()?;
        let selected_index = geometry
            .rows
            .iter()
            .position(|bound| &bound.key == selected)?;
        geometry.rows[selected_index..]
            .iter()
            .enumerate()
            .find_map(|(offset, bound)| {
                if bound.key.file_id != selected.file_id || bound.hunk_index != selected.hunk_index
                {
                    return None;
                }
                let RowOwner::File { file_index } = bound.owner else {
                    return None;
                };
                let plan = &self.planned_files[file_index].plan;
                let row_index = selected_index.saturating_add(offset);
                match &plan.rows[bound.row_index] {
                    ReviewRow::Stack { cell, .. } => {
                        let columns = stack_columns(
                            self.content_width(viewport),
                            plan.line_number_digits,
                            self.options.line_numbers,
                        );
                        let (start, width) = if self.options.copy_decorations {
                            (
                                1,
                                columns
                                    .gutter
                                    .saturating_add(UnicodeWidthStr::width(cell.text().as_str())),
                            )
                        } else {
                            (
                                columns.text_cell,
                                UnicodeWidthStr::width(cell.text().as_str()),
                            )
                        };
                        Some((
                            SelectionPoint::new(row_index, start),
                            SelectionPoint::new(row_index, start.saturating_add(width)),
                        ))
                    }
                    ReviewRow::Split { left, right, .. } => {
                        let columns = split_columns(
                            self.content_width(viewport),
                            plan.line_number_digits,
                            self.options.line_numbers,
                        );
                        let (text_cell, text) = if right.text().is_empty() {
                            (
                                if self.options.copy_decorations {
                                    1
                                } else {
                                    columns.left_text_cell
                                },
                                left.text(),
                            )
                        } else {
                            (
                                if self.options.copy_decorations {
                                    columns.divider_cell.saturating_add(1)
                                } else {
                                    columns.right_text_cell
                                },
                                right.text(),
                            )
                        };
                        let width = UnicodeWidthStr::width(text.as_str()).saturating_add(
                            if self.options.copy_decorations {
                                columns.gutter
                            } else {
                                0
                            },
                        );
                        Some((
                            SelectionPoint::new(row_index, text_cell),
                            SelectionPoint::new(row_index, text_cell.saturating_add(width)),
                        ))
                    }
                    ReviewRow::HunkHeader { .. }
                    | ReviewRow::CompactedFile { .. }
                    | ReviewRow::Collapsed { .. }
                    | ReviewRow::Placeholder { .. }
                    | ReviewRow::Note { .. } => None,
                }
            })
    }

    pub fn resize_sidebar(&mut self, width: u16, viewport: Viewport) {
        let maximum = viewport
            .width
            .saturating_sub(MIN_CONTENT_WIDTH + SIDEBAR_DIVIDER_WIDTH)
            .max(MIN_SIDEBAR_WIDTH);
        let width = width.clamp(MIN_SIDEBAR_WIDTH, maximum);
        if self.sidebar_width != width {
            self.sidebar_width = width;
            self.dirty = true;
            self.rebuild(viewport, true);
        }
    }

    pub fn scroll_to_mouse_row(&mut self, row: u16, viewport: Viewport) {
        self.ensure_geometry(viewport);
        let denominator = usize::from(viewport.height.saturating_sub(1)).max(1);
        self.scroll_top = self
            .max_scroll_top()
            .saturating_mul(usize::from(row.min(viewport.height.saturating_sub(1))))
            / denominator;
        self.select_from_viewport(viewport);
        self.refresh_snapshot();
    }

    pub fn toggle_context(
        &mut self,
        loader: &mut dyn ContextSourceLoader,
        viewport: Viewport,
    ) -> Result<bool, SourceFailure> {
        self.toggle_context_target(None, loader, viewport)
    }

    pub fn toggle_context_gap(
        &mut self,
        gap: &GapKey,
        loader: &mut dyn ContextSourceLoader,
        viewport: Viewport,
    ) -> Result<bool, SourceFailure> {
        self.toggle_context_target(Some(gap.clone()), loader, viewport)
    }

    fn toggle_context_target(
        &mut self,
        requested: Option<GapKey>,
        loader: &mut dyn ContextSourceLoader,
        viewport: Viewport,
    ) -> Result<bool, SourceFailure> {
        self.ensure_geometry(viewport);
        let file_id = requested
            .as_ref()
            .map(|gap| gap.file_id.clone())
            .or_else(|| self.selected_file_id.clone())
            .ok_or(SourceFailure::Unavailable)?;
        let file = self
            .files
            .iter()
            .find(|file| file.id == file_id)
            .cloned()
            .ok_or(SourceFailure::Unavailable)?;
        let selected_hunk = requested.as_ref().map_or_else(
            || self.selected_hunk_index.unwrap_or(0),
            |gap| gap.hunk_index,
        );
        let initial_gaps = self.contexts.get(&file_id).map_or_else(
            || derive_collapsed_gaps(&file, None),
            |context| context.gaps(&file),
        );
        let mut target =
            requested.filter(|requested| initial_gaps.iter().any(|gap| gap.key == *requested));
        if target.is_none() {
            target = select_gap_for_toggle(&initial_gaps, selected_hunk).cloned();
        }

        if let Some(target) = &target
            && self
                .contexts
                .get(&file_id)
                .is_some_and(|context| context.expanded.contains(target))
        {
            self.contexts
                .entry(file_id)
                .or_default()
                .expanded
                .remove(target);
            self.dirty = true;
            self.rebuild(viewport, true);
            return Ok(false);
        }

        let needs_source = self
            .contexts
            .get(&file_id)
            .is_none_or(|context| context.source.is_none());
        if needs_source {
            let (side, spec) = source_for_context(&file);
            let result = if *spec == crate::diff::model::SourceSpec::None {
                Err(SourceFailure::Unavailable)
            } else {
                loader
                    .load(spec)
                    .and_then(|text| text.ok_or(SourceFailure::Missing))
            };
            self.contexts.entry(file_id.clone()).or_default().source =
                Some(result.map(|text| LoadedContextSource { side, text }));
        }

        let context = self.contexts.entry(file_id.clone()).or_default();
        if target.is_none() {
            let gaps = context.gaps(&file);
            target = select_gap_for_toggle(&gaps, selected_hunk).cloned();
        }
        let Some(target) = target else {
            return context
                .source
                .as_ref()
                .and_then(|source| source.as_ref().err())
                .cloned()
                .map_or(Ok(false), Err);
        };
        context.expanded.insert(target);
        let failure = context
            .source
            .as_ref()
            .and_then(|source| source.as_ref().err())
            .cloned();
        self.dirty = true;
        self.rebuild(viewport, true);
        failure.map_or(Ok(true), Err)
    }

    pub fn replace_files(&mut self, files: Vec<DiffFile>, viewport: Viewport) {
        self.ensure_geometry(viewport);
        let anchor = self.geometry.as_ref().map(|geometry| {
            capture_viewport_anchor(
                geometry,
                self.scroll_top,
                self.selected_file_id.as_deref(),
                self.selected_hunk_index,
            )
        });
        let selected_file_id = self.selected_file_id.clone();
        let selected_hunk_index = self.selected_hunk_index;

        self.files = files;
        if self.options.tests_last {
            order_tests_last(&self.test_file_matcher, &mut self.files);
        }
        self.github_threads = place_github_threads(&self.files, self.github_thread_source.clone());
        self.progress.replace_files(&self.files);
        self.human_notes
            .retain(|note| self.files.iter().any(|file| file.id == note.target.file_id));
        self.live_notes
            .retain(|note| self.files.iter().any(|file| file.id == note.target.file_id));
        if self.human_note_draft.as_ref().is_some_and(|draft| {
            !self
                .files
                .iter()
                .any(|file| file.id == draft.target.file_id)
        }) {
            self.human_note_draft = None;
        }
        self.contexts.clear();
        self.expanded_test_files
            .retain(|id| self.files.iter().any(|file| file.id == *id));
        self.apply_viewed_record();
        // A reload can replace the anchored file; drop questions that no longer have a home.
        self.ask_notes
            .retain(|note| self.files.iter().any(|file| file.id == note.target.file_id));
        if self.ask_draft.as_ref().is_some_and(|draft| {
            !self
                .files
                .iter()
                .any(|file| file.id == draft.target.file_id)
        }) {
            self.ask_draft = None;
        }
        self.geometry = None;
        self.planned_files.clear();
        self.selected_file_id =
            selected_file_id.filter(|id| self.files.iter().any(|file| file.id == *id));
        self.selected_hunk_index = self.selected_file_id.as_ref().map(|id| {
            let hunk_count = self
                .files
                .iter()
                .find(|file| file.id == *id)
                .map_or(0, |file| file.hunks.len());
            selected_hunk_index
                .unwrap_or(0)
                .min(hunk_count.saturating_sub(1))
        });
        self.dirty = true;
        self.rebuild(viewport, false);

        if let (Some(geometry), Some(anchor)) = (self.geometry.as_ref(), anchor.as_ref()) {
            self.scroll_top = restore_viewport_anchor(geometry, anchor);
            self.refresh_snapshot();
        }
    }

    pub fn apply(&mut self, action: ReviewAction, viewport: Viewport) -> ReviewEffect {
        self.ensure_geometry(viewport);
        if self.options.pager_mode && application_only(&action) {
            return ReviewEffect::None;
        }

        match action {
            ReviewAction::Scroll { delta, unit } => {
                let amount = match unit {
                    ScrollUnit::Step => 1,
                    ScrollUnit::HalfPage => (usize::from(viewport.height) / 2).max(1),
                    ScrollUnit::Page => usize::from(viewport.height).max(1),
                };
                self.scroll_top =
                    signed_offset(self.scroll_top, delta, amount).min(self.max_scroll_top());
                self.select_from_viewport(viewport);
                self.refresh_snapshot();
                ReviewEffect::Redraw
            }
            ReviewAction::ScrollHorizontal(delta) => {
                self.horizontal_offset = signed_offset(self.horizontal_offset, delta, 1)
                    .min(self.max_horizontal_offset(viewport));
                self.refresh_snapshot();
                ReviewEffect::Redraw
            }
            ReviewAction::MoveCursor(delta) => {
                self.move_cursor(delta, viewport);
                ReviewEffect::Redraw
            }
            ReviewAction::FocusSide(side) => {
                self.focused_side = side;
                self.snap_focused_side();
                self.refresh_snapshot();
                ReviewEffect::Redraw
            }
            ReviewAction::JumpTop => {
                let target_index = self.selectable_indices().next();
                if let Some(index) = target_index {
                    self.set_cursor_index(index);
                    self.scroll_top = 0;
                }
                self.refresh_snapshot();
                ReviewEffect::Redraw
            }
            ReviewAction::JumpBottom => {
                let target_index = self.selectable_indices().last();
                if let Some(index) = target_index {
                    self.set_cursor_index(index);
                    self.scroll_top = self.max_scroll_top();
                }
                self.refresh_snapshot();
                ReviewEffect::Redraw
            }
            ReviewAction::MoveSymbol(delta) => {
                self.move_symbol(delta > 0, viewport);
                ReviewEffect::Redraw
            }
            ReviewAction::MoveHunk(delta) => {
                self.move_hunk(delta, viewport);
                ReviewEffect::Redraw
            }
            ReviewAction::MoveFile(delta) => {
                self.move_file(delta, viewport);
                ReviewEffect::Redraw
            }
            ReviewAction::MoveAnnotatedHunk(delta) => {
                self.move_annotated_hunk(delta, viewport);
                ReviewEffect::Redraw
            }
            ReviewAction::SelectFile(file_id) => {
                if self.visible_file_ids().any(|visible| visible == file_id) {
                    self.select_target(file_id, 0, viewport);
                }
                ReviewEffect::Redraw
            }
            ReviewAction::SelectNote(note_id) => {
                let target = self.geometry.as_ref().and_then(|geometry| {
                    geometry.rows.iter().enumerate().find_map(|(index, bound)| {
                        matches!(
                            row_for_bound(
                                &self.planned_files,
                                self.trailer_plan.as_ref(),
                                bound,
                            ),
                            Some(ReviewRow::Note { card, .. }) if card.id == note_id
                        )
                        .then_some(index)
                    })
                });
                if let Some(index) = target {
                    self.set_cursor_index(index);
                    self.ensure_cursor_visible(viewport);
                    self.refresh_snapshot();
                }
                ReviewEffect::Redraw
            }
            ReviewAction::SetFilter(filter) => {
                self.filter = filter;
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::SetLayout(layout) => {
                self.options.layout = layout;
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleSidebar => {
                self.sidebar_override = Some(!self.actual_sidebar);
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleLineNumbers => {
                self.options.line_numbers = !self.options.line_numbers;
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleWrap => {
                self.options.wrap_lines = !self.options.wrap_lines;
                if self.options.wrap_lines {
                    self.horizontal_offset = 0;
                }
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleHunkHeaders => {
                self.options.hunk_headers = !self.options.hunk_headers;
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleAgentNotes => {
                self.options.agent_notes = !self.options.agent_notes;
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleTestFiles => {
                self.test_files_compacted = !self.test_files_compacted;
                self.expanded_test_files.clear();
                if self.test_files_compacted {
                    let test_file_ids = self
                        .files
                        .iter()
                        .filter(|file| self.test_file_matcher.is_match(&file.path))
                        .map(|file| file.id.clone())
                        .collect::<Vec<_>>();
                    for file_id in test_file_ids {
                        self.progress.mark_file_reviewed(&file_id);
                    }
                }
                self.dirty = true;
                self.rebuild(viewport, true);
                ReviewEffect::Redraw
            }
            ReviewAction::ToggleFileViewed => self.toggle_file_viewed(viewport),
            ReviewAction::ExpandSelectedFile => match self.selected_compacted_file_id() {
                Some(file_id) => self.expand_compacted_file(file_id, viewport),
                None => ReviewEffect::Redraw,
            },
            ReviewAction::ExpandCompactedFile(file_id) => {
                self.expand_compacted_file(file_id, viewport)
            }
            ReviewAction::FocusFilter => ReviewEffect::FocusFilter,
            ReviewAction::OpenHelp => ReviewEffect::OpenHelp,
            ReviewAction::OpenThemeSelector => ReviewEffect::OpenThemeSelector,
            ReviewAction::StartNote => ReviewEffect::StartNote,
            ReviewAction::StartAsk => ReviewEffect::StartAsk,
            ReviewAction::EditSelectedFile => self.edit_effect(),
            ReviewAction::Reload => ReviewEffect::Reload,
            ReviewAction::Quit => ReviewEffect::Quit,
        }
    }

    fn selected_compacted_file_id(&self) -> Option<String> {
        self.selected_row_key
            .as_ref()
            .filter(|key| key.kind == ReviewRowKind::CompactedFile)
            .map(|key| key.file_id.clone())
    }

    fn is_file_compacted(&self, file: &DiffFile) -> bool {
        self.viewed_files.contains(&file.id)
            || (self.test_files_compacted
                && self.test_file_matcher.is_match(&file.path)
                && !self.expanded_test_files.contains(&file.id))
    }

    /// Restores marks saved by an earlier run. A file whose diff still matches starts viewed; one
    /// whose diff changed starts expanded with a `changed since viewed` marker.
    pub fn restore_viewed(&mut self, record: BTreeMap<String, String>) {
        self.viewed_record = record;
        self.apply_viewed_record();
        self.dirty = true;
    }

    /// What should be saved: an entry per file in the diff that is viewed or still marked as
    /// changed since viewed. Files that left the diff are dropped.
    pub fn viewed_record(&self) -> BTreeMap<String, String> {
        self.files
            .iter()
            .filter_map(|file| {
                self.viewed_record
                    .get_key_value(&file.path)
                    .map(|(path, hash)| (path.clone(), hash.clone()))
            })
            .collect()
    }

    pub fn viewed_paths(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|file| self.viewed_files.contains(&file.id))
            .map(|file| file.path.clone())
            .collect()
    }

    fn apply_viewed_record(&mut self) {
        self.viewed_files.clear();
        self.changed_since_viewed.clear();
        for file in &self.files {
            let Some(recorded) = self.viewed_record.get(&file.path) else {
                continue;
            };
            if *recorded == file_fingerprint(file) {
                self.viewed_files.insert(file.id.clone());
                self.progress.mark_file_reviewed(&file.id);
            } else {
                self.changed_since_viewed.insert(file.id.clone());
            }
        }
    }

    fn toggle_file_viewed(&mut self, viewport: Viewport) -> ReviewEffect {
        let Some(file_id) = self
            .selected_compacted_file_id()
            .or_else(|| self.selected_file_id.clone())
        else {
            return ReviewEffect::None;
        };
        let Some(path) = self
            .files
            .iter()
            .find(|file| file.id == file_id)
            .map(|file| file.path.clone())
        else {
            return ReviewEffect::None;
        };
        let viewed = !self.viewed_files.remove(&file_id);
        self.changed_since_viewed.remove(&file_id);
        if viewed {
            self.viewed_files.insert(file_id.clone());
            if let Some(file) = self.files.iter().find(|file| file.id == file_id) {
                self.viewed_record
                    .insert(file.path.clone(), file_fingerprint(file));
            }
            // Progress stays monotonic: viewport observation would re-mark it anyway.
            self.progress.mark_file_reviewed(&file_id);
        } else {
            self.viewed_record.remove(&path);
            self.expanded_test_files.insert(file_id);
        }
        self.dirty = true;
        self.rebuild(viewport, true);
        if viewed {
            self.move_file(1, viewport);
        }
        ReviewEffect::FileViewedChanged { path, viewed }
    }

    fn expand_compacted_file(&mut self, file_id: String, viewport: Viewport) -> ReviewEffect {
        let compacted = self
            .files
            .iter()
            .find(|file| file.id == file_id)
            .is_some_and(|file| self.is_file_compacted(file));
        if !compacted {
            return ReviewEffect::Redraw;
        }
        let un_viewed = self.viewed_files.remove(&file_id).then(|| {
            self.files
                .iter()
                .find(|file| file.id == file_id)
                .map(|file| file.path.clone())
        });
        if let Some(Some(path)) = &un_viewed {
            self.viewed_record.remove(path);
        }
        self.expanded_test_files.insert(file_id);
        self.dirty = true;
        self.rebuild(viewport, true);
        match un_viewed.flatten() {
            Some(path) => ReviewEffect::FileViewedChanged {
                path,
                viewed: false,
            },
            None => ReviewEffect::Redraw,
        }
    }

    fn observe_viewport_progress(&mut self, viewport: Viewport) {
        let bottom = self.scroll_top.saturating_add(usize::from(viewport.height));
        let keys = self
            .geometry
            .as_ref()
            .into_iter()
            .flat_map(|geometry| geometry.rows.iter())
            .take_while(|bound| bound.top < bottom)
            .flat_map(|bound| {
                let RowOwner::File { file_index } = bound.owner else {
                    return Vec::new().into_iter();
                };
                let planned = &self.planned_files[file_index];
                ReviewProgress::row_keys(&planned.file_id, &planned.plan.rows[bound.row_index])
                    .into_iter()
            })
            .collect::<Vec<_>>();
        if self.progress.observe_through(keys) {
            self.refresh_snapshot();
        }
    }

    fn ensure_geometry(&mut self, viewport: Viewport) {
        if self.dirty || self.last_viewport != Some(viewport) {
            self.rebuild(viewport, true);
        }
    }

    fn rebuild(&mut self, viewport: Viewport, preserve_anchor: bool) {
        let old_anchor = preserve_anchor.then(|| {
            self.geometry.as_ref().map(|geometry| {
                capture_viewport_anchor(
                    geometry,
                    self.scroll_top,
                    self.selected_file_id.as_deref(),
                    self.selected_hunk_index,
                )
            })
        });
        let previous_key = self.selected_row_key.clone();
        let previous_is_note = previous_key
            .as_ref()
            .is_some_and(|key| key.kind == ReviewRowKind::Note);
        let previous_selection_visible = previous_is_note
            || self
                .selected_file_id
                .as_deref()
                .is_some_and(|id| self.matches_filter_id(id));

        self.visible_indices = self
            .files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| matches_filter(file, &self.filter).then_some(index))
            .collect();
        if !previous_selection_visible && !previous_is_note {
            self.selected_file_id = self
                .visible_indices
                .first()
                .map(|index| self.files[*index].id.clone());
            self.selected_hunk_index = self.selected_file_id.as_ref().map(|_| 0);
            self.selected_row_key = None;
        }

        let responsive = resolve_responsive_layout(
            self.options.layout,
            viewport.width,
            self.options.show_sidebar,
        );
        self.effective_layout = responsive.layout;
        self.actual_sidebar = self.sidebar_override.unwrap_or(responsive.show_sidebar);
        let content_width = if self.actual_sidebar {
            viewport
                .width
                .saturating_sub(self.sidebar_width + SIDEBAR_DIVIDER_WIDTH)
        } else {
            viewport.width
        };
        self.planned_files = self
            .visible_indices
            .iter()
            .map(|index| {
                let file = &self.files[*index];
                let compacted = self.is_file_compacted(file);
                let plan = if compacted {
                    compacted_file_plan(file)
                } else {
                    build_row_plan_with_notes(
                        file,
                        self.effective_layout,
                        self.options.hunk_headers,
                        self.contexts.get(&file.id),
                        NotePlanOptions {
                            human_notes: &self.human_notes,
                            live_notes: &self.live_notes,
                            draft: self.human_note_draft.as_ref(),
                            ask_notes: &self.ask_notes,
                            ask_draft: self.ask_draft.as_ref(),
                            github_threads: self
                                .github_threads
                                .by_file
                                .get(&file.id)
                                .map_or(&[], Vec::as_slice),
                            show_agent_notes: self.options.agent_notes,
                            content_width,
                        },
                    )
                };
                if compacted {
                    PlannedFile::compacted(file.id.clone(), plan)
                } else {
                    PlannedFile::new(file.id.clone(), plan)
                }
            })
            .collect();
        let filter = self.filter.trim().to_lowercase();
        let unplaced = self
            .github_threads
            .unplaced
            .iter()
            .filter(|thread| {
                filter.is_empty() || thread.thread.path.to_lowercase().contains(&filter)
            })
            .cloned()
            .collect::<Vec<_>>();
        self.trailer_plan = github_trailer_plan(&unplaced, content_width);
        let geometry = build_review_geometry(
            &self.planned_files,
            self.trailer_plan.as_ref(),
            GeometryOptions {
                content_width,
                viewport_height: viewport.height,
                show_line_numbers: self.options.line_numbers,
                wrap_lines: self.options.wrap_lines,
            },
        );

        if previous_selection_visible {
            if let Some(anchor) = old_anchor.flatten() {
                self.scroll_top = restore_viewport_anchor(&geometry, &anchor);
            }
        } else if let Some(file_id) = self.selected_file_id.as_deref() {
            self.scroll_top = geometry
                .file_section(file_id)
                .map_or(0, |section| section.header_top);
        } else {
            self.scroll_top = 0;
        }
        self.scroll_top = self.scroll_top.min(geometry.max_scroll_top());

        let selected_index = previous_key
            .as_ref()
            .and_then(|key| {
                if key.kind == ReviewRowKind::Note {
                    geometry.rows.iter().position(|bound| bound.key == *key)
                } else {
                    selectable_index_by_key(
                        &geometry,
                        &self.planned_files,
                        self.trailer_plan.as_ref(),
                        key,
                    )
                }
            })
            .or_else(|| {
                let key = previous_key.as_ref()?;
                nearest_selectable_index(
                    &geometry,
                    &self.planned_files,
                    self.trailer_plan.as_ref(),
                    key,
                    |candidate| {
                        candidate.file_id == key.file_id && candidate.hunk_index == key.hunk_index
                    },
                )
            })
            .or_else(|| {
                let file_id = previous_key
                    .as_ref()
                    .map(|key| key.file_id.as_str())
                    .or(self.selected_file_id.as_deref())?;
                let reference = previous_key.as_ref();
                nearest_selectable_index_for_file(
                    &geometry,
                    &self.planned_files,
                    self.trailer_plan.as_ref(),
                    file_id,
                    reference,
                )
            })
            .or_else(|| {
                first_selectable_index(&geometry, &self.planned_files, self.trailer_plan.as_ref())
            });
        self.geometry = Some(geometry);
        if let Some(index) = selected_index {
            self.set_cursor_index(index);
        } else {
            self.selected_file_id = None;
            self.selected_hunk_index = None;
            self.selected_row_key = None;
        }
        self.horizontal_offset = self
            .horizontal_offset
            .min(self.max_horizontal_offset(viewport));
        self.last_viewport = Some(viewport);
        self.dirty = false;
        self.refresh_snapshot();
    }

    fn move_file(&mut self, delta: i32, viewport: Viewport) {
        let ids = self.visible_file_ids().collect::<Vec<_>>();
        let current = ids
            .iter()
            .position(|id| Some(id.as_str()) == self.selected_file_id.as_deref())
            .unwrap_or(0);
        if let Some(next) = wrapping_index(current, ids.len(), delta) {
            self.select_target(ids[next].clone(), 0, viewport);
        }
    }

    fn move_hunk(&mut self, delta: i32, viewport: Viewport) {
        let targets = self.visible_hunk_targets();
        let current = targets
            .iter()
            .position(|target| {
                Some(target.file_id.as_str()) == self.selected_file_id.as_deref()
                    && Some(target.hunk_index) == self.selected_hunk_index
            })
            .unwrap_or(0);
        if let Some(next) = wrapping_index(current, targets.len(), delta) {
            let target = targets[next].clone();
            self.select_target(target.file_id, target.hunk_index, viewport);
        }
    }

    fn move_annotated_hunk(&mut self, delta: i32, viewport: Viewport) {
        let targets = self
            .geometry
            .as_ref()
            .into_iter()
            .flat_map(|geometry| geometry.rows.iter().enumerate())
            .filter_map(|(index, bound)| {
                (bound.key.kind == ReviewRowKind::Note).then_some((index, bound.key.clone()))
            })
            .collect::<Vec<_>>();
        let current = targets
            .iter()
            .position(|(_, key)| self.selected_row_key.as_ref() == Some(key))
            .unwrap_or_else(|| {
                if delta.is_negative() {
                    0
                } else {
                    targets.len().saturating_sub(1)
                }
            });
        if let Some(next) = wrapping_index(current, targets.len(), delta) {
            self.set_cursor_index(targets[next].0);
            self.ensure_cursor_visible(viewport);
            self.refresh_snapshot();
        }
    }

    fn select_target(&mut self, file_id: String, hunk_index: usize, viewport: Viewport) {
        self.selected_file_id = Some(file_id);
        self.selected_hunk_index = Some(hunk_index);
        self.selected_row_key = None;
        self.dirty = true;
        self.rebuild(viewport, false);
        let target_index = self.selectable_indices().find(|index| {
            self.geometry
                .as_ref()
                .and_then(|geometry| geometry.rows.get(*index))
                .is_some_and(|row| {
                    row.key.file_id == self.selected_file_id.as_deref().unwrap_or_default()
                        && row.hunk_index == Some(hunk_index)
                })
        });
        if let Some(index) = target_index {
            self.set_cursor_index(index);
            if let Some(bound) = self
                .selected_row_key
                .as_ref()
                .and_then(|key| self.geometry.as_ref()?.row_by_key(key))
            {
                self.scroll_top = if hunk_index == 0 {
                    self.geometry
                        .as_ref()
                        .and_then(|geometry| {
                            self.selected_file_id
                                .as_deref()
                                .and_then(|file_id| geometry.file_section(file_id))
                        })
                        .map_or(0, |section| section.header_top)
                } else {
                    bound.top.saturating_sub(1)
                }
                .min(self.max_scroll_top());
            }
        }
        self.refresh_snapshot();
    }

    fn select_from_viewport(&mut self, viewport: Viewport) {
        let Some(geometry) = &self.geometry else {
            return;
        };
        let probe = self
            .scroll_top
            .saturating_add(usize::from(viewport.height) / 2)
            .min(geometry.total_height.saturating_sub(1));
        let Some(index) = geometry
            .rows
            .iter()
            .enumerate()
            .filter(|(_, bound)| {
                row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound)
                    .is_some_and(ReviewRow::is_selectable)
            })
            .min_by_key(|(_, bound)| {
                let midpoint = bound.top.saturating_add(bound.height / 2);
                midpoint.abs_diff(probe)
            })
            .map(|(index, _)| index)
        else {
            self.selected_file_id = None;
            self.selected_hunk_index = None;
            self.selected_row_key = None;
            return;
        };
        self.set_cursor_index(index);
    }

    fn move_cursor(&mut self, delta: i32, viewport: Viewport) {
        let selectable_count = self.selectable_indices().count();
        if selectable_count == 0 {
            return;
        }
        let current = self
            .selected_row_key
            .as_ref()
            .and_then(|key| {
                self.selectable_indices().position(|index| {
                    self.geometry
                        .as_ref()
                        .and_then(|geometry| geometry.rows.get(index))
                        .is_some_and(|row| &row.key == key)
                })
            })
            .unwrap_or(0);
        let next = signed_offset(current, delta, 1).min(selectable_count.saturating_sub(1));
        let target_index = self.selectable_indices().nth(next);
        if let Some(index) = target_index {
            self.set_cursor_index(index);
        }
        self.ensure_cursor_visible(viewport);
        self.refresh_snapshot();
    }

    fn selectable_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.geometry
            .as_ref()
            .into_iter()
            .flat_map(|geometry| geometry.rows.iter().enumerate())
            .filter_map(|(index, bound)| {
                row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound)
                    .is_some_and(ReviewRow::is_selectable)
                    .then_some(index)
            })
    }

    fn set_cursor_index(&mut self, index: usize) {
        let Some((key, sides, owner)) = self.geometry.as_ref().and_then(|geometry| {
            let bound = geometry.rows.get(index)?;
            let row = row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound)?;
            Some((bound.key.clone(), row.available_sides(), bound.owner))
        }) else {
            return;
        };
        self.selected_file_id = match owner {
            RowOwner::File { .. } => Some(key.file_id.clone()),
            RowOwner::Trailer => None,
        };
        self.selected_hunk_index = self.selected_file_id.as_ref().and(key.hunk_index);
        self.selected_row_key = Some(key);
        self.snap_focused_side_for(sides);
    }

    fn snap_focused_side(&mut self) {
        let sides = self
            .selected_row_key
            .as_ref()
            .and_then(|key| self.geometry.as_ref()?.row_by_key(key))
            .and_then(|bound| row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound))
            .map(ReviewRow::available_sides);
        if let Some(sides) = sides {
            self.snap_focused_side_for(sides);
        }
    }

    fn snap_focused_side_for(&mut self, (left, right): (bool, bool)) {
        self.focused_side = match (left, right) {
            (true, false) => ReviewSide::Left,
            (false, true) => ReviewSide::Right,
            _ => self.focused_side,
        };
    }

    fn ensure_cursor_visible(&mut self, viewport: Viewport) {
        let Some(bound) = self
            .selected_row_key
            .as_ref()
            .and_then(|key| self.geometry.as_ref()?.row_by_key(key))
        else {
            return;
        };
        let height = usize::from(viewport.height).max(1);
        if bound.top < self.scroll_top {
            self.scroll_top = bound.top;
        } else if bound.top.saturating_add(bound.height) > self.scroll_top.saturating_add(height) {
            self.scroll_top = bound
                .top
                .saturating_add(bound.height)
                .saturating_sub(height);
        }
        self.scroll_top = self.scroll_top.min(self.max_scroll_top());
    }

    fn visible_hunk_targets(&self) -> Vec<HunkTarget> {
        self.visible_indices
            .iter()
            .flat_map(|index| {
                let file = &self.files[*index];
                (0..file.hunks.len()).map(|hunk_index| HunkTarget::new(&file.id, hunk_index))
            })
            .collect()
    }

    fn annotated_hunk_targets(&self) -> Vec<HunkTarget> {
        let mut targets = self.options.annotated_hunks.clone();
        for file in &self.files {
            targets.extend(
                annotated_hunks(file)
                    .into_iter()
                    .map(|hunk| HunkTarget::new(&file.id, hunk)),
            );
        }
        targets.extend(self.human_notes.iter().filter_map(|note| {
            note.target
                .hunk_index
                .map(|hunk| HunkTarget::new(&note.target.file_id, hunk))
        }));
        targets.extend(self.live_notes.iter().filter_map(|note| {
            note.target
                .hunk_index
                .map(|hunk| HunkTarget::new(&note.target.file_id, hunk))
        }));
        targets.extend(self.ask_notes.iter().filter_map(|note| {
            note.target
                .hunk_index
                .map(|hunk| HunkTarget::new(&note.target.file_id, hunk))
        }));
        targets.sort_by(|left, right| {
            left.file_id
                .cmp(&right.file_id)
                .then(left.hunk_index.cmp(&right.hunk_index))
        });
        targets.dedup();
        targets
    }

    fn visible_file_ids(&self) -> impl Iterator<Item = String> + '_ {
        self.visible_indices
            .iter()
            .map(|index| self.files[*index].id.clone())
    }

    fn matches_filter_id(&self, id: &str) -> bool {
        self.files
            .iter()
            .find(|file| file.id == id)
            .is_some_and(|file| matches_filter(file, &self.filter))
    }

    fn max_scroll_top(&self) -> usize {
        self.geometry
            .as_ref()
            .map_or(0, ReviewGeometry::max_scroll_top)
    }

    fn content_width(&self, viewport: Viewport) -> u16 {
        if self.actual_sidebar {
            viewport
                .width
                .saturating_sub(self.sidebar_width + SIDEBAR_DIVIDER_WIDTH)
        } else {
            viewport.width
        }
    }

    fn selection_rows(&self, viewport: Viewport, decorations: bool) -> Vec<SelectionRow> {
        let content_width = self.content_width(viewport);
        self.geometry
            .as_ref()
            .into_iter()
            .flat_map(|geometry| &geometry.rows)
            .filter_map(|bound| {
                let plan = match bound.owner {
                    RowOwner::File { file_index } => &self.planned_files.get(file_index)?.plan,
                    RowOwner::Trailer => self.trailer_plan.as_ref()?,
                };
                match &plan.rows[bound.row_index] {
                    ReviewRow::CompactedFile { .. } => Some(SelectionRow::stack("")),
                    ReviewRow::Stack { cell, .. } => {
                        let columns = stack_columns(
                            content_width,
                            plan.line_number_digits,
                            self.options.line_numbers,
                        );
                        if decorations {
                            Some(SelectionRow::stack_at(
                                format!(
                                    "{}{}",
                                    copy_gutter(
                                        cell,
                                        plan.line_number_digits,
                                        self.options.line_numbers,
                                        true,
                                    ),
                                    cell.text()
                                ),
                                1,
                            ))
                        } else {
                            Some(
                                SelectionRow::stack_at(cell.text(), columns.text_cell)
                                    .with_markers(diff_marker(cell), None),
                            )
                        }
                    }
                    ReviewRow::Split { left, right, .. } => {
                        let columns = split_columns(
                            content_width,
                            plan.line_number_digits,
                            self.options.line_numbers,
                        );
                        if decorations {
                            Some(SelectionRow::split_at(
                                format!(
                                    "{}{}",
                                    copy_gutter(
                                        left,
                                        plan.line_number_digits,
                                        self.options.line_numbers,
                                        false,
                                    ),
                                    left.text()
                                ),
                                format!(
                                    "{}{}",
                                    copy_gutter(
                                        right,
                                        plan.line_number_digits,
                                        self.options.line_numbers,
                                        false,
                                    ),
                                    right.text()
                                ),
                                columns.divider_cell,
                                1,
                                columns.divider_cell.saturating_add(1),
                            ))
                        } else {
                            Some(
                                SelectionRow::split_at(
                                    left.text(),
                                    right.text(),
                                    columns.divider_cell,
                                    columns.left_text_cell,
                                    columns.right_text_cell,
                                )
                                .with_markers(diff_marker(left), diff_marker(right)),
                            )
                        }
                    }
                    ReviewRow::HunkHeader { text, .. }
                    | ReviewRow::Placeholder { text, .. }
                    | ReviewRow::Collapsed { text, .. } => Some(SelectionRow::stack(text)),
                    ReviewRow::Note { card, .. } => {
                        Some(SelectionRow::stack(card.lines.join("\n")))
                    }
                }
            })
            .collect()
    }

    fn max_horizontal_offset(&self, viewport: Viewport) -> usize {
        if self.options.wrap_lines {
            return 0;
        }
        let content_width = self.content_width(viewport);
        self.planned_files
            .iter()
            .flat_map(|planned| {
                let digits = planned.plan.line_number_digits;
                planned.plan.rows.iter().map(move |row| match row {
                    ReviewRow::Stack { cell, .. } => {
                        let columns =
                            stack_columns(content_width, digits, self.options.line_numbers);
                        UnicodeWidthStr::width(cell.text().as_str())
                            .saturating_sub(columns.code_width)
                    }
                    ReviewRow::Split { left, right, .. } => {
                        let columns =
                            split_columns(content_width, digits, self.options.line_numbers);
                        UnicodeWidthStr::width(left.text().as_str())
                            .saturating_sub(columns.left_code_width)
                            .max(
                                UnicodeWidthStr::width(right.text().as_str())
                                    .saturating_sub(columns.right_code_width),
                            )
                    }
                    ReviewRow::HunkHeader { .. }
                    | ReviewRow::CompactedFile { .. }
                    | ReviewRow::Collapsed { .. }
                    | ReviewRow::Placeholder { .. }
                    | ReviewRow::Note { .. } => 0,
                })
            })
            .max()
            .unwrap_or(0)
    }

    fn edit_effect(&self) -> ReviewEffect {
        let Some(file_id) = self.selected_file_id.as_deref() else {
            return ReviewEffect::None;
        };
        let Some(file) = self.files.iter().find(|file| file.id == file_id) else {
            return ReviewEffect::None;
        };
        ReviewEffect::EditFile {
            path: file.path.clone(),
            line: self
                .selected_row_key
                .as_ref()
                .and_then(|key| key.new_line.or(key.old_line)),
        }
    }

    fn refresh_snapshot(&mut self) {
        let geometry = self.geometry.as_ref();
        let cursor_lines = self
            .selected_row_key
            .as_ref()
            .and_then(|key| geometry?.row_by_key(key))
            .and_then(|bound| row_for_bound(&self.planned_files, self.trailer_plan.as_ref(), bound))
            .map(|row| row.cursor_lines(self.focused_side == ReviewSide::Right));
        let visible_files = self
            .visible_indices
            .iter()
            .map(|index| {
                let file = &self.files[*index];
                ReviewFileSnapshot {
                    id: file.id.clone(),
                    path: file.path.clone(),
                    previous_path: file.previous_path.clone(),
                    additions: file.stats.additions,
                    deletions: file.stats.deletions,
                    stats_truncated: file.stats_truncated,
                    status: file_status(file),
                    compacted: self.is_file_compacted(file),
                    changed_since_viewed: self.changed_since_viewed.contains(&file.id),
                    github_thread_count: self
                        .github_threads
                        .by_file
                        .get(&file.id)
                        .map_or(0, Vec::len),
                }
            })
            .collect();
        let annotated_hunks = self.annotated_hunk_targets();
        let sidebar_entries = build_sidebar_entries(
            self.visible_indices.iter().map(|index| &self.files[*index]),
            &annotated_hunks,
        );
        let note_count = self
            .planned_files
            .iter()
            .flat_map(|file| &file.plan.rows)
            .filter(|row| matches!(row, ReviewRow::Note { .. }))
            .count()
            + self
                .trailer_plan
                .as_ref()
                .into_iter()
                .flat_map(|plan| &plan.rows)
                .filter(|row| matches!(row, ReviewRow::Note { .. }))
                .count();
        let total_additions = self.files.iter().map(|file| file.stats.additions).sum();
        let total_deletions = self.files.iter().map(|file| file.stats.deletions).sum();
        let progress = self.progress.snapshot();
        self.snapshot = ReviewSnapshot {
            total_files: self.files.len(),
            total_additions,
            total_deletions,
            reviewed_lines: progress.reviewed,
            total_changed_lines: progress.total,
            reviewed_percent: progress.percent,
            viewed_files: self.viewed_files.len(),
            visible_files,
            sidebar_entries,
            selected_file_id: self.selected_file_id.clone(),
            selected_hunk_index: self.selected_hunk_index,
            selected_position: self.selected_row_key.as_ref().map(|key| ReviewPosition {
                file_id: key.file_id.clone(),
                hunk_index: key.hunk_index,
                old_line: cursor_lines.map_or(key.old_line, |lines| lines.0),
                new_line: cursor_lines.map_or(key.new_line, |lines| lines.1),
            }),
            focused_side: self.focused_side,
            layout: match self.effective_layout {
                EffectiveLayout::Split => LayoutMode::Split,
                EffectiveLayout::Stack => LayoutMode::Stack,
            },
            show_sidebar: self.actual_sidebar,
            sidebar_width: self.sidebar_width,
            line_numbers: self.options.line_numbers,
            wrap_lines: self.options.wrap_lines,
            hunk_headers: self.options.hunk_headers,
            agent_notes: self.options.agent_notes,
            pager_mode: self.options.pager_mode,
            filter: self.filter.clone(),
            scroll_top: self.scroll_top,
            total_height: geometry.map_or(0, |geometry| geometry.total_height),
            max_scroll_top: geometry.map_or(0, ReviewGeometry::max_scroll_top),
            horizontal_offset: self.horizontal_offset,
            note_count,
        };
    }
}

fn diff_marker(cell: &super::row::ReviewCell) -> Option<char> {
    (cell.kind != CellKind::Empty).then_some(cell.sign)
}

fn copy_gutter(
    cell: &super::row::ReviewCell,
    digits: usize,
    line_numbers: bool,
    stack: bool,
) -> String {
    if !line_numbers {
        return format!("{} ", cell.sign);
    }
    if stack {
        format!(
            "{:>digits$} {:>digits$} {} ",
            cell.old_line.map_or(String::new(), |line| line.to_string()),
            cell.new_line.map_or(String::new(), |line| line.to_string()),
            cell.sign
        )
    } else {
        let number = cell
            .old_line
            .or(cell.new_line)
            .map_or(String::new(), |line| line.to_string());
        format!("{number:>digits$} {} ", cell.sign)
    }
}

fn target_display_range(target: &NoteTarget) -> String {
    let mut ranges = Vec::new();
    if let Some(range) = target.old_range {
        ranges.push(format_note_range('L', range));
    }
    if let Some(range) = target.new_range {
        ranges.push(format_note_range('R', range));
    }
    if ranges.is_empty() {
        "file".into()
    } else {
        ranges.join(" → ")
    }
}

fn format_note_range(prefix: char, range: LineRange) -> String {
    if range.start == range.end {
        format!("{prefix}{}", range.start)
    } else {
        format!("{prefix}{}–{prefix}{}", range.start, range.end)
    }
}

/// Answers are model output: cap them so one verbose reply cannot fill the viewport.
fn clamp_answer(body: &str) -> String {
    const MAX_ANSWER_LINES: usize = 80;
    const MAX_ANSWER_BYTES: usize = 8 * 1024;
    const TRUNCATED: &str = "… (answer truncated)";
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    for line in body.lines() {
        if kept.len() >= MAX_ANSWER_LINES || bytes.saturating_add(line.len()) > MAX_ANSWER_BYTES {
            truncated = true;
            break;
        }
        bytes = bytes.saturating_add(line.len()).saturating_add(1);
        kept.push(line);
    }
    let mut answer = kept.join("\n");
    if truncated {
        answer.push('\n');
        answer.push_str(TRUNCATED);
    }
    answer
}

pub(crate) fn target_diff_context(file: &DiffFile, target: &NoteTarget) -> String {
    const MAX_CONTEXT_LINES: usize = 40;
    const MAX_CONTEXT_BYTES: usize = 16 * 1024;
    let mut output = String::new();
    let lines = file
        .hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .filter(|line| {
            target.old_range.is_some_and(|range| {
                line.old_lineno
                    .is_some_and(|number| range.start <= number && number <= range.end)
            }) || target.new_range.is_some_and(|range| {
                line.new_lineno
                    .is_some_and(|number| range.start <= number && number <= range.end)
            })
        })
        .take(MAX_CONTEXT_LINES);
    for line in lines {
        let rendered = format!("{}{}", line.kind.prefix(), line.content);
        if output
            .len()
            .saturating_add(rendered.len())
            .saturating_add(1)
            > MAX_CONTEXT_BYTES
        {
            break;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&rendered);
    }
    output
}

fn order_tests_last(matcher: &TestFileMatcher, files: &mut [DiffFile]) {
    // Stable sort: authored and test groups each keep their original diff order.
    files.sort_by_key(|file| matcher.is_match(&file.path));
}

fn matches_filter(file: &DiffFile, filter: &str) -> bool {
    let filter = filter.trim().to_lowercase();
    filter.is_empty()
        || [
            Some(file.path.as_str()),
            file.previous_path.as_deref(),
            file.summary.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.to_lowercase().contains(&filter))
}

fn build_sidebar_entries<'a>(
    files: impl Iterator<Item = &'a DiffFile>,
    annotated_hunks: &[HunkTarget],
) -> Vec<SidebarEntrySnapshot> {
    let mut entries = Vec::new();
    let mut active_group = None::<String>;
    for (index, file) in files.enumerate() {
        let path = sanitized_path(&file.path);
        let group = posix_parent(&path);
        if group != active_group.as_deref() {
            active_group = group.map(str::to_owned);
            if let Some(group) = &active_group {
                entries.push(SidebarEntrySnapshot::Group {
                    id: format!("group:{group}:{index}"),
                    label: format!("{group}/"),
                });
            }
        }

        let annotation_count = annotated_hunks
            .iter()
            .filter(|target| target.file_id == file.id)
            .count();
        entries.push(SidebarEntrySnapshot::File {
            id: file.id.clone(),
            name: sidebar_file_name(file, &path),
            annotations_text: (annotation_count > 0).then(|| format!("*{annotation_count}")),
            additions_text: format_sidebar_stat('+', file.stats.additions, file.stats_truncated),
            deletions_text: format_sidebar_stat('-', file.stats.deletions, false),
            status: file_status(file),
        });
    }
    entries
}

fn sanitized_path(path: &str) -> String {
    sanitize_terminal_text(path, false).replace('\\', "/")
}

fn posix_parent(path: &str) -> Option<&str> {
    path.rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|parent| !parent.is_empty() && *parent != ".")
}

fn posix_basename(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn sidebar_file_name(file: &DiffFile, path: &str) -> String {
    let name = posix_basename(path);
    let Some(previous_path) = file.previous_path.as_deref() else {
        return name.to_owned();
    };
    let previous_path = sanitized_path(previous_path);
    let previous_name = posix_basename(&previous_path);
    if previous_name == name {
        name.to_owned()
    } else {
        format!("{previous_name} -> {name}")
    }
}

fn format_sidebar_stat(prefix: char, value: usize, truncated: bool) -> Option<String> {
    (value > 0).then(|| format!("{prefix}{value}{}", if truncated { "+" } else { "" }))
}

fn file_status(file: &DiffFile) -> ReviewFileStatus {
    use crate::diff::model::FileChangeKind;

    if file.is_too_large {
        ReviewFileStatus::TooLarge
    } else if file.is_binary {
        ReviewFileStatus::Binary
    } else if file.is_untracked {
        ReviewFileStatus::Untracked
    } else {
        match file.change_kind {
            FileChangeKind::Modified => ReviewFileStatus::Modified,
            FileChangeKind::Added => ReviewFileStatus::Added,
            FileChangeKind::Deleted => ReviewFileStatus::Deleted,
            FileChangeKind::Renamed => ReviewFileStatus::Renamed,
            FileChangeKind::Copied => ReviewFileStatus::Copied,
        }
    }
}

fn row_for_bound<'a>(
    planned_files: &'a [PlannedFile],
    trailer_plan: Option<&'a RowPlan>,
    bound: &RowBounds,
) -> Option<&'a ReviewRow> {
    match bound.owner {
        RowOwner::File { file_index } => planned_files
            .get(file_index)?
            .plan
            .rows
            .get(bound.row_index),
        RowOwner::Trailer => trailer_plan?.rows.get(bound.row_index),
    }
}

fn first_selectable_index(
    geometry: &ReviewGeometry,
    planned_files: &[PlannedFile],
    trailer_plan: Option<&RowPlan>,
) -> Option<usize> {
    geometry.rows.iter().enumerate().find_map(|(index, bound)| {
        row_for_bound(planned_files, trailer_plan, bound)
            .is_some_and(ReviewRow::is_selectable)
            .then_some(index)
    })
}

fn selectable_index_by_key(
    geometry: &ReviewGeometry,
    planned_files: &[PlannedFile],
    trailer_plan: Option<&RowPlan>,
    key: &ReviewRowKey,
) -> Option<usize> {
    let bound = geometry.row_by_key(key)?;
    row_for_bound(planned_files, trailer_plan, bound)
        .is_some_and(ReviewRow::is_selectable)
        .then(|| {
            geometry
                .rows
                .iter()
                .position(|candidate| candidate.key == bound.key)
                .expect("row returned by geometry belongs to geometry")
        })
}

fn nearest_selectable_index(
    geometry: &ReviewGeometry,
    planned_files: &[PlannedFile],
    trailer_plan: Option<&RowPlan>,
    reference: &ReviewRowKey,
    matches: impl Fn(&ReviewRowKey) -> bool,
) -> Option<usize> {
    geometry
        .rows
        .iter()
        .enumerate()
        .filter(|(_, bound)| {
            matches(&bound.key)
                && row_for_bound(planned_files, trailer_plan, bound)
                    .is_some_and(ReviewRow::is_selectable)
        })
        .min_by_key(|(_, bound)| semantic_line_distance(reference, &bound.key))
        .map(|(index, _)| index)
}

fn nearest_selectable_index_for_file(
    geometry: &ReviewGeometry,
    planned_files: &[PlannedFile],
    trailer_plan: Option<&RowPlan>,
    file_id: &str,
    reference: Option<&ReviewRowKey>,
) -> Option<usize> {
    if let Some(reference) = reference {
        return nearest_selectable_index(
            geometry,
            planned_files,
            trailer_plan,
            reference,
            |candidate| candidate.file_id == file_id,
        );
    }
    geometry.rows.iter().enumerate().find_map(|(index, bound)| {
        (bound.key.file_id == file_id
            && row_for_bound(planned_files, trailer_plan, bound)
                .is_some_and(ReviewRow::is_selectable))
        .then_some(index)
    })
}

fn semantic_line_distance(left: &ReviewRowKey, right: &ReviewRowKey) -> u32 {
    match (
        left.old_line.or(left.new_line),
        right.old_line.or(right.new_line),
    ) {
        (Some(left), Some(right)) => left.abs_diff(right),
        _ => u32::MAX,
    }
}

fn application_only(action: &ReviewAction) -> bool {
    matches!(
        action,
        ReviewAction::FocusFilter
            | ReviewAction::OpenHelp
            | ReviewAction::OpenThemeSelector
            | ReviewAction::EditSelectedFile
            | ReviewAction::Reload
            | ReviewAction::SetFilter(_)
            | ReviewAction::SetLayout(_)
            | ReviewAction::ToggleLineNumbers
            | ReviewAction::ToggleHunkHeaders
            | ReviewAction::ToggleAgentNotes
            | ReviewAction::MoveAnnotatedHunk(_)
            | ReviewAction::SelectFile(_)
    )
}

fn empty_snapshot() -> ReviewSnapshot {
    ReviewSnapshot {
        total_files: 0,
        total_additions: 0,
        total_deletions: 0,
        reviewed_lines: 0,
        total_changed_lines: 0,
        reviewed_percent: 100,
        viewed_files: 0,
        visible_files: Vec::new(),
        sidebar_entries: Vec::new(),
        selected_file_id: None,
        selected_hunk_index: None,
        selected_position: None,
        focused_side: ReviewSide::Left,
        layout: LayoutMode::Stack,
        show_sidebar: false,
        sidebar_width: DEFAULT_SIDEBAR_WIDTH,
        line_numbers: true,
        wrap_lines: false,
        hunk_headers: true,
        agent_notes: false,
        pager_mode: false,
        filter: String::new(),
        scroll_top: 0,
        total_height: 0,
        max_scroll_top: 0,
        horizontal_offset: 0,
        note_count: 0,
    }
}
