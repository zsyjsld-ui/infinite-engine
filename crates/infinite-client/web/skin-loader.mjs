// Takes ownership of the GLB ArrayBuffer. Cancelling also stops parsing
// or triangle optimization already in progress on the dedicated worker.
export function loadSkin(buffer,{animation=0,fps=60,signal}={}) {
  return new Promise((resolve,reject)=>{
    signal?.throwIfAborted();
    if (!(buffer instanceof ArrayBuffer) || buffer.byteLength>32*1024*1024)
      throw RangeError('Expected a GLB up to 32 MiB');
    const worker=new Worker(new URL('./skin-worker.mjs',import.meta.url),{type:'module'});
    function finish(error,asset) {
      signal?.removeEventListener('abort',abort);
      worker.terminate();
      if (error) reject(error);
      else resolve(asset);
    }
    function abort() { finish(signal.reason ?? new DOMException('Aborted','AbortError')); }
    signal?.addEventListener('abort',abort,{once:true});
    worker.onerror=e=>finish(new Error(e.message || 'Skin worker unavailable'));
    worker.onmessageerror=()=>finish(new Error('Invalid skin worker response'));
    worker.onmessage=({data})=>finish(data.asset ? null : new Error(data.error),data.asset);
    try { worker.postMessage({buffer,animation,fps},[buffer]); }
    catch (error) { finish(error); }
  });
}
