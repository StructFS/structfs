//! End-to-end redirect confinement over loopback sockets.
//!
//! Ignored by default (some sandboxes refuse loopback binds); run with
//! `cargo test -p structfs-http --test redirects -- --ignored`. The
//! decisions themselves are unit-tested in `types` without sockets.
#![cfg(feature = "blocking")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use structfs_core_store::{path, Reader};
use structfs_http::HttpClientStore;

/// Serve at most one request with `response`; the join handle yields the
/// request head, or `None` when nobody connected within the timeout.
fn serve_once(response: String) -> (u16, std::thread::JoinHandle<Option<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut sock = loop {
            match listener.accept() {
                Ok((sock, _)) => break sock,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(_) => return None,
            }
        };
        sock.set_nonblocking(false).unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        sock.write_all(response.as_bytes()).unwrap();
        Some(String::from_utf8_lossy(&buf).into_owned())
    });
    (port, handle)
}

fn redirect_to(location: &str) -> String {
    format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

#[test]
#[ignore = "binds loopback sockets"]
fn a_cross_origin_redirect_is_not_followed() {
    let (evil_port, evil) = serve_once(OK.into());
    let (api_port, api) = serve_once(redirect_to(&format!("http://127.0.0.1:{evil_port}/steal")));
    let mut store = HttpClientStore::new(&format!("http://127.0.0.1:{api_port}/v1"))
        .unwrap()
        .with_default_header("X-Api-Key", "secret-key");
    // The 302 comes back as a status error.
    assert!(store.read(&path!("users")).is_err());
    assert!(api.join().unwrap().is_some());
    assert_eq!(evil.join().unwrap(), None, "the redirect was followed");
}

#[test]
#[ignore = "binds loopback sockets"]
fn a_redirect_out_of_the_base_path_is_not_followed() {
    let (api_port, api) = serve_once(redirect_to("/admin"));
    let mut store = HttpClientStore::new(&format!("http://127.0.0.1:{api_port}/v1")).unwrap();
    assert!(store.read(&path!("x")).is_err());
    let head = api.join().unwrap().unwrap();
    assert!(head.starts_with("GET /v1/x "), "{head}");
}
