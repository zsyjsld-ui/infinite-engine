import { AssetDelivery } from './delivery.mjs';
import { AssetRelease } from './asset-release.mjs';

const result = document.querySelector('pre');
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function call(name) {
  const response = await fetch('/' + name, {method:'POST', headers:{'X-Test':location.pathname}});
  if (!response.ok) throw Error(name);
  return response.json();
}
function check(ok, message) {
  if (!ok) throw Error(message);
}

async function test() {
  check(typeof RTCPeerConnection === 'function', 'This browser has no WebRTC');
  const {token, pin} = await call('init');
  const delivery = new AssetDelivery({fetcher:(url, options) => fetch(url, {
    ...options, headers:{...options.headers, Authorization:'Bearer ' + token}
  })});
  try {
    delivery.participate(true, true);
    const release = await AssetRelease.open(pin, {delivery});
    await release.importPack(await (await fetch('/browser.iepack')).blob());
    result.textContent = 'Connecting to native peer…';
    for (let i=0; i<120; ++i) {
      if (delivery.status().connected && (await call('status')).connected) break;
      await wait(250);
    }
    check(delivery.status().connected, 'Connection timed out');
    result.textContent = 'Checking both directions…';
    const bytes = new Uint8Array(await release.read('/left.bin'));
    check(bytes.length === 524288 && bytes.every(b => b === 33) &&
      release.snapshot().peerBytes === bytes.length, 'Native → browser');
    const before = await call('read');
    check(before.peer_bytes === 196639 && !before.blocks, 'Browser → native');
    result.textContent = 'Interrupting a transfer for combat…';
    const pending = release.read('/second.bin');
    for (let i=0; i<40 && (await call('status')).sent_bytes === before.sent_bytes; ++i) await wait(25);
    const stopped = await call('fight');
    check(!stopped.upload_kbps && stopped.sent_bytes > before.sent_bytes &&
      stopped.sent_bytes < before.sent_bytes + 524288, 'No in-flight interruption');
    const fallback = new Uint8Array(await pending);
    await wait(650);
    const after = await call('status');
    check(!after.upload_kbps && after.sent_bytes === stopped.sent_bytes, 'Upload continued');
    check(after.blocks === 1 && fallback.length === 524288 && fallback.every(b => b === 37),
      'Incomplete origin fallback');
    result.textContent = 'PASS · two-way transfer, combat pause and verified fallback';
  } finally {
    delivery.close();
  }
}

test().catch(error => { result.textContent = 'FAIL · ' + error.message; });
