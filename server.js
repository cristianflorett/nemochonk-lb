import http from 'node:http';
import https from 'node:https';
import { pipeline } from 'node:stream';
import { createHash } from 'node:crypto';
import { pathToFileURL } from 'node:url';

const DEFAULT_BACKENDS = [
  'http://127.0.0.1:8000',
  'http://127.0.0.1:8001',
];
const SHARED = Symbol('shared');

function canon(value) {
  if (Array.isArray(value)) return `[${value.map(canon).join(',')}]`;
  if (value && typeof value === 'object') {
    return `{${Object.keys(value).sort()
      .map((key) => `${JSON.stringify(key)}:${canon(value[key])}`)
      .join(',')}}`;
  }
  return JSON.stringify(value);
}

function prefixChain(body) {
  const messages = Array.isArray(body?.messages) ? body.messages : [];
  if (messages.length === 0) return [];

  const hash = createHash('sha256');
  hash.update(canon({ tools: body.tools ?? null, system: body.system ?? null }));
  const chain = [];
  let chars = 0;

  for (const message of messages) {
    const text = canon(message);
    hash.update('\x1e');
    hash.update(text);
    chars += text.length;
    chain.push({ hash: hash.copy().digest('hex'), chars });
  }
  return chain;
}

function remember(chain, target, kids) {
  for (let index = 0; index < chain.length; index++) {
    const entry = chain[index];
    target.prefixes.add(entry.hash);
    if (index + 1 < chain.length) {
      const next = chain[index + 1].hash;
      const previous = kids.get(entry.hash);
      if (previous === undefined) kids.set(entry.hash, next);
      else if (previous !== SHARED && previous !== next) kids.set(entry.hash, SHARED);
    }
  }
}

function forget(chain, target) {
  for (const entry of chain) target.prefixes.delete(entry.hash);
}

function sharedPrefixIndex(chain, kids) {
  let last = -1;
  for (let index = 0; index < chain.length; index++) {
    const seen = kids.get(chain[index].hash);
    if (seen === SHARED || (seen !== undefined && index + 1 < chain.length && seen !== chain[index + 1].hash)) {
      last = index;
    }
  }
  return last;
}

function stickyChars(chain, target, lastShared) {
  let sticky = 0;
  for (let index = lastShared + 1; index < chain.length; index++) {
    const entry = chain[index];
    if (target.prefixes.has(entry.hash) && entry.chars > sticky) sticky = entry.chars;
  }
  return sticky;
}

export function createLoadBalancer({ backends }) {
  const targets = backends.map((url, index) => ({
    url: new URL(url),
    index,
    active: 0,
    failedUntil: 0,
    prefixes: new Set(),
  }));
  let next = 0;
  const kids = new Map();

  return http.createServer((req, res) => {
    const chunks = [];
    req.on('aborted', () => res.destroy());
    req.on('error', () => res.destroy());
    req.on('data', (chunk) => chunks.push(chunk));
    req.on('end', () => {
      const body = Buffer.concat(chunks);
      let chain = [];
      if (body.length > 0) {
        try {
          chain = prefixChain(JSON.parse(body.toString('utf8')));
        } catch {
          // Non-JSON requests are balanced as new conversations.
        }
      }

      const now = Date.now();
      const byLoad = (a, b) => a.target.active - b.target.active || a.order - b.order;
      const lastShared = sharedPrefixIndex(chain, kids);
      const scored = targets
        .filter((target) => target.failedUntil <= now)
        .map((target) => ({
          target,
          owned: stickyChars(chain, target, lastShared),
          order: (target.index - next + targets.length) % targets.length,
        }));

      const sticky = scored
        .filter((entry) => entry.owned > 0)
        .sort((a, b) => b.owned - a.owned || byLoad(a, b))[0];
      const isNew = !sticky;
      const candidates = sticky
        ? [sticky, ...scored.filter((entry) => entry !== sticky).sort(byLoad)]
        : [...scored].sort(byLoad);

      let candidateIndex = 0;
      const attempted = new Set();

      const tryNext = () => {
        while (candidateIndex < candidates.length && attempted.has(candidates[candidateIndex].target)) {
          candidateIndex++;
        }
        if (candidateIndex >= candidates.length || res.destroyed) {
          if (!res.headersSent && !res.destroyed) {
            res.writeHead(502, { 'content-type': 'text/plain', 'x-should-retry': 'false' });
            res.end('No backend available');
          }
          return;
        }

        const { target } = candidates[candidateIndex++];
        attempted.add(target);
        target.active++;
        remember(chain, target, kids);

        let finished = false;
        const done = () => {
          if (!finished) {
            finished = true;
            target.active--;
          }
        };

        const headers = {
          ...req.headers,
          host: target.url.host,
          connection: 'close',
        };
        delete headers['transfer-encoding'];
        if (body.length > 0 || (req.method !== 'GET' && req.method !== 'HEAD')) {
          headers['content-length'] = body.length;
        }

        const transport = target.url.protocol === 'https:' ? https : http;
        let proxyReq;
        let proxyRes;
        const cancel = () => {
          if (!res.writableEnded) {
            proxyReq?.destroy();
            proxyRes?.destroy();
          }
        };
        res.on('close', cancel);

        proxyReq = transport.request({
          protocol: target.url.protocol,
          hostname: target.url.hostname,
          port: target.url.port,
          method: req.method,
          path: req.url,
          headers,
        }, (response) => {
          proxyRes = response;
          target.failedUntil = 0;
          if (isNew) next = (target.index + 1) % targets.length;
          proxyRes.on('end', done);
          proxyRes.on('close', done);

          const responseHeaders = { ...proxyRes.headers };
          delete responseHeaders.connection;
          delete responseHeaders['keep-alive'];
          res.writeHead(proxyRes.statusCode, responseHeaders);
          pipeline(proxyRes, res, () => done());
        });

        proxyReq.on('error', () => {
          done();
          if (res.destroyed || res.writableEnded) return;
          target.failedUntil = Date.now() + 15_000;
          forget(chain, target);
          if (!res.headersSent) {
            tryNext();
          } else {
            res.destroy();
          }
        });

        proxyReq.end(body);
      };

      tryNext();
    });
  });
}

const isMain = process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href;
if (isMain) {
  const port = Number(process.env.PORT || 8002);
  const host = process.env.HOST || '0.0.0.0';
  const backends = (process.env.BACKENDS || DEFAULT_BACKENDS.join(','))
    .split(',')
    .map((url) => url.trim())
    .filter(Boolean);

  const server = createLoadBalancer({ backends });
  server.listen(port, host, () => {
    console.log(`NemoChonk load balancer listening on http://${host}:${port}`);
    console.log(`Backends: ${backends.join(', ')}`);
  });
}
