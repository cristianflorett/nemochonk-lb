# Quickstart (club-3090)

Goal: put two (or more) OpenAI-compatible LLM servers behind a single endpoint
`http://<your-host>:8002/v1`, so each conversation stays on the backend that
already has its prompt cache warm.

With a single backend the balancer still works, it just has nothing to spread;
the benefit shows up with two or more instances (for example, one per GPU or
one per machine on the rig).

## 0. Requirements

- One or more OpenAI-compatible backends already running: `llama-server` from
  llama.cpp, QEngine, vLLM, LM Studio, etc. Here we use two on ports `8000`
  and `8001` on the same machine.
- Either of these:
  - **Node 18+** (quickest start: zero dependencies).
  - **Rust** (`cargo` and a recent `rustc`) to build the `nemo-lb` binary.

Check that the backends answer directly before putting the balancer in front:

```sh
curl -s http://127.0.0.1:8000/v1/models
curl -s http://127.0.0.1:8001/v1/models
```

Example with llama.cpp (two instances on one machine):

```sh
llama-server -m /models/your-model.gguf --host 0.0.0.0 --port 8000
llama-server -m /models/your-model.gguf --host 0.0.0.0 --port 8001
```

With QEngine/vLLM use their OpenAI port; all that matters is that
`GET /v1/models` and `POST /v1/chat/completions` respond.

## 1. Clone and start the balancer

```sh
git clone https://github.com/cristianflorett/nemochonk-lb.git
cd nemochonk-lb
```

### Option A: Node (recommended to get started)

Linux / macOS:

```sh
BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 PORT=8002 node server.js
```

Windows PowerShell:

```powershell
$env:BACKENDS = "http://127.0.0.1:8000,http://127.0.0.1:8001"
$env:PORT = "8002"
node .\server.js
```

You should see:

```text
NemoChonk load balancer listening on http://0.0.0.0:8002
Backends: http://127.0.0.1:8000, http://127.0.0.1:8001
```

### Option B: Rust

Linux / macOS:

```sh
cd rust
cargo build --release
BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 PORT=8002 \
  ./target/release/nemo-lb
```

Windows PowerShell:

```powershell
cd rust
cargo build --release
$env:BACKENDS = "http://127.0.0.1:8000,http://127.0.0.1:8001"
$env:PORT = "8002"
.\target\release\nemo-lb.exe
```

To install it as a command from inside `rust/`: `cargo install --path .`, then
run `nemo-lb` with the same environment variables.

## 2. Check that it answers

List the models (returns whatever the backend reports):

```sh
curl -s http://127.0.0.1:8002/v1/models
```

Send a test completion. Copy the model `id` from the previous step into
`"model"` (it must exist on every backend):

```sh
curl -s http://127.0.0.1:8002/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "YOUR-MODEL",
    "messages": [{"role": "user", "content": "Reply with only: OK"}],
    "max_tokens": 8
  }'
```

Also test streaming; chunks should arrive token by token:

```sh
curl -N -s http://127.0.0.1:8002/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "YOUR-MODEL",
    "messages": [{"role": "user", "content": "Count from 1 to 20"}],
    "stream": true
  }'
```

If you get `502` with `No backend available`, the backends are unreachable or
both are in their penalty window: check the direct `curl` calls from step 0 and
the `BACKENDS` variable.

## 3. Point your clients at the balancer

Clients should talk to port `8002` instead of a backend:

- Base URL: `http://127.0.0.1:8002/v1`
- API key: anything (the balancer does not check it; if your backend expects a
  key, pass the one you want it to use, because headers are forwarded).
- Model: the `id` served by your backends.

Environment variables for OpenAI-based clients:

```sh
export OPENAI_BASE_URL=http://127.0.0.1:8002/v1
export OPENAI_API_KEY=none
```

In form-based clients (OpenCode, Cline, Aider, Chatbox, etc.): choose an
"OpenAI compatible" provider, base URL `http://<your-host>:8002/v1`, dummy API
key, and the model id.

> Some clients append `/v1` themselves. If you see `404` on routes, try adding
> or removing `/v1` in the client's base URL; the balancer forwards the path
> exactly as received.

## 4. Backends on multiple machines / GPUs

`BACKENDS` accepts `http://` or `https://` URLs on any host:

```sh
BACKENDS=http://192.168.1.20:8000,http://192.168.1.21:8000 PORT=8002 node server.js
```

The balancer listens on `0.0.0.0:8002` by default, so any machine on the LAN can
reach it at `http://<host-ip>:8002/v1`. Open port `8002` in the host firewall.
Do not expose it to the Internet without an authenticating reverse proxy: the
balancer has no auth of its own.

## 5. Verify affinity is working

Keep the logs of both backends open (or watch the cache counters from
llama.cpp/QEngine in responses). Try this:

1. Start a new conversation (a different user message). The first message lands
   on A or B.
2. Send the next message of that same conversation (append the previous turn to
   `messages`). It must land **on the same backend**, and llama.cpp will show
   high `cache_n` / cached prompt tokens on that backend.
3. Start another new conversation on a different topic: even if it shares the
   same system prompt, it spreads to a backend.
4. Stop one backend and keep chatting: the request that was routed to it is
   retried on the other one. If both are down, the balance responds `502` with
   `x-should-retry: false`.

Nothing is sticky for requests that are not JSON with `messages` (for example,
`GET /v1/models`): those are balanced as new conversations.

## 6. Run it as a service (Linux, systemd)

With the Rust binary already built:

```sh
sudo install -Dm755 rust/target/release/nemo-lb /usr/local/bin/nemo-lb
sudo tee /etc/systemd/system/nemochonk-lb.service >/dev/null <<'EOF'
[Unit]
Description=nemochonk-lb
After=network-online.target
Wants=network-online.target

[Service]
Environment=HOST=0.0.0.0 PORT=8002 BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001
ExecStart=/usr/local/bin/nemo-lb
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
sudo systemctl daemon-reload
sudo systemctl enable --now nemochonk-lb
journalctl -u nemochonk-lb -f
```

With Node, change `ExecStart` to `/usr/bin/node /opt/nemochonk-lb/server.js`
(clone the repo to `/opt/nemochonk-lb`). Adjust `BACKENDS` to your ports/IPs.

## Common issues

| Symptom | Cause and fix |
| --- | --- |
| `502 No backend available` | No backend is reachable or all are in the 15 s penalty window. `curl` each backend directly and check `BACKENDS`. |
| A conversation hops between backends | Make sure you send the full conversation in `messages` on every turn. If you change `tools`/`system` or reorder history, the prefix changes and it is normal to lose stickiness. |
| `model not found` | The client `model` does not exist on the chosen backend. Use the same id on all backends or define aliases on each backend. |
| Only one backend gets traffic | The other may be marked down for 15 s or unreachable. Check its direct `curl` and the backend log. |
| Client gets `404` | Malformed base URL (duplicated or missing `/v1`). Try `http://host:8002/v1`, then `http://host:8002`. |
| Need HTTPS on the client side | Put Nginx/Caddy in front of the balancer; ingress is HTTP/1.1. |

## Limits worth knowing

- HTTP/1.1, no HTTP/2 or WebSocket; request bodies are buffered in memory (no
  limit configured) and responses are streamed.
- No active health checks or metrics: failover is passive (connection error ->
  out for 15 s).
- Backend 4xx/5xx responses are returned as-is; not retried.
- In-memory state only: a restart loses affinity (the next requests re-warm it).
