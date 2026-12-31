# nemochonk-lb

Balanceador HTTP para varios backends de LLM compatibles con OpenAI. Mantiene cada
conversación en el backend que ya tiene su prefijo en la caché KV, reparte las
conversaciones nuevas entre los backends más libres y hace failover pasivo si una
instancia se cae.

Pensado para montajes con varias instancias o varias GPU (llama.cpp, QEngine, vLLM,
LM Studio, etc.) detrás de un único endpoint OpenAI. Si no conoces el problema:
con round-robin normal, el segundo mensaje de una conversación cae en otra
instancia, esa instancia no tiene el prompt en caché y vuelve a procesar todo el
contexto. Con dos o más backends, eso se nota especialmente en agentes de código
con system prompts largos y muchas llamadas seguidas.

## Qué hace

- **Afinidad de prefijo:** hashea la cadena de prefijos de cada petición JSON
  (`tools` + `system` y luego cada mensaje, con JSON canónico y SHA-256) y manda
  la petición al backend que posee el sufijo más largo de esa cadena.
- **Prefijo compartido:** si dos conversaciones solo comparten el system prompt,
  ese prefijo no las pega al mismo backend; se reparten y la afinidad empieza en
  el primer mensaje que las diferencia.
- **Reparto de conversaciones nuevas:** por least-in-flight (peticiones activas),
  con desempate round-robin.
- **Failover pasivo:** si un backend falla la conexión, se marca caído 15 segundos,
  se olvida su afinidad y se reintenta la petición en otro backend sano.
- **Streaming y cancelación:** las respuestas pasan sin bufferizar; si el cliente
  corta, se corta la petición al backend.
- **Transparente:** reenvía cualquier método, ruta, cabeceras de extremo a extremo
  y cuerpo. No valida el esquema OpenAI; el balanceo por prefijo solo interpreta
  cuerpos JSON que tengan `messages`.

```
                    +--> backend A  http://127.0.0.1:8000  (KV cache A)
cliente --> :8002 --+
                    +--> backend B  http://127.0.0.1:8001  (KV cache B)
```

## Arranque rápido

Guía paso a paso para montarlo con tus backends: **[QUICKSTART.md](QUICKSTART.md)**.

Resumen con Node (sin dependencias, Node 18+):

```sh
git clone https://github.com/cristianflorett/nemochonk-lb.git
cd nemochonk-lb
BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 PORT=8002 node server.js
```

O con el binario Rust:

```sh
cd rust
cargo build --release
BACKENDS=http://127.0.0.1:8000,http://127.0.0.1:8001 PORT=8002 ./target/release/nemo-lb
```

El cliente apunta a `http://<host>:8002/v1` con el mismo modelo que sirvan los
backends. Ver [QUICKSTART.md](QUICKSTART.md) para curl, clientes OpenAI-compatibles
y systemd.

## Configuración

Todo se configura por variables de entorno; no hay archivo de configuración.

| Variable | Default | Descripción |
| --- | --- | --- |
| `HOST` | `0.0.0.0` | Interfaz donde escucha el balanceador. |
| `PORT` | `8002` | Puerto donde escucha el balanceador. |
| `BACKENDS` | `http://127.0.0.1:8000,http://127.0.0.1:8001` | Lista separada por comas de URLs base `http://` o `https://`. Se usa esquema, host y puerto; una ruta en la URL del backend se ignora. |

## Implementaciones

| | Node | Rust |
| --- | --- | --- |
| Entrada | `server.js` | `rust/` (binario `nemo-lb`) |
| Dependencias | Ninguna (solo Node 18+) | Crates de `rust/Cargo.toml` |
| Backends HTTPS | Sí (TLS de Node) | Sí (rustls, raíces WebPKI) |
| Estado de rutas | Memoria del proceso | Memoria del proceso |
| Tests | 7 | 15 |

Ambas implementaciones tienen el mismo comportamiento de reparto. Node es la forma
más rápida de probar; Rust da un binario único y menos memoria residente.

## Tests

```sh
node --test test/*.test.js   # Node
cd rust && cargo test        # Rust
```

Los tests levantan backends HTTP locales y cubren reparto, afinidad de prefijo,
prefijo compartido, failover, 502, streaming y cancelación.

## Notas de producción

- El balanceador **no tiene autenticación**: si lo expones en red, protégelo con
  firewall, VPN o un reverse proxy con auth. No lo publiques directo a Internet.
- Todos los backends deben servir el mismo `model` (el balanceador no reescribe
  el campo `model`; cualquier nombre/id que use el cliente tiene que existir en
  cada backend).
- Si los backends están en otras máquinas, pon sus IPs en `BACKENDS` y abre el
  puerto del balanceador (`HOST=0.0.0.0` por defecto).
- Un backend caído se evita durante 15 s tras un error de conexión; al volver se
  recupera solo. No hay health checks activos ni endpoint de métricas.
- El estado de afinidad vive en memoria: tras reiniciar el balanceador se pierde,
  pero las conversaciones vuelven a calentar la caché de su backend en la
  siguiente petición.

Ejemplo de unidad systemd:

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

## Límites

- HTTP/1.1 solamente; sin HTTP/2 ni túnel de WebSocket.
- Los cuerpos de petición se bufferizan en memoria (sin límite impuesto); las
  respuestas se reenvían en streaming.
- No reutiliza conexiones hacia los backends: una conexión por petición.
- Los errores de conexión sí se reintentan en otro backend; una respuesta HTTP
  4xx/5xx del backend se devuelve tal cual, sin reintento.
- Un fallo deja el backend penalizado 15 segundos (valor fijo, no configurable).
- Rust usa las raíces WebPKI de rustls; no admite CA privada sin recompilar.
- Sin rate limiting, sin TLS de entrada y sin balanceo ponderado/EWMA.
