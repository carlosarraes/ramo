use ramo::review_map::{ReviewMapAction, ReviewMapController, ReviewMapEffect, ReviewMapRow};
use ramo_core::review_map::{
    PatchCoverage, ReviewFileKind, ReviewMap, ReviewMapFile, ReviewMapGroup, ReviewMapIdentity,
    ReviewMapStatus, ReviewMapTotals,
};

#[test]
fn filtering_preserves_selection_expansion_and_reviewed_paths() {
    let mut controller = ReviewMapController::new(exact_map());
    controller.apply(ReviewMapAction::Move(2));
    controller.apply(ReviewMapAction::Expand);
    controller.apply(ReviewMapAction::Move(-1));
    let selected = controller.selected_id().unwrap().to_owned();
    controller.apply(ReviewMapAction::SetFilter("billing".into()));
    controller.mark_reviewed("src/billing/proration.ts");

    assert_eq!(controller.selected_id(), Some(selected.as_str()));
    assert!(controller.is_reviewed("src/billing/proration.ts"));
    assert_eq!(controller.filter(), "billing");
    assert_eq!(controller.reviewed_percent(), 50);
    controller.apply(ReviewMapAction::SetFilter(String::new()));
    assert!(controller.snapshot().rows.iter().any(|row| matches!(
        row,
        ReviewMapRow::Group {
            id,
            expanded: true,
            ..
        } if id == "group:head:tests"
    )));
}

#[test]
fn collapse_navigation_and_open_file_use_stable_ids() {
    let mut controller = ReviewMapController::new(exact_map());
    assert!(matches!(
        controller.snapshot().rows[0],
        ReviewMapRow::Group { expanded: true, .. }
    ));
    controller.apply(ReviewMapAction::Collapse);
    assert_eq!(controller.snapshot().rows.len(), 2);
    controller.apply(ReviewMapAction::Move(1));
    controller.apply(ReviewMapAction::Expand);
    controller.apply(ReviewMapAction::Move(1));

    assert_eq!(
        controller.apply(ReviewMapAction::OpenSelected),
        ReviewMapEffect::OpenFile {
            file_id: "file:head:tests/proration.test.ts".into()
        }
    );
}

#[test]
fn filtering_is_case_insensitive_and_reveals_matching_files() {
    let mut controller = ReviewMapController::new(exact_map());
    controller.apply(ReviewMapAction::SetFilter("PRORATION.TEST".into()));
    let snapshot = controller.snapshot();

    assert_eq!(snapshot.rows.len(), 2);
    assert!(matches!(
        &snapshot.rows[1],
        ReviewMapRow::File { path, .. } if path == "tests/proration.test.ts"
    ));
}

fn exact_map() -> ReviewMap {
    ReviewMap {
        schema_version: 1,
        identity: identity(),
        status: ReviewMapStatus::Ready,
        totals: ReviewMapTotals {
            files: 2,
            additions: 12,
            deletions: 3,
            authored: 1,
            tests: 1,
            ..ReviewMapTotals::default()
        },
        groups: vec![
            group(
                "group:head:src",
                "src/billing/",
                ReviewFileKind::Authored,
                &["file:head:src/billing/proration.ts"],
                false,
            ),
            group(
                "group:head:tests",
                "Tests",
                ReviewFileKind::Test,
                &["file:head:tests/proration.test.ts"],
                true,
            ),
        ],
        files: vec![
            file(
                "file:head:src/billing/proration.ts",
                "src/billing/proration.ts",
                ReviewFileKind::Authored,
                10,
                3,
            ),
            file(
                "file:head:tests/proration.test.ts",
                "tests/proration.test.ts",
                ReviewFileKind::Test,
                2,
                0,
            ),
        ],
        analysis: None,
    }
}

fn identity() -> ReviewMapIdentity {
    ReviewMapIdentity {
        repository: "Mondrio-App/mondrio-platform".into(),
        pull_request: 1914,
        base_sha: "base".into(),
        head_sha: "head".into(),
    }
}

fn group(
    id: &str,
    label: &str,
    kind: ReviewFileKind,
    file_ids: &[&str],
    collapsed_by_default: bool,
) -> ReviewMapGroup {
    ReviewMapGroup {
        id: id.into(),
        label: label.into(),
        kind,
        file_ids: file_ids.iter().map(|id| (*id).into()).collect(),
        additions: if kind == ReviewFileKind::Test { 2 } else { 10 },
        deletions: if kind == ReviewFileKind::Test { 0 } else { 3 },
        collapsed_by_default,
        insight: None,
    }
}

fn file(
    id: &str,
    path: &str,
    kind: ReviewFileKind,
    additions: usize,
    deletions: usize,
) -> ReviewMapFile {
    ReviewMapFile {
        id: id.into(),
        path: path.into(),
        previous_path: None,
        status: "modified".into(),
        additions,
        deletions,
        kind,
        owner: None,
        coverage: PatchCoverage::Full,
        insight: None,
        recommended_order: None,
    }
}
