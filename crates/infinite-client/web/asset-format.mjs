// Shared by the publisher and the browser. Paths are logical names, never
// used to choose a request origin. The hosting page pins the manifest hash.
export const BLOCK = 512 * 1024;
export const MAX_MANIFEST = 4 * 1024 * 1024;
export const MAX_FILE = 256 * 1024 * 1024;
export const BOOT = ['/scene.json', '/map.bin', '/client.wasm'];
const HASH = /^[0-9a-f]{64}$/;
export const blockPath = id => 'blocks/' + id.slice(0, 2) + '/' + id + '.bin';

export function assetKey(path) {
  if (typeof path !== 'string' || path.length > 1024 || /[\\:?#%\x00-\x1f\x7f]/.test(path)) {
    throw Error('Invalid asset name');
  }
  const name = path.replace(/^(?:\.\/|\/)/, '');
  if (!name || name.split('/').some(p => !p || p.startsWith('.') || /[ .]$/.test(p))) {
    throw Error('Invalid asset path');
  }
  return '/' + name;
}

export function validateManifest(data) {
  if (data?.format !== 1 || !data.files || typeof data.files !== 'object' ||
      Array.isArray(data.files) || Object.keys(data.files).length > 16384) {
    throw Error('Invalid asset manifest');
  }
  for (const [name, file] of Object.entries(data.files)) {
    if (assetKey(name) !== name || !Number.isInteger(file?.size) || file.size < 0 ||
        file.size > MAX_FILE || !Array.isArray(file.blocks) ||
        file.blocks.length !== Math.ceil(file.size / BLOCK) ||
        file.blocks.some(id => typeof id !== 'string' || !HASH.test(id))) {
      throw Error('Invalid asset entry ' + name);
    }
  }
  for (const name of BOOT) {
    if (!data.files[name]?.size) throw Error('Missing boot asset ' + name);
  }
  return data.files;
}
