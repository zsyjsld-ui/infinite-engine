// Build into a dedicated resource origin. Announce the returned page tag
// only after the immutable files are available on all serving nodes.
import { compileScene, eligibleSize } from './compile-scene.mjs';
import fs from 'node:fs';
import path from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { pathToFileURL } from 'node:url';
import { BOOT, BLOCK, MAX_FILE, MAX_MANIFEST, assetKey, blockPath, validateManifest } from '../web/asset-format.mjs';

const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const supported = /\.(?:wasm|json|bin|glb|gltf|ktx2|png|jpe?g|webp|avif|ogg|m4a|aac|wav|mp3|opus|woff2)$/i;

function directory(dir) {
  if (!fs.existsSync(dir)) fs.mkdirSync(dir, {recursive: true});
  if (!fs.lstatSync(dir).isDirectory()) throw Error('Expected dedicated directory');
  return fs.realpathSync(dir);
}

function collect(root, prefix, entries) {
  for (const part of fs.readdirSync(path.join(root, prefix)).sort()) {
    const name = prefix + part;
    const stat = fs.lstatSync(path.join(root, name));
    assetKey(name);
    if (stat.isDirectory()) collect(root, name + '/', entries);
    else {
      if (!stat.isFile() || !supported.test(name) || stat.size > MAX_FILE) {
        throw Error('Unexpected public asset ' + name);
      }
      if (entries.size >= 16384) throw Error('Too many assets');
      entries.set(name, stat.size);
    }
  }
}

export function publish(input, output, origin = '') {
  if (origin) {
    const url = new URL(origin);
    if (origin !== url.origin || !(url.protocol === 'https:' ||
        (url.protocol === 'http:' && ['localhost','127.0.0.1','[::1]'].includes(url.hostname)))) {
      throw Error('Expected an HTTPS origin');
    }
  }
  const root = fs.realpathSync(input);
  const dir = directory(output);
  const inside = (a,b) => {
    const rel = path.relative(a,b);
    return rel !== '..' && !rel.startsWith('..' + path.sep) && !path.isAbsolute(rel);
  };
  if (inside(root,dir) || inside(dir,root) || path.dirname(root) === root || path.dirname(dir) === dir) {
    throw Error('Input and output must be separate dedicated directories');
  }
  const entries = new Map();
  collect(root, '', entries);
  for (const name of BOOT) {
    if (!entries.get(name.slice(1))) throw Error('Missing boot asset ' + name);
  }
  // Reserve every original entry first. A SHA-256 block costs 64 hex
  // digits, two quotes and (except for the first) a comma.
  function cost(key,size) {
    const count=Math.ceil(size/BLOCK);
    return Buffer.byteLength(JSON.stringify(key))+2+JSON.stringify({size,blocks:[]}).length+
      (count ? 67*count-1 : 0);
  }
  let reserved=JSON.stringify({format:1,files:{}}).length-1;
  for (const [name,size] of entries) reserved+=cost(assetKey(name),size);
  if (reserved > MAX_MANIFEST) throw Error('Asset manifest exceeds 4 MiB');
  const files = Object.create(null);
  let written = 0, reused = 0, logical = 0;
  const stored = new Set();
  function put(relative, bytes, id) {
    const dest = path.join(dir, relative);
    let folder = dir;
    for (const part of relative.split('/').slice(0,-1)) folder = directory(path.join(folder,part));
    if (fs.existsSync(dest)) {
      const stat = fs.lstatSync(dest);
      if (!stat.isFile()) throw Error('Invalid output file');
      if (stat.size === bytes.length && hash(fs.readFileSync(dest)) === id) return false;
    }
    const temp = path.join(folder, '.' + randomUUID());
    fs.writeFileSync(temp, bytes, {flag:'wx'});
    try { fs.renameSync(temp, dest); }
    finally { if (fs.existsSync(temp)) fs.unlinkSync(temp); }
    return true;
  }
  function store(bytes) {
    const id=hash(bytes);
    if (!stored.has(id) && put(blockPath(id),bytes,id)) written+=bytes.length;
    else reused+=bytes.length;
    stored.add(id);
    return id;
  }
  let compiled=0;
  const scratch = Buffer.alloc(BLOCK);
  for (const [name, size] of entries) {
    const blocks = [];
    const source=eligibleSize(size) && /^(?:maps\/\d+\/)?scene\.json$/.test(name) &&
      entries.size+compiled<16384 ? Buffer.alloc(size) : null;
    const fd = fs.openSync(path.join(root,name), 'r');
    try {
      for (let pos = 0; pos < size; pos += BLOCK) {
        const bytes = scratch.subarray(0, Math.min(BLOCK, size - pos));
        if (fs.readSync(fd, bytes, 0, bytes.length, pos) !== bytes.length) throw Error('Asset changed');
        source?.set(bytes,pos);
        blocks.push(store(bytes));
      }
      if (fs.fstatSync(fd).size !== size) throw Error('Asset changed');
    } finally { fs.closeSync(fd); }
    logical += size;
    files[assetKey(name)] = {size, blocks};
    const binary=source && compileScene(source);
    if (!binary) continue;
    const key=assetKey(name.slice(0,-4)+'isc1');
    const extra=cost(key,binary.length);
    if (reserved+extra>MAX_MANIFEST) continue;
    reserved+=extra;
    const ids=[];
    for (let i=0;i<binary.length;i+=BLOCK) ids.push(store(binary.subarray(i,i+BLOCK)));
    files[key]={size:binary.length,blocks:ids};
    logical+=binary.length;
    compiled++;
  }
  const manifest = {format:1, files};
  validateManifest(manifest);
  const bytes = Buffer.from(JSON.stringify(manifest));
  if (bytes.length > MAX_MANIFEST) throw Error('Asset manifest exceeds 4 MiB');
  const version = hash(bytes);
  const file = 'releases/' + version + '.json';
  put(file, bytes, version);
  const url = origin + '/assets/' + file;
  return {version, url, tag:'<meta name="infinite-assets" content="' + url + '">', logical, written, reused, compiled};
}

// Use a fresh staging file so publication cannot replace an active page.
export function stagePage(template, output, release) {
  const text = fs.readFileSync(template, 'utf8');
  const marker = '<!-- infinite-assets -->';
  if (text.split(marker).length !== 2 || /<meta\b[^>]*infinite-assets/i.test(text)) {
    throw Error('Expected one asset marker in the page template');
  }
  fs.writeFileSync(output, text.replace(marker, release.tag), {flag:'wx'});
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const args = process.argv.slice(2);
  const option=(name,count)=>{
    const i=args.indexOf(name);
    if (i<0) return null;
    const values=args.splice(i,count+1).slice(1);
    if (values.length!==count || values.some(v=>!v || v.startsWith('--'))) throw Error('Check '+name);
    return values;
  };
  const page=option('--page',2), output=option('--pack',1), mode=option('--delivery',1)?.[0];
  if (args.length<2 || args.length>3 || args.some(s=>s.startsWith('--')) ||
      mode && !['local','managed'].includes(mode)) {
    throw Error('Usage: publish-assets.mjs PUBLIC_INPUT PUBLIC_OUTPUT [HTTPS_ORIGIN] [--delivery local|managed] [--pack NEW_FILE.iepack] [--page TEMPLATE NEW_HTML]');
  }
  const result=publish(...args);
  if (mode) result.tag+='\n<meta name="infinite-delivery" content="'+mode+'">';
  if (output) {
    const {pack}=await import('./pack-assets.mjs');
    console.error('Pack blocks:',pack(args[1],result.version,output[0]));
  }
  if (page) stagePage(page[0],page[1],result);
  console.error('Asset bytes written: %d, reused: %d, compiled scenes: %d', result.written, result.reused, result.compiled);
  console.log(result.tag);
}
