use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use crate::annotations::{model::Annotation, output};
use crate::app::{App, AppScreen, RemoteReviewOutcome};
use crate::cli::{Action, Invocation, MapCommand};
use crate::config::{ConfigPaths, ConfigResolver, ResolvedConfig};
use crate::core::input::{ReviewInput, ReviewOutput};
use crate::diff::model::{DiffFile, FileChangeKind};
use crate::error::AppError;
use crate::input::{LoadContext, LoadOutcome, ReviewLoader};
use crate::pager::{page_plain_text, resolve_text_pager};
use crate::pi_extension;
use crate::pr_map::cache::MapCache;
use crate::pr_map::runner::{CliModelRunner, PiModel};
use crate::process::command::SystemCommandExecutor;
use crate::remote_review::RemoteReviewPublisher;
use crate::review::{ContextSourceLoader, NativeContextSourceLoader};
use crate::terminal::TerminalSession;
use crate::ui::review::ReviewHeading;
use crate::vcs::SystemCommandRunner;
use crate::watch::WatchRuntime;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupAction {
    Print,
    Review,
    InstallPi,
    UninstallPi,
    Markup,
    Session,
    Daemon,
    Skill,
}

pub fn resolve_action(action: &Action) -> StartupAction {
    match action {
        Action::Print(_) => StartupAction::Print,
        Action::Review(_) | Action::Map(_) => StartupAction::Review,
        Action::InstallPi => StartupAction::InstallPi,
        Action::UninstallPi => StartupAction::UninstallPi,
        Action::MarkupRender(_) | Action::MarkupGuide => StartupAction::Markup,
        Action::Session(_) => StartupAction::Session,
        Action::DaemonServe => StartupAction::Daemon,
        Action::SkillPath => StartupAction::Skill,
    }
}

pub fn stdin_needs_tty_replacement(stdin_is_terminal: bool) -> bool {
    !stdin_is_terminal
}

pub fn initial_screen(
    kind: crate::core::input::InputKind,
    pager_mode: bool,
    start_on_map: bool,
) -> AppScreen {
    if kind == crate::core::input::InputKind::PullRequest && !pager_mode && start_on_map {
        AppScreen::ReviewMap
    } else {
        AppScreen::Review
    }
}

pub fn run(invocation: Invocation) -> Result<ExitCode, AppError> {
    match invocation.action {
        Action::Print(text) => {
            print!("{text}");
            io::stdout().flush()?;
            Ok(ExitCode::SUCCESS)
        }
        Action::InstallPi => {
            pi_extension::install("pi")?;
            Ok(ExitCode::SUCCESS)
        }
        Action::UninstallPi => {
            pi_extension::uninstall("pi")?;
            Ok(ExitCode::SUCCESS)
        }
        Action::MarkupGuide => {
            print!("{}", crate::markup::guide());
            io::stdout().flush()?;
            Ok(ExitCode::SUCCESS)
        }
        Action::MarkupRender(options) => {
            crate::markup::render(&options)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::SkillPath => {
            let path = crate::session::materialize_review_skill()?;
            println!("{}", path.display());
            Ok(ExitCode::SUCCESS)
        }
        Action::Session(command) => {
            crate::session::run_session_command(command)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::DaemonServe => {
            crate::session::run_daemon_from_environment()?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Review(input) => run_review(input, invocation.output),
        Action::Map(command) => run_map(command, invocation.output),
    }
}

/// Config shared by every review UI launch.
struct ReviewSetup {
    cwd: PathBuf,
    config_paths: ConfigPaths,
    resolved_config: ResolvedConfig,
}

fn resolve_review_setup(input: &ReviewInput) -> Result<ReviewSetup, AppError> {
    let cwd = std::env::current_dir()?;
    let config_paths = ConfigPaths::discover(&cwd);
    // Rewrite a pre-0.1.0 user config into sections before resolving, so the notice can name
    // exactly what moved. The loader reads either shape, so a failure here is never fatal.
    let migration = config_paths
        .user
        .as_deref()
        .and_then(|path| crate::config::migrate_user_config(path).ok().flatten());
    let mut resolved_config = ConfigResolver::new(config_paths.clone()).resolve(input)?;
    if let Some(migration) = migration {
        resolved_config.startup_notices.push(format!(
            "Config migrated to sections • backup at {} • {}",
            migration.backup.display(),
            migration.moved.join(" • ")
        ));
    }
    Ok(ReviewSetup {
        cwd,
        config_paths,
        resolved_config,
    })
}

/// A loaded review ready for the terminal UI.
struct ReviewLaunch {
    input: ReviewInput,
    review_output: ReviewOutput,
    setup: ReviewSetup,
    loaded: crate::input::LoadedReview,
    pull_request: Option<(
        crate::remote_review::PullRequestReviewContext,
        Box<dyn RemoteReviewPublisher>,
    )>,
    context_loader: Box<dyn ContextSourceLoader>,
    imported_threads: Vec<crate::remote_review::GithubReviewThread>,
    with_comments_requested: bool,
    heading: Option<ReviewHeading>,
    chapters: Option<(crate::pr_map::ChapterSession, Vec<String>)>,
    finish_local_annotations: bool,
    lsp: LspSetup,
}

/// How language servers find the head version of the reviewed files.
enum LspSetup {
    /// The files are on disk under the review's editor base.
    Local,
    /// A pull request head, materialized on first use. `None` when the repository top level
    /// could not be found, which leaves the LSP keys explaining that.
    PullRequest(Option<crate::lsp::PullRequestHead>),
}

fn repository_top_level(cwd: &std::path::Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !path.trim().is_empty()).then(|| PathBuf::from(path.trim()))
}

fn pull_request_head(
    cwd: &std::path::Path,
    forge: crate::pr_map::model::Forge,
    repository: &str,
    number: u64,
    head_sha: &str,
    head_ref: &str,
) -> LspSetup {
    LspSetup::PullRequest(
        repository_top_level(cwd).map(|repo_dir| crate::lsp::PullRequestHead {
            repo_dir,
            forge,
            repository: repository.to_owned(),
            number,
            head_sha: head_sha.to_owned(),
            head_ref: head_ref.to_owned(),
        }),
    )
}

fn run_review(input: ReviewInput, review_output: ReviewOutput) -> Result<ExitCode, AppError> {
    let setup = resolve_review_setup(&input)?;
    let cwd = setup.cwd.clone();
    let resolved_config = &setup.resolved_config;
    let runner = SystemCommandRunner;
    let load_context = LoadContext {
        cwd: &cwd,
        config: resolved_config,
        runner: &runner,
    };
    let stdin = io::stdin();
    let mut stdin_lock = stdin.lock();
    let mut pull_request: Option<(
        crate::remote_review::PullRequestReviewContext,
        Box<dyn RemoteReviewPublisher>,
    )> = None;
    let mut context_loader: Box<dyn ContextSourceLoader> =
        Box::new(NativeContextSourceLoader::default());
    let with_comments_requested = matches!(
        input,
        ReviewInput::PullRequest {
            with_comments: true,
            ..
        }
    );
    let mut imported_threads = Vec::new();
    let loaded = if matches!(input, ReviewInput::PullRequest { .. }) {
        let mut github = crate::github::GithubCli::new(SystemCommandExecutor);
        let loaded_pr =
            ReviewLoader.load_pull_request(&input, &mut stdin_lock, &load_context, &mut github)?;
        imported_threads = loaded_pr.imported_threads;
        context_loader = Box::new(crate::github::GithubContextSourceLoader::new(
            SystemCommandExecutor,
        ));
        pull_request = Some((loaded_pr.context, Box::new(github)));
        loaded_pr.review
    } else {
        let outcome =
            ReviewLoader.load_outcome_with_context(&input, &mut stdin_lock, &load_context)?;
        match outcome {
            LoadOutcome::Review(loaded) => *loaded,
            LoadOutcome::PlainText(text) => {
                let env = std::env::vars().collect();
                let pager = resolve_text_pager(&env)?;
                let code = page_plain_text(&text, &pager, io::stdout().is_terminal())?;
                return Ok(ExitCode::from(code));
            }
        }
    };

    let finish_local_annotations = !matches!(input, ReviewInput::PullRequest { .. });
    let lsp = match pull_request.as_ref() {
        Some((context, _)) => pull_request_head(
            &cwd,
            crate::pr_map::model::Forge::Github,
            &context.repository,
            context.number,
            &context.captured_revision,
            &context.head_ref,
        ),
        None => LspSetup::Local,
    };
    launch_review(ReviewLaunch {
        input,
        review_output,
        setup,
        loaded,
        pull_request,
        context_loader,
        imported_threads,
        with_comments_requested,
        heading: None,
        chapters: None,
        finish_local_annotations,
        lsp,
    })
}

fn run_map(command: MapCommand, review_output: ReviewOutput) -> Result<ExitCode, AppError> {
    let cache = MapCache::discover();
    let mut executor = SystemCommandExecutor;
    // Resolved before mapping because `--provider pi` takes its model from the `[ask]` settings.
    let setup = resolve_review_setup(&command.review)?;
    let mut model = CliModelRunner::new(command.request.provider, SystemCommandExecutor)
        .with_pi_model(PiModel::from_config(&setup.resolved_config));
    let prepared = crate::pr_map::prepare_map(
        command.request,
        &mut executor,
        &mut model,
        cache.as_ref(),
        &mut |line| eprintln!("ramo: {line}"),
    )?;
    if command.json {
        println!("{}", crate::pr_map::render_json(&prepared.map));
        return Ok(ExitCode::SUCCESS);
    }

    let snapshot = prepared.snapshot;
    let mut files = prepared.files;
    let context_loader: Box<dyn ContextSourceLoader> = match &snapshot.github {
        Some(context) => {
            crate::input::attach_remote_sources(&mut files, context);
            Box::new(crate::github::GithubContextSourceLoader::new(
                SystemCommandExecutor,
            ))
        }
        None => Box::new(NativeContextSourceLoader::default()),
    };
    let heading = match snapshot.forge {
        crate::pr_map::model::Forge::Github => ReviewHeading::PullRequest {
            number: snapshot.number,
            title: snapshot.title.clone(),
            base_ref: snapshot.base_ref.clone(),
            head_ref: snapshot.head_ref.clone(),
        },
        crate::pr_map::model::Forge::Bitbucket => ReviewHeading::Local(format!(
            "Bitbucket PR #{} · {} ← {} · {}",
            snapshot.number, snapshot.base_ref, snapshot.head_ref, snapshot.title
        )),
    };
    let loaded = crate::input::LoadedReview {
        changeset: crate::core::changeset::Changeset::new(
            format!("{} PR #{}", snapshot.forge.label(), snapshot.number),
            snapshot.title.clone(),
            files.clone(),
        ),
        reload_plan: crate::input::ReloadPlan::None,
        agent_context: crate::notes::AgentContextSource::None,
    };
    let lsp = pull_request_head(
        &setup.cwd,
        snapshot.forge,
        &snapshot.repository,
        snapshot.number,
        &snapshot.head_sha,
        &snapshot.head_ref,
    );
    let session = crate::pr_map::ChapterSession {
        map: prepared.map,
        files,
        cache,
    };
    launch_review(ReviewLaunch {
        input: command.review,
        review_output,
        setup,
        loaded,
        pull_request: None,
        context_loader,
        imported_threads: Vec::new(),
        with_comments_requested: false,
        heading: Some(heading),
        chapters: Some((session, prepared.reviewed)),
        finish_local_annotations: true,
        lsp,
    })
}

fn launch_review(launch: ReviewLaunch) -> Result<ExitCode, AppError> {
    let ReviewLaunch {
        input,
        review_output,
        setup,
        loaded,
        pull_request,
        context_loader,
        imported_threads,
        with_comments_requested,
        heading,
        chapters,
        finish_local_annotations,
        lsp,
    } = launch;
    let ReviewSetup {
        cwd,
        config_paths,
        mut resolved_config,
    } = setup;
    if loaded.changeset.files.is_empty() {
        eprintln!("No changes to review.");
        return Ok(ExitCode::SUCCESS);
    }

    if with_comments_requested && imported_threads.is_empty() {
        resolved_config
            .startup_notices
            .push("No unresolved GitHub threads".into());
    }

    let pager_mode =
        input.kind() == crate::core::input::InputKind::Pager || input.options().pager == Some(true);
    let remote_update = if pager_mode {
        resolved_config.startup_notices.clear();
        None
    } else {
        let notice_count = resolved_config.startup_notices.len();
        crate::startup_notice::append_local_startup_notice(&mut resolved_config.startup_notices);
        let local_upgrade_notice = resolved_config.startup_notices.len() > notice_count;
        (!local_upgrade_notice)
            .then(|| crate::startup_notice::RemoteUpdateRuntime::start(&cwd))
            .flatten()
    };

    if resolved_config.theme == "auto" {
        let appearance = crate::ui::appearance::detect_terminal_appearance();
        resolved_config.theme = match appearance {
            Some(crate::ui::themes::TerminalAppearance::Light) => {
                crate::ui::themes::DEFAULT_LIGHT_THEME_ID.into()
            }
            Some(crate::ui::themes::TerminalAppearance::Dark) | None => {
                crate::ui::themes::DEFAULT_DARK_THEME_ID.into()
            }
        };
    }

    let reloadable = !matches!(loaded.reload_plan, crate::input::ReloadPlan::None);
    if resolved_config.watch && !reloadable {
        return Err(crate::input::LoadError::NotReloadable.into());
    }
    let mut watch_runtime = reloadable.then(|| {
        WatchRuntime::new(
            &loaded,
            cwd.clone(),
            resolved_config.clone(),
            resolved_config.watch,
            Instant::now(),
        )
    });
    let editor_base = match &loaded.reload_plan {
        crate::input::ReloadPlan::Vcs { repo_root, .. } => repo_root.clone(),
        _ => cwd.clone(),
    };

    let viewed_store = if chapters.is_some() {
        None
    } else {
        crate::review::viewed_store::ViewedTarget::for_review(
            &input,
            &loaded.reload_plan,
            &cwd,
            pager_mode,
        )
        .and_then(crate::review::viewed_store::ViewedStore::open)
    };
    let session_descriptor = crate::session::create_session_descriptor(&input, &loaded, &cwd);
    let review_heading = if let Some(heading) = heading {
        heading
    } else if let Some((context, _)) = pull_request.as_ref() {
        ReviewHeading::PullRequest {
            number: context.number,
            title: context.title.clone(),
            base_ref: context.base_ref.clone(),
            head_ref: context.head_ref.clone(),
        }
    } else {
        match &input {
            ReviewInput::VcsDiff {
                range: None,
                staged: false,
                ..
            } => ReviewHeading::Local("Working tree".into()),
            ReviewInput::VcsDiff { staged: true, .. } => {
                ReviewHeading::Local("Staged changes".into())
            }
            _ => ReviewHeading::Local(loaded.changeset.title.clone()),
        }
    };

    let review_map_startup = prepare_review_map(
        &loaded.changeset.files,
        pull_request.as_ref().map(|(context, _)| context),
        &resolved_config,
        &cwd,
    );

    replace_stdin_with_tty()?;
    let mut app = App::new_with_services(
        loaded.changeset.files,
        &resolved_config,
        pager_mode,
        context_loader,
        config_paths.user,
    );
    app.set_review_heading(review_heading);
    match review_map_startup {
        Ok(map) => {
            let start_on_map =
                initial_screen(input.kind(), pager_mode, resolved_config.start_on_map)
                    == AppScreen::ReviewMap;
            app.attach_review_map(map, start_on_map);
            if let Some((session, reviewed)) = chapters {
                app.attach_chapters(session, reviewed);
            }
        }
        Err(message) => {
            eprintln!("ramo: Review Map disabled: {message}");
        }
    }
    if let Some((context, publisher)) = pull_request {
        app.attach_pull_request(context, publisher);
    }
    let lsp_workspace = match lsp {
        _ if pager_mode => None,
        LspSetup::Local => Some(crate::lsp::LspWorkspace::Local {
            root: editor_base.clone(),
        }),
        LspSetup::PullRequest(head) => head.map(crate::lsp::LspWorkspace::PullRequest),
    };
    if let Some(workspace) = lsp_workspace {
        app.attach_lsp(crate::lsp::LspService::new(workspace));
    }
    if let Some(store) = viewed_store {
        app.attach_viewed_store(store);
    }
    // After the pull request, because that is what a conversation is keyed on.
    app.set_project_root(cwd.clone());
    if resolved_config.chat_enabled
        && let (Some(store), Some(sessions)) = (
            crate::chat::store::ChatStore::open(),
            crate::chat::session_dir(),
        )
    {
        app.restore_chat(store, &sessions);
    }
    if let Some(remote_update) = remote_update {
        app.attach_remote_update(remote_update);
    }
    let session_client = match crate::session::ensure_session_daemon() {
        Ok(client) => Some(client),
        Err(error) => {
            eprintln!(
                "ramo: live session disabled: {error} (set RAMO_SESSION_PORT to use another port)"
            );
            None
        }
    };
    let (width, height) = crossterm::terminal::size().unwrap_or((100, 24));
    app.review_controller
        .attach_github_threads(imported_threads, crate::review::Viewport { width, height });
    let initial_snapshot = crate::session::build_snapshot(
        &mut app.review_controller,
        crate::review::Viewport { width, height },
        crate::session::session_timestamp(),
    );
    let registration =
        crate::session::build_registration(&session_descriptor, app.review_controller.files());
    if let Some(session_client) = session_client {
        match crate::session::SessionRegistrationClient::start(
            session_client.address(),
            registration,
            initial_snapshot.clone(),
            crate::session::current_session_path(),
        ) {
            Ok(client) => {
                app.attach_session_registration(client, session_descriptor, initial_snapshot.state)
            }
            Err(error) => eprintln!("ramo: live session registration disabled: {error}"),
        }
    }
    let mut terminal = TerminalSession::enter()?;
    #[cfg(debug_assertions)]
    if std::env::var_os("RAMO_TEST_PANIC_AFTER_TERMINAL").is_some() {
        panic!("injected terminal panic");
    }
    #[cfg(debug_assertions)]
    let inject_runtime_error = std::env::var_os("RAMO_TEST_ERROR_AFTER_TERMINAL").is_some();
    #[cfg(not(debug_assertions))]
    let inject_runtime_error = false;
    let app_result = if inject_runtime_error {
        Err(io::Error::other("injected terminal runtime error"))
    } else {
        app.run_with_services(&mut terminal, watch_runtime.as_mut(), &editor_base)
    };
    let restore_result = terminal.restore();
    restore_result?;
    let result = app_result?;
    if finish_local_annotations && result.remote_outcome.is_none() {
        finish_annotations(result.annotations, review_output)?;
    }
    Ok(ExitCode::SUCCESS)
}

fn prepare_review_map(
    files: &[DiffFile],
    pull_request: Option<&crate::remote_review::PullRequestReviewContext>,
    config: &crate::config::ResolvedConfig,
    cwd: &std::path::Path,
) -> Result<ramo_core::review_map::ReviewMap, String> {
    let identity = pull_request.map_or_else(
        || ramo_core::review_map::ReviewMapIdentity {
            repository: format!("local/{}", cwd.display()),
            pull_request: 0,
            base_sha: "local-base".into(),
            head_sha: local_revision(files),
        },
        |context| ramo_core::review_map::ReviewMapIdentity {
            repository: context.repository.clone(),
            pull_request: context.number,
            base_sha: context.base_revision.clone(),
            head_sha: context.captured_revision.clone(),
        },
    );
    let input = ramo_core::review_map::ReviewMapInput {
        identity,
        files: files.iter().map(review_map_input_file).collect(),
        codeowners: None,
    };
    let classifier = ramo_core::review_map::ClassifierConfig::with_patterns(
        config.test_file_patterns.clone(),
        Vec::new(),
    );
    ramo_core::review_map::build_review_map(&input, &classifier).map_err(|error| error.to_string())
}

fn review_map_input_file(file: &DiffFile) -> ramo_core::review_map::ReviewMapInputFile {
    ramo_core::review_map::ReviewMapInputFile {
        path: file.path.clone(),
        previous_path: file.previous_path.clone(),
        status: match file.change_kind {
            FileChangeKind::Modified => "modified",
            FileChangeKind::Added => "added",
            FileChangeKind::Deleted => "deleted",
            FileChangeKind::Renamed => "renamed",
            FileChangeKind::Copied => "copied",
        }
        .into(),
        additions: file.stats.additions,
        deletions: file.stats.deletions,
        patch: (!file.patch.is_empty()).then(|| file.patch.clone()),
        binary: file.is_binary,
    }
}

fn local_revision(files: &[DiffFile]) -> String {
    let mut revision = String::from("local");
    for file in files {
        revision.push(':');
        revision.push_str(&file.id);
        revision.push(':');
        revision.push_str(&file.stats.additions.to_string());
        revision.push(':');
        revision.push_str(&file.stats.deletions.to_string());
    }
    revision
}

pub fn should_finish_local_annotations(
    input: &ReviewInput,
    remote_outcome: Option<RemoteReviewOutcome>,
) -> bool {
    !matches!(input, ReviewInput::PullRequest { .. }) && remote_outcome.is_none()
}

fn finish_annotations(annotations: Vec<Annotation>, review_output: ReviewOutput) -> io::Result<()> {
    if review_output.stdout {
        output::print_markdown(&annotations);
        return Ok(());
    }
    if let Some(path) = review_output.markdown_path {
        output::write_markdown(&annotations, &path)?;
        eprintln!(
            "Wrote {} comment(s) to {}",
            annotations.len(),
            path.display()
        );
        return Ok(());
    }
    if annotations.is_empty() {
        eprintln!("No comments.");
        return Ok(());
    }
    match prompt_save_tty(annotations.len()) {
        Ok(true) => {
            output::write_markdown(&annotations, &PathBuf::from("ramo-review.md"))?;
            eprintln!("Saved to ramo-review.md.");
        }
        Ok(false) => eprintln!("\n{}", output::format_markdown(&annotations)),
        Err(_) => {
            output::write_markdown(&annotations, &PathBuf::from("ramo-review.md"))?;
            eprintln!("Wrote {} comment(s) to ramo-review.md", annotations.len());
        }
    }
    Ok(())
}

fn prompt_save_tty(count: usize) -> io::Result<bool> {
    let tty = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tty_path())?;
    let mut writer = io::BufWriter::new(&tty);
    let mut reader = io::BufReader::new(&tty);
    write!(writer, "Save {count} comment(s) to ramo-review.md? [y/N] ")?;
    writer.flush()?;
    let mut answer = String::new();
    reader.read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("y"))
}

#[cfg(unix)]
fn tty_path() -> &'static str {
    "/dev/tty"
}

#[cfg(windows)]
fn tty_path() -> &'static str {
    "CONIN$"
}

#[cfg(unix)]
fn replace_stdin_with_tty() -> io::Result<()> {
    if !stdin_needs_tty_replacement(io::stdin().is_terminal()) {
        return Ok(());
    }
    use std::os::unix::io::AsRawFd;
    let tty = fs::OpenOptions::new().read(true).open("/dev/tty")?;
    let result = unsafe { libc::dup2(tty.as_raw_fd(), libc::STDIN_FILENO) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn replace_stdin_with_tty() -> io::Result<()> {
    if !stdin_needs_tty_replacement(io::stdin().is_terminal()) {
        return Ok(());
    }

    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        #[link_name = "SetStdHandle"]
        fn set_std_handle(handle_kind: u32, handle: *mut c_void) -> i32;
    }

    let console = fs::OpenOptions::new().read(true).open("CONIN$")?;
    // SAFETY: `console` owns a valid Windows console handle opened for reading. The handle is
    // intentionally kept alive below because the process standard-handle table does not own it.
    let succeeded = unsafe { set_std_handle(STD_INPUT_HANDLE, console.as_raw_handle()) };
    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(console);
    Ok(())
}
