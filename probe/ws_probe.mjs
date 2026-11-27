// Read-only protocol probe for the Amaran Desktop local OpenAPI.
// Sends candidate envelopes and prints every reply; makes no lighting changes.

const URLS = ['ws://127.0.0.1:12345', 'ws://127.0.0.1:33782'];

const VARIANTS = [
  {
    name: 'cli-v1',
    msg: {
      version: 1,
      client_id: 'amaran-tray-probe',
      type: 'get_device_list',
      action: 'get_device_list',
      request: { type: 'get_device_list' },
    },
  },
  {
    name: 'vendor-v2-empty-token',
    msg: {
      version: 2,
      client_id: 1,
      request_id: 123,
      type: 'get_device_list',
      action: 'get_device_list',
      token: '',
      args: {},
    },
  },
  {
    name: 'vendor-v2-no-token',
    msg: {
      version: 2,
      client_id: 1,
      request_id: 124,
      type: 'get_device_list',
      action: 'get_device_list',
      args: {},
    },
  },
  {
    name: 'bare-type',
    msg: { type: 'get_device_list', action: 'get_device_list', args: {} },
  },
];

function probe(url, variant) {
  return new Promise((resolve) => {
    const out = { url, variant: variant.name, events: [] };
    let ws;
    try {
      ws = new WebSocket(url);
    } catch (error) {
      out.events.push(`ctor-error:${error.message}`);
      resolve(out);
      return;
    }
    const timer = setTimeout(() => {
      out.events.push('timeout');
      try {
        ws.close();
      } catch {}
      resolve(out);
    }, 2500);
    ws.onopen = () => {
      out.events.push('open');
      try {
        ws.send(JSON.stringify(variant.msg));
      } catch (error) {
        out.events.push(`send-error:${error.message}`);
      }
    };
    ws.onmessage = (event) => {
      const text = typeof event.data === 'string' ? event.data : '[binary]';
      out.events.push(`msg:${text.slice(0, 900)}`);
    };
    ws.onerror = () => out.events.push('error');
    ws.onclose = (event) => {
      out.events.push(`close:${event.code}:${event.reason}`);
      clearTimeout(timer);
      resolve(out);
    };
  });
}

for (const url of URLS) {
  for (const variant of VARIANTS) {
    console.log(JSON.stringify(await probe(url, variant)));
  }
}
