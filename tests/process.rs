//! Tests of the real binary: startup, health check, signals and shutdown.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::{Child, ChildStderr, Command, Stdio},
    time::{Duration, Instant},
};

use cantus_server::{config::Config, server};
use tempfile::TempDir;

const BINARY: &str = env!("CARGO_BIN_EXE_cantus-server");

/// Kills the server if a test fails part-way.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(data: &TempDir) -> (Server, String, BufReader<ChildStderr>) {
    let mut child = Command::new(BINARY)
        .env("CANTUS_LISTEN", "127.0.0.1:0")
        .env("CANTUS_DATA_DIR", data.path())
        .env_remove("CANTUS_LOG")
        .env_remove("CANTUS_WEB_DIR")
        .env_remove("CANTUS_CORS_ORIGINS")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stderr.take().unwrap());
    let server = Server(child);
    let mut line = String::new();
    while !line.contains("listening") {
        line.clear();
        assert_ne!(log.read_line(&mut line).unwrap(), 0, "server exited early");
    }
    let address = line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("address="))
        .unwrap()
        .to_owned();
    (server, address, log)
}

#[test]
fn stops_cleanly_on_signals() {
    for signal in ["-TERM", "-INT"] {
        let data = TempDir::new().unwrap();
        let (mut server, address, mut log) = start(&data);

        let healthcheck = || {
            Command::new(BINARY)
                .arg("healthcheck")
                .env("CANTUS_LISTEN", &address)
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(healthcheck());

        let pid = server.0.id().to_string();
        assert!(
            Command::new("kill")
                .args([signal, &pid])
                .status()
                .unwrap()
                .success()
        );
        let mut rest = String::new();
        log.read_to_string(&mut rest).unwrap();
        assert!(server.0.wait().unwrap().success());
        assert!(rest.contains("stopped"), "{rest}");
        assert!(!healthcheck());

        // SQLite removes the WAL only when the last connection closes properly.
        assert!(data.path().join("cantus.db").exists());
        assert!(!data.path().join("cantus.db-wal").exists());
    }
}

#[test]
fn invalid_configuration_stops_startup() {
    let data = TempDir::new().unwrap();
    let output = Command::new(BINARY)
        .env("CANTUS_DATA_DIR", data.path())
        .env("CANTUS_CORS_ORIGINS", "*")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("CANTUS_CORS_ORIGINS"));
}

#[tokio::test]
async fn stalled_requests_do_not_block_shutdown() {
    let data = TempDir::new().unwrap();
    let mut config = Config::from_lookup(|key| {
        (key == "CANTUS_DATA_DIR").then(|| data.path().to_str().unwrap().to_owned())
    })
    .unwrap();
    config.shutdown_grace = Duration::from_millis(200);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let running = tokio::spawn(server::run(config, listener, async move {
        let _ = stopped.await;
    }));

    let mut stalled = TcpStream::connect(address).unwrap();
    stalled
        .write_all(b"GET /api/v1/health HTTP/1.1\r\n")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let started = Instant::now();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("shutdown must not wait for a stalled client")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
}
