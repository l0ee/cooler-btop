use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cooler-btop")
}

#[test]
fn cli_version_and_validation() {
    let out = Command::new(bin()).arg("--version").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.trim(),
        concat!("Cooler btop v", env!("CARGO_PKG_VERSION"))
    );

    // Invalid interval rejected
    let bad_interval = Command::new(bin())
        .args(["--interval", "0.001"])
        .output()
        .unwrap();
    assert!(!bad_interval.status.success());

    // Invalid port rejected
    let bad_port = Command::new(bin())
        .args(["--port", "70000"])
        .output()
        .unwrap();
    assert!(!bad_port.status.success());

    // Mutual exclusion of --auth-token and --auth-token-file
    let conflict = Command::new(bin())
        .args(["--auth-token", "abc", "--auth-token-file", "/tmp/x"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
}

#[test]
fn cli_daemon_and_status_end_to_end() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let dir = TempDir::new().unwrap();
    let tok_file = dir.path().join("token");
    fs::write(&tok_file, "cli-test-secret\n").unwrap();
    fs::set_permissions(&tok_file, fs::Permissions::from_mode(0o600)).unwrap();

    let mut daemon = Command::new(bin())
        .args([
            "--daemon",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--interval",
            "0.2",
            "--auth-token-file",
            tok_file.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut ok = false;
    for _ in 0..40 {
        let out = Command::new(bin())
            .args([
                "--status",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--auth-token-file",
                tok_file.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(text.contains("Cooler Btop Daemon: ONLINE"));
            assert!(text.contains("CPU Load:"));
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    // Status without token should fail with 401
    let unauth = Command::new(bin())
        .args([
            "--status",
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
        ])
        .output()
        .unwrap();
    assert!(!unauth.status.success());

    // Graceful SIGTERM shutdown
    unsafe {
        libc::kill(daemon.id() as libc::pid_t, libc::SIGTERM);
    }
    let exit_status = daemon.wait().unwrap();
    assert!(ok, "daemon --status did not succeed");
    assert!(
        exit_status.success(),
        "daemon did not exit cleanly on SIGTERM"
    );
}
