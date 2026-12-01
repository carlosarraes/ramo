use std::path::PathBuf;

use ramo::core::input::LayoutMode;
use ramo::diff::model::{
    DiffFile, DiffLine, FileChangeKind, FileStats, Hunk, LineType, SourceSpec,
};
use ramo::lsp::position::{
    CursorRefusal, HeadCursor, cell_to_char, first_identifier, head_line, lsp_position,
    utf16_column,
};
use ramo::review::{
    ReviewAction, ReviewController, ReviewHit, ReviewOptions, ReviewPoint, ReviewSide, Viewport,
};

fn line(kind: LineType, content: &str, old: Option<u32>, new: Option<u32>) -> DiffLine {
    DiffLine {
        kind,
        content: content.into(),
        old_lineno: old,
        new_lineno: new,
        moved: None,
    }
}

fn python_file() -> DiffFile {
    DiffFile {
        id: "file:app/load.py".into(),
        path: "app/load.py".into(),
        previous_path: None,
        summary: None,
        agent: None,
        patch: String::new(),
        hunks: vec![Hunk {
            old_start: 10,
            new_start: 10,
            header: "@@ -10,3 +10,3 @@".into(),
            lines: vec![
                line(LineType::Context, "import os", Some(10), Some(10)),
                line(
                    LineType::Deletion,
                    "    old_value = load(path)",
                    Some(11),
                    None,
                ),
                line(
                    LineType::Addition,
                    "    new_value = load(path)",
                    None,
                    Some(11),
                ),
                line(LineType::Context, "\tprint(new_value)", Some(12), Some(12)),
            ],
        }],
        change_kind: FileChangeKind::Modified,
        is_binary: false,
        is_untracked: false,
        is_too_large: false,
        stats_truncated: false,
        language: Some("py".into()),
        stats: FileStats {
            additions: 1,
            deletions: 1,
        },
        old_source: SourceSpec::File(PathBuf::from("old")),
        new_source: SourceSpec::File(PathBuf::from("new")),
    }
}

fn controller(layout: LayoutMode) -> ReviewController {
    ReviewController::new(
        vec![python_file()],
        ReviewOptions {
            layout,
            ..ReviewOptions::default()
        },
    )
}

const VIEW: Viewport = Viewport {
    width: 160,
    height: 20,
};

/// Moves the cursor from the top until the selected row has these line numbers.
fn select(controller: &mut ReviewController, old: Option<u32>, new: Option<u32>) {
    controller.apply(ReviewAction::JumpTop, VIEW);
    for _ in 0..12 {
        let position = controller.snapshot(VIEW).selected_position.clone();
        if position
            .as_ref()
            .is_some_and(|position| position.old_line == old && position.new_line == new)
        {
            return;
        }
        controller.apply(ReviewAction::MoveCursor(1), VIEW);
    }
    panic!("no row with old {old:?} and new {new:?}");
}

#[test]
fn an_addition_maps_to_its_head_line_and_first_identifier() {
    let mut controller = controller(LayoutMode::Stack);
    select(&mut controller, None, Some(11));
    let cursor = controller.head_cursor(VIEW).unwrap();
    assert_eq!(cursor.path, "app/load.py");
    assert_eq!(cursor.line, 11);
    assert_eq!(cursor.content, "    new_value = load(path)");
    assert_eq!(cursor.click_cell, None);
    let position = lsp_position(&cursor);
    assert_eq!((position.line, position.character), (10, 4));
}

#[test]
fn a_context_line_uses_the_head_line_and_raw_text_with_tabs() {
    let mut controller = controller(LayoutMode::Stack);
    select(&mut controller, Some(12), Some(12));
    let cursor = controller.head_cursor(VIEW).unwrap();
    assert_eq!(cursor.line, 12);
    assert_eq!(cursor.content, "\tprint(new_value)");
    let position = lsp_position(&cursor);
    assert_eq!((position.line, position.character), (11, 1));
}

#[test]
fn a_deleted_line_is_refused() {
    let mut controller = controller(LayoutMode::Stack);
    select(&mut controller, Some(11), None);
    assert_eq!(
        controller.head_cursor(VIEW),
        Err(CursorRefusal::RemovedLine)
    );
    assert_eq!(
        CursorRefusal::RemovedLine.message("definition"),
        "no definition on a removed line"
    );
}

#[test]
fn split_view_follows_the_focused_side_of_a_changed_pair() {
    let mut controller = controller(LayoutMode::Split);
    controller.apply(ReviewAction::FocusSide(ReviewSide::Left), VIEW);
    // With the left side focused the paired row reports only its removed line.
    select(&mut controller, Some(11), None);
    assert_eq!(
        controller.head_cursor(VIEW),
        Err(CursorRefusal::RemovedLine)
    );
    controller.apply(ReviewAction::FocusSide(ReviewSide::Right), VIEW);
    let cursor = controller.head_cursor(VIEW).unwrap();
    assert_eq!(cursor.line, 11);
    assert_eq!(cursor.content, "    new_value = load(path)");
}

#[test]
fn split_view_context_maps_to_the_head_line_from_either_side() {
    let mut controller = controller(LayoutMode::Split);
    select(&mut controller, Some(10), Some(10));
    for side in [ReviewSide::Left, ReviewSide::Right] {
        controller.apply(ReviewAction::FocusSide(side), VIEW);
        assert_eq!(controller.head_cursor(VIEW).unwrap().line, 10);
    }
}

/// Finds the screen row showing the cursor and the first cell of its code text by clicking
/// along it, the way a reviewer would.
fn click_code_start(controller: &mut ReviewController) -> (u16, u16) {
    for y in 0..VIEW.height {
        for x in 0..VIEW.width {
            let Some(ReviewHit::Diff(point)) = controller.hit_test(ReviewPoint::new(x, y), VIEW)
            else {
                continue;
            };
            controller.note_click(point, VIEW);
            if controller.head_cursor(VIEW).unwrap().click_cell == Some(0) {
                return (x, y);
            }
            break;
        }
    }
    panic!("the cursor row has no clickable code");
}

#[test]
fn a_click_on_the_cursor_row_sets_the_column() {
    let mut controller = controller(LayoutMode::Stack);
    select(&mut controller, None, Some(11));
    let (x, y) = click_code_start(&mut controller);
    // `load` starts at character 16 of "    new_value = load(path)".
    let Some(ReviewHit::Diff(point)) = controller.hit_test(ReviewPoint::new(x + 17, y), VIEW)
    else {
        panic!("expected code under the click");
    };
    controller.note_click(point, VIEW);
    let cursor = controller.head_cursor(VIEW).unwrap();
    assert_eq!(cursor.click_cell, Some(17));
    let position = lsp_position(&cursor);
    assert_eq!((position.line, position.character), (10, 17));

    // Moving to another row drops back to the first identifier there.
    controller.apply(ReviewAction::MoveCursor(1), VIEW);
    let cursor = controller.head_cursor(VIEW).unwrap();
    assert_eq!(cursor.click_cell, None);
    assert_eq!(lsp_position(&cursor).character, 1);
}

#[test]
fn first_identifier_skips_keywords_and_respects_word_boundaries() {
    // Rule: `[\p{Alpha}_$][\p{Alnum}_$]*` starting at a word boundary, keywords skipped.
    assert_eq!(first_identifier("def load(path):"), Some(4));
    assert_eq!(first_identifier("    return self.value"), Some(16));
    assert_eq!(first_identifier("pub fn main() {"), Some(7));
    assert_eq!(first_identifier("export const $store = 1"), Some(13));
    assert_eq!(first_identifier("123abc + total"), Some(9));
    assert_eq!(first_identifier("// é héllo"), Some(3));
    assert_eq!(first_identifier("fn"), Some(0));
    assert_eq!(first_identifier("  {}"), None);
    assert_eq!(first_identifier(""), None);
}

#[test]
fn diff_lines_are_one_based_and_lsp_lines_zero_based() {
    let cursor = HeadCursor {
        path: "a.rs".into(),
        line: 1,
        content: "x".into(),
        click_cell: None,
    };
    assert_eq!(lsp_position(&cursor).line, 0);
    assert_eq!(head_line(None, Some(7)), Ok(7));
    assert_eq!(head_line(Some(7), None), Err(CursorRefusal::RemovedLine));
    assert_eq!(head_line(None, None), Err(CursorRefusal::NoCodeLine));
}

#[test]
fn columns_count_display_cells_in_and_utf16_units_out() {
    // Tabs render two cells wide.
    assert_eq!(cell_to_char("\tab", 0), 0);
    assert_eq!(cell_to_char("\tab", 1), 0);
    assert_eq!(cell_to_char("\tab", 2), 1);
    assert_eq!(cell_to_char("ab", 99), 1);
    // Wide characters take two cells; astral characters take two UTF-16 units.
    assert_eq!(cell_to_char("日本x", 2), 1);
    assert_eq!(utf16_column("é😀x", 2), 3);
    let cursor = HeadCursor {
        path: "a.ts".into(),
        line: 3,
        content: "😀 value".into(),
        click_cell: Some(3),
    };
    assert_eq!(lsp_position(&cursor).character, 3);
}
