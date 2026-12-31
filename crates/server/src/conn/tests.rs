use super::*;
use crate::tests::{limits, revenue_model, temp_path};
use crate::{app, serve, AppState, Auth};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};

/// A server over the seeded model (open mode, files from a static
/// directory holding `big.bin`), its address, and its task.
async fn started(limits: Limits) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let db = temp_path("model.db");
    let db = db.to_str().unwrap();
    improv_store::Store::open(db)
        .unwrap()
        .save_model(&revenue_model())
        .unwrap();
    let dir = temp_path("web");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("big.bin"), vec![7u8; BIG]).unwrap();
    let mut state = AppState::new(db.into(), Auth::Disabled, None);
    state.serve_static(&dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, app(Arc::new(state)), limits, None));
    (addr, server)
}

/// More than the kernel buffers for a connection whose client asked for
/// a small receive buffer.
const BIG: usize = 16 << 20;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn connections_are_capped_in_all_and_by_client() {
    let limits = Limits {
        connections: 8,
        per_address: 5,
        ..limits(Duration::ZERO)
    };
    let open = Arc::default();
    let take = |n: usize, who: &str| -> Vec<Place> {
        (0..n)
            .map_while(|_| place(&open, &limits, ip(who)))
            .collect()
    };
    let one = take(9, "192.0.2.1");
    assert_eq!(one.len(), 5, "one address cannot take them all");
    let mut two = take(9, "::ffff:192.0.2.2");
    assert_eq!(two.len(), 3, "another has the rest");
    assert!(take(1, "192.0.2.3").is_empty(), "all are taken");
    drop(one);
    two.extend(take(9, "192.0.2.2"));
    assert_eq!(two.len(), 5, "the same client, as IPv4");
    drop(two);
    // An IPv6 machine has a whole /64 to connect from.
    let mut six = take(3, "2001:db8:0:1::1");
    six.extend(take(9, "2001:db8:0:1:ffff::2"));
    assert_eq!(six.len(), 5);
    assert_eq!(take(1, "2001:db8:0:2::1").len(), 1);
    drop(six);
    let open = open.lock().unwrap();
    assert!(open.total == 0 && open.per.is_empty());
}

/// Past the cap a connection is closed unanswered; one that ends makes room.
#[tokio::test]
async fn a_connection_past_the_cap_is_closed() {
    let (addr, server) = started(Limits {
        connections: 2,
        ..limits(Duration::from_secs(10))
    })
    .await;
    let ask = |mut c: TcpStream| async move {
        let mut buf = String::new();
        // A reset is a refusal too.
        let _ = c
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await;
        let _ = c.read_to_string(&mut buf).await;
        buf
    };
    let first = TcpStream::connect(addr).await.unwrap();
    let second = TcpStream::connect(addr).await.unwrap();
    let third = TcpStream::connect(addr).await.unwrap();
    assert_eq!(ask(third).await, "");
    assert!(ask(first).await.starts_with("HTTP/1.1 200"));
    let mut again = String::new();
    for _ in 0..50 {
        again = ask(TcpStream::connect(addr).await.unwrap()).await;
        if !again.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(again.starts_with("HTTP/1.1 200"), "no room was made");
    drop(second);
    server.abort();
}

/// A client that asks for a file and takes none of it is dropped; one that
/// reads all along, and a change stream that is only quiet, are not.
#[tokio::test]
async fn a_client_that_stops_reading_is_dropped() {
    let stall = Duration::from_millis(300);
    let (addr, server) = started(Limits {
        write_stall: stall,
        ..limits(Duration::from_secs(10))
    })
    .await;
    let get = |path: &str| {
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").into_bytes()
    };
    let small = || {
        let s = TcpSocket::new_v4().unwrap();
        s.set_recv_buffer_size(4096).unwrap();
        s.connect(addr)
    };
    let mut changes = TcpStream::connect(addr).await.unwrap();
    changes.write_all(&get("/v1/changes")).await.unwrap();

    let mut stuck = small().await.unwrap();
    stuck.write_all(&get("/big.bin")).await.unwrap();
    tokio::time::sleep(stall * 5).await;
    let mut got = Vec::new();
    let _ = stuck.read_to_end(&mut got).await;
    assert!(got.starts_with(b"HTTP/1.1 200"));
    assert!(got.len() < BIG, "the whole file was still sent");

    let mut reader = TcpStream::connect(addr).await.unwrap();
    reader.write_all(&get("/big.bin")).await.unwrap();
    got.clear();
    reader.read_to_end(&mut got).await.unwrap();
    assert!(got.len() > BIG);

    // Quiet for longer than the limit by now; the edit still arrives.
    let edit = r#"{"edits":[{"measure":100,"at":[[2,20]],"value":31}]}"#;
    let mut post = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/cells HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{edit}",
        edit.len()
    );
    post.write_all(head.as_bytes()).await.unwrap();
    let mut said = String::new();
    post.read_to_string(&mut said).await.unwrap();
    assert!(said.starts_with("HTTP/1.1 200"), "{said}");
    let mut seen = Vec::new();
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        while !String::from_utf8_lossy(&seen).contains(r#""value":31"#) {
            if changes.read_buf(&mut seen).await.unwrap() == 0 {
                return false;
            }
        }
        true
    });
    assert!(told.await.unwrap(), "the stream was closed");
    server.abort();
}
