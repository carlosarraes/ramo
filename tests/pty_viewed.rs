#![cfg(unix)]

mod support;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const DEADLINE: Duration = Duration::from_secs(5);
const COLS: u16 = 120;
const ROWS: u16 = 40;

struct PtyProcess {
    _daemon: support::TestSessionDaemon,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    writer: Option<Box<dyn Write + Send>>,
    chunks: Receiver<Vec<u8>>,
    raw: Vec<u8>,
}

impl PtyProcess {
    fn spawn(cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Self {
        let daemon = support::TestSessionDaemon::spawn();
        let session = daemon.client();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut command = CommandBuilder::new(assert_cmd::cargo::cargo_bin("ramo"));
        command.cwd(cwd);
        command.env("TERM", "xterm-256color");
        command.env("RAMO_DISABLE_UPDATE_NOTICE", "1");
        command.env("RAMO_SESSION_HOST", session.address().ip().to_string());
        command.env("RAMO_SESSION_PORT", session.address().port().to_string());
        for (key, value) in env {
            command.env(key, value);
        }
        command.args(args);
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let writer = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (sender, chunks) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            _daemon: daemon,
            _master: pair.master,
            child: Some(child),
            writer: Some(writer),
            chunks,
            raw: Vec::new(),
        }
    }

    fn send(&mut self, text: &str) {
        let writer = self.writer.as_mut().unwrap();
        writer.write_all(text.as_bytes()).unwrap();
        writer.flush().unwrap();
    }

    fn screen(&self) -> String {
        let mut parser = vt100::Parser::new(ROWS, COLS, 0);
        parser.process(&self.raw);
        parser.screen().contents()
    }

    fn screen_until(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let contents = self.screen();
            if contents.contains(needle) {
                return contents;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.chunks.recv_timeout(remaining) {
                Ok(chunk) => self.raw.extend(chunk),
                Err(error) => panic!("waiting for {needle:?}: {error}; screen: {contents}"),
            }
        }
    }

    fn quit(mut self) {
        self.send("q");
        self.writer.take();
        let mut child = self.child.take().unwrap();
        let mut killer = child.clone_killer();
        let (sender, status) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(child.wait());
        });
        match status.recv_timeout(DEADLINE) {
            Ok(result) => assert_eq!(result.unwrap().exit_code(), 0),
            Err(error) => {
                let _ = killer.kill();
                panic!("ramo did not exit: {error}");
            }
        }
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        self.writer.take();
        if let Some(child) = self.child.as_mut()
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A repository with three committed files and a one-line working-tree change in each.
struct Scratch {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    config: PathBuf,
    state: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let config = temp.path().join("config");
        let state = temp.path().join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(config.join("ramo")).unwrap();
        std::fs::write(
            config.join("ramo/config.toml"),
            "[general]\nprompt_save_view_preferences = false\n",
        )
        .unwrap();
        let scratch = Self {
            _temp: temp,
            repo,
            config,
            state,
        };
        scratch.git(&["init", "-q", "-b", "main"]);
        for name in ["a", "b", "c"] {
            scratch.write(name, &body(name, "original"));
        }
        scratch.git(&["add", "."]);
        scratch.git(&["commit", "-q", "-m", "base"]);
        for name in ["a", "b", "c"] {
            scratch.write(name, &body(name, "changed"));
        }
        scratch
    }

    fn write(&self, name: &str, contents: &str) {
        std::fs::write(self.repo.join(format!("{name}.txt")), contents).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args([
                "-c",
                "user.name=ramo",
                "-c",
                "user.email=ramo@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn open(&self, args: &[&str]) -> PtyProcess {
        PtyProcess::spawn(
            &self.repo,
            args,
            &[
                ("XDG_CONFIG_HOME", &self.config),
                ("RAMO_STATE_DIR", &self.state),
            ],
        )
    }

    fn state_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.state.join("viewed"))
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    }
}

fn body(name: &str, marker: &str) -> String {
    (1..=12)
        .map(|line| {
            if line == 6 {
                format!("{name} line {line} {marker}\n")
            } else {
                format!("{name} line {line}\n")
            }
        })
        .collect()
}

/// Opens the working-tree review, marks a.txt and b.txt viewed, and quits.
fn view_a_and_b(scratch: &Scratch) {
    let mut review = scratch.open(&["diff"]);
    review.screen_until("0/3 viewed");
    review.send("v");
    review.screen_until("1/3 viewed");
    review.send("v");
    review.screen_until("2/3 viewed");
    review.quit();
}

#[test]
fn viewed_files_stay_collapsed_after_reopen_until_their_diff_changes() {
    let scratch = Scratch::new();
    assert!(!scratch.state.exists());
    view_a_and_b(&scratch);
    assert_eq!(scratch.state_files().len(), 1);

    let mut review = scratch.open(&["diff"]);
    let screen = review.screen_until("2/3 viewed");
    assert!(screen.contains("▸ a.txt (modified)"), "{screen}");
    assert!(screen.contains("▸ b.txt (modified)"), "{screen}");
    assert!(screen.contains("c line 6 changed"), "{screen}");
    assert!(!screen.contains("a line 6 changed"), "{screen}");
    review.quit();

    // a.txt gets a different change; b.txt only moves down because lines are added above it.
    scratch.write("a", &body("a", "rewritten"));
    let prefix = "b prelude 1\nb prelude 2\nb prelude 3\n";
    scratch.write("b", &format!("{prefix}{}", body("b", "original")));
    scratch.git(&["add", "b.txt"]);
    scratch.git(&["commit", "-q", "-m", "shift b"]);
    scratch.write("b", &format!("{prefix}{}", body("b", "changed")));

    for _ in 0..2 {
        let mut review = scratch.open(&["diff"]);
        let screen = review.screen_until("1/3 viewed");
        assert!(
            screen.contains("a.txt (modified · changed since viewed)"),
            "{screen}"
        );
        assert!(screen.contains("a line 6 rewritten"), "{screen}");
        assert!(screen.contains("▸ b.txt (modified)"), "{screen}");
        review.quit();
    }
}

#[test]
fn enter_on_a_viewed_file_clears_the_mark_for_the_next_run() {
    let scratch = Scratch::new();
    view_a_and_b(&scratch);

    let mut review = scratch.open(&["diff"]);
    review.screen_until("2/3 viewed");
    review.send("\r");
    let screen = review.screen_until("1/3 viewed");
    assert!(screen.contains("a line 6 changed"), "{screen}");
    review.quit();

    let mut review = scratch.open(&["diff"]);
    let screen = review.screen_until("1/3 viewed");
    assert!(screen.contains("a line 6 changed"), "{screen}");
    assert!(!screen.contains("changed since viewed"), "{screen}");
    assert!(screen.contains("▸ b.txt (modified)"), "{screen}");
    review.quit();
}

#[test]
fn unreadable_state_starts_fresh_with_one_notice_and_is_replaced_on_the_next_mark() {
    let scratch = Scratch::new();
    view_a_and_b(&scratch);
    let [state_file] = scratch.state_files().try_into().unwrap();
    std::fs::write(&state_file, "{ not json").unwrap();

    let mut review = scratch.open(&["diff"]);
    let screen = review.screen_until("viewed state unreadable");
    assert!(screen.contains("a line 6 changed"), "{screen}");
    assert!(screen.contains("b line 6 changed"), "{screen}");
    assert_eq!(std::fs::read_to_string(&state_file).unwrap(), "{ not json");
    review.send("v");
    review.screen_until("1/3 viewed");
    review.quit();

    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["target"], "main");
    assert!(saved["files"]["a.txt"].is_string(), "{saved}");
}

#[test]
fn each_branch_and_diff_spec_keeps_its_own_viewed_files() {
    let scratch = Scratch::new();
    view_a_and_b(&scratch);

    let mut review = scratch.open(&["diff", "HEAD"]);
    review.screen_until("0/3 viewed");
    review.send("v");
    review.screen_until("1/3 viewed");
    review.quit();

    scratch.git(&["checkout", "-q", "-b", "feature"]);
    let mut review = scratch.open(&["diff"]);
    review.screen_until("0/3 viewed");
    review.quit();

    scratch.git(&["checkout", "-q", "main"]);
    let mut review = scratch.open(&["diff"]);
    review.screen_until("2/3 viewed");
    review.quit();
    let mut review = scratch.open(&["diff", "HEAD"]);
    review.screen_until("1/3 viewed");
    review.quit();
    assert_eq!(scratch.state_files().len(), 2);
}

#[test]
fn patch_reviews_never_write_viewed_state() {
    let scratch = Scratch::new();
    let patch = scratch.repo.join("change.patch");
    let diff = Command::new("git")
        .arg("-C")
        .arg(&scratch.repo)
        .arg("diff")
        .output()
        .unwrap();
    std::fs::write(&patch, diff.stdout).unwrap();

    let mut review = scratch.open(&["patch", patch.to_str().unwrap()]);
    review.screen_until("0/3 viewed");
    review.send("v");
    review.screen_until("1/3 viewed");
    review.quit();
    assert!(!scratch.state.exists());
}
