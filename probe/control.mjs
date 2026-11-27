// Read/write helper for live QA. Usage:
//   node control.mjs get
//   node control.mjs set <percent 0-100>
//   node control.mjs sleep <true|false>
const URL = 'ws://127.0.0.1:12345';
const NODE_ID = '400Y5-5277C1';
const CLIENT_ID = 'amaran-tray-qa';

function exchange(payload, timeoutMs = 4000) {
  return new Promise((resolve) => {
    const out = [];
    const ws = new WebSocket(URL);
    const timer = setTimeout(() => {
      try { ws.close(); } catch {}
      resolve(out);
    }, timeoutMs);
    ws.onopen = () => {
      try { ws.send(JSON.stringify(payload)); } catch (error) { out.push(`send-error:${error.message}`); clearTimeout(timer); resolve(out); }
    };
    ws.onmessage = (event) => {
      out.push(String(event.data));
      clearTimeout(timer);
      try { ws.close(); } catch {}
      resolve(out);
    };
    ws.onerror = () => { out.push('error'); clearTimeout(timer); resolve(out); };
  });
}

function envelope(type, args) {
  const command = {
    version: 1,
    client_id: CLIENT_ID,
    type,
    action: type,
    node_id: NODE_ID,
    request: { type },
  };
  if (args !== undefined) command.args = args;
  return command;
}

function payload(reply) {
  const text = reply.join('');
  const parsed = JSON.parse(text);
  return parsed?.data?.data;
}

const [, , action, value] = process.argv;
if (action === 'get') {
  const intensity = payload(await exchange(envelope('get_intensity')));
  const sleep = payload(await exchange(envelope('get_sleep')));
  console.log(JSON.stringify({ intensity, sleep }));
} else if (action === 'set') {
  const percent = Number(value);
  const reply = payload(await exchange(envelope('set_intensity', { intensity: Math.round(percent * 10) })));
  console.log(JSON.stringify({ set: percent, applied: reply }));
} else if (action === 'sleep') {
  const sleep = value === 'true';
  const reply = payload(await exchange(envelope('set_sleep', { sleep })));
  console.log(JSON.stringify({ sleep, applied: reply }));
} else {
  console.log(JSON.stringify({ error: 'usage: get | set <percent> | sleep <true|false>' }));
}
