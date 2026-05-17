const http = require('http');
const express = require('express');
const WebSocket = require('ws');

const app = express();
app.use(express.json({ limit: '10mb' }));

const port = Number(process.env.PORT || 8787);
const authToken = process.env.DEMO_AUTH_TOKEN || 'demo-token';

const clients = new Map();
const sockets = new Map();

function normalizeConfig(input = {}) {
  return {
    ssl: input.ssl,
    ssl_cert_file: input.ssl_cert_file || null,
    ssl_key_file: input.ssl_key_file || null,
    hosts: input.hosts || {},
    certificates: input.certificates || {}
  };
}

function getOrCreateClient(customerId, bootstrap, connectedIp) {
  if (!clients.has(customerId)) {
    clients.set(customerId, {
      customerId,
      connectedIp,
      online: false,
      updatedAt: new Date().toISOString(),
      config: normalizeConfig(bootstrap)
    });
  }

  const record = clients.get(customerId);
  record.connectedIp = connectedIp;
  record.updatedAt = new Date().toISOString();
  return record;
}

function serializeClient(record) {
  return {
    customerId: record.customerId,
    connectedIp: record.connectedIp,
    online: record.online,
    updatedAt: record.updatedAt,
    config: record.config
  };
}

function pushConfig(customerId) {
  const socket = sockets.get(customerId);
  const record = clients.get(customerId);
  if (!socket || !record || socket.readyState !== WebSocket.OPEN) {
    return false;
  }

  socket.send(JSON.stringify({
    type: 'sync',
    config: record.config
  }));
  return true;
}

app.get('/clients', (_req, res) => {
  res.json(Array.from(clients.values()).map(serializeClient));
});

app.get('/clients/:customerId', (req, res) => {
  const record = clients.get(req.params.customerId);
  if (!record) {
    res.status(404).json({ message: 'client not found' });
    return;
  }

  res.json(serializeClient(record));
});

app.put('/clients/:customerId/config', (req, res) => {
  const customerId = req.params.customerId;
  const record = clients.get(customerId) || {
    customerId,
    connectedIp: null,
    online: false,
    updatedAt: new Date().toISOString(),
    config: normalizeConfig({})
  };

  record.config = normalizeConfig(req.body);
  record.updatedAt = new Date().toISOString();
  clients.set(customerId, record);

  const pushed = pushConfig(customerId);
  res.json({
    message: pushed ? 'config updated and pushed' : 'config updated and queued',
    client: serializeClient(record)
  });
});

app.post('/clients/:customerId/push', (req, res) => {
  const customerId = req.params.customerId;
  const record = clients.get(customerId);
  if (!record) {
    res.status(404).json({ message: 'client not found' });
    return;
  }

  const pushed = pushConfig(customerId);
  res.json({ message: pushed ? 'config pushed' : 'client offline, latest config kept for reconnect' });
});

const server = http.createServer(app);
const wss = new WebSocket.Server({ server, path: '/ws' });

wss.on('connection', (socket, req) => {
  const remoteIp = req.socket.remoteAddress;
  let currentCustomerId = null;

  socket.on('message', (raw) => {
    let message;
    try {
      message = JSON.parse(raw.toString());
    } catch (_error) {
      socket.send(JSON.stringify({ type: 'error', message: 'invalid json message' }));
      socket.close();
      return;
    }

    if (message.type !== 'auth') {
      socket.send(JSON.stringify({ type: 'error', message: 'auth required' }));
      socket.close();
      return;
    }

    if (!message.token || message.token !== authToken) {
      socket.send(JSON.stringify({ type: 'error', message: 'invalid token' }));
      socket.close();
      return;
    }

    if (!message.customer_id) {
      socket.send(JSON.stringify({ type: 'error', message: 'customer_id required' }));
      socket.close();
      return;
    }

    currentCustomerId = message.customer_id;
    const record = getOrCreateClient(currentCustomerId, message.bootstrap, remoteIp);
    record.online = true;
    record.updatedAt = new Date().toISOString();
    sockets.set(currentCustomerId, socket);

    socket.send(JSON.stringify({
      type: 'sync',
      config: record.config
    }));
  });

  socket.on('close', () => {
    if (!currentCustomerId) {
      return;
    }

    const record = clients.get(currentCustomerId);
    if (record) {
      record.online = false;
      record.updatedAt = new Date().toISOString();
    }

    const activeSocket = sockets.get(currentCustomerId);
    if (activeSocket === socket) {
      sockets.delete(currentCustomerId);
    }
  });
});

server.listen(port, () => {
  console.log(`cloud demo server listening on http://0.0.0.0:${port}`);
  console.log(`websocket endpoint: ws://127.0.0.1:${port}/ws`);
});
