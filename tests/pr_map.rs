use std::collections::{HashMap, VecDeque};
use std::io;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ramo::app::{App, AppScreen};
use ramo::config::ResolvedConfig;
use ramo::diff::parser::parse_unified_diff;
use ramo::pr_map::cache::MapCache;
use ramo::pr_map::chapters::{parse_response, validate_chapters};
use ramo::pr_map::forge::{
    detect_forge, detect_forge_with, hostname_from_ssh_g, parse_remote_url, resolve_ssh_hostname,
};
use ramo::pr_map::index::{build_hunk_refs, render_hunk_index};
use ramo::pr_map::model::{ChapterKind, Forge, Provider};
use ramo::pr_map::runner::{CliModelRunner, ModelRunner, PiModel};
use ramo::pr_map::{
    ChapterSession, MapError, MapRequest, PreparedMap, chapter_entries, chapter_files, prepare_map,
    render_json,
};
use ramo::process::command::{CommandExecutor, CommandRequest, CommandResult};
use ramo::review::Viewport;
use ramo::review_map::{ReviewMapAction, ReviewMapController, ReviewMapEffect, ReviewMapRow};
use ramo_core::review_map::{
    REVIEW_MAP_SCHEMA_VERSION, ReviewMap, ReviewMapIdentity, ReviewMapStatus, ReviewMapTotals,
};

const DIFF: &str = concat!(
    "diff --git a/src/model.rs b/src/model.rs\n",
    "--- a/src/model.rs\n",
    "+++ b/src/model.rs\n",
    "@@ -1,2 +1,3 @@\n",
    " struct A;\n",
    "+struct B;\n",
    " end\n",
    "@@ -10,2 +11,3 @@\n",
    " fn a() {}\n",
    "+fn b() {}\n",
    " end\n",
    "diff --git a/tests/model_test.rs b/tests/model_test.rs\n",
    "--- a/tests/model_test.rs\n",
    "+++ b/tests/model_test.rs\n",
    "@@ -1,1 +1,2 @@\n",
    " use x;\n",
    "+fn t() {}\n",
    "diff --git a/Cargo.lock b/Cargo.lock\n",
    "--- a/Cargo.lock\n",
    "+++ b/Cargo.lock\n",
    "@@ -5,1 +5,1 @@\n",
    "-version = 1\n",
    "+version = 2\n",
);

const GOOD_REPLY: &str = r#"{"chapters":[
 {"title":"Lockfile","why":"dependency bump","hunk_ids":["h4"],"kind":"mechanical"},
 {"title":"New types","why":"adds B","hunk_ids":["h1","h2"],"kind":"core"},
 {"title":"Tests","why":"covers B","hunk_ids":["h3"],"kind":"tests"}
]}"#;

fn ok(stdout: &str) -> io::Result<CommandResult> {
    Ok(CommandResult {
        code: Some(0),
        stdout: stdout.as_bytes().to_vec(),
        stderr: Vec::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        timed_out: false,
    })
}

/// Answers each command by its joined argv; unknown commands fail the test.
#[derive(Default)]
struct FakeForge {
    responses: HashMap<String, String>,
    missing: Vec<&'static str>,
    calls: Vec<String>,
}

impl FakeForge {
    fn github(head: &str) -> Self {
        let mut forge = Self::default();
        forge.respond(
            "git remote -v",
            "origin\tgit@github.com:owner/repo.git (fetch)\norigin\tgit@github.com:owner/repo.git (push)\n",
        );
        forge.respond("gh api user --jq .login", "reviewer\n");
        forge.respond(
            "gh repo view --json nameWithOwner,url",
            r#"{"nameWithOwner":"owner/repo","url":"https://github.com/owner/repo"}"#,
        );
        forge.respond(
            "gh pr view 7 --json number,title,body,url,author,baseRefName,baseRefOid,headRefName,headRefOid",
            &format!(
                r#"{{"number":7,"title":"Add B","body":"Adds struct B","url":"https://github.com/owner/repo/pull/7","author":{{"login":"author"}},"baseRefName":"main","baseRefOid":"base1","headRefName":"feature","headRefOid":"{head}"}}"#
            ),
        );
        forge.respond("gh pr diff 7 --color=never", DIFF);
        forge
    }

    fn bitbucket() -> Self {
        let mut forge = Self::default();
        forge.respond(
            "git remote -v",
            "origin\thttps://user@bitbucket.org/team/service.git (fetch)\n",
        );
        forge.respond(
            "bt pr view 7 -o json",
            r#"{"pull_request":{"title":"Add B","description":"Adds struct B","source":{"commit":{"hash":"abcdef123456"},"branch":{"name":"feature"}},"destination":{"branch":{"name":"main"}}}}"#,
        );
        forge.respond("bt pr diff 7 --no-color --include-tests", DIFF);
        forge
    }

    fn respond(&mut self, argv: &str, stdout: &str) {
        self.responses.insert(argv.to_owned(), stdout.to_owned());
    }
}

impl CommandExecutor for FakeForge {
    fn execute(&mut self, request: CommandRequest) -> io::Result<CommandResult> {
        let argv = request
            .argv
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        if self.missing.contains(&argv[0].as_str()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "missing"));
        }
        let joined = argv.join(" ");
        self.calls.push(joined.clone());
        if let Some(stdout) = self.responses.get(&joined) {
            return ok(stdout);
        }
        // Unscripted `ssh -G <host>` behaves like OpenSSH: print hostname <host> and exit 0.
        // Scripted aliases override this. Other unexpected commands still fail the test.
        if argv.first().map(String::as_str) == Some("ssh")
            && argv.get(1).map(String::as_str) == Some("-G")
        {
            let host = argv.get(2).map(String::as_str).unwrap_or("");
            return ok(&format!("hostname {host}\n"));
        }
        panic!("unexpected command: {joined}");
    }
}

/// Returns scripted replies and records every prompt.
#[derive(Default)]
struct FakeModel {
    replies: VecDeque<Result<String, MapError>>,
    prompts: Vec<String>,
}

impl FakeModel {
    fn replying(replies: &[&str]) -> Self {
        Self {
            replies: replies
                .iter()
                .map(|reply| Ok((*reply).to_owned()))
                .collect(),
            prompts: Vec::new(),
        }
    }
}

impl ModelRunner for FakeModel {
    fn complete(&mut self, prompt: &str) -> Result<String, MapError> {
        self.prompts.push(prompt.to_owned());
        self.replies.pop_front().expect("unexpected model call")
    }
}

fn request(refresh: bool) -> MapRequest {
    MapRequest {
        number: 7,
        provider: Provider::Pi,
        refresh,
    }
}

fn prepare(
    forge: &mut FakeForge,
    model: &mut FakeModel,
    cache: Option<&MapCache>,
    refresh: bool,
) -> (Result<PreparedMap, MapError>, Vec<String>) {
    let mut status = Vec::new();
    let result = prepare_map(request(refresh), forge, model, cache, &mut |line| {
        status.push(line.to_owned())
    });
    (result, status)
}

fn hunk_refs() -> Vec<ramo::pr_map::model::HunkRef> {
    build_hunk_refs(&parse_unified_diff(DIFF))
}

fn remotes(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, url)| ((*name).to_owned(), (*url).to_owned()))
        .collect()
}

// Forge detection

#[test]
fn remote_urls_parse_for_github_and_bitbucket_in_ssh_and_https_forms() {
    let cases = [
        ("git@github.com:owner/repo.git", "github.com", "owner/repo"),
        (
            "https://github.com/owner/repo.git",
            "github.com",
            "owner/repo",
        ),
        ("https://github.com/owner/repo", "github.com", "owner/repo"),
        (
            "ssh://git@github.com:22/owner/repo.git",
            "github.com",
            "owner/repo",
        ),
        (
            "git@bitbucket.org:team/service.git",
            "bitbucket.org",
            "team/service",
        ),
        (
            "https://someone@bitbucket.org/team/service.git",
            "bitbucket.org",
            "team/service",
        ),
    ];
    for (url, host, slug) in cases {
        assert_eq!(
            parse_remote_url(url),
            Some((host.to_owned(), slug.to_owned())),
            "{url}"
        );
        let forge = detect_forge(&remotes(&[("origin", url)])).unwrap();
        let expected = if host == "github.com" {
            Forge::Github
        } else {
            Forge::Bitbucket
        };
        assert_eq!(forge.forge, expected, "{url}");
        assert_eq!(forge.slug, slug);
    }
}

#[test]
fn origin_is_preferred_over_earlier_remotes() {
    let forge = detect_forge(&remotes(&[
        ("fork", "git@bitbucket.org:me/service.git"),
        ("origin", "git@github.com:owner/repo.git"),
    ]))
    .unwrap();
    assert_eq!(forge.remote, "origin");
    assert_eq!(forge.forge, Forge::Github);
}

#[test]
fn without_origin_the_first_remote_is_used() {
    let forge = detect_forge(&remotes(&[
        ("upstream", "https://bitbucket.org/team/service.git"),
        ("mine", "git@github.com:me/repo.git"),
    ]))
    .unwrap();
    assert_eq!(forge.remote, "upstream");
    assert_eq!(forge.forge, Forge::Bitbucket);
}

#[test]
fn unknown_hosts_and_missing_remotes_are_clear_errors() {
    let error = detect_forge(&remotes(&[("origin", "git@gitlab.com:owner/repo.git")]))
        .unwrap_err()
        .to_string();
    assert!(error.contains("gitlab.com"), "{error}");
    assert!(error.contains("github.com and bitbucket.org"), "{error}");

    let error = detect_forge(&[]).unwrap_err().to_string();
    assert!(error.contains("no git remote"), "{error}");
}

#[test]
fn ssh_g_output_reads_the_hostname_line_and_fails_closed() {
    let output = concat!(
        "host github-tenkaha\n",
        "user git\n",
        "hostname github.com\n",
        "port 22\n",
    );
    assert_eq!(hostname_from_ssh_g(output).as_deref(), Some("github.com"));
    assert_eq!(
        hostname_from_ssh_g("HostName SSH.GitHub.COM\n").as_deref(),
        Some("ssh.github.com")
    );
    assert_eq!(hostname_from_ssh_g("host github-tenkaha\nuser git\n"), None);
    assert_eq!(hostname_from_ssh_g("hostname\n"), None);
    assert_eq!(hostname_from_ssh_g(""), None);
}

#[test]
fn ssh_host_aliases_resolve_through_an_injected_resolver() {
    let listed = remotes(&[("origin", "git@github-tenkaha:apollo-brokers/monorepo.git")]);
    let mut resolved = Vec::new();
    let forge = detect_forge_with(&listed, |host| {
        resolved.push(host.to_owned());
        (host == "github-tenkaha").then(|| "github.com".to_owned())
    })
    .unwrap();
    assert_eq!(resolved, ["github-tenkaha"]);
    assert_eq!(forge.forge, Forge::Github);
    assert_eq!(forge.host, "github.com");
    assert_eq!(forge.slug, "apollo-brokers/monorepo");
    assert_eq!(forge.remote, "origin");

    let listed = remotes(&[("origin", "git@work-bb:team/service.git")]);
    let forge = detect_forge_with(&listed, |host| {
        (host == "work-bb").then(|| "bitbucket.org".to_owned())
    })
    .unwrap();
    assert_eq!(forge.forge, Forge::Bitbucket);
    assert_eq!(forge.host, "bitbucket.org");
    assert_eq!(forge.slug, "team/service");
}

#[test]
fn ssh_host_alias_resolution_fails_closed() {
    let listed = remotes(&[("origin", "git@github-tenkaha:owner/repo.git")]);
    let error = detect_forge_with(&listed, |_| None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("github-tenkaha"), "{error}");
    assert!(error.contains("github.com and bitbucket.org"), "{error}");

    let error = detect_forge_with(&listed, |_| Some("gitlab.com".to_owned()))
        .unwrap_err()
        .to_string();
    assert!(error.contains("github-tenkaha"), "{error}");

    let mut called = false;
    let forge = detect_forge_with(
        &remotes(&[("origin", "git@github.com:owner/repo.git")]),
        |_| {
            called = true;
            Some("should-not-run".to_owned())
        },
    )
    .unwrap();
    assert!(!called);
    assert_eq!(forge.forge, Forge::Github);
    assert_eq!(forge.host, "github.com");
}

#[test]
fn resolve_ssh_hostname_uses_the_executor_and_fails_closed() {
    let mut forge = FakeForge::default();
    forge.respond(
        "ssh -G github-tenkaha",
        "host github-tenkaha\nuser git\nhostname github.com\nport 22\n",
    );
    assert_eq!(
        resolve_ssh_hostname("github-tenkaha", &mut forge).as_deref(),
        Some("github.com")
    );
    assert_eq!(
        resolve_ssh_hostname("gitlab.com", &mut forge).as_deref(),
        Some("gitlab.com")
    );
    assert_eq!(resolve_ssh_hostname("bad host", &mut forge), None);
    assert_eq!(resolve_ssh_hostname("alias;rm", &mut forge), None);

    let mut forge = FakeForge::default();
    forge.respond("ssh -G broken", "host broken\n");
    assert_eq!(resolve_ssh_hostname("broken", &mut forge), None);
}

#[test]
fn github_ssh_host_alias_maps_through_gh_without_a_repo_flag() {
    let mut forge = FakeForge::github("head1");
    forge.respond(
        "git remote -v",
        "origin\tgit@github-tenkaha:apollo-brokers/monorepo.git (fetch)\norigin\tgit@github-tenkaha:apollo-brokers/monorepo.git (push)\n",
    );
    forge.respond(
        "ssh -G github-tenkaha",
        "host github-tenkaha\nuser git\nhostname github.com\n",
    );
    // gh is left as in FakeForge::github: no -R flag. It already resolves the repo in a Limit
    // checkout (`gh pr view` works against github.com there).
    let mut model = FakeModel::replying(&[GOOD_REPLY]);
    let (result, status) = prepare(&mut forge, &mut model, None, false);
    let prepared = result.unwrap();
    assert_eq!(prepared.map.forge, Forge::Github);
    assert_eq!(prepared.map.repository, "owner/repo");
    assert!(
        forge
            .calls
            .iter()
            .any(|call| call == "ssh -G github-tenkaha")
    );
    assert!(
        forge
            .calls
            .iter()
            .any(|call| call.starts_with("gh pr view 7 "))
    );
    assert!(!forge.calls.iter().any(|call| call.contains(" -R ")));
    assert_eq!(status, ["mapping GitHub PR #7 with pi..."]);
}

#[test]
fn unknown_forge_from_the_repository_fails_before_any_model_call() {
    let mut forge = FakeForge::default();
    forge.respond(
        "git remote -v",
        "origin\thttps://gitlab.com/a/b.git (fetch)\n",
    );
    let mut model = FakeModel::default();
    let (result, _) = prepare(&mut forge, &mut model, None, false);
    assert!(matches!(result, Err(MapError::UnknownForge { .. })));
    assert!(model.prompts.is_empty());
}

#[test]
fn missing_gh_or_bt_names_the_tool() {
    let mut forge = FakeForge::github("head1");
    forge.missing.push("gh");
    let (result, _) = prepare(&mut forge, &mut FakeModel::default(), None, false);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("`gh` was not found"), "{error}");

    let mut forge = FakeForge::bitbucket();
    forge.missing.push("bt");
    let (result, _) = prepare(&mut forge, &mut FakeModel::default(), None, false);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("`bt` was not found"), "{error}");
}

#[test]
fn bitbucket_pull_requests_load_through_bt() {
    let mut forge = FakeForge::bitbucket();
    let mut model = FakeModel::replying(&[GOOD_REPLY]);
    let (result, status) = prepare(&mut forge, &mut model, None, false);
    let prepared = result.unwrap();
    assert_eq!(prepared.map.forge, Forge::Bitbucket);
    assert_eq!(prepared.map.repository, "team/service");
    assert_eq!(prepared.map.head_sha, "abcdef123456");
    assert_eq!(prepared.map.base_ref, "main");
    assert!(model.prompts[0].contains("Adds struct B"));
    assert_eq!(status, ["mapping Bitbucket PR #7 with pi..."]);
    // `bt pr diff` leaves test files out unless asked, which would leave no tests chapter.
    assert!(
        forge
            .calls
            .contains(&"bt pr diff 7 --no-color --include-tests".to_owned())
    );
    assert!(model.prompts[0].contains("tests/model_test.rs"));
    assert!(
        prepared
            .map
            .chapters
            .iter()
            .any(|chapter| chapter.kind == ChapterKind::Tests)
    );
}

// Chapter validation and coverage

fn assert_every_hunk_once(chapters: &[ramo::pr_map::model::Chapter]) {
    let mut seen = chapters
        .iter()
        .flat_map(|chapter| chapter.hunk_ids.clone())
        .collect::<Vec<_>>();
    seen.sort();
    assert_eq!(seen, ["h1", "h2", "h3", "h4"]);
}

#[test]
fn chapters_cover_every_hunk_exactly_once_with_mechanical_last() {
    let chapters = validate_chapters(parse_response(GOOD_REPLY).unwrap(), &hunk_refs());
    assert_every_hunk_once(&chapters);
    let titles = chapters
        .iter()
        .map(|c| c.title.as_str())
        .collect::<Vec<_>>();
    assert_eq!(titles, ["New types", "Tests", "Lockfile"]);
    let ids = chapters.iter().map(|c| c.id.as_str()).collect::<Vec<_>>();
    assert_eq!(ids, ["c1", "c2", "c3"]);
    assert_eq!(chapters[2].kind, ChapterKind::Mechanical);
}

#[test]
fn duplicates_stay_in_their_first_chapter_and_unknown_ids_are_dropped() {
    let reply = r#"{"chapters":[
        {"title":"Core","why":"x","hunk_ids":["h1","h2","h1"],"kind":"core"},
        {"title":"Again","why":"y","hunk_ids":["h2","h99","nope"],"kind":"support"},
        {"title":"Rest","why":"z","hunk_ids":["h3","h4"],"kind":"tests"}
    ]}"#;
    let chapters = validate_chapters(parse_response(reply).unwrap(), &hunk_refs());
    assert_every_hunk_once(&chapters);
    assert_eq!(chapters[0].hunk_ids, ["h1", "h2"]);
    assert!(
        chapters.iter().all(|chapter| chapter.title != "Again"),
        "a chapter left empty by dedupe is dropped"
    );
}

#[test]
fn unlisted_hunks_go_to_a_final_other_chapter() {
    let reply = r#"{"chapters":[{"title":"Core","why":"x","hunk_ids":["h2"],"kind":"weird"}]}"#;
    let chapters = validate_chapters(parse_response(reply).unwrap(), &hunk_refs());
    assert_every_hunk_once(&chapters);
    assert_eq!(chapters[0].kind, ChapterKind::Support, "unknown kind");
    let other = chapters.last().unwrap();
    assert_eq!(other.title, "Other");
    assert_eq!(other.kind, ChapterKind::Support);
    assert_eq!(other.hunk_ids, ["h1", "h3", "h4"]);
}

#[test]
fn fenced_json_with_prose_is_parsed() {
    let reply = format!("Here is the map:\n```json\n{GOOD_REPLY}\n```\nHope it helps {{:}}");
    let chapters = validate_chapters(parse_response(&reply).unwrap(), &hunk_refs());
    assert_eq!(chapters.len(), 3);
}

#[test]
fn invalid_json_is_retried_once_then_succeeds() {
    let mut forge = FakeForge::github("head1");
    let mut model = FakeModel::replying(&["sorry, no json", GOOD_REPLY]);
    let (result, _) = prepare(&mut forge, &mut model, None, false);
    assert_eq!(result.unwrap().map.chapters.len(), 3);
    assert_eq!(model.prompts.len(), 2);
    assert!(model.prompts[1].contains("could not be used"));
}

#[test]
fn invalid_json_twice_is_a_clear_error() {
    let mut forge = FakeForge::github("head1");
    let mut model = FakeModel::replying(&["nope", r#"{"wrong":1}"#]);
    let (result, _) = prepare(&mut forge, &mut model, None, false);
    let error = result.unwrap_err();
    assert!(matches!(error, MapError::InvalidModelReply { .. }));
    assert!(error.to_string().contains("after one retry"), "{error}");
    assert_eq!(model.prompts.len(), 2);
}

#[test]
fn model_process_failure_reports_the_stderr_tail() {
    struct Failing(Vec<CommandRequest>);
    impl CommandExecutor for Failing {
        fn execute(&mut self, request: CommandRequest) -> io::Result<CommandResult> {
            self.0.push(request);
            Ok(CommandResult {
                code: Some(3),
                stdout: Vec::new(),
                stderr: b"cs: no account has quota left".to_vec(),
                stdout_truncated: false,
                stderr_truncated: false,
                timed_out: false,
            })
        }
    }
    let mut runner = CliModelRunner::new(Provider::Claude, Failing(Vec::new()));
    let error = runner.complete("prompt").unwrap_err().to_string();
    assert!(error.contains("status 3"), "{error}");
    assert!(error.contains("no account has quota left"), "{error}");

    struct Missing;
    impl CommandExecutor for Missing {
        fn execute(&mut self, _request: CommandRequest) -> io::Result<CommandResult> {
            Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
        }
    }
    let error = CliModelRunner::new(Provider::Codex, Missing)
        .complete("prompt")
        .unwrap_err()
        .to_string();
    assert!(error.contains("`cx` was not found"), "{error}");
}

#[test]
fn model_runner_sends_the_prompt_on_stdin_through_cs_and_cx() {
    #[derive(Default)]
    struct Recording(Vec<CommandRequest>);
    impl CommandExecutor for Recording {
        fn execute(&mut self, request: CommandRequest) -> io::Result<CommandResult> {
            self.0.push(request);
            ok("{}")
        }
    }
    let mut claude = CliModelRunner::new(Provider::Claude, Recording::default());
    claude.complete("the prompt").unwrap();
    let mut codex = CliModelRunner::new(Provider::Codex, Recording::default());
    codex.complete("the prompt").unwrap();
    let (argv, stdin) = only_request(claude);
    assert_eq!(
        argv,
        [
            "cs",
            "run",
            "-p",
            "--output-format",
            "text",
            "--tools",
            "",
            "--strict-mcp-config"
        ]
    );
    assert_eq!(stdin, b"the prompt");
    let (argv, stdin) = only_request(codex);
    assert_eq!(&argv[..4], ["cx", "run", "--", "exec"]);
    assert!(argv.contains(&"--skip-git-repo-check".to_owned()));
    assert_eq!(argv.last().unwrap(), "-");
    assert_eq!(stdin, b"the prompt");

    fn only_request(runner: CliModelRunner<Recording>) -> (Vec<String>, Vec<u8>) {
        let request = runner.into_executor().0.remove(0);
        (
            request
                .argv
                .iter()
                .map(|part| part.to_string_lossy().into_owned())
                .collect(),
            request.stdin.unwrap(),
        )
    }
}

#[test]
fn the_default_pi_runner_sends_the_prompt_on_stdin_with_no_tools() {
    #[derive(Default)]
    struct Recording(Vec<CommandRequest>);
    impl CommandExecutor for Recording {
        fn execute(&mut self, request: CommandRequest) -> io::Result<CommandResult> {
            self.0.push(request);
            ok("{}")
        }
    }
    let mut pi = CliModelRunner::new(Provider::Pi, Recording::default());
    pi.complete("the prompt").unwrap();
    let request = pi.into_executor().0.remove(0);
    let argv = request
        .argv
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(&argv[..2], ["pi", "-p"]);
    for pair in [
        ["--provider", "opencode-go"],
        ["--model", "deepseek-v4.1-flash"],
        ["--thinking", "high"],
    ] {
        assert!(argv.windows(2).any(|window| window == pair), "{argv:?}");
    }
    for flag in ["--no-tools", "--no-session", "--no-mcp", "--no-extensions"] {
        assert!(argv.iter().any(|part| part == flag), "{flag}: {argv:?}");
    }
    assert!(!argv.iter().any(|part| part == "cs"), "{argv:?}");
    assert_eq!(request.stdin.unwrap(), b"the prompt");
    // Chapter JSON for a large PR can outgrow pi's note-sized default cap.
    assert_eq!(request.limits.unwrap().stdout_bytes, 2 * 1024 * 1024);
}

#[test]
fn the_pi_runner_uses_the_configured_ask_model() {
    let runner = CliModelRunner::new(Provider::Pi, ()).with_pi_model(PiModel {
        provider: "openai-codex".into(),
        model: "gpt-5.6-luna".into(),
        thinking: "low".into(),
    });
    let request = runner.pi_request("p");
    assert_eq!(request.provider, "openai-codex");
    assert_eq!(request.model, "gpt-5.6-luna");
    assert_eq!(request.thinking, "low");
}

#[test]
fn pi_failures_name_pi() {
    struct Failing;
    impl CommandExecutor for Failing {
        fn execute(&mut self, _request: CommandRequest) -> io::Result<CommandResult> {
            Ok(CommandResult {
                code: Some(1),
                stdout: Vec::new(),
                stderr: b"network is unreachable".to_vec(),
                stdout_truncated: false,
                stderr_truncated: false,
                timed_out: false,
            })
        }
    }
    let error = CliModelRunner::new(Provider::Pi, Failing)
        .complete("prompt")
        .unwrap_err()
        .to_string();
    assert!(error.contains("mapping with pi failed"), "{error}");
    assert!(error.contains("network is unreachable"), "{error}");

    struct Missing;
    impl CommandExecutor for Missing {
        fn execute(&mut self, _request: CommandRequest) -> io::Result<CommandResult> {
            Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
        }
    }
    let error = CliModelRunner::new(Provider::Pi, Missing)
        .complete("prompt")
        .unwrap_err()
        .to_string();
    assert!(error.contains("`pi` was not found"), "{error}");
}

fn generated_diff(path: &str, hunks: usize, lines: usize) -> String {
    let mut diff = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n");
    for hunk in 0..hunks {
        let start = hunk * 100 + 1;
        diff.push_str(&format!("@@ -{start},0 +{start},{lines} @@\n"));
        for line in 0..lines {
            diff.push_str(&format!(
                "+let value_{hunk}_{line} = compute_something_long({line});\n"
            ));
        }
    }
    diff
}

#[test]
fn the_hunk_index_fits_generous_budgets_untouched() {
    let files = parse_unified_diff(DIFF);
    let refs = build_hunk_refs(&files);
    let index = render_hunk_index(&files, &refs, 1 << 20);
    assert!(index.contains("### h1 src/model.rs @@ -1,2 +1,3 @@ +1 -0\n+struct B;"));
    assert!(index.contains("### h4 Cargo.lock @@ -5,1 +5,1 @@ +1 -1\n-version = 1\n+version = 2"));
}

#[test]
fn the_hunk_index_truncates_excerpts_before_dropping_them() {
    let files = parse_unified_diff(&generated_diff("src/big.rs", 1, 200));
    let refs = build_hunk_refs(&files);
    let index = render_hunk_index(&files, &refs, 1_000);
    assert!(index.len() <= 1_000, "{}", index.len());
    assert!(index.contains("+let value_0_0"));
    assert!(index.contains("…"));
    assert!(!index.contains("excerpt omitted"));
}

#[test]
fn the_hunk_index_drops_excerpts_of_the_largest_files_first() {
    let diff = generated_diff("src/big.rs", 40, 4) + &generated_diff("src/small.rs", 1, 1);
    let files = parse_unified_diff(&diff);
    let refs = build_hunk_refs(&files);
    let budget = 3_000;
    let index = render_hunk_index(&files, &refs, budget);
    assert!(index.len() <= budget, "{}", index.len());
    assert!(index.contains("### h40 src/big.rs"), "metadata stays");
    assert!(index.contains("### h41 src/small.rs @@ -1,0 +1,1 @@ +1 -0\n+let value_0_0"));
    assert!(
        !index.contains("+let value_39"),
        "big file excerpts are dropped"
    );
}

// Cache

fn cache() -> (tempfile::TempDir, MapCache) {
    let directory = tempfile::tempdir().unwrap();
    let cache = MapCache::new(directory.path().join("maps"));
    (directory, cache)
}

#[test]
fn a_second_run_for_the_same_head_reuses_the_cached_map() {
    let (_directory, cache) = cache();
    let mut model = FakeModel::replying(&[GOOD_REPLY]);
    let (first, status) = prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        false,
    );
    let first = first.unwrap();
    assert!(first.generated);
    assert_eq!(status, ["mapping GitHub PR #7 with pi..."]);
    assert!(
        cache
            .map_path("owner/repo", 7, "head1")
            .ends_with("owner_repo-7-head1.json")
    );

    let (second, status) = prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        false,
    );
    let second = second.unwrap();
    assert!(!second.generated);
    assert!(status.is_empty(), "cache hits print no mapping status");
    assert_eq!(second.map, first.map);
    assert_eq!(model.prompts.len(), 1);
}

#[test]
fn maps_cached_by_claude_or_codex_are_still_reused() {
    for old_provider in ["claude", "codex"] {
        let (_directory, cache) = cache();
        let mut model = FakeModel::replying(&[GOOD_REPLY]);
        let first = prepare(
            &mut FakeForge::github("head1"),
            &mut model,
            Some(&cache),
            false,
        )
        .0
        .unwrap();
        let path = cache.map_path("owner/repo", 7, "head1");
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["provider"] = old_provider.into();
        std::fs::write(&path, json.to_string()).unwrap();

        let (second, status) = prepare(
            &mut FakeForge::github("head1"),
            &mut model,
            Some(&cache),
            false,
        );
        let second = second.unwrap();
        assert!(!second.generated);
        assert!(status.is_empty());
        assert_eq!(second.map.provider.name(), old_provider);
        assert_eq!(second.map.chapters, first.map.chapters);
        assert_eq!(model.prompts.len(), 1);
    }
}

#[test]
fn a_new_head_or_refresh_calls_the_model_again() {
    let (_directory, cache) = cache();
    let mut model = FakeModel::replying(&[GOOD_REPLY, GOOD_REPLY, GOOD_REPLY]);
    prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        false,
    )
    .0
    .unwrap();
    let moved = prepare(
        &mut FakeForge::github("head2"),
        &mut model,
        Some(&cache),
        false,
    )
    .0
    .unwrap();
    assert!(moved.generated);
    assert_eq!(model.prompts.len(), 2);
    let refreshed = prepare(
        &mut FakeForge::github("head2"),
        &mut model,
        Some(&cache),
        true,
    )
    .0
    .unwrap();
    assert!(refreshed.generated);
    assert_eq!(model.prompts.len(), 3);
}

#[test]
fn reviewed_marks_persist_for_the_same_head_and_reset_on_refresh() {
    let (_directory, cache) = cache();
    let mut model = FakeModel::replying(&[GOOD_REPLY, GOOD_REPLY]);
    let prepared = prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        false,
    )
    .0
    .unwrap();
    let session = ChapterSession {
        map: prepared.map,
        files: prepared.files,
        cache: Some(cache.clone()),
    };
    session.save_reviewed(&["c1".to_owned()]).unwrap();

    let again = prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        false,
    )
    .0
    .unwrap();
    assert_eq!(again.reviewed, ["c1"]);

    let refreshed = prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        true,
    )
    .0
    .unwrap();
    assert!(refreshed.reviewed.is_empty());
    let after = prepare(
        &mut FakeForge::github("head1"),
        &mut model,
        Some(&cache),
        false,
    )
    .0
    .unwrap();
    assert!(after.reviewed.is_empty());
}

// --json contract

#[test]
fn json_output_has_the_documented_shape() {
    let mut model = FakeModel::replying(&[GOOD_REPLY]);
    let prepared = prepare(&mut FakeForge::github("head1"), &mut model, None, false)
        .0
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(&render_json(&prepared.map)).unwrap();
    let mut keys = json
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    assert_eq!(
        keys,
        [
            "base_ref",
            "chapters",
            "forge",
            "generated_at",
            "head_sha",
            "hunks",
            "provider",
            "pull_request",
            "repository",
            "schema_version",
            "title"
        ]
    );
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["forge"], "github");
    assert_eq!(json["repository"], "owner/repo");
    assert_eq!(json["pull_request"], 7);
    assert_eq!(json["head_sha"], "head1");
    assert_eq!(json["base_ref"], "main");
    assert_eq!(json["provider"], "pi");
    assert_eq!(
        json["chapters"][0],
        serde_json::json!({
            "id": "c1",
            "title": "New types",
            "why": "adds B",
            "kind": "core",
            "hunk_ids": ["h1", "h2"]
        })
    );
    assert_eq!(
        json["hunks"][1],
        serde_json::json!({
            "id": "h2",
            "file": "src/model.rs",
            "previous_file": null,
            "hunk_index": 1,
            "old_start": 10,
            "old_lines": 2,
            "new_start": 11,
            "new_lines": 3,
            "additions": 1,
            "deletions": 0
        })
    );
}

// Review UI

fn prepared_map() -> PreparedMap {
    let mut model = FakeModel::replying(&[GOOD_REPLY]);
    prepare(&mut FakeForge::github("head1"), &mut model, None, false)
        .0
        .unwrap()
}

#[test]
fn chapter_files_keep_only_the_chapters_hunks_in_chapter_order() {
    let prepared = prepared_map();
    let files = chapter_files(&prepared.map, &prepared.files, "c1");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "src/model.rs");
    assert_eq!(files[0].hunks.len(), 2);

    let mut map = prepared.map.clone();
    map.chapters[0].hunk_ids = vec!["h3".into(), "h2".into()];
    let files = chapter_files(&map, &prepared.files, "c1");
    let paths = files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["tests/model_test.rs", "src/model.rs"]);
    assert_eq!(files[1].hunks.len(), 1);
    assert_eq!(files[1].hunks[0].new_start, 11);
    assert_eq!(files[1].stats.additions, 1);
}

fn empty_exact_map() -> ReviewMap {
    ReviewMap {
        schema_version: REVIEW_MAP_SCHEMA_VERSION,
        identity: ReviewMapIdentity {
            repository: "owner/repo".into(),
            pull_request: 7,
            base_sha: "base1".into(),
            head_sha: "head1".into(),
        },
        status: ReviewMapStatus::Ready,
        totals: ReviewMapTotals::default(),
        groups: Vec::new(),
        files: Vec::new(),
        analysis: None,
    }
}

fn chapter_controller() -> ReviewMapController {
    let mut controller = ReviewMapController::new(empty_exact_map());
    controller.attach_chapters(chapter_entries(&prepared_map().map), Vec::new(), "claude");
    controller
}

fn chapter_titles(controller: &ReviewMapController) -> Vec<(String, bool)> {
    controller
        .snapshot()
        .rows
        .iter()
        .filter_map(|row| match row {
            ReviewMapRow::Chapter {
                title, expanded, ..
            } => Some((title.clone(), *expanded)),
            _ => None,
        })
        .collect()
}

#[test]
fn chapter_list_collapses_mechanical_chapters_and_hides_tests_on_demand() {
    let mut controller = chapter_controller();
    assert_eq!(
        chapter_titles(&controller),
        [
            ("New types".to_owned(), true),
            ("Tests".to_owned(), true),
            ("Lockfile".to_owned(), false)
        ]
    );
    let rows = controller.snapshot().rows;
    assert!(matches!(
        &rows[1],
        ReviewMapRow::ChapterFile { path, hunks: 2, .. } if path == "src/model.rs"
    ));

    controller.apply(ReviewMapAction::ToggleTestChapters);
    let titles = chapter_titles(&controller);
    assert!(titles.iter().all(|(title, _)| title != "Tests"));
    assert!(controller.snapshot().chapters.unwrap().tests_hidden);
}

#[test]
fn marking_a_chapter_reviewed_reports_the_full_set_and_updates_progress() {
    let mut controller = chapter_controller();
    let effect = controller.apply(ReviewMapAction::ToggleChapterReviewed);
    assert_eq!(
        effect,
        ReviewMapEffect::ChapterReviewedChanged {
            reviewed: vec!["c1".into()]
        }
    );
    assert_eq!(controller.reviewed_percent(), 33);
    let effect = controller.apply(ReviewMapAction::ToggleChapterReviewed);
    assert_eq!(
        effect,
        ReviewMapEffect::ChapterReviewedChanged { reviewed: vec![] }
    );
}

#[test]
fn enter_on_a_chapter_or_its_file_opens_that_chapter() {
    let mut controller = chapter_controller();
    assert_eq!(
        controller.apply(ReviewMapAction::OpenSelected),
        ReviewMapEffect::OpenChapter {
            chapter_id: "c1".into(),
            path: None
        }
    );
    controller.apply(ReviewMapAction::Move(1));
    assert_eq!(
        controller.apply(ReviewMapAction::OpenSelected),
        ReviewMapEffect::OpenChapter {
            chapter_id: "c1".into(),
            path: Some("src/model.rs".into())
        }
    );
}

const VIEW: Viewport = Viewport {
    width: 120,
    height: 30,
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn the_review_ui_opens_on_chapters_and_filters_the_diff_to_the_selected_chapter() {
    let (_directory, cache) = cache();
    let prepared = prepared_map();
    let mut app = App::new_with_config(prepared.files.clone(), &ResolvedConfig::default(), false);
    app.attach_review_map(empty_exact_map(), true);
    app.attach_chapters(
        ChapterSession {
            map: prepared.map.clone(),
            files: prepared.files.clone(),
            cache: Some(cache.clone()),
        },
        Vec::new(),
    );
    assert_eq!(app.screen(), AppScreen::ReviewMap);
    let frame = app.render_to_string(120, 30);
    assert!(frame.contains("Chapters"), "{frame}");
    assert!(
        frame.contains("New types [core] 2 hunks — adds B"),
        "{frame}"
    );
    assert!(frame.contains("v reviewed"), "{frame}");

    app.handle_ui_key(key(KeyCode::Char('v')), VIEW);
    assert_eq!(cache.load_reviewed("owner/repo", 7, "head1"), ["c1"]);

    // Move past "New types" and its file row to the "Tests" chapter.
    app.handle_ui_key(key(KeyCode::Char('j')), VIEW);
    app.handle_ui_key(key(KeyCode::Char('j')), VIEW);
    app.handle_ui_key(key(KeyCode::Enter), VIEW);
    assert_eq!(app.screen(), AppScreen::Review);
    assert_eq!(app.active_chapter(), Some("c2"));
    let paths = app
        .review_controller
        .files()
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["tests/model_test.rs"]);
}
