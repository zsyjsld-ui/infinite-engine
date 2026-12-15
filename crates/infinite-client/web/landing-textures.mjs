// Speculation owns separate GL objects. Never publish a texture into the
// active map's cache or evict one of its assets on behalf of a prediction.
const KiB=1024;

export class LandingTextures {
  constructor(cache,incoming,active,compact) {
    this.cache=cache;
    this.limit=Math.min((compact ? 64 : 256)*KiB,cache.maxBytes/64);
    this.assets=new Map();
    this.bytes=this.cursor=0;
    // Only stage the actual landing paths. Small mutable raw sprites
    // are cheaper to request on demand than to snapshot and revalidate.
    this.keys=[];
    const next=incoming.geometry.scene.rawTextures;
    for (const key of incoming.plan.paths) {
      const spec=next?.[key];
      if (spec?.immutable && (spec!==active.rawTextures?.[key] || !cache.textures.has(key)))
        this.keys.push(key);
    }
  }

  // Work between draws or at the end of a draw. Reserve space for
  // active decodes and count each transfer against the real frame limits.
  advance(incoming,task,allowBitmap) {
    const cache=this.cache;
    const image=allowBitmap && incoming.image;
    const raw=incoming.geometry.scene.rawTextures;
    const start=performance.now();
    for (let n=0;n<2;n++) {
      if (task.promoted || task.remaining()<.5 || performance.now()-start>=.75 ||
          cache.frameTransfers>=22 || cache.frameUploadMs>=2) break;
      const bitmap=image && !raw?.[image.path] && !this.assets.has(image.path) &&
        !cache.textures.has(image.path) ? image.bitmap : null;
      if (!bitmap && this.cursor>=this.keys.length) break;
      const key=bitmap ? image.path : this.keys[this.cursor++];
      const spec=raw?.[key];
      if (!bitmap && (!spec?.immutable || !(spec.bytes instanceof Uint8Array) || this.assets.has(key))) continue;
      const {width,height}=bitmap ?? spec;
      const format=spec?.format;
      const size=width*height*(format==='indexed8' ? 1 : 4);
      if (!Number.isInteger(width) || !Number.isInteger(height) || width<1 || height<1 ||
          width>2048 || height>2048 || size>this.limit-this.bytes ||
          (!bitmap && (size!==spec.bytes.byteLength || !(spec.bytes.buffer instanceof ArrayBuffer)))) continue;
      if (cache.residentBytes+cache.readyBytes+this.bytes+size>cache.targetBytes ||
          cache.frameUploadedBytes+size>cache.maxUploadBytesPerFrame) break;
      const t=performance.now();
      const uploaded=cache.uploadTexture(bitmap ?? spec,width,height,!bitmap);
      cache.frameUploadMs+=performance.now()-t;
      cache.frameTransfers++;
      cache.frameUploadedBytes+=size;
      if (!uploaded?.texture) break;
      if (this.closed || incoming.signal?.aborted) {
        cache.deleteTexture(uploaded.texture);
        break;
      }
      this.assets.set(key,{spec,bitmap,uploaded});
      this.bytes+=size;
    }
  }

  adopt(scene,incoming) {
    const cache=this.cache;
    let count=0;
    for (const [key,saved] of this.assets) {
      const spec=scene.rawTextures?.[key];
      if (cache.textures.has(key) || cache.residentBytes+cache.readyBytes+saved.uploaded.bytes>cache.targetBytes) continue;
      if (saved.bitmap) {
        if (spec || incoming.image?.path!==key || incoming.image.bitmap!==saved.bitmap) continue;
      } else if (!spec?.immutable || spec!==saved.spec) continue;
      cache.registerUploaded(key,saved.uploaded,false,true);
      this.assets.delete(key);
      count++;
    }
    return count;
  }

  dispose() {
    this.closed=true;
    for (const item of this.assets.values()) this.cache.deleteTexture(item.uploaded.texture);
    this.assets.clear();
    this.bytes=0;
  }
}
