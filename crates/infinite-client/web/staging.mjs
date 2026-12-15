// Run the same small steps synchronously for existing hosts, or yield to
// browser input and presentation between batches during scene preparation.
export function finish(steps) {
  let next;
  do next=steps.next(); while (!next.done);
  return next.value;
}

export function yieldTask() {
  // A boosted continuation can run again before the next render opportunity.
  return new Promise(resolve=>setTimeout(resolve,0));
}

const now=()=>performance.now();

export async function stage(steps,{signal,budgetMs=5,pause=yieldTask,task}={}) {
  for (;;) {
    signal?.throwIfAborted();
    const background=task && !task.promoted;
    const limit=background ? task.remaining() : budgetMs;
    if (background && limit<=0) {
      await task.wait(signal);
      continue;
    }
    const clock=background ? task.budget.clock : now;
    const start=clock();
    let next;
    do next=steps.next(); while (!next.done && clock()-start<limit);
    if (background) task.charge(clock()-start);
    if (next.done) return next.value;
    if (!background) await pause();
  }
}

// Allocate a dedicated startup surface at its display size before the
// first context is created. A hidden secondary canvas can use the input
// canvas as its reference. The draw path still handles later resizes.
export function sizeSurface(canvas,reference,scale=1) {
  if (!reference || globalThis.document?.hidden) return false;
  const width=Math.round(reference.clientWidth*scale);
  const height=Math.round(reference.clientHeight*scale);
  if (!(width>0 && height>0 && width<=16384 && height<=16384)) return false;
  if (canvas.width!==width) canvas.width=width;
  if (canvas.height!==height) canvas.height=height;
  return true;
}

// Submit both stages before asking for status. This also avoids two
// synchronous compiler round trips on drivers without parallel linking.
export function link(gl,vertex,fragment) {
  const program=gl.createProgram();
  for (const [type,source] of [[gl.VERTEX_SHADER,vertex],[gl.FRAGMENT_SHADER,fragment]]) {
    const shader=gl.createShader(type);
    gl.shaderSource(shader,source);
    gl.compileShader(shader);
    gl.attachShader(program,shader);
    gl.deleteShader?.(shader);
  }
  gl.linkProgram(program);
  return program;
}

export function linked(gl,program) {
  if (gl.getProgramParameter(program,gl.LINK_STATUS)) return program;
  const error=gl.getProgramInfoLog(program);
  gl.deleteProgram(program);
  throw Error(error || 'Shader link failed');
}

export async function prepareProgram(gl,start,signal) {
  signal?.throwIfAborted();
  const ext=gl.getExtension?.('KHR_parallel_shader_compile');
  const program=start();
  try {
    // Submit sibling programs in the same turn before the first status
    // read. Without parallel linking, even a link check can block.
    await Promise.resolve();
    // Retire even cancelled links only after the outstanding query completes.
    while (ext && !gl.getProgramParameter(program,ext.COMPLETION_STATUS_KHR)) {
      if (gl.isContextLost()) throw Error('WebGL context lost');
      await new Promise(resolve=>setTimeout(resolve,4));
    }
    signal?.throwIfAborted();
  } catch (error) {
    gl.deleteProgram(program);
    throw error;
  }
  return linked(gl,program);
}
