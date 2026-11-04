#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;

const POWERSHELL_INSTALLER: &str = include_str!("../install.ps1");
#[cfg(unix)]
const UNIX_INSTALLER: &str = include_str!("../install.sh");

#[test]
fn powershell_installer_maps_both_windows_archives_and_has_a_network_free_dry_run() {
    for expected in ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"] {
        assert!(POWERSHELL_INSTALLER.contains(expected));
    }
    assert!(POWERSHELL_INSTALLER.contains("[switch]$DryRun"));
    assert!(POWERSHELL_INSTALLER.contains("ramo-${Target}.zip"));
    assert!(!POWERSHELL_INSTALLER.contains("ramo-server"));
}

#[cfg(unix)]
#[test]
fn unix_installer_dry_run_selects_archives_without_network_or_filesystem_mutation() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    for (os, architecture, target) in [
        ("linux", "x86_64", "x86_64-unknown-linux-gnu"),
        ("darwin", "arm64", "aarch64-apple-darwin"),
    ] {
        let install = tempfile::tempdir().unwrap();
        let output = std::process::Command::new("bash")
            .arg(&script)
            .arg("v0.0.6")
            .env("RAMO_INSTALL_DRY_RUN", "1")
            .env("RAMO_INSTALL_OS", os)
            .env("RAMO_INSTALL_ARCH", architecture)
            .env("RAMO_INSTALL_DIR", install.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains(target), "{stdout}");
        assert!(
            stdout.contains(&format!("Downloading ramo v0.0.6 for {target}...")),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "https://github.com/carlosarraes/ramo/releases/download/v0.0.6/ramo-{target}.tar.gz"
            )),
            "{stdout}"
        );
        assert!(!install.path().join("ramo").exists());
        assert!(!stdout.contains("ramo-server"), "{stdout}");
        assert!(!install.path().join("ramo-server").exists());
    }
}

#[cfg(unix)]
fn fake_curl(temp: &Path) -> String {
    let bin = temp.join("bin");
    let curl = bin.join("curl");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(
        &curl,
        "#!/bin/sh\nprintf '%s\\n' \"$RAMO_TEST_CURL_RESPONSE\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

#[cfg(unix)]
#[test]
fn unix_installer_resolves_the_latest_release_to_an_exact_version() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_curl(temp.path());
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let output = std::process::Command::new("bash")
        .args([
            "-c",
            "source \"$1\"; resolve_version latest carlosarraes/ramo",
            "ramo-installer-test",
        ])
        .arg(script)
        .env("PATH", path)
        .env("RAMO_TEST_CURL_RESPONSE", r#"{"tag_name":"v0.0.12"}"#)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "v0.0.12");
}

#[cfg(unix)]
#[test]
fn unix_installer_fails_when_github_has_no_latest_release_tag() {
    let temp = tempfile::tempdir().unwrap();
    let path = fake_curl(temp.path());
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let output = std::process::Command::new("bash")
        .args([
            "-c",
            "source \"$1\"; resolve_version latest carlosarraes/ramo",
            "ramo-installer-test",
        ])
        .arg(script)
        .env("PATH", path)
        .env("RAMO_TEST_CURL_RESPONSE", "{}")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Unable to resolve the latest Ramo release from GitHub."),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn unix_installer_runs_from_bash_stdin_like_the_documented_curl_command() {
    let install = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new("bash")
        .args(["-s", "--", "v0.0.8"])
        .env("RAMO_INSTALL_DRY_RUN", "1")
        .env("RAMO_INSTALL_OS", "linux")
        .env("RAMO_INSTALL_ARCH", "x86_64")
        .env("RAMO_INSTALL_DIR", install.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), UNIX_INSTALLER.as_bytes()).unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(
            "https://github.com/carlosarraes/ramo/releases/download/v0.0.8/ramo-x86_64-unknown-linux-gnu.tar.gz"
        ),
        "{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn unix_installer_removes_only_the_confirmed_legacy_binary_in_its_install_directory() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    assert!(!UNIX_INSTALLER.contains("command -v pdiff"));

    for (response, removed) in [("yes", true), ("no", false)] {
        let install = tempfile::tempdir().unwrap();
        let legacy = install.path().join("pdiff");
        std::fs::write(&legacy, "legacy").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let unrelated = elsewhere.path().join("pdiff");
        std::fs::write(&unrelated, "unrelated").unwrap();

        let output = std::process::Command::new("bash")
            .args([
                "-c",
                "source \"$1\"; INSTALL_DIR=\"$2\"; RAMO_REMOVE_LEGACY=\"$3\"; remove_legacy_binary",
                "ramo-installer-test",
            ])
            .arg(&script)
            .arg(install.path())
            .arg(response)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(!legacy.exists(), removed);
        assert_eq!(std::fs::read_to_string(unrelated).unwrap(), "unrelated");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn unix_installer_keeps_the_legacy_binary_cleanly_without_a_controlling_tty() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let install = tempfile::tempdir().unwrap();
    let legacy = install.path().join("pdiff");
    std::fs::write(&legacy, "legacy").unwrap();

    let output = std::process::Command::new("setsid")
        .args([
            "bash",
            "-c",
            "source \"$1\"; INSTALL_DIR=\"$2\"; remove_legacy_binary",
            "ramo-installer-test",
        ])
        .arg(&script)
        .arg(install.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(legacy.exists());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Legacy pdiff binary remains"));
    assert!(output.stderr.is_empty());
}

#[cfg(unix)]
#[test]
fn unix_installer_accepts_ramo_only_and_preserves_an_existing_server() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    for include_server in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let archive_dir = temp.path().join("archive");
        let install = temp.path().join("install");
        let bin = temp.path().join("bin");
        for path in [&archive_dir, &install, &bin] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(archive_dir.join("ramo"), "new ramo").unwrap();
        if include_server {
            std::fs::write(archive_dir.join("ramo-server"), "bundled old server").unwrap();
        }
        std::fs::write(install.join("ramo-server"), "existing server").unwrap();
        let archive = temp.path().join("release.tar.gz");
        assert!(
            std::process::Command::new("tar")
                .arg("czf")
                .arg(&archive)
                .arg("-C")
                .arg(&archive_dir)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );
        let curl = bin.join("curl");
        std::fs::write(
            &curl,
            r#"#!/bin/sh
cp "$RAMO_TEST_ARCHIVE" "$4"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new("bash")
            .arg(&script)
            .arg("v0.1.6")
            .env("RAMO_INSTALL_DIR", &install)
            .env("RAMO_INSTALL_OS", "linux")
            .env("RAMO_INSTALL_ARCH", "x86_64")
            .env("RAMO_TEST_ARCHIVE", archive)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(install.join("ramo")).unwrap(),
            "new ramo"
        );
        assert_eq!(
            std::fs::read_to_string(install.join("ramo-server")).unwrap(),
            "existing server"
        );
    }
}
