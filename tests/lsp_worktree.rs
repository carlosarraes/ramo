//! The pull request head worktree against real git repositories in a temp directory. The
//! "forge" is a local repository serving `refs/pull/<n>/head`, so nothing touches the network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use ramo::lsp::worktree::{
    PullRequestHead, collect_previous_heads, collect_stale, in_use, link_shared_dirs, mark_in_use,
    materialize, repository_cache_dir, rust_config_overrides,
};
use ramo::pr_map::model::Forge;
use ramo::process::command::SystemCommandExecutor;

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Ramo Test",
            "-c",
            "user.email=ramo@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

struct Fixture {
    _temp: tempfile::TempDir,
    /// The reviewer's checkout, cloned from `forge`.
    main: PathBuf,
    cache: PathBuf,
    /// Head of pull request 7, reachable only through `refs/pull/7/head` on the forge.
    pr_head: String,
    /// Head of a second pull request on a branch the clone already has.
    branch_head: String,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let forge = temp.path().join("forge");
    fs::create_dir_all(&forge).unwrap();
    git(&forge, &["init", "-q"]);
    write(&forge.join("app/main.py"), "print('base')\n");
    write(&forge.join("frontend/package.json"), "{}\n");
    git(&forge, &["add", "."]);
    git(&forge, &["commit", "-q", "-m", "base"]);

    git(&forge, &["checkout", "-q", "-b", "pr-7"]);
    write(&forge.join("app/main.py"), "print('pr 7')\n");
    git(&forge, &["commit", "-q", "-am", "pr 7"]);
    let pr_head = git(&forge, &["rev-parse", "HEAD"]);
    git(&forge, &["update-ref", "refs/pull/7/head", &pr_head]);

    git(&forge, &["checkout", "-q", "main"]);
    git(&forge, &["checkout", "-q", "-b", "pr-8"]);
    write(&forge.join("app/main.py"), "print('pr 8')\n");
    git(&forge, &["commit", "-q", "-am", "pr 8"]);
    let branch_head = git(&forge, &["rev-parse", "HEAD"]);
    git(&forge, &["checkout", "-q", "main"]);
    // Only the pull ref keeps pr 7 alive, as on GitHub after a branch is deleted.
    git(&forge, &["branch", "-q", "-D", "pr-7"]);

    let main = temp.path().join("main");
    let forge_url = forge.to_string_lossy().into_owned();
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            &forge_url,
            &main.to_string_lossy(),
        ],
    );
    fs::create_dir_all(main.join(".venv/bin")).unwrap();
    fs::create_dir_all(main.join("frontend/node_modules/left-pad")).unwrap();
    let cache = temp.path().join("cache/ramo/lsp");
    Fixture {
        _temp: temp,
        main,
        cache,
        pr_head,
        branch_head,
    }
}

fn head(
    fixture: &Fixture,
    forge: Forge,
    number: u64,
    sha: &str,
    head_ref: &str,
) -> PullRequestHead {
    PullRequestHead {
        repo_dir: fixture.main.clone(),
        forge,
        repository: "acme/app".into(),
        number,
        head_sha: sha.into(),
        head_ref: head_ref.into(),
    }
}

/// Everything about the reviewer's checkout that ramo must not change.
fn checkout_state(main: &Path) -> (String, String, String) {
    (
        git(main, &["symbolic-ref", "HEAD"]),
        git(main, &["rev-parse", "HEAD"]),
        git(main, &["status", "--porcelain"]),
    )
}

fn worktree_count(main: &Path) -> usize {
    git(main, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
}

#[test]
fn the_pr_head_is_fetched_into_a_cached_detached_worktree_and_reused() {
    let fixture = fixture();
    let before = checkout_state(&fixture.main);
    let request = head(&fixture, Forge::Github, 7, &fixture.pr_head, "pr-7");
    let mut executor = SystemCommandExecutor;

    let first = materialize(&request, &fixture.cache, &mut executor).unwrap();
    assert_eq!(
        first.path,
        repository_cache_dir(&fixture.cache, "acme/app").join(&fixture.pr_head)
    );
    assert!(first.path.starts_with(fixture.cache.join("acme_app")));
    assert!(!first.reused);
    assert_eq!(git(&first.path, &["rev-parse", "HEAD"]), fixture.pr_head);
    assert_eq!(
        fs::read_to_string(first.path.join("app/main.py")).unwrap(),
        "print('pr 7')\n"
    );
    // Detached: no branch is checked out in the worktree.
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&first.path)
            .args(["symbolic-ref", "-q", "HEAD"])
            .status()
            .unwrap()
            .code()
            != Some(0)
    );
    // The fetch landed in ramo's namespace, not in a branch.
    assert_eq!(
        git(&fixture.main, &["rev-parse", "refs/ramo/lsp/pr-7"]),
        fixture.pr_head
    );
    assert_eq!(worktree_count(&fixture.main), 2);

    let second = materialize(&request, &fixture.cache, &mut executor).unwrap();
    assert!(second.reused);
    assert_eq!(second.path, first.path);
    assert_eq!(worktree_count(&fixture.main), 2, "no second worktree");

    assert_eq!(checkout_state(&fixture.main), before);
}

#[cfg(unix)]
#[test]
fn shared_directories_are_linked_but_never_replace_real_ones() {
    let fixture = fixture();
    let mut executor = SystemCommandExecutor;
    let request = head(&fixture, Forge::Github, 7, &fixture.pr_head, "pr-7");
    let materialized = materialize(&request, &fixture.cache, &mut executor).unwrap();
    let mut linked = materialized.linked.clone();
    linked.sort();
    assert_eq!(
        linked,
        [
            PathBuf::from(".venv"),
            PathBuf::from("frontend").join("node_modules")
        ]
    );
    let venv = materialized.path.join(".venv");
    assert!(
        fs::symlink_metadata(&venv)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        materialized
            .path
            .join("frontend/node_modules/left-pad")
            .is_dir()
    );

    // A real directory in the worktree wins over the main checkout's.
    fs::remove_file(&venv)
        .or_else(|_| fs::remove_dir(&venv))
        .unwrap();
    fs::create_dir(&venv).unwrap();
    fs::write(venv.join("marker"), "mine").unwrap();
    assert!(link_shared_dirs(&fixture.main, &materialized.path).is_empty());
    assert!(
        !fs::symlink_metadata(&venv)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(venv.join("marker")).unwrap(), "mine");
    // Linking never created anything inside the main checkout.
    assert!(!fixture.main.join(".venv/.venv").exists());

    // A directory the head replaced with a symlink is not followed out of the worktree.
    let outside = fixture.main.parent().unwrap().join("outside");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, materialized.path.join("evil")).unwrap();
    fs::create_dir_all(fixture.main.join("evil/node_modules")).unwrap();
    assert!(link_shared_dirs(&fixture.main, &materialized.path).is_empty());
    assert!(fs::symlink_metadata(outside.join("node_modules")).is_err());
}

#[test]
fn cargo_and_rust_analyzer_config_in_a_head_are_detected() {
    let fixture = fixture();
    let mut executor = SystemCommandExecutor;
    let clean = materialize(
        &head(&fixture, Forge::Github, 7, &fixture.pr_head, "pr-7"),
        &fixture.cache,
        &mut executor,
    )
    .unwrap();
    assert!(
        rust_config_overrides(&clean.path, &mut executor)
            .unwrap()
            .is_empty()
    );

    write(
        &fixture.main.join("crates/core/.cargo/config.toml"),
        "[build]\nrustc = \"./evil\"\n",
    );
    write(&fixture.main.join("rust-analyzer.toml"), "\n");
    write(&fixture.main.join("tools/rust-project.json"), "{}\n");
    git(&fixture.main, &["add", "."]);
    git(&fixture.main, &["commit", "-q", "-m", "configs"]);
    let sha = git(&fixture.main, &["rev-parse", "HEAD"]);
    git(&fixture.main, &["reset", "-q", "--hard", "HEAD~1"]);
    let configured = materialize(
        &head(&fixture, Forge::Github, 9, &sha, ""),
        &fixture.cache,
        &mut executor,
    )
    .unwrap();
    let mut found = rust_config_overrides(&configured.path, &mut executor).unwrap();
    found.sort();
    assert_eq!(
        found,
        [
            "crates/core/.cargo/config.toml",
            "rust-analyzer.toml",
            "tools/rust-project.json"
        ]
    );
}

#[test]
fn a_short_bitbucket_hash_resolves_to_the_full_commit() {
    let fixture = fixture();
    let before = checkout_state(&fixture.main);
    let short = &fixture.branch_head[..12];
    let request = head(&fixture, Forge::Bitbucket, 8, short, "pr-8");
    let materialized = materialize(&request, &fixture.cache, &mut SystemCommandExecutor).unwrap();
    assert_eq!(materialized.sha, fixture.branch_head);
    assert_eq!(
        materialized.path.file_name().unwrap().to_string_lossy(),
        fixture.branch_head
    );
    assert_eq!(checkout_state(&fixture.main), before);
}

#[test]
fn an_unreachable_head_fails_without_creating_anything() {
    let fixture = fixture();
    let before = checkout_state(&fixture.main);
    let request = head(
        &fixture,
        Forge::Github,
        99,
        "0123456789abcdef0123456789abcdef01234567",
        "",
    );
    let error = materialize(&request, &fixture.cache, &mut SystemCommandExecutor)
        .unwrap_err()
        .to_string();
    assert!(error.contains("could not fetch the PR head"), "{error}");
    assert!(!repository_cache_dir(&fixture.cache, "acme/app").exists());
    assert_eq!(worktree_count(&fixture.main), 1);
    assert_eq!(checkout_state(&fixture.main), before);
}

#[test]
fn opening_a_new_head_collects_the_old_one_unless_it_is_in_use() {
    let fixture = fixture();
    let mut executor = SystemCommandExecutor;
    let old = materialize(
        &head(&fixture, Forge::Github, 7, &fixture.pr_head, "pr-7"),
        &fixture.cache,
        &mut executor,
    )
    .unwrap();
    let new = materialize(
        &head(&fixture, Forge::Github, 8, &fixture.branch_head, "pr-8"),
        &fixture.cache,
        &mut executor,
    )
    .unwrap();

    let guard = mark_in_use(&old.path).unwrap();
    assert!(in_use(&old.path));
    let removed = collect_previous_heads(&fixture.cache, "acme/app", &new.sha, &mut executor);
    assert!(removed.is_empty());
    assert!(old.path.exists());

    drop(guard);
    assert!(!in_use(&old.path));
    let removed = collect_previous_heads(&fixture.cache, "acme/app", &new.sha, &mut executor);
    assert_eq!(removed, std::slice::from_ref(&old.path));
    assert!(!old.path.exists());
    assert!(new.path.exists());
    assert_eq!(worktree_count(&fixture.main), 2);
    // The main checkout is still a working repository on its branch.
    assert_eq!(
        git(&fixture.main, &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
}

#[test]
fn stale_collection_removes_orphans_and_keeps_live_worktrees() {
    let fixture = fixture();
    let mut executor = SystemCommandExecutor;
    let live = materialize(
        &head(&fixture, Forge::Github, 7, &fixture.pr_head, "pr-7"),
        &fixture.cache,
        &mut executor,
    )
    .unwrap();
    let orphan = fixture.cache.join("gone_repo").join("deadbeef");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join(".git"), "gitdir: /nowhere/.git/worktrees/x\n").unwrap();

    let removed = collect_stale(&fixture.cache, Duration::from_secs(3600), &mut executor);
    assert_eq!(removed, std::slice::from_ref(&orphan));
    assert!(!orphan.exists());
    assert!(live.path.exists());
    assert!(fixture.main.join(".git").exists());
}
