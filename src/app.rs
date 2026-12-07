use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use ratatui::layout::Rect;
use ratatui::{DefaultTerminal, Frame};

use crate::annotations::model::Annotation;
use crate::ask::{AskError, AskId, AskRequest, AskRuntime, AskUpdate, PiCli};
use crate::config::{
    ResolvedConfig, ViewPreferenceChanges, ViewPreferences, save_view_preferences,
};
use crate::diff::model::{DiffFile, DiffLine, LineType};
use crate::lsp::{LspEvent, LspLocation, LspQuery, LspService};
use crate::process::command::SystemCommandExecutor;
use crate::process::editor::{EditorLauncher, build_editor_command};
use crate::remote_review::{
    PullRequestReviewContext, RemoteReviewComment, RemoteReviewPublisher, RemoteReviewRequest,
    ReviewVerdict,
};
use crate::review::{
    AskStart, ContextSourceLoader, NativeContextSourceLoader, ReviewAction, ReviewController,
    ReviewEffect, ReviewHit, ReviewOptions, ReviewPoint, SelectionPoint, SourceFailure, Viewport,
};
use crate::review_map::{ReviewMapAction, ReviewMapController, ReviewMapEffect};
use crate::session::{
    SessionDescriptor, SessionRegistrationClient, SessionSnapshotState, build_registration,
    build_snapshot, session_timestamp,
};
use crate::startup_notice::{RemoteUpdatePoll, RemoteUpdateRuntime};
use crate::terminal::TerminalSession;
use crate::ui::dialogs::{DialogOverlay, ThemeSelection};
use crate::ui::document::ScrollableDocument;
use crate::ui::highlight::HighlightCache;
use crate::ui::input::{
    AppAction, InputMode, PrScroll, TextEdit, map_goto_key, map_key_event, map_mouse_event,
};
use crate::ui::linear_ticket::LinearTicketWidget;
use crate::ui::pr_description::PrDescriptionWidget;
use crate::ui::review::{ReviewFooter, ReviewHeader, ReviewHeading, ReviewWidget};
use crate::ui::review_map::{ReviewMapHitTarget, ReviewMapWidget, review_map_hits};
use crate::ui::text_input::TextInput;
use crate::ui::themes::{AppTheme, ThemeRegistry};
use crate::vim::mode::Mode;
use crate::watch::{WatchRuntime, WatchUpdate};

trait TerminalHost {
    fn terminal(&mut self) -> &mut DefaultTerminal;
    fn enable_mouse_capture(&mut self) -> io::Result<()>;
    fn disable_mouse_capture(&mut self) -> io::Result<()>;
    fn suspend(&mut self) -> io::Result<()>;
    fn resume(&mut self) -> io::Result<()>;
    fn suspend_process(&mut self) -> io::Result<()>;
}

struct BorrowedTerminal<'a>(&'a mut DefaultTerminal);

impl TerminalHost for BorrowedTerminal<'_> {
    fn terminal(&mut self) -> &mut DefaultTerminal {
        self.0
    }

    fn enable_mouse_capture(&mut self) -> io::Result<()> {
        execute!(io::stdout(), EnableMouseCapture)
    }

    fn disable_mouse_capture(&mut self) -> io::Result<()> {
        execute!(io::stdout(), DisableMouseCapture)
    }

    fn suspend(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "terminal suspension requires an owned terminal session",
        ))
    }

    fn resume(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn suspend_process(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process suspension requires an owned terminal session",
        ))
    }
}

impl TerminalHost for TerminalSession {
    fn terminal(&mut self) -> &mut DefaultTerminal {
        self.terminal()
    }

    fn enable_mouse_capture(&mut self) -> io::Result<()> {
        self.enable_mouse_capture()
    }

    fn disable_mouse_capture(&mut self) -> io::Result<()> {
        self.disable_mouse_capture()
    }

    fn suspend(&mut self) -> io::Result<()> {
        self.suspend()
    }

    fn resume(&mut self) -> io::Result<()> {
        self.resume()
    }

    fn suspend_process(&mut self) -> io::Result<()> {
        self.suspend_process()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FlatLine {
    pub file_idx: usize,
    pub hunk_idx: usize,
    pub line_idx: usize,
}

pub enum ViewLayout {
    SideBySide,
    Unified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppScreen {
    ReviewMap,
    Review,
    PrDescription,
    LinearTicket,
    Chat,
}

impl AppScreen {
    /// Every screen owns exactly one input mode. That is what lets `screen` be the single source
    /// of truth and `input_mode` be derived from it rather than tracked in parallel.
    fn input_mode(self) -> InputMode {
        match self {
            Self::ReviewMap => InputMode::ReviewMap,
            Self::Review => InputMode::Normal,
            Self::PrDescription => InputMode::PrDescription,
            Self::LinearTicket => InputMode::LinearTicket,
            Self::Chat => InputMode::Chat,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewMouseDrag {
    Divider,
    Scrollbar,
    Selection { anchor: SelectionPoint, moved: bool },
}

const STARTUP_NOTICE_DURATION: Duration = Duration::from_secs(7);

fn startup_notice_duration() -> Duration {
    if let Ok(value) = std::env::var("RAMO_TEST_STARTUP_NOTICE_DURATION_MS")
        && let Ok(milliseconds) = value.parse::<u64>()
    {
        return Duration::from_millis(milliseconds.max(1));
    }
    STARTUP_NOTICE_DURATION
}

fn inclusive_drag_selection(
    anchor: SelectionPoint,
    focus: SelectionPoint,
) -> (SelectionPoint, SelectionPoint) {
    if (anchor.row, anchor.cell) <= (focus.row, focus.cell) {
        (
            anchor,
            SelectionPoint::new(focus.row, focus.cell.saturating_add(1)),
        )
    } else {
        (
            SelectionPoint::new(anchor.row, anchor.cell.saturating_add(1)),
            focus,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TmuxSendCompletion {
    Review,
    SaveLegacyAnnotation,
    SaveHumanNote { viewport: Viewport },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteReviewOutcome {
    Published,
    Discarded,
}

struct ChapterState {
    session: crate::pr_map::ChapterSession,
    active: Option<String>,
    stashed_annotations: Vec<Annotation>,
}

pub struct AppRunResult {
    pub annotations: Vec<Annotation>,
    pub remote_outcome: Option<RemoteReviewOutcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteReturnState {
    Review,
    Verdict,
}

struct RemoteReviewSession {
    context: PullRequestReviewContext,
    service: Box<dyn RemoteReviewPublisher>,
    overall_body: String,
    overall_body_edited: bool,
    overall_edit_original: Option<String>,
    message_title: String,
    message_body: String,
    message_return: RemoteReturnState,
    outcome: Option<RemoteReviewOutcome>,
}

fn format_annotation_for_tmux(annotation: &Annotation) -> String {
    let language = Path::new(&annotation.file)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("diff");
    format!(
        "`{} {}`:\n\n```{}\n{}\n```\n\n{}",
        annotation.file,
        annotation.display_range,
        language,
        annotation.diff_context,
        annotation.comment,
    )
}

fn default_overall_body(count: usize) -> String {
    match count {
        0 => "Review submitted from Ramo.".into(),
        1 => "Review submitted from Ramo with 1 inline comment.".into(),
        count => format!("Review submitted from Ramo with {count} inline comments."),
    }
}

pub struct App {
    pub files: Vec<DiffFile>,
    pub flat_lines: Vec<FlatLine>,
    pub file_starts: Vec<usize>,
    pub line_counts: Vec<(usize, usize)>,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub mode: Mode,
    pub focus_side: Side,
    pub annotations: Vec<Annotation>,
    pub layout: ViewLayout,
    pub review_controller: ReviewController,
    pub review_theme: AppTheme,
    pub review_highlights: HighlightCache,
    context_loader: Box<dyn ContextSourceLoader>,
    review_mouse_drag: Option<ReviewMouseDrag>,
    review_selection: Option<(SelectionPoint, SelectionPoint)>,
    review_keyboard_anchor: Option<SelectionPoint>,
    input_mode: InputMode,
    filter_buffer: TextInput,
    theme_registry: ThemeRegistry,
    theme_selection: Option<ThemeSelection>,
    active_theme_id: String,
    transparent_background: bool,
    pager_mode: bool,
    initial_view_preferences: ViewPreferences,
    preference_path: Option<PathBuf>,
    pub should_quit: bool,
    pub comment_buf: TextInput,
    pub search_query: String,
    pub search_matches: Vec<usize>,
    pub pending_keys: Vec<char>,
    pub comment_selection: Option<(usize, usize)>,
    pub editing_annotation: Option<usize>,
    pub show_file_list: bool,
    pub show_comments: bool,
    pub focus_mode: bool,
    pub toast: Option<String>,
    startup_notice: Option<String>,
    startup_notice_deadline: Option<Instant>,
    startup_notice_queue: VecDeque<String>,
    seen_startup_notices: HashSet<String>,
    remote_update: Option<RemoteUpdateRuntime>,
    pub tmux_panes: Vec<crate::tmux::TmuxPane>,
    pub tmux_cursor: usize,
    pub tmux_last_target: Option<(String, crate::tmux::PasteMode)>,
    pub tmux_pending_text: String,
    tmux_completion: TmuxSendCompletion,
    reload_requested: bool,
    editor_request: Option<(String, Option<u32>)>,
    suspend_requested: bool,
    session_registration: Option<SessionRegistrationClient>,
    session_descriptor: Option<SessionDescriptor>,
    last_session_state: Option<SessionSnapshotState>,
    remote_review: Option<RemoteReviewSession>,
    review_heading: ReviewHeading,
    screen: AppScreen,
    review_map: Option<ReviewMapController>,
    chapter_session: Option<ChapterState>,
    ask_settings: AskSettings,
    ask_runtime: AskRuntime,
    ask_jobs: HashMap<AskId, String>,
    ask_runner: AskRunner,
    ask_unseen: VecDeque<String>,
    review_message: Option<String>,
    /// Built on first `P` and re-wrapped on resize; `None` until the screen is opened.
    pr_description: Option<ScrollableDocument>,
    /// The screen `P` was opened from, so closing returns exactly where it started.
    linear: Option<LinearScreen>,
    linear_settings: LinearSettings,
    linear_runner: LinearRunner,
    chat: ChatPaneState,
    chat_layout: crate::config::ChatLayout,
    /// Where the review is happening. pi scopes its sessions by directory, so this is part of a
    /// conversation's identity rather than incidental.
    project_root: Option<PathBuf>,
    viewed_store: Option<crate::review::viewed_store::ViewedStore>,
    /// The unreadable-state notice, cleared once a save has replaced the bad file.
    viewed_load_notice: Option<String>,
    chat_store: Option<crate::chat::store::ChatStore>,
    chat_key: Option<ramo_core::chat::ConversationKey>,
    chat_dirty: bool,
    /// `g` was pressed in the review and the next key completes `gg`, `gd` or `gr`.
    goto_prefix: bool,
    lsp: Option<LspService>,
    /// The query waiting on the language server; answers to anything else are stale.
    lsp_pending: Option<(u64, LspQuery)>,
    lsp_message: Option<(String, String)>,
    hover: Option<HoverState>,
    references: Option<ReferenceList>,
}

struct HoverState {
    text: String,
    scroll: usize,
}

struct ReferenceList {
    title: String,
    locations: Vec<LspLocation>,
    entries: Vec<(String, String)>,
    selected: usize,
}

impl ReferenceList {
    fn new(title: &str, locations: Vec<LspLocation>) -> Self {
        let entries = locations
            .iter()
            .map(|location| {
                (
                    format!("{}:{}", location.display_path(), location.line),
                    location.snippet.clone(),
                )
            })
            .collect();
        Self {
            title: format!("{title} ({})", locations.len()),
            locations,
            entries,
            selected: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AskSettings {
    enabled: bool,
    provider: String,
    model: String,
    thinking: String,
    timeout: Duration,
}

impl AskSettings {
    fn from_config(config: &ResolvedConfig, pager_mode: bool) -> Self {
        Self {
            // Pager mode is a `git` pager context; never ship hunks remotely from there.
            enabled: config.ask_enabled && !pager_mode,
            provider: config.ask_provider.clone(),
            model: config.ask_model.clone(),
            thinking: config.ask_thinking.clone(),
            timeout: Duration::from_secs(config.ask_timeout_secs),
        }
    }
}

/// The Linear ticket screen: the fetched ticket, its wrapped description, and a warning when
/// Linear's own GitHub link points at a different pull request than the one under review.
struct LinearScreen {
    ticket: crate::linear::LinearTicket,
    document: ScrollableDocument,
    mismatch: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LinearSettings {
    enabled: bool,
    command: String,
}

/// Swappable so tests never spawn the Linear CLI.
type LinearRunner =
    Box<dyn Fn(String, String) -> Result<crate::linear::LinearTicket, crate::linear::LinearError>>;

fn linear_runner() -> LinearRunner {
    Box::new(|command, id| crate::linear::LinearCli::new(SystemCommandExecutor, command).view(&id))
}

fn apply_scroll(document: &mut ScrollableDocument, step: PrScroll) {
    match step {
        PrScroll::Line(delta) => document.scroll_lines(delta),
        PrScroll::HalfPage(delta) => document.scroll_half_pages(delta),
        PrScroll::Page(delta) => document.scroll_pages(delta),
        PrScroll::Top => document.scroll_to_top(),
        PrScroll::Bottom => document.scroll_to_bottom(),
    }
}

/// The chat pane's own state. Kept in one struct so the pane can be opened, focused, and
/// dispatched to without spreading five fields across `App`.
struct ChatPaneState {
    settings: crate::chat::ChatSettings,
    open: bool,
    turns: Vec<crate::chat::ChatTurn>,
    draft: TextInput,
    session_id: Option<String>,
    runtime: AskRuntime,
    jobs: HashMap<AskId, usize>,
    sent: crate::chat::ChatSent,
    /// Set when a transcript was restored that pi cannot resume: the next prompt has to carry the
    /// thread itself, because the model has no memory of it.
    replay: bool,
    /// Set when the restored thread was about an earlier head of this pull request; sent with the
    /// replay so the model knows the code it discussed may have changed.
    head_moved: Option<String>,
    /// Transcript lines held back from the bottom. Reset whenever the conversation moves, so
    /// reading history never leaves the pane stuck away from the newest reply.
    scroll: usize,
}

impl ChatPaneState {
    fn new(config: &ResolvedConfig, pager_mode: bool) -> Self {
        Self {
            settings: crate::chat::ChatSettings {
                // A `git` pager is not a context where a reviewer expects a chat session.
                enabled: config.chat_enabled && !pager_mode,
                provider: config.chat_provider.clone(),
                model: config.chat_model.clone(),
                effort: config.chat_effort.clone(),
                timeout: Duration::from_secs(config.chat_timeout_secs),
            },
            open: false,
            turns: Vec::new(),
            draft: TextInput::new(),
            session_id: None,
            runtime: AskRuntime::new(),
            jobs: HashMap::new(),
            sent: crate::chat::ChatSent::default(),
            replay: false,
            head_moved: None,
            scroll: 0,
        }
    }
}

/// Builds the blocking job a worker thread runs. Swappable so tests never spawn `pi`.
type AskRunner = Box<dyn Fn(AskRequest) -> Box<dyn FnOnce() -> Result<String, AskError> + Send>>;

fn pi_ask_runner() -> AskRunner {
    Box::new(|request| Box::new(move || PiCli::new(SystemCommandExecutor).run(&request)))
}

impl App {
    pub fn new(files: Vec<DiffFile>) -> Self {
        Self::new_with_config(files, &ResolvedConfig::default(), false)
    }

    pub fn new_with_config(
        files: Vec<DiffFile>,
        config: &ResolvedConfig,
        pager_mode: bool,
    ) -> Self {
        Self::new_with_context_loader(
            files,
            config,
            pager_mode,
            Box::new(NativeContextSourceLoader::default()),
        )
    }

    pub fn new_with_context_loader(
        files: Vec<DiffFile>,
        config: &ResolvedConfig,
        pager_mode: bool,
        context_loader: Box<dyn ContextSourceLoader>,
    ) -> Self {
        Self::new_with_services(files, config, pager_mode, context_loader, None)
    }

    pub fn new_with_preference_path(
        files: Vec<DiffFile>,
        config: &ResolvedConfig,
        pager_mode: bool,
        preference_path: Option<PathBuf>,
    ) -> Self {
        Self::new_with_services(
            files,
            config,
            pager_mode,
            Box::new(NativeContextSourceLoader::default()),
            preference_path,
        )
    }

    pub fn new_with_services(
        files: Vec<DiffFile>,
        config: &ResolvedConfig,
        pager_mode: bool,
        context_loader: Box<dyn ContextSourceLoader>,
        preference_path: Option<PathBuf>,
    ) -> Self {
        let flat_lines = build_flat_lines(&files);
        let file_starts = build_file_starts(&flat_lines);
        let line_counts = files.iter().map(|f| f.line_counts()).collect();
        let review_controller = ReviewController::new(
            files.clone(),
            ReviewOptions {
                layout: config.mode,
                show_sidebar: config.show_sidebar && !pager_mode,
                line_numbers: config.line_numbers,
                wrap_lines: config.wrap_lines,
                hunk_headers: config.hunk_headers,
                agent_notes: config.agent_notes,
                copy_decorations: config.copy_decorations,
                pager_mode,
                annotated_hunks: Vec::new(),
                test_file_patterns: config.test_file_patterns.clone(),
                tests_last: config.tests_last,
            },
        );
        let theme_registry = ThemeRegistry::new(config.custom_theme.clone());
        let review_theme =
            theme_registry.resolve(&config.theme, None, config.transparent_background);
        let active_theme_id = review_theme.id.clone();
        let mut startup_notices = config.startup_notices.iter().cloned();
        let startup_notice = startup_notices.next();
        let startup_notice_deadline = startup_notice
            .as_ref()
            .map(|_| Instant::now() + startup_notice_duration());
        let startup_notice_queue = startup_notices.collect();
        let seen_startup_notices = config.startup_notices.iter().cloned().collect();
        Self {
            files,
            flat_lines,
            file_starts,
            line_counts,
            cursor: 0,
            scroll_offset: 0,
            mode: Mode::Normal,
            focus_side: Side::Right,
            annotations: Vec::new(),
            layout: ViewLayout::SideBySide,
            review_controller,
            review_theme,
            review_highlights: HighlightCache::default(),
            context_loader,
            review_mouse_drag: None,
            review_selection: None,
            review_keyboard_anchor: None,
            input_mode: InputMode::Normal,
            filter_buffer: TextInput::new(),
            theme_registry,
            theme_selection: None,
            active_theme_id,
            transparent_background: config.transparent_background,
            pager_mode,
            initial_view_preferences: ViewPreferences::from(config),
            preference_path,
            should_quit: false,
            comment_buf: TextInput::new(),
            search_query: String::new(),
            search_matches: Vec::new(),
            pending_keys: Vec::new(),
            comment_selection: None,
            editing_annotation: None,
            show_file_list: true,
            show_comments: false,
            focus_mode: false,
            toast: None,
            startup_notice,
            startup_notice_deadline,
            startup_notice_queue,
            seen_startup_notices,
            remote_update: None,
            tmux_panes: Vec::new(),
            tmux_cursor: 0,
            tmux_last_target: None,
            tmux_pending_text: String::new(),
            tmux_completion: TmuxSendCompletion::Review,
            reload_requested: false,
            editor_request: None,
            suspend_requested: false,
            session_registration: None,
            session_descriptor: None,
            last_session_state: None,
            remote_review: None,
            review_heading: ReviewHeading::Local("Working tree".into()),
            screen: AppScreen::Review,
            review_map: None,
            chapter_session: None,
            ask_settings: AskSettings::from_config(config, pager_mode),
            ask_runtime: AskRuntime::new(),
            ask_jobs: HashMap::new(),
            ask_runner: pi_ask_runner(),
            ask_unseen: VecDeque::new(),
            review_message: config.review_message.clone(),
            pr_description: None,
            linear: None,
            linear_settings: LinearSettings {
                enabled: config.linear_enabled && !pager_mode,
                command: config.linear_command.clone(),
            },
            linear_runner: linear_runner(),
            chat: ChatPaneState::new(config, pager_mode),
            chat_layout: config.chat_layout,
            project_root: None,
            viewed_store: None,
            viewed_load_notice: None,
            chat_store: None,
            chat_key: None,
            chat_dirty: false,
            goto_prefix: false,
            lsp: None,
            lsp_pending: None,
            lsp_message: None,
            hover: None,
            references: None,
        }
    }

    /// Enables `K`, `gd` and `gr`. Without a service those keys explain that this review has no
    /// source tree for a language server.
    pub fn attach_lsp(&mut self, service: LspService) {
        self.lsp = Some(service);
    }

    pub fn attach_review_map(&mut self, map: ramo_core::review_map::ReviewMap, start_on_map: bool) {
        self.review_map = Some(ReviewMapController::new(map));
        if start_on_map && !self.pager_mode {
            self.screen = AppScreen::ReviewMap;
            self.input_mode = InputMode::ReviewMap;
        }
    }

    /// Switches the map pane to AI chapters for `ramo map`. Requires `attach_review_map` first.
    pub fn attach_chapters(
        &mut self,
        session: crate::pr_map::ChapterSession,
        reviewed: Vec<String>,
    ) {
        if let Some(controller) = self.review_map.as_mut() {
            controller.attach_chapters(
                crate::pr_map::chapter_entries(&session.map),
                reviewed,
                session.map.provider.name(),
            );
        }
        self.chapter_session = Some(ChapterState {
            session,
            active: None,
            stashed_annotations: Vec::new(),
        });
    }

    /// The chapter whose hunks the diff view currently shows.
    pub fn active_chapter(&self) -> Option<&str> {
        self.chapter_session
            .as_ref()
            .and_then(|state| state.active.as_deref())
    }

    pub fn render_to_string(&mut self, width: u16, height: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height))
                .expect("in-memory terminal");
        terminal
            .draw(|frame| self.draw(frame))
            .expect("draw the frame");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .filter_map(|column| buffer.cell((column, row)).map(|cell| cell.symbol()))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn screen(&self) -> AppScreen {
        self.screen
    }

    /// Replaces the provider job factory. Tests use this to resolve questions without
    /// spawning `pi`; production keeps the default pi-backed runner.
    /// Replaces the Linear fetch so tests never spawn the CLI.
    pub fn with_linear_runner<F>(mut self, runner: F) -> Self
    where
        F: Fn(String, String) -> Result<crate::linear::LinearTicket, crate::linear::LinearError>
            + 'static,
    {
        self.linear_runner = Box::new(runner);
        self
    }

    pub fn with_ask_runner<F, J>(mut self, runner: F) -> Self
    where
        F: Fn(AskRequest) -> J + 'static,
        J: FnOnce() -> Result<String, AskError> + Send + 'static,
    {
        self.ask_runner = Box::new(move |request| Box::new(runner(request)));
        self
    }

    pub fn poll_chat_for_tests(&mut self) -> bool {
        self.poll_chat()
    }

    pub fn poll_ask_for_tests(&mut self, viewport: Viewport) -> bool {
        self.poll_ask(viewport)
    }

    pub fn unseen_ask_answers(&self) -> usize {
        self.ask_unseen.len()
    }

    pub fn review_map_snapshot(&self) -> Option<crate::review_map::ReviewMapSnapshot> {
        self.review_map
            .as_ref()
            .map(crate::review_map::ReviewMapController::snapshot)
    }

    pub fn attach_pull_request(
        &mut self,
        context: PullRequestReviewContext,
        service: Box<dyn RemoteReviewPublisher>,
    ) {
        self.review_heading = ReviewHeading::PullRequest {
            number: context.number,
            title: context.title.clone(),
            base_ref: context.base_ref.clone(),
            head_ref: context.head_ref.clone(),
        };
        self.remote_review = Some(RemoteReviewSession {
            context,
            service,
            overall_body: String::new(),
            overall_body_edited: false,
            overall_edit_original: None,
            message_title: String::new(),
            message_body: String::new(),
            message_return: RemoteReturnState::Review,
            outcome: None,
        });
    }

    pub fn set_review_heading(&mut self, heading: ReviewHeading) {
        self.review_heading = heading;
    }

    pub fn review_heading(&self) -> &ReviewHeading {
        &self.review_heading
    }

    pub fn remote_outcome(&self) -> Option<RemoteReviewOutcome> {
        self.remote_review
            .as_ref()
            .and_then(|session| session.outcome)
    }

    pub fn attach_remote_update(&mut self, runtime: RemoteUpdateRuntime) {
        self.remote_update = Some(runtime);
    }

    pub fn attach_session_registration(
        &mut self,
        registration: SessionRegistrationClient,
        descriptor: SessionDescriptor,
        initial_state: SessionSnapshotState,
    ) {
        self.session_registration = Some(registration);
        self.session_descriptor = Some(descriptor);
        self.last_session_state = Some(initial_state);
    }

    pub fn get_line(&self, flat_idx: usize) -> Option<&DiffLine> {
        let fl = self.flat_lines.get(flat_idx)?;
        self.files
            .get(fl.file_idx)?
            .hunks
            .get(fl.hunk_idx)?
            .lines
            .get(fl.line_idx)
    }

    pub fn active_file_idx(&self) -> Option<usize> {
        self.flat_lines.get(self.cursor).map(|fl| fl.file_idx)
    }

    pub fn line_hidden_on_side(&self, line: &DiffLine) -> bool {
        match self.focus_side {
            Side::Left => line.kind == LineType::Addition,
            Side::Right => line.kind == LineType::Deletion,
        }
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.flat_lines.len().saturating_sub(1));
    }

    pub fn rendered_rows_between(&self, from: usize, to: usize) -> usize {
        if self.flat_lines.is_empty() || from >= self.flat_lines.len() {
            return 0;
        }
        let mut rows = 0;
        let mut last_file: Option<usize> = None;
        let mut last_hunk: Option<(usize, usize)> = None;
        let end = to.min(self.flat_lines.len() - 1);

        for (i, fl) in self.flat_lines[from..=end].iter().enumerate() {
            let flat_idx = from + i;

            // In focus mode, skip lines hidden by the renderer
            if self.focus_mode
                && let Some(line) = self.get_line(flat_idx)
                && self.line_hidden_on_side(line)
            {
                continue;
            }

            if last_file != Some(fl.file_idx) {
                if last_file.is_some() {
                    rows += 1; // visual file separator
                }
                rows += 1; // file header
                last_file = Some(fl.file_idx);
                last_hunk = None;
            }
            if last_hunk != Some((fl.file_idx, fl.hunk_idx)) && fl.line_idx == 0 {
                rows += 1;
                last_hunk = Some((fl.file_idx, fl.hunk_idx));
            }
            rows += 1;

            if self.show_comments
                && flat_idx < to
                && let Some(ann) = self
                    .annotations
                    .iter()
                    .find(|a| flat_idx >= a.flat_start && flat_idx <= a.flat_end)
                && flat_idx == ann.flat_end
            {
                rows += ann.comment.lines().count();
            }
        }
        rows
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        match &self.mode {
            Mode::VisualLine { anchor } => {
                let start = (*anchor).min(self.cursor);
                let end = (*anchor).max(self.cursor);
                Some((start, end))
            }
            Mode::CommentInsert | Mode::CommentNormal => self.comment_selection,
            _ => None,
        }
    }

    pub fn run(self, terminal: &mut DefaultTerminal) -> io::Result<Vec<Annotation>> {
        self.run_with_watch(terminal, None)
    }

    pub fn run_with_watch(
        self,
        terminal: &mut DefaultTerminal,
        watch: Option<&mut WatchRuntime>,
    ) -> io::Result<Vec<Annotation>> {
        self.run_loop(&mut BorrowedTerminal(terminal), watch, None)
            .map(|result| result.annotations)
    }

    pub fn run_with_services(
        self,
        terminal: &mut TerminalSession,
        watch: Option<&mut WatchRuntime>,
        editor_base: &Path,
    ) -> io::Result<AppRunResult> {
        self.run_loop(terminal, watch, Some(editor_base))
    }

    fn run_loop(
        mut self,
        terminal: &mut impl TerminalHost,
        mut watch: Option<&mut WatchRuntime>,
        editor_base: Option<&Path>,
    ) -> io::Result<AppRunResult> {
        terminal.enable_mouse_capture()?;
        let run_result = (|| -> io::Result<()> {
            let mut needs_redraw = true;
            while !self.should_quit {
                if needs_redraw {
                    terminal.terminal().draw(|frame| self.draw(frame))?;
                    needs_redraw = false;
                }
                let size = terminal.terminal().size()?;
                let viewport = terminal_review_viewport(
                    crate::ui::review::review_content_width(size.width, self.chat.open),
                    size.height,
                );
                self.publish_session_snapshot(viewport);
                needs_redraw |= self.apply_session_requests(viewport, watch.as_deref_mut());
                needs_redraw |= self.poll_startup_notices(Instant::now());
                needs_redraw |= self.poll_ask(viewport);
                needs_redraw |= self.poll_chat();
                needs_redraw |= self.poll_lsp(viewport);
                if event::poll(Duration::from_millis(50))? {
                    match event::read()? {
                        Event::Key(key) => self.handle_key(key, viewport),
                        Event::Mouse(mouse) => {
                            if self.screen == AppScreen::ReviewMap {
                                self.handle_review_map_mouse(mouse, size.width, size.height);
                            } else if mouse.column < viewport.width
                                && let Some(mouse) = translate_review_mouse(mouse, size.height)
                            {
                                // Past `viewport.width` is the chat column, where the diff's
                                // scrollbar and row hit-testing no longer apply.
                                self.handle_mouse(mouse, viewport);
                            }
                        }
                        Event::FocusGained
                        | Event::FocusLost
                        | Event::Paste(_)
                        | Event::Resize(_, _) => {}
                    }
                    needs_redraw = true;
                }
                if std::mem::take(&mut self.reload_requested) {
                    if let Some(runtime) = watch.as_deref_mut() {
                        runtime.manual_reload(Instant::now());
                    } else {
                        self.toast = Some("This input cannot be reloaded".into());
                        needs_redraw = true;
                    }
                }
                if let Some((path, line)) = self.editor_request.take() {
                    let base = watch
                        .as_deref()
                        .map(WatchRuntime::editor_base)
                        .or(editor_base);
                    if let Some(base) = base {
                        self.open_editor(terminal, base, &path, line)?;
                    } else {
                        self.toast = Some(match line {
                            Some(line) => format!("Open {path}:{line}"),
                            None => format!("Open {path}"),
                        });
                    }
                    needs_redraw = true;
                }
                if std::mem::take(&mut self.suspend_requested) {
                    if let Err(error) = terminal.suspend_process() {
                        self.toast = Some(error.to_string());
                    }
                    needs_redraw = true;
                }
                if let Some(runtime) = watch.as_deref_mut() {
                    needs_redraw |= self.apply_watch_update(runtime.poll(Instant::now()), viewport);
                }
            }
            Ok(())
        })();
        // `AskRuntime` does not join on drop, so a turn still in flight is about to be lost.
        // Writing here is what records it as interrupted rather than leaving it pending forever.
        self.chat_dirty = true;
        self.persist_chat();
        if let Some(mut lsp) = self.lsp.take() {
            lsp.shutdown(Duration::from_secs(4));
        }
        let disable_result = terminal.disable_mouse_capture();
        run_result?;
        disable_result?;
        Ok(AppRunResult {
            annotations: self.export_all_annotations(),
            remote_outcome: self.remote_outcome(),
        })
    }

    fn open_editor(
        &mut self,
        terminal: &mut impl TerminalHost,
        base: &Path,
        path: &str,
        line: Option<u32>,
    ) -> io::Result<()> {
        let editor = match std::env::var("EDITOR") {
            Ok(editor) if !editor.trim().is_empty() => editor,
            _ => {
                self.toast = Some(match line {
                    Some(line) => format!("$EDITOR is not set; cannot open {path}:{line}"),
                    None => format!("$EDITOR is not set; cannot open {path}"),
                });
                return Ok(());
            }
        };
        let path = base.join(path);
        if !path.is_file() {
            self.toast = Some(format!(
                "Cannot edit {}: file does not exist",
                path.display()
            ));
            return Ok(());
        }
        let command = match build_editor_command(&editor, &path, line.unwrap_or(1)) {
            Ok(command) => command,
            Err(error) => {
                self.toast = Some(error.to_string());
                return Ok(());
            }
        };
        let mut launcher = EditorLauncher::new(SystemCommandExecutor);
        let launch_result = if command.suspend_terminal {
            terminal.suspend()?;
            let result = launcher.launch(&command);
            terminal.resume()?;
            result
        } else {
            launcher.launch(&command)
        };
        self.toast = Some(match launch_result {
            Ok(()) => "Editor closed".into(),
            Err(error) => error.to_string(),
        });
        Ok(())
    }

    fn poll_startup_notices(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self
            .startup_notice_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.startup_notice = None;
            self.startup_notice_deadline = None;
            changed = true;
            if let Some(notice) = self.startup_notice_queue.pop_front() {
                self.startup_notice = Some(notice);
                self.startup_notice_deadline = Some(now + startup_notice_duration());
            }
        }
        let poll = self
            .remote_update
            .as_mut()
            .map(RemoteUpdateRuntime::poll)
            .unwrap_or(RemoteUpdatePoll::Complete);
        match poll {
            RemoteUpdatePoll::Pending => changed,
            RemoteUpdatePoll::Ready(notice) => {
                if !self.seen_startup_notices.insert(notice.clone()) {
                    return changed;
                }
                if self.startup_notice.is_some() {
                    self.startup_notice_queue.push_back(notice);
                    changed
                } else {
                    self.startup_notice = Some(notice);
                    self.startup_notice_deadline = Some(now + startup_notice_duration());
                    true
                }
            }
            RemoteUpdatePoll::Complete => {
                self.remote_update = None;
                changed
            }
        }
    }

    fn apply_watch_update(&mut self, update: WatchUpdate, viewport: Viewport) -> bool {
        match update {
            WatchUpdate::Unchanged => false,
            WatchUpdate::Replaced { files, .. } => {
                self.review_controller.replace_files(files, viewport);
                self.synchronize_review_files();
                self.save_viewed();
                if let (Some(client), Some(descriptor)) =
                    (&self.session_registration, &self.session_descriptor)
                {
                    client.publish_registration(build_registration(
                        descriptor,
                        self.review_controller.files(),
                    ));
                }
                self.last_session_state = None;
                self.toast = Some("Reloaded".into());
                true
            }
            WatchUpdate::Empty { .. } => {
                self.toast = Some("No changes; press r to check again".into());
                true
            }
            WatchUpdate::Error { message } => {
                self.toast = Some(format!("Reload failed: {message}"));
                true
            }
        }
    }

    fn synchronize_review_files(&mut self) {
        self.files = self.review_controller.files().to_vec();
        self.flat_lines = build_flat_lines(&self.files);
        self.file_starts = build_file_starts(&self.flat_lines);
        self.line_counts = self.files.iter().map(DiffFile::line_counts).collect();
        self.clamp_cursor();
        self.review_selection = None;
        self.review_keyboard_anchor = None;
        self.context_loader.invalidate();
    }

    fn publish_session_snapshot(&mut self, viewport: Viewport) {
        let Some(client) = &self.session_registration else {
            return;
        };
        let snapshot = build_snapshot(&mut self.review_controller, viewport, session_timestamp());
        if self.last_session_state.as_ref() == Some(&snapshot.state) {
            return;
        }
        self.last_session_state = Some(snapshot.state.clone());
        client.publish_snapshot(snapshot);
    }

    fn apply_session_requests(
        &mut self,
        viewport: Viewport,
        mut watch: Option<&mut WatchRuntime>,
    ) -> bool {
        let mut changed = false;
        for _ in 0..16 {
            let request = self
                .session_registration
                .as_ref()
                .and_then(SessionRegistrationClient::try_recv_request);
            let Some(request) = request else {
                break;
            };
            let result = if request
                .input
                .get("action")
                .and_then(serde_json::Value::as_str)
                == Some("reload")
            {
                self.apply_live_session_reload(&request.input, watch.as_deref_mut(), viewport)
            } else {
                crate::session::apply_session_request(
                    &mut self.review_controller,
                    &request.request_id,
                    &request.input,
                    viewport,
                )
            };
            let snapshot =
                build_snapshot(&mut self.review_controller, viewport, session_timestamp());
            self.last_session_state = Some(snapshot.state.clone());
            if let Some(client) = &self.session_registration {
                let _ = client.respond(request.request_id, result, snapshot);
            }
            changed = true;
        }
        changed
    }

    fn apply_live_session_reload(
        &mut self,
        input: &serde_json::Value,
        runtime: Option<&mut WatchRuntime>,
        viewport: Viewport,
    ) -> Result<serde_json::Value, String> {
        let runtime = runtime.ok_or_else(|| {
            "session reload requires the initial ramo session to be rooted in a repository"
                .to_owned()
        })?;
        let applied = crate::session::apply_session_reload(
            &mut self.review_controller,
            runtime,
            input,
            viewport,
        )?;
        self.synchronize_review_files();
        self.retarget_viewed_store(crate::review::viewed_store::ViewedTarget::for_review(
            &applied.input,
            &applied.loaded.reload_plan,
            &applied.cwd,
            self.pager_mode,
        ));
        if let Some(descriptor) = self.session_descriptor.as_mut() {
            *descriptor = crate::session::refresh_session_descriptor(
                descriptor,
                &applied.input,
                &applied.loaded,
                &applied.cwd,
            );
        }
        if let (Some(client), Some(descriptor)) =
            (&self.session_registration, &self.session_descriptor)
        {
            client.publish_registration(build_registration(
                descriptor,
                self.review_controller.files(),
            ));
        }
        self.last_session_state = None;
        self.toast = Some("Reloaded live session".into());
        let selected = self.review_controller.snapshot(viewport).clone();
        let selected_file_path = selected.selected_file_id.as_deref().and_then(|id| {
            self.review_controller
                .files()
                .iter()
                .find(|file| file.id == id)
                .map(|file| file.path.clone())
        });
        Ok(serde_json::json!({
            "sessionId":self.session_descriptor.as_ref().map(|descriptor| descriptor.session_id.as_str()),
            "inputKind":self.session_descriptor.as_ref().map(|descriptor| descriptor.input_kind.as_str()),
            "title":applied.loaded.changeset.title,
            "sourceLabel":applied.loaded.changeset.source_label,
            "fileCount":self.review_controller.files().len(),
            "selectedFilePath":selected_file_path,
            "selectedHunkIndex":selected.selected_hunk_index.unwrap_or(0),
        }))
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        if self.screen == AppScreen::PrDescription {
            if let (Some(session), Some(document)) =
                (self.remote_review.as_ref(), self.pr_description.as_mut())
            {
                frame.render_widget(
                    PrDescriptionWidget::new(&session.context, document, &self.review_theme)
                        .notice(self.toast.as_deref()),
                    area,
                );
            }
            return;
        }
        if self.screen == AppScreen::LinearTicket {
            if let Some(screen) = self.linear.as_mut() {
                frame.render_widget(
                    LinearTicketWidget::new(
                        &screen.ticket,
                        &mut screen.document,
                        &self.review_theme,
                        screen.mismatch,
                    )
                    .notice(self.toast.as_deref()),
                    area,
                );
            }
            return;
        }
        if self.screen == AppScreen::Chat && self.chat_layout == crate::config::ChatLayout::Full {
            let title = self.remote_review.as_ref().map_or_else(
                || "Chat · Ctrl-Q back".to_owned(),
                |session| format!("Chat · PR #{} · Ctrl-Q back", session.context.number),
            );
            frame.render_widget(
                crate::ui::chat::ChatPane::new(
                    &self.chat.turns,
                    &self.chat.draft,
                    true,
                    self.chat.scroll,
                    &self.review_theme,
                )
                .presentation(crate::ui::chat::ChatPresentation::Full, Some(&title)),
                area,
            );
            return;
        }
        if self.screen == AppScreen::ReviewMap {
            if let Some(controller) = &self.review_map {
                let snapshot = controller.snapshot();
                frame.render_widget(
                    ReviewMapWidget::new(&self.review_heading, &snapshot, &self.review_theme)
                        .notice(self.toast.as_deref()),
                    area,
                );
                if self.input_mode == InputMode::Help {
                    frame.render_widget(DialogOverlay::help(&self.review_theme, true), area);
                }
            }
            return;
        }
        let areas = crate::ui::review::review_areas_with_chat(area, self.chat.open);
        let viewport = Viewport {
            width: areas.content.width,
            height: areas.content.height,
        };
        let snapshot = self.review_controller.snapshot(viewport).clone();
        let status = if self.input_mode == InputMode::Filter || !self.filter_buffer.is_empty() {
            Some(format!(" Filter: {}", self.filter_buffer.value()))
        } else if let Some(toast) = &self.toast {
            Some(format!(" {toast}"))
        } else {
            self.startup_notice
                .as_ref()
                .map(|notice| format!(" {notice}"))
        };
        frame.render_widget(
            ReviewHeader::new(&self.review_heading, &snapshot, &self.review_theme),
            areas.header,
        );
        frame.render_widget(
            ReviewWidget::new(
                &mut self.review_controller,
                &self.review_theme,
                &mut self.review_highlights,
            )
            .selection(self.review_selection),
            areas.content,
        );
        frame.render_widget(
            ReviewFooter::new(status.as_deref(), &snapshot, &self.review_theme)
                .ask_badge(Some(self.ask_unseen.len())),
            areas.footer,
        );
        if let Some(chat) = areas
            .chat
            .filter(|_| self.chat_layout == crate::config::ChatLayout::Side)
        {
            frame.render_widget(
                crate::ui::chat::ChatPane::new(
                    &self.chat.turns,
                    &self.chat.draft,
                    self.input_mode == InputMode::Chat,
                    self.chat.scroll,
                    &self.review_theme,
                ),
                chat,
            );
        }
        match self.input_mode {
            InputMode::Help => {
                frame.render_widget(DialogOverlay::help(&self.review_theme, true), area);
            }
            InputMode::AgentSkill => {
                frame.render_widget(DialogOverlay::agent_skill(&self.review_theme), area);
            }
            InputMode::Theme => {
                if let Some(selection) = &self.theme_selection {
                    frame.render_widget(
                        DialogOverlay::theme(
                            &self.review_theme,
                            selection.ids(),
                            selection.selected(),
                        ),
                        area,
                    );
                }
            }
            InputMode::Note => {
                if area.width < 48 {
                    frame.render_widget(
                        DialogOverlay::note(&self.review_theme, self.comment_buf.value()),
                        area,
                    );
                }
            }
            InputMode::Ask => {
                if area.width < 48 {
                    frame.render_widget(
                        DialogOverlay::ask(&self.review_theme, self.comment_buf.value()),
                        area,
                    );
                }
            }
            InputMode::SavePrompt => {
                frame.render_widget(DialogOverlay::save(&self.review_theme), area);
            }
            InputMode::PublishPrompt => {
                if let Some(session) = &self.remote_review {
                    frame.render_widget(
                        DialogOverlay::publish(
                            &self.review_theme,
                            session.context.number,
                            self.review_controller.human_notes().len(),
                        ),
                        area,
                    );
                }
            }
            InputMode::VerdictPrompt => {
                if let Some(session) = &self.remote_review {
                    frame.render_widget(
                        DialogOverlay::verdict(
                            &self.review_theme,
                            session.context.is_self_authored(),
                            &session.overall_body,
                        ),
                        area,
                    );
                }
            }
            InputMode::OverallComment => {
                frame.render_widget(
                    DialogOverlay::overall_comment(&self.review_theme, self.comment_buf.value()),
                    area,
                );
            }
            InputMode::Message if self.lsp_message.is_some() => {
                if let Some((title, body)) = &self.lsp_message {
                    frame.render_widget(
                        DialogOverlay::message(&self.review_theme, title, body),
                        area,
                    );
                }
            }
            InputMode::Hover => {
                if let Some(hover) = &self.hover {
                    frame.render_widget(
                        DialogOverlay::hover(&self.review_theme, &hover.text, hover.scroll),
                        area,
                    );
                }
            }
            InputMode::References => {
                if let Some(list) = &self.references {
                    frame.render_widget(
                        DialogOverlay::references(
                            &self.review_theme,
                            &list.title,
                            &list.entries,
                            list.selected,
                        ),
                        area,
                    );
                }
            }
            InputMode::Message => {
                if let Some(session) = &self.remote_review {
                    frame.render_widget(
                        DialogOverlay::message(
                            &self.review_theme,
                            &session.message_title,
                            &session.message_body,
                        ),
                        area,
                    );
                }
            }
            // PrDescription owns the whole screen and returned before this match.
            InputMode::Normal
            | InputMode::Filter
            | InputMode::ReviewMap
            | InputMode::PrDescription
            | InputMode::LinearTicket
            | InputMode::Chat => {}
        }
        if matches!(self.mode, Mode::TmuxPanePick) {
            frame.render_widget(
                DialogOverlay::tmux(&self.review_theme, &self.tmux_panes, self.tmux_cursor),
                area,
            );
        }
    }

    fn handle_key(&mut self, key: KeyEvent, viewport: Viewport) {
        if self.input_mode != InputMode::Normal {
            self.handle_ui_key(key, viewport);
            return;
        }
        match &self.mode {
            Mode::CommentInsert => self.handle_comment_insert_key(key),
            Mode::CommentNormal => self.handle_comment_normal_key(key),
            Mode::Command => self.handle_command_key(key),
            Mode::TmuxPanePick => self.handle_tmux_pick_key(key),
            Mode::VisualLine { .. } => {
                self.handle_nav_key(key, usize::from(viewport.height));
            }
            _ => self.handle_ui_key(key, viewport),
        }
    }

    pub fn input_mode(&self) -> InputMode {
        self.input_mode
    }

    pub fn handle_ui_key(&mut self, key: KeyEvent, viewport: Viewport) {
        if std::mem::take(&mut self.goto_prefix) {
            self.toast = None;
            if self.input_mode == InputMode::Normal
                && let Some(action) = map_goto_key(key, self.pager_mode)
            {
                self.apply_app_action(action, viewport);
            }
            return;
        }
        if let Some(action) = map_key_event(key, self.input_mode, self.pager_mode) {
            self.apply_app_action(action, viewport);
        }
    }

    fn handle_review_map_mouse(&mut self, event: MouseEvent, width: u16, height: u16) {
        if !matches!(self.input_mode, InputMode::ReviewMap | InputMode::Filter) {
            return;
        }
        let Some(controller) = self.review_map.as_mut() else {
            return;
        };
        match event.kind {
            MouseEventKind::ScrollUp => {
                controller.apply(ReviewMapAction::Move(-3));
            }
            MouseEventKind::ScrollDown => {
                controller.apply(ReviewMapAction::Move(3));
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let snapshot = controller.snapshot();
                let target = review_map_hits(Rect::new(0, 0, width, height), &snapshot)
                    .into_iter()
                    .find(|hit| {
                        hit.area
                            .contains(ratatui::layout::Position::new(event.column, event.row))
                    })
                    .map(|hit| hit.target);
                match target {
                    Some(ReviewMapHitTarget::ToggleGroup { group_id }) => {
                        controller.apply(ReviewMapAction::Select(group_id));
                        controller.apply(ReviewMapAction::ToggleExpanded);
                    }
                    Some(ReviewMapHitTarget::OpenFile { file_id }) => {
                        controller.apply(ReviewMapAction::Select(file_id));
                        let effect = controller.apply(ReviewMapAction::OpenSelected);
                        self.apply_review_map_effect(effect, Viewport { width, height });
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    pub fn handle_mouse(&mut self, event: MouseEvent, viewport: Viewport) {
        if self.input_mode != InputMode::Normal {
            return;
        }
        if let Some(action) = map_mouse_event(event) {
            self.apply_app_action(action, viewport);
            return;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let point = ReviewPoint::new(event.column, event.row);
                match self.review_controller.hit_test(point, viewport) {
                    Some(ReviewHit::SidebarFile(file_id)) => {
                        self.review_controller
                            .apply(ReviewAction::SelectFile(file_id), viewport);
                    }
                    Some(ReviewHit::SidebarDivider) => {
                        self.review_mouse_drag = Some(ReviewMouseDrag::Divider);
                    }
                    Some(ReviewHit::Scrollbar) => {
                        self.review_mouse_drag = Some(ReviewMouseDrag::Scrollbar);
                        self.review_controller
                            .scroll_to_mouse_row(event.row, viewport);
                    }
                    Some(ReviewHit::Collapsed(gap)) => {
                        let result = self.review_controller.toggle_context_gap(
                            &gap,
                            self.context_loader.as_mut(),
                            viewport,
                        );
                        self.finish_context_toggle(result);
                    }
                    Some(ReviewHit::Note(id)) => {
                        self.review_controller
                            .apply(ReviewAction::SelectNote(id.clone()), viewport);
                        if self.review_controller.edit_human_note(&id, viewport) {
                            self.comment_buf = TextInput::with_value(
                                self.review_controller
                                    .human_note_draft()
                                    .map_or_else(String::new, |draft| draft.body.clone()),
                            );
                            self.input_mode = InputMode::Note;
                        }
                    }
                    Some(ReviewHit::CompactedFile(file_id)) => {
                        self.review_controller
                            .apply(ReviewAction::ExpandCompactedFile(file_id), viewport);
                    }
                    Some(ReviewHit::Diff(anchor)) => {
                        self.review_controller.note_click(anchor, viewport);
                        self.review_keyboard_anchor = None;
                        self.review_mouse_drag = Some(ReviewMouseDrag::Selection {
                            anchor,
                            moved: false,
                        });
                        self.review_selection = None;
                    }
                    None => {}
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => match self.review_mouse_drag {
                Some(ReviewMouseDrag::Divider) => {
                    self.review_controller
                        .resize_sidebar(event.column, viewport);
                }
                Some(ReviewMouseDrag::Scrollbar) => {
                    self.review_controller
                        .scroll_to_mouse_row(event.row, viewport);
                }
                Some(ReviewMouseDrag::Selection { anchor, .. }) => {
                    if let Some(ReviewHit::Diff(focus)) = self
                        .review_controller
                        .hit_test(ReviewPoint::new(event.column, event.row), viewport)
                    {
                        self.review_selection = Some(inclusive_drag_selection(anchor, focus));
                        self.review_mouse_drag = Some(ReviewMouseDrag::Selection {
                            anchor,
                            moved: true,
                        });
                    }
                }
                None => {}
            },
            MouseEventKind::Up(MouseButton::Left) => {
                if matches!(
                    self.review_mouse_drag,
                    Some(ReviewMouseDrag::Selection { moved: true, .. })
                ) {
                    self.copy_review_selection(viewport, false);
                } else if matches!(
                    self.review_mouse_drag,
                    Some(ReviewMouseDrag::Selection { moved: false, .. })
                ) {
                    self.review_selection = None;
                }
                self.review_mouse_drag = None;
            }
            _ => {}
        }
    }

    fn copy_review_selection(&mut self, viewport: Viewport, with_markers: bool) {
        let Some((anchor, focus)) = self.review_selection else {
            return;
        };
        let text = if with_markers {
            self.review_controller
                .selection_text_with_markers(anchor, focus, viewport)
        } else {
            self.review_controller
                .selection_text(anchor, focus, viewport)
        };
        if text.is_empty() {
            self.toast = Some("nothing to copy".into());
            return;
        }
        self.toast = Some(match crate::clipboard::copy_to_clipboard(&text) {
            Ok(()) => "copied selection".into(),
            Err(error) => format!("copy failed: {error}"),
        });
    }

    fn apply_app_action(&mut self, action: AppAction, viewport: Viewport) {
        match action {
            AppAction::Review(action) => {
                let effect = self.review_controller.apply(action, viewport);
                self.apply_review_effect(effect, viewport);
                if let Some(anchor) = self.review_keyboard_anchor
                    && let Some((_, focus)) = self.review_controller.selected_line_range(viewport)
                {
                    self.review_selection = Some((anchor, focus));
                }
            }
            AppAction::ReviewMap(action) => {
                let effect = self
                    .review_map
                    .as_mut()
                    .map(|controller| controller.apply(action))
                    .unwrap_or(ReviewMapEffect::None);
                self.apply_review_map_effect(effect, viewport);
            }
            AppAction::ToggleReviewMap => self.toggle_review_map(viewport),
            AppAction::TogglePrDescription => self.toggle_pr_description(viewport),
            AppAction::ScrollPrDescription(step) => self.scroll_pr_description(step),
            AppAction::ToggleLinearTicket => self.toggle_linear_ticket(viewport),
            AppAction::ScrollLinearTicket(step) => self.scroll_linear_ticket(step),
            AppAction::ToggleChat => self.toggle_chat(),
            AppAction::CloseOverlay => self.close_overlay(),
            AppAction::ScrollChat(pages) => self.scroll_chat(pages, viewport),
            AppAction::JumpAskAnswer => self.jump_to_ask_answer(viewport),
            AppAction::FocusReviewMapFilter => {
                self.input_mode = InputMode::Filter;
            }
            AppAction::Insert(character) => {
                // `C` returns to the diff when there is nothing typed, which is the flow after
                // sending a question. Mid-message it stays an ordinary capital C.
                if self.input_mode == InputMode::Chat && self.chat.draft.is_empty() {
                    match character {
                        'C' => {
                            self.toggle_chat();
                            return;
                        }
                        'M' => {
                            self.toggle_review_map(viewport);
                            return;
                        }
                        'P' => {
                            self.toggle_pr_description(viewport);
                            return;
                        }
                        'L' => {
                            self.toggle_linear_ticket(viewport);
                            return;
                        }
                        _ => {}
                    }
                }
                // The only edit that can be refused, so it does not go through the shared path.
                if self.input_mode == InputMode::Ask
                    && self.comment_buf.char_count() >= crate::ask::MAX_QUESTION_CHARS
                {
                    self.toast = Some(format!(
                        "Questions are limited to {} characters",
                        crate::ask::MAX_QUESTION_CHARS
                    ));
                } else {
                    self.edit_focused_buffer(viewport, |input| {
                        input.insert(character);
                        true
                    });
                }
            }
            AppAction::Backspace => {
                self.edit_focused_buffer(viewport, TextInput::backspace);
            }
            AppAction::Edit(edit) => {
                self.edit_focused_buffer(viewport, |input| apply_text_edit(input, edit));
            }
            AppAction::Cancel => self.cancel_input(viewport),
            AppAction::Confirm => self.confirm_input(viewport),
            AppAction::MoveChoice(delta) if self.input_mode == InputMode::Hover => {
                if let Some(hover) = &mut self.hover {
                    hover.scroll = hover
                        .scroll
                        .saturating_add_signed(delta as isize)
                        .min(hover.text.lines().count().saturating_sub(1));
                }
            }
            AppAction::MoveChoice(delta) if self.input_mode == InputMode::References => {
                if let Some(list) = &mut self.references
                    && !list.locations.is_empty()
                {
                    list.selected = (list.selected as i64 + i64::from(delta))
                        .rem_euclid(list.locations.len() as i64)
                        as usize;
                }
            }
            AppAction::MoveChoice(delta) => {
                if let Some(selection) = &mut self.theme_selection {
                    selection.move_by(delta);
                    self.review_theme = self.theme_registry.resolve(
                        selection.preview_id(),
                        None,
                        self.transparent_background,
                    );
                }
            }
            AppAction::ToggleFocus => {
                self.input_mode = if self.input_mode == InputMode::Filter {
                    InputMode::Normal
                } else {
                    InputMode::Filter
                };
            }
            AppAction::ToggleContext => {
                let result = self
                    .review_controller
                    .toggle_context(self.context_loader.as_mut(), viewport);
                self.finish_context_toggle(result);
            }
            AppAction::BeginSelection => {
                if let Some((anchor, focus)) = self.review_controller.selected_line_range(viewport)
                {
                    self.review_keyboard_anchor = Some(anchor);
                    self.review_selection = Some((anchor, focus));
                }
            }
            AppAction::YankSelection | AppAction::YankSelectionWithMarkers => {
                if self.review_selection.is_none() {
                    self.review_selection = self.review_controller.selected_line_range(viewport);
                }
                self.copy_review_selection(
                    viewport,
                    matches!(action, AppAction::YankSelectionWithMarkers),
                );
                self.review_keyboard_anchor = None;
                self.review_selection = None;
            }
            AppAction::SendSelection { reset_target } => {
                if reset_target {
                    self.tmux_last_target = None;
                }
                let selection = self
                    .review_selection
                    .or_else(|| self.review_controller.selected_line_range(viewport));
                if let Some((anchor, focus)) = selection {
                    let text = self
                        .review_controller
                        .selection_text(anchor, focus, viewport);
                    self.request_tmux_send(text, TmuxSendCompletion::Review);
                }
            }
            AppAction::SendNote { reset_target } => {
                if reset_target {
                    self.tmux_last_target = None;
                }
                self.review_controller
                    .update_human_note_draft(self.comment_buf.value(), viewport);
                if let Some(annotation) = self.review_controller.human_note_draft_annotation() {
                    self.request_tmux_send(
                        format_annotation_for_tmux(&annotation),
                        TmuxSendCompletion::SaveHumanNote { viewport },
                    );
                }
            }
            AppAction::Suspend => self.suspend_requested = true,
            AppAction::OpenAgentSkill => self.input_mode = InputMode::AgentSkill,
            AppAction::CopyAgentSkill => {
                self.toast = Some(
                    match crate::clipboard::copy_to_clipboard(
                        crate::ui::dialogs::AGENT_SKILL_PROMPT,
                    ) {
                        Ok(()) => "copied agent skill guidance".into(),
                        Err(error) => format!("copy failed: {error}"),
                    },
                );
            }
            AppAction::DisableSavePrompt => {
                let mut current = self.current_view_preferences();
                current.prompt_save_view_preferences = false;
                self.save_and_quit(current);
            }
            AppAction::Discard => {
                self.input_mode = InputMode::Normal;
                self.should_quit = true;
            }
            AppAction::ConfirmPublish => self.confirm_remote_publish(),
            AppAction::KeepReviewing => {
                self.input_mode = InputMode::Normal;
            }
            AppAction::DiscardRemoteReview => {
                if let Some(session) = &mut self.remote_review {
                    session.outcome = Some(RemoteReviewOutcome::Discarded);
                }
                self.input_mode = InputMode::Normal;
                self.should_quit = true;
            }
            AppAction::ChooseVerdict(verdict) => self.submit_remote_review(verdict, viewport),
            AppAction::EditOverallComment => {
                if let Some(session) = &mut self.remote_review {
                    session.overall_edit_original = Some(session.overall_body.clone());
                    self.comment_buf = TextInput::with_value(session.overall_body.clone());
                    self.input_mode = InputMode::OverallComment;
                }
            }
            AppAction::SaveOverallComment => {
                if let Some(session) = &mut self.remote_review {
                    session.overall_body = self.comment_buf.value().to_owned();
                    session.overall_body_edited = true;
                    session.overall_edit_original = None;
                }
                self.comment_buf.clear();
                self.input_mode = InputMode::VerdictPrompt;
            }
            AppAction::DismissMessage => self.dismiss_remote_message(),
            AppAction::BeginGoto => {
                self.goto_prefix = true;
                self.toast = Some(if self.pager_mode {
                    "g… (g top)".into()
                } else {
                    "g… (g top · d definition · r references)".into()
                });
            }
            AppAction::GotoDefinition => self.start_lsp_query(LspQuery::Definition, viewport),
            AppAction::FindReferences => self.start_lsp_query(LspQuery::References, viewport),
            AppAction::Hover => self.start_lsp_query(LspQuery::Hover, viewport),
        }
    }

    fn apply_review_map_effect(&mut self, effect: ReviewMapEffect, viewport: Viewport) {
        match effect {
            ReviewMapEffect::OpenFile { file_id } => {
                let path = self.review_map.as_ref().and_then(|controller| {
                    controller
                        .map()
                        .files
                        .iter()
                        .find(|file| file.id == file_id)
                        .map(|file| file.path.clone())
                });
                let review_file_id = path.as_deref().and_then(|path| {
                    self.review_controller
                        .files()
                        .iter()
                        .find(|file| file.path == path)
                        .map(|file| file.id.clone())
                });
                if let Some(review_file_id) = review_file_id {
                    self.review_controller
                        .apply(ReviewAction::SelectFile(review_file_id), viewport);
                    self.show_review_screen();
                } else {
                    self.toast = Some("The selected map file is not in this diff snapshot".into());
                }
            }
            ReviewMapEffect::OpenHelp => self.input_mode = InputMode::Help,
            ReviewMapEffect::OpenChapter { chapter_id, path } => {
                self.open_chapter(&chapter_id, path.as_deref(), viewport)
            }
            ReviewMapEffect::ChapterReviewedChanged { reviewed } => {
                if let Some(state) = &self.chapter_session
                    && let Err(error) = state.session.save_reviewed(&reviewed)
                {
                    self.toast = Some(format!("Could not save reviewed chapters: {error}"));
                }
            }
            ReviewMapEffect::None | ReviewMapEffect::Redraw => {}
        }
    }

    /// Notes written while another chapter was open, followed by the current chapter's notes.
    pub fn export_all_annotations(&self) -> Vec<Annotation> {
        let mut annotations = self
            .chapter_session
            .as_ref()
            .map(|state| state.stashed_annotations.clone())
            .unwrap_or_default();
        annotations.extend(self.review_controller.export_annotations());
        annotations
    }

    /// Replaces the diff with one chapter's hunks. Notes do not survive `replace_files` for files
    /// outside the new chapter, so they are exported and set aside before switching.
    fn open_chapter(&mut self, chapter_id: &str, path: Option<&str>, viewport: Viewport) {
        let Some(state) = self.chapter_session.as_mut() else {
            return;
        };
        if state.active.as_deref() != Some(chapter_id) {
            let files =
                crate::pr_map::chapter_files(&state.session.map, &state.session.files, chapter_id);
            if files.is_empty() {
                self.toast = Some("This chapter has no hunks in the current diff".into());
                return;
            }
            state
                .stashed_annotations
                .extend(self.review_controller.export_annotations());
            state.active = Some(chapter_id.to_owned());
            let title = state
                .session
                .map
                .chapter(chapter_id)
                .map(|chapter| chapter.title.clone())
                .unwrap_or_default();
            let position = state
                .session
                .map
                .chapters
                .iter()
                .position(|chapter| chapter.id == chapter_id)
                .map_or(0, |index| index + 1);
            let total = state.session.map.chapters.len();
            self.review_controller.clear_human_notes(None, viewport);
            self.review_controller.replace_files(files, viewport);
            self.synchronize_review_files();
            self.toast = Some(format!("Chapter {position}/{total}: {title}"));
        }
        let target = path
            .and_then(|path| {
                self.review_controller
                    .files()
                    .iter()
                    .find(|file| file.path == path)
            })
            .or_else(|| self.review_controller.files().first())
            .map(|file| file.id.clone());
        if let Some(file_id) = target {
            self.review_controller
                .apply(ReviewAction::SelectFile(file_id), viewport);
        }
        self.show_review_screen();
    }

    fn toggle_pr_description(&mut self, viewport: Viewport) {
        if self.screen == AppScreen::PrDescription {
            self.set_screen(AppScreen::Review);
            return;
        }
        let Some(session) = self.remote_review.as_ref() else {
            self.toast = Some("No pull request is open".into());
            return;
        };
        // Built once and kept, so switching away and back keeps your place. The widget re-wraps
        // through `document.fit`, so a resize needs no rebuild here.
        if self.pr_description.is_none() {
            self.pr_description = Some(crate::ui::pr_description::new_document(
                &session.context.body,
                viewport.width,
            ));
        }
        self.set_screen(AppScreen::PrDescription);
    }

    fn scroll_pr_description(&mut self, step: PrScroll) {
        if let Some(document) = self.pr_description.as_mut() {
            apply_scroll(document, step);
        }
    }

    fn scroll_linear_ticket(&mut self, step: PrScroll) {
        if let Some(screen) = self.linear.as_mut() {
            apply_scroll(&mut screen.document, step);
        }
    }

    /// `L` shows the Linear ticket the pull request refers to. The identifier is inferred from
    /// the PR itself, so there is nothing to type.
    fn toggle_linear_ticket(&mut self, viewport: Viewport) {
        if self.screen == AppScreen::LinearTicket {
            self.set_screen(AppScreen::Review);
            return;
        }
        if self.linear.is_some() {
            self.set_screen(AppScreen::LinearTicket);
            return;
        }
        if !self.linear_settings.enabled {
            self.toast = Some("Linear tickets are off; set enabled = true under [linear]".into());
            return;
        }
        let Some(session) = self.remote_review.as_ref() else {
            self.toast = Some("No pull request is open".into());
            return;
        };
        let context = &session.context;
        let Some(id) =
            crate::linear::infer_ticket(&context.body, &context.head_ref, &context.title)
        else {
            self.toast = Some("No Linear ticket found in the branch, title, or description".into());
            return;
        };
        let number = context.number;
        let command = self.linear_settings.command.clone();
        match (self.linear_runner)(command, id.clone()) {
            Ok(ticket) => {
                let mismatch = ticket
                    .linked_pull_request()
                    .filter(|linked| *linked != number);
                self.linear = Some(LinearScreen {
                    document: crate::ui::linear_ticket::new_document(
                        &ticket.description,
                        viewport.width,
                    ),
                    ticket,
                    mismatch,
                });
                self.set_screen(AppScreen::LinearTicket);
            }
            Err(error) => self.toast = Some(format!("{id}: {error}")),
        }
    }

    /// Returns to the code from whatever is open. For chat this also unpins the side pane, so the
    /// diff gets its width back; the conversation itself is untouched and an in-flight turn keeps
    /// running, which is why closing is only ever a display decision.
    fn close_overlay(&mut self) {
        if self.screen == AppScreen::Chat {
            self.chat.open = false;
            self.chat.scroll = 0;
        }
        self.set_screen(AppScreen::Review);
    }

    /// Moves by a screenful. The page is measured from the real layout rather than guessed, so it
    /// stays right if the pane's proportions ever change. The renderer clamps the top.
    fn scroll_chat(&mut self, pages: i32, viewport: Viewport) {
        let area = ratatui::layout::Rect::new(0, 0, viewport.width, viewport.height);
        let page = crate::ui::review::chat_area(area, self.chat_layout, true)
            .map_or(1, |chat| usize::from(chat.height.saturating_sub(3)).max(1));
        let delta = (pages as isize).saturating_mul(page as isize);
        self.chat.scroll = self.chat.scroll.saturating_add_signed(delta);
    }

    fn toggle_chat(&mut self) {
        if !self.chat.settings.enabled {
            self.toast = Some("Chat is off; set enabled = true under [chat]".into());
            return;
        }
        if self.screen == AppScreen::Chat {
            // Focus goes back to the diff but the side pane stays pinned, so a reply can land
            // while you read. `Ctrl-Q` is what actually closes it.
            self.set_screen(AppScreen::Review);
            return;
        }
        self.chat.open = true;
        self.set_screen(AppScreen::Chat);
    }

    /// Sends the drafted question. The first turn carries the PR, ticket, and current file;
    /// later turns ride pi's session, which also remembers what the model has already read.
    fn send_chat_turn(&mut self, viewport: Viewport) {
        let question = self.chat.draft.value().trim().to_owned();
        if question.is_empty() {
            return;
        }
        let session_id = match &self.chat.session_id {
            Some(id) => id.clone(),
            None => {
                let id = crate::chat::new_session_id(&self.chat_seed());
                self.chat.session_id = Some(id.clone());
                id
            }
        };
        // Snapshot first: `chat_context` borrows mutably, and gathering the reviewer's work needs
        // shared reads of the controller afterwards.
        let context = self.chat_context(viewport);
        let work = self.reviewer_work();
        let replay = if self.chat.replay {
            self.chat.turns.clone()
        } else {
            Vec::new()
        };
        let (prompt, next_sent) =
            crate::chat::compose_prompt(&context, &work, &self.chat.sent, &replay, &question);
        let request = crate::chat::request(&self.chat.settings, &session_id, prompt);
        let index = self.chat.turns.len();
        self.chat.turns.push(crate::chat::ChatTurn {
            question,
            state: crate::chat::ChatState::Pending,
        });
        self.chat.draft.clear();
        self.chat.scroll = 0;
        let job = (self.ask_runner)(request);
        match self.chat.runtime.start(job) {
            Ok(id) => {
                self.chat.jobs.insert(id, index);
                // Only a dispatched turn consumes the delta; a refusal must leave it to resend.
                self.chat.sent = next_sent;
                self.chat.replay = false;
                self.chat.head_moved = None;
                self.chat_dirty = true;
            }
            Err(busy) => {
                self.chat.turns[index].state = crate::chat::ChatState::Failed(busy.to_string());
            }
        }
    }

    /// Identifies the conversation. Every local diff used to seed the literal string "local",
    /// which gave every review on the machine one shared pi session; scoping by directory keeps
    /// unrelated repositories apart.
    ///
    /// A pull request is keyed on its head as well, so a force-push or new commit starts a fresh pi
    /// session instead of resuming one that discussed code which no longer exists.
    fn chat_seed(&self) -> String {
        if let Some((repository, number, head)) = self.pull_request_identity() {
            return format!("{repository}#{number}@{head}");
        }
        self.project_root.as_ref().map_or_else(
            || "local".to_owned(),
            |root| format!("local:{}", root.display()),
        )
    }

    /// Repository, number and head sha of the pull request under review. The head comes from the
    /// remote review when it captured one, else from the `ramo map` session's map.
    fn pull_request_identity(&self) -> Option<(String, u64, String)> {
        let map = self
            .chapter_session
            .as_ref()
            .map(|state| &state.session.map);
        if let Some(session) = &self.remote_review {
            let context = &session.context;
            let head = Some(context.captured_revision.trim())
                .filter(|head| !head.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    map.filter(|map| map.pull_request == context.number)
                        .map(|map| map.head_sha.clone())
                })
                .unwrap_or_default();
            return Some((context.repository.clone(), context.number, head));
        }
        map.map(|map| {
            (
                map.repository.clone(),
                map.pull_request,
                map.head_sha.clone(),
            )
        })
    }

    /// `<stem>.chat.json` beside the map cache, when this review has a cached map.
    fn chat_sidecar_path(&self) -> Option<PathBuf> {
        if let Some(state) = &self.chapter_session {
            let map = &state.session.map;
            return state
                .session
                .cache
                .as_ref()
                .map(|cache| cache.chat_path(&map.repository, map.pull_request, &map.head_sha));
        }
        let (repository, number, head) = self.pull_request_identity()?;
        if head.is_empty() {
            return None;
        }
        let cache = crate::pr_map::cache::MapCache::discover()?;
        cache
            .map_path(&repository, number, &head)
            .exists()
            .then(|| cache.chat_path(&repository, number, &head))
    }

    /// Attaches on-disk history. Called once the pull request is known, because that is what the
    /// conversation is keyed on; without a project root persistence stays off rather than risk
    /// merging unrelated reviews into one thread.
    /// Restores files marked viewed by an earlier run of the same review target, and saves every
    /// later change to them.
    pub fn attach_viewed_store(&mut self, store: crate::review::viewed_store::ViewedStore) {
        let record = match store.load() {
            Ok(record) => record,
            Err(message) => {
                self.toast = Some(message.clone());
                self.viewed_load_notice = Some(message);
                Default::default()
            }
        };
        self.review_controller.restore_viewed(record);
        for path in self.review_controller.viewed_paths() {
            self.sync_map_reviewed(&path, true);
        }
        self.viewed_store = Some(store);
    }

    /// A live session reload can point the review at another range or repository, whose marks
    /// live in a different file.
    fn retarget_viewed_store(&mut self, target: Option<crate::review::viewed_store::ViewedTarget>) {
        let Some(current) = &self.viewed_store else {
            return;
        };
        if target.as_ref() == Some(current.target()) {
            self.save_viewed();
            return;
        }
        self.viewed_store = None;
        match target.and_then(crate::review::viewed_store::ViewedStore::open) {
            Some(store) => self.attach_viewed_store(store),
            None => self.review_controller.restore_viewed(Default::default()),
        }
    }

    fn save_viewed(&mut self) {
        let Some(store) = &self.viewed_store else {
            return;
        };
        let record = self.review_controller.viewed_record();
        // Reviews where nothing was ever marked leave no file behind.
        if record.is_empty() && !store.path().exists() {
            return;
        }
        match store.save(&record) {
            Ok(()) => {
                if let Some(notice) = self.viewed_load_notice.take()
                    && self.toast.as_ref() == Some(&notice)
                {
                    self.toast = None;
                }
            }
            Err(error) => self.toast = Some(format!("could not save viewed state: {error}")),
        }
    }

    pub fn set_project_root(&mut self, root: PathBuf) {
        self.project_root = Some(root);
    }

    pub fn restore_chat(&mut self, store: crate::chat::store::ChatStore, agent_sessions: &Path) {
        let Some(project) = self.project_root.clone() else {
            return;
        };
        let seed = self.chat_seed();
        let key = ramo_core::chat::ConversationKey {
            project: project.display().to_string(),
            identity: seed.clone(),
            version: crate::chat::store::CHAT_STORE_VERSION,
        };
        if let Some(stored) = store.load(&key) {
            let session_id = crate::chat::new_session_id(&seed);
            let resumable = stored.session_id == session_id
                && crate::chat::session::session_exists(agent_sessions, &project, &session_id);
            let count = stored.turns.len();
            self.chat.turns = stored.turns;
            self.chat.session_id = Some(session_id);
            if !resumable {
                // The transcript is still worth showing — it is the reviewer's own history — but
                // the model has not seen it, so say so and replay it with the next question.
                self.chat.replay = true;
                self.toast = Some(format!(
                    "Restored {count} messages; pi's session is gone, so the model is re-reading the thread"
                ));
            }
        } else if let Some((repository, number, head)) = self.pull_request_identity()
            && let Some(previous) =
                store.latest_for_pull_request(&key, &format!("{repository}#{number}"))
        {
            // The old pi session discussed code that has since changed, so it is never resumed:
            // the thread is replayed into a session minted for the new head instead.
            let previous_head = previous
                .key
                .identity
                .rsplit_once('@')
                .map(|(_, head)| head.to_owned());
            let count = previous.turns.len();
            self.chat.turns = previous.turns;
            self.chat.session_id = Some(crate::chat::new_session_id(&seed));
            self.chat.replay = true;
            self.chat.head_moved = Some(crate::chat::head_moved_note(
                previous_head.as_deref(),
                &head,
            ));
            self.toast = Some(format!(
                "Restored {count} messages; the PR head moved, so the model is re-reading the thread"
            ));
        }
        self.chat_key = Some(key);
        self.chat_store = Some(store);
    }

    fn persist_chat(&mut self) {
        if !self.chat_dirty {
            return;
        }
        let sidecar = self.chat_sidecar_path();
        let (Some(store), Some(key), Some(session_id)) = (
            self.chat_store.as_ref(),
            self.chat_key.as_ref(),
            self.chat.session_id.as_deref(),
        ) else {
            return;
        };
        // A failure here costs history, never the review in progress.
        let mut failure = store
            .save(key, session_id, &self.chat.turns)
            .err()
            .map(|error| format!("Could not save the conversation: {error}"));
        if let Some(path) = sidecar
            && let Err(error) =
                crate::chat::store::write_sidecar(&path, key, session_id, &self.chat.turns)
        {
            failure.get_or_insert(format!(
                "Could not save the conversation beside the map: {error}"
            ));
        }
        if failure.is_some() {
            self.toast = failure;
        }
        self.chat_dirty = false;
    }

    /// What the reviewer has written so far, in the shape the prompt wants. Only answered Asks
    /// are included — a pending one has nothing to tell the model yet.
    fn reviewer_work(&self) -> crate::chat::ReviewerWork {
        crate::chat::ReviewerWork {
            notes: self
                .review_controller
                .human_notes()
                .iter()
                .map(|note| {
                    let anchor = note.remote_target.as_ref().map_or_else(
                        || "general".to_owned(),
                        crate::remote_review::InlineCommentTarget::display_label,
                    );
                    (note.id.clone(), anchor, note.body.clone())
                })
                .collect(),
            asks: self
                .review_controller
                .ask_notes()
                .iter()
                .filter_map(|ask| match &ask.state {
                    crate::notes::AskNoteState::Answered(answer) => {
                        let path = self
                            .review_controller
                            .files()
                            .iter()
                            .find(|file| file.id == ask.target.file_id)
                            .map_or_else(|| ask.target.file_id.clone(), |file| file.path.clone());
                        Some(crate::chat::AskEntry {
                            id: ask.id.clone(),
                            anchor: crate::chat::ask_anchor(&path, &ask.target),
                            question: ask.question.clone(),
                            answer: answer.clone(),
                        })
                    }
                    _ => None,
                })
                .collect(),
            overall: self
                .remote_review
                .as_ref()
                .map(|session| session.overall_body.clone()),
        }
    }

    fn chat_context(&mut self, viewport: Viewport) -> crate::chat::ChatContext {
        let selected = self
            .review_controller
            .snapshot(viewport)
            .selected_file_id
            .clone();
        let file = selected.and_then(|id| {
            self.review_controller
                .files()
                .iter()
                .find(|file| file.id == id)
                .map(|file| file.path.clone())
        });
        // The same lines Ask would anchor on: the drag selection, else the cursor row's hunk.
        let current_hunk = self
            .review_controller
            .target_at(self.review_selection, viewport)
            .and_then(|target| {
                let file = self
                    .review_controller
                    .files()
                    .iter()
                    .find(|file| file.id == target.file_id)?;
                crate::ask::target_excerpt(file, &target)
            });
        let (map, current_chapter) = self.chapter_session.as_ref().map_or((None, None), |state| {
            let reviewed = self
                .review_map
                .as_ref()
                .map(ReviewMapController::reviewed_chapters)
                .unwrap_or_default();
            let active = state
                .active
                .as_deref()
                .and_then(|id| state.session.map.chapter(id))
                .map(crate::chat::render_chapter);
            (
                crate::chat::render_map(&state.session.map, &reviewed),
                active,
            )
        });
        crate::chat::ChatContext {
            head_moved: self.chat.head_moved.clone(),
            map,
            current_chapter,
            current_hunk,
            pull_request: self.remote_review.as_ref().map(|session| {
                format!(
                    "PR #{} · {}\n{}",
                    session.context.number, session.context.title, session.context.body
                )
            }),
            ticket: self.linear.as_ref().map(|screen| {
                format!(
                    "{} · {}\n{}",
                    screen.ticket.identifier, screen.ticket.title, screen.ticket.description
                )
            }),
            file,
        }
    }

    /// Drains finished chat turns. Mirrors `poll_ask`, including the bounded per-frame drain.
    fn poll_chat(&mut self) -> bool {
        let mut changed = false;
        for _ in 0..8 {
            let Some(update) = self.chat.runtime.try_recv() else {
                break;
            };
            let (id, state) = match update {
                AskUpdate::Answered { id, body } => (id, crate::chat::ChatState::Answered(body)),
                AskUpdate::Failed { id, message } => (id, crate::chat::ChatState::Failed(message)),
            };
            if let Some(index) = self.chat.jobs.remove(&id)
                && let Some(turn) = self.chat.turns.get_mut(index)
            {
                turn.state = state;
                changed = true;
            }
        }
        self.chat.runtime.reap();
        if changed {
            self.chat_dirty = true;
            self.persist_chat();
        }
        changed
    }

    fn toggle_review_map(&mut self, viewport: Viewport) {
        if self.screen == AppScreen::ReviewMap {
            self.show_review_screen();
            return;
        }
        if self.review_map.is_none() {
            self.toast = Some("Review Map is unavailable for this input".into());
            return;
        }
        let selected = self
            .review_controller
            .snapshot(viewport)
            .selected_file_id
            .clone();
        if let Some(file_id) = selected
            && self.review_controller.is_file_reviewed(&file_id)
            && let Some(path) = self
                .review_controller
                .files()
                .iter()
                .find(|file| file.id == file_id)
                .map(|file| file.path.clone())
        {
            self.sync_map_reviewed(&path, true);
        }
        self.set_screen(AppScreen::ReviewMap);
        self.clear_review_selection();
    }

    fn show_review_screen(&mut self) {
        self.set_screen(AppScreen::Review);
    }

    fn sync_map_reviewed(&mut self, path: &str, reviewed: bool) {
        if let Some(controller) = self.review_map.as_mut() {
            if reviewed {
                controller.mark_reviewed(path);
            } else {
                controller.mark_unreviewed(path);
            }
        }
    }

    fn apply_review_effect(&mut self, effect: ReviewEffect, viewport: Viewport) {
        match effect {
            ReviewEffect::FileViewedChanged { path, viewed } => {
                self.sync_map_reviewed(&path, viewed);
                self.save_viewed();
            }
            ReviewEffect::FocusFilter => self.input_mode = InputMode::Filter,
            ReviewEffect::OpenHelp => self.input_mode = InputMode::Help,
            ReviewEffect::OpenThemeSelector => {
                self.theme_selection = Some(ThemeSelection::new(
                    self.theme_registry.selector_items(),
                    &self.active_theme_id,
                ));
                self.input_mode = InputMode::Theme;
            }
            ReviewEffect::StartAsk => self.start_ask(viewport),
            ReviewEffect::StartNote => {
                if self.remote_review.is_some() {
                    match self
                        .review_controller
                        .begin_remote_human_note(self.review_selection, viewport)
                    {
                        Ok(Some(_)) => {
                            self.comment_buf.clear();
                            self.input_mode = InputMode::Note;
                        }
                        Ok(None) => {}
                        Err(error) => self.show_remote_message(
                            "Cannot publish this selection",
                            &error.to_string(),
                            RemoteReturnState::Review,
                        ),
                    }
                } else if self
                    .review_controller
                    .begin_human_note(self.review_selection, viewport)
                    .is_some()
                {
                    self.comment_buf.clear();
                    self.input_mode = InputMode::Note;
                }
            }
            ReviewEffect::EditFile { path, line } => {
                if self.remote_review.is_some() {
                    self.show_remote_message(
                        "Unavailable for pull request",
                        "The local checkout may not match this pull request snapshot.",
                        RemoteReturnState::Review,
                    );
                } else {
                    self.editor_request = Some((path, line));
                }
            }
            ReviewEffect::Reload => {
                if let Some(number) = self
                    .remote_review
                    .as_ref()
                    .map(|session| session.context.number)
                {
                    self.show_remote_message(
                        "Frozen pull request snapshot",
                        &format!(
                            "Pull request snapshots cannot reload. Reopen `ramo pr {number}`."
                        ),
                        RemoteReturnState::Review,
                    );
                } else {
                    self.reload_requested = true;
                }
            }
            ReviewEffect::Quit => self.request_quit(viewport),
            ReviewEffect::None | ReviewEffect::Redraw => {}
        }
    }

    fn start_lsp_query(&mut self, query: LspQuery, viewport: Viewport) {
        if self.lsp.is_none() {
            self.show_lsp_message(
                "Language server unavailable",
                "This review has no source tree on disk for a language server.",
            );
            return;
        }
        if let Some((_, pending)) = self.lsp_pending {
            self.toast = Some(format!("LSP: still waiting for {}…", pending.label()));
            return;
        }
        let cursor = match self.review_controller.head_cursor(viewport) {
            Ok(cursor) => cursor,
            Err(refusal) => {
                self.toast = Some(refusal.message(query.label()));
                return;
            }
        };
        let label = format!("LSP: {} {}:{}…", query.label(), cursor.path, cursor.line);
        if let Some(service) = self.lsp.as_mut() {
            let id = service.submit(query, cursor);
            self.lsp_pending = Some((id, query));
            self.toast = Some(label);
        }
    }

    /// The query currently in flight, for tests and the session snapshot.
    pub fn pending_lsp_query(&self) -> Option<LspQuery> {
        self.lsp_pending.map(|(_, query)| query)
    }

    pub fn hover_text(&self) -> Option<&str> {
        self.hover.as_ref().map(|hover| hover.text.as_str())
    }

    pub fn reference_entries(&self) -> Option<&[(String, String)]> {
        self.references.as_ref().map(|list| list.entries.as_slice())
    }

    pub fn lsp_message(&self) -> Option<&(String, String)> {
        self.lsp_message.as_ref()
    }

    /// Applies language-server results. Public so tests can drive the loop without a terminal.
    pub fn poll_lsp(&mut self, viewport: Viewport) -> bool {
        let Some(service) = self.lsp.as_mut() else {
            return false;
        };
        let events = service.poll();
        let worker_gone = !service.is_running();
        let mut changed = !events.is_empty();
        for event in events {
            self.apply_lsp_event(event, viewport);
        }
        if worker_gone && let Some((id, _)) = self.lsp_pending {
            self.apply_lsp_event(
                LspEvent::Failed {
                    id,
                    message: "The language server worker stopped unexpectedly.".into(),
                },
                viewport,
            );
            changed = true;
        }
        changed
    }

    fn apply_lsp_event(&mut self, event: LspEvent, viewport: Viewport) {
        let pending = self.lsp_pending.map(|(id, _)| id);
        let current = |id: u64| pending == Some(id);
        match event {
            LspEvent::Status(text) => {
                if pending.is_some() {
                    self.toast = Some(text);
                }
            }
            LspEvent::Hover { id, text } if current(id) => {
                self.lsp_pending = None;
                self.toast = None;
                if self.can_show_lsp_result() {
                    self.hover = Some(HoverState { text, scroll: 0 });
                    self.input_mode = InputMode::Hover;
                }
            }
            LspEvent::Locations {
                id,
                query,
                locations,
            } if current(id) => {
                self.lsp_pending = None;
                self.toast = None;
                if !self.can_show_lsp_result() {
                    return;
                }
                if locations.len() == 1 {
                    self.open_location(&locations[0], viewport);
                } else {
                    let title = match query {
                        LspQuery::References => "References",
                        LspQuery::Definition | LspQuery::Hover => "Definitions",
                    };
                    self.references = Some(ReferenceList::new(title, locations));
                    self.input_mode = InputMode::References;
                }
            }
            LspEvent::Empty { id, message } if current(id) => {
                self.lsp_pending = None;
                self.toast = Some(message);
            }
            LspEvent::Failed { id, message } if current(id) => {
                self.lsp_pending = None;
                if self.can_show_lsp_result() {
                    self.toast = None;
                    self.show_lsp_message("Language server", &message);
                } else {
                    self.toast = Some(message);
                }
            }
            LspEvent::Hover { .. }
            | LspEvent::Locations { .. }
            | LspEvent::Empty { .. }
            | LspEvent::Failed { .. } => {}
        }
    }

    /// A result arriving while the reviewer types a note or reads another screen is dropped
    /// rather than stealing focus.
    fn can_show_lsp_result(&self) -> bool {
        self.screen == AppScreen::Review && self.input_mode == InputMode::Normal
    }

    fn show_lsp_message(&mut self, title: &str, body: &str) {
        self.lsp_message = Some((title.to_owned(), body.to_owned()));
        self.input_mode = InputMode::Message;
    }

    /// Jumps to a location that is a row of the diff, otherwise opens it in `$EDITOR`.
    fn open_location(&mut self, location: &LspLocation, viewport: Viewport) {
        if let Some(relative) = &location.relative
            && self
                .review_controller
                .select_head_line(relative, location.line, viewport)
        {
            self.clear_review_selection();
            self.toast = Some(format!("{relative}:{}", location.line));
            return;
        }
        self.editor_request = Some((
            location.path.to_string_lossy().into_owned(),
            Some(location.line),
        ));
    }

    fn clear_review_selection(&mut self) {
        self.review_keyboard_anchor = None;
        self.review_selection = None;
    }

    fn current_view_preferences(&self) -> ViewPreferences {
        let review = self.review_controller.view_preferences();
        ViewPreferences {
            mode: review.layout,
            theme: self.active_theme_id.clone(),
            show_sidebar: review.show_sidebar,
            line_numbers: review.line_numbers,
            wrap_lines: review.wrap_lines,
            hunk_headers: review.hunk_headers,
            agent_notes: review.agent_notes,
            transparent_background: self.transparent_background,
            prompt_save_view_preferences: self
                .initial_view_preferences
                .prompt_save_view_preferences,
        }
    }

    fn request_quit(&mut self, _viewport: Viewport) {
        if self
            .remote_review
            .as_ref()
            .is_some_and(|session| session.outcome.is_none())
        {
            self.input_mode = InputMode::PublishPrompt;
            return;
        }
        self.request_local_quit();
    }

    fn request_local_quit(&mut self) {
        let changes = ViewPreferenceChanges::between(
            &self.initial_view_preferences,
            &self.current_view_preferences(),
        );
        if self.pager_mode
            || self.preference_path.is_none()
            || !self.initial_view_preferences.prompt_save_view_preferences
            || changes.is_empty()
        {
            self.should_quit = true;
        } else {
            self.input_mode = InputMode::SavePrompt;
        }
    }

    fn confirm_remote_publish(&mut self) {
        let count = self.review_controller.human_notes().len();
        let configured = self.review_message.clone();
        if let Some(session) = &mut self.remote_review {
            if !session.overall_body_edited {
                session.overall_body = configured.unwrap_or_else(|| default_overall_body(count));
            }
            self.input_mode = InputMode::VerdictPrompt;
        }
    }

    fn submit_remote_review(&mut self, verdict: ReviewVerdict, _viewport: Viewport) {
        let Some(session) = self.remote_review.as_ref() else {
            return;
        };
        if session.context.is_self_authored() && verdict != ReviewVerdict::Comment {
            self.show_remote_message(
                "Comment only",
                "GitHub does not allow approving or requesting changes on your own pull request.",
                RemoteReturnState::Verdict,
            );
            return;
        }
        let mut comments = Vec::with_capacity(self.review_controller.human_notes().len());
        for note in self.review_controller.human_notes() {
            let Some(target) = note.remote_target.clone() else {
                self.show_remote_message(
                    "Cannot publish review",
                    "A local note has no GitHub line target. Remove it or reopen the pull request.",
                    RemoteReturnState::Verdict,
                );
                return;
            };
            comments.push(RemoteReviewComment {
                target,
                body: note.body.clone(),
            });
        }
        let context = session.context.clone();
        let request = RemoteReviewRequest {
            commit_id: context.captured_revision.clone(),
            body: session.overall_body.clone(),
            verdict,
            comments,
        };
        let current_revision = {
            let session = self.remote_review.as_mut().expect("checked above");
            session.service.current_revision(&context)
        };
        let current_revision = match current_revision {
            Ok(revision) => revision,
            Err(error) => {
                self.show_remote_message(
                    "GitHub review failed",
                    &error.to_string(),
                    RemoteReturnState::Verdict,
                );
                return;
            }
        };
        if current_revision != context.captured_revision {
            self.show_remote_message(
                "Pull request changed",
                &format!(
                    "PR #{} changed while you were reviewing it. Reopen `ramo pr {}` before publishing.",
                    context.number, context.number
                ),
                RemoteReturnState::Verdict,
            );
            return;
        }
        let submit = {
            let session = self.remote_review.as_mut().expect("checked above");
            session.service.submit_review(&context, &request)
        };
        if let Err(error) = submit {
            self.show_remote_message(
                "GitHub review failed",
                &error.to_string(),
                RemoteReturnState::Verdict,
            );
            return;
        }
        if let Some(session) = &mut self.remote_review {
            session.outcome = Some(RemoteReviewOutcome::Published);
        }
        self.input_mode = InputMode::Normal;
        self.request_local_quit();
    }

    fn show_remote_message(&mut self, title: &str, body: &str, return_to: RemoteReturnState) {
        if let Some(session) = &mut self.remote_review {
            session.message_title = title.to_owned();
            session.message_body = body.to_owned();
            session.message_return = return_to;
            self.input_mode = InputMode::Message;
        }
    }

    fn finish_context_toggle(&mut self, result: Result<bool, SourceFailure>) {
        match result {
            Ok(_) => self.toast = None,
            Err(failure) if self.remote_review.is_some() => self.show_remote_message(
                "Could not expand pull request context",
                &failure.to_string(),
                RemoteReturnState::Review,
            ),
            Err(failure) => self.toast = Some(failure.to_string()),
        }
    }

    fn dismiss_remote_message(&mut self) {
        if self.lsp_message.take().is_some() {
            self.input_mode = InputMode::Normal;
            return;
        }
        self.input_mode = self
            .remote_review
            .as_ref()
            .map_or(InputMode::Normal, |session| match session.message_return {
                RemoteReturnState::Review => InputMode::Normal,
                RemoteReturnState::Verdict => InputMode::VerdictPrompt,
            });
    }

    fn save_and_quit(&mut self, current: ViewPreferences) {
        let Some(path) = self.preference_path.as_deref() else {
            self.should_quit = true;
            self.input_mode = InputMode::Normal;
            return;
        };
        let changes = ViewPreferenceChanges::between(&self.initial_view_preferences, &current);
        match save_view_preferences(path, &changes) {
            Ok(()) => {
                self.should_quit = true;
                self.input_mode = InputMode::Normal;
            }
            Err(error) => {
                self.should_quit = false;
                self.input_mode = InputMode::SavePrompt;
                self.toast = Some(error.to_string());
            }
        }
    }

    fn start_ask(&mut self, viewport: Viewport) {
        if !self.ask_settings.enabled {
            self.toast = Some(
                "Ask AI is off; set ask_enabled = true in your ramo config (it sends the selected \
                 diff hunk to a remote provider)"
                    .into(),
            );
            return;
        }
        match self
            .review_controller
            .begin_ask(self.review_selection, viewport)
        {
            AskStart::Started(_) => {
                self.comment_buf.clear();
                self.input_mode = InputMode::Ask;
            }
            AskStart::ThreadPending => {
                self.toast = Some("Wait for the current answer before asking a follow-up".into());
            }
            AskStart::Unavailable => {}
        }
    }

    /// Hands the committed question to a worker thread; the answer arrives via `poll_ask`.
    fn dispatch_ask(&mut self, note: crate::notes::AskNote, viewport: Viewport) {
        // Collected before the file borrow so the thread's own pending turn is excluded.
        let history = self.review_controller.ask_thread_history(&note.thread_id);
        let Some(file) = self
            .review_controller
            .files()
            .iter()
            .find(|file| file.id == note.target.file_id)
        else {
            return;
        };
        let request = AskRequest {
            provider: self.ask_settings.provider.clone(),
            model: self.ask_settings.model.clone(),
            thinking: self.ask_settings.thinking.clone(),
            timeout: self.ask_settings.timeout,
            prompt: crate::ask::compose_prompt(file, &note.target, &note.question, &history),
            system_prompt: crate::ask::SYSTEM_PROMPT.to_owned(),
            // Ask's guarantee: nothing executes and no transcript is stored.
            tools: crate::ask::PiTools::None,
            session: crate::ask::PiSession::Ephemeral,
            env: Vec::new(),
            // `--no-tools` alone still connects MCP servers and loads discovered extensions,
            // either of which would see the hunk.
            no_mcp: true,
            no_extensions: true,
        };
        let job = (self.ask_runner)(request);
        match self.ask_runtime.start(job) {
            Ok(id) => {
                self.ask_jobs.insert(id, note.id);
                self.toast = Some("Asking AI…".into());
            }
            Err(busy) => {
                // Anchor the refusal on the card; a toast alone would vanish on the next key.
                self.review_controller.resolve_ask(
                    &note.id,
                    crate::notes::AskNoteState::Failed(busy.to_string()),
                    viewport,
                );
            }
        }
    }

    fn poll_ask(&mut self, viewport: Viewport) -> bool {
        let mut changed = false;
        for _ in 0..8 {
            let Some(update) = self.ask_runtime.try_recv() else {
                break;
            };
            let (id, state, toast) = match update {
                AskUpdate::Answered { id, body } => (
                    id,
                    crate::notes::AskNoteState::Answered(body),
                    "AI answer ready".to_owned(),
                ),
                AskUpdate::Failed { id, message } => (
                    id,
                    crate::notes::AskNoteState::Failed(message.clone()),
                    message,
                ),
            };
            if let Some(note_id) = self.ask_jobs.remove(&id) {
                self.review_controller
                    .resolve_ask(&note_id, state, viewport);
                self.ask_unseen.push_back(note_id);
                self.toast = Some(format!("{toast} — press o"));
                changed = true;
            }
        }
        // A reload can drop the anchored note; never offer a jump to a card that is gone.
        let live = self
            .review_controller
            .ask_notes()
            .iter()
            .map(|note| note.id.clone())
            .collect::<HashSet<_>>();
        self.ask_unseen.retain(|id| live.contains(id));
        self.ask_runtime.reap();
        changed
    }

    fn jump_to_ask_answer(&mut self, viewport: Viewport) {
        let Some(id) = self.ask_unseen.pop_front() else {
            self.toast = Some("No AI answer is waiting".into());
            return;
        };
        let effect = self
            .review_controller
            .apply(ReviewAction::SelectNote(id), viewport);
        self.apply_review_effect(effect, viewport);
        if !self.ask_unseen.is_empty() {
            self.toast = Some(format!(
                "{} more AI answers — press o again",
                self.ask_unseen.len()
            ));
        }
    }

    fn persist_theme_choice(&mut self) {
        if self.pager_mode || self.active_theme_id == self.initial_view_preferences.theme {
            return;
        }
        let Some(path) = self.preference_path.as_deref() else {
            return;
        };
        let changes = ViewPreferenceChanges {
            theme: Some(self.active_theme_id.clone()),
            ..Default::default()
        };
        match save_view_preferences(path, &changes) {
            Ok(()) => self.initial_view_preferences.theme = self.active_theme_id.clone(),
            Err(error) => self.toast = Some(error.to_string()),
        }
    }

    /// Applies one edit to whichever buffer the current mode owns, then pushes the whole string
    /// back to the controller when the text actually changed. Pure caret motions skip the sync —
    /// every key already forces a redraw, so the caret moves without re-filtering or re-wrapping.
    fn edit_focused_buffer(
        &mut self,
        viewport: Viewport,
        edit: impl FnOnce(&mut TextInput) -> bool,
    ) {
        match self.input_mode {
            InputMode::Filter => {
                if edit(&mut self.filter_buffer) {
                    let filter = self.filter_buffer.value().to_owned();
                    if self.screen == AppScreen::ReviewMap {
                        if let Some(controller) = self.review_map.as_mut() {
                            controller.apply(ReviewMapAction::SetFilter(filter));
                        }
                    } else {
                        self.review_controller
                            .apply(ReviewAction::SetFilter(filter), viewport);
                    }
                }
            }
            InputMode::Note => {
                if edit(&mut self.comment_buf) {
                    let body = self.comment_buf.value().to_owned();
                    self.review_controller
                        .update_human_note_draft(&body, viewport);
                }
                self.review_controller
                    .set_draft_caret(self.comment_buf.caret(), viewport);
            }
            InputMode::Ask => {
                if edit(&mut self.comment_buf) {
                    let question = self.comment_buf.value().to_owned();
                    self.review_controller.update_ask_draft(&question, viewport);
                }
                self.review_controller
                    .set_draft_caret(self.comment_buf.caret(), viewport);
            }
            InputMode::OverallComment => {
                edit(&mut self.comment_buf);
            }
            InputMode::Chat => {
                edit(&mut self.chat.draft);
            }
            _ => {}
        }
    }

    fn cancel_input(&mut self, viewport: Viewport) {
        match self.input_mode {
            InputMode::Filter if !self.filter_buffer.is_empty() => {
                self.filter_buffer.clear();
                if self.screen == AppScreen::ReviewMap {
                    if let Some(controller) = self.review_map.as_mut() {
                        controller.apply(ReviewMapAction::SetFilter(String::new()));
                    }
                } else {
                    self.review_controller
                        .apply(ReviewAction::SetFilter(String::new()), viewport);
                }
                self.input_mode = self.base_input_mode();
            }
            InputMode::Theme => {
                if let Some(selection) = &self.theme_selection {
                    self.review_theme = self.theme_registry.resolve(
                        selection.cancel_id(),
                        None,
                        self.transparent_background,
                    );
                }
                self.theme_selection = None;
                self.input_mode = self.base_input_mode();
            }
            InputMode::Note => {
                self.review_controller.cancel_human_note_draft(viewport);
                self.comment_buf.clear();
                self.input_mode = InputMode::Normal;
                self.clear_review_selection();
            }
            InputMode::Ask => {
                self.review_controller.cancel_ask_draft(viewport);
                self.comment_buf.clear();
                self.input_mode = InputMode::Normal;
                self.clear_review_selection();
            }
            InputMode::Help | InputMode::AgentSkill | InputMode::Filter | InputMode::SavePrompt => {
                self.input_mode = self.base_input_mode();
            }
            InputMode::PublishPrompt | InputMode::VerdictPrompt => {
                self.input_mode = InputMode::Normal;
            }
            InputMode::OverallComment => {
                if let Some(session) = &mut self.remote_review
                    && let Some(original) = session.overall_edit_original.take()
                {
                    session.overall_body = original;
                }
                self.comment_buf.clear();
                self.input_mode = InputMode::VerdictPrompt;
            }
            InputMode::Message => self.dismiss_remote_message(),
            InputMode::Hover => {
                self.hover = None;
                self.input_mode = InputMode::Normal;
            }
            InputMode::References => {
                self.references = None;
                self.input_mode = InputMode::Normal;
            }
            InputMode::Normal => {
                self.review_keyboard_anchor = None;
                self.review_selection = None;
            }
            InputMode::ReviewMap => self.show_review_screen(),
            InputMode::PrDescription => self.toggle_pr_description(viewport),
            InputMode::LinearTicket => self.toggle_linear_ticket(viewport),
            InputMode::Chat => self.toggle_chat(),
        }
    }

    fn base_input_mode(&self) -> InputMode {
        self.screen.input_mode()
    }

    /// The only writer of `screen` and `input_mode`, so the two can never drift apart.
    fn set_screen(&mut self, screen: AppScreen) {
        if screen != self.screen {
            self.filter_buffer.clear();
        }
        self.screen = screen;
        self.input_mode = screen.input_mode();
    }

    fn confirm_input(&mut self, viewport: Viewport) {
        if self.input_mode == InputMode::Chat {
            self.send_chat_turn(viewport);
            return;
        }
        match self.input_mode {
            InputMode::Theme => {
                if let Some(selection) = &self.theme_selection {
                    self.active_theme_id = selection.confirm_id().to_owned();
                }
                self.theme_selection = None;
                self.input_mode = self.base_input_mode();
                self.persist_theme_choice();
            }
            InputMode::Note => {
                self.review_controller
                    .update_human_note_draft(self.comment_buf.value(), viewport);
                self.review_controller.save_human_note_draft(viewport);
                self.comment_buf.clear();
                self.input_mode = InputMode::Normal;
                self.clear_review_selection();
            }
            InputMode::Ask => {
                self.review_controller
                    .update_ask_draft(self.comment_buf.value(), viewport);
                if let Some(note) = self.review_controller.commit_ask_draft(viewport) {
                    self.dispatch_ask(note, viewport);
                }
                self.comment_buf.clear();
                self.input_mode = InputMode::Normal;
                self.clear_review_selection();
            }
            InputMode::SavePrompt => {
                self.save_and_quit(self.current_view_preferences());
            }
            InputMode::References => {
                let chosen = self
                    .references
                    .take()
                    .and_then(|list| list.locations.into_iter().nth(list.selected));
                self.input_mode = InputMode::Normal;
                if let Some(location) = chosen {
                    self.open_location(&location, viewport);
                }
            }
            _ => {}
        }
    }

    fn handle_nav_key(&mut self, key: KeyEvent, viewport_height: usize) {
        let half_page = viewport_height / 2;
        self.toast = None;

        if !self.pending_keys.is_empty() {
            if let KeyCode::Char(c) = key.code {
                let first = self.pending_keys[0];
                self.pending_keys.clear();
                match (first, c) {
                    ('g', 'g') => self.cursor = 0,
                    ('y', 'y') => self.perform_yank(self.cursor, self.cursor),
                    _ => {}
                }
            } else {
                self.pending_keys.clear();
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('j') | KeyCode::Down => {
                let last = self.flat_lines.len().saturating_sub(1);
                self.cursor = self
                    .next_interesting_line(self.cursor, true)
                    .unwrap_or_else(|| (self.cursor + 1).min(last));
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.cursor = self
                    .next_interesting_line(self.cursor, false)
                    .unwrap_or_else(|| self.cursor.saturating_sub(1));
            }
            KeyCode::Char('h') => {
                self.focus_side = Side::Left;
                self.snap_cursor_to_visible_line();
            }
            KeyCode::Char('l') => {
                self.focus_side = Side::Right;
                self.snap_cursor_to_visible_line();
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor =
                    (self.cursor + half_page).min(self.flat_lines.len().saturating_sub(1));
                self.center_scroll(viewport_height);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor = self.cursor.saturating_sub(half_page);
                self.center_scroll(viewport_height);
            }
            KeyCode::Char('G') => {
                self.cursor = self.flat_lines.len().saturating_sub(1);
            }
            KeyCode::Char('L') if matches!(self.mode, Mode::Normal) => {
                self.jump_next_file();
                self.center_scroll(viewport_height);
            }
            KeyCode::Char('H') if matches!(self.mode, Mode::Normal) => {
                self.jump_prev_file();
                self.center_scroll(viewport_height);
            }
            KeyCode::Char('e') if matches!(self.mode, Mode::Normal) => {
                self.show_file_list = !self.show_file_list;
            }
            KeyCode::Char('F') if matches!(self.mode, Mode::Normal) => {
                self.focus_mode = !self.focus_mode;
                if self.focus_mode {
                    self.snap_cursor_to_visible_line();
                }
            }
            KeyCode::Char('g') => {
                self.pending_keys.push('g');
            }
            KeyCode::Char(']') => self.jump_next_hunk(),
            KeyCode::Char('[') => self.jump_prev_hunk(),
            KeyCode::Char('V') if matches!(self.mode, Mode::Normal) => {
                self.mode = Mode::VisualLine {
                    anchor: self.cursor,
                };
            }
            KeyCode::Char('y') if matches!(self.mode, Mode::VisualLine { .. }) => {
                if let Some((start, end)) = self.selection_range() {
                    self.perform_yank(start, end);
                }
                self.mode = Mode::Normal;
            }
            KeyCode::Char('y') if matches!(self.mode, Mode::Normal) => {
                self.pending_keys.push('y');
            }
            KeyCode::Char('t') | KeyCode::Char('T')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                    && matches!(self.mode, Mode::Normal) =>
            {
                self.tmux_last_target = None;
                let text = self.yank_text(self.cursor, self.cursor);
                self.request_tmux_send(text, TmuxSendCompletion::Review);
            }
            KeyCode::Char('t')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(self.mode, Mode::Normal) =>
            {
                let text = self.yank_text(self.cursor, self.cursor);
                self.request_tmux_send(text, TmuxSendCompletion::Review);
            }
            KeyCode::Char('t')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(self.mode, Mode::VisualLine { .. }) =>
            {
                if let Some((start, end)) = self.selection_range() {
                    let text = self.yank_text(start, end);
                    self.request_tmux_send(text, TmuxSendCompletion::Review);
                }
            }
            KeyCode::Char('c') if matches!(self.mode, Mode::Normal | Mode::VisualLine { .. }) => {
                let range = if matches!(self.mode, Mode::VisualLine { .. }) {
                    self.selection_range().unwrap_or((self.cursor, self.cursor))
                } else {
                    (self.cursor, self.cursor)
                };

                // Check if an existing annotation covers this range
                // Only edit if the selection exactly matches an existing annotation
                let existing = self
                    .annotations
                    .iter()
                    .position(|ann| ann.flat_start == range.0 && ann.flat_end == range.1);
                if let Some(idx) = existing {
                    self.comment_buf = TextInput::with_value(self.annotations[idx].comment.clone());
                    self.comment_selection = Some((
                        self.annotations[idx].flat_start,
                        self.annotations[idx].flat_end,
                    ));
                    self.editing_annotation = Some(idx);
                } else {
                    self.comment_buf.clear();
                    self.comment_selection = Some(range);
                    self.editing_annotation = None;
                }
                self.mode = Mode::CommentInsert;
            }
            KeyCode::Char('E') if matches!(self.mode, Mode::Normal) => {
                self.show_comments = !self.show_comments;
            }
            KeyCode::Esc => self.mode = Mode::Normal,
            KeyCode::Char('/') if matches!(self.mode, Mode::Normal) => {
                self.mode = Mode::Command;
                self.search_query.clear();
            }
            KeyCode::Char('n') if matches!(self.mode, Mode::Normal) => {
                self.jump_next_search_match();
                self.center_scroll(viewport_height);
            }
            KeyCode::Char('N') if matches!(self.mode, Mode::Normal) => {
                self.jump_prev_search_match();
                self.center_scroll(viewport_height);
            }
            KeyCode::Tab => {
                self.layout = match self.layout {
                    ViewLayout::SideBySide => ViewLayout::Unified,
                    ViewLayout::Unified => ViewLayout::SideBySide,
                };
            }
            _ => {}
        }
        self.clamp_cursor();
    }

    fn handle_comment_insert_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                if self.comment_buf.is_empty() {
                    self.mode = Mode::Normal;
                } else {
                    self.mode = Mode::CommentNormal;
                }
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let text = self.build_comment_context();
                self.request_tmux_send(text, TmuxSendCompletion::SaveLegacyAnnotation);
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.comment_buf.insert('\n');
            }
            KeyCode::Enter => {
                self.submit_comment();
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                self.comment_buf.backspace();
            }
            KeyCode::Char(c) => self.comment_buf.insert(c),
            _ => {}
        }
    }

    fn handle_comment_normal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.comment_buf.clear();
                self.mode = Mode::Normal;
            }
            KeyCode::Char('a') | KeyCode::Char('i') => {
                self.mode = Mode::CommentInsert;
            }
            KeyCode::Enter | KeyCode::Char('c') => {
                self.submit_comment();
                self.mode = Mode::Normal;
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.search_query.clear();
            }
            KeyCode::Enter => {
                self.build_search_matches();
                self.jump_next_search_match();
                self.mode = Mode::Normal;
            }
            KeyCode::Backspace => {
                self.search_query.pop();
            }
            KeyCode::Char(c) => self.search_query.push(c),
            _ => {}
        }
    }

    fn submit_comment(&mut self) {
        if self.comment_buf.value().trim().is_empty() {
            // If editing and user cleared the comment, delete the annotation
            if let Some(idx) = self.editing_annotation.take()
                && idx < self.annotations.len()
            {
                self.annotations.remove(idx);
            }
            self.comment_buf.clear();
            return;
        }

        // If editing an existing annotation, update in place
        if let Some(idx) = self.editing_annotation.take()
            && idx < self.annotations.len()
        {
            self.annotations[idx].comment = self.comment_buf.value().to_owned();
            self.comment_buf.clear();
            return;
        }

        let (start, end) = match self.comment_selection.take() {
            Some(range) => range,
            None => (self.cursor, self.cursor),
        };

        let start_fl = match self.flat_lines.get(start) {
            Some(fl) => *fl,
            None => return,
        };
        let file = match self.files.get(start_fl.file_idx) {
            Some(f) => f.path.clone(),
            None => return,
        };

        let clamped_end = (start..=end)
            .rev()
            .find(|&i| {
                self.flat_lines
                    .get(i)
                    .is_some_and(|fl| fl.file_idx == start_fl.file_idx)
            })
            .unwrap_or(start);

        let mut context_lines = Vec::new();
        let mut old_lines: Vec<u32> = Vec::new();
        let mut new_lines: Vec<u32> = Vec::new();

        for i in start..=clamped_end {
            if let Some(line) = self.get_line(i) {
                if let Some(n) = line.old_lineno {
                    old_lines.push(n);
                }
                if let Some(n) = line.new_lineno {
                    new_lines.push(n);
                }
                context_lines.push(format!("{}{}", line.kind.prefix(), line.content));
            }
        }

        self.annotations.push(Annotation {
            file,
            flat_start: start,
            flat_end: clamped_end,
            display_range: build_display_range(&old_lines, &new_lines),
            diff_context: context_lines.join("\n"),
            comment: self.comment_buf.value().to_owned(),
        });

        self.comment_buf.clear();
    }

    fn build_search_matches(&mut self) {
        self.search_matches.clear();
        if self.search_query.is_empty() {
            return;
        }
        let query = self.search_query.to_lowercase();
        for (i, fl) in self.flat_lines.iter().enumerate() {
            if let Some(content) = self
                .files
                .get(fl.file_idx)
                .and_then(|f| f.hunks.get(fl.hunk_idx))
                .and_then(|h| h.lines.get(fl.line_idx))
                .map(|l| &l.content)
                && content.to_lowercase().contains(&query)
            {
                self.search_matches.push(i);
            }
        }
    }

    fn jump_next_search_match(&mut self) {
        if self.search_matches.is_empty() {
            return;
        }
        let pos = self.search_matches.partition_point(|&m| m <= self.cursor);
        let idx = if pos < self.search_matches.len() {
            pos
        } else {
            0
        };
        self.cursor = self.search_matches[idx];
    }

    fn jump_prev_search_match(&mut self) {
        if self.search_matches.is_empty() {
            return;
        }
        let pos = self.search_matches.partition_point(|&m| m < self.cursor);
        let idx = if pos > 0 {
            pos - 1
        } else {
            self.search_matches.len() - 1
        };
        self.cursor = self.search_matches[idx];
    }

    fn jump_next_hunk(&mut self) {
        if let Some(current) = self.flat_lines.get(self.cursor) {
            let (cf, ch) = (current.file_idx, current.hunk_idx);
            for (i, fl) in self.flat_lines.iter().enumerate().skip(self.cursor + 1) {
                if fl.file_idx != cf || fl.hunk_idx != ch {
                    self.cursor = i;
                    return;
                }
            }
        }
    }

    fn jump_prev_hunk(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let Some(current) = self.flat_lines.get(self.cursor) else {
            return;
        };
        let (cf, ch) = (current.file_idx, current.hunk_idx);

        let mut prev_end = self.cursor - 1;
        while prev_end > 0 {
            let fl = &self.flat_lines[prev_end];
            if fl.file_idx != cf || fl.hunk_idx != ch {
                break;
            }
            prev_end -= 1;
        }
        let target = &self.flat_lines[prev_end];
        let (tf, th) = (target.file_idx, target.hunk_idx);
        let start = self.flat_lines[..=prev_end]
            .iter()
            .rposition(|fl| fl.file_idx != tf || fl.hunk_idx != th)
            .map(|i| i + 1)
            .unwrap_or(0);
        self.cursor = start;
    }

    fn jump_next_file(&mut self) {
        let pos = self.file_starts.partition_point(|&s| s <= self.cursor);
        if pos < self.file_starts.len() {
            self.cursor = self.file_starts[pos];
        }
    }

    fn jump_prev_file(&mut self) {
        let pos = self.file_starts.partition_point(|&s| s <= self.cursor);
        if pos >= 2 {
            self.cursor = self.file_starts[pos - 2];
        } else if pos == 1 {
            self.cursor = self.file_starts[0];
        }
    }

    // Build the text to copy when the user yanks a visual-line selection.
    // Called with an inclusive range `start..=end` of flat_line indices.
    //
    // TODO (design choice): pick what gets yanked.
    //   Option 1 — "what you see" (current default):
    //     Skip lines hidden on the current side (Additions when Left, Deletions when Right).
    //     Emit raw `content` (no +/- prefix). Best for pasting runnable code.
    //
    //   Option 2 — "diff text":
    //     Include every line with its prefix: `format!("{}{}", line.kind.prefix(), line.content)`.
    //     Paste-able into a .patch file or a Markdown diff code block.
    //
    //   Option 3 — "both sides":
    //     Yield old+new as two blocks separated by `---`. Niche but useful for comparisons.
    //
    // Swap bodies freely — the keybind handler just consumes the returned String.
    fn perform_yank(&mut self, start: usize, end: usize) {
        let text = self.yank_text(start, end);
        if text.is_empty() {
            self.toast = Some("nothing to yank".to_string());
            return;
        }
        let line_count = text.lines().count();
        self.toast = Some(match crate::clipboard::copy_to_clipboard(&text) {
            Ok(()) => format!(
                "yanked {} line{}",
                line_count,
                if line_count == 1 { "" } else { "s" }
            ),
            Err(e) => format!("yank failed: {e}"),
        });
    }

    fn request_tmux_send(&mut self, text: String, completion: TmuxSendCompletion) {
        if text.trim().is_empty() {
            self.toast = Some("nothing to send".to_string());
            return;
        }
        if !crate::tmux::in_tmux() {
            self.toast = Some("not in tmux".to_string());
            return;
        }

        self.tmux_pending_text = text;
        self.tmux_completion = completion;

        // Try direct-send to remembered target
        if let Some((target, mode)) = self.tmux_last_target.clone() {
            if crate::tmux::pane_exists(&target) {
                self.dispatch_tmux_send(&target, mode);
                return;
            }
            // Stale target: fall through to picker with a toast
            self.tmux_last_target = None;
            self.toast = Some("last target gone, pick again".to_string());
        }

        self.open_tmux_picker();
    }

    fn open_tmux_picker(&mut self) {
        let panes = match crate::tmux::list_panes() {
            Ok(p) => p,
            Err(e) => {
                self.toast = Some(format!("tmux list failed: {e}"));
                self.tmux_pending_text.clear();
                self.tmux_completion = TmuxSendCompletion::Review;
                return;
            }
        };
        if panes.is_empty() {
            self.toast = Some("no other panes".to_string());
            self.tmux_pending_text.clear();
            self.tmux_completion = TmuxSendCompletion::Review;
            return;
        }
        self.tmux_panes = panes;
        self.tmux_cursor = 0;
        if matches!(
            self.tmux_completion,
            TmuxSendCompletion::SaveHumanNote { .. }
        ) {
            self.input_mode = InputMode::Normal;
        }
        self.mode = Mode::TmuxPanePick;
    }

    fn dispatch_tmux_send(&mut self, target: &str, mode: crate::tmux::PasteMode) {
        let text = std::mem::take(&mut self.tmux_pending_text);
        let completion = std::mem::replace(&mut self.tmux_completion, TmuxSendCompletion::Review);
        match crate::tmux::send_to_pane(target, &text, mode) {
            Ok(()) => {
                self.tmux_last_target = Some((target.to_string(), mode));
                let mode_label = match mode {
                    crate::tmux::PasteMode::Bracketed => "bracketed",
                    crate::tmux::PasteMode::Plain => "plain",
                };
                self.toast = Some(format!(
                    "sent {} byte{} to {} ({})",
                    text.len(),
                    if text.len() == 1 { "" } else { "s" },
                    target,
                    mode_label,
                ));
                match completion {
                    TmuxSendCompletion::Review => {}
                    TmuxSendCompletion::SaveLegacyAnnotation => self.submit_comment(),
                    TmuxSendCompletion::SaveHumanNote { viewport } => {
                        self.review_controller.save_human_note_draft(viewport);
                        self.comment_buf.clear();
                        self.input_mode = InputMode::Normal;
                        self.clear_review_selection();
                    }
                }
            }
            Err(e) => {
                self.toast = Some(format!("send failed: {e}"));
                if matches!(completion, TmuxSendCompletion::SaveHumanNote { .. }) {
                    self.input_mode = InputMode::Note;
                }
            }
        }
        self.tmux_panes.clear();
        self.tmux_cursor = 0;
        self.mode = Mode::Normal;
    }

    fn cancel_tmux_picker(&mut self) {
        let completion = std::mem::replace(&mut self.tmux_completion, TmuxSendCompletion::Review);
        self.tmux_panes.clear();
        self.tmux_cursor = 0;
        self.tmux_pending_text.clear();
        if matches!(completion, TmuxSendCompletion::SaveHumanNote { .. }) {
            self.input_mode = InputMode::Note;
        }
        self.mode = Mode::Normal;
    }

    fn handle_tmux_pick_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.cancel_tmux_picker(),
            KeyCode::Char('j') | KeyCode::Down => {
                if self.tmux_cursor + 1 < self.tmux_panes.len() {
                    self.tmux_cursor += 1;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.tmux_cursor = self.tmux_cursor.saturating_sub(1);
            }
            KeyCode::Char('g') => self.tmux_cursor = 0,
            KeyCode::Char('G') => {
                self.tmux_cursor = self.tmux_panes.len().saturating_sub(1);
            }
            KeyCode::Enter => {
                if let Some(pane) = self.tmux_panes.get(self.tmux_cursor).cloned() {
                    let mode = crate::tmux::paste_mode_for_command(&pane.current_command);
                    self.dispatch_tmux_send(&pane.id, mode);
                }
            }
            _ => {}
        }
    }

    // Build the text sent to tmux from CommentInsert: file:line header +
    // fenced code block of the selected lines + the user's comment.
    // Falls back to raw comment_buf if no selection range is available.
    fn build_comment_context(&self) -> String {
        let Some((start, end)) = self.comment_selection else {
            return self.comment_buf.value().to_owned();
        };
        let end = end.min(self.flat_lines.len().saturating_sub(1));
        let Some(start_fl) = self.flat_lines.get(start).copied() else {
            return self.comment_buf.value().to_owned();
        };
        let file_path = self
            .files
            .get(start_fl.file_idx)
            .map(|f| f.path.as_str())
            .unwrap_or("?");

        let is_left = self.focus_side == Side::Left;
        let mut min_line: Option<u32> = None;
        let mut max_line: Option<u32> = None;
        let mut code = String::new();

        for i in start..=end {
            let Some(line) = self.get_line(i) else {
                continue;
            };
            if self.line_hidden_on_side(line) {
                continue;
            }
            let lineno = if is_left {
                line.old_lineno
            } else {
                line.new_lineno
            };
            if let Some(n) = lineno {
                min_line = Some(min_line.map_or(n, |m| m.min(n)));
                max_line = Some(max_line.map_or(n, |m| m.max(n)));
            }
            code.push_str(&line.content);
            code.push('\n');
        }

        let range = match (min_line, max_line) {
            (Some(a), Some(b)) if a != b => format!(":{a}-{b}"),
            (Some(a), _) => format!(":{a}"),
            _ => String::new(),
        };

        let ext = std::path::Path::new(file_path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");

        format!(
            "`{}{}`:\n\n```{}\n{}```\n\n{}",
            file_path,
            range,
            ext,
            code,
            self.comment_buf.value(),
        )
    }

    fn yank_text(&self, start: usize, end: usize) -> String {
        let end = end.min(self.flat_lines.len().saturating_sub(1));
        let mut out = String::new();
        for i in start..=end {
            let Some(line) = self.get_line(i) else {
                continue;
            };
            if self.line_hidden_on_side(line) {
                continue;
            }
            out.push_str(&line.content);
            out.push('\n');
        }
        out
    }

    fn next_interesting_line(&self, from: usize, forward: bool) -> Option<usize> {
        let skippable = |i: usize| {
            self.get_line(i)
                .is_some_and(|l| l.content.trim().is_empty() || self.line_hidden_on_side(l))
        };
        if forward {
            (from + 1..self.flat_lines.len()).find(|&i| !skippable(i))
        } else {
            (0..from).rev().find(|&i| !skippable(i))
        }
    }

    fn snap_cursor_to_visible_line(&mut self) {
        if let Some(line) = self.get_line(self.cursor)
            && self.line_hidden_on_side(line)
        {
            let visible = |i: usize| {
                self.get_line(i)
                    .is_some_and(|l| !self.line_hidden_on_side(l))
            };
            let forward = (self.cursor + 1..self.flat_lines.len()).find(|&i| visible(i));
            let backward = (0..self.cursor).rev().find(|&i| visible(i));
            self.cursor = forward.or(backward).unwrap_or(self.cursor);
        }
    }

    fn center_scroll(&mut self, viewport_height: usize) {
        let half = viewport_height / 2;
        self.scroll_offset = self.cursor.saturating_sub(half);
    }
}

fn build_display_range(old_lines: &[u32], new_lines: &[u32]) -> String {
    let old_range = format_line_range(old_lines);
    let new_range = format_line_range(new_lines);

    match (old_range.as_deref(), new_range.as_deref()) {
        (Some(old), Some(new)) if old == new => old.to_string(),
        (Some(old), Some(new)) => format!("L{old}(old) L{new}(new)"),
        (Some(old), None) => format!("L{old}(old)"),
        (None, Some(new)) => format!("L{new}(new)"),
        (None, None) => String::new(),
    }
}

fn terminal_review_viewport(width: u16, height: u16) -> Viewport {
    Viewport {
        width,
        height: height.saturating_sub(2),
    }
}

fn translate_review_mouse(mut event: MouseEvent, terminal_height: u16) -> Option<MouseEvent> {
    let footer_row = terminal_height.saturating_sub(1);
    if event.row == 0 || event.row >= footer_row {
        return None;
    }
    event.row = event.row.saturating_sub(1);
    Some(event)
}

fn format_line_range(lines: &[u32]) -> Option<String> {
    let first = lines.first()?;
    let last = lines.last()?;
    if first == last {
        Some(format!("{first}"))
    } else {
        Some(format!("{first}-{last}"))
    }
}

fn build_flat_lines(files: &[DiffFile]) -> Vec<FlatLine> {
    let mut flat = Vec::new();
    for (fi, file) in files.iter().enumerate() {
        for (hi, hunk) in file.hunks.iter().enumerate() {
            for li in 0..hunk.lines.len() {
                flat.push(FlatLine {
                    file_idx: fi,
                    hunk_idx: hi,
                    line_idx: li,
                });
            }
        }
    }
    flat
}

fn build_file_starts(flat_lines: &[FlatLine]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut last_file = None;
    for (i, fl) in flat_lines.iter().enumerate() {
        if last_file != Some(fl.file_idx) {
            starts.push(i);
            last_file = Some(fl.file_idx);
        }
    }
    starts
}

/// Returns whether the text changed, so the caller knows if the controller needs re-syncing.
fn apply_text_edit(input: &mut TextInput, edit: TextEdit) -> bool {
    match edit {
        TextEdit::Home => {
            input.move_home();
            false
        }
        TextEdit::End => {
            input.move_end();
            false
        }
        TextEdit::Left => {
            input.move_left();
            false
        }
        TextEdit::Right => {
            input.move_right();
            false
        }
        TextEdit::WordLeft => {
            input.move_word_left();
            false
        }
        TextEdit::WordRight => {
            input.move_word_right();
            false
        }
        TextEdit::DeleteForward => input.delete_forward(),
        TextEdit::KillToStart => input.kill_to_start(),
        TextEdit::KillToEnd => input.kill_to_end(),
        TextEdit::DeleteWordBack => input.delete_word_back(),
    }
}

#[cfg(test)]
mod review_chrome_tests {
    use super::*;

    fn mouse(row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 4,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn terminal_viewport_reserves_header_and_footer_rows() {
        assert_eq!(
            terminal_review_viewport(100, 24),
            Viewport {
                width: 100,
                height: 22,
            }
        );
        assert_eq!(
            terminal_review_viewport(10, 1),
            Viewport {
                width: 10,
                height: 0,
            }
        );
    }

    #[test]
    fn screen_mouse_rows_translate_only_inside_review_content() {
        assert!(translate_review_mouse(mouse(0), 24).is_none());
        assert_eq!(translate_review_mouse(mouse(1), 24).unwrap().row, 0);
        assert_eq!(translate_review_mouse(mouse(22), 24).unwrap().row, 21);
        assert!(translate_review_mouse(mouse(23), 24).is_none());
    }
}
