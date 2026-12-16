// Run after publish-assets. Write outside the public origin so the browser
// cannot accidentally prefetch the installation package.
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { pathToFileURL } from 'node:url';
import { MAX_MANIFEST, blockPath, validateManifest } from '../web/asset-format.mjs';
import { MAGIC, MAX_BLOCKS, RECORD, publicBlocks } from '../web/asset-pack.mjs';

const hash=data=>createHash('sha256').update(data).digest('hex');
export function pack(origin,version,output) {
  const root=fs.realpathSync(origin);
  const inside=file=>{
    const diff=path.relative(root,fs.realpathSync(file));
    return !path.isAbsolute(diff) && diff!=='..' && !diff.startsWith('..'+path.sep);
  };
  if (!/^[0-9a-f]{64}$/.test(version) || inside(path.dirname(output))) throw Error('Check version and private output');
  const source=path.join(root,'releases',version+'.json');
  if (!inside(source) || fs.statSync(source).size>MAX_MANIFEST) throw Error('Invalid manifest');
  const data=fs.readFileSync(source);
  if (hash(data)!==version) throw Error('Manifest changed');
  const blocks=publicBlocks(validateManifest(JSON.parse(data)));
  if (!blocks.size || blocks.size>MAX_BLOCKS) throw Error('Invalid pack size');
  const index=Buffer.alloc(12+RECORD*blocks.size);
  index.write(MAGIC);
  index.writeUInt32LE(blocks.size,8);
  let pos=12;
  for (const [key,size] of blocks) {
    index.write(key,pos,32,'hex');
    index.writeUInt32LE(size,pos+32);
    pos+=RECORD;
  }
  const fd=fs.openSync(output,'wx');
  let complete=false;
  try {
    fs.writeFileSync(fd,index);
    for (const [key,size] of blocks) {
      const file=path.join(root,blockPath(key));
      if (!inside(file) || fs.statSync(file).size!==size) throw Error('Missing block');
      const bytes=fs.readFileSync(file);
      if (hash(bytes)!==key) throw Error('Damaged block');
      fs.writeFileSync(fd,bytes);
    }
    fs.fsyncSync(fd);
    complete=true;
  } finally {
    fs.closeSync(fd);
    if (!complete) fs.unlinkSync(output);
  }
  return blocks.size;
}

if (process.argv[1] && import.meta.url===pathToFileURL(process.argv[1]).href) {
  if (process.argv.length!==5) throw Error('Usage: pack-assets.mjs PUBLIC_DIR VERSION_SHA NEW_FILE.iepack');
  console.log('Public blocks:',pack(...process.argv.slice(2)));
}
