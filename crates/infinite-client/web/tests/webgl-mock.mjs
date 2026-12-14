export function makeWebGL2Mock(width = 1280, height = 720) {
  let nextTexId = 1;
  const drawLog = [];
  const texFormats = [];
  let activeUnit = 0;
  const boundByUnit = new Map();

  const gl = {
    VERTEX_SHADER: 0x8b31,
    FRAGMENT_SHADER: 0x8b30,
    COMPILE_STATUS: 0x8b81,
    LINK_STATUS: 0x8b82,
    ARRAY_BUFFER: 0x8892,
    FLOAT: 0x1406,
    BLEND: 0x0be2,
    SRC_ALPHA: 0x0302,
    ONE_MINUS_SRC_ALPHA: 0x0303,
    UNPACK_PREMULTIPLY_ALPHA_WEBGL: 0x9240,
    UNPACK_ALIGNMENT: 0x0cf5,
    TEXTURE0: 0x84c0,
    TEXTURE_2D: 0x0de1,
    TEXTURE_MIN_FILTER: 0x2801,
    TEXTURE_MAG_FILTER: 0x2800,
    NEAREST: 0x2600,
    TEXTURE_WRAP_S: 0x2802,
    TEXTURE_WRAP_T: 0x2803,
    CLAMP_TO_EDGE: 0x812f,
    RGBA: 0x1908,
    R8: 0x8229,
    RED: 0x1903,
    UNSIGNED_BYTE: 0x1401,
    DYNAMIC_DRAW: 0x88e8,
    TRIANGLES: 0x0004,
    COLOR_BUFFER_BIT: 0x4000,
    createShader: () => ({}),
    shaderSource: () => {},
    compileShader: () => {},
    getShaderParameter: () => true,
    getShaderInfoLog: () => '',
    createProgram: () => ({}),
    attachShader: () => {},
    linkProgram: () => {},
    getProgramParameter: () => true,
    getProgramInfoLog: () => '',
    useProgram: () => {},
    getUniformLocation: (_p, name) => ({ name }),
    uniform1i: () => {},
    uniform4f: () => {},
    createBuffer: () => ({}),
    bindBuffer: () => {},
    getAttribLocation: () => 0,
    enableVertexAttribArray: () => {},
    vertexAttribPointer: () => {},
    enable: () => {},
    blendFunc: () => {},
    pixelStorei: () => {},
    activeTexture: u => {
      activeUnit = u - 0x84c0;
    },
    createTexture: () => ({ id: nextTexId++ }),
    bindTexture: (_t, tex) => {
      boundByUnit.set(activeUnit, tex);
    },
    texParameteri: () => {},
    texImage2D: (_t, _lvl, internalFormat, w, h) => {
      texFormats.push({ internalFormat, w, h });
    },
    deleteTexture: () => {},
    viewport: () => {},
    clearColor: () => {},
    clear: () => {},
    bufferData: () => {},
    drawArrays: (_mode, _first, count) => {
      drawLog.push({
        unit0: boundByUnit.get(0)?.id ?? null,
        unit1: boundByUnit.get(1)?.id ?? null,
        vertices: count,
      });
    },
  };

  return {
    canvas: {
      clientWidth: width,
      clientHeight: height,
      width,
      height,
      getContext: kind => (kind === 'webgl2' ? gl : null),
    },
    gl,
    drawLog,
    texFormats,
  };
}
