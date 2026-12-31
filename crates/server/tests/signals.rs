//! The server binary ends on SIGTERM (`docker stop`, systemd) and Ctrl-C
//! instead of waiting to be killed, with exit status 0.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::time::{Duration, Instant};

/// Start the server on `model`: the process, its log past "listening", and
/// its address.
fn start(model: &str) -> (Child, std::io::Lines<BufReader<ChildStderr>>, String) {
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let mut child = Command::new(env!("CARGO_BIN_EXE_improv-server"))
        .args([model, &addr])
        .env_remove("IMPROV_API_TOKEN")
        .env_remove("IMPROV_API_TOKENS")
        .env_remove("IMPROV_API_TOKEN_FILE")
        .stderr(Stdio::piped())
        .spawn()
        .expect("start improv-server");
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    // Up and serving before the signal, so the handler is installed.
    assert!(
        lines
            .by_ref()
            .map_while(Result::ok)
            .any(|l| l.starts_with("improv-server listening on")),
        "the server did not start"
    );
    (child, lines, addr)
}

/// Ask for the model, which opens the store.
fn ask(addr: &str) -> TcpStream {
    let mut c = TcpStream::connect(addr).unwrap();
    c.write_all(b"GET /v1/structure HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    c
}

/// `signal` ends the server with status 0 and nothing but its goodbye.
fn stops(
    signal: &str,
    (mut child, lines, _): (Child, std::io::Lines<BufReader<ChildStderr>>, String),
) {
    let sent = Command::new("kill")
        .args([signal, &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    let t = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if t.elapsed() > Duration::from_secs(10) {
            child.kill().ok();
            panic!("still running 10 s after {signal}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let said: Vec<String> = lines.map_while(Result::ok).collect();
    assert_eq!(said, ["improv-server: shutting down"], "{status}");
    assert!(status.success(), "{status}");
}

#[test]
fn a_signal_stops_the_server() {
    let dir = std::env::temp_dir().join(format!("improv-sig-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for signal in ["-TERM", "-INT"] {
        let srv = start(dir.join("m.db").to_str().unwrap());
        let mut said = String::new();
        ask(&srv.2).read_to_string(&mut said).unwrap();
        assert!(said.starts_with("HTTP/1.1 200"), "{said}");
        stops(signal, srv);
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A request that never ends (its store is a socket nobody answers on)
/// does not keep the server from stopping.
#[test]
fn a_signal_stops_the_server_under_a_stuck_request() {
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let db = silent.local_addr().unwrap();
    let srv = start(&format!("postgres://me@{db}/x?sslmode=disable&model=m"));
    let _asked = ask(&srv.2);
    let _asking = silent.accept().unwrap();
    stops("-TERM", srv);
}

/// The same with a Postgres model, whose client must not be closed inside
/// the async runtime (live: needs `IMPROV_TEST_PG`).
#[test]
fn a_signal_stops_the_server_of_a_postgres_model() {
    let Ok(dsn) = std::env::var("IMPROV_TEST_PG") else {
        println!("skipped: IMPROV_TEST_PG not set");
        return;
    };
    // A URL, or a key=value DSN as a URL's parameters.
    let url = match dsn.contains("://") {
        true => format!("{dsn}?"),
        false => format!("postgres://?{}&", dsn.replace(' ', "&")),
    };
    let model = format!("{url}model=server_signal_{}", std::process::id());
    for signal in ["-TERM", "-INT"] {
        let srv = start(&model);
        let mut said = String::new();
        ask(&srv.2).read_to_string(&mut said).unwrap();
        assert!(said.starts_with("HTTP/1.1 200"), "{said}");
        stops(signal, srv);
    }
}
