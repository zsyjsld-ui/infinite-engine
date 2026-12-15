import { sceneSteps } from './scene-geometry.mjs';
import { stage } from './staging.mjs';

export const canIndexScene=()=>typeof Worker==='function';

function backgroundScene(buffer,{signal,strict,task}) {
  return new Promise((resolve,reject)=>{
    const worker=new Worker(new URL('./scene-worker.mjs',import.meta.url),{type:'module'});

    let closed=false, timer;
    function finish(error,value) {
      if (closed) return;
      closed=true;
      clearTimeout(timer);
      signal?.removeEventListener('abort',abort);
      worker.terminate();
      if (error) reject(error);
      else resolve(value);
    }
    function abort() { finish(signal.reason ?? new DOMException('Aborted','AbortError')); }
    function unavailable() { finish(null,null); }
    signal?.addEventListener('abort',abort,{once:true});
    worker.onerror=event=>{event.preventDefault?.();unavailable();};
    worker.onmessageerror=unavailable;
    worker.onmessage=async event=>{
      if (closed) return;
      clearTimeout(timer);
      try {
        // Accessing event.data can deserialize the scene. Include it
        // in the same frame budget as downloads and preview geometry.
        if (task && !task.promoted) await task.wait(signal);
        if (closed) return;
        const start=performance.now();
        const data=event.data;
        if (task && !task.promoted) task.charge(performance.now()-start);
        if (data.syntax) return finish(new SyntaxError(data.error));
        if (data.error) return unavailable();
        if (!data.scene || !data.index) return unavailable();
        finish(null,data);
      } catch (error) { finish(error); }
    };
    // Retain the verified bytes for local recovery if the module is
    // blocked or dies. No second download and no detached caller buffer.
    try {
      const bytes=buffer.slice(0);
      timer=setTimeout(unavailable,10000);
      worker.postMessage({bytes,strict},[bytes]);
    } catch { unavailable(); }
  });
}

export async function decodeScene(buffer,{signal,task,strict=true,workerOnly=false,lightLoad=false}={}) {
  signal?.throwIfAborted();
  const local=lightLoad && !workerOnly && !task && buffer.byteLength<=5*1024*1024;
  if (!local && buffer.byteLength>=256*1024 && canIndexScene()) {
    let result;
    try { result=await backgroundScene(buffer,{signal,task,strict}); }
    catch (error) {
      signal?.throwIfAborted();
      if (error instanceof SyntaxError) throw error;
    }
    signal?.throwIfAborted();
    if (result) {
      const {scene,index}=result;
      const geometry=await stage(sceneSteps(scene,index),{signal,task});
      return {scene,geometry};
    }
  }
  if (workerOnly) return null;
  const start=performance.now();
  const scene=JSON.parse(new TextDecoder('utf-8',{fatal:strict}).decode(buffer));
  if (task && !task.promoted) task.charge(performance.now()-start);
  return {scene};
}
