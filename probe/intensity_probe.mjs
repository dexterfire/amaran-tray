// Read + idempotent write probe: reads intensity/sleep, then re-applies the
// current intensity so the fixture output does not change.
const URL = 'ws://127.0.0.1:12345';
const NODE_ID = '400Y5-5277C1';
const CLIENT_ID = 'amaran-tray-probe';

function exchange(payload, timeoutMs = 4000) {
  return new Promise((resolve) => {
    const out = [];
    const ws = new WebSocket(URL);
    const timer = setTimeout(() => {
      try {
        ws.close();
      } catch {}
      resolve(out);
    }, timeoutMs);
    ws.onopen = () => {
      try {
        ws.send(JSON.stringify(payload));
      } catch (error) {
        out.push(`send-error:${error.message}`);
        clearTimeout(timer);
        resolve(out);
      }
    };
    ws.onmessage = (event) => {
      out.push(String(event.data));
      clearTimeout(timer);
      try {
        ws.close();
      } catch {}
      resolve(out);
    };
    ws.onerror = () => {
      out.push('error');
      clearTimeout(timer);
      resolve(out);
    };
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

const sleepReply = await exchange(envelope('get_sleep'));
const intensityReply = await exchange(envelope('get_intensity'));
console.log(JSON.stringify({ step: 'get_sleep', reply: sleepReply }));

const intensityText = intensityReply.join('');
console.log(JSON.stringify({ step: 'get_intensity', reply: intensityReply }));

let current = null;
try {
  current = JSON.parse(intensityText)?.data;
} catch {}

if (typeof current === 'number') {
  const setReply = await exchange(envelope('set_intensity', { intensity: current }));
  console.log(JSON.stringify({ step: 'set_intensity(same)', value: current, reply: setReply }));
  const verify = await exchange(envelope('get_intensity'));
  console.log(JSON.stringify({ step: 'verify_intensity', reply: verify }));
} else {
  console.log(JSON.stringify({ step: 'set_intensity(same)', skipped: 'no numeric data' }));
}
