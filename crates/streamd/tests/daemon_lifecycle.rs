//! Regression test verifying `streamd` survives closed stdin (`/dev/null` daemon mode)
//! and shuts down cleanly on SIGTERM (Unix) or termination.

#[cfg(unix)]
#[test]
fn streamd_survives_closed_stdin_and_exits_cleanly_on_sigterm() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let tmp_dir =
        std::env::temp_dir().join(format!("gs-streamd-daemon-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let cfg_path = tmp_dir.join("streamd.toml");
    let cfg_body = format!(
        r#"
hostname = "Test-Daemon"
bind_addr = "127.0.0.1"
advertise_ip = "127.0.0.1"
http_port = 0
https_port = 0
rtsp_port = 0
video_port = 0
control_port = 0
audio_port = 0
mdns_enabled = false
data_dir = "{}"
"#,
        tmp_dir.join("data").display()
    );
    std::fs::write(&cfg_path, cfg_body).unwrap();

    let bin = env!("CARGO_BIN_EXE_streamd");
    let mut child = Command::new(bin)
        .arg("--config")
        .arg(&cfg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn streamd");

    // Wait for streamd to finish startup (RSA keygen + server bind + entering stdin loop).
    // Note: tracing_subscriber logs to stdout by default.
    let stdout = child.stdout.take().expect("piped stdout");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if line.contains("Interactive commands on stdin") {
                let _ = ready_tx.send(());
                break;
            }
        }
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("streamd did not finish startup within 10s");

    // Must remain alive after entering the stdin loop even though stdin is /dev/null (EOF).
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("streamd exited prematurely on closed stdin: {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // Send graceful SIGTERM via kill utility (no extra crate needed)
    let pid = child.id().to_string();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("invoke kill -TERM");
    assert!(kill_status.success());

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    let exit_status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= wait_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("streamd did not exit gracefully on SIGTERM within 5s");
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    assert!(
        exit_status.success(),
        "expected clean exit 0 on SIGTERM, got {exit_status}"
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[cfg(unix)]
#[test]
fn streamd_exits_cleanly_on_sigterm_with_open_idle_stdin() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let tmp_dir =
        std::env::temp_dir().join(format!("gs-streamd-open-stdin-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let cfg_path = tmp_dir.join("streamd.toml");
    let cfg_body = format!(
        r#"
hostname = "Test-OpenStdin"
bind_addr = "127.0.0.1"
advertise_ip = "127.0.0.1"
http_port = 0
https_port = 0
rtsp_port = 0
video_port = 0
control_port = 0
audio_port = 0
mdns_enabled = false
data_dir = "{}"
"#,
        tmp_dir.join("data").display()
    );
    std::fs::write(&cfg_path, cfg_body).unwrap();

    let bin = env!("CARGO_BIN_EXE_streamd");
    let mut child = Command::new(bin)
        .arg("--config")
        .arg(&cfg_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn streamd");

    // Keep the stdin write end OPEN for the entire test to verify M2 (SIGTERM must not hang)
    let _open_stdin_writer = child.stdin.take().expect("piped stdin");

    let stdout = child.stdout.take().expect("piped stdout");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if line.contains("Interactive commands on stdin") {
                let _ = ready_tx.send(());
                break;
            }
        }
    });
    ready_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("streamd did not finish startup within 10s");

    let pid = child.id().to_string();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("invoke kill -TERM");
    assert!(kill_status.success());

    let wait_deadline = Instant::now() + Duration::from_secs(3);
    let exit_status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= wait_deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("streamd hung on SIGTERM while stdin remained open");
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    assert!(
        exit_status.success(),
        "expected clean exit 0 on SIGTERM with open stdin, got {exit_status}"
    );
    drop(_open_stdin_writer);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
