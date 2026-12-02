use ramo::config::{ConfigPaths, ConfigResolver};
use ramo::core::input::{CommonOptions, LayoutMode, ReviewInput, VcsId};

#[test]
fn builtin_user_repo_command_and_cli_layers_merge_in_order() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    let repo = temp.path().join("repo/.ramo/config.toml");
    std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        "mode = \"stack\"\nshow_sidebar = false\nline_numbers = false\n",
    )
    .unwrap();
    std::fs::write(&repo, "line_numbers = true\n[diff]\nwrap_lines = true\n").unwrap();
    let input = ReviewInput::VcsDiff {
        range: None,
        staged: false,
        pathspecs: vec![],
        options: CommonOptions {
            mode: Some(LayoutMode::Split),
            ..Default::default()
        },
    };
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: Some(repo),
    })
    .resolve(&input)
    .unwrap();
    assert_eq!(resolved.mode, LayoutMode::Split);
    assert!(!resolved.show_sidebar);
    assert!(resolved.line_numbers);
    assert!(resolved.wrap_lines);
}

fn patch_input(options: CommonOptions) -> ReviewInput {
    ReviewInput::Patch {
        source: ramo::core::input::PatchSource::Stdin,
        options,
    }
}

#[test]
fn missing_configuration_defaults_to_unified() {
    let input = patch_input(CommonOptions::default());
    let resolved = ConfigResolver::new(ConfigPaths::default())
        .resolve(&input)
        .unwrap();
    assert_eq!(resolved.mode, LayoutMode::Stack);
}

#[test]
fn unified_configuration_selects_stack_renderer() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    std::fs::write(&user, "mode = \"unified\"\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert_eq!(resolved.mode, LayoutMode::Stack);
}

#[test]
fn repository_command_values_override_user_command_values() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    let repo = temp.path().join("repo.toml");
    std::fs::write(&user, "[patch]\nwrap_lines = false\n").unwrap();
    std::fs::write(&repo, "[patch]\nwrap_lines = true\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: Some(repo),
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert!(resolved.wrap_lines);
}

#[test]
fn explicit_false_cli_value_overrides_true_config_value() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    std::fs::write(&user, "line_numbers = true\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions {
        line_numbers: Some(false),
        ..Default::default()
    }))
    .unwrap();
    assert!(!resolved.line_numbers);
}

#[test]
fn malformed_and_unknown_config_errors_name_the_file_and_key() {
    let temp = tempfile::tempdir().unwrap();
    let malformed = temp.path().join("malformed.toml");
    std::fs::write(&malformed, "mode = [\n").unwrap();
    let malformed_error = ConfigResolver::new(ConfigPaths {
        user: Some(malformed.clone()),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap_err();
    assert!(
        malformed_error
            .to_string()
            .contains(&malformed.display().to_string())
    );

    let unknown = temp.path().join("unknown.toml");
    std::fs::write(&unknown, "menu_bar = true\n").unwrap();
    let unknown_error = ConfigResolver::new(ConfigPaths {
        user: Some(unknown.clone()),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap_err();
    let message = unknown_error.to_string();
    assert!(message.contains(&unknown.display().to_string()));
    assert!(message.contains("menu_bar"));
}

#[test]
fn missing_files_are_ignored() {
    let temp = tempfile::tempdir().unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(temp.path().join("absent-user.toml")),
        repo: Some(temp.path().join("absent-repo.toml")),
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert_eq!(resolved.mode, LayoutMode::Stack);
    assert_eq!(resolved.theme, "auto");
    assert!(resolved.line_numbers);
}

#[test]
fn discovery_chooses_the_nearest_repository_config() {
    let temp = tempfile::tempdir().unwrap();
    let outer = temp.path().join(".ramo/config.toml");
    let inner_root = temp.path().join("nested/project");
    let inner = inner_root.join(".ramo/config.toml");
    let cwd = inner_root.join("src");
    std::fs::create_dir_all(outer.parent().unwrap()).unwrap();
    std::fs::create_dir_all(inner.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(&outer, "mode = \"stack\"\n").unwrap();
    std::fs::write(&inner, "mode = \"split\"\n").unwrap();
    assert_eq!(ConfigPaths::discover(&cwd).repo, Some(inner));
}

#[test]
fn pager_section_overrides_command_section_for_pager_chrome() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    std::fs::write(
        &user,
        "[diff]\nwrap_lines = false\n[pager]\nwrap_lines = true\n",
    )
    .unwrap();
    let input = ReviewInput::VcsDiff {
        range: None,
        staged: false,
        pathspecs: vec![],
        options: CommonOptions {
            pager: Some(true),
            ..Default::default()
        },
    };
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&input)
    .unwrap();
    assert!(resolved.wrap_lines);
}

#[test]
fn vcs_config_is_typed_and_rejects_unknown_providers() {
    let temp = tempfile::tempdir().unwrap();
    let valid = temp.path().join("valid.toml");
    std::fs::write(&valid, "vcs = \"jj\"\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(valid),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert_eq!(resolved.vcs, Some(VcsId::Jj));

    let invalid = temp.path().join("invalid.toml");
    std::fs::write(&invalid, "vcs = \"mercurial\"\n").unwrap();
    let error = ConfigResolver::new(ConfigPaths {
        user: Some(invalid),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap_err();
    assert!(error.to_string().contains("unknown variant `mercurial`"));
}

#[test]
fn transparent_background_accepts_hunks_camel_case_compatibility_key() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    std::fs::write(
        &user,
        "transparent_background = false\ntransparentBackground = true\n",
    )
    .unwrap();

    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();

    assert!(resolved.transparent_background);
}

#[test]
fn test_file_patterns_extend_across_config_layers() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    let repo = temp.path().join("repo.toml");
    std::fs::write(&user, "test_file_patterns = [\"qa/**\"]\n").unwrap();
    std::fs::write(&repo, "[patch]\ntest_file_patterns = [\"checks/**\"]\n").unwrap();

    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: Some(repo),
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();

    assert_eq!(resolved.test_file_patterns, ["qa/**", "checks/**"]);
}

#[test]
fn invalid_test_file_pattern_names_the_config_and_pattern() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("user.toml");
    std::fs::write(&user, "test_file_patterns = [\"[\"]\n").unwrap();

    let error = ConfigResolver::new(ConfigPaths {
        user: Some(user.clone()),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap_err()
    .to_string();

    assert!(error.contains(&user.display().to_string()));
    assert!(error.contains("test_file_patterns"));
    assert!(error.contains('['));
}

#[test]
fn start_on_map_defaults_true_and_follows_config_then_cli() {
    let defaults = ConfigResolver::new(ConfigPaths::default())
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap();
    assert!(defaults.start_on_map);

    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("config.toml");
    std::fs::write(&user, "start_on_map = false\n").unwrap();
    let paths = ConfigPaths {
        user: Some(user),
        repo: None,
    };
    let from_config = ConfigResolver::new(paths.clone())
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap();
    assert!(!from_config.start_on_map);

    let from_cli = ConfigResolver::new(paths)
        .resolve(&patch_input(CommonOptions {
            start_on_map: Some(true),
            ..CommonOptions::default()
        }))
        .unwrap();
    assert!(from_cli.start_on_map);
}

#[test]
fn tests_last_defaults_true_and_follows_config_then_cli() {
    let defaults = ConfigResolver::new(ConfigPaths::default())
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap();
    assert!(defaults.tests_last);

    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("config.toml");
    std::fs::write(&user, "tests_last = false\n").unwrap();
    let paths = ConfigPaths {
        user: Some(user),
        repo: None,
    };
    let from_config = ConfigResolver::new(paths.clone())
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap();
    assert!(!from_config.tests_last);

    let from_cli = ConfigResolver::new(paths)
        .resolve(&patch_input(CommonOptions {
            tests_last: Some(true),
            ..CommonOptions::default()
        }))
        .unwrap();
    assert!(from_cli.tests_last);
}

#[test]
fn ask_ai_is_off_by_default_and_layers_like_other_preferences() {
    let defaults = ConfigResolver::new(ConfigPaths::default())
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap();
    assert!(!defaults.ask_enabled, "remote inference must be opt-in");
    assert_eq!(defaults.ask_provider, "opencode-go");
    assert_eq!(defaults.ask_model, "deepseek-v4.1-flash");
    assert_eq!(defaults.ask_thinking, "high");
    assert_eq!(defaults.ask_timeout_secs, 180);

    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("config.toml");
    std::fs::write(
        &user,
        "ask_enabled = true\nask_model = \"deepseek-v4-pro\"\nask_timeout_secs = 60\n",
    )
    .unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert!(resolved.ask_enabled);
    assert_eq!(resolved.ask_model, "deepseek-v4-pro");
    assert_eq!(resolved.ask_timeout_secs, 60);
}

#[test]
fn no_ask_flag_overrides_an_enabled_config() {
    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("config.toml");
    std::fs::write(&user, "ask_enabled = true\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions {
        ask_enabled: Some(false),
        ..CommonOptions::default()
    }))
    .unwrap();
    assert!(!resolved.ask_enabled);
}

#[test]
fn invalid_ask_configuration_names_the_key_and_the_allowed_values() {
    let temp = tempfile::tempdir().unwrap();
    for (source, expected) in [
        ("ask_model = \"\"\n", "ask_model must not be empty"),
        (
            "ask_provider = \"opencode go\"\n",
            "ask_provider must not contain whitespace",
        ),
        (
            "ask_thinking = \"maximum\"\n",
            "ask_thinking must be one of",
        ),
        ("ask_timeout_secs = 0\n", "ask_timeout_secs must be between"),
        (
            "ask_timeout_secs = 1000\n",
            "ask_timeout_secs must be between",
        ),
    ] {
        let path = temp.path().join(format!("invalid-{}.toml", source.len()));
        std::fs::write(&path, source).unwrap();
        let error = ConfigResolver::new(ConfigPaths {
            user: Some(path),
            repo: None,
        })
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap_err()
        .to_string();
        assert!(error.contains(expected), "{source:?} produced {error}");
    }
}

#[test]
fn review_message_is_unset_by_default_and_layers_like_other_preferences() {
    let defaults = ConfigResolver::new(ConfigPaths::default())
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap();
    assert!(
        defaults.review_message.is_none(),
        "an unset key must keep the count-aware default body"
    );

    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("config.toml");
    std::fs::write(&user, "review_message = \"approved\"\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(user),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert_eq!(resolved.review_message.as_deref(), Some("approved"));

    // An empty string is a deliberate "publish with no overall comment", not "unset".
    let empty = temp.path().join("empty.toml");
    std::fs::write(&empty, "review_message = \"\"\n").unwrap();
    let resolved = ConfigResolver::new(ConfigPaths {
        user: Some(empty),
        repo: None,
    })
    .resolve(&patch_input(CommonOptions::default()))
    .unwrap();
    assert_eq!(resolved.review_message.as_deref(), Some(""));
}

#[test]
fn an_invalid_review_message_names_the_key() {
    let temp = tempfile::tempdir().unwrap();
    for (source, expected) in [
        (
            format!("review_message = {:?}\n", "x".repeat(2 * 1024 + 1)),
            "review_message must be at most",
        ),
        (
            "review_message = \"appro\\u0007ved\"\n".to_owned(),
            "review_message must not contain control characters",
        ),
    ] {
        let path = temp.path().join(format!("invalid-{}.toml", source.len()));
        std::fs::write(&path, &source).unwrap();
        let error = ConfigResolver::new(ConfigPaths {
            user: Some(path),
            repo: None,
        })
        .resolve(&patch_input(CommonOptions::default()))
        .unwrap_err()
        .to_string();
        assert!(error.contains(expected), "produced {error}");
    }

    // Markdown bodies are legitimately multi-line.
    let multiline = temp.path().join("multiline.toml");
    std::fs::write(
        &multiline,
        "review_message = \"looks good\\n\\n- nit: naming\"\n",
    )
    .unwrap();
    assert!(
        ConfigResolver::new(ConfigPaths {
            user: Some(multiline),
            repo: None,
        })
        .resolve(&patch_input(CommonOptions::default()))
        .is_ok()
    );
}

#[test]
fn removed_map_settings_warn_by_name_and_do_not_block_reviews() {
    let temp = tempfile::tempdir().unwrap();
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(config_dir.join("ramo")).unwrap();
    for (source, keys) in [
        (
            r#"review_map_server = "https://example.com"
review_map_token_file = "relative.json"
ai_summaries = true
"#,
            vec!["review_map_server", "review_map_token_file", "ai_summaries"],
        ),
        (
            r#"[patch]
review_map_server = false
review_map_token_file = 123
ai_summaries = "old"
"#,
            vec![
                "patch.review_map_server",
                "patch.review_map_token_file",
                "patch.ai_summaries",
            ],
        ),
        (
            r#"[map]
enabled = true
server = "https://example.com"
token_file = "relative.json"
backend = "obsolete"
provider = "old"
model = "old"
effort = "old"
timeout_secs = 0
start_on = false
"#,
            vec![
                "map.enabled",
                "map.server",
                "map.token_file",
                "map.backend",
                "map.provider",
                "map.model",
                "map.effort",
                "map.timeout_secs",
            ],
        ),
    ] {
        for repo_config in [false, true] {
            let user = config_dir.join("ramo/config.toml");
            let repo = temp.path().join(".ramo/config.toml");
            std::fs::create_dir_all(repo.parent().unwrap()).unwrap();
            for path in [&user, &repo] {
                let _ = std::fs::remove_file(path);
            }
            let path = if repo_config { &repo } else { &user };
            std::fs::write(path, source).unwrap();
            let output = std::process::Command::new(assert_cmd::cargo::cargo_bin!("ramo"))
                .current_dir(temp.path())
                .arg("pager")
                .stdin(std::process::Stdio::null())
                .env("XDG_CONFIG_HOME", &config_dir)
                .env("RAMO_DISABLE_UPDATE_NOTICE", "1")
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stderr}");
            for key in &keys {
                assert!(
                    stderr.contains(&format!("{key} was removed in 0.1.6")),
                    "{stderr}"
                );
            }
            assert_eq!(
                stderr.matches("was removed in 0.1.6").count(),
                keys.len(),
                "{stderr}"
            );
            let resolved = ConfigResolver::new(ConfigPaths {
                user: Some(user),
                repo: Some(repo),
            })
            .resolve(&patch_input(CommonOptions::default()))
            .unwrap();
            if source.contains("start_on = false") {
                assert!(!resolved.start_on_map);
            }
        }
    }
}
