# nemochonk-lb

### Keep the KV cache warm. Spread the GPUs.

HTTP load balancer for multiple OpenAI-compatible LLM backends. It keeps each
conversation on the backend that already holds its prefix in the KV cache,
spreads new conversations across the least busy backends, and passively fails
over when an instance goes down.

Built for setups with several instances or GPUs (llama.cpp, QEngine, vLLM,
LM Studio, etc.) behind a single OpenAI endpoint. If you have not run into the
problem yet: with plain round-robin, the second message of a conversation lands
on a different instance, that instance does not have the prompt cached, and it
re-processes the whole context. With two or more backends this hurts most with
coding agents that send long system prompts in rapid back-to-back calls.

## What it does

- **Prefix affinity:** hashes the prefix chain of every JSON request
  (`tools` + `system`, then each message, using canonical JSON and SHA-256) and
  routes the request to the backend that owns the longest suffix of that chain.
- **Shared prefixes:** if two conversations only share the system prompt, that
  prefix does not pin them to the same backend. They spread out and affinity
  starts at the first message that differs.
- **New conversations:** least-in-flight (active requests), with round-robin
  tie-breaking.
- **Passive failover:** if a backend connection fails, it is marked down for
  15 seconds, its prefix ownership is forgotten, and the request is retried on
  another healthy backend.
- **Streaming and cancellation:** responses stream through without buffering;
  if the client disconnects, the upstream request is cancelled.
- **Transparent:** forwards any method, path, end-to-end headers and body. It
  does not validate the OpenAI schema; prefix routing only interprets JSON
  bodies that contain `messages`.

```
                    +--> backend A  http://127.0.0.1:8000  (KV cache A)
client --> :8002 --+
                    +--> backend B  http://127.0.0.1:8001  (KV cache B)
```

## Quickstart

Step-by-step guide to wire it up to your backends: **[QUICKSTART.md](QUICKSTART.md)**.

Node summary (zero dependencies, Node 18+):

```sh
git clone https://github.com/cristianflorett/nemochonk-lb.git
cd nemochonk-lb
BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 PORT=8002 node server.js
```

Or the Rust binary:

```sh
cd rust
cargo build --release
BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 PORT=8002 ./target/release/nemo-lb
```

Point your client at `http://<host>:8002/v1` using the same model id that every
backend serves. See [QUICKSTART.md](QUICKSTART.md) for curl examples,
OpenAI-compatible clients and systemd.

## Configuration

Everything is configured through environment variables; there is no config file.

| Variable | Default | Description |
| --- | --- | --- |
| `HOST` | `0.0.0.0` | Interface the balancer listens on. |
| `PORT` | `8002` | Port the balancer listens on. |
| `BACKENDS` | `http://127.0.0.1:8000,http://127.0.0.1:8001` | Comma-separated list of `http://` or `https://` base URLs. Only scheme, host and port are used; a path in a backend URL is ignored. |

## Implementations

| | Node | Rust |
| --- | --- | --- |
| Entry point | `server.js` | `rust/` (binary `nemo-lb`) |
| Dependencies | None (Node 18+ only) | Crates in `rust/Cargo.toml` |
| HTTPS backends | Yes (Node TLS) | Yes (rustls, WebPKI roots) |
| Route state | Process memory | Process memory |
| Tests | 7 | 15 |

Both implementations have the same routing behavior. Node is the fastest way to
try it; Rust gives you a single binary with a smaller resident footprint.

## Tests

```sh
node --test test/*.test.js   # Node
cd rust && cargo test        # Rust
```

The tests spin up local HTTP backends and cover distribution, prefix affinity,
shared prefixes, failover, 502, streaming and cancellation.

## Production notes

- The balancer has **no authentication**: if you expose it on a network, protect
  it with a firewall, VPN or an authenticating reverse proxy. Do not expose it
  directly to the Internet.
- Every backend must serve the same `model` (the balancer does not rewrite the
  `model` field; any client model id must exist on every backend).
- If backends run on other machines, put their IPs in `BACKENDS` and open the
  balancer port (`HOST=0.0.0.0` by default).
- A failed backend is avoided for 15 s after a connection error and recovers on
  its own. There are no active health checks and no metrics endpoint.
- Affinity state lives in memory: after a balancer restart it is lost, but
  conversations re-warm their backend cache on the next request.

Example systemd unit:

```ini
[Unit]
Description=nemochonk-lb
After=network-online.target
Wants=network-online.target

[Service]
Environment=HOST=0.0.0.0 PORT=8002 BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001
ExecStart=/opt/nemochonk-lb/rust/target/release/nemo-lb
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

## Limits

- HTTP/1.1 only; no HTTP/2 and no WebSocket upgrade tunneling.
- Request bodies are buffered in memory (no limit enforced); responses are
  streamed.
- No connection reuse toward backends: one connection per request.
- Connection errors are retried on another backend; HTTP 4xx/5xx responses from
  a backend are returned as-is, without retry.
- A failure penalizes the backend for 15 seconds (fixed, not configurable).
- Rust uses rustls WebPKI roots; private CAs are not supported without
  rebuilding.
- No rate limiting, no ingress TLS, no weighted/EWMA balancing.
