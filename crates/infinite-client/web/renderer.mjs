// Resource-driven 2.5D WebGL2 renderer with:
// - 9-float vertex batching (`aPosition`, `aUv`, `aColor`, `aPalette`)
// - Single-channel 8-bit indexed textures (`R8`) + `256×N` RGBA Palette LUT shader branch
// - `actor-rgba` raw pixel texture upload support
// - Built-in `1×1` pure-white pixel slot + untextured solid/ring modes (shadows, selection rings,
//   3-color shield halos, HP/shield bars, projectiles all batch WITHOUT breaking sprite binds)
// - Static ground tile geometry cache & pre-indexed decor descriptors
// - World-space zero-DOM glyph/label & bar overlay layer (eliminating browser Layout thrash)

import { stage, finish, link, linked, prepareProgram, sizeSurface } from './staging.mjs';
import { combatDisplay } from './combat-display.mjs';
import { combatFrame } from './battle-presentation.mjs';
import {
  drawWidth,
  drawHeight,
  inViewport,
  occludesActor,
  resolveClipSet,
  resolvePaperdollLayers,
} from './sprite-geometry.mjs';
import {
  CameraFollow,
  HitFlashTracker,
  boundedCamera,
  normalizeStallDirection,
  skillFxFrame,
  DEFAULT_STALL_FRAME_GEOMETRY,
} from './world-interaction.mjs';
import { sceneSteps } from './scene-geometry.mjs';
export { prepareScene } from './scene-geometry.mjs';
import { ViewStream, overlaps } from './scene-grid.mjs';
import { ClientHealth } from './client-health.mjs';
import { ResourceBudget, foregroundBusy } from './resource-budget.mjs';
import { LandingTextures } from './landing-textures.mjs';
import { GpuTime, TransitionMonitor } from './gpu-time.mjs';
import { ActorBudget, FrameBudget, SceneResidency } from './scene-residency.mjs';
import { GroundView } from './ground-view.mjs';
import { BoundedTextureCache } from './texture-cache.mjs';

// Optional application policies, shared by prepare(), construction and
// context restoration. A subclass never changes another view's defaults.
const policies = Symbol('renderer-v1');
const defaults = Object.freeze({});

/** Create a SpriteView class with application rendering policies. See renderer-v1.md. */
export function defineSpriteViewV1(options = {}) {
  const hooks = Object.freeze({...options});
  return class extends SpriteView {
    static [policies] = hooks;
  };
}

// First pass of a separable Euclidean distance transform on the existing body texture.
// The sprite shader reads these horizontal distances vertically when blending the halo.
function createOutlinePass(gl) {
  const program = linked(gl, link(gl, `#version 300 es
      void main(){
        vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);
        gl_Position=vec4(p*2.0-1.0,0.0,1.0);
      }`, `#version 300 es
      precision highp float;
      uniform sampler2D body;
      uniform vec2 sourceSize;
      uniform vec4 sourceRect;
      uniform int radius;
      uniform vec4 excluded;
      out vec4 mask;
      vec4 pixel(vec2 p){
        if(any(lessThan(p,vec2(0))) || any(greaterThanEqual(p,sourceSize)))return vec4(0);
        return texture(body,sourceRect.xy+sourceRect.zw*(p+0.5)/sourceSize);
      }
      void main(){
        vec2 p=floor(gl_FragCoord.xy)-float(radius+2);
        float nearest=float(radius);
        for(int dx=-9;dx<=9;dx++){
          if(abs(dx)>=radius)continue;
          vec4 s=pixel(p+vec2(dx,0));
          bool excludedPixel=all(equal(round(s*255.0),excluded));
          if(s.a>0.0 && !excludedPixel)nearest=min(nearest,float(abs(dx)));
        }
        mask=vec4(nearest/255.0,pixel(p).a>0.0?1.0:0.0,0.0,1.0);
      }`));
  return {
    program, fbo:gl.createFramebuffer(),
    excluded:gl.getUniformLocation(program,'excluded'),
    size:gl.getUniformLocation(program,'sourceSize'),
    rect:gl.getUniformLocation(program,'sourceRect'),
    radius:gl.getUniformLocation(program,'radius'),
  };
}

function updateOutlineMask(view,id,body,outline,surface) {
  const radius=outline.range, pad=radius+2;
  if (!Number.isInteger(radius) || radius < 1 || radius > 10) throw RangeError('Outline radius must be 1..10');
  const gl=view.gl, pass=view.outlinePass ??= createOutlinePass(gl);
  const key='mask/'+id;
  const w=outline.maskWidth+2*pad,h=outline.maskHeight+2*pad;
  let entry=view.actorSurfaceTextures.get(key);
  const sourceX=surface.atlas?.x ?? 0, sourceY=surface.atlas?.y ?? 0;
  if(entry && entry.sourceW===surface.width && entry.sourceH===surface.height && entry.width===w && entry.height===h && entry.revision===body.revision && entry.radius===radius &&
      entry.sourceTexture===body.texture && entry.sourceX===sourceX && entry.sourceY===sourceY){
    entry.lastFrame=view.frame;
    return entry;
  }
  view.flush();
  gl.activeTexture(gl.TEXTURE0);
  if(!entry){
    entry={texture:gl.createTexture(),width:0,height:0,indexed:false};
    view.actorSurfaceTextures.set(key,entry);
  }
  gl.bindTexture(gl.TEXTURE_2D,entry.texture);
  if(entry.width!==w || entry.height!==h){
    gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MIN_FILTER,gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MAG_FILTER,gl.NEAREST);
    gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_WRAP_S,gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_WRAP_T,gl.CLAMP_TO_EDGE);
    gl.texImage2D(gl.TEXTURE_2D,0,gl.RGBA8,w,h,0,gl.RGBA,gl.UNSIGNED_BYTE,null);
    view.cache.surfaceBytes += w*h*4 - (entry.bytes ?? 0);
    entry.bytes = w*h*4;
  }
  gl.bindFramebuffer(gl.FRAMEBUFFER,pass.fbo);
  gl.framebufferTexture2D(gl.FRAMEBUFFER,gl.COLOR_ATTACHMENT0,gl.TEXTURE_2D,entry.texture,0);
  gl.useProgram(pass.program);
  gl.viewport(0,0,w,h);
  gl.disable(gl.BLEND);
  gl.bindTexture(gl.TEXTURE_2D,body.texture);
  gl.uniform2f(pass.size,outline.maskWidth,outline.maskHeight);
  gl.uniform4f(pass.rect,sourceX/body.width,sourceY/body.height,
    surface.atlas ? surface.width/body.width : 1,surface.atlas ? surface.height/body.height : 1);
  gl.uniform1i(pass.radius,radius);
  gl.uniform4f(pass.excluded,...(view.hooks.excludeOutlinePixel ?? [-1,-1,-1,-1]));
  gl.drawArrays(gl.TRIANGLES,0,3);
  gl.framebufferTexture2D(gl.FRAMEBUFFER,gl.COLOR_ATTACHMENT0,gl.TEXTURE_2D,null,0);
  gl.bindFramebuffer(gl.FRAMEBUFFER,null);
  gl.viewport(0,0,gl.drawingBufferWidth,gl.drawingBufferHeight);
  gl.useProgram(view.program);
  gl.enable(gl.BLEND);
  gl.bindTexture(gl.TEXTURE_2D,view.bound?.texture??null);
  Object.assign(entry,{width:w,height:h,revision:body.revision,radius,lastFrame:view.frame,
    sourceTexture:body.texture,sourceX,sourceY,sourceW:surface.width,sourceH:surface.height});
  return entry;
}

// WebGL2 guarantees 16 fragment texture units. Reserve unit 1 for the LUT.
// Slot zero preserves the original vertex encoding for solids and rings.
// Eight paperdoll sheets can now interleave with ground, decor and labels
// without restarting a batch each time the painter crosses a character.
const IMAGE_UNITS = [0,2,3,4,5,6,7,8,9,10,11,12,13,14,15];
const VERTEX_FLOATS = 9; // x, y, u, v, r, g, b, a, paletteMode
const QUAD_FLOATS = VERTEX_FLOATS * 6; // 54 floats per quad
const MODE_RGBA = -1.0;
const MODE_SOLID = -2.0;
const MODE_RING = -3.0;
const MODE_EFFECT = -4.0;

function decorFrameAt(entry, now) {
  return entry.isStatic ? entry.staticFrame : entry.frames[Math.floor(now / entry.decor.frameMs) % entry.frames.length];
}

// Compact 5x7 bitmap font for zero-DOM crisp combat numbers, ratios & ASCII tags in pure WebGL2.
const GLYPH_5X7 = {
  '0': [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
  '1': [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
  '2': [0x0e, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1f],
  '3': [0x1f, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0e],
  '4': [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
  '5': [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
  '6': [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
  '7': [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
  '8': [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
  '9': [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
  '+': [0x00, 0x04, 0x04, 0x1f, 0x04, 0x04, 0x00],
  '-': [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
  '−': [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
  '×': [0x00, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x00],
  '/': [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
  '.': [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
  ':': [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x0c, 0x00],
  '#': [0x0a, 0x1f, 0x0a, 0x0a, 0x1f, 0x0a, 0x00],
  '%': [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
  '(': [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
  ')': [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
  '·': [0x00, 0x00, 0x00, 0x0c, 0x0c, 0x00, 0x00],
  '!': [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
  's': [0x00, 0x00, 0x0f, 0x10, 0x0e, 0x01, 0x1e],
  'S': [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
  'H': [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
  'P': [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
  'M': [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
  'L': [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
  'V': [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
  'G': [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
  '?': [0x0e, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
};

function buildBakedGlyphAtlas() {
  const width = 128;
  const height = 64;
  const pixels = new Uint8Array(width * height * 4);
  // Slot (0,0) = pure white 2x2 pixel for solid safety
  for (let y = 0; y < 2; y++) {
    for (let x = 0; x < 2; x++) {
      const o = (y * width + x) * 4;
      pixels[o] = 255;
      pixels[o + 1] = 255;
      pixels[o + 2] = 255;
      pixels[o + 3] = 255;
    }
  }
  const map = new Map();
  let col = 1;
  let row = 0;
  const cellW = 8;
  const cellH = 10;
  for (const [ch, rows] of Object.entries(GLYPH_5X7)) {
    if ((col + 1) * cellW > width) {
      col = 0;
      row++;
    }
    const gx = col * cellW + 1;
    const gy = row * cellH + 1;
    // Soft dark outline for readability over bright tiles
    for (let ry = 0; ry < 7; ry++) {
      const bits = rows[ry];
      for (let rx = 0; rx < 5; rx++) {
        if ((bits & (1 << (4 - rx))) === 0) continue;
        for (let oy = -1; oy <= 1; oy++) {
          for (let ox = -1; ox <= 1; ox++) {
            const px = gx + rx + ox;
            const py = gy + ry + oy;
            const pOff = (py * width + px) * 4;
            if (ox === 0 && oy === 0) {
              pixels[pOff] = 255;
              pixels[pOff + 1] = 255;
              pixels[pOff + 2] = 255;
              pixels[pOff + 3] = 255;
            } else if (pixels[pOff + 3] === 0) {
              pixels[pOff] = 20;
              pixels[pOff + 1] = 24;
              pixels[pOff + 2] = 20;
              pixels[pOff + 3] = 210;
            }
          }
        }
      }
    }
    map.set(ch, {
      u0: (gx - 1) / width,
      v0: (gy - 1) / height,
      u1: (gx + 6) / width,
      v1: (gy + 8) / height,
      w: 7,
      h: 9,
      advance: 6,
    });
    col++;
  }
  return { width, height, pixels, map };
}

const BAKED_GLYPHS = buildBakedGlyphAtlas();

export class MotionAnimation {
  constructor() {
    this.angle = 0;
    this.distance = 0;
    this.moving = false;
    this.hasPrevious = false;
    this.prevX = 0;
    this.prevY = 0;
    this.epoch = null;
    this.started = 0;
    this.layers = {};
  }

  update(position, now, motion, epoch) {
    if (this.epoch !== epoch) {
      this.hasPrevious = false;
      this.moving = false;
      this.epoch = epoch;
      this.angle = 0;
      this.distance = 0;
    }
    const moving = Boolean(motion?.moving);
    if (moving) {
      const dx = motion.to.x - motion.from.x;
      const dy = motion.to.y - motion.from.y;
      if (dx || dy) this.angle = Math.atan2(dy, dx);
      if (this.hasPrevious) {
        this.distance += Math.hypot(position.x - this.prevX, position.y - this.prevY);
      }
    }
    if (moving !== this.moving) {
      this.started = now;
      if (moving) this.distance = 0;
    }
    this.moving = moving;
    this.prevX = position.x;
    this.prevY = position.y;
    this.hasPrevious = true;
  }

  frame(scene, now, clipSet = null) {
    const key = this.moving ? 'walk' : 'idle';
    const clip = clipSet?.[key] ?? scene?.player?.[key] ?? null;
    if (!clip?.directionAngles?.length || !clip?.frames?.length) return null;
    const angles = clip.directionAngles;
    let best = 0;
    let bestCos = Math.cos(angles[0] - this.angle);
    for (let i = 1; i < angles.length; i++) {
      const c = Math.cos(angles[i] - this.angle);
      if (c > bestCos) {
        bestCos = c;
        best = i;
      }
    }
    const index = this.moving
      ? Math.floor(this.distance / 8) % clip.framesPerDirection
      : Math.floor((now - this.started) / clip.frameMs) % clip.framesPerDirection;
    const raw = clip.frames[best * clip.framesPerDirection + index];
    if (raw.texture === clip.texture) return raw;
    if (raw.texture === undefined && Object.isExtensible(raw)) {
      raw.texture = clip.texture;
      return raw;
    }
    return { ...raw, texture: clip.texture };
  }
}

function createCanvas2D(width, height) {
  if (typeof OffscreenCanvas === 'function') {
    try {
      const c = new OffscreenCanvas(width, height);
      // Each new label is read immediately for a texture upload. Avoid
      // blocking the render thread on a GPU-to-CPU canvas readback.
      const ctx = c.getContext('2d', {willReadFrequently:true});
      if (ctx && typeof ctx.getImageData === 'function') return { canvas: c, ctx };
    } catch {
      // Fall through to document canvas
    }
  }
  if (typeof document !== 'undefined' && typeof document.createElement === 'function') {
    try {
      const c = document.createElement('canvas');
      c.width = width;
      c.height = height;
      const ctx = c.getContext?.('2d', {willReadFrequently:true});
      if (ctx && typeof ctx.getImageData === 'function') return { canvas: c, ctx };
    } catch {
      // Headless mock DOM without 2D canvas
    }
  }
  return null;
}

function* primeLabels(sheet,labels,view) {
  let count = 0;
  for (let i = 0; i < Math.min(256, labels.length) && count < 24; i++) {
    const text = labels[i]?.text;
    if (typeof text !== 'string' || text.length > 64) continue;
    for (const line of text.split('\n')) {
      if (!line || sheet.labelEntries.has(line) || !/[^\x20-\x7e−]/.test(line)) continue;
      rasterLabel(sheet,line,view);
      yield;
      if (++count >= 24) return;
    }
  }
}

// A new sheet can be filled during shader compilation. A live view must
// still publish each entry before yielding to the next frame.
function rasterLabel(sheet,text,view,style,key=text) {
  const { ctx } = sheet.labelSurface;
  ctx.font = style?.font ?? 'bold 12px system-ui, sans-serif';
  const measuredW = Math.min(240, Math.max(8, Math.ceil(ctx.measureText(text).width) + 6));
  const lineH = style?.height ?? 18;
  if (sheet.labelShelfX + measuredW + 2 > 512) {
    sheet.labelShelfX = 2;
    sheet.labelShelfY += sheet.labelShelfH + 2;
    sheet.labelShelfH = 0;
  }
  if (sheet.labelShelfY + lineH + 2 > 512) {
    // Flush any buffered vertices referencing old label atlas regions BEFORE resetting shelf!
    if (view?.used > 0) view.flush();
    sheet.labelEntries.clear();
    ctx.clearRect(0, 0, 512, 512);
    sheet.labelShelfX = 2;
    sheet.labelShelfY = 2;
    sheet.labelShelfH = 0;
  }
  const x = sheet.labelShelfX;
  const y = sheet.labelShelfY;
  ctx.clearRect(x, y, measuredW, lineH);
  ctx.lineJoin = 'round';
  ctx.lineWidth = style?.lineWidth ?? 3;
  if (style?.stroke !== false) ctx.strokeStyle = style?.stroke ?? 'rgba(10,16,12,0.92)';
  ctx.fillStyle = style?.fill ?? '#ffffff';
  ctx.textBaseline = 'middle';
  // A full sheet upload must respect the same crop as a live tile.
  if (!view) {
    ctx.save();
    ctx.beginPath();
    ctx.rect(x, y, measuredW, lineH);
    ctx.clip();
  }
  if (style?.stroke !== false) ctx.strokeText(text, x + 3, y + lineH / 2);
  ctx.fillText(text, x + 3, y + lineH / 2);
  if (!view) ctx.restore();

  if (view) {
    const img = ctx.getImageData(x, y, measuredW, lineH);
    const gl = view.gl;
    if (!view.contextLost && typeof gl.texSubImage2D === 'function') {
      gl.activeTexture?.(gl.TEXTURE0 ?? 0x84c0);
      gl.bindTexture(gl.TEXTURE_2D, view.labelTexture.texture);
      gl.texSubImage2D(gl.TEXTURE_2D, 0, x, y, measuredW, lineH, gl.RGBA, gl.UNSIGNED_BYTE, img.data);
      if (view.bound) gl.bindTexture(gl.TEXTURE_2D, view.bound.texture);
    }
  }

  const entry = {
    u0: x / 512,
    v0: y / 512,
    u1: (x + measuredW) / 512,
    v1: (y + lineH) / 512,
    w: measuredW,
    h: lineH,
  };
  sheet.labelShelfX += measuredW + 2;
  sheet.labelShelfH = Math.max(sheet.labelShelfH, lineH);
  sheet.labelEntries.set(key, entry);
  return entry;
}

function spriteContext(canvas) {
  // Painter order resolves sprite depth. The 3D adapter owns another canvas.
  const gl = canvas.getContext('webgl2', {alpha:false,depth:false,antialias:false,preserveDrawingBuffer:false});
  if (!gl) throw new Error('浏览器未提供 WebGL2');
  return gl;
}

function spriteProgram(gl, hooks) {
  return link(gl, `#version 300 es
in vec2 aPosition;
in vec2 aUv;
in vec4 aColor;
in float aPalette;
uniform vec4 uView;
out vec2 vUv;
out vec4 vColor;
flat out highp float vPalette;
flat out highp int vImage;
void main() {
  vec2 p = (aPosition - uView.xy) / uView.zw;
  gl_Position = vec4(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
  vUv = aUv;
  vColor = aColor;
  vImage = int(max(0.0, floor(aPalette * 0.25)));
  vPalette = aPalette - 4.0 * float(vImage);
  if (vPalette >= 3.0) vPalette = -1.0;
}`, `#version 300 es
precision mediump float;
in vec2 vUv;
in vec4 vColor;
flat in highp float vPalette;
flat in highp int vImage;
uniform sampler2D uImage[${IMAGE_UNITS.length}];
uniform sampler2D uPalette;
out vec4 color;
vec4 readImage() {
  // WebGL2 requires constant indices for sampler arrays.
  switch (vImage) {
    ${IMAGE_UNITS.map((_,i) => i===IMAGE_UNITS.length-1
      ? `default: return texture(uImage[${i}], vUv);`
      : `case ${i}: return texture(uImage[${i}], vUv);`).join('\n    ')}
  }
}
void main() {
  float flash = clamp(max(0.0, max(vColor.r, max(vColor.g, vColor.b)) - 1.0), 0.0, 1.0);
  vec3 baseTint = min(vColor.rgb, vec3(1.0));
  ${hooks.actorOutlines ? `  if (vPalette < -10.0) {
    int radius=int(round(-vPalette-10.0));
    ivec2 size=textureSize(uImage[0],0),p=clamp(ivec2(vUv*vec2(size)),ivec2(0),size-1);
    if(texelFetch(uImage[0],p,0).g>0.5)discard;
    float squared=float(radius*radius);
    for(int dy=-9;dy<=9;dy++){
      int y=p.y+dy;
      if(abs(dy)>=radius || y<0 || y>=size.y)continue;
      float dx=round(texelFetch(uImage[0],ivec2(p.x,y),0).r*255.0);
      squared=min(squared,dx*dx+float(dy*dy));
    }
    color=vec4(vColor.rgb,vColor.a*max(0.0,1.0-sqrt(squared)/float(radius)));
    return;
  }
` : ''}
  ${hooks.effectFragment ? `if (vPalette <= -3.5) {
    ${hooks.effectFragment}
    return;
  }` : ''}
  // One sampler dispatch for all texture formats. Keeping it outside the
  // format branches avoids inlining the entire sampler array three times.
  if (vPalette <= -1.5) {
    if (vPalette > -2.5) {
      color = vColor;
    } else {
      float d = length(vUv);
      float ring = smoothstep(1.0, 0.86, d) * smoothstep(0.58, 0.72, d);
      color = vec4(vColor.rgb, vColor.a * ring);
    }
    return;
  }
  vec4 px = readImage();
  if (vPalette >= 2.0) {
    // realm-assets indexed-v1 semantic GL_RGBA8: R=index, G=RLE alpha, B=kind(0|1|2|3)
    float kind = floor(px.b * 255.0 + 0.5);
    if (kind < 0.5) { discard; }
    if (kind > 2.5) {
      color = vec4(0.0, 0.0, 0.0, (128.0 / 255.0) * vColor.a);
    } else {
      float idx = floor(px.r * 255.0 + 0.5);
      vec4 lut = texture(uPalette, vec2((idx + 0.5) / 256.0, vPalette - 2.0));
      float outA = (kind > 1.5) ? px.g : lut.a;
      color = vec4(mix(lut.rgb * baseTint, vec3(1.0), flash), outA * vColor.a);
    }
  } else if (vPalette >= 0.0) {
    float idx = floor(px.r * 255.0 + 0.5);
    if (idx < 0.5) { discard; }
    vec4 lut = texture(uPalette, vec2((idx + 0.5) / 256.0, vPalette));
    color = vec4(mix(lut.rgb * baseTint, vec3(1.0), flash), lut.a * vColor.a);
  } else {
    color = vec4(mix(px.rgb * baseTint, vec3(1.0), flash), px.a * vColor.a);
  }
}`);
}

function arrivalBounds({scene,cameraBounds},point,width,height,zoom,camera) {
  if (!(width>0 && height>0 && zoom>0) || !Number.isFinite(point?.x) || !Number.isFinite(point?.y)) return;
  const bounded = cameraBounds ? boundedCamera(point,cameraBounds,width,height,zoom,
    scene.cameraBottomInsetPx ?? scene.bottomInset ?? 0) : {point,scale:zoom};
  const {x,y}=bounded.point, z=bounded.scale;
  return camera ? new GroundView({...camera,width,height,x,y,zoom:z,ownerX:point.x,ownerY:point.y}).bounds :
    {left:x-width/(2*z),top:y-height/(2*z),right:x+width/(2*z),bottom:y+height/(2*z)};
}

// A bounded first wave, independent of painter order. Select sheets near
// the landing point before less useful pinned catalogs and optional hints.
export function arrivalPlan(geometry, {width,height,zoom=1.25,camera,landing} = {}) {
  const {scene,groundGrid,decorGrid,chunkGrid} = geometry;
  const point = landing ?? scene.spawn;
  const paths = new Set(), keys = [];
  const add = path => {
    if (paths.size<8 && typeof path==='string' && path) paths.add(path);
  };
  const result = {paths,keys};
  const box=arrivalBounds(geometry,point,width,height,zoom,camera);
  if (!box) return result;
  const query = grid => grid.query(box.left,box.top,box.right,box.bottom);
  const distance = b => (b.x+b.w/2-point.x)**2+(b.y+b.h/2-point.y)**2;
  if (camera) {
    const parts=query(chunkGrid).filter(p=>p?.key && overlaps(p,box));
    parts.sort((a,b)=>distance(a)-distance(b));
    for (const part of parts.slice(0,8)) {
      keys.push(part.key);
      for (const path of part.assets?.slice(0,8) ?? []) add(path);
    }
  } else {
    add(scene.player?.idle?.texture);
    const ground=query(groundGrid).filter(p=>p?.texture && overlaps(p,box));
    ground.sort((a,b)=>distance(a)-distance(b));
    for (const sheet of ground) {
      add(sheet.texture);
      if (paths.size>=6) break;
    }
    if (!groundGrid.items.length && scene.tileIds?.length) {
      const cw=scene.navigation?.columnWidth ?? 48, rh=scene.navigation?.rowHeight ?? 12;
      const col=Math.floor((box.left+box.right)/(2*cw)), row=Math.floor((box.top+box.bottom)/(2*rh));
      for (let j=-1;j<=1;j++) for (let i=-1;i<=1;i++) {
        const gx=col+i, gy=row+j;
        if (gx<0 || gx>=scene.gridWidth || gy<0 || gy>=scene.gridHeight) continue;
        add(scene.tiles?.[scene.tileIds[gy*scene.gridWidth+gx]]?.texture);
      }
    }
    for (const item of query(decorGrid)) {
      if (!item.decor.dynamic && overlaps(item.box,box)) add((item.staticFrame ?? item.frames[0]).texture);
      if (paths.size>=8) break;
    }
  }
  return result;
}

export class SpriteView {
  // Resolve the actual landing cells while the old view can still draw.
  // A changed viewport naturally misses this cache and queries again.
  static async prepareLanding(canvas,geometry,{landing,zoom=1.25,signal,task}={}) {
    signal?.throwIfAborted();
    const grid=geometry.decorGrid;
    if (!grid?.resolve || !grid.indexed) return;
    const box=arrivalBounds(geometry,landing ?? geometry.scene.spawn,canvas.clientWidth,canvas.clientHeight,zoom);
    if (box) await grid.query(box.left,box.top,box.right,box.bottom,false,{signal,task,budgetMs:3});
    signal?.throwIfAborted();
  }

  static async prepare(canvas, signal, {primeSurface=false,labels}={}) {
    signal?.throwIfAborted();
    const prime=primeSurface && sizeSurface(canvas,canvas);
    const gl = spriteContext(canvas);
    // Give a companion canvas requested in the same turn a chance to
    // acquire its context before this program enters the driver queue.
    if (!prime) {
      await Promise.resolve();
      signal?.throwIfAborted();
    }
    if (prime) {
      // Let the browser compose the loading backdrop while the shader
      // and boot bundle are in flight. Never wait on presentation.
      gl.clearColor(.08,.13,.1,1);
      gl.clear(gl.COLOR_BUFFER_BIT);
    }
    const hooks=this[policies] ?? defaults;
    const pending=prepareProgram(gl, () => spriteProgram(gl,hooks), signal);
    if (!labels?.length || !gl.texSubImage2D) return {gl,hooks,program:await pending};
    const sheet={labelSurface:createCanvas2D(512,512),labelEntries:new Map(),
      labelShelfX:2,labelShelfY:2,labelShelfH:0};
    if (!sheet.labelSurface) return {gl,hooks,program:await pending};
    const [link,ink]=await Promise.allSettled([pending,stage(primeLabels(sheet,labels),{signal})]);
    if (link.status==='rejected') throw link.reason;
    if (ink.status==='rejected' || signal?.aborted) {
      gl.deleteProgram(link.value);
      signal?.throwIfAborted();
      throw ink.reason;
    }
    return {gl,hooks,program:link.value,sheet};
  }

  constructor(canvas, scene, onUpload = null, cacheOptions = {}, {prepared, geometry} = {}) {
    this.hooks = new.target[policies] ?? defaults;
    if (prepared && (prepared.hooks ?? defaults) !== this.hooks) throw Error('Different sprite policies');
    this.onUpload = onUpload;
    this.canvas = canvas;
    this.scene = scene;
    this.zoom = 1.25;
    this.effectiveZoom = 1.25;
    this.camera = { ...(scene.spawn ?? { x: 0, y: 0 }) };
    this.cameraFollow = new CameraFollow();
    this.cameraBounds = null;
    this.lastDrawNow = null;
    this.hitFlashes = new HitFlashTracker();
    this.frame = 0;
    // Keep the view's shape stable across the first prediction and cut.
    this.incoming = this.redirect = this.deferredCatalog = null;
    this.catalogIndex = 0;
    this.preparedFrame = -1;
    this.drawCalls = 0;
    this.drawnSprites = 0;
    this.drawnLabels = 0;
    this.drawnVfx = 0;
    this.combatStats = null;
    this.culledCount = 0;
    this.direction = 0;
    this.distance = 0;
    this.remoteAnimation = new Map();
    this.animation = new MotionAnimation();

    const gl = this.gl = spriteContext(canvas);
    this.contextLost = false;
    this.hidden = false;
    this.trimAfterCut = false;
    this.coldCheck = 0;
    this.uploadMs = this.uploaded = 0;
    this.#initSprites(gl,prepared);

    this.cacheOptions = cacheOptions;
    this.pinnedReader=!!(cacheOptions.assetVersion && cacheOptions.readAsset && !cacheOptions.fetchBitmap);
    this.health = new ClientHealth();
    this.gpuTime = new GpuTime();
    this.transition = new TransitionMonitor();
    this.frameBudget = new FrameBudget();
    this.resourceBudget = new ResourceBudget();
    this.actorBudget = new ActorBudget();
    this.worldRenderer = null;
    this.ground = null;
    const decode = this.hooks.bitmapLoader?.(cacheOptions, onUpload) ?? cacheOptions.fetchBitmap;
    this.cache = new BoundedTextureCache({
      uploadTexture: (bitmap, w, h, raw) => raw
        ? this.upload(bitmap.bytes, w, h, bitmap.format ?? 'actor-rgba')
        : this.upload(bitmap, w, h, 'rgba'),
      uploadRows: gl.texStorage2D && gl.texSubImage2D
        ? (entry, y, rows) => this.#uploadRows(entry, y, rows) : null,
      deleteTexture: tex => gl.deleteTexture(tex),
      fetchBitmap: decode ?? null,
      readAsset: cacheOptions.readAsset,
      onUpload,
    });
    if (cacheOptions.onBitmap) {
      const load = this.cache.fetchBitmap.bind(this.cache);
      this.cache.fetchBitmap = async (key, signal) => {
        const bitmap = await load(key, signal);
        try {
          const page = this.cache.textures.get(key);
          if (page && !signal?.aborted) cacheOptions.onBitmap(this, key, page, bitmap);
          return bitmap;
        } catch (error) {
          bitmap.close?.();
          throw error;
        }
      };
    }
    this.textureKeys = new Map();
    this.preparedGroundDecor = [];
    this.#configureBudget();

    this.vertices = new Float32Array(QUAD_FLOATS * 16384);
    this.used = 0;
    this.bound = this.whiteTexture;

    this.drawPool = [];
    this.groundCache = null;
    this.stream = new ViewStream(cacheOptions.warmAsset);
    this.actorSurfaceTextures = new Map();
    this.spareSurfaces = [];
    const sheet=prepared?.sheet;
    this.labelSurface = sheet?.labelSurface ?? createCanvas2D(512, 512);
    this.labelEntries = sheet?.labelEntries ?? new Map();
    this.labelShelfX = sheet?.labelShelfX ?? 2;
    this.labelShelfY = sheet?.labelShelfY ?? 2;
    this.labelShelfH = sheet?.labelShelfH ?? 0;
    this.#uploadLabels();

    if (prepared) {
      // A clipped quad primes the actual blend, layout and sampler bindings.
      gl.uniform4f(this.viewUniform, 0,0,1,1);
      this.quadSolid(-8,-8,1,1,0,0,0,0);
      this.flush();
      this.drawCalls = 0;
    }
    this.refreshSceneGeometry(geometry);
    this.#ingestSceneCatalogs(scene, null, geometry);

    if (scene.mode === 'battle' && scene.player) {
      for (const url of new Set(Object.values(scene.player).map(c => c?.texture).filter(Boolean))) {
        this.texture(url, true);
      }
    }
    canvas.addEventListener?.('webglcontextlost',event=>{
      event.preventDefault();
      if (this.contextLost) return;
      this.contextLost=true;
      this.pauseMeasurements();
      if (!this.incoming?.renderer) this.#retireArrival();
      this.deferredCatalog=this.groundCache=null;
      this.cache.retirePending();
      for (const key of this.cache.textures.keys()) this.cache.discard(key);
      this.actorSurfaceTextures.clear();
      this.outlinePass = null;
      this.drawnSceneryCount = 0;
      this.spareSurfaces.length=0;
      this.cache.surfaceBytes=0;
      this.palettes.clear();
      this.used=this.images.length=0;
      this.batchPalette=null;
      this.drawPool.length=0;
      if (this.activeItems) this.activeItems.length=0;
      if (this.drawRuns) this.drawRuns.length=0;
      this.cacheOptions.onContextLost?.(this);
    });
    canvas.addEventListener?.('webglcontextrestored',()=>this.#restoreSprites());
    this.worldLost=event=>{
      event.preventDefault();
      const world=this.worldRenderer;
      if (world?.canvas!==event.target) return;
      this.setWorldRenderer(null);
      world.onError?.(Error('3D context lost'));
    };
  }

  #initSprites(gl,prepared) {
    if (prepared && prepared.gl !== gl) throw Error('Different WebGL context');
    const program = this.program = prepared?.program ?? linked(gl,spriteProgram(gl,this.hooks));
    gl.useProgram(program);
    this.supportsActorOutline = !!this.hooks.actorOutlines;
    this.viewUniform = gl.getUniformLocation(program, 'uView');
    this.images = [];
    this.batchLimit = gl.activeTexture ? IMAGE_UNITS.length : 1;
    IMAGE_UNITS.forEach((unit,i) => gl.uniform1i(gl.getUniformLocation(program, 'uImage['+i+']'), unit));
    const palLoc = gl.getUniformLocation(program, 'uPalette');
    if (palLoc) gl.uniform1i(palLoc, 1);

    this.buffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, this.buffer);
    const strideBytes = VERTEX_FLOATS * 4;
    for (const [name, size, offset] of [
      ['aPosition', 2, 0],
      ['aUv', 2, 8],
      ['aColor', 4, 16],
      ['aPalette', 1, 32],
    ]) {
      const at = gl.getAttribLocation(program, name);
      gl.enableVertexAttribArray(at);
      gl.vertexAttribPointer(at, size, gl.FLOAT, false, strideBytes, offset);
    }
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
    gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, false);

    // Single built-in 1x1 pure-white pixel slot + baked 5x7 crisp glyph sheet + default 256x1 LUT!
    this.whiteTexture = this.upload(new Uint8Array([255, 255, 255, 255]), 1, 1, 'rgba');
    this.glyphTexture = this.upload(BAKED_GLYPHS.pixels, BAKED_GLYPHS.width, BAKED_GLYPHS.height, 'rgba');

    const identityLut = new Uint8Array(256 * 4);
    for (let i = 1; i < 256; i++) {
      identityLut[i * 4] = i;
      identityLut[i * 4 + 1] = i;
      identityLut[i * 4 + 2] = i;
      identityLut[i * 4 + 3] = 255;
    }
    this.palettes = new Map();
    this.defaultPalette = this.registerPaletteLut('default', identityLut, 1);
    this.boundPalette = null;

    // Color descriptors use MODE_SOLID + vertex `aColor` (zero extra textures, zero batch breaks!).
    this.colors = new Map();
    for (const [name, rgba] of [
      ['blocked', [235, 70, 60, 90]],
      ['goal', [255, 221, 133, 255]],
      ['shadow', [0, 0, 0, 80]],
      ['authority', [87, 205, 255, 230]],
      ['gold', [255, 212, 74, 245]],
      ['goldCore', [255, 248, 196, 255]],
      ['loot', [126, 226, 255, 240]],
      ['lootProtected', [255, 168, 92, 220]],
      ['hpBack', [28, 20, 20, 205]],
      ['hpFill', [109, 191, 110, 240]],
      ['hpOwner', [92, 214, 128, 245]],
      ['shieldAbsorb', [106, 217, 255, 215]],
      ['shieldMana', [146, 132, 255, 215]],
      ['shieldReflect', [255, 202, 88, 220]],
      ['selectRing', [255, 240, 120, 225]],
    ]) {
      this.colors.set(name, {
        solid: true,
        texture: this.whiteTexture.texture,
        width: 1,
        height: 1,
        r: rgba[0] / 255,
        g: rgba[1] / 255,
        b: rgba[2] / 255,
        a: rgba[3] / 255,
      });
    }
  }

  #uploadLabels() {
    this.labelTexture = this.labelSurface ? this.upload(this.labelEntries.size
      ? new Uint8Array(this.labelSurface.ctx.getImageData(0,0,512,512).data.buffer)
      : new Uint8Array(512 * 512 * 4), 512, 512, 'rgba') : null;
  }

  #restoreSprites() {
    if (!this.contextLost) return;
    this.contextLost=false;
    try {
      this.#initSprites(this.gl);
      this.bound=this.whiteTexture;
      this.#uploadLabels();
      // The map may have changed while suspended. Keep the current camera,
      // animation clocks and spatial index. Refill textures under budget.
      this.cache.beginFrame(this.frame,this.scene.player);
      this.#ingestSceneCatalogs(this.scene,null);
      this.pauseMeasurements();
    } catch (error) {
      this.contextLost=true;
      if (this.cacheOptions.onContextError) this.cacheOptions.onContextError(error);
      else console.error(error);
      return;
    }
    // Direct uploads are owned by the host. Do not retain a second copy.
    this.cacheOptions.onContextRestored?.(this);
  }

  #configureBudget() {
    const opts = this.cacheOptions, scene = this.scene;
    this.adaptiveQuality = opts.adaptiveQuality ?? scene.adaptiveQuality ?? true;
    const memory = opts.deviceMemory ?? globalThis.navigator?.deviceMemory;
    // Device memory is optional. A tablet may have a desktop-sized viewport
    // and a mouse attached. Do not infer its memory from the screen size.
    const unknown = this.adaptiveQuality && !(Number.isFinite(memory) && memory > 0);
    const compact = this.adaptiveQuality && (unknown
      ? globalThis.navigator?.maxTouchPoints > 0 || !!globalThis.matchMedia?.('(pointer: coarse)').matches
      : memory <= 4);
    const mib = 1024 * 1024;
    this.setTextureBudget(opts.maxBytes ?? scene.maxTextureBytes ?? (compact ? 64 : unknown ? 128 : 192) * mib,
      opts.targetBytes ?? scene.targetTextureBytes);
    this.baseUpload = opts.maxUploadBytesPerFrame ?? scene.maxUploadBytesPerFrame ?? (compact ? 4 : 8) * mib;
    this.baseConcurrency = opts.maxConcurrent ?? (compact ? 2 : 4);
    this.#applyLevel(this.adaptiveQuality ? this.frameBudget.level : 0);
  }

  get cpuLimited() {
    return this.adaptiveQuality && this.resourceBudget.cpuLimited;
  }

  get resourcePressure() {
    return this.appliedPressure ?? (this.tuning === 'assets' || this.tuning === 'memory' ? this.tuning : null);
  }

  #applyLevel(level) {
    this.qualityLevel = level;
    const mode = this.tuning = this.adaptiveQuality ? this.health.strategy : 'fixed';
    const pixels = this.pixelLevel = this.adaptiveQuality ? this.frameBudget.pixelLevel : 0;
    this.appliedPressure = this.adaptiveQuality ? this.health.resourcePressure : null;
    const loading = this.resourcePressure ? Math.max(level,1) : mode === 'gpu' ? Math.min(1,level) : level;
    this.renderScale = [1, 0.85, 0.7][pixels];
    this.cache.setUploadBudget(this.baseUpload / (1 << loading));
    this.cache.maxConcurrent = Math.max(1, Math.floor(this.baseConcurrency / (1 << loading)));
  }

  #resize(target) {
    const w = Math.max(1, Math.round(this.width * this.renderScale * (this.gameResolution ?? 1)));
    const h = Math.max(1, Math.round(this.height * this.renderScale * (this.gameResolution ?? 1)));
    if (target.width === w && target.height === h) return;
    if (target.width !== w) target.width = w;
    if (target.height !== h) target.height = h;
    // A canvas without independent CSS sizing follows its backing store.
    // Reject that resize once instead of recursively shrinking the input area.
    if (target === this.canvas && this.renderScale < 1 &&
        (target.clientWidth !== this.width || target.clientHeight !== this.height)) {
      target.width = this.width;
      target.height = this.height;
      this.renderScale = 1;
    }
  }

  // Keep the host's input surface and the 3D depth buffer independent.
  setWorldRenderer(renderer) {
    if (renderer !== this.worldRenderer) {
      this.#retireArrival();
      this.#resetRenderer(renderer);
    }
  }

  // A candidate owns separate chunk jobs. Only a matching scene and
  // adapter can adopt them, even when the next map reuses the same keys.
  primeScene(geometry,{landing,signal,keepWorldRenderer=false,compact=false,task}={}) {
    signal?.throwIfAborted();
    this.#retireArrival();
    const renderer=keepWorldRenderer ? this.worldRenderer : null;
    const plan=arrivalPlan(geometry,{width:this.canvas.clientWidth,height:this.canvas.clientHeight,
      zoom:this.zoom,camera:renderer ? renderer.camera ?? {} : null,landing});
    if (this.hidden) return plan;
    const incoming=this.incoming={geometry,renderer,plan,signal};
    if (!renderer && task?.remaining && task.charge && !task.promoted && geometry.scene.prefetchAhead!==false &&
        (this.pinnedReader || Array.from(plan.paths).some(path=>geometry.scene.rawTextures?.[path]?.immutable))) {
      incoming.task=task;
      incoming.compact=compact;
    }
    incoming.abort=()=>{ if (this.incoming===incoming) this.#retireArrival(); };
    signal?.addEventListener('abort',incoming.abort,{once:true});
    incoming.timer=setTimeout(incoming.abort,10000);
    incoming.timer.unref?.();
    if (renderer?.previewChunk && renderer.loadChunk && plan.keys.length) {
      incoming.chunkTask=task;
      const parallel=!compact && this.cache.maxConcurrent>=2 && !this.cache.gpuBusy &&
        !this.health.networkBusy && !this.resourcePressure && this.resourceBudget.landingMode!=='gpu' &&
        (task?.budget?.sliceMs ?? task?.remaining?.())>=2;
      const cache=incoming.cache=new SceneResidency({
        load:async(key,job)=>{
          // A second read can overlap IO, but must earn CPU time just
          // like the first. A suspended preview can also be adopted.
          if (task && !task.promoted && !(task.remaining?.()>0)) await task.wait(job);
          job.throwIfAborted();
          const start=performance.now();
          try { return renderer.previewChunk(geometry.scene,key,job); }
          finally { if (task && !task.promoted) task.charge(performance.now()-start); }
        },
        release:value=>renderer.releaseChunk?.(value),
        capacity:renderer.chunkCapacity ?? 32,concurrency:parallel ? 2 : 1,
      });
      const limit=compact ? 1 : Math.max(1,Math.min(8,renderer.previewCapacity ?? 4));
      cache.update(plan.keys.slice(0,Math.min(cache.capacity,limit)));
    }
    // A ready redirect can arrive before the next animation callback.
    if (incoming.task) this.#prepareTextures();
    return plan;
  }

  #retireArrival(geometry,renderer) {
    const item=this.incoming;
    if (!item) return;
    this.incoming=null;
    clearTimeout(item.timer);
    item.signal?.removeEventListener('abort',item.abort);
    if (geometry && item.geometry===geometry && item.renderer===renderer) return item;
    item.textures?.dispose();
    item.image?.bitmap.close();
    item.cache?.dispose();
  }

  #resetRenderer(renderer, staged) {
    if (renderer && (!renderer.canvas || renderer.canvas === this.canvas ||
        typeof renderer.render !== 'function')) throw new TypeError('Expected a separate world canvas and render()');
    const settings = renderer?.loadChunk ? {
      load: (key,signal) => {
        // Only measure dispatch. Decoding later on the main thread still
        // contributes to observed frame pressure.
        nextChunks.quickStart=false;
        const start=this.resourceBudget.clock();
        try {
          const job=renderer.loadChunk(key,signal);
          nextChunks.quickStart=job instanceof Promise && this.resourceBudget.clock()-start<.75;
          return job;
        } finally {
          if (!nextChunks.quickStart && nextChunks.overlap) nextChunks.concurrency=1;
        }
      },
      release: value => renderer.releaseChunk?.(value),
      onError: (key,error) => renderer.onChunkError?.(key,error),
      capacity: renderer.chunkCapacity ?? 32,
      retries: renderer.chunkRetries ?? 3,
      concurrency: Math.min(this.cache.maxConcurrent,2),
    } : null;
    const nextChunks = staged ?? (settings && new SceneResidency(settings));
    if (staged) {
      // A failed speculative read is retried immediately as real demand.
      staged.failed.clear();
      staged.backoff.clear();
      staged.retries=Math.min(3,Math.max(0,settings.retries|0));
      staged.load=settings.load;
      staged.onError=settings.onError;
      staged.concurrency=settings.concurrency;
    }
    this.stream.reset();
    this.chunkCache?.dispose();
    if (nextChunks && renderer.fallbackChunk)
      nextChunks.fallback=key=>renderer.fallbackChunk(this.scene,key);
    this.chunkCache = nextChunks;
    this.firstChunks = true;
    const previous = this.worldRenderer;
    this.worldRenderer = renderer;
    this.pauseMeasurements();
    this.actorBudget.actors.clear();
    this.ground = null;
    this.groundDirection = undefined;
    this.#applyLevel(this.qualityLevel);
    this.lastDrawNow = null;
    if (previous && previous !== renderer) {
      previous.canvas.removeEventListener?.('webglcontextlost',this.worldLost);
      previous.canvas.hidden = true;
      if (previous.canvas.style) previous.canvas.style.visibility = 'hidden';
      try { previous.dispose?.(); }
      catch (error) { console.error(error); }
    }
    if (renderer) {
      this.cache.retirePending();
      this.#clearActorSurfaceTextures();
      this.cache.trimCold(this.cache.maxBytes/4);
      renderer.canvas.addEventListener?.('webglcontextlost',this.worldLost);
      renderer.canvas.hidden = false;
      if (renderer.canvas.style) {
        renderer.canvas.style.pointerEvents = 'none';
        renderer.canvas.style.visibility = 'visible';
      }
    }
  }

  #drawWorld(position, now, options) {
    const renderer = this.worldRenderer, zoom = this.effectiveZoom;
    try {
      const settings = { ...renderer.camera, width: this.width, height: this.height,
        x: this.camera.x, y: this.camera.y, zoom, ownerX: position.x, ownerY: position.y };
      if (!this.ground) {
        this.ground = new GroundView(settings);
        this.groundDirection = this.ground.groundDirection.bind(this.ground);
      } else this.ground.update(settings);
      this.effectiveZoom = this.ground.effectiveZoom;
      this.left = this.ground.bounds.left;
      this.top = this.ground.bounds.top;
      this.#resize(renderer.canvas);
      const chunks = this.#visibleChunks(this.ground.bounds,now);
      const actorDetails = this.actorBudget.update(this,position,now,options);
      options = combatDisplay(this,options,position,now,actorDetails);
      const counts = renderer.render({ground: this.ground, scene: this.scene, position, now, options, chunks, actorDetails,
        qualityLevel: this.qualityLevel, renderScale: this.renderScale});
      this.#streamAhead(position,now,options,this.ground.bounds);
      if (renderer.intersect) {
        const ids = this.visibleIds ??= new Set();
        ids.clear();
        for (const actor of options.remotes ?? []) ids.add(actor.id);
      }
      const cut=this.transition.record;
      if (chunks && cut && !cut.frames) {
        cut.visibleChunks=chunks.wanted.size;
        cut.readyChunks=0;
        for (const key of chunks.wanted) if (chunks.cache.has(key)) cut.readyChunks++;
        cut.fallbackChunks=0;
        if (chunks.proxies) for (const value of chunks.proxies.values()) if (value!=null) cut.fallbackChunks++;
      }
      this.drawCalls = counts?.drawCalls ?? 0;
      this.triangles = counts?.triangles ?? 0;
      this.culledCount = counts?.culledCount ?? 0;
      return true;
    } catch (error) {
      this.setWorldRenderer(null);
      this.effectiveZoom = zoom;
      if (renderer.onError) renderer.onError(error);
      else console.error(error);
      return false;
    }
  }

  switchScene(scene, {geometry, keepWorldRenderer = false} = {}) {
    if (geometry && geometry.scene !== scene) throw Error('Different prepared scene');
    const start=performance.now();
    const mode=this.redirect?.expires>=start ? this.redirect.mode : this.resourceBudget.landingMode;
    this.deferredCatalog=null;
    const incoming=this.#retireArrival(geometry,keepWorldRenderer ? this.worldRenderer : null);
    if (incoming?.chunkTask && !incoming.chunkTask.promoted) incoming.chunkTask.promote?.();
    if (keepWorldRenderer && this.worldRenderer) this.#resetRenderer(this.worldRenderer,incoming?.cache);
    else this.setWorldRenderer(null);
    this.pauseMeasurements();
    const previousRaw = this.scene.rawTextures;
    // Only transfer in-flight images with a stable source. A release reader
    // stays pinned for this view's lifetime. Custom decoders may change maps.
    const arrival=!this.worldRenderer && geometry ? incoming?.plan ?? arrivalPlan(geometry,{
      width:this.canvas.clientWidth,height:this.canvas.clientHeight,zoom:this.zoom}) : null;
    this.cache.retirePending(url=>{
      if (this.worldRenderer) return false;
      const raw=scene.rawTextures?.[url];
      const visible=arrival?.paths.has(url);
      if (raw || previousRaw?.[url]) return (visible || raw?.pinned) && raw?.immutable && raw===previousRaw?.[url];
      return this.pinnedReader && visible;
    });
    for (const key of Object.keys(previousRaw ?? {})) {
      if (!Object.hasOwn(scene.rawTextures ?? {}, key)) this.cache.discard(key);
    }
    for (const key of Object.keys(this.scene.palettes ?? {})) {
      const palette = this.palettes.get(key);
      if (palette && palette !== this.defaultPalette) {
        this.gl.deleteTexture(palette.texture);
        this.palettes.delete(key);
      }
    }
    this.palettes.set('default', this.defaultPalette);
    this.boundPalette = null;
    this.scene = scene;
    this.camera = { ...(scene.spawn ?? { x: 0, y: 0 }) };
    this.cameraFollow.reset();
    this.lastDrawNow = null;
    this.hitFlashes.clear();
    this.animation = new MotionAnimation();
    this.remoteAnimation.clear();
    // Reuse a bounded batch of records without retaining any previous
    // map, avatar, texture, tint or overlay references.
    this.drawPool.length=this.worldRenderer ? 0 : Math.min(this.drawPool.length,1024);
    for (const item of this.drawPool) {
      item.frame=item.surfaceTex=item.foot=item.ringFoot=null;
      item.paletteId=item.tint=item.drop=null;
      item.outline=item.outlineTexture=item.customDraw=null;
    }
    this.bound = this.whiteTexture;
    if (this.activeItems) this.activeItems.length = 0;
    if (this.drawRuns) this.drawRuns.length = 0;
    this.actorBudget.actors.clear();
    this.groundCache = null;
    this.#clearActorSurfaceTextures();
    this.#configureBudget();
    this.trimAfterCut=this.adaptiveQuality && this.cache.maxBytes<=64*1024*1024;
    this.cache.beginFrame(this.frame, scene.player);
    this.refreshSceneGeometry(geometry);
    if (!this.worldRenderer && mode!=='immediate') this.deferredCatalog=[];
    try {
      this.#ingestSceneCatalogs(scene, previousRaw, geometry, incoming, arrival);
    } finally {
      incoming?.textures?.dispose();
      incoming?.image?.bitmap.close();
    }
    if (!this.worldRenderer) {
      for (const clip of Object.values(scene.player ?? {})) {
        if (!clip?.texture) continue;
        if (this.deferredCatalog && clip!==scene.player.idle && !arrival?.paths.has(clip.texture))
          this.deferredCatalog.push(clip.texture);
        else this.texture(clip.texture,true);
      }
    }
    const gl=this.worldRenderer ? this.worldRenderer.timingContext : this.gl;
    const record=this.health.transition=this.transition.start(gl,start,performance.now());
    record.mode=mode;
    record.preparedChunks=incoming?.cache?.cache.size ?? 0;
    record.preparedTextures=incoming?.adopted ?? 0;
    record.remainingTextures=record.deferredTextures=this.deferredCatalog?.length ?? 0;
    this.catalogIndex=0;
    if (!record.deferredTextures) this.deferredCatalog=null;
  }

  triggerHitFlash(actorId, nowMs = performance.now(), baseOpacity = 1) {
    return this.hitFlashes.trigger(actorId, nowMs, baseOpacity);
  }

  #ingestSceneCatalogs(scene, previousRaw, geometry, incoming, plan) {
    if (this.contextLost) return;
    if (scene?.palettes && typeof scene.palettes === 'object') {
      for (const [id, spec] of Object.entries(scene.palettes)) {
        const bytes = spec instanceof Uint8Array ? spec : spec?.bytes;
        if (bytes instanceof Uint8Array) {
          this.registerPaletteLut(id, bytes, spec?.rows ?? Math.max(1, Math.floor(bytes.length / 1024)));
        }
      }
    }
    if (scene?.rawTextures && typeof scene.rawTextures === 'object') {
      for (const [key, spec] of Object.entries(scene.rawTextures)) {
        if (!spec?.immutable || spec !== previousRaw?.[key]) this.cache.discard(key);
      }
    }
    if (this.worldRenderer) return;
    if (incoming?.textures) incoming.adopted=incoming.textures.adopt(scene,incoming);
    if (geometry) {
      const arrival = plan ?? arrivalPlan(geometry, {width:this.canvas.clientWidth,
        height:this.canvas.clientHeight,zoom:this.zoom});
      for (const path of arrival.paths) {
        if (incoming?.image?.path===path && !scene.rawTextures?.[path]) {
          const {bitmap}=incoming.image;
          incoming.image=null;
          this.cache.request(path,true,null,true,bitmap);
        } else this.texture(path,true,true);
      }
    }
    if (scene?.rawTextures && typeof scene.rawTextures === 'object') {
      for (const [key,spec] of Object.entries(scene.rawTextures)) {
        if (spec?.pinned && spec.bytes instanceof Uint8Array && spec.width > 0 && spec.height > 0) {
          if (this.deferredCatalog && !plan?.paths.has(key)) this.deferredCatalog.push(key);
          else this.texture(key,true);
        }
      }
    }
  }

  // Rebuild after replacing static placements in a live scene.
  refreshSceneGeometry(geometry = finish(sceneSteps(this.scene))) {
    if (geometry.scene !== this.scene) throw Error('Different prepared scene');
    this.stream.reset();
    this.groundCache = null;
    this.cameraBounds = geometry.cameraBounds;
    this.decorGrid = geometry.decorGrid;
    this.#prepareSceneDecor(this.scene);
    this.groundGrid = geometry.groundGrid;
    this.chunkGrid = geometry.chunkGrid;
    this.firstChunks = true;
  }

  #visibleChunks(box,now) {
    const cache = this.chunkCache;
    if (!cache) return null;
    // A CPU downshift can serialize the entire visible set behind one
    // outstanding async read. Overlap only cheap foreground starts within
    // the host's original limit. Never raise a preview or texture budget.
    cache.overlap=this.adaptiveQuality && this.qualityLevel>0 && !this.pixelLevel &&
      this.cache.maxConcurrent===1 && this.baseConcurrency>=2 && cache.capacity>=2 &&
      cache.quickStart && cache.jobs.size>0 && !cache.backoff.size &&
      !this.cache.gpuBusy && !this.cache.loading && !this.cache.queuedCount &&
      !this.resourcePressure && !this.health.networkBusy && !this.health.issues.includes('gpu');
    cache.concurrency = cache.overlap ? 2 : Math.min(this.cache.maxConcurrent,2);
    const keys = [], order = this.firstChunks ? [] : null;
    for (const part of this.chunkGrid.query(box.left,box.top,box.right,box.bottom)) {
      if (!part?.key || !overlaps(part,box)) continue;
      keys.push(part.key);
      if (order) order.push({key:part.key,distance:(part.x+part.w/2-this.camera.x)**2+
        (part.y+part.h/2-this.camera.y)**2});
    }
    this.firstChunks = false;
    cache.update(keys,now,order?.sort((a,b)=>a.distance-b.distance).map(item=>item.key));
    return cache;
  }

  #streamAhead(position, now, options, box) {
    if (!this.stream.warm) return;
    const pause = this.adaptiveQuality && (this.health.networkBusy || this.resourcePressure);
    const enabled = !pause && !this.cache.gpuBusy && this.resourceBudget.sliceMs>0 && !this.chunkCache?.jobs.size && this.scene.prefetchAhead !== false && options.continuous !== false &&
      this.qualityLevel < 2 && !this.cache.queuedCount && !this.cache.loading;
    const ahead = this.stream.predict(position,now,box,options.epoch,enabled);
    if (!ahead) return;
    let best = Infinity, path;
    const consider = (rect,url) => {
      if (!url || this.stream.recent.get(url) > now || this.scene.rawTextures?.[url] ||
          this.cache.textures.has(url) || !overlaps(rect,ahead) || overlaps(rect,box)) return;
      const dx = Math.max(0,box.left-rect.x-rect.w,rect.x-box.right);
      const dy = Math.max(0,box.top-rect.y-rect.h,rect.y-box.bottom);
      const dist = dx*dx + dy*dy;
      if (dist < best) {
        path = url;
        best = dist;
      }
    };
    const query = grid => grid.query(ahead.left,ahead.top,ahead.right,ahead.bottom,true);
    if (this.worldRenderer) {
      for (const part of query(this.chunkGrid)) {
        if (!part || this.chunkCache?.get(part.key) !== undefined) continue;
        for (const url of part.assets ?? []) consider(part,url);
      }
    } else {
      for (const sheet of query(this.groundGrid)) consider(sheet,sheet?.texture);
      for (const entry of query(this.decorGrid)) {
        if (entry.decor.dynamic) continue;
        const frame = entry.staticFrame ?? entry.frames[Math.floor(now/entry.decor.frameMs)%entry.frames.length];
        consider(entry.box,frame.texture);
      }
      // Small tiles already use a regular grid. Sample the leading edge only.
      if (!this.groundGrid.items.length && this.scene.tileIds?.length) {
        const {navigation,gridWidth,gridHeight,tiles,tileIds} = this.scene;
        const cw = navigation.columnWidth, rh = navigation.rowHeight;
        const x0 = Math.max(0,Math.floor(ahead.left/cw)), x1 = Math.min(gridWidth,Math.ceil(ahead.right/cw));
        const y0 = Math.max(0,Math.floor(ahead.top/rh)), y1 = Math.min(gridHeight,Math.ceil(ahead.bottom/rh));
        if ((x1-x0)*(y1-y0) <= 16384) {
          for (let y=y0;y<y1;y++) for (let x=x0;x<x1;x++) {
            if (x*cw >= box.left && x*cw < box.right && y*rh >= box.top && y*rh < box.bottom) continue;
            const f = tiles?.[tileIds[y*gridWidth+x]];
            if (f) consider({x:x*cw,y:y*rh,w:cw,h:rh},f.texture);
          }
        }
      }
    }
    this.stream.start(ahead,path,now);
  }

  #prepareSceneDecor(scene) {
    this.sceneryRequest?.abort();
    this.drawnStalls?.clear();
    this.drawnSceneryCount = 0;
    this.preparedGroundDecor.length = 0;
    this.textureKeys.clear();
    const {groundDecor, loadDecorFrames} = this.hooks;
    this.groundItems = null;
    if (!scene.decorAssets) return;
    if (groundDecor) {
      // Preserve lazy foreground geometry. Only ground entries need a second list.
      this.groundItems = new WeakSet();
      for (const original of scene.decor ?? []) {
        const frames = scene.decorAssets[original.asset];
        if (!frames?.length) continue;
        const layer = groundDecor(scene, original, frames, this.textureKeys);
        if (layer == null) continue;
        this.groundItems.add(original);
        if (layer === false) continue;
        const decor = layer.decor ?? original;
        const isStatic = decor.frameIndex != null || !(decor.frameMs > 0 && frames.length > 1);
        this.preparedGroundDecor.push({decor, groundDepth:layer.depth, frames, isStatic,
          staticFrame:isStatic ? frames[decor.frameIndex ?? 0] : null});
      }
      this.preparedGroundDecor.sort((a,b) => a.groundDepth - b.groundDepth);
    }
    if (loadDecorFrames) {
      const request = this.sceneryRequest = new AbortController();
      this.#loadDecorFrames(scene, request.signal);
    }
  }

  async #loadDecorFrames(scene, signal) {
    try {
      const resolve = await this.hooks.loadDecorFrames(scene, signal);
      if (!resolve || signal.aborted || this.scene !== scene) return;
      const resolved = new Map();
      for (const entry of this.preparedDecor) {
        const key = entry.decor.asset;
        if (!resolved.has(key)) resolved.set(key, resolve(key, entry.frames));
        entry.hdFrames = resolved.get(key);
      }
    } catch (error) {
      if (!signal.aborted) {
        if (this.hooks.onDecorError) this.hooks.onDecorError(scene, error);
        else console.warn('Cannot load scenery frames', error);
      }
    }
  }

  get preparedDecor() { return this.decorGrid.all(); }

  get textures() {
    return this.cache.textures;
  }

  get textureBytes() {
    return this.cache.residentBytes + (this.incoming?.textures?.bytes ?? 0);
  }

  memorySnapshot() {
    const c=this.cache;
    return {limit:c.maxBytes, target:c.targetBytes, resident:this.textureBytes,
      sheets:c.textureBytes, partial:c.partialBytes, actors:c.surfaceBytes,
      actorCount:this.actorSurfaceTextures.size, spares:this.spareSurfaces.length,
      staged:this.incoming?.textures?.bytes ?? 0,
      waiting:c.readyBytes, hidden:this.hidden, chunks:this.chunkCache?.cache.size ?? 0};
  }

  get loading() {
    return this.cache.loading;
  }

  get queue() {
    return this.cache.queue;
  }

  get failures() {
    return this.cache.failures;
  }

  get evictions() {
    return this.cache.evictions;
  }

  get evictedBytes() {
    return this.cache.evictedBytes;
  }

  setTextureBudget(maxBytes, targetBytes = null) {
    this.cache.setBudget(maxBytes, targetBytes);
    this.cache.evictIfNeeded();
  }

  #newTexture(format) {
    const gl = this.gl;
    const texture = gl.createTexture();
    gl.activeTexture?.(gl.TEXTURE0 ?? 0x84c0);
    gl.bindTexture(gl.TEXTURE_2D, texture);
    const filter = format === 'rgba-linear' ? gl.LINEAR : gl.NEAREST;
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    return texture;
  }

  // An incomplete immutable allocation belongs only to the queue entry.
  // Restore pixel-store state before drawing or switching priority.
  #uploadRows(entry, y, rows) {
    const started = performance.now();
    const gl = this.gl, {bitmap, raw, estimatedBytes:bytes} = entry;
    const {width, height} = bitmap;
    const format = raw ? bitmap.format : 'rgba';
    const red = format === 'indexed8';
    const indexedSemantic = format === 'indexed-v1' || format === 'indexed-rgba';
    if (!entry.partial) {
      if (raw && (!(bitmap.bytes instanceof Uint8Array) || bitmap.bytes.byteLength < bytes)) {
        throw Error('Invalid raw texture length');
      }
      entry.partial = this.#newTexture(format);
      gl.texStorage2D(gl.TEXTURE_2D,1,red ? gl.R8 : gl.RGBA8,width,height);
    } else {
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D,entry.partial);
    }
    const stride = bytes / height;
    try {
      if (red) gl.pixelStorei(gl.UNPACK_ALIGNMENT,1);
      if (!raw) gl.pixelStorei(gl.UNPACK_SKIP_ROWS,y);
      gl.texSubImage2D(gl.TEXTURE_2D,0,0,y,width,rows,red ? gl.RED : gl.RGBA,gl.UNSIGNED_BYTE,
        raw ? bitmap.bytes.subarray(y*stride,(y+rows)*stride) : bitmap);
    } finally {
      if (red) gl.pixelStorei(gl.UNPACK_ALIGNMENT,4);
      if (!raw) gl.pixelStorei(gl.UNPACK_SKIP_ROWS,0);
    }
    this.#recordUpload(started,rows*stride);
    return {texture:entry.partial,width,height,bytes,indexed:red || indexedSemantic,indexedSemantic};
  }

  // Upload RGBA, actor-rgba, semantic RGBA8 or single channel R8 in one call.
  upload(image, width, height, format = 'rgba') {
    const started = performance.now();
    const gl = this.gl;
    const indexedR8 = format === 'indexed8';
    const indexedSemantic = format === 'indexed-v1' || format === 'indexed-rgba';
    const indexed = indexedR8 || indexedSemantic;
    const bytes = width * height * (indexedR8 ? 1 : 4);
    if (indexedR8 && (!(image instanceof Uint8Array) || image.byteLength < bytes)) {
      throw Error('indexed8 texture requires width*height Uint8Array');
    }
    if (image instanceof Uint8Array && image.byteLength < bytes) {
      throw Error(`${format} texture requires width*height*4 Uint8Array`);
    }
    const texture = this.#newTexture(format);
    try {
      if (indexedR8) {
        const unpackAlign = gl.UNPACK_ALIGNMENT ?? 0x0cf5;
        gl.pixelStorei(unpackAlign, 1);
        try {
          gl.texImage2D(gl.TEXTURE_2D,0,gl.R8 ?? 0x8229,width,height,0,
            gl.RED ?? 0x1903,gl.UNSIGNED_BYTE,image.subarray(0,bytes));
        } finally {
          gl.pixelStorei(unpackAlign, 4);
        }
      } else if (image instanceof Uint8Array) {
        gl.texImage2D(gl.TEXTURE_2D,0,gl.RGBA,width,height,0,gl.RGBA,
          gl.UNSIGNED_BYTE,image.subarray(0,bytes));
      } else {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, image);
      }
      this.#recordUpload(started, bytes);
      return { texture, width, height, bytes, indexed, indexedSemantic };
    } catch (error) {
      gl.deleteTexture?.(texture);
      throw error;
    }
  }

  #recordUpload(started, bytes) {
    const durationMs = performance.now() - started;
    this.uploadMs += durationMs;
    this.uploaded += bytes;
    this.onUpload?.({
      type: 'texture',
      durationMs,
      bytes,
    });
  }

  // Register raw `actor-rgba` or `indexed8` sprite sheet directly without ImageBitmap decode overhead.
  registerRawTexture(url, pixels, width, height, format = 'actor-rgba', pinned = true) {
    if (this.contextLost) return null;
    const uploaded = this.upload(pixels, width, height, format);
    return this.cache.registerUploaded(url, uploaded, pinned);
  }

  // Register a `256 × rows` RGBA Palette LUT (`1024 * rows` bytes) for 8-bit indexed sprites & 4-part dyeing.
  registerPaletteLut(id, rgbaBytes, rows = 1) {
    if (this.contextLost) return null;
    const h = Math.max(1, rows | 0);
    if (!(rgbaBytes instanceof Uint8Array) || rgbaBytes.byteLength < 256 * h * 4) {
      throw Error('Palette LUT requires 256*rows*4 RGBA Uint8Array');
    }
    const prev = this.palettes.get(id);
    if (prev?.texture && prev !== this.defaultPalette) {
      this.gl.deleteTexture(prev.texture);
    }
    const uploaded = this.upload(rgbaBytes, 256, h, 'rgba');
    const entry = { id, texture: uploaded.texture, width: 256, height: h, rows: h, bytes: uploaded.bytes };
    this.palettes.set(id, entry);
    return entry;
  }

  textureKey(url) {
    return this.textureKeys.get(url) ?? url;
  }

  texture(url, highPriority = false, viewOnly = false) {
    if (this.contextLost) return null;
    const raw = this.scene.rawTextures?.[url];
    return this.cache.request(this.textureKey(url), highPriority,
      raw?.bytes instanceof Uint8Array && raw.width > 0 && raw.height > 0 ? raw : null, viewOnly);
  }

  #imageSlot(texture, palette = null) {
    if (this.used + QUAD_FLOATS > this.vertices.length ||
        (palette && this.batchPalette && this.batchPalette !== palette)) this.flush();
    this.bound = texture;
    let slot = this.images.indexOf(texture);
    if (slot < 0) {
      if (this.images.length === this.batchLimit) this.flush();
      slot = this.images.push(texture)-1;
    }
    if (palette) {
      this.batchPalette = palette;
      this.#bindPaletteForFlush(palette);
    }
    return slot;
  }

  // Test the actual crop and pivot submitted in the last sprite pass.
  // Applications can reject transparent texels without a GPU readback.
  sceneryCoversPoint(x, y, depth, test = this.cacheOptions.testScenery) {
    for (let i = 0; i < this.drawnSceneryCount; i++) {
      const item = this.drawPool[i];
      if (item.depth <= depth || item.alpha <= 0) continue;
      const f = item.frame, u = (x - item.x) / drawWidth(f), v = (y - item.y) / drawHeight(f);
      if (!(u >= 0 && u < 1 && v >= 0 && v < 1)) continue;
      if (!test || test(this, f, u, v, item.paletteId ?? f.paletteId, item.paletteRow ?? f.paletteRow)) return true;
    }
    return false;
  }

  decodeTexture(url, signal) {
    return this.cache.fetchBitmap(this.textureKey(url), signal);
  }

  #ensureCapacity(extraFloats) {
    if (this.used + extraFloats <= this.vertices.length) return;
    this.flush();
    if (extraFloats > this.vertices.length) {
      this.vertices = new Float32Array(Math.max(this.vertices.length * 2, extraFloats));
    }
  }

  #bindPaletteForFlush(paletteEntry) {
    const pal = paletteEntry ?? this.defaultPalette;
    if (!pal || this.boundPalette === pal) return;
    const gl = this.gl;
    if (typeof gl.activeTexture === 'function') {
      gl.activeTexture((gl.TEXTURE0 ?? 0x84c0) + 1);
      gl.bindTexture(gl.TEXTURE_2D, pal.texture);
      gl.activeTexture(gl.TEXTURE0 ?? 0x84c0);
    }
    this.boundPalette = pal;
  }

  flush() {
    if (!this.used) return;
    const gl = this.gl;
    // Texture uploads may have changed the active binding since submission.
    for (let i = this.images.length-1; i >= 0; --i) {
      gl.activeTexture?.((gl.TEXTURE0 ?? 0x84c0)+IMAGE_UNITS[i]);
      gl.bindTexture(gl.TEXTURE_2D, this.images[i].texture);
    }
    this.images.length = 0;
    this.batchPalette = null;
    gl.bindBuffer(gl.ARRAY_BUFFER, this.buffer);
    const uploadStart = this.onUpload ? performance.now() : 0;
    gl.bufferData(gl.ARRAY_BUFFER, this.vertices.subarray(0, this.used), gl.DYNAMIC_DRAW);
    this.onUpload?.({
      type: 'geometry',
      durationMs: performance.now() - uploadStart,
      bytes: this.used * 4,
    });
    gl.drawArrays(gl.TRIANGLES, 0, this.used / VERTEX_FLOATS);
    this.used = 0;
    this.drawCalls++;
  }

  #emitQuad(x0, y0, x1, y1, u0, v0, u1, v1, r, g, b, a, mode) {
    const arr = this.vertices;
    let o = this.used;
    // v0
    arr[o] = x0; arr[o + 1] = y0; arr[o + 2] = u0; arr[o + 3] = v0;
    arr[o + 4] = r; arr[o + 5] = g; arr[o + 6] = b; arr[o + 7] = a; arr[o + 8] = mode;
    // v1
    arr[o + 9] = x1; arr[o + 10] = y0; arr[o + 11] = u1; arr[o + 12] = v0;
    arr[o + 13] = r; arr[o + 14] = g; arr[o + 15] = b; arr[o + 16] = a; arr[o + 17] = mode;
    // v2
    arr[o + 18] = x0; arr[o + 19] = y1; arr[o + 20] = u0; arr[o + 21] = v1;
    arr[o + 22] = r; arr[o + 23] = g; arr[o + 24] = b; arr[o + 25] = a; arr[o + 26] = mode;
    // v3
    arr[o + 27] = x0; arr[o + 28] = y1; arr[o + 29] = u0; arr[o + 30] = v1;
    arr[o + 31] = r; arr[o + 32] = g; arr[o + 33] = b; arr[o + 34] = a; arr[o + 35] = mode;
    // v4
    arr[o + 36] = x1; arr[o + 37] = y0; arr[o + 38] = u1; arr[o + 39] = v0;
    arr[o + 40] = r; arr[o + 41] = g; arr[o + 42] = b; arr[o + 43] = a; arr[o + 44] = mode;
    // v5
    arr[o + 45] = x1; arr[o + 46] = y1; arr[o + 47] = u1; arr[o + 48] = v1;
    arr[o + 49] = r; arr[o + 50] = g; arr[o + 51] = b; arr[o + 52] = a; arr[o + 53] = mode;
    this.used = o + QUAD_FLOATS;
  }

  // Zero-texture-switch solid quad: stays on whatever atlas is currently bound!
  quadSolid(x, y, w, h, r, g, b, a) {
    if (!this.bound) this.bound = this.whiteTexture;
    this.#ensureCapacity(QUAD_FLOATS);
    this.#emitQuad(x, y, x + w, y + h, 0, 0, 1, 1, r, g, b, a, MODE_SOLID);
  }

  // Zero-texture-switch procedural anti-aliased ellipse ring/halo (selection ring, 3-color shield, blast)!
  quadRing(cx, cy, rx, ry, r, g, b, a) {
    if (!this.bound) this.bound = this.whiteTexture;
    this.#ensureCapacity(QUAD_FLOATS);
    this.#emitQuad(cx - rx, cy - ry, cx + rx, cy + ry, -1, -1, 1, 1, r, g, b, a, MODE_RING);
  }

  effectQuad(x0, y0, x1, y1, u0, v0, u1, v1, r, g, b, a) {
    if (!this.hooks.effectFragment) throw Error('Missing effect fragment');
    if (!this.bound) this.bound = this.whiteTexture;
    this.#ensureCapacity(QUAD_FLOATS);
    this.#emitQuad(x0, y0, x1, y1, u0, v0, u1, v1, r, g, b, a, MODE_EFFECT);
  }

  quad(
    texture,
    x,
    y,
    w,
    h,
    u0 = 0,
    v0 = 0,
    u1 = 1,
    v1 = 1,
    alpha = 1,
    r = 1,
    g = 1,
    b = 1,
    paletteEntry = null,
    paletteRow = 0,
  ) {
    if (!texture) return;
    if (texture.solid) {
      this.quadSolid(x, y, w, h, texture.r * r, texture.g * g, texture.b * b, texture.a * alpha);
      return;
    }
    const isIndexed = Boolean(texture.indexed);
    const targetPal = isIndexed ? (paletteEntry ?? this.defaultPalette) : null;
    // Distance masks use sampler zero for texelFetch. Start a new batch only for this effect.
    if (texture.radius) this.flush();
    const slot = this.#imageSlot(texture, targetPal);
    const vRow = isIndexed
      ? (Math.max(0, Math.min(targetPal.rows - 1, paletteRow | 0)) + 0.5) / targetPal.rows
      : 0;
    const mode = texture.radius ? -10-texture.radius : 4 * slot + (isIndexed ? (texture.indexedSemantic ? 2.0 + vRow : vRow) : slot ? 3 : MODE_RGBA);
    this.#emitQuad(x, y, x + w, y + h, u0, v0, u1, v1, r, g, b, alpha, mode);
  }

  sprite(frame, x, y, alpha = 1, highPriority = false, paletteId = null, paletteRow = 0, tint = null) {
    const t = this.texture(frame.texture, highPriority, true);
    if (t) {
      const palId = paletteId ?? frame.paletteId ?? null;
      const pal = palId != null ? (this.palettes.get(palId) ?? this.defaultPalette) : this.defaultPalette;
      const row = paletteId != null ? paletteRow : (frame.paletteRow ?? paletteRow);
      this.quad(
        t,
        x,
        y,
        drawWidth(frame),
        drawHeight(frame),
        frame.x / t.width,
        frame.y / t.height,
        (frame.x + frame.w) / t.width,
        (frame.y + frame.h) / t.height,
        alpha,
        tint ? tint[0] : 1,
        tint ? tint[1] : 1,
        tint ? tint[2] : 1,
        pal,
        row,
      );
      this.drawnSprites++;
    }
  }

  #emitRotatedQuad(ox, oy, lx0, ly0, lx1, ly1, cosA, sinA, u0, v0, u1, v1, r, g, b, a, mode) {
    const x00 = ox + lx0 * cosA - ly0 * sinA;
    const y00 = oy + lx0 * sinA + ly0 * cosA;
    const x10 = ox + lx1 * cosA - ly0 * sinA;
    const y10 = oy + lx1 * sinA + ly0 * cosA;
    const x01 = ox + lx0 * cosA - ly1 * sinA;
    const y01 = oy + lx0 * sinA + ly1 * cosA;
    const x11 = ox + lx1 * cosA - ly1 * sinA;
    const y11 = oy + lx1 * sinA + ly1 * cosA;

    const arr = this.vertices;
    const o = this.used;
    arr[o] = x00; arr[o + 1] = y00; arr[o + 2] = u0; arr[o + 3] = v0;
    arr[o + 4] = r; arr[o + 5] = g; arr[o + 6] = b; arr[o + 7] = a; arr[o + 8] = mode;
    arr[o + 9] = x10; arr[o + 10] = y10; arr[o + 11] = u1; arr[o + 12] = v0;
    arr[o + 13] = r; arr[o + 14] = g; arr[o + 15] = b; arr[o + 16] = a; arr[o + 17] = mode;
    arr[o + 18] = x01; arr[o + 19] = y01; arr[o + 20] = u0; arr[o + 21] = v1;
    arr[o + 22] = r; arr[o + 23] = g; arr[o + 24] = b; arr[o + 25] = a; arr[o + 26] = mode;
    arr[o + 27] = x01; arr[o + 28] = y01; arr[o + 29] = u0; arr[o + 30] = v1;
    arr[o + 31] = r; arr[o + 32] = g; arr[o + 33] = b; arr[o + 34] = a; arr[o + 35] = mode;
    arr[o + 36] = x10; arr[o + 37] = y10; arr[o + 38] = u1; arr[o + 39] = v0;
    arr[o + 40] = r; arr[o + 41] = g; arr[o + 42] = b; arr[o + 43] = a; arr[o + 44] = mode;
    arr[o + 45] = x11; arr[o + 46] = y11; arr[o + 47] = u1; arr[o + 48] = v1;
    arr[o + 49] = r; arr[o + 50] = g; arr[o + 51] = b; arr[o + 52] = a; arr[o + 53] = mode;
    this.used = o + QUAD_FLOATS;
  }

  spriteRotated(frame, ...args) {
    const style = this.hooks.rotatedStyle?.(frame);
    if (!style) return this.#rotated(frame, ...args);
    if (style.additive) {
      this.flush();
      this.gl.blendFunc(this.gl.SRC_ALPHA, this.gl.ONE);
    }
    try {
      const drawn = this.#rotated(frame, ...args);
      if (style.additive) this.flush();
      if (drawn) style.onPresented?.();
      return drawn;
    } finally {
      if (style.additive) this.gl.blendFunc(this.gl.SRC_ALPHA, this.gl.ONE_MINUS_SRC_ALPHA);
    }
  }

  #rotated(
    frame,
    originX,
    originY,
    rotation = 0,
    scale = 1,
    alpha = 1,
    highPriority = true,
    paletteId = null,
    paletteRow = 0,
    tint = null,
  ) {
    const t = this.texture(frame.texture, highPriority, true);
    if (!t) return false;
    const isIndexed = Boolean(t.indexed);
    const palId = paletteId ?? frame.paletteId ?? null;
    const targetPal = isIndexed ? (palId != null ? (this.palettes.get(palId) ?? this.defaultPalette) : this.defaultPalette) : null;
    const slot = this.#imageSlot(t, targetPal);
    const row = paletteId != null ? paletteRow : (frame.paletteRow ?? paletteRow);
    const vRow = isIndexed
      ? (Math.max(0, Math.min(targetPal.rows - 1, row | 0)) + 0.5) / targetPal.rows
      : 0;
    const mode = 4 * slot + (isIndexed ? (t.indexedSemantic ? 2.0 + vRow : vRow) : slot ? 3 : MODE_RGBA);
    const lx0 = (frame.offX ?? 0) * scale;
    const ly0 = (frame.offY ?? 0) * scale;
    const lx1 = lx0 + drawWidth(frame) * scale;
    const ly1 = ly0 + drawHeight(frame) * scale;
    const cosA = rotation ? Math.cos(rotation) : 1;
    const sinA = rotation ? Math.sin(rotation) : 0;
    this.#emitRotatedQuad(
      originX,
      originY,
      lx0,
      ly0,
      lx1,
      ly1,
      cosA,
      sinA,
      frame.x / t.width,
      frame.y / t.height,
      (frame.x + frame.w) / t.width,
      (frame.y + frame.h) / t.height,
      tint ? tint[0] : 1,
      tint ? tint[1] : 1,
      tint ? tint[2] : 1,
      alpha,
      mode,
    );
    this.drawnSprites++;
    return true;
  }

  pickPoint(x, y) {
    const renderer = this.worldRenderer;
    if (!renderer?.intersect) return this.worldPoint(x, y);
    if (!this.ground) return null;
    return this.ground.pickSurface(x, y, renderer.surface, ray => renderer.intersect(ray),
      id => this.visibleIds?.has(id) && (renderer.canInteract?.(id) ?? true));
  }

  worldPoint(x, y, elevation = 0) {
    if (this.ground) return this.ground.worldPoint(x, y, elevation);
    const z = this.effectiveZoom || this.zoom;
    return { x: this.left + x / z, y: this.top + y / z };
  }

  screenPoint(x, y, elevation = 0, out = {}) {
    if (this.ground) return this.ground.screenPoint(x, y, elevation, out);
    const z = this.effectiveZoom || this.zoom;
    out.x = (x - this.left) * z;
    out.y = (y - this.top) * z;
    return out;
  }

  drawGroundDrop(drop, now, serverNowMs = now) {
    if (this.hooks.drawDrop) return this.hooks.drawDrop(this, drop, now, serverNowMs);
    const customFrame =
      this.scene.groundSprites?.[drop.definition] ??
      (drop.definition === 0 ? this.scene.groundSprites?.gold : this.scene.groundSprites?.item);
    this.quad(this.colors.get('shadow'), drop.x - 7, drop.y - 1, 14, 3);
    if (customFrame) {
      if (drop.exclusiveOwner != null && serverNowMs < drop.exclusiveUntilMs) {
        this.quadRing(drop.x, drop.y, 11, 5, 1.0, 0.66, 0.36, 0.85);
      }
      const fw = drawWidth(customFrame);
      const fh = drawHeight(customFrame);
      this.sprite(
        customFrame,
        drop.x + (customFrame.offX ?? -fw / 2),
        drop.y - drop.height + (customFrame.offY ?? -fh),
        1,
        true,
      );
      return;
    }
    const bob = Math.sin(now / 220 + (drop.dropId % 7)) * 1.5;
    const cy = drop.y - drop.height - 6 + bob;
    if (drop.exclusiveOwner != null && serverNowMs < drop.exclusiveUntilMs) {
      this.quad(this.colors.get('lootProtected'), drop.x - 7, drop.y - 2, 14, 1.5);
    }
    if (drop.definition === 0) {
      this.quad(this.colors.get('gold'), drop.x - 5, cy - 4, 10, 8);
      this.quad(this.colors.get('goldCore'), drop.x - 2.5, cy - 2, 5, 4);
    } else {
      this.quad(this.colors.get('loot'), drop.x - 5.5, cy - 5.5, 11, 10);
      this.quad(this.colors.get('goldCore'), drop.x - 3.5, cy - 1.5, 7, 2);
    }
    this.drawnSprites++;
  }

  #allocDrawItem(poolIdx) {
    let item = this.drawPool[poolIdx];
    if (!item) {
      item = {
        kind: 'sprite',
        depth: 0,
        order: 0,
        first: poolIdx,
        end: 0,
        frame: null,
        surfaceTex: null,
        x: 0,
        y: 0,
        w: 0,
        h: 0,
        alpha: 1,
        foot: null,
        ringFoot: null,
        priority: false,
        paletteId: null,
        paletteRow: 0,
        tint: null,
        drop: null,
        shieldKind: -1,
        selectedRing: false,
        isOwner: false,
      };
      this.drawPool.push(item);
    }
    item.entryOwner = false;
    return item;
  }

  #clearActorSurfaceTextures() {
    if (!this.actorSurfaceTextures) return;
    const gl = this.gl;
    if(this.outlinePass){
      gl.deleteFramebuffer(this.outlinePass.fbo);
      gl.deleteProgram(this.outlinePass.program);
      this.outlinePass=null;
    }
    for (const entry of this.actorSurfaceTextures.values()) {
      if (entry?.texture && typeof gl.deleteTexture === 'function') {
        gl.deleteTexture(entry.texture);
      }
    }
    this.actorSurfaceTextures.clear();
    this.#releaseSpares();
    this.cache.surfaceBytes=0;
  }

  #releaseSpares() {
    for (const entry of this.spareSurfaces) {
      this.gl.deleteTexture?.(entry.texture);
      this.cache.surfaceBytes-=entry.bytes;
    }
    this.spareSurfaces.length=0;
  }

  prewarmActorSurface(entityId, surface) {
    return this.#syncActorSurfaceTexture(entityId, surface);
  }

  #syncActorSurfaceTexture(entityId, surface, update = true) {
    const atlas = surface.atlas;
    const canvas = atlas?.canvas ?? surface.canvas;
    const key = atlas?.canvas ?? this.hooks.surfaceKey?.(canvas, entityId) ?? String(entityId ?? '__owner__');
    const gl = this.gl;
    const rev = atlas?.revision ?? surface.revision ?? 0;
    const w = Math.max(1, canvas.width ?? surface.width ?? 1);
    const h = Math.max(1, canvas.height ?? surface.height ?? 1);
    let entry = this.actorSurfaceTextures.get(key);
    // Reuse only retired storage of exactly the same size. A change of
    // owner always replaces the entire image, even at the same revision.
    let spareIndex=-1;
    if (!entry && this.spareSurfaces.length && w===canvas.width && h===canvas.height) {
      for (let i=this.spareSurfaces.length-1;i>=0;i--) {
        const spare=this.spareSurfaces[i];
        if (spare.width!==w || spare.height!==h) continue;
        entry=spare;
        spareIndex=i;
        break;
      }
    }
    if (!entry) {
      const started = performance.now();
      const texture = this.#newTexture('rgba-linear');
      try {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, canvas);
      } catch (error) {
        gl.deleteTexture?.(texture);
        throw error;
      }
      entry = {
        texture,
        width: w,
        height: h,
        bytes: w * h * 4,
        indexed: false,
        indexedSemantic: false,
        revision: rev,
        lastFrame: this.frame,
      };
      this.uploadMs += performance.now()-started;
      this.uploaded += entry.bytes;
      this.actorSurfaceTextures.set(key, entry);
      this.cache.surfaceBytes+=entry.bytes;
      return entry;
    }
    entry.lastFrame = this.frame;
    if (spareIndex>=0 || ((update || atlas) && entry.revision !== rev) || entry.width !== w || entry.height !== h) {
      const started = performance.now();
      gl.activeTexture?.(gl.TEXTURE0 ?? 0x84c0);
      gl.bindTexture(gl.TEXTURE_2D, entry.texture);
      if (gl.texSubImage2D && entry.width === w && entry.height === h &&
          w === canvas.width && h === canvas.height) {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, gl.RGBA, gl.UNSIGNED_BYTE, canvas);
      } else {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, canvas);
      }
      if (spareIndex>=0) {
        this.spareSurfaces[spareIndex]=this.spareSurfaces[this.spareSurfaces.length-1];
        this.spareSurfaces.pop();
        this.actorSurfaceTextures.set(key,entry);
      }
      entry.width = w;
      entry.height = h;
      this.cache.surfaceBytes+=w*h*4-entry.bytes;
      entry.bytes = w * h * 4;
      this.uploadMs += performance.now()-started;
      this.uploaded += entry.bytes;
      entry.revision = rev;
    }
    return entry;
  }

  #pruneActorSurfaceTextures(background=false) {
    // Give retired storage just one frame to find a new owner.
    if (this.spareSurfaces.length) this.#releaseSpares();
    if (!this.actorSurfaceTextures.size) return;
    const gl = this.gl, cache=this.cache;
    // Preserve the current draw even when the active set alone exceeds
    // the budget. Retain two frames of overlap during high actor turnover.
    const age=background || cache.residentBytes>cache.maxBytes ? 0 :
      cache.surfaceBytes>cache.maxBytes/3 ? 2 : this.resourcePressure==='memory' ? 12 : 90;
    let spareBytes=0;
    const allowance=age===2 ? Math.min(cache.maxBytes/64,1024*1024) : 0;
    for (const [key, entry] of this.actorSurfaceTextures.entries()) {
      if (this.frame-entry.lastFrame>age) {
        this.actorSurfaceTextures.delete(key);
        if (!entry.radius && spareBytes+entry.bytes<=allowance && this.spareSurfaces.length<4) {
          this.spareSurfaces.push(entry);
          spareBytes+=entry.bytes;
          continue;
        }
        gl.deleteTexture?.(entry.texture);
        cache.surfaceBytes-=entry.bytes;
      }
    }
  }

  #drawGroundTilesCached(scene, cw, rh, right, bottom) {
    // Pre-composited ground image sheets (replaces legacy small-tile rendering when provided).
    if (Array.isArray(scene.groundImages) && scene.groundImages.length > 0) {
      const sheets = this.groundGrid.query(this.left,this.top,right,bottom);
      this.groundCandidates = sheets.length;
      this.culledCount += scene.groundImages.length - sheets.length;
      for (const sheet of sheets) {
        if (!sheet?.texture || !(sheet.w > 0) || !(sheet.h > 0)) continue;
        if (!inViewport(sheet.x, sheet.y, sheet.w, sheet.h, this.left, this.top, right, bottom)) {
          this.culledCount++;
          continue;
        }
        const primary = this.texture(sheet.texture, true, true);
        const tex = primary || (sheet.fallbackTexture && this.texture(sheet.fallbackTexture, true, true));
        if (tex) {
          if ((primary ? sheet.linear : sheet.fallbackLinear) !== false && !tex._linearApplied && tex.texture && !tex.indexed) {
            const gl = this.gl;
            gl.activeTexture?.(gl.TEXTURE0 ?? 0x84c0);
            gl.bindTexture(gl.TEXTURE_2D, tex.texture);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
            tex._linearApplied = true;
          }
          this.quad(tex, sheet.x, sheet.y, sheet.w, sheet.h, 0, 0, 1, 1, sheet.alpha ?? 1);
          this.drawnSprites++;
        }
      }
      return;
    }

    const x0 = Math.max(0, Math.floor(this.left / cw) - 2);
    const x1 = Math.min(scene.gridWidth, Math.ceil(right / cw) + 2);
    const y0 = Math.max(0, Math.floor(this.top / rh) - 4);
    const y1 = Math.min(scene.gridHeight, Math.ceil(bottom / rh) + 4);
    const cacheKey = `${x0}:${y0}:${x1}:${y1}:${this.cache.readyRevision}`;

    if (
      this.groundCache &&
      this.groundCache.key === cacheKey &&
      this.groundCache.tex &&
      this.cache.textures.get(this.groundCache.texUrl)?.texture === this.groundCache.tex.texture
    ) {
      // Pin the cached ground atlas for this frame and copy prebuilt vertices in O(1)!
      this.cache.request(this.groundCache.texUrl, false);
      const verts = this.groundCache.vertices;
      if (verts.length > 0) {
        // Cached geometry is encoded for slot zero.
        if (this.used) this.flush();
        this.#imageSlot(this.groundCache.tex);
        this.vertices.set(verts, this.used);
        this.used += verts.length;
        this.drawnSprites += this.groundCache.drawn;
      }
      this.culledCount += this.groundCache.culled;
      return;
    }

    const startUsed = this.used;
    const startFlushes = this.drawCalls;
    const startDrawn = this.drawnSprites;
    const startCulled = this.culledCount;
    let singleTexUrl = null;
    let multiTex = false;

    for (let y = y0; y < y1; y++) {
      for (let x = x0; x < x1; x++) {
        const f = scene.tiles?.[scene.tileIds[y * scene.gridWidth + x]];
        if (!f) continue;
        const fw = drawWidth(f);
        const fh = drawHeight(f);
        const tx = x * cw + (y % 2) * (cw / 2) - fw / 2;
        const ty = y * rh - fh / 2;
        // Cache a guard band for sub-tile movement within the same key.
        if (!inViewport(tx, ty, fw, fh, x0 ? (x0+2)*cw : -Infinity, y0 ? (y0+4)*rh : -Infinity,
            x1 === scene.gridWidth ? Infinity : (x1-2)*cw,
            y1 === scene.gridHeight ? Infinity : (y1-4)*rh)) {
          this.culledCount++;
          continue;
        }
        if (singleTexUrl === null) singleTexUrl = f.texture;
        else if (singleTexUrl !== f.texture) multiTex = true;
        this.sprite(f, tx, ty, 1, false);
      }
    }

    if (
      !multiTex &&
      singleTexUrl &&
      this.drawCalls === startFlushes &&
      this.bound?.texture && !this.bound.indexed && startUsed === 0 && this.images.length === 1
    ) {
      this.groundCache = {
        key: cacheKey,
        texUrl: singleTexUrl,
        tex: this.bound,
        vertices: this.vertices.slice(startUsed, this.used),
        drawn: this.drawnSprites - startDrawn,
        culled: this.culledCount - startCulled,
      };
    } else {
      this.groundCache = null;
    }
  }

  // Hosts can provide likely player and party names while loading. Keep the
  // hints bounded and leave the baked ASCII and numeric fast path alone.
  async prepareLabels(labels, options) {
    if (this.contextLost || !this.labelTexture || !this.gl.texSubImage2D) return;
    await stage(primeLabels(this,labels,this),options);
  }

  labelRegion(text, style) {
    if (!this.labelSurface || !this.labelTexture) return null;
    const key = style ? '\0' + JSON.stringify([style.font, style.height, style.lineWidth,
      style.stroke, style.fill, text]) : text;
    return this.labelEntries.get(key) ?? rasterLabel(this, text, this, style, key);
  }

  #drawBakedString(text, centerX, topY, scale, r, g, b, a) {
    let totalW = 0;
    for (let i = 0; i < text.length; i++) {
      const gInfo = BAKED_GLYPHS.map.get(text[i]);
      totalW += (gInfo ? gInfo.advance : 5) * scale;
    }
    let cursorX = centerX - totalW * 0.5;
    for (let i = 0; i < text.length; i++) {
      const ch = text[i];
      if (ch === ' ') {
        cursorX += 4 * scale;
        continue;
      }
      const gInfo = BAKED_GLYPHS.map.get(ch) ?? BAKED_GLYPHS.map.get('?');
      if (gInfo) {
        this.quad(
          this.glyphTexture,
          cursorX,
          topY,
          gInfo.w * scale,
          gInfo.h * scale,
          gInfo.u0,
          gInfo.v0,
          gInfo.u1,
          gInfo.v1,
          a,
          r,
          g,
          b,
        );
        cursorX += gInfo.advance * scale;
      }
    }
  }

  #drawSkillVfxItem(v, now, left, top, right, bottom) {
    if (!v || !Number.isFinite(v.x) || !Number.isFinite(v.y)) return;
    const scale = Number.isFinite(v.scale) ? v.scale : 1;
    const alpha = Number.isFinite(v.alpha) ? v.alpha : 1;
    const tint = v.tint ?? null;

    // 1. Firework ascent 11-circle particle trail (`firework-flight`) or generic particle list
    if (Array.isArray(v.circles) && v.circles.length > 0) {
      for (const c of v.circles) {
        const cx = v.x + (c.x ?? 0);
        const cy = v.y + (c.y ?? 0);
        const rPx = Math.max(1, c.radius ?? 2);
        if (!inViewport(cx - rPx, cy - rPx, rPx * 2, rPx * 2, left, top, right, bottom)) continue;
        const hex = Number.isInteger(c.color) ? c.color : 0xffd573;
        this.quadSolid(
          cx - rPx,
          cy - rPx,
          rPx * 2,
          rPx * 2,
          ((hex >> 16) & 255) / 255,
          ((hex >> 8) & 255) / 255,
          (hex & 255) / 255,
          (c.alpha ?? 1) * alpha,
        );
      }
      this.drawnVfx++;
      if (!v.clip && !v.frame) return;
    }

    // 2. Explicit atlas frame or clip animation (`fireball`, `ice-wave`, `soul-arrow`, `star-heal`, `butterfly`, `medusa-petrify`, `firework-burst`)
    const clipDef = typeof v.clip === 'string' ? this.scene.vfxClips?.[v.clip] : v.clip;
    const frame = v.frame ?? (clipDef ? skillFxFrame(v, clipDef, now) : null);
    if (frame) {
      const boundR = Math.max(drawWidth(frame), drawHeight(frame)) * scale;
      if (!inViewport(v.x - boundR, v.y - boundR, boundR * 2, boundR * 2, left, top, right, bottom)) {
        this.culledCount++;
        return;
      }
      if (this.spriteRotated(frame, v.x, v.y, v.rotation ?? 0, scale, alpha, true, v.paletteId ?? null, v.paletteRow ?? 0, tint)) {
        this.drawnVfx++;
        return;
      }
    }

    // 3. Zero-texture-switch procedural VFX presets when clip sheets are optional or still streaming
    const ageMs = Math.max(0, now - (v.startedAt ?? now));
    const durationMs = v.durationMs ?? 600;
    if (ageMs > durationMs) return;
    const t = Math.min(1, ageMs / Math.max(1, durationMs));
    const fade = (1 - t) * alpha;
    const reach = 114 * Math.max(1, Math.abs(scale));
    if (!inViewport(v.x - reach, v.y - reach, reach*2, reach*2, left, top, right, bottom)) return;

    const kind = v.kind ?? '';
    if (kind === 'ice-wave') {
      const rad = (18 + 64 * t) * scale;
      this.quadRing(v.x, v.y, rad, rad * 0.55, 0.52, 0.92, 1.0, 0.88 * fade);
    } else if (kind === 'fireball') {
      this.quadRing(v.x, v.y - 14, 14 * scale, 14 * scale, 1.0, 0.48, 0.16, 0.92 * alpha);
      this.quadSolid(v.x - 5 * scale, v.y - 19 * scale, 10 * scale, 10 * scale, 1.0, 0.86, 0.35, 0.95 * alpha);
    } else if (kind === 'soul-arrow') {
      const cosA = Math.cos(v.rotation ?? 0);
      const sinA = Math.sin(v.rotation ?? 0);
      this.#ensureCapacity(QUAD_FLOATS);
      this.#emitRotatedQuad(v.x, v.y - 14, -14 * scale, -2.5 * scale, 14 * scale, 2.5 * scale, cosA, sinA, 0, 0, 1, 1, 0.58, 0.96, 1.0, 0.95 * alpha, MODE_SOLID);
    } else if (kind === 'star-heal') {
      this.quadRing(v.x, v.y - 18, (14 + 18 * t) * scale, (8 + 10 * t) * scale, 0.55, 1.0, 0.76, 0.85 * fade);
      this.quadSolid(v.x - 3, v.y - 26 - 16 * t, 6, 6, 0.82, 1.0, 0.9, 0.9 * fade);
    } else if (kind === 'butterfly') {
      const flutter = Math.sin(now / 65) * 4;
      this.quadRing(v.x + flutter, v.y - 24, 16 * scale, 12 * scale, 0.98, 0.62, 0.96, 0.85 * fade);
    } else if (kind === 'medusa-petrify') {
      this.quadRing(v.x, v.y - 20, (16 + 24 * t) * scale, (24 + 16 * t) * scale, 0.72, 0.76, 0.74, 0.9 * fade);
    } else if (kind === 'firework-burst') {
      const rad = (24 + 90 * t) * scale;
      const cr = tint ? tint[0] : 1.0;
      const cg = tint ? tint[1] : 0.78;
      const cb = tint ? tint[2] : 0.36;
      this.quadRing(v.x, v.y, rad, rad, cr, cg, cb, 0.9 * fade);
      this.quadRing(v.x, v.y, rad * 0.55, rad * 0.55, 1.0, 0.96, 0.82, 0.8 * fade);
    } else {
      return;
    }
    this.drawnVfx++;
  }

  #drawWorldStall(stall) {
    const drawn = this.hooks.drawStall?.(this, stall);
    if (drawn !== undefined) return drawn;
    const dir = normalizeStallDirection(stall.direction ?? 0);
    const frame = stall.frame ?? this.scene.stallClips?.[dir] ?? null;
    this.quad(this.colors.get('shadow'), stall.x - 28, stall.y - 4, 56, 8);
    if (frame?.texture) {
      this.sprite(frame, stall.x + (frame.offX ?? -52), stall.y + (frame.offY ?? -28), 1, true);
    } else {
      const g = DEFAULT_STALL_FRAME_GEOMETRY[dir];
      this.quadSolid(stall.x + g.offX * 0.5, stall.y + g.offY * 0.7, g.w * 0.5, g.h * 0.45, 0.62, 0.44, 0.24, 0.92);
      this.quadSolid(stall.x - 24, stall.y - 28, 48, 8, 0.86, 0.28, 0.22, 0.92);
      this.drawnSprites++;
    }
  }

  #drawExpressionBubbles(expressions, actorPoints, left, top, right, bottom) {
    if (!expressions?.length) return;
    const invZoom = 1 / Math.max(0.25, this.effectiveZoom || this.zoom);
    for (const exp of expressions) {
      const anchor = exp.x != null && exp.y != null ? exp : actorPoints.get(exp.actorId ?? exp.playerId)?.point;
      if (!anchor) continue;
      // Exact PlayerExpressionView root offset `(12, -56)` from actor foot!
      const bx = anchor.x + 12;
      const by = anchor.y - 56;
      if (!inViewport(bx - 24, by - 32, 48, 48, left, top, right, bottom)) continue;
      const bg = exp.backgroundFrame ?? exp.bgFrame ?? null;
      const fg = exp.foregroundFrame ?? exp.frame ?? null;
      if (bg?.texture || fg?.texture) {
        if (bg?.texture) {
          this.sprite(bg, bx + (bg.offX ?? 0), by + (bg.offY ?? 0), exp.alpha ?? 1, true);
        }
        if (fg?.texture) {
          const fx = bg?.texture ? bx + 1 : bx + (fg.offX ?? -8);
          const fy = bg?.texture ? by - 15 : by + (fg.offY ?? -20);
          this.sprite(fg, fx, fy, exp.alpha ?? 1, true);
        }
      } else {
        this.quadSolid(bx - 12 * invZoom, by - 20 * invZoom, 24 * invZoom, 20 * invZoom, 1.0, 0.98, 0.9, 0.92);
        const tag = exp.label ?? `#${exp.expressionId ?? 0}`;
        this.#drawBakedString(tag, bx, by - 14 * invZoom, invZoom, 0.2, 0.25, 0.2, 1);
      }
      this.drawnVfx++;
    }
  }
  #drawWorldOverlay(overlay, left, top, right, bottom, now = 0, actorPoints = null, autoLabels = null) {
    if (!overlay && !autoLabels?.length) return;
    const invZoom = 1 / Math.max(0.25, this.effectiveZoom || this.zoom);

    // 0. Overhead skill VFX & expression bubbles
    for (const v of overlay?.vfx ?? []) {
      if ((v.layer ?? 'overhead') === 'overhead') {
        this.#drawSkillVfxItem(v, now, left, top, right, bottom);
      }
    }
    if (actorPoints && overlay?.expressions?.length) {
      this.#drawExpressionBubbles(overlay.expressions, actorPoints, left, top, right, bottom);
    }

    // 1. Projectiles & AoE blast rings (solid/ring mode -> stays in current sprite batch!)
    for (const f of overlay?.flights ?? []) {
      if (!inViewport(f.x - f.radius, f.y - f.radius, f.radius * 2, f.radius * 2, left, top, right, bottom)) {
        continue;
      }
      if (f.blast) {
        this.quadRing(f.x, f.y, f.radius, f.radius, 1.0, 0.68, 0.22, 0.78);
      } else {
        const cr = f.variant === 1 ? 0.49 : f.variant === 2 ? 1.0 : 1.0;
        const cg = f.variant === 1 ? 0.96 : f.variant === 2 ? 0.62 : 0.81;
        const cb = f.variant === 1 ? 1.0 : f.variant === 2 ? 0.34 : 0.35;
        this.quadSolid(f.x - 4, f.y - 12, 8, 5, cr, cg, cb, 0.95);
      }
    }

    // 2. World HP & Shield bars (solid mode -> ZERO texture switches!)
    for (const bar of overlay?.bars ?? []) {
      const bw = (bar.widthPx ?? 42) * invZoom;
      const bh = (bar.heightPx ?? 4) * invZoom;
      const bx = bar.x - bw * 0.5;
      const by = bar.y;
      if (!inViewport(bx, by, bw, bh + 3, left, top, right, bottom)) continue;
      this.quadSolid(bx - invZoom, by - invZoom, bw + 2 * invZoom, bh + 2 * invZoom, 0.11, 0.08, 0.08, 0.82);
      const ratio = Math.max(0, Math.min(1, bar.ratio));
      if (ratio > 0) {
        this.quadSolid(
          bx,
          by,
          bw * ratio,
          bh,
          bar.r ?? 0.43,
          bar.g ?? 0.75,
          bar.b ?? 0.43,
          bar.a ?? 0.95,
        );
      }
      if (bar.shieldRatio > 0) {
        const sh = Math.max(1.5 * invZoom, bh * 0.55);
        this.quadSolid(bx, by - sh - invZoom, bw * Math.min(1, bar.shieldRatio), sh, 0.42, 0.85, 1.0, 0.92);
      }
    }

    // 3. World text labels, drop nameplates, stall signboards & floating damage/heal numbers (1 glyph/label atlas pass!)
    const combinedLabels = autoLabels?.length
      ? [...(overlay?.labels ?? []), ...autoLabels]
      : (overlay?.labels ?? []);
    for (const lbl of combinedLabels) {
      if (!lbl.text) continue;
      if (!inViewport(lbl.x - 60, lbl.y - 24, 120, 36, left, top, right, bottom)) continue;
      const alpha = lbl.alpha ?? 1;
      const r = lbl.r ?? 1;
      const g = lbl.g ?? 0.96;
      const b = lbl.b ?? 0.79;
      const scale = (lbl.scale ?? 1) * invZoom;

      if (lbl.pill) {
        const approxW = Math.min(120, Math.max(24, lbl.text.length * 7 + 8)) * invZoom;
        const approxH = 13 * invZoom;
        this.quadSolid(lbl.x - approxW * 0.5, lbl.y - approxH * 0.5, approxW, approxH, 0.06, 0.11, 0.08, 0.72 * alpha);
      }

      let asciiOnly = true;
      for (let i = 0; i < lbl.text.length; i++) {
        const ch = lbl.text[i];
        if (ch !== ' ' && !BAKED_GLYPHS.map.has(ch)) {
          asciiOnly = false;
          break;
        }
      }

      const style = this.hooks.labelStyle?.(lbl);
      if ((!asciiOnly || style) && this.labelTexture && typeof this.gl.texSubImage2D === 'function') {
        const lines = lbl.text.split('\n');
        let lineY = lbl.y - ((lines.length - 1) * 14 * invZoom) * 0.5;
        for (const line of lines) {
          const entry = this.labelRegion(line, style);
          if (entry) {
            const pixelScale = style?.pixelScale ?? invZoom * (lbl.scale ?? 1);
            const w = entry.w * pixelScale;
            const h = entry.h * pixelScale;
            this.quad(
              this.labelTexture,
              lbl.x - w * 0.5,
              style?.alignTop ? lineY : lineY - h * 0.5,
              w,
              h,
              entry.u0,
              entry.v0,
              entry.u1,
              entry.v1,
              alpha,
              r,
              g,
              b,
            );
          }
          lineY += 14 * invZoom;
        }
      } else {
        // Pure baked 5x7 crisp bitmap path (works in headless WebGL2 & fast path for `-28`, `+15`, `72/100`)
        let compact = '';
        for (let i = 0; i < lbl.text.length; i++) {
          const ch = lbl.text[i];
          if (ch === ' ' || BAKED_GLYPHS.map.has(ch)) compact += ch;
        }
        if (!compact) compact = '#';
        this.#drawBakedString(compact, lbl.x, lbl.y - 4.5 * scale, scale, r, g, b, alpha);
      }
      this.drawnLabels++;
    }
  }

  pauseMeasurements({redirect=false}={}) {
    // connect() resets sampling before a redirect reaches switchScene.
    this.redirect=redirect ? {mode:this.resourceBudget.landingMode,expires:performance.now()+250} : null;
    this.gpuTime.reset();
    this.transition.reset();
    this.cache.gpuBusy=false;
    this.health.reset();
    this.resourceBudget.reset();
    this.uploadMs = this.uploaded = 0;
    this.lastDrawNow = null;
  }

  setHidden(hidden) {
    hidden=!!hidden;
    if (hidden===this.hidden) return;
    this.hidden=this.resourceBudget.suspended=this.cache.paused=hidden;
    this.pauseMeasurements();
    if (hidden) {
      this.#retireArrival();
      this.stream.reset();
      this.chunkCache?.suspend();
      this.#pruneActorSurfaceTextures(true);
      // Trim before retirePending clears this frame's pins. Active sheets
      // and direct host uploads must survive the return to the foreground.
      this.cache.trimCold(this.cache.maxBytes/4);
      this.cache.retirePending();
    } else if (!this.worldRenderer && !this.contextLost) {
      // Replace cancelled background work only from the current catalog.
      // Normal draw calls promote visible requests ahead of these hints.
      const raw=this.scene.rawTextures;
      const keys=Object.keys(raw ?? {}).filter(k=>{
        const s=raw[k];
        return s?.pinned && s.bytes instanceof Uint8Array && s.width>0 && s.height>0 &&
          !this.cache.textures.get(k)?.texture;
      });
      for (const clip of Object.values(this.scene.player ?? {})) {
        if (clip?.texture && !this.cache.textures.get(clip.texture)?.texture) keys.push(clip.texture);
      }
      this.deferredCatalog=keys.length ? [...new Set(keys)] : null;
      this.catalogIndex=0;
    }
  }

  #finishCatalog() {
    const list=this.deferredCatalog;
    if (!list || this.worldRenderer) return;
    // This is ordinary queue work. A real on-screen request can
    // still promote a pending entry while the GPU is busy.
    const start=performance.now();
    const limited=this.cache.gpuBusy || this.cpuLimited;
    const end=Math.min(list.length,this.catalogIndex+(limited ? 1 : 4));
    while (this.catalogIndex<end) {
      this.texture(list[this.catalogIndex++],!limited);
      if (performance.now()-start>=.75) break;
    }
    if (this.health.transition) this.health.transition.remainingTextures=list.length-this.catalogIndex;
    if (this.catalogIndex>=list.length) this.deferredCatalog=null;
  }

  #prepareTextures(sample) {
    const incoming=this.incoming;
    const task=incoming?.task;
    if (!task || task.promoted || incoming.signal?.aborted || this.worldRenderer) return;
    const cache=this.cache;
    if (this.textureBytes+cache.readyBytes>cache.targetBytes) {
      incoming.textures?.dispose();
      incoming.task=null;
      return;
    }
    const staged=incoming.textures;
    if (staged && staged.cursor>=staged.keys.length &&
        (!this.pinnedReader || !incoming.image || staged.assets.has(incoming.image.path))) return;
    if (this.contextLost || sample?.continuous===false || globalThis.document?.hidden || this.preparedFrame===this.frame ||
        this.qualityLevel>=2 || this.resourceBudget.landingMode!=='staged' ||
        cache.gpuBusy || cache.queuedCount || cache.loading || task.remaining()<.5 ||
        this.resourcePressure || this.health.networkBusy) return;
    this.preparedFrame=this.frame;
    const t=performance.now();
    try {
      const textures=incoming.textures ??= new LandingTextures(cache,incoming,this.scene,incoming.compact);
      textures.advance(incoming,task,this.pinnedReader);
    } catch {
      // Speculative failure cannot prevent foreground use of the original.
      incoming.textures?.dispose();
      incoming.task=null;
    }
    const cost=performance.now()-t;
    task.charge(cost);
    if (sample) {
      sample.cpu+=cost;
      sample.uploadMs=this.uploadMs;
      sample.uploaded=this.uploaded;
    }
  }

  draw(position, now, options = {}) {
    if (this.hidden || (this.contextLost && !this.worldRenderer)) return;
    const start = performance.now();
    const elapsed = this.lastDrawNow === null ? 0 : now-this.lastDrawNow;
    // Scheduled idle slots are not slow frames. Preserve the largest real
    // callback delay, including missed refreshes, for load detection.
    const gap = options.callbackGapMs>0 ? Math.min(elapsed,options.callbackGapMs) : elapsed;
    const continuous = options.continuous !== false && !globalThis.document?.hidden;
    const context = this.worldRenderer ? this.worldRenderer.timingContext : this.gl;
    if (globalThis.document?.hidden) this.transition.reset();
    const gpuBusy=this.cache.gpuBusy=this.transition.pending(context);
    const cut=this.transition.record;
    // Keep driver state reads off the first submission, including an
    // immediate landing, and off frames with an outstanding fence.
    const delayed=continuous && this.resourceBudget.delayed(gap);
    if (delayed) this.resourceBudget.sliceMs=this.resourceBudget.left=0;
    const gpu = gap>0 && continuous && !delayed && !this.transition.misses ? this.gpuTime.begin(context,now) : null;
    try {
      this.#draw(position,now,options,gap);
      if (this.deferredCatalog && this.width>0 && this.height>0 && !globalThis.document?.hidden && cut?.frames!==0) this.#finishCatalog();
    } finally {
      this.gpuTime.end();
    }
    const cache = this.cache;
    const end = performance.now();
    const sample = {
      continuous: continuous && this.width > 0 && this.height > 0,
      gap, gpu, gpuBusy, delayed, cpuLimited:this.cpuLimited, cpu:Math.max(0,end-start) + (options.workMs ?? 0),
      decode:options.decodeMs ?? 0, link:options.link,
      world:!!this.ground, scale:this.renderScale, level:this.qualityLevel, tuning:this.tuning,
      resourcePressure:this.resourcePressure, foreground:foregroundBusy(this), networkBusy:this.health.networkBusy,
      queued:cache.queuedCount, ready:cache.readyBytes, uploadLimit:cache.maxUploadBytesPerFrame,
      textureBytes:this.textureBytes, textureLimit:cache.maxBytes,
      evicted:cache.evictions-(this.lastEvictions ?? cache.evictions),
      uploaded:this.uploaded, uploadMs:this.uploadMs,
    };
    if (this.transition.record) {
      if (this.health.run) this.health.run.transition=this.transition.record;
      if (this.width>0 && this.height>0) {
        if (!this.transition.record.frames) sample.switchMs=this.transition.record.switchMs;
        const streaming=!!this.deferredCatalog || cache.queuedCount>0 || cache.loading>0 || !!this.stream.warm ||
          this.resourceBudget.waiters.size>0 || !!this.chunkCache?.jobs.size;
        this.transition.submitted(context,end,sample,streaming);
      } else this.transition.reset();
    }
    this.resourceBudget.sample(sample);
    if (this.incoming?.task) this.#prepareTextures(sample);
    // Browsers may change callback cadence when the canvas is static.
    // Do not learn an active quality profile from an idle workload.
    if (!options.paced) this.health.sample(sample);
    this.lastEvictions = cache.evictions;
    this.uploadMs = this.uploaded = 0;
  }

  #draw(position, now, options, gap) {
    const drawnStalls = this.hooks.stallLabel ? (this.drawnStalls ??= new Set()) : null;
    drawnStalls?.clear();
    this.drawnSceneryCount = 0;
    const entryFrame = options.entryFrame;
    if (entryFrame) entryFrame.ground = entryFrame.owner = false;
    const scene = this.scene;
    const gl = this.gl;
    this.frame++;
    this.drawCalls = 0;
    this.drawnSprites = 0;
    this.drawnLabels = 0;
    this.drawnVfx = 0;
    this.combatStats = null;
    this.culledCount = 0;
    this.groundCandidates = this.decorCandidates = this.triangles = 0;
    if (!this.bound) this.bound = this.whiteTexture;
    this.width = this.canvas.clientWidth;
    this.height = this.canvas.clientHeight;
    if (!this.width || !this.height) {
      this.lastDrawNow = null;
      return;
    }
    const resolution = options.resolutionFor?.(this.width, this.height);
    this.gameResolution = Number.isFinite(resolution) && resolution > 0 ? resolution : 1;

    const dtSeconds =
      this.lastDrawNow !== null && Number.isFinite(now)
        ? Math.max(0, (now - this.lastDrawNow) / 1000)
        : 0;
    this.lastDrawNow = now;
    if (this.adaptiveQuality) {
      const continuous = options.continuous !== false && !globalThis.document?.hidden;
      const level = this.frameBudget.sample(continuous && !options.paced ? gap : 0, this.health, this.cpuLimited);
      if (level !== this.qualityLevel || this.pixelLevel !== this.frameBudget.pixelLevel ||
          this.tuning !== this.health.strategy || this.appliedPressure !== this.health.resourcePressure)
        this.#applyLevel(level);
    }
    if (options.epoch !== undefined && this.lastCameraEpoch !== options.epoch) {
      this.lastCameraEpoch = options.epoch;
      this.cameraFollow.reset();
    }
    // Keep sampling the current target with smoothing off so enabling it resumes at the displayed position.
    if (options.cameraSmoothing === false) this.cameraFollow.reset();
    const smoothed = options.trackOwnerExactly ? position : this.cameraFollow.update(position, options.cameraDeltaSeconds ?? dtSeconds);
    const bottomInset =
      options.bottomInsetPx ??
      options.bottomInset ??
      scene.cameraBottomInsetPx ??
      scene.bottomInset ??
      0;
    if (this.cameraBounds && this.width > 0 && this.height > 0) {
      const bounded = (options.boundCamera ?? boundedCamera)(
        smoothed,
        this.cameraBounds,
        this.width,
        this.height,
        this.zoom,
        bottomInset,
      );
      this.camera.x = bounded.point.x;
      this.camera.y = bounded.point.y;
      this.effectiveZoom = bounded.scale;
    } else {
      this.camera.x = smoothed.x;
      this.camera.y = smoothed.y;
      this.effectiveZoom = this.zoom;
    }

    this.hitFlashes.prune(now);
    if (this.worldRenderer && this.#drawWorld(position, now, options)) return;
    if (this.contextLost) return;
    this.#resize(this.canvas);
    const ownerApp = options.appearances?.get?.(options.owner) ?? null;
    const ownerActors = options.actors ?? null;
    const ownerInfo = ownerActors?.get?.(options.owner) ?? null;
    const ownerClipSet = resolveClipSet(scene, ownerInfo, ownerApp);
    this.cache.beginFrame(this.frame, ownerClipSet);
    // Reserve foreground work before ground sheets and crowd layers.
    const ownerSurface = options.actorSurfaces?.get?.(options.owner);
    const ownerLayers = ownerSurface?.canvas || ownerSurface?.atlas
      ? null : resolvePaperdollLayers(scene, ownerInfo, ownerApp, this.animation.layers);
    for (const layer of ownerLayers ?? []) {
      const clip = layer.clipSet?.idle;
      if (clip?.texture) this.texture(clip.texture, true);
    }
    const viewW = this.width / this.effectiveZoom;
    const viewH = this.height / this.effectiveZoom;
    this.left = this.camera.x - viewW / 2;
    this.top = this.camera.y - viewH / 2;
    const right = this.left + viewW;
    const bottom = this.top + viewH;

    gl.viewport(0, 0, gl.drawingBufferWidth ?? this.canvas.width, gl.drawingBufferHeight ?? this.canvas.height);
    gl.clearColor(0.08, 0.13, 0.1, 1);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.uniform4f(this.viewUniform, this.left, this.top, viewW, viewH);

    this.animation.update(position, now, options.motion, options.epoch);

    const cw = scene.navigation.columnWidth;
    const rh = scene.navigation.rowHeight;
    const beforeGround = this.drawnSprites;
    this.#drawGroundTilesCached(scene, cw, rh, right, bottom);
    if (entryFrame) {
      entryFrame.ground = this.drawnSprites > beforeGround || (!scene.groundImages?.length && !scene.tileIds?.length);
    }
    // Ground decorations sit above the map sheets and below actors and effects.
    for (const entry of this.preparedGroundDecor) {
      if (this.hooks.hideGroundDecor?.(entry, options)) continue;
      const f = decorFrameAt(entry, now);
      if (!f) continue;
      const x = entry.decor.x + (f.offX ?? 0);
      const y = entry.decor.y + (f.offY ?? 0);
      if (inViewport(x, y, drawWidth(f), drawHeight(f), this.left, this.top, right, bottom)) {
        this.sprite(f, x, y, 1, false, entry.decor.paletteId ?? null, entry.decor.paletteRow ?? 0);
      } else {
        this.culledCount++;
      }
    }

    if (options.blocked) {
      for (
        let y = Math.max(0, Math.floor(this.top / rh) - 1);
        y < Math.min(scene.gridHeight, Math.ceil(bottom / rh) + 1);
        y++
      ) {
        for (
          let x = Math.max(0, Math.floor(this.left / cw) - 1);
          x < Math.min(scene.gridWidth, Math.ceil(right / cw) + 1);
          x++
        ) {
          if (scene.navigation.blocked[y * scene.gridWidth + x]) {
            this.quad(
              this.colors.get('blocked'),
              x * cw + (y % 2) * (cw / 2) - cw / 2,
              y * rh - rh / 2,
              cw - 1,
              rh - 1,
            );
          }
        }
      }
    }

    if (options.goal) {
      const { x, y } = options.goal;
      const t = this.colors.get('goal');
      this.quad(t, x - 9, y - 1, 18, 2);
      this.quad(t, x - 1, y - 5, 2, 10);
    }
    if (options.authority) {
      const { x, y } = options.authority;
      this.quad(this.colors.get('authority'), x - 2, y - 2, 4, 4);
    }

    options = combatDisplay(this,options,position,now);
    const overlay = options.worldOverlay ?? null;
    const shieldByEntity = overlay?.shields ?? null;
    const selectedId = overlay?.selectedTargetId ?? null;
    const allVfx = [...(options.vfx ?? []), ...(overlay?.vfx ?? [])];
    const allStalls = [];
    const seenStallIds = new Set();
    const seenStallRefs = new Set();
    for (const s of [...(options.stalls ?? []), ...(overlay?.stalls ?? []), ...(scene.stalls ?? [])]) {
      if (!s || seenStallRefs.has(s)) continue;
      const sid = s.id ?? s.ownerPlayerId ?? null;
      if (sid != null) {
        if (seenStallIds.has(sid)) continue;
        seenStallIds.add(sid);
      }
      seenStallRefs.add(s);
      allStalls.push(s);
    }

    const bounds = {left:this.left, top:this.top, right, bottom};
    const serverNowMs = options.serverNowMs ?? now;
    if (this.hooks.underlayDrops) {
      for (const drop of options.groundDrops ?? []) {
        if (this.hooks.dropVisible?.(drop, bounds) === false) this.culledCount++;
        else this.drawGroundDrop(drop, now, serverNowMs);
      }
    }

    // Ground-underlay VFX (e.g. `ice-wave`, `medusa-petrify` stone circle) draw beneath actors!
    for (const v of allVfx) {
      if (v?.layer === 'ground') {
        this.#drawSkillVfxItem(v, now, this.left, this.top, right, bottom);
      }
    }

    let poolCount = 0;
    let orderSeq = 0;

    const nearby = this.decorGrid.query(this.left,this.top,right,bottom);
    this.decorCandidates = nearby.length;
    this.culledCount += this.decorGrid.count - nearby.length;
    for (const entry of nearby) {
      const decor = entry.decor;
      if (this.groundItems?.has(decor)) continue;
      const f = decorFrameAt(entry, now);
      const fw = entry.isStatic ? entry.staticW : drawWidth(f);
      const fh = entry.isStatic ? entry.staticH : drawHeight(f);
      const x = decor.x + (f.offX ?? 0);
      const y = decor.y + (f.offY ?? 0);
      if (!inViewport(x, y, fw, fh, this.left, this.top, right, bottom)) {
        this.culledCount++;
        continue;
      }
      const item = this.#allocDrawItem(poolCount++);
      item.kind = 'sprite';
      item.depth = decor.depth;
      item.order = orderSeq++;
      item.frame = f;
      item.x = x;
      item.y = y;
      if (entry.hdFrames) {
        const index = entry.isStatic ? (decor.frameIndex ?? 0) : Math.floor(now / decor.frameMs) % entry.frames.length;
        const hd = entry.hdFrames[index];
        const frame = !entry.isStatic && hd?.mid && now % decor.frameMs >= decor.frameMs / 2 ? hd.mid : hd?.key;
        // Keep drawing native art while its authored replacement is loading.
        // The larger HD crop has its own pivot; it does not change occlusion or sorting.
        if (frame && this.texture(f.texture) && this.texture(frame.texture)) {
          item.frame = frame;
          item.x = decor.x + frame.offX;
          item.y = decor.y + frame.offY;
        }
      }
      item.alpha = this.hooks.decorAlpha?.(entry, position, x, y, fw, fh, this.frame)
        ?? (occludesActor(decor.depth, x, y, fw, fh, position) ? 0.55 : 1);
      item.foot = item.ringFoot = null;
      item.priority = false;
      item.paletteId = decor.paletteId ?? null;
      item.paletteRow = decor.paletteRow ?? 0;
      item.tint = null;
      item.shieldKind = -1;
      item.selectedRing = false;
    }

    // These first pool entries are precisely the foreground scenery submitted
    // this frame, including the actual animated / HD crop. Picking reuses them.
    this.drawnSceneryCount = poolCount;
    if (!this.hooks.underlayDrops) {
      for (const drop of options.groundDrops ?? []) {
        if (!inViewport(drop.x - 16, drop.y - 24, 32, 32, this.left, this.top, right, bottom)) {
          this.culledCount++;
          continue;
        }
        const item = this.#allocDrawItem(poolCount++);
        item.kind = 'drop';
        item.depth = drop.y;
        item.order = orderSeq++;
        item.drop = drop;
      }
    }
    this.hooks.collectSorted?.(options, bounds, (depth, data, draw) => {
      const item = this.#allocDrawItem(poolCount++);
      item.kind = 'custom';
      item.depth = depth;
      item.order = orderSeq++;
      item.drop = data;
      item.customDraw = draw;
    });
    for (const stall of allStalls) {
      if (!Number.isFinite(stall?.x) || !Number.isFinite(stall?.y)) continue;
      if (!inViewport(stall.x - 64, stall.y - 60, 128, 76, this.left, this.top, right, bottom)) {
        this.culledCount++;
        continue;
      }
      const item = this.#allocDrawItem(poolCount++);
      item.kind = 'stall';
      item.depth = stall.y;
      item.order = orderSeq++;
      item.drop = stall;
    }

    for (const v of allVfx) {
      if (v?.layer === 'sorted') {
        const item = this.#allocDrawItem(poolCount++);
        item.kind = 'vfx';
        item.depth = v.depth ?? v.y;
        item.order = orderSeq++;
        item.drop = v;
      }
    }

    const actorDetails = this.actorBudget.update(this,position,now,options);
    const poseFrame = (detail, anim, clipSet, slot = 0) => {
      if (!detail.level) return combatFrame(scene,anim,detail.pose,now,clipSet);
      const saved = detail.frames[slot] ??= {};
      const clip = clipSet?.[anim.moving ? 'walk' : 'idle'];
      if (detail.update || saved.clip !== clip || !saved.frame) {
        saved.clip = clip;
        saved.frame = combatFrame(scene,anim,detail.pose,now,clipSet);
      }
      return saved.frame;
    };

    const pushActorLayers = (entityId, anim, pos, info, app, alpha, isSelected, explicitFlash = 0) => {
      const actorDepth = this.hooks.actorDepth?.(pos, entityId, this.cacheOptions) ?? pos.y;
      const detail = actorDetails.get(entityId);
      const pose = detail.pose;
      const aim = pose && actorDetails.get(pose.target)?.point;
      if (pose?.action === 'attack' && aim && (aim.x !== pos.x || aim.y !== pos.y)) {
        anim.angle = Math.atan2(aim.y - pos.y, aim.x - pos.x);
      }
      // Each layer sees the same flash sample and opacity at this time.
      const sampled = entityId ? this.hitFlashes.sample(entityId, now) : null;
      const style = this.hooks.actorStyle?.(options, entityId, alpha, explicitFlash, sampled);
      const flash = style?.flash ?? Math.max(explicitFlash || 0, sampled?.flash ?? 0);
      alpha = style?.alpha ?? (sampled && alpha >= 0.99 ? sampled.opacity : alpha);
      const tint = flash > 0 ? [1 + flash, 1 + flash, 1 + flash] : null;
      const shieldKind = shieldByEntity?.get?.(entityId) ?? -1;
      const customSurface = options.actorSurfaces?.get?.(entityId) ?? null;
      if ((customSurface?.atlas || customSurface?.canvas) && customSurface.w > 0 && customSurface.h > 0) {
        if (
          entityId !== options.owner &&
          !inViewport(customSurface.x, customSurface.y, customSurface.w, customSurface.h, this.left, this.top, right, bottom)
        ) {
          this.culledCount++;
          return;
        }

        const surfaceTex = this.#syncActorSurfaceTexture(entityId, customSurface, detail.update);
        const item = this.#allocDrawItem(poolCount++);
        item.kind = 'surface';
        item.entryOwner = !!entryFrame && entityId === options.owner;
        item.depth = actorDepth;
        item.order = orderSeq++;
        item.surfaceTex = surfaceTex;
        item.surfaceU0 = (customSurface.atlas?.x ?? 0)/surfaceTex.width;
        item.surfaceV0 = (customSurface.atlas?.y ?? 0)/surfaceTex.height;
        item.surfaceU1 = customSurface.atlas ? item.surfaceU0 + customSurface.width/surfaceTex.width : 1;
        item.surfaceV1 = customSurface.atlas ? item.surfaceV0 + customSurface.height/surfaceTex.height : 1;
        const outline = this.supportsActorOutline && options.actorOutlines?.get(entityId);
        item.outline = outline;
        item.outlineTexture = outline?.gpu ? updateOutlineMask(this,entityId,surfaceTex,outline,customSurface)
          : outline ? this.#syncActorSurfaceTexture('outline/' + entityId, outline) : null;
        item.x = customSurface.x;
        item.y = customSurface.y;
        item.w = customSurface.w;
        item.h = customSurface.h;
        item.alpha = alpha;
        item.foot = customSurface.hasShadow ? null : pos;
        item.ringFoot = pos;
        item.tint = tint;
        item.shieldKind = shieldKind;
        item.selectedRing = isSelected;
        return;
      }
      const paperdoll = entityId === options.owner ? ownerLayers : resolvePaperdollLayers(scene, info, app, anim.layers);
      if (paperdoll) {
        const start = poolCount;
        let visible = entityId === options.owner;
        let emittedAny = false;
        for (let li = 0; li < paperdoll.length; li++) {
          const layer = paperdoll[li];
          const lf = poseFrame(detail, anim, layer.clipSet, li);
          if (!lf) continue;
          const item = this.#allocDrawItem(poolCount++);
          item.kind = 'sprite';
          item.entryOwner = !!entryFrame && entityId === options.owner;
          item.depth = actorDepth;
          item.order = orderSeq++;
          item.frame = lf;
          item.x = pos.x + (lf.offX ?? 0);
          item.y = pos.y + (lf.offY ?? 0);
          // A weapon or wing may extend into the viewport even if the
          // body is outside. Cull the actor only after checking all layers.
          visible ||= inViewport(item.x,item.y,drawWidth(lf),drawHeight(lf),this.left,this.top,right,bottom);
          item.alpha = alpha;
          item.foot = !emittedAny ? pos : null;
          item.priority = entityId === options.owner || isSelected;
          item.paletteId = layer.paletteId;
          item.paletteRow = layer.paletteRow;
          item.tint = !layer.tint ? tint : !flash ? layer.tint :
            [layer.tint[0]+flash, layer.tint[1]+flash, layer.tint[2]+flash];
          item.shieldKind = li === paperdoll.length - 1 ? shieldKind : -1;
          item.selectedRing = !emittedAny && isSelected;
          emittedAny = true;
        }
        if (emittedAny) {
          if (!visible) { poolCount = start; this.culledCount++; }
          return;
        }
      }
      const clipSet = entityId === options.owner ? ownerClipSet : resolveClipSet(scene, info, app);
      const f = poseFrame(detail, anim, clipSet);
      if (!f) {
        if (
          entityId !== options.owner &&
          !inViewport(pos.x - 16, pos.y - 40, 32, 48, this.left, this.top, right, bottom)
        ) {
          this.culledCount++;
          return;
        }
        const item = this.#allocDrawItem(poolCount++);
        item.kind = 'actorFallback';
        item.depth = actorDepth;
        item.order = orderSeq++;
        item.x = pos.x;
        item.y = pos.y;
        item.alpha = alpha;
        item.foot = pos;
        item.shieldKind = shieldKind;
        item.selectedRing = isSelected;
        item.isOwner = entityId === options.owner;
        return;
      }
      const ax = pos.x + (f.offX ?? 0);
      const ay = pos.y + (f.offY ?? 0);
      if (
        entityId !== options.owner &&
        !inViewport(ax, ay, drawWidth(f), drawHeight(f), this.left, this.top, right, bottom)
      ) {
        this.culledCount++;
        return;
      }
      const item = this.#allocDrawItem(poolCount++);
      item.kind = 'sprite';
      item.entryOwner = !!entryFrame && entityId === options.owner;
      item.depth = actorDepth;
      item.order = orderSeq++;
      item.frame = f;
      item.x = ax;
      item.y = ay;
      item.alpha = alpha;
      item.foot = pos;
      item.priority = entityId === options.owner || isSelected;
      item.paletteId = app?.paletteId ?? null;
      item.paletteRow = app?.palette ?? 0;
      item.tint = tint;
      item.shieldKind = shieldKind;
      item.selectedRing = isSelected;
    };

    pushActorLayers(options.owner, this.animation, position, ownerInfo, ownerApp, 1, false, options.ownerHitFlash ?? 0);

    for (const actor of options.remotes ?? []) {
      let anim = this.remoteAnimation.get(actor.id);
      if (!anim) {
        anim = new MotionAnimation();
        this.remoteAnimation.set(actor.id, anim);
      }
      anim.update(actor, now, actor.motion, options.epoch);
      const app = options.appearances?.get?.(actor.id) ?? actor.appearance ?? null;
      const info = ownerActors?.get?.(actor.id) ?? actor.actorInfo ?? null;
      const alpha = Number.isFinite(actor.opacity) ? Math.max(0, Math.min(1, actor.opacity)) : 1;
      pushActorLayers(actor.id, anim, actor, info, app, alpha, selectedId === actor.id, actor.hitFlash ?? 0);
    }
    this.remoteAnimation.forEach((anim,id) => {
      if (id === options.owner || !actorDetails.has(id)) this.remoteAnimation.delete(id);
    });

    // Adjacent layers at the same depth are already in submission order.
    // Sort only the heads of those runs, then expand without rearranging
    // the reusable draw pool. Equal-depth runs keep their original order.
    const activeSlice = this.activeItems ??= [];
    const runs = this.drawRuns ??= [];
    let count = 0;
    for (let i=0; i<poolCount;) {
      const head = this.drawPool[i++];
      while (i<poolCount && this.drawPool[i].depth === head.depth) i++;
      head.end = i;
      runs[count++] = head;
    }
    runs.length = count;
    runs.sort((a,b) => a.depth < b.depth ? -1 : a.depth > b.depth ? 1 : a.first - b.first);
    let cursor = 0;
    for (let j=0; j<count; j++) {
      const head = runs[j];
      for (let i=head.first; i<head.end; i++) activeSlice[cursor++] = this.drawPool[i];
    }
    activeSlice.length = cursor;

    for (let i = 0; i < activeSlice.length; i++) {
      const item = activeSlice[i];
      if (item.kind === 'custom') {
        item.customDraw(this, item.drop, now);
        item.customDraw = item.drop = null;
      } else if (item.kind === 'drop') {
        this.drawGroundDrop(item.drop, now, serverNowMs);
      } else if (item.kind === 'stall') {
        if (this.#drawWorldStall(item.drop) !== false) drawnStalls?.add(item.drop);
      } else if (item.kind === 'vfx') {
        this.#drawSkillVfxItem(item.drop, now, this.left, this.top, right, bottom);
      } else if (item.kind === 'surface') {
        const ringPos = item.ringFoot ?? item.foot;
        if (item.foot) {
          this.quad(this.colors.get('shadow'), item.foot.x - 10, item.foot.y, 20, 3, 0, 0, 1, 1, this.hooks.fadeShadow ? item.alpha : 1);
        }
        if (item.selectedRing && ringPos) {
          this.quadRing(ringPos.x, ringPos.y + 1, 16, 7, 1.0, 0.94, 0.47, 0.92);
        }
        if (item.outlineTexture) {
          const outline = item.outline;
          if(outline.gpu) {
            this.quad(item.outlineTexture,outline.x,outline.y,outline.w,outline.h,0,0,1,1,
              item.alpha * (outline.opacity ?? 1), ...outline.tint);
          } else this.quad(item.outlineTexture, outline.x, outline.y, outline.w, outline.h, 0, 0, 1, 1, item.alpha);
        }
        this.quad(
          item.surfaceTex,
          item.x,
          item.y,
          item.w,
          item.h,
          item.surfaceU0,
          item.surfaceV0,
          item.surfaceU1,
          item.surfaceV1,
          item.alpha,
          item.tint ? item.tint[0] : 1,
          item.tint ? item.tint[1] : 1,
          item.tint ? item.tint[2] : 1,
        );
        this.drawnSprites++;
        if (item.entryOwner && item.surfaceTex && item.alpha > 0) entryFrame.owner = true;
        if (item.shieldKind >= 0 && ringPos) {
          const sr = item.shieldKind === 0 ? 0.42 : item.shieldKind === 1 ? 0.58 : 1.0;
          const sg = item.shieldKind === 0 ? 0.85 : item.shieldKind === 1 ? 0.52 : 0.79;
          const sb = item.shieldKind === 0 ? 1.0 : item.shieldKind === 1 ? 1.0 : 0.35;
          this.quadRing(ringPos.x, ringPos.y - 24, 21, 30, sr, sg, sb, 0.78);
        }
      } else if (item.kind === 'actorFallback') {
        this.quad(this.colors.get('shadow'), item.x - 10, item.y, 20, 3);
        if (item.selectedRing) {
          this.quadRing(item.x, item.y + 1, 16, 7, 1.0, 0.94, 0.47, 0.92);
        }
        const cr = item.isOwner ? 0.36 : 0.88;
        const cg = item.isOwner ? 0.84 : 0.48;
        const cb = item.isOwner ? 0.56 : 0.38;
        this.quadSolid(item.x - 7, item.y - 30, 14, 30, cr, cg, cb, 0.9 * item.alpha);
        this.drawnSprites++;
        if (item.shieldKind >= 0) {
          const sr = item.shieldKind === 0 ? 0.42 : item.shieldKind === 1 ? 0.58 : 1.0;
          const sg = item.shieldKind === 0 ? 0.85 : item.shieldKind === 1 ? 0.52 : 0.79;
          const sb = item.shieldKind === 0 ? 1.0 : item.shieldKind === 1 ? 1.0 : 0.35;
          this.quadRing(item.x, item.y - 24, 21, 30, sr, sg, sb, 0.78);
        }
      } else {
        if (item.foot) {
          this.quad(this.colors.get('shadow'), item.foot.x - 10, item.foot.y, 20, 3);
          if (item.selectedRing) {
            this.quadRing(item.foot.x, item.foot.y + 1, 16, 7, 1.0, 0.94, 0.47, 0.92);
          }
        }
        const beforeSprite = this.drawnSprites;
        this.sprite(
          item.frame,
          item.x,
          item.y,
          item.alpha,
          item.priority,
          item.paletteId,
          item.paletteRow,
          item.tint,
        );
        if (item.entryOwner && item.alpha > 0 && this.drawnSprites > beforeSprite) entryFrame.owner = true;
        if (item.shieldKind >= 0 && item.foot) {
          // 3-color shield aura (`0` = cyan absorb, `1` = violet-blue mana shield, `2` = gold reflect)
          const sr = item.shieldKind === 0 ? 0.42 : item.shieldKind === 1 ? 0.58 : 1.0;
          const sg = item.shieldKind === 0 ? 0.85 : item.shieldKind === 1 ? 0.52 : 0.79;
          const sb = item.shieldKind === 0 ? 1.0 : item.shieldKind === 1 ? 1.0 : 0.35;
          this.quadRing(item.foot.x, item.foot.y - 24, 21, 30, sr, sg, sb, 0.78);
        }
      }
    }

    for (const v of options.vfx ?? []) {
      if ((v?.layer ?? 'overhead') === 'overhead') {
        this.#drawSkillVfxItem(v, now, this.left, this.top, right, bottom);
      }
    }
    if (options.expressions?.length) {
      this.#drawExpressionBubbles(options.expressions, actorDetails, this.left, this.top, right, bottom);
    }
    let autoStallLabels = null;
    if (allStalls.length) {
      const existingSignIds = new Set();
      for (const lbl of overlay?.labels ?? []) {
        if (lbl?.kind === 'stall-sign' && lbl.stallId != null) existingSignIds.add(lbl.stallId);
      }
      for (const stall of allStalls) {
        if (!stall?.title || !Number.isFinite(stall.x) || !Number.isFinite(stall.y)) continue;
        const sid = stall.id ?? stall.ownerPlayerId ?? null;
        if (sid != null && existingSignIds.has(sid)) continue;
        const style = this.hooks.stallLabel?.(stall, drawnStalls.has(stall));
        if (style === false) continue;
        if (sid != null) existingSignIds.add(sid);
        if (!autoStallLabels) autoStallLabels = [];
        autoStallLabels.push({
          kind: 'stall-sign',
          stallId: sid,
          text: stall.title,
          x: stall.x,
          y: stall.y + (stall.signOffsetY ?? -52),
          r: 1.0,
          g: 0.94,
          b: 0.72,
          alpha: 1,
          scale: 0.95,
          pill: true,
          ...style,
        });
      }
    }
    this.#drawWorldOverlay(overlay, this.left, this.top, right, bottom, now, actorDetails, autoStallLabels);
    this.hooks.afterOverlay?.(this, options, now);
    this.flush();
    this.#pruneActorSurfaceTextures();
    this.cache.endFrame();
    this.cache.evictIfNeeded();
    const cache=this.cache;
    if (this.trimAfterCut || (this.frame>=this.coldCheck && cache.residentBytes>cache.maxBytes)) {
      // Retire old maps only after the new view has identified its working set.
      const target=this.trimAfterCut ? Math.min(cache.maxBytes/2,cache.targetBytes) : cache.targetBytes;
      const trimmed=cache.trimCold(target,16);
      this.trimAfterCut=this.trimAfterCut && trimmed===16 && cache.residentBytes>target;
      this.coldCheck=this.frame+(trimmed ? 1 : 12);
    }
    this.#streamAhead(position,now,options,bounds);
  }
}
