use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use nemo_lb::LoadBalancer;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
    time::timeout,
};

async fn spawn_echo_backend(name: &'static str) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| async move {
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let text = format!("{}:{}", name, String::from_utf8_lossy(&body));
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(text))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (format!("http://{}", address), task)
}

async fn spawn_inspect_backend() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(|req: Request<Incoming>| async move {
                    let (parts, body) = req.into_parts();
                    let body = body.collect().await.unwrap().to_bytes();
                    let status = if parts.uri.path() == "/status" {
                        hyper::StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        hyper::StatusCode::OK
                    };
                    let headers = parts.headers;
                    let header = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                    };
                    let text = format!(
                        "{} {}|host={}|connection={}|keep-alive={}|x-hop={}|x-test={}|body={}",
                        parts.method,
                        parts.uri,
                        header("host"),
                        header("connection"),
                        header("keep-alive"),
                        header("x-hop"),
                        header("x-test"),
                        String::from_utf8_lossy(&body),
                    );
                    let mut response = Response::new(Full::new(Bytes::from(text)));
                    *response.status_mut() = status;
                    Ok::<_, Infallible>(response)
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (format!("http://{}", address), task)
}

async fn spawn_lb(backends: Vec<String>) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let lb = LoadBalancer::new(backends).unwrap();
    let task = tokio::spawn(async move {
        lb.serve(listener).await.unwrap();
    });
    (port, task)
}

async fn request(port: u16, body: &str) -> (reqwest::StatusCode, reqwest::header::HeaderMap, String) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", port))
        .body(body.to_owned())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let text = response.text().await.unwrap();
    (status, headers, text)
}

async fn unused_backend_url() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{}", address)
}

fn chat(system: &str, messages: Value) -> String {
    json!({ "system": system, "messages": messages }).to_string()
}

fn shared_chat(user: &str, follow_up: bool) -> String {
    let mut messages = vec![
        json!({ "role": "system", "content": "Eres un asistente compartido." }),
        json!({ "role": "user", "content": user }),
    ];
    if follow_up {
        messages.push(json!({ "role": "assistant", "content": "..." }));
        messages.push(json!({ "role": "user", "content": "continúa" }));
    }
    json!({
        "tools": [{ "type": "function", "function": { "name": "ping" } }],
        "messages": messages,
    })
    .to_string()
}

#[tokio::test]
async fn distributes_new_conversations() {
    let (a_url, a_task) = spawn_echo_backend("A").await;
    let (b_url, b_task) = spawn_echo_backend("B").await;
    let (port, lb_task) = spawn_lb(vec![a_url, b_url]).await;

    let mut results = Vec::new();
    for _ in 0..4 {
        results.push(request(port, "hola").await.2);
    }
    assert_eq!(results, ["A:hola", "B:hola", "A:hola", "B:hola"]);

    lb_task.abort();
    a_task.abort();
    b_task.abort();
}

#[tokio::test]
async fn forwards_methods_paths_bodies_and_end_to_end_headers() {
    let (backend_url, backend_task) = spawn_inspect_backend().await;
    let authority = backend_url.trim_start_matches("http://").to_owned();
    let (port, lb_task) = spawn_lb(vec![backend_url]).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .put(format!(
            "http://127.0.0.1:{}/v1/chat/completions%2Fraw?x=a%20b&y=2",
            port
        ))
        .header("host", "original")
        .header("connection", "keep-alive, x-hop")
        .header("keep-alive", "timeout=5")
        .header("x-hop", "remove")
        .header("x-test", "yes")
        .body("payload")
        .send()
        .await
        .unwrap();
    let text = response.text().await.unwrap();

    assert!(
        text.starts_with("PUT /v1/chat/completions%2Fraw?x=a%20b&y=2|"),
        "{text}"
    );
    assert!(text.contains(&format!("host={authority}|")), "{text}");
    assert!(text.contains("connection=close|"), "{text}");
    assert!(text.contains("keep-alive=|"), "{text}");
    assert!(text.contains("x-hop=|"), "{text}");
    assert!(text.contains("x-test=yes|"), "{text}");
    assert!(text.ends_with("body=payload"), "{text}");

    lb_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn preserves_dot_segments_on_the_wire() {
    let (backend_url, backend_task) = spawn_inspect_backend().await;
    let (port, lb_task) = spawn_lb(vec![backend_url]).await;
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    client
        .write_all(
            b"PUT /a/../b?x=a%20b HTTP/1.1\r\nHost: original\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(1), client.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&response);
    assert!(text.contains("PUT /a/../b?x=a%20b|"), "{text}");

    lb_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn proxies_http_errors_without_marking_the_backend_failed() {
    let (backend_url, backend_task) = spawn_inspect_backend().await;
    let (port, lb_task) = spawn_lb(vec![backend_url]).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    for _ in 0..2 {
        let response = client
            .post(format!("http://127.0.0.1:{}/status", port))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.text().await.unwrap().contains("body={}"));
    }

    lb_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn retries_a_healthy_backend_after_connection_failure() {
    let (live_url, live_task) = spawn_echo_backend("Live").await;
    let dead_url = unused_backend_url().await;
    let (port, lb_task) = spawn_lb(vec![dead_url, live_url]).await;

    let (status, _, text) = request(port, "hola").await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(text, "Live:hola");

    lb_task.abort();
    live_task.abort();
}

#[tokio::test]
async fn returns_retryable_502_when_no_backend_is_healthy() {
    let dead_url = unused_backend_url().await;
    let (port, lb_task) = spawn_lb(vec![dead_url]).await;

    let (status, headers, text) = request(port, "").await;
    assert_eq!(status, reqwest::StatusCode::BAD_GATEWAY);
    assert_eq!(headers.get("x-should-retry").unwrap(), "false");
    assert_eq!(text, "No backend available");

    lb_task.abort();
}

#[tokio::test]
async fn keeps_each_conversation_on_its_prefix_cache_backend() {
    let (a_url, a_task) = spawn_echo_backend("A").await;
    let (b_url, b_task) = spawn_echo_backend("B").await;
    let (port, lb_task) = spawn_lb(vec![a_url, b_url]).await;

    let first = chat("sistema A", json!([{ "role": "user", "content": "hola" }]));
    let second = chat(
        "sistema A",
        json!([
            { "role": "user", "content": "hola" },
            { "role": "assistant", "content": "..." },
            { "role": "user", "content": "otra" }
        ]),
    );
    let third = chat("sistema B", json!([{ "role": "user", "content": "hola" }]));
    let fourth = chat(
        "sistema B",
        json!([
            { "role": "user", "content": "hola" },
            { "role": "assistant", "content": "..." },
            { "role": "user", "content": "otra" }
        ]),
    );

    let mut results = Vec::new();
    for body in [first, second, third, fourth] {
        results.push(request(port, &body).await.2);
    }
    assert_eq!(
        results.iter().map(|text| &text[..1]).collect::<Vec<_>>(),
        ["A", "A", "B", "B"]
    );

    lb_task.abort();
    a_task.abort();
    b_task.abort();
}

#[tokio::test]
async fn separates_new_conversations_with_a_shared_system_prefix() {
    let (a_url, a_task) = spawn_echo_backend("A").await;
    let (b_url, b_task) = spawn_echo_backend("B").await;
    let (port, lb_task) = spawn_lb(vec![a_url, b_url]).await;

    let first_a = request(port, &shared_chat("conversación A", false)).await.2;
    let first_b = request(port, &shared_chat("conversación B", false)).await.2;
    let second_a = request(port, &shared_chat("conversación A", true)).await.2;
    let second_b = request(port, &shared_chat("conversación B", true)).await.2;

    assert_eq!(
        [&first_a, &first_b, &second_a, &second_b]
            .iter()
            .map(|text| &text[..1])
            .collect::<Vec<_>>(),
        ["A", "B", "A", "B"]
    );

    lb_task.abort();
    a_task.abort();
    b_task.abort();
}

fn find_header_end(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_request(socket: &mut TcpStream) {
    let mut data = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let count = socket.read(&mut buffer).await.unwrap();
        if count == 0 {
            return;
        }
        data.extend_from_slice(&buffer[..count]);
        if let Some(end) = find_header_end(&data) {
            let headers = String::from_utf8_lossy(&data[..end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-length") {
                        value.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            if data.len() >= end + 4 + content_length {
                return;
            }
        }
    }
}

async fn spawn_streaming_backend() -> (String, Arc<Notify>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let release = Arc::new(Notify::new());
    let task_release = release.clone();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nfirst\r\n",
            )
            .await
            .unwrap();
        task_release.notified().await;
        socket
            .write_all(b"6\r\nsecond\r\n0\r\n\r\n")
            .await
            .unwrap();
    });
    (format!("http://{}", address), release, task)
}

#[tokio::test]
async fn streams_response_chunks_without_buffering_the_response() {
    let (backend_url, release, backend_task) = spawn_streaming_backend().await;
    let (port, lb_task) = spawn_lb(vec![backend_url]).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut response = client
        .post(format!("http://127.0.0.1:{}/v1/chat/completions", port))
        .body("{}")
        .send()
        .await
        .unwrap();

    let first = timeout(Duration::from_secs(1), response.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, Bytes::from_static(b"first"));
    release.notify_one();
    assert_eq!(response.text().await.unwrap(), "second");

    lb_task.abort();
    backend_task.abort();
}

async fn spawn_cancellation_backend(
    send_first_chunk: bool,
) -> (String, Arc<Notify>, Arc<Notify>, Arc<AtomicBool>, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let received = Arc::new(Notify::new());
    let closed_notification = Arc::new(Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    let task_received = received.clone();
    let task_closed_notification = closed_notification.clone();
    let task_closed = closed.clone();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        if send_first_chunk {
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nfirst\r\n",
                )
                .await
                .unwrap();
        }
        task_received.notify_one();
        let mut buffer = [0u8; 1024];
        loop {
            match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => {
                    task_closed.store(true, Ordering::SeqCst);
                    task_closed_notification.notify_one();
                    break;
                }
                Ok(_) => {}
            }
        }
    });
    (format!("http://{}", address), received, closed_notification, closed, task)
}

async fn send_raw_chat(port: u16) -> TcpStream {
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    client
        .write_all(
            b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
        )
        .await
        .unwrap();
    client
}

#[tokio::test]
async fn cancels_upstream_before_the_first_response_byte() {
    let (backend_url, received, closed_notification, closed, backend_task) =
        spawn_cancellation_backend(false).await;
    let (port, lb_task) = spawn_lb(vec![backend_url]).await;
    let client = send_raw_chat(port).await;

    timeout(Duration::from_secs(1), received.notified())
        .await
        .unwrap();
    drop(client);
    timeout(Duration::from_secs(1), closed_notification.notified())
        .await
        .unwrap();
    assert!(closed.load(Ordering::SeqCst));

    lb_task.abort();
    backend_task.abort();
}

#[tokio::test]
async fn cancels_upstream_after_the_first_response_chunk() {
    let (backend_url, received, closed_notification, closed, backend_task) =
        spawn_cancellation_backend(true).await;
    let (port, lb_task) = spawn_lb(vec![backend_url]).await;
    let mut client = send_raw_chat(port).await;

    timeout(Duration::from_secs(1), received.notified())
        .await
        .unwrap();
    let mut data = Vec::new();
    let mut buffer = [0u8; 1024];
    timeout(Duration::from_secs(1), async {
        while !data.windows(5).any(|window| window == b"first") {
            let count = client.read(&mut buffer).await.unwrap();
            if count == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..count]);
        }
    })
    .await
    .unwrap();
    assert!(data.windows(5).any(|window| window == b"first"));
    drop(client);
    timeout(Duration::from_secs(1), closed_notification.notified())
        .await
        .unwrap();
    assert!(closed.load(Ordering::SeqCst));

    lb_task.abort();
    backend_task.abort();
}
