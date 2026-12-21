//! Attacks on the HTTP binding of protocol section 11: request smuggling and parsing, clients
//! that stop reading, authentication edge cases, encoded paths, nesting and the event stream.
//! Every test here is a regression test of a defect or a check that an attack fails.

mod support;

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::http::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Write `bytes` on a new connection and read what comes back until the server closes it or
/// `wait` passes. The second member tells whether the server closed the connection.
async fn exchange(address: SocketAddr, bytes: &[u8], wait: Duration) -> (String, bool) {
    let mut connection = TcpStream::connect(address).await.unwrap();
    let _ = connection.write_all(bytes).await;
    let mut buffer = Vec::new();
    let closed = tokio::time::timeout(wait, async {
        let mut chunk = [0u8; 8192];
        loop {
            match connection.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(count) => buffer.extend_from_slice(&chunk[..count]),
            }
        }
    })
    .await
    .is_ok();
    (String::from_utf8_lossy(&buffer).into_owned(), closed)
}

/// The statuses of the responses in `text` (bodies here are JSON or event streams, which never
/// contain a status line).
fn statuses(text: &str) -> Vec<u16> {
    text.match_indices("HTTP/1.")
        .filter_map(|(at, _)| text[at..].split_whitespace().nth(1)?.parse().ok())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_stops_reading_does_not_keep_its_connection() {
    // Two places for connections. An unauthenticated client pipelines requests without end and
    // reads none of the answers: the server's writes stall. Its connections must not be kept
    // forever, or nobody else can connect. What is checked is what the server does, not when the
    // clients' writes happen to block: a client that never stops writing ends only when the
    // server closes its connection, which it does after `write_stall_ms` of stalled writes, and
    // then another client is served.
    const STALL: Duration = Duration::from_millis(500);
    let server = Server::with(
        json!({"limits": {"connections": 2, "header_read_ms": 500, "write_stall_ms": 500}}),
        json!({}),
    )
    .await;
    // The connection of the readiness check is let go first. The system completes it before the
    // server accepts anything, which can take a while; the server has it once it answers a later one.
    assert_eq!(server.get("/v1/runs/r1/result").await.status, 404);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut stalled = Vec::new();
    for _ in 0..2 {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(1024).unwrap();
        let mut connection = socket.connect(server.address).await.unwrap();
        let connected = Instant::now();
        let request = b"GET /v1/runs/r1/result HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut pipelined = Vec::new();
        while pipelined.len() < 64 << 10 {
            pipelined.extend_from_slice(request);
        }
        // Writes until the connection fails: when the server has closed it.
        let writer = tokio::spawn(async move {
            loop {
                if let Err(error) = connection.write_all(&pipelined).await {
                    return (connected.elapsed(), error);
                }
            }
        });
        stalled.push(writer);
    }
    let begun = Instant::now();
    let mut answered = false;
    while begun.elapsed() < Duration::from_secs(15) {
        let reply = send(
            server.address,
            "GET",
            "/v1/runs/r1/result",
            &[("Authorization", &server.host_auth())],
            None,
        )
        .await;
        if reply.status == 404 {
            answered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        answered,
        "clients that read nothing keep every connection of the server"
    );
    // Both stalled clients were cut off by the server, and not before their writes had stalled
    // for `write_stall_ms`: they held their connections until then.
    for writer in stalled {
        let (held, error) = tokio::time::timeout(Duration::from_secs(15), writer)
            .await
            .expect("the server closes a connection whose client reads nothing")
            .unwrap();
        assert!(
            held >= STALL,
            "a stalled connection was closed after {held:?}: {error}"
        );
    }
    server.stop().await;
}

/// A start request with the run ID `run` of the host principal of `server`, as raw bytes
/// without the final CRLF of the head.
fn start_head(server: &Server, run: &str) -> (String, String) {
    let body = remote_run(run, true).to_string();
    let head = format!(
        "POST /v1/runs HTTP/1.1\r\nHost: x\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        server.host_auth(),
        body.len()
    );
    (head, body)
}

/// Whether the run `run` exists.
async fn exists(server: &Server, run: &str) -> bool {
    let reply = server.get(&format!("/v1/runs/{run}/result")).await;
    match reply.status {
        200 => true,
        404 => false,
        other => panic!("result answered {other}: {:?}", reply.json()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn smuggled_requests_never_reach_an_operation() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    let auth = server.host_auth();
    let (hidden_head, hidden_body) = start_head(&server, "smuggled");
    let hidden = format!("{hidden_head}\r\n{hidden_body}");
    // CL.TE and TE.CL: the body is read as chunked, the Content-Length is ignored, and the
    // connection is closed after the answer, so what follows the chunked body is never a
    // request.
    for (index, order) in ["cl-te", "te-cl"].into_iter().enumerate() {
        let chunked = format!("0\r\n\r\n{hidden}");
        let framing = if order == "cl-te" {
            format!(
                "Content-Length: {}\r\nTransfer-Encoding: chunked\r\n",
                chunked.len()
            )
        } else {
            format!(
                "Transfer-Encoding: chunked\r\nContent-Length: {}\r\n",
                chunked.len()
            )
        };
        let request = format!(
            "POST /v1/runs/r{index}/cancel HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\n{framing}\r\n{chunked}"
        );
        let (text, closed) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
        assert_eq!(statuses(&text), vec![404], "{order}: {text}");
        assert!(closed, "{order}: the connection is closed after the answer");
    }
    assert!(!exists(&server, "smuggled").await);

    // Framing that is ambiguous or malformed is refused by the HTTP layer before any
    // operation; whatever is pipelined after it is never answered.
    let refused: [&str; 8] = [
        "Content-Length: 3\r\nContent-Length: 4\r\n",
        "Content-Length: 3, 4\r\n",
        "Content-Length: +3\r\n",
        "Content-Length: -1\r\n",
        "Transfer-Encoding: gzip\r\n",
        "Transfer-Encoding: chunked, gzip\r\n",
        "Transfer-Encoding: identity\r\n",
        "Content-Length: 3\r\n Content-Length: 4\r\n",
    ];
    for framing in refused {
        let request = format!(
            "POST /v1/runs/r1/cancel HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\n{framing}\r\n{{}}\r\n{hidden}"
        );
        let (text, closed) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
        let answered = statuses(&text);
        assert!(
            answered.len() <= 1 && answered.iter().all(|status| *status == 400),
            "{framing:?}: {text}"
        );
        assert!(closed, "{framing:?}: the connection is closed");
    }
    // A chunk size that overflows, a chunk extension of absurd length, and a chunk without its
    // CRLF.
    let long_extension = format!("2;{}\r\n{{}}\r\n0\r\n\r\n", "e".repeat(100_000));
    for body in [
        "fffffffffffffffffffff\r\n{}\r\n0\r\n\r\n".to_owned(),
        long_extension,
        "2\r\n{}0\r\n\r\n".to_owned(),
    ] {
        let request = format!(
            "POST /v1/runs/r1/cancel HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{body}{hidden}"
        );
        let (text, closed) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
        let answered = statuses(&text);
        assert!(answered.len() <= 1, "{text}");
        assert!(closed, "the connection is closed: {text}");
    }
    // HTTP/1.0 has no chunked coding.
    let request = format!(
        "POST /v1/runs/r1/cancel HTTP/1.0\r\nHost: x\r\nAuthorization: {auth}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n{hidden}"
    );
    let (text, closed) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
    assert!(
        statuses(&text).iter().all(|status| *status == 400),
        "{text}"
    );
    assert!(closed);
    // A header line folded onto the next (obsolete line folding) and a space before the colon.
    for header in [
        format!("Authorization: Bearer\r\n {}\r\n", server.host_token),
        format!("Authorization : {auth}\r\n"),
        format!("Authorization: {auth}\r\nX-Folded: a\r\n\tb\r\n"),
    ] {
        let request = format!("GET /v1/runs/r1/result HTTP/1.1\r\nHost: x\r\n{header}\r\n");
        let (text, _) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
        let answered = statuses(&text);
        assert!(
            answered
                .iter()
                .all(|status| *status == 400 || *status == 401),
            "{header:?}: {text}"
        );
    }
    assert!(!exists(&server, "smuggled").await);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pipelined_requests_are_answered_in_order_and_http_1_0_is_served() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    let auth = server.host_auth();
    let (head, body) = start_head(&server, "p1");
    let pipelined = format!(
        "{head}\r\n{body}GET /v1/runs/p1/result HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\n\r\nGET /v1/runs/none/result HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n"
    );
    let (text, closed) = exchange(server.address, pipelined.as_bytes(), EXCHANGE).await;
    assert_eq!(statuses(&text), vec![200, 200, 404], "{text}");
    assert!(closed);
    // A body refused for its size ends the connection: what follows it is not a request.
    let too_large = format!(
        "POST /v1/runs/p1/cancel HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{{}}GET /v1/runs/p1/result HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\n\r\n",
        reins_protocol::http::MAX_BODY_BYTES + 1
    );
    let (text, closed) = exchange(server.address, too_large.as_bytes(), EXCHANGE).await;
    assert_eq!(statuses(&text), vec![400], "{text}");
    assert!(closed);
    // HTTP/1.0: answered and closed; an event stream is delimited by the close.
    let request = format!("GET /v1/runs/p1/result HTTP/1.0\r\nAuthorization: {auth}\r\n\r\n");
    let (text, closed) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
    assert_eq!(statuses(&text), vec![200], "{text}");
    assert!(closed);
    server.post("/v1/runs/p1/cancel", json!({})).await;
    let request = format!(
        "GET /v1/runs/p1/events?after=0 HTTP/1.0\r\nAuthorization: {auth}\r\nAccept: text/event-stream\r\n\r\n"
    );
    let (text, closed) = exchange(server.address, request.as_bytes(), EXCHANGE).await;
    assert!(closed, "{text}");
    assert!(text.contains("event: run.cancelled"), "{text}");
    assert!(text.contains("text/event-stream"), "{text}");
    server.stop().await;
}

/// A client that is still sending a body the server refused gets the answer: the server goes on
/// reading what it drops, because closing with unread bytes resets the connection, and Windows
/// then drops the answer too. Revert check: without the lingering close, the bytes sent after
/// the answer are reset.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_body_is_read_until_the_client_closes() {
    let server = Server::start().await;
    let auth = server.host_auth();
    let head = format!(
        "POST /v1/runs HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        reins_protocol::http::MAX_BODY_BYTES + 1
    );
    let mut connection = TcpStream::connect(server.address).await.unwrap();
    connection.write_all(head.as_bytes()).await.unwrap();
    // The whole answer, and the end of what the server sends.
    let mut answer = String::new();
    tokio::time::timeout(EXCHANGE, connection.read_to_string(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(statuses(&answer), vec![400], "{answer}");
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..16 {
        connection.write_all(&chunk).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(connection);
    // Not for ever: a client that never closes is let go.
    let (text, _) = exchange(server.address, head.as_bytes(), EXCHANGE).await;
    assert_eq!(statuses(&text), vec![400], "{text}");
    let mut connection = TcpStream::connect(server.address).await.unwrap();
    connection.write_all(head.as_bytes()).await.unwrap();
    let began = Instant::now();
    while connection.write_all(b"x").await.is_ok() {
        assert!(began.elapsed() < Duration::from_secs(10), "never closed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server.stop().await;
}

/// A refused request whose body was read to its end leaves nothing to wait for: the connection
/// closes at once when the server stops. Revert check: when every refused request with a body
/// lingers, the end comes two seconds later.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_body_that_was_read_does_not_delay_the_stop() {
    let server = Server::start().await;
    let auth = server.host_auth();
    let mut connection = TcpStream::connect(server.address).await.unwrap();
    let request = format!(
        "POST /v1/runs HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n[]"
    );
    connection.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    let mut chunk = [0; 4096];
    while !answer.ends_with(b"}") {
        let read = tokio::time::timeout(EXCHANGE, connection.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(read, 0, "closed before the answer");
        answer.extend_from_slice(&chunk[..read]);
    }
    let answer = String::from_utf8(answer).unwrap();
    assert_eq!(statuses(&answer), vec![400], "{answer}");
    let began = Instant::now();
    server.stop().await;
    let took = began.elapsed();
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

/// Every host operation and remote-worker step, with a path and a body that would be refused
/// at step 6 or 7 if it got there.
fn every_route() -> Vec<(&'static str, String, bool)> {
    let worker = format!("/v1/workers/{WORKER}");
    vec![
        ("POST", "/v1/runs".to_owned(), true),
        ("GET", "/v1/runs/r1/events?after=0".to_owned(), true),
        ("POST", "/v1/runs/r1/signal".to_owned(), true),
        ("POST", "/v1/runs/r1/requests/q1/resolve".to_owned(), true),
        ("POST", "/v1/runs/r1/cancel".to_owned(), true),
        ("POST", "/v1/runs/r1/resume".to_owned(), true),
        ("GET", "/v1/runs/r1/result".to_owned(), true),
        ("GET", "/v1/runs/r1/artifacts/a1".to_owned(), true),
        ("POST", format!("{worker}/hello"), false),
        ("POST", format!("{worker}/lease"), false),
        ("POST", format!("{worker}/leases/lease_x/delta"), false),
        ("POST", format!("{worker}/leases/lease_x/renew"), false),
        ("POST", format!("{worker}/leases/lease_x/reply"), false),
    ]
}

/// A case of an `Authorization` attack: its name, the headers sent, the `data.reason` expected.
type AuthCase<'a> = (String, Vec<(String, String)>, &'a str);

#[tokio::test(flavor = "multi_thread")]
async fn tokens_are_checked_before_anything_and_never_echoed() {
    let server = Server::start().await;
    let host = server.host_token.clone();
    let worker = server.worker_token.clone();
    let unknown = format!("{}-unknown", "u".repeat(1100));
    let oversized = "o".repeat(20_000);
    let headers: Vec<AuthCase> = vec![
        ("no header".into(), vec![], "token_missing"),
        (
            "another scheme".into(),
            vec![("Authorization".into(), format!("Basic {host}"))],
            "token_missing",
        ),
        (
            "two spaces".into(),
            vec![("Authorization".into(), format!("Bearer  {host}"))],
            "token_missing",
        ),
        (
            "a tab".into(),
            vec![("Authorization".into(), format!("Bearer\t{host}"))],
            "token_missing",
        ),
        (
            "trailing text".into(),
            vec![("Authorization".into(), format!("Bearer {host} x"))],
            "token_missing",
        ),
        (
            "a comma list".into(),
            vec![(
                "Authorization".into(),
                format!("Bearer {host}, Bearer {host}"),
            )],
            "token_missing",
        ),
        (
            "twice".into(),
            vec![
                ("Authorization".into(), format!("Bearer {host}")),
                ("Authorization".into(), format!("Bearer {host}")),
            ],
            "token_missing",
        ),
        (
            "over 1024 characters".into(),
            vec![("Authorization".into(), format!("Bearer {oversized}"))],
            "token_missing",
        ),
        (
            "unknown, 1024 characters".into(),
            vec![(
                "Authorization".into(),
                format!("Bearer {}", &unknown[unknown.len() - 1024..]),
            )],
            "token_invalid",
        ),
        (
            "in a cookie".into(),
            vec![("Cookie".into(), format!("token={host}"))],
            "token_missing",
        ),
        (
            "for a proxy".into(),
            vec![("Proxy-Authorization".into(), format!("Bearer {host}"))],
            "token_missing",
        ),
        (
            "a prefix of the token".into(),
            vec![(
                "Authorization".into(),
                format!("Bearer {}", &host[..host.len() - 1]),
            )],
            "token_invalid",
        ),
        (
            "the token and one more character".into(),
            vec![("Authorization".into(), format!("Bearer {host}a"))],
            "token_invalid",
        ),
    ];
    for (what, headers, reason) in &headers {
        for (method, target, _) in every_route() {
            let mut all: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            all.push(("Content-Type", "text/plain"));
            let reply = send(server.address, method, &target, &all, Some(b"not json")).await;
            reply.assert_protocol();
            assert_eq!(
                (reply.status, reply.code(), reply.data()["reason"].as_str()),
                (401, "unauthorized".to_owned(), Some(*reason)),
                "{what}: {method} {target}"
            );
            let text = format!("{reply:?}{}", String::from_utf8_lossy(&reply.body));
            for secret in [&host, &worker, &oversized] {
                assert!(
                    !text.contains(secret.as_str()),
                    "{what}: a token was echoed"
                );
            }
        }
    }
    // A token in the query is no credential either, and the query is not read before the
    // token is.
    let reply = send(
        server.address,
        "GET",
        &format!("/v1/runs/r1/result?access_token={host}"),
        &[],
        None,
    )
    .await;
    assert_eq!(reply.data()["reason"], "token_missing");
    assert!(!String::from_utf8_lossy(&reply.body).contains(&host));
    // Bytes that are not UTF-8 in the header.
    let mut raw = b"GET /v1/runs/r1/result HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer ".to_vec();
    raw.extend_from_slice(&[0xff; 40]);
    raw.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    let (text, _) = exchange(server.address, &raw, EXCHANGE).await;
    assert!(text.contains("token_missing"), "{text}");

    // Each role on the other's routes: refused before the body is read (the body here is not
    // JSON, which would be a 400).
    for (method, target, host_route) in every_route() {
        let token = if host_route { &worker } else { &host };
        let auth = format!("Bearer {token}");
        let reply = send(
            server.address,
            method,
            &target,
            &[("Authorization", &auth), ("Content-Type", "text/plain")],
            Some(b"not json"),
        )
        .await;
        reply.assert_protocol();
        assert_eq!(
            (reply.status, reply.data()["reason"].as_str()),
            (401, Some("not_permitted")),
            "{method} {target}"
        );
        assert_eq!(
            reply.header("www-authenticate"),
            Some(r#"Bearer realm="reins", error="insufficient_scope""#)
        );
    }
    // A worker principal on another worker name, announced or not.
    let auth = server.worker_auth();
    for name in ["other", "ci-runner2", "Ci-runner", "ci%2Drunner2"] {
        let reply = send(
            server.address,
            "POST",
            &format!("/v1/workers/{name}/lease"),
            &[("Authorization", &auth)],
            None,
        )
        .await;
        assert_eq!(
            (reply.status, reply.data()["reason"].as_str()),
            (401, Some("not_permitted")),
            "{name}"
        );
    }
    // The encoded form of its own name is its name.
    let reply = send(
        server.address,
        "POST",
        "/v1/workers/ci%2Drunner/lease",
        &[("Authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(
        (reply.status, reply.data()["reason"].as_str()),
        (409, Some("hello_required"))
    );
    server.stop().await;
}

/// Percent-encode every byte outside the unreserved set, and a segment of dots completely.
fn encode(segment: &str) -> String {
    reins_protocol::http::encode_path_segment(segment)
}

#[tokio::test(flavor = "multi_thread")]
async fn paths_with_encoded_slashes_dots_and_other_bytes_name_exactly_one_run() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    // Identifiers with every character of meaning in a URL.
    let runs = [
        "a/b",
        "a%2Fb",
        "..",
        ".",
        "a?b#c",
        "a b",
        "%",
        "x/../y",
        "~!$&'()*+,;=:@",
    ];
    for run in runs {
        if run.contains(' ') {
            // A space is no identifier: refused at step 7.
            let reply = server
                .get(&format!("/v1/runs/{}/result", encode(run)))
                .await;
            assert_eq!(
                (reply.status, reply.data()["path"].as_str()),
                (400, Some("/run"))
            );
            continue;
        }
        let started = server.post("/v1/runs", remote_run(run, true)).await;
        assert_eq!(started.status, 200, "{run}: {:?}", started.json());
    }
    for run in runs.iter().filter(|run| !run.contains(' ')) {
        let reply = server
            .get(&format!("/v1/runs/{}/result", encode(run)))
            .await;
        assert_eq!(reply.status, 200, "{run}: {:?}", reply.json());
        assert_eq!(reply.json()["run"], *run);
    }
    // Decoding is done once: `a%252Fb` is the run `a%2Fb`, not `a/b`.
    let reply = server.get("/v1/runs/a%252Fb/result").await;
    assert_eq!(reply.json()["run"], "a%2Fb");
    // Lower-case hex digits decode too.
    let reply = server.get("/v1/runs/a%2fb/result").await;
    assert_eq!(reply.json()["run"], "a/b");
    // A raw `..` is routed as it is: the run `..`, never another route.
    let reply = server.get("/v1/runs/../result").await;
    assert_eq!(reply.json()["run"], "..");
    // Bytes that do not decode to an identifier: refused at step 7 with the parameter.
    for (target, path) in [
        ("/v1/runs/%C3%A9/result", "/run"),
        ("/v1/runs/%C0%AF/result", "/run"),
        ("/v1/runs/%00/result", "/run"),
        ("/v1/runs/%0A/result", "/run"),
        ("/v1/runs/%2/result", "/run"),
        ("/v1/runs/%GG/result", "/run"),
        ("/v1/runs/%/result", "/run"),
        ("/v1/runs/r1/artifacts/%7F", "/ref"),
        ("/v1/runs/r1/requests/%20/resolve", "/request"),
    ] {
        let reply = if target.ends_with("resolve") {
            server
                .post(target, json!({"response": {"decision": "allow"}}))
                .await
        } else {
            server.get(target).await
        };
        assert_eq!(
            (reply.status, reply.code(), reply.data()["path"].as_str()),
            (400, "invalid_message".to_owned(), Some(path)),
            "{target}"
        );
    }
    // An identifier of 200 characters is one; 201 is none.
    let longest = "i".repeat(200);
    assert_eq!(
        server
            .get(&format!("/v1/runs/{longest}/result"))
            .await
            .status,
        404
    );
    let reply = server.get(&format!("/v1/runs/{longest}i/result")).await;
    assert_eq!(reply.status, 400);
    // Raw bytes that are not ASCII in the path are refused by the HTTP layer.
    let auth = server.host_auth();
    let mut raw = b"GET /v1/runs/\xc3\xa9/result HTTP/1.1\r\nHost: x\r\nAuthorization: ".to_vec();
    raw.extend_from_slice(auth.as_bytes());
    raw.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    let (text, _) = exchange(server.address, &raw, EXCHANGE).await;
    assert!(
        statuses(&text).iter().all(|status| *status == 400),
        "{text}"
    );
    // Worker names decode to names only; the path of the lease too.
    let reply = server
        .worker_post(&format!("/v1/workers/{WORKER}/leases/%C3%A9/renew"), None)
        .await;
    assert_eq!(
        (reply.status, reply.data()["path"].as_str()),
        (400, Some("/lease"))
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn content_types_and_codings_other_than_json_are_refused() {
    let server = Server::start().await;
    let auth = server.host_auth();
    for (content_type, accepted) in [
        ("application/json", true),
        ("Application/JSON", true),
        ("application/json; charset=utf-8", true),
        ("application/json;charset=\"UTF-8\"", true),
        ("application/json; charset=latin1", false),
        ("application/json; boundary=x", false),
        ("application/jsonx", false),
        ("application/json-seq", false),
        ("text/json", false),
        ("application/x-www-form-urlencoded", false),
        ("multipart/form-data; boundary=x", false),
        ("", false),
    ] {
        let mut headers = vec![("Authorization", auth.as_str())];
        if !content_type.is_empty() {
            headers.push(("Content-Type", content_type));
        }
        let reply = send(
            server.address,
            "POST",
            "/v1/runs/r1/cancel",
            &headers,
            Some(br#"{"reason": "x"}"#),
        )
        .await;
        reply.assert_protocol();
        if accepted {
            assert_eq!(reply.code(), "not_found", "{content_type}");
        } else {
            assert_eq!(
                (reply.code(), reply.data()["reason"].as_str()),
                ("invalid_message".to_owned(), Some("content_type")),
                "{content_type}"
            );
        }
    }
    for coding in ["gzip", "deflate", "br", "identity, gzip"] {
        let reply = send(
            server.address,
            "POST",
            "/v1/runs/r1/cancel",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
                ("Content-Encoding", coding),
            ],
            Some(b"{}"),
        )
        .await;
        assert_eq!(reply.data()["reason"], "content_type", "{coding}");
    }
    // A byte order mark, a second document, invalid UTF-8, a duplicate member.
    for body in [
        &b"\xef\xbb\xbf{}"[..],
        b"{} {}",
        b"{\"reason\": \"\xff\"}",
        b"{\"reason\": \"a\", \"reason\": \"b\"}",
        b"[]",
        b"null",
        b"{",
    ] {
        let reply = send(
            server.address,
            "POST",
            "/v1/runs/r1/cancel",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some(body),
        )
        .await;
        reply.assert_protocol();
        assert_eq!(
            (reply.code(), reply.data()["reason"].as_str()),
            ("invalid_message".to_owned(), Some("not_json")),
            "{:?}",
            String::from_utf8_lossy(body)
        );
    }
    server.stop().await;
}

/// A JSON value nested `depth` arrays deep.
fn nested(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_nests_128_levels_and_a_deeper_one_fails_at_its_value() {
    // Section 12, rule 8: a free-form value may nest 100 levels, the value itself included, and
    // a body 128, the body itself included; the input of a `start` is level 3. A body deeper than
    // 128 is a JSON text: it fails at step 7 as on a pipe, not as `not_json`.
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    let auth = server.host_auth();
    for (levels, outcome) in [
        (100, "accepted"),
        (101, "too_deep"),
        (126, "too_deep"),
        (127, "not_read"),
        (128, "not_read"),
    ] {
        let mut params = remote_run(&format!("deep{levels}"), true);
        params["task"]["input"] = json!("INPUT");
        let text = params.to_string().replace(
            "\"INPUT\"",
            &format!("{}{}", "[".repeat(levels), "]".repeat(levels)),
        );
        let reply = send(
            server.address,
            "POST",
            "/v1/runs",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some(text.as_bytes()),
        )
        .await;
        reply.assert_protocol();
        if outcome == "accepted" {
            assert_eq!(reply.status, 200, "{levels}: {:?}", reply.json());
            continue;
        }
        assert_eq!(
            (reply.status, reply.code()),
            (400, "invalid_message".to_owned()),
            "{levels}"
        );
        let data = reply.data();
        if outcome == "too_deep" {
            // Refused where the value enters, at the first array of level 101.
            assert_eq!(data["reason"], "too_deep", "{levels}: {data}");
            assert_eq!(data["limit"], 100, "{levels}: {data}");
            assert_eq!(
                data["path"],
                json!(format!("/task/input{}", "/0".repeat(100))),
                "{levels}"
            );
        } else {
            // Not read: the first array of level 129.
            assert_eq!(data.get("reason"), None, "{levels}: {data}");
            assert_eq!(
                data["path"],
                json!(format!("/task/input{}", "/0".repeat(126))),
                "{levels}"
            );
        }
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deep_nesting_is_refused_or_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = format!("sqlite:{}", dir.path().join("runs.db").display());
    let server = Server::with(json!({}), json!({"store": store})).await;
    server.announce(worker_provides()).await;
    let auth = server.host_auth();
    // Absurd depth is refused as a body that is not JSON, without harm to the server.
    for depth in [1_000, 100_000] {
        let body = format!("{{\"reason\": {}}}", nested(depth));
        let reply = send(
            server.address,
            "POST",
            "/v1/runs/r1/cancel",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some(body.as_bytes()),
        )
        .await;
        reply.assert_protocol();
        assert_eq!(reply.code(), "invalid_message", "{depth}");
    }
    // Every depth a start accepts gives a run that can be read, followed and recovered.
    let mut accepted = Vec::new();
    for depth in [100, 120, 124, 125, 126, 127, 128] {
        let run = format!("deep{depth}");
        let mut params = remote_run(&run, true);
        params["task"]["input"] = serde_json::from_str(&nested(depth)).unwrap_or(Value::Null);
        let text = params.to_string().replace("null", &nested(depth));
        let reply = send(
            server.address,
            "POST",
            "/v1/runs",
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            Some(text.as_bytes()),
        )
        .await;
        reply.assert_protocol();
        if reply.status == 200 {
            accepted.push(run);
        } else {
            assert_eq!(
                reply.code(),
                "invalid_message",
                "{depth}: {:?}",
                reply.json()
            );
        }
    }
    assert!(!accepted.is_empty());
    for run in &accepted {
        let lease = server.leased().await;
        assert_eq!(lease["request"]["op"], "decide", "{lease}");
        let result = server.get(&format!("/v1/runs/{run}/result")).await;
        assert_eq!(result.status, 200, "{run}: {:?}", result.json());
        let page = server.get(&format!("/v1/runs/{run}/events?after=0")).await;
        assert_eq!(page.status, 200, "{run}: {:?}", page.json());
    }
    server.stop().await;
    let restarted = Server::with(json!({}), json!({"store": store, "recover": true})).await;
    for run in &accepted {
        let result = restarted.get(&format!("/v1/runs/{run}/result")).await;
        assert_eq!(result.status, 200, "{run}: {:?}", result.json());
        let page = restarted
            .get(&format!("/v1/runs/{run}/events?after=0"))
            .await;
        assert_eq!(page.status, 200, "{run}: {:?}", page.json());
    }
    restarted.announce(worker_provides()).await;
    let mut leased = 0;
    for _ in &accepted {
        let lease = restarted.leased().await;
        assert_eq!(lease["request"]["op"], "decide", "{lease}");
        leased += 1;
    }
    assert_eq!(leased, accepted.len());
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn event_stream_cursors_are_checked_and_ahead_of_the_log_wait_for_the_end() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    for run in ["s1", "s2"] {
        let started = server.post("/v1/runs", remote_run(run, true)).await;
        assert_eq!(started.status, 200);
    }
    // Garbage cursors, before the stream: JSON errors at /after.
    for cursor in [
        "abc",
        "-1",
        "01",
        "1.0",
        "1e3",
        "9007199254740992",
        "0x10",
        "1 2",
        "+1",
    ] {
        let stream = server
            .stream("/v1/runs/s1/events?after=0", &[("Last-Event-ID", cursor)])
            .await;
        assert_eq!(stream.status, 400, "{cursor:?}");
        assert_eq!(
            stream.header("content-type"),
            Some("application/json"),
            "{cursor:?}"
        );
    }
    let mut empty = server
        .stream("/v1/runs/s1/events", &[("Last-Event-ID", "")])
        .await;
    assert_eq!(empty.status, 400);
    drop(empty.rest(Duration::from_millis(100)).await);
    // `limit` and `wait_ms` are not stream parameters.
    for query in ["after=0&limit=5", "after=0&wait_ms=5"] {
        let stream = server
            .stream(&format!("/v1/runs/s1/events?{query}"), &[])
            .await;
        assert_eq!(stream.status, 400, "{query}");
    }
    // A cursor ahead of the log of an active run: nothing is sent but heartbeats until the run
    // ends, and then the stream closes.
    let mut ahead = server
        .stream("/v1/runs/s1/events?after=0", &[("Last-Event-ID", "1000")])
        .await;
    assert_eq!(ahead.status, 200);
    assert_eq!(ahead.next(EXCHANGE).await.unwrap().retry, Some(1000));
    assert!(ahead.next(Duration::from_millis(500)).await.is_none());
    let cancelled = server.post("/v1/runs/s1/cancel", json!({})).await;
    assert_eq!(cancelled.status, 200);
    let rest = ahead.rest(EXCHANGE).await;
    assert!(
        rest.iter().all(|message| message.data.is_none()),
        "{rest:?}"
    );
    assert!(ahead.ended(), "the stream closes after the run ended");
    // The same cursor on a run in a final state closes at once.
    let mut done = server
        .stream("/v1/runs/s1/events", &[("Last-Event-ID", "1000")])
        .await;
    assert_eq!(done.status, 200);
    let rest = done.rest(EXCHANGE).await;
    assert!(
        rest.iter().all(|message| message.data.is_none()),
        "{rest:?}"
    );
    assert!(done.ended());
    // A cursor taken from another run is only a number: the events of this run after it.
    let mut other = server
        .stream("/v1/runs/s2/events?after=0", &[("Last-Event-ID", "1")])
        .await;
    assert_eq!(other.next(EXCHANGE).await.unwrap().retry, Some(1000));
    server.post("/v1/runs/s2/cancel", json!({})).await;
    let rest = other.rest(EXCHANGE).await;
    let events: Vec<&Value> = rest
        .iter()
        .filter_map(|message| message.data.as_ref())
        .collect();
    assert!(!events.is_empty());
    assert!(events
        .iter()
        .all(|event| event["run"] == "s2" && event["seq"].as_u64() > Some(1)));
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_a_client_drops_give_their_place_back_at_once() {
    // A long heartbeat: the server must notice a closed connection without writing to it.
    let server = Server::with(json!({"heartbeat_ms": 15000}), json!({})).await;
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run("d1", true)).await;
    assert_eq!(started.status, 200);
    let limit = reins_protocol::http::MIN_CONCURRENT_PER_PRINCIPAL;
    for round in 0..3 {
        let mut streams = Vec::new();
        for _ in 0..limit {
            let mut stream = server.stream("/v1/runs/d1/events?after=0", &[]).await;
            assert_eq!(stream.status, 200);
            let first = stream.next(EXCHANGE).await.unwrap();
            assert_eq!(first.retry, Some(1000), "round {round}: {first:?}");
            assert_eq!(stream.header("retry-after"), None, "round {round}");
            streams.push(stream);
        }
        // Disconnect in the middle of the stream, without reading the rest.
        drop(streams);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_whose_client_left_takes_nothing() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    // A worker asks for a lease, waits, and goes away before anything is queued.
    let auth = server.worker_auth();
    let request = format!(
        "POST /v1/workers/{WORKER}/lease HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: 18\r\n\r\n{{\"wait_ms\": 20000}}"
    );
    let mut gone = TcpStream::connect(server.address).await.unwrap();
    gone.write_all(request.as_bytes()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(gone);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The next request is for the worker that is still there.
    let started = server.post("/v1/runs", remote_run("g1", true)).await;
    assert_eq!(started.status, 200);
    let reply = server.lease(2000).await;
    assert_eq!(
        reply.status, 200,
        "the request was leased to a client that had gone"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_response_body_is_larger_than_the_largest_message() {
    let server = Server::start().await;
    server.announce(worker_provides()).await;
    let started = server.post("/v1/runs", remote_run("big", true)).await;
    assert_eq!(started.status, 200);
    let lease = server.leased().await;
    // The largest reply a worker may send: a finish whose output fills it.
    let max = reins_protocol::http::MAX_BODY_BYTES;
    let mut reply = decision(&lease["request"], json!({"type": "finish", "output": ""}));
    let frame = reply.to_string().len();
    reply["action"]["output"] = json!("x".repeat(max - frame));
    let body = reply.to_string();
    assert_eq!(body.len(), max);
    let auth = server.worker_auth();
    let answered = send(
        server.address,
        "POST",
        &format!(
            "/v1/workers/{WORKER}/leases/{}/reply",
            lease["lease"].as_str().unwrap()
        ),
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        Some(body.as_bytes()),
    )
    .await;
    assert_eq!(answered.status, 200, "{:?}", answered.json());
    let host = server.host_auth();
    for target in [
        "/v1/runs/big/result?wait_ms=10000",
        "/v1/runs/big/events?after=0&limit=1000",
        "/v1/runs/big/events?after=0&limit=1",
    ] {
        let reply = send(
            server.address,
            "GET",
            target,
            &[("Authorization", &host)],
            None,
        )
        .await;
        reply.assert_protocol();
        assert!(
            reply.body.len() <= max,
            "{target}: a body of {} bytes",
            reply.body.len()
        );
    }
    // The output fitted the reply, but not the result and the final event around it: the run
    // failed at the decision, so that its result can be read (an event that alone exceeds a
    // body would be refused as `internal`, the pipe's answer to a reply too large for a line).
    let result = server.get("/v1/runs/big/result").await;
    assert_eq!(result.status, 200, "{:?}", result.json());
    let result = result.json();
    assert_eq!(result["status"], "failed", "{result}");
    assert_eq!(result["error"]["code"], "controller_failed", "{result}");
    assert_eq!(
        result["error"]["data"]["cause"]["code"], "internal",
        "{result}"
    );
    // Event by event: every page fits.
    let mut after = 0;
    let mut refused = 0;
    for _ in 0..100 {
        let reply = send(
            server.address,
            "GET",
            &format!("/v1/runs/big/events?after={after}&limit=1"),
            &[("Authorization", &host)],
            None,
        )
        .await;
        reply.assert_protocol();
        assert!(
            reply.body.len() <= max,
            "after {after}: {} bytes",
            reply.body.len()
        );
        if reply.status != 200 {
            assert_eq!(reply.code(), "internal", "{:?}", reply.json());
            refused += 1;
            after += 1;
            continue;
        }
        let page = reply.json();
        if page["events"].as_array().unwrap().is_empty() {
            break;
        }
        after = page["next"].as_u64().unwrap();
    }
    assert_eq!(refused, 0, "no event is too large");
    server.stop().await;
}

/// Run `run` with the remote controller to its end, with an output of `size` bytes.
async fn finish_large(server: &Server, run: &str, size: usize) {
    let started = server.post("/v1/runs", remote_run(run, false)).await;
    assert_eq!(started.status, 200, "{:?}", started.json());
    let lease = server.leased().await;
    let reply = decision(
        &lease["request"],
        json!({"type": "finish", "output": "x".repeat(size)}),
    );
    let answered = server
        .on_lease(lease["lease"].as_str().unwrap(), "reply", Some(reply))
        .await;
    assert_eq!(answered.status, 200, "{:?}", answered.json());
    assert_eq!(server.settle(run).await["status"], "completed");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_stream_nobody_reads_gives_its_connection_back() {
    // The stream's task has put every event into the response and ended, but the reader takes
    // nothing: the answer must not hold the connection for ever.
    let server = Server::with(
        json!({"limits": {"connections": 3, "write_stall_ms": 500}}),
        json!({}),
    )
    .await;
    server.announce(worker_provides()).await;
    finish_large(&server, "big", 12 << 20).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let auth = server.host_auth();
    let mut streams = Vec::new();
    for _ in 0..3 {
        let stream = stream_with(
            server.address,
            "/v1/runs/big/events?after=0",
            &[("Authorization", &auth)],
            Some(1024),
        )
        .await;
        assert_eq!(stream.status, 200);
        streams.push(stream);
    }
    let begun = Instant::now();
    let mut answered = false;
    while begun.elapsed() < Duration::from_secs(15) {
        let reply = send(
            server.address,
            "GET",
            "/v1/runs/big/result",
            &[("Authorization", &auth)],
            None,
        )
        .await;
        if reply.status != 0 {
            answered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(answered, "streams nobody reads keep every connection");
    drop(streams);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shutdown_ends_every_kind_of_open_request_in_time() {
    // Stalled writers, an unread stream, a waiting lease, a held lease, a long poll, a head and
    // a body that never finish: the endpoint stops within its drain time anyway.
    let server = Server::with(
        json!({"limits": {"header_read_ms": 60000, "body_read_ms": 60000}}),
        json!({}),
    )
    .await;
    server.announce(worker_provides()).await;
    finish_large(&server, "big", 12 << 20).await;
    let auth = server.host_auth();
    let unread = stream_with(
        server.address,
        "/v1/runs/big/events?after=0",
        &[("Authorization", &auth)],
        Some(1024),
    )
    .await;
    assert_eq!(unread.status, 200);
    let started = server.post("/v1/runs", remote_run("held", false)).await;
    assert_eq!(started.status, 200);
    let held = server.leased().await;
    let started = server.post("/v1/runs", remote_run("polled", true)).await;
    assert_eq!(started.status, 200);
    let mut raw = Vec::new();
    // A stalled writer.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(1024).unwrap();
    let mut connection = socket.connect(server.address).await.unwrap();
    let writer = tokio::spawn(async move {
        let request = b"GET /v1/runs/r1/result HTTP/1.1\r\nHost: x\r\n\r\n".repeat(100_000);
        let _ = connection.write_all(&request).await;
        connection
    });
    // A head and a body that never end.
    let mut head = TcpStream::connect(server.address).await.unwrap();
    head.write_all(b"GET /v1/runs/big/result HTTP/1.1\r\nHost: x\r\nX-Slow: ")
        .await
        .unwrap();
    raw.push(head);
    let mut body = TcpStream::connect(server.address).await.unwrap();
    body.write_all(
        format!(
            "POST /v1/runs HTTP/1.1\r\nHost: x\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n{{\"run\":"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    raw.push(body);
    // A waiting lease (the queue is empty once the polled run's decide is leased) and a long
    // poll.
    let decide = server.leased().await;
    assert_eq!(decide["request"]["run"], "polled");
    let (address, worker) = (server.address, server.worker_auth());
    let waiting = tokio::spawn(async move {
        send(
            address,
            "POST",
            &format!("/v1/workers/{WORKER}/lease"),
            &[
                ("Authorization", &worker),
                ("Content-Type", "application/json"),
            ],
            Some(br#"{"wait_ms": 60000}"#),
        )
        .await
    });
    let poller = auth.clone();
    let polling = tokio::spawn(async move {
        send(
            address,
            "GET",
            "/v1/runs/polled/result?wait_ms=60000",
            &[("Authorization", &poller)],
            None,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let begun = Instant::now();
    server.stop().await;
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    let waited = waiting.await.unwrap();
    assert_eq!(waited.status, 204, "the waiting lease ends with nothing");
    let polled = polling.await.unwrap();
    assert_eq!(polled.status, 200, "the long poll ends with what there is");
    assert_eq!(polled.json()["status"], "running");
    // The held lease cannot be answered: nothing listens any more, and every connection,
    // stalled or not, is closed.
    assert!(held["lease"].is_string());
    assert!(
        TcpStream::connect(address).await.is_err(),
        "the listener is closed"
    );
    for mut connection in raw {
        let mut buffer = Vec::new();
        let read = tokio::time::timeout(EXCHANGE, connection.read_to_end(&mut buffer)).await;
        assert!(read.is_ok(), "a connection outlived the endpoint");
    }
    writer.abort();
    drop(unread);
}
