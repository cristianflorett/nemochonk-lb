import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { createLoadBalancer } from '../server.js';

function listen(server) {
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => resolve(server.address().port));
  });
}

function close(server) {
  return new Promise((resolve) => server.close(resolve));
}

async function backend(name) {
  const server = http.createServer((req, res) => {
    let body = '';
    req.on('data', (chunk) => { body += chunk; });
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end(`${name}:${body}`);
    });
  });
  const port = await listen(server);
  return { server, url: `http://127.0.0.1:${port}` };
}

async function request(port, body = '') {
  const response = await fetch(`http://127.0.0.1:${port}/v1/chat/completions`, {
    method: 'POST',
    body,
  });
  return { status: response.status, headers: response.headers, text: await response.text() };
}

test('reparte las peticiones entre los dos backends', async (t) => {
  const a = await backend('A');
  const b = await backend('B');
  t.after(() => Promise.all([close(a.server), close(b.server)]));

  const lb = createLoadBalancer({ backends: [a.url, b.url] });
  const port = await listen(lb);
  t.after(() => close(lb));

  const results = [];
  for (let i = 0; i < 4; i++) {
    results.push(await request(port, 'hola'));
  }

  assert.deepEqual(results.map((r) => r.text), ['A:hola', 'B:hola', 'A:hola', 'B:hola']);
  assert.ok(results.every((r) => r.status === 200));
});

test('reintenta en el backend sano si uno cae', async (t) => {
  const dead = await backend('Dead');
  const live = await backend('Live');
  t.after(() => close(live.server));
  await close(dead.server);

  const lb = createLoadBalancer({ backends: [dead.url, live.url] });
  const port = await listen(lb);
  t.after(() => close(lb));

  const result = await request(port, 'hola');
  assert.equal(result.status, 200);
  assert.equal(result.text, 'Live:hola');
});

test('devuelve 502 si ningún backend responde', async (t) => {
  const dead = await backend('Dead');
  await close(dead.server);

  const lb = createLoadBalancer({ backends: [dead.url] });
  const port = await listen(lb);
  t.after(() => close(lb));

  const result = await request(port);
  assert.equal(result.status, 502);
  assert.equal(result.headers.get('x-should-retry'), 'false');
});

test('mantiene la conversación en el backend que tiene su prefix-cache', async (t) => {
  const a = await backend('A');
  const b = await backend('B');
  t.after(() => Promise.all([close(a.server), close(b.server)]));

  const lb = createLoadBalancer({ backends: [a.url, b.url] });
  const port = await listen(lb);
  t.after(() => close(lb));

  const chat = (system, messages) => JSON.stringify({ system, messages });
  const first = chat('sistema A', [{ role: 'user', content: 'hola' }]);
  const second = chat('sistema A', [
    { role: 'user', content: 'hola' },
    { role: 'assistant', content: '...' },
    { role: 'user', content: 'otra' },
  ]);
  const third = chat('sistema B', [{ role: 'user', content: 'hola' }]);
  const fourth = chat('sistema B', [
    { role: 'user', content: 'hola' },
    { role: 'assistant', content: '...' },
    { role: 'user', content: 'otra' },
  ]);

  const results = [];
  for (const body of [first, second, third, fourth]) {
    results.push(await request(port, body));
  }

  assert.deepEqual(results.map((r) => r.text.slice(0, 1)), ['A', 'A', 'B', 'B']);
});

test('reparte conversaciones nuevas que comparten system prompt y mantiene su caché', async (t) => {
  const a = await backend('A');
  const b = await backend('B');
  t.after(() => Promise.all([close(a.server), close(b.server)]));

  const lb = createLoadBalancer({ backends: [a.url, b.url] });
  const port = await listen(lb);
  t.after(() => close(lb));

  const chat = (user, followUp = false) => JSON.stringify({
    tools: [{ type: 'function', function: { name: 'ping' } }],
    messages: [
      { role: 'system', content: 'Eres un asistente compartido.' },
      { role: 'user', content: user },
      ...(followUp ? [
        { role: 'assistant', content: '...' },
        { role: 'user', content: 'continúa' },
      ] : []),
    ],
  });

  const firstA = await request(port, chat('conversación A'));
  const firstB = await request(port, chat('conversación B'));
  const secondA = await request(port, chat('conversación A', true));
  const secondB = await request(port, chat('conversación B', true));

  assert.deepEqual(
    [firstA, firstB, secondA, secondB].map((r) => r.text.slice(0, 1)),
    ['A', 'B', 'A', 'B'],
  );
});

test('propaga la cancelación del cliente al backend durante el stream', async (t) => {
  let backendResponse;
  let backendClosed = false;
  let notifyClosed;
  const closed = new Promise((resolve) => { notifyClosed = resolve; });

  const backendServer = http.createServer((req, res) => {
    backendResponse = res;
    res.writeHead(200, { 'content-type': 'text/plain' });
    res.write('first\n');

    const timer = setInterval(() => res.write('tick\n'), 50);
    const timeout = setTimeout(() => {
      clearInterval(timer);
      res.end('done\n');
    }, 1000);

    res.on('finish', () => {
      clearInterval(timer);
      clearTimeout(timeout);
    });
    res.on('close', () => {
      clearInterval(timer);
      clearTimeout(timeout);
      if (!res.writableEnded) {
        backendClosed = true;
        notifyClosed();
      }
    });
  });

  const backendPort = await listen(backendServer);
  const lb = createLoadBalancer({ backends: [`http://127.0.0.1:${backendPort}`] });
  const port = await listen(lb);
  t.after(() => {
    backendResponse?.destroy();
    return Promise.all([close(lb), close(backendServer)]);
  });

  await new Promise((resolve) => {
    const clientReq = http.request({
      host: '127.0.0.1',
      port,
      path: '/v1/chat/completions',
      method: 'POST',
    }, (clientRes) => {
      clientRes.on('error', () => {});
      clientRes.once('data', () => {
        clientRes.destroy();
        resolve();
      });
    });
    clientReq.on('error', () => {});
    clientReq.end('{}');
  });

  const cancelled = await Promise.race([
    closed.then(() => true),
    new Promise((resolve) => setTimeout(() => resolve(false), 400)),
  ]);
  assert.equal(cancelled, true);
  assert.equal(backendClosed, true);
});

test('propaga la cancelación antes del primer byte del backend', async (t) => {
  let backendResponse;
  let backendClosed = false;
  let notifyReceived;
  let notifyClosed;
  const received = new Promise((resolve) => { notifyReceived = resolve; });
  const closed = new Promise((resolve) => { notifyClosed = resolve; });

  const backendServer = http.createServer((req, res) => {
    backendResponse = res;
    notifyReceived();

    const timeout = setTimeout(() => {
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end('late\n');
    }, 1000);

    res.on('finish', () => clearTimeout(timeout));
    res.on('close', () => {
      clearTimeout(timeout);
      if (!res.writableEnded) {
        backendClosed = true;
        notifyClosed();
      }
    });
  });

  const backendPort = await listen(backendServer);
  const lb = createLoadBalancer({ backends: [`http://127.0.0.1:${backendPort}`] });
  const port = await listen(lb);
  t.after(() => {
    backendResponse?.destroy();
    return Promise.all([close(lb), close(backendServer)]);
  });

  const clientReq = http.request({
    host: '127.0.0.1',
    port,
    path: '/v1/chat/completions',
    method: 'POST',
  });
  clientReq.on('error', () => {});
  clientReq.end('{}');

  await received;
  clientReq.destroy();

  const cancelled = await Promise.race([
    closed.then(() => true),
    new Promise((resolve) => setTimeout(() => resolve(false), 400)),
  ]);
  assert.equal(cancelled, true);
  assert.equal(backendClosed, true);
});
