//! CLI integration tests: `nero version`, `nero check`, `nero run` + SIGTERM.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_nero")
}

fn write_config(dir: &std::path::Path, port: u16, admin_port: u16) -> std::path::PathBuf {
    std::fs::create_dir_all(dir.join("www")).unwrap();
    std::fs::write(dir.join("www/index.html"), b"cli-test-body").unwrap();
    let path = dir.join("nero.toml");
    let content = format!(
        r#"
config_version = 1
[logging]
level = "info"
format = "json"
access_log = true
[admin]
enabled = true
listen = "127.0.0.1:{admin_port}"

[[servers]]
listen = ["127.0.0.1:{port}"]
server_names = ["localhost"]

[[servers.routes]]
path_prefix = "/"
root = "www"
"#
    );
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn version_subcommand() {
    let out = Command::new(binary()).arg("version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "nero 0.1.0");
}

#[test]
fn check_accepts_valid_config_and_reports_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = write_config(dir.path(), 8080, 9090);
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("configuration OK"), "stdout: {stdout}");
    assert!(stdout.contains(&cfg.display().to_string()));

    // Non-loopback admin address triggers a warning but still exits 0.
    let warn_cfg = dir.path().join("warn.toml");
    let content = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("listen = \"127.0.0.1:9090\"", "listen = \"0.0.0.0:9090\"");
    std::fs::write(&warn_cfg, content).unwrap();
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(&warn_cfg)
        .output()
        .unwrap();
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("warning:"), "stderr: {stderr}");
    assert!(
        stderr.to_ascii_lowercase().contains("loopback") || stderr.contains("admin"),
        "stderr: {stderr}"
    );
}

#[test]
fn check_rejects_invalid_configs_with_location_problem_and_fix() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("www")).unwrap();

    // Unknown key (CFG-04).
    let cfg = dir.path().join("unknown.toml");
    std::fs::write(
        &cfg,
        r#"
config_version = 1
bogus_key = true
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "www"
"#,
    )
    .unwrap();
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"), "stderr: {stderr}");
    assert!(stderr.contains("fix:"), "stderr: {stderr}");
    assert!(stderr.contains("bogus_key"), "stderr: {stderr}");

    // Missing document root.
    let cfg = dir.path().join("missing_root.toml");
    std::fs::write(
        &cfg,
        r#"
config_version = 1
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "does-not-exist"
"#,
    )
    .unwrap();
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"), "stderr: {stderr}");
    assert!(stderr.contains("fix:"), "stderr: {stderr}");
    assert!(
        stderr.contains("servers[0].routes[0].root"),
        "stderr: {stderr}"
    );

    // P1 option is a validation error in 0.1.0.
    let cfg = dir.path().join("p1.toml");
    std::fs::write(
        &cfg,
        r#"
config_version = 1
[compression]
enabled = true
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "www"
"#,
    )
    .unwrap();
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"), "stderr: {stderr}");
    assert!(stderr.contains("fix:"), "stderr: {stderr}");
    assert!(
        stderr.to_ascii_lowercase().contains("not supported")
            || stderr.to_ascii_lowercase().contains("0.1.0"),
        "stderr: {stderr}"
    );

    // Unsupported config_version.
    let cfg = dir.path().join("version.toml");
    std::fs::write(
        &cfg,
        r#"
config_version = 99
[admin]
enabled = false
[[servers]]
listen = ["127.0.0.1:8080"]
server_names = ["localhost"]
[[servers.routes]]
path_prefix = "/"
root = "www"
"#,
    )
    .unwrap();
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("config_version"), "stderr: {stderr}");
    assert!(stderr.contains("fix:"), "stderr: {stderr}");

    // Missing config file.
    let out = Command::new(binary())
        .args(["check", "-c"])
        .arg(dir.path().join("nope.toml"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"), "stderr: {stderr}");
}

fn http_get(addr: SocketAddr, path: &str) -> std::io::Result<String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes(),
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => return None,
        }
    }
    None
}

#[test]
fn run_serves_requests_reloads_on_sighup_and_exits_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    // Port 0 lets the OS pick both ports, avoiding cross-process port races;
    // the addresses are read back from the structured startup logs.
    let cfg = write_config(dir.path(), 0, 0);
    let mut child = Command::new(binary())
        .arg("run")
        .arg("-c")
        .arg(&cfg)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let lines_thread = {
        let lines = lines.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => lines.lock().unwrap().push(line),
                    Err(_) => break,
                }
            }
        })
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut data_addr: Option<SocketAddr> = None;
    let mut admin_addr: Option<SocketAddr> = None;
    while Instant::now() < deadline && (data_addr.is_none() || admin_addr.is_none()) {
        for line in lines.lock().unwrap().iter() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                let event = value["event"].as_str().unwrap_or("");
                let addr = value["address"]
                    .as_str()
                    .and_then(|a| a.parse::<SocketAddr>().ok());
                match (event, addr) {
                    ("listener.started", Some(a)) => data_addr = Some(a),
                    ("admin.started", Some(a)) => admin_addr = Some(a),
                    _ => {}
                }
            }
        }
        if data_addr.is_some() && admin_addr.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (addr, admin) = match (data_addr, admin_addr) {
        (Some(data), Some(admin)) => (data, admin),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            let mut stderr = String::new();
            if let Some(mut s) = child.stderr.take() {
                let _ = s.read_to_string(&mut stderr);
            }
            panic!(
                "server did not report its listener addresses; stderr: {stderr}; stdout: {:?}",
                lines.lock().unwrap()
            );
        }
    };

    let response = match http_get(addr, "/") {
        Ok(response) => response,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "GET / failed: {e}; server stdout: {:?}",
                lines.lock().unwrap()
            );
        }
    };
    assert!(response.starts_with("HTTP/1.1 200"), "response: {response}");
    assert!(response.contains("cli-test-body"), "response: {response}");

    // Admin health endpoint works.
    let health = http_get(admin, "/__internal/health").expect("health");
    assert!(health.starts_with("HTTP/1.1 200"), "health: {health}");
    assert!(
        health.contains("\"status\":\"running\""),
        "health: {health}"
    );

    // SIGHUP with an invalid file changes nothing; a valid file is used.
    let valid = std::fs::read_to_string(&cfg).unwrap();
    let hang_up = |event: &str| {
        let status = Command::new("kill")
            .args(["-HUP", &child.id().to_string()])
            .status()
            .expect("kill command");
        assert!(status.success());
        let event = format!("\"event\":\"{event}\"");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !lines.lock().unwrap().iter().any(|l| l.contains(&event)) {
            assert!(Instant::now() < deadline, "no {event} in the log");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    std::fs::write(&cfg, format!("{valid}\nbogus_key = 1\n")).unwrap();
    hang_up("config.reload_failed");
    let response = http_get(addr, "/").unwrap();
    assert!(response.contains("cli-test-body"), "response: {response}");
    let headers = "[servers.headers]\nset = { \"X-Reloaded\" = \"1\" }\n[[servers.routes]]";
    std::fs::write(&cfg, valid.replacen("[[servers.routes]]", headers, 1)).unwrap();
    hang_up("config.reloaded");
    let response = http_get(addr, "/").unwrap();
    assert!(response.contains("cli-test-body"), "response: {response}");
    assert!(response.to_lowercase().contains("x-reloaded: 1"));

    // Send SIGTERM.
    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill command");
    assert!(status.success());
    let exit = wait_with_timeout(&mut child, Duration::from_secs(10));
    let exit = match exit {
        Some(e) => e,
        None => {
            let _ = child.kill();
            panic!("server did not exit after SIGTERM");
        }
    };
    assert!(exit.success(), "server exited with {exit:?}");
    let _ = lines_thread.join();
}

#[test]
fn run_rejects_invalid_config_with_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("bad.toml");
    std::fs::write(&cfg, "config_version = 1\nunknown = 1\n").unwrap();
    let out = Command::new(binary())
        .arg("run")
        .arg("-c")
        .arg(&cfg)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error:"), "stderr: {stderr}");
    assert!(stderr.contains("fix:"), "stderr: {stderr}");
}
