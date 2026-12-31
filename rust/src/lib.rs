use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    error::Error,
    io,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures_util::{stream, StreamExt};
use http_body_util::{
    combinators::UnsyncBoxBody, BodyExt, Full, StreamBody,
};
use hyper::{
    header::{HeaderMap, HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST},
    body::Frame,
    service::service_fn,
    Request, Response, StatusCode, Uri,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use url::Url;

const FAILURE_WINDOW_MS: u128 = 15_000;
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

type BoxError = Box<dyn Error + Send + Sync + 'static>;
type ResponseBody = UnsyncBoxBody<Bytes, BoxError>;
type UpstreamClient = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Full<Bytes>,
>;

#[derive(Clone, Debug, Eq, PartialEq)]
struct PrefixEntry {
    hash: String,
    chars: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Kid {
    Next(String),
    Shared,
}

#[derive(Default)]
struct TargetState {
    active: usize,
    failed_until: u128,
    prefixes: HashSet<String>,
}

struct State {
    targets: Vec<TargetState>,
    next: usize,
    kids: HashMap<String, Kid>,
}

struct Backend {
    scheme: http::uri::Scheme,
    authority: http::uri::Authority,
    host: String,
}

struct Inner {
    backends: Vec<Backend>,
    state: Mutex<State>,
    client: UpstreamClient,
}

/// HTTP load balancer with the Node implementation's prefix-cache affinity.
#[derive(Clone)]
pub struct LoadBalancer {
    inner: Arc<Inner>,
}

#[derive(Clone)]
struct Candidate {
    index: usize,
    active: usize,
    owned: usize,
    order: usize,
}

struct ActiveGuard {
    inner: Arc<Inner>,
    index: usize,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let active = &mut state.targets[self.index].active;
        *active = active.saturating_sub(1);
    }
}

impl LoadBalancer {
    pub fn new(backends: Vec<String>) -> Result<Self, String> {
        let backends = backends
            .iter()
            .map(|url| parse_backend(url))
            .collect::<Result<Vec<_>, _>>()?;
        // Keep the lightweight Ring provider; rustls deprecates it in favor of aws-lc-rs.
        #[allow(deprecated)]
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
            .map_err(|error| error.to_string())?
            .https_or_http()
            .enable_http1()
            .build();
        let mut builder = hyper_util::client::legacy::Client::builder(TokioExecutor::new());
        builder
            .retry_canceled_requests(false)
            .pool_max_idle_per_host(0);
        let client: UpstreamClient = builder.build(connector);
        let state = State {
            targets: (0..backends.len()).map(|_| TargetState::default()).collect(),
            next: 0,
            kids: HashMap::new(),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                backends,
                state: Mutex::new(state),
                client,
            }),
        })
    }

    /// Serve HTTP/1.1 connections until the listener is closed.
    pub async fn serve(self, listener: TcpListener) -> io::Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let lb = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request| {
                    let lb = lb.clone();
                    async move { lb.handle(request).await }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    }

    async fn handle(&self, request: Request<hyper::body::Incoming>) -> Result<Response<ResponseBody>, hyper::Error> {
        let (parts, incoming) = request.into_parts();
        let body = incoming.collect().await?.to_bytes();
        let chain = parse_chain(&body);

        let (candidates, is_new) = self.plan(&chain);
        let mut position = 0;
        let mut attempted = HashSet::new();
        loop {
            while position < candidates.len() && attempted.contains(&candidates[position]) {
                position += 1;
            }
            if position >= candidates.len() {
                return Ok(no_backend_available());
            }

            let index = candidates[position];
            position += 1;
            if !attempted.insert(index) {
                continue;
            }

            let guard = self.begin_attempt(index, &chain);
            let headers = request_headers(
                &parts.headers,
                &self.inner.backends[index],
                body.len(),
                &parts.method,
            );
            let mut upstream_request = Request::new(Full::new(body.clone()));
            *upstream_request.method_mut() = parts.method.clone();
            *upstream_request.uri_mut() = upstream_uri(&self.inner.backends[index], &parts.uri);
            *upstream_request.headers_mut() = headers;
            let result = self.inner.client.request(upstream_request).await;

            match result {
                Ok(response) => {
                    self.response_received(index, is_new);
                    return Ok(proxy_response(response, guard));
                }
                Err(_) => {
                    drop(guard);
                    self.mark_failed(index, &chain);
                }
            }
        }
    }

    fn plan(&self, chain: &[PrefixEntry]) -> (Vec<usize>, bool) {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let count = state.targets.len();
        if count == 0 {
            return (Vec::new(), true);
        }

        let now = now_millis();
        let last_shared = shared_prefix_index(chain, &state.kids);
        let mut scored = Vec::new();
        for (index, target) in state.targets.iter().enumerate() {
            if target.failed_until > now {
                continue;
            }
            scored.push(Candidate {
                index,
                active: target.active,
                owned: sticky_chars(chain, target, last_shared),
                order: (index + count - state.next) % count,
            });
        }

        let sticky = scored
            .iter()
            .filter(|candidate| candidate.owned > 0)
            .min_by(|a, b| {
                b.owned
                    .cmp(&a.owned)
                    .then_with(|| by_load(a, b))
            })
            .map(|candidate| candidate.index);
        let is_new = sticky.is_none();

        let mut candidates = if let Some(sticky_index) = sticky {
            let sticky_candidate = scored
                .iter()
                .find(|candidate| candidate.index == sticky_index)
                .unwrap()
                .clone();
            let mut rest: Vec<Candidate> = scored
                .iter()
                .filter(|candidate| candidate.index != sticky_index)
                .cloned()
                .collect();
            rest.sort_by(by_load);
            let mut result = vec![sticky_candidate];
            result.extend(rest);
            result
        } else {
            scored.sort_by(by_load);
            scored
        };

        (candidates.drain(..).map(|candidate| candidate.index).collect(), is_new)
    }

    fn begin_attempt(&self, index: usize, chain: &[PrefixEntry]) -> ActiveGuard {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.targets[index].active += 1;
        let State { targets, kids, .. } = &mut *state;
        remember(chain, &mut targets[index], kids);
        ActiveGuard {
            inner: self.inner.clone(),
            index,
        }
    }

    fn response_received(&self, index: usize, is_new: bool) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.targets[index].failed_until = 0;
        if is_new && !state.targets.is_empty() {
            state.next = (index + 1) % state.targets.len();
        }
    }

    fn mark_failed(&self, index: usize, chain: &[PrefixEntry]) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let target = &mut state.targets[index];
        target.failed_until = now_millis().saturating_add(FAILURE_WINDOW_MS);
        for entry in chain {
            target.prefixes.remove(&entry.hash);
        }
    }
}

fn parse_backend(input: &str) -> Result<Backend, String> {
    let url = Url::parse(input).map_err(|error| format!("invalid backend {input:?}: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(format!("backend must be an HTTP(S) URL: {input:?}"));
    }
    let scheme: http::uri::Scheme = url
        .scheme()
        .parse()
        .map_err(|_| format!("invalid backend scheme: {input:?}"))?;
    let authority: http::uri::Authority = url[url::Position::BeforeHost..url::Position::AfterPort]
        .parse()
        .map_err(|_| format!("invalid backend authority: {input:?}"))?;
    let host = authority.to_string();
    Ok(Backend {
        scheme,
        authority,
        host,
    })
}

fn upstream_uri(backend: &Backend, uri: &Uri) -> Uri {
    let mut parts = http::uri::Parts::default();
    parts.scheme = Some(backend.scheme.clone());
    parts.authority = Some(backend.authority.clone());
    parts.path_and_query = Some(
        uri.path_and_query()
            .cloned()
            .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/")),
    );
    Uri::from_parts(parts).expect("backend and request URIs are valid")
}

fn request_headers(
    source: &HeaderMap,
    backend: &Backend,
    body_len: usize,
    method: &hyper::Method,
) -> HeaderMap {
    let mut headers = source.clone();
    strip_hop_by_hop(&mut headers);
    headers.insert(
        HOST,
        HeaderValue::from_str(&backend.host).expect("a URL host is a valid header value"),
    );
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    if body_len > 0 || (method != hyper::Method::GET && method != hyper::Method::HEAD) {
        headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&body_len.to_string()).expect("a content length is valid"),
        );
    }
    headers
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let mut connection_tokens = Vec::new();
    for value in headers.get_all(CONNECTION) {
        if let Ok(value) = value.to_str() {
            connection_tokens.extend(
                value
                    .split(',')
                    .map(|token| token.trim().to_ascii_lowercase()),
            );
        }
    }
    for name in HOP_BY_HOP_HEADERS {
        headers.remove(*name);
    }
    for token in connection_tokens {
        if let Ok(name) = HeaderName::from_bytes(token.as_bytes()) {
            headers.remove(name);
        }
    }
}

fn no_backend_available() -> Response<ResponseBody> {
    let mut response = Response::new(full_body(Bytes::from_static(b"No backend available")));
    *response.status_mut() = StatusCode::BAD_GATEWAY;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-should-retry"),
        HeaderValue::from_static("false"),
    );
    response
}

fn full_body(bytes: Bytes) -> ResponseBody {
    Full::new(bytes)
        .map_err(|never: Infallible| -> BoxError { match never {} })
        .boxed_unsync()
}

fn proxy_response(response: Response<hyper::body::Incoming>, guard: ActiveGuard) -> Response<ResponseBody> {
    let (parts, body) = response.into_parts();
    let status = parts.status;
    let mut headers = parts.headers;
    strip_hop_by_hop(&mut headers);

    let upstream = body.into_data_stream();
    let stream = stream::unfold(
        (upstream, guard),
        |(mut upstream, guard)| async move {
            match upstream.next().await {
                Some(chunk) => Some((
                    chunk
                        .map(Frame::data)
                        .map_err(|error| Box::new(error) as BoxError),
                    (upstream, guard),
                )),
                None => None,
            }
        },
    );
    let body = StreamBody::new(stream).boxed_unsync();
    let mut outgoing = Response::new(body);
    *outgoing.status_mut() = status;
    *outgoing.headers_mut() = headers;
    outgoing
}

fn by_load(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    a.active
        .cmp(&b.active)
        .then_with(|| a.order.cmp(&b.order))
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn canonicalize(value: &Value) -> String {
    let mut output = String::new();
    write_canonical(value, &mut output);
    output
}

fn write_canonical(value: &Value, output: &mut String) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        Value::Number(number) => {
            let number = number
                .as_f64()
                .expect("serde_json numbers are representable as f64");
            output.push_str(ryu_js::Buffer::new().format_finite(number));
        }
        Value::String(value) => output.push_str(
            &serde_json::to_string(value).expect("serializing a string cannot fail"),
        ),
        Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical(value, output);
            }
            output.push(']');
        }
        Value::Object(values) => {
            let mut entries: Vec<_> = values.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            output.push('{');
            for (index, (key, value)) in entries.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(
                    &serde_json::to_string(key).expect("serializing a key cannot fail"),
                );
                output.push(':');
                write_canonical(value, output);
            }
            output.push('}');
        }
    }
}

fn parse_chain(body: &[u8]) -> Vec<PrefixEntry> {
    if body.is_empty() {
        return Vec::new();
    }
    serde_json::from_str::<Value>(&String::from_utf8_lossy(body))
        .ok()
        .map(|value| prefix_chain(&value))
        .unwrap_or_default()
}

fn prefix_chain(body: &Value) -> Vec<PrefixEntry> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    if messages.is_empty() {
        return Vec::new();
    }

    let head = serde_json::json!({
        "tools": body.get("tools").cloned().unwrap_or(Value::Null),
        "system": body.get("system").cloned().unwrap_or(Value::Null),
    });
    let mut hash = Sha256::new();
    hash.update(canonicalize(&head).as_bytes());
    let mut chain = Vec::with_capacity(messages.len());
    let mut chars = 0;
    for message in messages {
        let text = canonicalize(message);
        hash.update([0x1e]);
        hash.update(text.as_bytes());
        chars += text.encode_utf16().count();
        chain.push(PrefixEntry {
            hash: hex::encode(hash.clone().finalize()),
            chars,
        });
    }
    chain
}

fn remember(chain: &[PrefixEntry], target: &mut TargetState, kids: &mut HashMap<String, Kid>) {
    for (index, entry) in chain.iter().enumerate() {
        target.prefixes.insert(entry.hash.clone());
        if let Some(next) = chain.get(index + 1) {
            match kids.get(&entry.hash) {
                None => {
                    kids.insert(entry.hash.clone(), Kid::Next(next.hash.clone()));
                }
                Some(Kid::Shared) => {}
                Some(Kid::Next(previous)) if previous != &next.hash => {
                    kids.insert(entry.hash.clone(), Kid::Shared);
                }
                Some(Kid::Next(_)) => {}
            }
        }
    }
}

fn shared_prefix_index(chain: &[PrefixEntry], kids: &HashMap<String, Kid>) -> isize {
    let mut last = -1;
    for (index, entry) in chain.iter().enumerate() {
        match kids.get(&entry.hash) {
            Some(Kid::Shared) => last = index as isize,
            Some(Kid::Next(next))
                if index + 1 < chain.len() && next != &chain[index + 1].hash =>
            {
                last = index as isize;
            }
            _ => {}
        }
    }
    last
}

fn sticky_chars(chain: &[PrefixEntry], target: &TargetState, last_shared: isize) -> usize {
    let mut sticky = 0;
    for entry in &chain[(last_shared + 1) as usize..] {
        if target.prefixes.contains(&entry.hash) && entry.chars > sticky {
            sticky = entry.chars;
        }
    }
    sticky
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_sorted_objects_and_javascript_numbers() {
        let value: Value = serde_json::from_str(
            r#"{"z":1.0,"a":{"z":-0,"a":[true,null,"x"]}}"#,
        )
        .unwrap();
        assert_eq!(
            canonicalize(&value),
            r#"{"a":{"a":[true,null,"x"],"z":0},"z":1}"#
        );
    }

    #[test]
    fn upstream_uri_preserves_the_request_target() {
        let backend = parse_backend("http://127.0.0.1:8000/ignored").unwrap();
        let uri: Uri = "/a/../b?x=a%20b".parse().unwrap();
        assert_eq!(
            upstream_uri(&backend, &uri).to_string(),
            "http://127.0.0.1:8000/a/../b?x=a%20b"
        );
    }

    #[test]
    fn invalid_utf8_is_replaced_before_json_parsing() {
        let mut body = b"{\"messages\":[{\"role\":\"user\",\"content\":\"".to_vec();
        body.push(0xff);
        body.extend_from_slice(b"\"}]}");
        let chain = parse_chain(&body);
        assert_eq!(chain.len(), 1);
        assert_eq!(
            chain[0].hash,
            "f06b48cb4a928de272f4b7a3874bca9c4d2e874e6ee639cf33ba4e3d5c1e4330"
        );
        assert_eq!(chain[0].chars, 29);
    }

    #[test]
    fn prefix_chain_hashes_cumulative_utf8_and_counts_utf16_chars() {
        let body = serde_json::json!({
            "messages": [{ "role": "user", "content": "😀" }]
        });
        let chain = prefix_chain(&body);
        assert_eq!(chain.len(), 1);
        assert_eq!(
            chain[0].hash,
            "f95c9de661c80e2c276ea5e8cc13cc2a1519f8814a53a056b647e001744e76e8"
        );
        assert_eq!(chain[0].chars, 30);
    }
}
