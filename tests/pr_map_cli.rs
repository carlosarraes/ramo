#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use assert_cmd::cargo::cargo_bin;
use ramo::cli::{Action, parse_from};
use ramo::pr_map::model::Provider;

#[test]
fn map_arguments_parse_with_defaults_and_flags() {
    let Action::Map(command) = parse_from(["ramo", "map", "12"], true).unwrap().action else {
        panic!("expected map");
    };
    assert_eq!(command.request.number, 12);
    assert_eq!(command.request.provider, Provider::Pi);
    assert!(!command.request.refresh);
    assert!(!command.json);

    let Action::Map(command) = parse_from(
        [
            "ramo",
            "map",
            "12",
            "--provider",
            "codex",
            "--refresh",
            "--json",
        ],
        true,
    )
    .unwrap()
    .action
    else {
        panic!("expected map");
    };
    assert_eq!(command.request.provider, Provider::Codex);
    assert!(command.request.refresh);
    assert!(command.json);

    let Action::Map(command) = parse_from(["ramo", "map", "12", "--provider", "claude"], true)
        .unwrap()
        .action
    else {
        panic!("expected map");
    };
    assert_eq!(command.request.provider, Provider::Claude);
}

fn script(directory: &Path, name: &str, body: &str) {
    let path = directory.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: std::path::PathBuf,
    path: String,
    cache: std::path::PathBuf,
    model_log: std::path::PathBuf,
}

fn fixture(remote: &str) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    for args in [vec!["init", "-q"], vec!["remote", "add", "origin", remote]] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
    }
    script(
        &bin,
        "gh",
        r#"case "$*" in
  "api user --jq .login") echo reviewer ;;
  "repo view --json nameWithOwner,url") echo '{"nameWithOwner":"owner/repo","url":"https://github.com/owner/repo"}' ;;
  "pr view 7 --json "*) echo '{"number":7,"title":"Add B","body":"","url":"u","author":{"login":"a"},"baseRefName":"main","baseRefOid":"b","headRefName":"f","headRefOid":"head1"}' ;;
  "pr diff 7 --color=never") printf '%s\n' 'diff --git a/src/a.rs b/src/a.rs' '--- a/src/a.rs' '+++ b/src/a.rs' '@@ -1,1 +1,2 @@' ' a' '+b' ;;
  *) echo "unexpected gh $*" >&2; exit 2 ;;
esac
"#,
    );
    let model_log = temp.path().join("model.log");
    for tool in ["pi", "cs"] {
        script(
            &bin,
            tool,
            &format!(
                "cat > /dev/null\necho \"{tool} $*\" >> '{}'\necho '{tool}: started' >&2\necho '{{\"chapters\":[{{\"title\":\"Core\",\"why\":\"adds b\",\"hunk_ids\":[\"h1\"],\"kind\":\"core\"}}]}}'\n",
                model_log.display()
            ),
        );
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let cache = temp.path().join("cache");
    Fixture {
        _temp: temp,
        repo,
        path,
        cache,
        model_log,
    }
}

fn run_map(fixture: &Fixture, extra: &[&str]) -> std::process::Output {
    Command::new(cargo_bin("ramo"))
        .args(["map", "7", "--json"])
        .args(extra)
        .current_dir(&fixture.repo)
        .env("PATH", &fixture.path)
        .env("XDG_CACHE_HOME", &fixture.cache)
        .env("XDG_CONFIG_HOME", fixture.cache.join("config"))
        .env("RAMO_DISABLE_UPDATE_NOTICE", "1")
        .output()
        .unwrap()
}

#[test]
fn json_mode_prints_the_map_and_caches_it_per_head() {
    let fixture = fixture("git@github.com:owner/repo.git");
    let first = run_map(&fixture, &[]);
    assert!(first.status.success(), "{first:?}");
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        stderr.contains("mapping GitHub PR #7 with pi..."),
        "{stderr}"
    );
    let calls = std::fs::read_to_string(&fixture.model_log).unwrap();
    assert!(
        calls.starts_with("pi -p --provider opencode-go --model deepseek-v4.1-flash "),
        "{calls}"
    );
    let json: serde_json::Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(json["chapters"][0]["title"], "Core");
    assert_eq!(json["hunks"][0]["file"], "src/a.rs");
    assert!(
        fixture
            .cache
            .join("ramo/maps/owner_repo-7-head1.json")
            .exists()
    );

    let second = run_map(&fixture, &[]);
    assert!(second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).is_empty());
    assert_eq!(second.stdout, first.stdout);
    let calls = std::fs::read_to_string(&fixture.model_log).unwrap();
    assert_eq!(calls.lines().count(), 1, "the cache hit skipped the model");

    let claude = run_map(&fixture, &["--refresh", "--provider", "claude"]);
    assert!(claude.status.success());
    assert!(
        String::from_utf8_lossy(&claude.stderr).contains("mapping GitHub PR #7 with claude..."),
        "{claude:?}"
    );
    let calls = std::fs::read_to_string(&fixture.model_log).unwrap();
    assert_eq!(calls.lines().count(), 2);
    assert!(
        calls.lines().nth(1).unwrap().starts_with("cs run -p "),
        "{calls}"
    );
}

#[test]
fn unsupported_forges_exit_non_zero_with_a_clear_message() {
    let fixture = fixture("git@gitlab.com:owner/repo.git");
    let output = run_map(&fixture, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gitlab.com"), "{stderr}");
    assert!(output.stdout.is_empty());
}
