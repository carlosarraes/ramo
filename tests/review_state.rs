use std::path::PathBuf;

use ramo::core::input::LayoutMode;
use ramo::diff::model::{
    DiffFile, DiffLine, FileChangeKind, FileStats, Hunk, LineType, SourceSpec,
};
use ramo::notes::AskNoteState;
use ramo::remote_review::{
    GithubReviewThread, GithubThreadComment, GithubThreadSubject, RemoteLineSide,
};
use ramo::review::{
    HunkTarget, ReviewAction, ReviewController, ReviewEffect, ReviewFileStatus, ReviewOptions,
    ReviewSide, ScrollUnit, SidebarEntrySnapshot, Viewport,
};

fn file(path: &str, previous_path: Option<&str>, hunk_count: usize) -> DiffFile {
    let mut old_line = 1;
    let mut new_line = 1;
    let hunks = (0..hunk_count)
        .map(|hunk_index| {
            let hunk = Hunk {
                old_start: old_line,
                new_start: new_line,
                header: format!("@@ -{old_line},2 +{new_line},2 @@ hunk {hunk_index}"),
                lines: vec![
                    DiffLine {
                        kind: LineType::Deletion,
                        content: format!("old {path} {hunk_index}"),
                        old_lineno: Some(old_line),
                        new_lineno: None,
                        moved: None,
                    },
                    DiffLine {
                        kind: LineType::Addition,
                        content: format!("new {path} {hunk_index}"),
                        old_lineno: None,
                        new_lineno: Some(new_line),
                        moved: None,
                    },
                    DiffLine {
                        kind: LineType::Context,
                        content: "same".into(),
                        old_lineno: Some(old_line + 1),
                        new_lineno: Some(new_line + 1),
                        moved: None,
                    },
                ],
            };
            old_line += 10;
            new_line += 10;
            hunk
        })
        .collect();
    DiffFile {
        id: format!("file:{}->{path}", previous_path.unwrap_or(path)),
        path: path.into(),
        previous_path: previous_path.map(str::to_owned),
        summary: None,
        agent: None,
        patch: String::new(),
        hunks,
        change_kind: previous_path.map_or(FileChangeKind::Modified, |_| FileChangeKind::Renamed),
        is_binary: false,
        is_untracked: false,
        is_too_large: false,
        stats_truncated: false,
        language: None,
        stats: FileStats {
            additions: hunk_count,
            deletions: hunk_count,
        },
        old_source: SourceSpec::File(PathBuf::from("old")),
        new_source: SourceSpec::File(PathBuf::from("new")),
    }
}

fn viewport(width: u16, height: u16) -> Viewport {
    Viewport { width, height }
}

fn github_thread(id: &str, path: &str, subject: GithubThreadSubject) -> GithubReviewThread {
    GithubReviewThread {
        id: id.into(),
        path: path.into(),
        is_resolved: false,
        is_outdated: false,
        subject,
        comments: vec![GithubThreadComment {
            id: format!("comment:{id}"),
            author: "alice".into(),
            body: format!("feedback {id}"),
            created_at: "2026-07-26T14:32:00Z".into(),
            url: format!("https://example.test/{id}"),
        }],
        url: format!("https://example.test/{id}"),
    }
}

#[test]
fn github_threads_place_by_frozen_diff_and_keep_unmapped_feedback_visible() {
    let view = viewport(100, 12);
    let mut controller = ReviewController::new(
        vec![
            file("src/lib.rs", None, 1),
            file("src/new.rs", Some("src/old.rs"), 1),
        ],
        ReviewOptions::default(),
    );
    controller.attach_github_threads(
        vec![
            github_thread(
                "right",
                "src/lib.rs",
                GithubThreadSubject::Line {
                    side: Some(RemoteLineSide::Right),
                    start_side: Some(RemoteLineSide::Right),
                    start_line: Some(1),
                    end_line: Some(1),
                },
            ),
            github_thread("rename", "src/old.rs", GithubThreadSubject::File),
            github_thread(
                "missing-line",
                "src/lib.rs",
                GithubThreadSubject::Line {
                    side: Some(RemoteLineSide::Right),
                    start_side: Some(RemoteLineSide::Right),
                    start_line: Some(999),
                    end_line: Some(999),
                },
            ),
            github_thread(
                "missing-side",
                "src/lib.rs",
                GithubThreadSubject::Line {
                    side: None,
                    start_side: None,
                    start_line: Some(1),
                    end_line: Some(1),
                },
            ),
            github_thread("missing-file", "src/absent.rs", GithubThreadSubject::File),
        ],
        view,
    );

    let snapshot = controller.snapshot(view).clone();
    assert_eq!(snapshot.note_count, 5);
    assert_eq!(snapshot.visible_files[0].github_thread_count, 1);
    assert_eq!(snapshot.visible_files[1].github_thread_count, 1);
    assert_eq!(controller.human_notes().len(), 0);
    assert_eq!(controller.live_notes().len(), 0);

    controller.apply(ReviewAction::SetFilter("absent".into()), view);
    let filtered = controller.snapshot(view);
    assert!(filtered.visible_files.is_empty());
    assert_eq!(filtered.note_count, 1);
}

#[test]
fn annotated_navigation_visits_github_cards_including_the_unplaced_trailer() {
    let view = viewport(100, 8);
    let mut controller =
        ReviewController::new(vec![file("src/lib.rs", None, 1)], ReviewOptions::default());
    controller.attach_github_threads(
        vec![
            github_thread(
                "placed",
                "src/lib.rs",
                GithubThreadSubject::Line {
                    side: Some(RemoteLineSide::Right),
                    start_side: Some(RemoteLineSide::Right),
                    start_line: Some(1),
                    end_line: Some(1),
                },
            ),
            github_thread("unplaced", "src/absent.rs", GithubThreadSubject::File),
        ],
        view,
    );

    controller.apply(ReviewAction::MoveAnnotatedHunk(1), view);
    assert_eq!(
        controller
            .snapshot(view)
            .selected_position
            .as_ref()
            .unwrap()
            .new_line,
        Some(1)
    );

    controller.apply(ReviewAction::MoveAnnotatedHunk(1), view);
    let trailer = controller.snapshot(view).clone();
    assert_eq!(trailer.selected_file_id, None);
    assert_eq!(
        trailer.selected_position.as_ref().unwrap().file_id,
        "github:unplaced:unplaced"
    );

    controller.apply(ReviewAction::SetLayout(LayoutMode::Stack), view);
    assert_eq!(
        controller.snapshot(view).selected_position,
        trailer.selected_position
    );
}

#[test]
fn continuous_stream_filter_and_sidebar_selection_preserve_file_order() {
    let mut alpha = file("src/alpha.rs", None, 2);
    alpha.summary = Some("authentication path".into());
    let beta = file("src/beta.rs", Some("src/old_beta.rs"), 2);
    let gamma = file("docs/gamma.md", None, 2);
    let mut controller = ReviewController::new(vec![alpha, beta, gamma], ReviewOptions::default());

    let initial = controller.snapshot(viewport(220, 20)).clone();
    assert_eq!(
        initial
            .visible_files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["src/alpha.rs", "src/beta.rs", "docs/gamma.md"]
    );
    assert!(initial.show_sidebar);
    assert_eq!(
        initial.sidebar_entries,
        vec![
            SidebarEntrySnapshot::Group {
                id: "group:src:0".into(),
                label: "src/".into(),
            },
            SidebarEntrySnapshot::File {
                id: "file:src/alpha.rs->src/alpha.rs".into(),
                name: "alpha.rs".into(),
                annotations_text: None,
                additions_text: Some("+2".into()),
                deletions_text: Some("-2".into()),
                status: ReviewFileStatus::Modified,
            },
            SidebarEntrySnapshot::File {
                id: "file:src/old_beta.rs->src/beta.rs".into(),
                name: "old_beta.rs -> beta.rs".into(),
                annotations_text: None,
                additions_text: Some("+2".into()),
                deletions_text: Some("-2".into()),
                status: ReviewFileStatus::Renamed,
            },
            SidebarEntrySnapshot::Group {
                id: "group:docs:2".into(),
                label: "docs/".into(),
            },
            SidebarEntrySnapshot::File {
                id: "file:docs/gamma.md->docs/gamma.md".into(),
                name: "gamma.md".into(),
                annotations_text: None,
                additions_text: Some("+2".into()),
                deletions_text: Some("-2".into()),
                status: ReviewFileStatus::Modified,
            },
        ]
    );

    controller.apply(
        ReviewAction::SelectFile("file:src/old_beta.rs->src/beta.rs".into()),
        viewport(220, 20),
    );
    let selected = controller.snapshot(viewport(220, 20)).clone();
    assert_eq!(
        selected.selected_file_id.as_deref(),
        Some("file:src/old_beta.rs->src/beta.rs")
    );
    assert_eq!(selected.visible_files.len(), 3);
    assert!(selected.scroll_top > 0);

    controller.apply(
        ReviewAction::SetFilter("OLD_BETA".into()),
        viewport(220, 20),
    );
    let renamed = controller.snapshot(viewport(220, 20)).clone();
    assert_eq!(renamed.visible_files.len(), 1);
    assert_eq!(renamed.visible_files[0].path, "src/beta.rs");

    controller.apply(
        ReviewAction::SetFilter("AUTHENTICATION".into()),
        viewport(220, 20),
    );
    let summary = controller.snapshot(viewport(220, 20)).clone();
    assert_eq!(summary.visible_files.len(), 1);
    assert_eq!(summary.visible_files[0].path, "src/alpha.rs");
    assert_eq!(
        summary.selected_file_id.as_deref(),
        Some("file:src/alpha.rs->src/alpha.rs")
    );

    controller.apply(ReviewAction::SetFilter(String::new()), viewport(220, 20));
    assert_eq!(
        controller.snapshot(viewport(220, 20)).visible_files.len(),
        3
    );
}

#[test]
fn snapshots_classify_every_file_state_and_format_truncated_stats() {
    let mut added = file("added.rs", None, 1);
    added.change_kind = FileChangeKind::Added;
    added.stats_truncated = true;
    let mut deleted = file("deleted.rs", None, 1);
    deleted.change_kind = FileChangeKind::Deleted;
    let renamed = file("renamed.rs", Some("old.rs"), 1);
    let mut copied = file("copied.rs", Some("source.rs"), 1);
    copied.change_kind = FileChangeKind::Copied;
    let mut binary = file("binary.dat", None, 0);
    binary.is_binary = true;
    let mut large = file("large.txt", None, 0);
    large.is_too_large = true;
    let mut untracked = file("new.txt", None, 1);
    untracked.change_kind = FileChangeKind::Added;
    untracked.is_untracked = true;

    let mut controller = ReviewController::new(
        vec![added, deleted, renamed, copied, binary, large, untracked],
        ReviewOptions::default(),
    );
    let snapshot = controller.snapshot(viewport(220, 20));
    assert_eq!(
        snapshot
            .visible_files
            .iter()
            .map(|file| file.status)
            .collect::<Vec<_>>(),
        [
            ReviewFileStatus::Added,
            ReviewFileStatus::Deleted,
            ReviewFileStatus::Renamed,
            ReviewFileStatus::Copied,
            ReviewFileStatus::Binary,
            ReviewFileStatus::TooLarge,
            ReviewFileStatus::Untracked,
        ]
    );
    assert_eq!(
        snapshot.sidebar_entries[0],
        SidebarEntrySnapshot::File {
            id: "file:added.rs->added.rs".into(),
            name: "added.rs".into(),
            annotations_text: None,
            additions_text: Some("+1+".into()),
            deletions_text: Some("-1".into()),
            status: ReviewFileStatus::Added,
        }
    );
}

#[test]
fn navigation_scrolls_clamps_and_wraps_hunks_and_files() {
    let mut controller = ReviewController::new(
        vec![file("a.rs", None, 3), file("b.rs", None, 2)],
        ReviewOptions::default(),
    );
    let view = viewport(80, 8);

    controller.apply(ReviewAction::MoveHunk(-1), view);
    let last_hunk = controller.snapshot(view).clone();
    assert_eq!(
        last_hunk.selected_file_id.as_deref(),
        Some("file:b.rs->b.rs")
    );
    assert_eq!(last_hunk.selected_hunk_index, Some(1));

    controller.apply(ReviewAction::MoveFile(1), view);
    assert_eq!(
        controller.snapshot(view).selected_file_id.as_deref(),
        Some("file:a.rs->a.rs")
    );

    controller.apply(ReviewAction::JumpTop, view);
    controller.apply(
        ReviewAction::Scroll {
            delta: 1,
            unit: ScrollUnit::Step,
        },
        view,
    );
    assert_eq!(controller.snapshot(view).scroll_top, 1);
    controller.apply(
        ReviewAction::Scroll {
            delta: 1,
            unit: ScrollUnit::HalfPage,
        },
        view,
    );
    assert_eq!(controller.snapshot(view).scroll_top, 5);
    controller.apply(
        ReviewAction::Scroll {
            delta: 1,
            unit: ScrollUnit::Page,
        },
        view,
    );
    assert_eq!(controller.snapshot(view).scroll_top, 13);
    controller.apply(ReviewAction::JumpBottom, view);
    let bottom = controller.snapshot(view).clone();
    assert_eq!(bottom.scroll_top, bottom.max_scroll_top);
    controller.apply(ReviewAction::JumpTop, view);
    assert_eq!(controller.snapshot(view).scroll_top, 0);
}

#[test]
fn semantic_cursor_moves_between_diff_rows_and_clamps_at_review_bounds() {
    let mut controller = ReviewController::new(
        vec![file("a.rs", None, 2), file("b.rs", None, 1)],
        ReviewOptions::default(),
    );
    let view = viewport(80, 8);

    let first = controller.snapshot(view).selected_position.clone().unwrap();
    assert_eq!(first.old_line, Some(1));
    assert_eq!(first.new_line, None);

    controller.apply(ReviewAction::MoveCursor(1), view);
    let second = controller.snapshot(view).selected_position.clone().unwrap();
    assert_eq!(second.old_line, None);
    assert_eq!(second.new_line, Some(1));
    assert_ne!(second, first);

    controller.apply(ReviewAction::JumpBottom, view);
    let bottom = controller.snapshot(view).clone();
    assert_eq!(bottom.selected_position.unwrap().new_line, Some(2));
    assert_eq!(bottom.scroll_top, bottom.max_scroll_top);
    controller.apply(ReviewAction::MoveCursor(1), view);
    assert_eq!(
        controller
            .snapshot(view)
            .selected_position
            .as_ref()
            .and_then(|position| position.new_line),
        Some(2)
    );

    controller.apply(ReviewAction::JumpTop, view);
    assert_eq!(
        controller
            .snapshot(view)
            .selected_position
            .as_ref()
            .and_then(|position| position.old_line),
        Some(1)
    );
    controller.apply(ReviewAction::MoveHunk(1), view);
    let hunk = controller.snapshot(view).selected_position.clone().unwrap();
    assert_eq!(hunk.hunk_index, Some(1));
    assert!(hunk.old_line.is_some() || hunk.new_line.is_some());
    controller.apply(ReviewAction::MoveFile(1), view);
    let file = controller.snapshot(view).selected_position.clone().unwrap();
    assert_eq!(file.file_id, "file:b.rs->b.rs");
    assert!(file.old_line.is_some() || file.new_line.is_some());
}

#[test]
fn focused_side_tracks_row_availability_and_explicit_context_focus() {
    let mut split = file("a.rs", None, 1);
    let deletion = split.hunks[0].lines[0].clone();
    let addition = split.hunks[0].lines[1].clone();
    let context = split.hunks[0].lines[2].clone();
    split.hunks[0].lines = vec![deletion, context, addition];
    let mut controller = ReviewController::new(vec![split], ReviewOptions::default());
    let view = viewport(180, 8);

    assert_eq!(controller.snapshot(view).focused_side, ReviewSide::Left);
    controller.apply(ReviewAction::FocusSide(ReviewSide::Right), view);
    assert_eq!(controller.snapshot(view).focused_side, ReviewSide::Left);

    controller.apply(ReviewAction::MoveCursor(1), view);
    controller.apply(ReviewAction::FocusSide(ReviewSide::Right), view);
    assert_eq!(controller.snapshot(view).focused_side, ReviewSide::Right);
    controller.apply(ReviewAction::FocusSide(ReviewSide::Left), view);
    assert_eq!(controller.snapshot(view).focused_side, ReviewSide::Left);

    controller.apply(ReviewAction::MoveCursor(1), view);
    assert_eq!(controller.snapshot(view).focused_side, ReviewSide::Right);
    controller.apply(ReviewAction::FocusSide(ReviewSide::Left), view);
    assert_eq!(controller.snapshot(view).focused_side, ReviewSide::Right);
}

#[test]
fn view_changes_preserve_semantic_selection_and_clamp_horizontal_scroll() {
    let mut long = file("long.rs", None, 20);
    long.hunks[8].lines[1].content = "界".repeat(120);
    let mut controller = ReviewController::new(vec![long], ReviewOptions::default());
    let view = viewport(80, 10);
    for _ in 0..18 {
        controller.apply(
            ReviewAction::Scroll {
                delta: 1,
                unit: ScrollUnit::Step,
            },
            view,
        );
    }
    let selected = controller.snapshot(view).selected_position.clone();

    for action in [
        ReviewAction::SetLayout(LayoutMode::Split),
        ReviewAction::ToggleLineNumbers,
        ReviewAction::ToggleHunkHeaders,
        ReviewAction::ToggleSidebar,
    ] {
        controller.apply(action, view);
        assert_eq!(controller.snapshot(view).selected_position, selected);
    }

    controller.apply(ReviewAction::ScrollHorizontal(10_000), view);
    let horizontal = controller.snapshot(view).horizontal_offset;
    assert!(horizontal > 0);
    assert!(horizontal < 10_000);
    controller.apply(ReviewAction::ToggleWrap, view);
    let wrapped = controller.snapshot(view).clone();
    assert!(wrapped.wrap_lines);
    assert_eq!(wrapped.horizontal_offset, 0);
    assert_eq!(wrapped.selected_position, selected);
}

#[test]
fn annotated_navigation_respects_filter_and_empty_filters_are_safe() {
    let options = ReviewOptions {
        annotated_hunks: vec![
            HunkTarget::new("file:a.rs->a.rs", 1),
            HunkTarget::new("file:b.rs->b.rs", 0),
        ],
        ..ReviewOptions::default()
    };
    let mut controller =
        ReviewController::new(vec![file("a.rs", None, 2), file("b.rs", None, 2)], options);
    let view = viewport(80, 10);
    controller.apply(ReviewAction::SetFilter("b.rs".into()), view);
    controller.apply(ReviewAction::MoveAnnotatedHunk(1), view);
    let selected = controller.snapshot(view).clone();
    assert_eq!(
        selected.selected_file_id.as_deref(),
        Some("file:b.rs->b.rs")
    );
    assert_eq!(selected.selected_hunk_index, Some(0));

    controller.apply(ReviewAction::SetFilter("does-not-match".into()), view);
    let empty = controller.snapshot(view).clone();
    assert!(empty.visible_files.is_empty());
    assert!(empty.selected_file_id.is_none());
    assert_eq!(empty.total_height, 0);
    controller.apply(ReviewAction::MoveFile(1), view);
    controller.apply(ReviewAction::MoveHunk(1), view);
    assert!(controller.snapshot(view).selected_file_id.is_none());
}

#[test]
fn pager_mode_rejects_application_only_actions_but_keeps_navigation() {
    let mut controller = ReviewController::new(
        vec![file("a.rs", None, 4)],
        ReviewOptions {
            pager_mode: true,
            ..ReviewOptions::default()
        },
    );
    let view = viewport(80, 5);
    for action in [
        ReviewAction::FocusFilter,
        ReviewAction::OpenHelp,
        ReviewAction::OpenThemeSelector,
    ] {
        assert_eq!(controller.apply(action, view), ReviewEffect::None);
    }
    assert_eq!(
        controller.apply(ReviewAction::StartNote, view),
        ReviewEffect::StartNote
    );
    assert_eq!(
        controller.apply(
            ReviewAction::Scroll {
                delta: 1,
                unit: ScrollUnit::Page,
            },
            view
        ),
        ReviewEffect::Redraw
    );
    assert!(controller.snapshot(view).scroll_top > 0);
}

#[test]
fn tests_last_orders_test_files_after_authored_files_and_survives_reload() {
    let view = viewport(80, 12);
    let files = || {
        vec![
            file("src/a.rs", None, 1),
            file("tests/a.rs", None, 1),
            file("src/b.rs", None, 1),
            file("pkg/b_test.go", None, 1),
        ]
    };
    let paths = |controller: &ReviewController| {
        controller
            .files()
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>()
    };

    let mut controller = ReviewController::new(files(), ReviewOptions::default());
    assert_eq!(
        paths(&controller),
        ["src/a.rs", "src/b.rs", "tests/a.rs", "pkg/b_test.go"]
    );
    assert_eq!(
        controller.snapshot(view).visible_files[0].path,
        "src/a.rs".to_owned()
    );

    controller.replace_files(files(), view);
    assert_eq!(
        paths(&controller),
        ["src/a.rs", "src/b.rs", "tests/a.rs", "pkg/b_test.go"]
    );

    let original_order = ReviewController::new(
        files(),
        ReviewOptions {
            tests_last: false,
            ..ReviewOptions::default()
        },
    );
    assert_eq!(
        paths(&original_order),
        ["src/a.rs", "tests/a.rs", "src/b.rs", "pkg/b_test.go"]
    );
}

#[test]
fn ask_cards_render_without_the_agent_notes_toggle_and_stay_out_of_exports() {
    let view = viewport(100, 20);
    let mut controller = ReviewController::new(
        vec![file("src/a.rs", None, 2), file("src/b.rs", None, 1)],
        ReviewOptions {
            // The visibility trap: live and agent notes are hidden here, ask cards are not.
            agent_notes: false,
            ..ReviewOptions::default()
        },
    );

    let id = controller
        .begin_ask(None, view)
        .started()
        .expect("draft anchored");
    controller.update_ask_draft("why this change?", view);
    let note = controller.commit_ask_draft(view).expect("pending question");
    assert_eq!(note.id, id);
    assert_eq!(note.question, "why this change?");
    assert!(matches!(note.state, AskNoteState::Pending));
    assert_eq!(controller.ask_notes().len(), 1);

    assert!(controller.resolve_ask(&id, AskNoteState::Answered("It renames x.".into()), view));
    assert!(matches!(
        controller.ask_notes()[0].state,
        AskNoteState::Answered(ref body) if body == "It renames x."
    ));

    // Ask notes are neither human notes nor exported review comments.
    assert!(controller.human_notes().is_empty());
    assert!(controller.export_annotations().is_empty());

    // The answer is reachable by id, which is what the jump key uses.
    controller.apply(ReviewAction::SelectNote(id.clone()), view);
    assert_eq!(
        controller
            .snapshot(view)
            .selected_position
            .as_ref()
            .map(|position| position.file_id.clone()),
        Some("file:src/a.rs->src/a.rs".to_owned())
    );
}

#[test]
fn ask_drafts_and_notes_drop_when_their_file_disappears() {
    let view = viewport(100, 20);
    let mut controller =
        ReviewController::new(vec![file("src/a.rs", None, 1)], ReviewOptions::default());
    let id = controller
        .begin_ask(None, view)
        .started()
        .expect("draft anchored");
    controller.update_ask_draft("still here?", view);
    controller.commit_ask_draft(view).expect("pending question");
    assert_eq!(controller.ask_notes().len(), 1);

    controller.replace_files(vec![file("src/other.rs", None, 1)], view);
    assert!(controller.ask_notes().is_empty(), "{id} should be dropped");
}

#[test]
fn an_empty_question_discards_the_draft_without_asking() {
    let view = viewport(100, 20);
    let mut controller =
        ReviewController::new(vec![file("src/a.rs", None, 1)], ReviewOptions::default());
    controller.begin_ask(None, view);
    controller.update_ask_draft("   ", view);

    assert!(controller.commit_ask_draft(view).is_none());
    assert!(controller.ask_notes().is_empty());
}

#[test]
fn viewing_a_file_collapses_marks_progress_and_advances() {
    let view = viewport(80, 12);
    let files = || {
        vec![
            file("src/a.rs", None, 1),
            file("src/b.rs", None, 1),
            file("src/c.rs", None, 1),
        ]
    };
    let mut controller = ReviewController::new(files(), ReviewOptions::default());

    let effect = controller.apply(ReviewAction::ToggleFileViewed, view);
    assert_eq!(
        effect,
        ReviewEffect::FileViewedChanged {
            path: "src/a.rs".into(),
            viewed: true,
        }
    );
    let snapshot = controller.snapshot(view).clone();
    assert!(snapshot.visible_files[0].compacted);
    assert!(!snapshot.visible_files[1].compacted);
    assert_eq!(
        snapshot.selected_file_id.as_deref(),
        Some("file:src/b.rs->src/b.rs")
    );
    assert!(controller.is_file_reviewed("file:src/a.rs->src/a.rs"));

    // Enter on a viewed file un-views and expands it.
    let effect = controller.apply(
        ReviewAction::ExpandCompactedFile("file:src/a.rs->src/a.rs".into()),
        view,
    );
    assert_eq!(
        effect,
        ReviewEffect::FileViewedChanged {
            path: "src/a.rs".into(),
            viewed: false,
        }
    );
    assert!(!controller.snapshot(view).visible_files[0].compacted);

    // Toggling a viewed file off keeps the cursor in place.
    controller.apply(ReviewAction::ToggleFileViewed, view);
    controller.apply(
        ReviewAction::SelectFile("file:src/b.rs->src/b.rs".into()),
        view,
    );
    let before = controller.snapshot(view).selected_file_id.clone();
    let effect = controller.apply(ReviewAction::ToggleFileViewed, view);
    assert_eq!(
        effect,
        ReviewEffect::FileViewedChanged {
            path: "src/b.rs".into(),
            viewed: false,
        }
    );
    assert_eq!(controller.snapshot(view).selected_file_id, before);

    controller.apply(ReviewAction::JumpTop, view);
    controller.apply(ReviewAction::ToggleFileViewed, view);
    controller.replace_files(files(), view);
    assert!(controller.snapshot(view).visible_files[0].compacted);
}

#[test]
fn reload_expands_a_viewed_file_whose_diff_changed_and_keeps_the_rest_viewed() {
    let view = viewport(80, 20);
    let files = || {
        vec![
            file("src/a.rs", None, 1),
            file("src/b.rs", None, 1),
            file("src/c.rs", None, 1),
        ]
    };
    let mut controller = ReviewController::new(files(), ReviewOptions::default());
    controller.apply(ReviewAction::ToggleFileViewed, view);
    controller.apply(ReviewAction::ToggleFileViewed, view);
    assert_eq!(controller.snapshot(view).viewed_files, 2);

    let mut reloaded = files();
    reloaded[0].hunks[0].lines[1].content = "rewritten by the agent".into();
    controller.replace_files(reloaded.clone(), view);
    let snapshot = controller.snapshot(view).clone();
    assert!(!snapshot.visible_files[0].compacted);
    assert!(snapshot.visible_files[0].changed_since_viewed);
    assert!(snapshot.visible_files[1].compacted);
    assert!(!snapshot.visible_files[1].changed_since_viewed);
    assert_eq!(snapshot.viewed_files, 1);
    // The stale mark is kept, so a restart still shows the file as changed.
    assert_eq!(
        controller.viewed_record().keys().collect::<Vec<_>>(),
        ["src/a.rs", "src/b.rs"]
    );

    let mut restarted = ReviewController::new(reloaded, ReviewOptions::default());
    restarted.restore_viewed(controller.viewed_record());
    let snapshot = restarted.snapshot(view).clone();
    assert!(snapshot.visible_files[0].changed_since_viewed);
    assert!(snapshot.visible_files[1].compacted);
    assert!(restarted.is_file_reviewed("file:src/b.rs->src/b.rs"));

    // Files that leave the diff are pruned from what gets saved.
    controller.replace_files(vec![file("src/b.rs", None, 1)], view);
    assert_eq!(
        controller.viewed_record().keys().collect::<Vec<_>>(),
        ["src/b.rs"]
    );
}

#[test]
fn test_compaction_is_reversible_and_enter_expands_only_the_selected_file() {
    let view = viewport(80, 12);
    let mut controller = ReviewController::new(
        vec![
            file("tests/alpha.rs", None, 2),
            file("src/beta_test.rs", None, 2),
            file("src/lib.rs", None, 2),
        ],
        ReviewOptions::default(),
    );

    controller.apply(ReviewAction::ToggleTestFiles, view);
    let compacted = controller.snapshot(view).clone();
    assert!(!compacted.visible_files[0].compacted);
    assert!(compacted.visible_files[1].compacted);
    assert!(compacted.visible_files[2].compacted);

    controller.apply(ReviewAction::JumpTop, view);
    controller.apply(ReviewAction::MoveFile(1), view);
    controller.apply(ReviewAction::ExpandSelectedFile, view);
    let expanded = controller.snapshot(view).clone();
    assert!(!expanded.visible_files[1].compacted);
    assert!(expanded.visible_files[2].compacted);

    controller.apply(ReviewAction::ToggleTestFiles, view);
    assert!(
        controller
            .snapshot(view)
            .visible_files
            .iter()
            .all(|file| !file.compacted)
    );
}

#[test]
fn reviewed_progress_advances_to_the_viewport_and_never_moves_backward() {
    let view = viewport(80, 6);
    let mut controller = ReviewController::new(
        vec![file("src/large.rs", None, 12)],
        ReviewOptions::default(),
    );
    let initial = controller.snapshot(view).clone();
    assert!(initial.reviewed_lines > 0);
    assert!(initial.reviewed_lines < initial.total_changed_lines);

    controller.apply(ReviewAction::JumpBottom, view);
    let completed = controller.snapshot(view).clone();
    assert_eq!(completed.reviewed_percent, 100);

    controller.apply(ReviewAction::JumpTop, view);
    let returned = controller.snapshot(view).clone();
    assert_eq!(returned.reviewed_lines, completed.reviewed_lines);
    assert_eq!(returned.reviewed_percent, 100);
}

#[test]
fn filtering_and_test_compaction_preserve_and_advance_progress() {
    let view = viewport(80, 6);
    let mut controller = ReviewController::new(
        vec![file("src/lib.rs", None, 8), file("tests/lib.rs", None, 8)],
        ReviewOptions::default(),
    );
    let before = controller.snapshot(view).reviewed_lines;
    controller.apply(ReviewAction::SetFilter("tests".into()), view);
    let filtered = controller.snapshot(view).reviewed_lines;
    assert!(filtered >= before);

    controller.apply(ReviewAction::ToggleTestFiles, view);
    let compacted = controller.snapshot(view).clone();
    assert_eq!(compacted.reviewed_percent, 100);

    controller.apply(ReviewAction::ToggleTestFiles, view);
    assert_eq!(controller.snapshot(view).reviewed_percent, 100);
}

#[test]
fn replacement_keeps_reviewed_identities_and_leaves_new_lines_unreviewed() {
    let view = viewport(80, 1);
    let mut controller =
        ReviewController::new(vec![file("src/lib.rs", None, 2)], ReviewOptions::default());
    controller.apply(ReviewAction::JumpBottom, view);
    assert_eq!(controller.snapshot(view).reviewed_percent, 100);

    controller.replace_files(vec![file("src/lib.rs", None, 3)], view);
    let with_new_hunk = controller.snapshot(view).clone();
    assert_eq!(with_new_hunk.total_changed_lines, 6);
    assert_eq!(with_new_hunk.reviewed_lines, 4);
    assert_eq!(with_new_hunk.reviewed_percent, 66);

    controller.replace_files(vec![file("src/lib.rs", None, 1)], view);
    let after_removal = controller.snapshot(view).clone();
    assert_eq!(after_removal.total_changed_lines, 2);
    assert_eq!(after_removal.reviewed_lines, 2);
    assert_eq!(after_removal.reviewed_percent, 100);
}

#[test]
fn split_progress_counts_both_changed_sides() {
    let view = viewport(180, 4);
    let mut controller = ReviewController::new(
        vec![file("src/split.rs", None, 8)],
        ReviewOptions {
            layout: LayoutMode::Split,
            ..ReviewOptions::default()
        },
    );

    let initial = controller.snapshot(view).clone();
    assert!(initial.reviewed_lines >= 2);
    assert!(initial.reviewed_lines < initial.total_changed_lines);

    controller.apply(ReviewAction::JumpBottom, view);
    assert_eq!(controller.snapshot(view).reviewed_percent, 100);
}
