# Quickstart (club-3090)

Objetivo: poner dos (o más) servidores de LLM compatibles con OpenAI detrás de un
solo endpoint `http://<tu-host>:8002/v1` y que cada conversación se quede en el
backend que tiene su caché de prompt caliente.

Si solo tienes un backend, el balanceador funciona igual, pero no reparte nada;
la gracia aparece con dos o más instancias (por ejemplo, una por GPU o una por
máquina del rig).

## 0. Requisitos

- Uno o más backends OpenAI-compatibles ya funcionando: `llama-server` de
  llama.cpp, QEngine, vLLM, LM Studio, etc. Aquí usaremos dos en los puertos
  `8000` y `8001` de la misma máquina.
- Una de estas dos opciones:
  - **Node 18+** (lo más rápido: cero dependencias).
  - **Rust** (`cargo` y `rustc` recientes) para compilar el binario `nemo-lb`.

Comprueba que los backends responden directamente antes de meter el balanceador:

```sh
curl -s http://127.0.0.1:8000/v1/models
curl -s http://127.0.0.1:8001/v1/models
```

Ejemplo con llama.cpp (dos instancias, misma máquina, un modelo en cada una):

```sh
llama-server -m /models/tu-modelo.gguf --host 0.0.0.0 --port 8000
llama-server -m /models/tu-modelo.gguf --host 0.0.0.0 --port 8001
```

Con QEngine/vLLM usa su puerto OpenAI correspondiente; lo único que importa es
que `GET /v1/models` y `POST /v1/chat/completions` respondan.

## 1. Clona y arranca el balanceador

```sh
git clone https://github.com/cristianflorett/nemochonk-lb.git
cd nemochonk-lb
```

### Opción A: Node (recomendada para empezar)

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

Deberías ver:

```text
NemoChonk load balancer listening on http://0.0.0.0:8002
Backends: http://127.0.0.1:8000, http://127.0.0.1:8001
```

### Opción B: Rust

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

Si quieres instalarlo como comando: `cargo install --path rust` y luego ejecuta
`nemo-lb` con las mismas variables.

## 2. Comprueba que responde

Lista los modelos (te devuelve lo que conteste el backend):

```sh
curl -s http://127.0.0.1:8002/v1/models
```

Pide una respuesta de prueba. Copia el `id` del modelo que aparece en el paso
anterior y ponlo en `"model"` (debe existir en todos los backends):

```sh
curl -s http://127.0.0.1:8002/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "TU-MODELO",
    "messages": [{"role": "user", "content": "Responde solo: OK"}],
    "max_tokens": 8
  }'
```

Prueba también con streaming; debería ir saliendo token a token:

```sh
curl -N -s http://127.0.0.1:8002/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "TU-MODELO",
    "messages": [{"role": "user", "content": "Cuenta del 1 al 20"}],
    "stream": true
  }'
```

Si recibes `502` con `No backend available`, los backends no son alcanzables o
están los dos penalizados: comprueba los `curl` directos del paso 0 y la
variable `BACKENDS`.

## 3. Apunta tus clientes al balanceador

El cliente debe hablar con el puerto `8002` en lugar de con un backend:

- Base URL: `http://127.0.0.1:8002/v1`
- API key: cualquiera (el balanceador no la comprueba; si el backend pide una,
  pasa la que quieras que use, porque las cabeceras se reenvían).
- Modelo: el `id` que sirvan tus backends.

Variables para clientes basados en OpenAI:

```sh
export OPENAI_BASE_URL=http://127.0.0.1:8002/v1
export OPENAI_API_KEY=none
```

En clientes con formulario (OpenCode, Cline, Aider, Chatbox, etc.): proveedor
tipo "OpenAI compatible", base URL `http://<tu-host>:8002/v1`, API key dummy y
el id del modelo.

> Algunos clientes añaden `/v1` por su cuenta. Si ves `404` en las rutas, prueba
> a quitar o poner el `/v1` en la base URL del cliente; el balanceador reenvía
> la ruta tal cual le llega.

## 4. Backends en varias máquinas / GPUs

`BACKENDS` acepta URLs `http://` o `https://` de cualquier host:

```sh
BACKENDS=http://192.168.1.20:8000,http://192.168.1.21:8000 PORT=8002 node server.js
```

El balanceador escucha en `0.0.0.0:8002` por defecto, así que puedes apuntar a
él desde cualquier máquina de la red local (`http://<ip-del-host>:8002/v1`).
Abre el puerto `8002` en el firewall del host. No lo expongas a Internet sin un
reverse proxy con autenticación: el balanceador no tiene auth propia.

## 5. Ver que la afinidad funciona

Deja abiertos los logs de los dos backends (o mira el campo de caché de
llama.cpp/QEngine en las respuestas). Prueba lo siguiente:

1. Lanza una conversación nueva (mensaje de usuario distinto). El primer
   mensaje cae en A o B.
2. Envía el siguiente mensaje de esa misma conversación (añadiendo el turno
   anterior a `messages`). Debe caer **en el mismo backend** y verás
   `cache_n`/tokens de prompt cacheados altos en el backend de llama.cpp.
3. Lanza otra conversación nueva con otro tema: aunque comparta el mismo
   system prompt, se reparte entre backends.
4. Apaga uno de los backends y sigue hablando: la petición que le tocaba se
   reintenta en el otro. Si los dos están caídos, responde `502` con
   `x-should-retry: false`.

No sale nada de afinidad si mandas peticiones que no son JSON con `messages`
(por ejemplo, `GET /v1/models`): esas se reparten como conversaciones nuevas.

## 6. Dejarlo como servicio (Linux, systemd)

Con el binario Rust ya compilado:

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

Con Node, cambia `ExecStart` por `/usr/bin/node /opt/nemochonk-lb/server.js`
(clonando el repo en `/opt/nemochonk-lb`). Ajusta `BACKENDS` a tus puertos/IPs.

## Problemas típicos

| Síntoma | Causa y solución |
| --- | --- |
| `502 No backend available` | Ningún backend responde o todos están en penalización de 15 s. Prueba `curl` directo a cada backend y revisa `BACKENDS`. |
| Una conversación salta de backend | Revisa que mandas la conversación completa en `messages` en cada turno. Si cambias `tools`/`system` o reordenas el historial, el prefijo cambia y es normal que no haga sticky. |
| `model not found` | El `model` del cliente no existe en el backend elegido. Usa el mismo id en todos o define alias en cada backend. |
| Solo responde un backend | Puede que el otro esté marcado caído 15 s o que no sea alcanzable. Mira su `curl` directo y el log del balanceador/backend. |
| El cliente da `404` | Base URL mal formada (`/v1` duplicado o ausente). Prueba `http://host:8002/v1` y, si falla, `http://host:8002`. |
| Quiero HTTPS en el cliente | Pon Nginx/Caddy delante del balanceador o mete un backend HTTPS; el balanceador habla HTTP/1.1 en la entrada. |

## Límites que conviene saber

- HTTP/1.1, sin HTTP/2 ni WebSocket; los cuerpos de petición se bufferizan en
  memoria (no hay límite configurado) y las respuestas van en streaming.
- Sin health checks activos ni métricas: el failover es pasivo (error de
  conexión -> 15 s fuera).
- Las respuestas 4xx/5xx del backend se devuelven tal cual; no se reintentan.
- Estado solo en memoria: al reiniciar se pierde la afinidad (se vuelve a
  calentar con las siguientes peticiones).
