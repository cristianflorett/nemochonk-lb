# nemochonk-lb

HTTP load balancer for multiple OpenAI-compatible LLM backends. It keeps each
conversation on the backend that already holds its prompt prefix cache, spreads
new conversations across the healthiest backends, and retries a request on a
healthy backend when a connection fails.

Two implementations are included:

- `server.js` — Node.js reference implementation (zero dependencies).
- `rust/` — Rust port (`nemo-lb`) with the same routing behavior, plus HTTPS
  backends.

## Routing

- Requests are balanced by least in-flight requests; ties rotate round-robin.
- Each JSON request body is reduced to a chain of SHA-256 prefix hashes
  (`tools` + `system`, then every message). A request prefers the backend that
  owns the longest unshared suffix of that chain, so follow-ups with a cached
  prefix stay put while conversations sharing only a system prompt still
  spread out.
- Backends that fail a connection are skipped for 15 seconds and their prefix
  ownership is forgotten. If no backend is available the proxy returns
  `502` with `x-should-retry: false`.
- Responses stream through unbuffered. Client disconnects cancel the upstream
  request.
- Non-JSON requests, and bodies without `messages`, are balanced as new
  conversations.

## Run

```sh
# Node
HOST=0.0.0.0 PORT=8002 BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 \
  node server.js

# Rust
cd rust
HOST=0.0.0.0 PORT=8002 BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 \
  cargo run --release
```

`BACKENDS` is a comma-separated list of backend base URLs. Defaults:
`HOST=0.0.0.0`, `PORT=8002`, `BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001`.

## Tests

```sh
node --test test/*.test.js
cd rust && cargo test
```

## Limits

- Request bodies are buffered in memory (like the Node implementation);
  responses are streamed.
- HTTP/1.1 only; no HTTP/2, WebSocket upgrade tunneling, active health checks,
  or weighted/EWMA balancing.
- Rust HTTPS backends use rustls with WebPKI roots (no custom CA support).
