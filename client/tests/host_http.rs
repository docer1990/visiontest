use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use visiontest::host_http::{HostHttp, HttpError};

const REQUEST: &[u8] = br#"{"jsonrpc":"2.0","id":1,"method":"device.getInfo"}"#;

fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut headers = String::new();
    let mut size = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            size = value.trim().parse().unwrap();
        }
        headers.push_str(&lower);
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    (headers, body)
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

#[test]
fn health_requires_exactly_200() {
    for (status, expected) in [(200, true), (204, false)] {
        let (listener, address) = listener();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, body) = read_request(&mut stream);
            assert!(headers.starts_with("get /health http/1.1\r\n"));
            assert!(body.is_empty());
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
        });
        let result = HostHttp::new(address)
            .unwrap()
            .health(deadline(), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(result, expected);
        server.join().unwrap();
    }
}

#[test]
fn rejected_dispatch_writes_no_http_bytes_and_is_certain() {
    let (listener, address) = listener();
    let error = HostHttp::new(address)
        .unwrap()
        .post_json_if(REQUEST, deadline(), &AtomicBool::new(false), || false)
        .unwrap_err();
    assert!(matches!(
        error,
        HttpError::Cancelled {
            possibly_dispatched: false
        }
    ));
    listener.set_nonblocking(true).unwrap();
    let until = deadline();
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until =>
            {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("expected a connection before dispatch was rejected: {error}"),
        }
    };
    // macOS inherits O_NONBLOCK from the listener. Wait for EOF within the
    // read timeout even if the peer's FIN hasn't arrived yet.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
}

#[test]
fn post_returns_raw_body_and_preserves_non_success_status() {
    for status in [200, 307, 503] {
        let (listener, address) = listener();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, body) = read_request(&mut stream);
            assert!(headers.starts_with("post /jsonrpc http/1.1\r\n"));
            assert!(headers.contains("content-type: application/json\r\n"));
            assert_eq!(body, REQUEST);
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nLocation: /replayed\r\nContent-Length: 4\r\n\r\n"
            )
            .unwrap();
            stream.write_all(&[b'{', 0xff, b'}', b'\n']).unwrap();
            listener.set_nonblocking(true).unwrap();
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
            );
        });
        let result =
            HostHttp::new(address)
                .unwrap()
                .post_json(REQUEST, deadline(), &AtomicBool::new(false));
        match result {
            Ok(body) => {
                assert_eq!(status, 200);
                assert_eq!(body, [b'{', 0xff, b'}', b'\n']);
            }
            Err(HttpError::Status { code, body }) => {
                assert_ne!(status, 200);
                assert_eq!(code, status);
                assert_eq!(body, [b'{', 0xff, b'}', b'\n']);
            }
            error => panic!("unexpected response: {error:?}"),
        }
        server.join().unwrap();
    }
}

#[test]
fn accepted_post_followed_by_disconnect_is_never_replayed() {
    let (listener, address) = listener();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (_, body) = read_request(&mut stream);
        assert_eq!(body, REQUEST);
        drop(stream);
        listener
    });
    let error = HostHttp::new(address)
        .unwrap()
        .post_json(REQUEST, deadline(), &AtomicBool::new(false))
        .unwrap_err();
    assert!(matches!(error, HttpError::Transport { .. }));
    assert!(error.possibly_dispatched());
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}

#[test]
fn stalled_response_respects_deadline_and_cancellation() {
    for cancel_during_request in [false, true] {
        let (listener, address) = listener();
        let cancelled = AtomicBool::new(false);
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                read_request(&mut stream);
                if cancel_during_request {
                    cancelled.store(true, Ordering::Release);
                }
                let mut byte = [0];
                assert_eq!(stream.read(&mut byte).unwrap(), 0);
            });
            let duration = if cancel_during_request {
                Duration::from_secs(1)
            } else {
                Duration::from_millis(150)
            };
            let error = HostHttp::new(address)
                .unwrap()
                .post_json(REQUEST, Instant::now() + duration, &cancelled)
                .unwrap_err();
            if cancel_during_request {
                assert!(matches!(error, HttpError::Cancelled { .. }));
            } else {
                assert!(matches!(error, HttpError::Deadline { .. }));
            }
            assert!(error.possibly_dispatched());
            server.join().unwrap();
        });
    }
}

#[test]
fn rejects_an_oversized_content_length_before_reading_the_body() {
    let (listener, address) = listener();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_request(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 67108865\r\n\r\n")
            .unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    });
    let error = HostHttp::new(address)
        .unwrap()
        .post_json(
            REQUEST,
            Instant::now() + Duration::from_millis(150),
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(matches!(error, HttpError::BodyTooLarge));
    server.join().unwrap();
}

#[test]
fn preexisting_cancel_and_expired_deadline_do_not_connect() {
    let (listener, address) = listener();
    let client = HostHttp::new(address).unwrap();

    let error = client
        .post_json(REQUEST, deadline(), &AtomicBool::new(true))
        .unwrap_err();
    assert!(matches!(error, HttpError::Cancelled { .. }));
    assert!(!error.possibly_dispatched());

    let error = client
        .post_json(REQUEST, Instant::now(), &AtomicBool::new(false))
        .unwrap_err();
    assert!(matches!(error, HttpError::Deadline { .. }));
    assert!(!error.possibly_dispatched());

    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
}
