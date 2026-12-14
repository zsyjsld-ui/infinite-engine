// Logical pixels are the simulation plane. Only rendering expands its second
// axis into scene depth. Camera angles are in degrees, height in scene units.
const radians = Math.PI / 180;
const finite = (...v) => v.every(Number.isFinite);
export class GroundView {
  constructor(options) { this.update(options); }

  update({ width, height, x, y, zoom = 1, yaw = 0, pitch = 30,
    depthRatio = 2, pixelsPerUnit = 1, halfWidth = 1024, halfHeight = 768,
    margin = 0, ownerX = x, ownerY = y }) {
    if (!finite(width, height, x, y, zoom, yaw, pitch, depthRatio, pixelsPerUnit,
                halfWidth, halfHeight, margin, ownerX, ownerY) ||
        Math.min(width, height, zoom, depthRatio, pixelsPerUnit) <= 0 ||
        pitch < 1 || pitch > 90 || margin < 0 || margin >= Math.min(halfWidth, halfHeight)) {
      throw new RangeError('Invalid ground camera');
    }
    const angle = yaw * radians;
    const c = Math.cos(angle), s = Math.sin(angle);
    const sin = pitch === 30 ? 0.5 : Math.sin(pitch * radians);
    const cos = Math.cos(pitch * radians);
    // Inverse-projected viewport extents at scale 1. Keep the player in the
    // server rectangle even while a follow camera lags or approaches an edge.
    const ex = (Math.abs(c) * width + Math.abs(s) * height / sin) / 2;
    const ey = (Math.abs(s) * width + Math.abs(c) * height / sin) / (2 * depthRatio);
    const hx = halfWidth - margin, hy = halfHeight - margin;
    const scale = Math.max(zoom, ex / hx, ey / hy);
    const dx = Math.max(0, hx - ex / scale), dy = Math.max(0, hy - ey / scale);
    this.x = Math.min(ownerX + dx, Math.max(ownerX - dx, x));
    this.y = Math.min(ownerY + dy, Math.max(ownerY - dy, y));
    this.width = width;
    this.height = height;
    this.zoom = zoom;
    this.effectiveZoom = scale;
    this.limited = scale > zoom + 1e-9;
    this.depthRatio = depthRatio;
    this.pixelsPerUnit = pixelsPerUnit;
    this.bounds = {left: this.x - ex / scale, right: this.x + ex / scale,
      top: this.y - ey / scale, bottom: this.y + ey / scale};
    this.eye = {x: s * cos, y: sin, z: c * cos};
    this.cosPitch = cos;
    const a = c * scale, b = s * sin * scale;
    const d = c * depthRatio * sin * scale, k = -s * depthRatio * scale;
    this.matrix = {a, b, c: k, d, tx: width / 2 - a * this.x - k * this.y,
      ty: height / 2 - b * this.x - d * this.y};
    this.det = a * d - b * k;
    return this;
  }

  screenPoint(x, y, elevation = 0, out = {}) {
    const m = this.matrix;
    out.x = m.a*x + m.c*y + m.tx;
    out.y = m.b*x + m.d*y + m.ty - elevation*this.pixelsPerUnit*this.effectiveZoom*this.cosPitch;
    return out;
  }

  // A vertical cylinder in scene units, anchored to the projected ground
  // point. Unknown extents must never discard a model or an attachment.
  actorVisible(point, bounds) {
    if (!bounds) return true;
    const {radius, minY = 0, maxY} = bounds;
    if (!Number.isFinite(radius) || radius < 0 || !Number.isFinite(minY) ||
        !Number.isFinite(maxY) || minY > maxY) return true;
    const scale = this.pixelsPerUnit * this.effectiveZoom;
    const rx = radius * scale + 1;
    const ry = radius * scale * this.eye.y + 1;
    const up = scale * this.cosPitch;
    return !(point.x < -rx || point.x > this.width + rx ||
      point.y - minY * up < -ry || point.y - maxY * up > this.height + ry);
  }

  worldPoint(x, y, elevation = 0) {
    const {a,b,c,d,tx,ty} = this.matrix;
    const u = x - tx, v = y - ty + elevation*this.pixelsPerUnit*this.effectiveZoom*this.cosPitch;
    return { x: (d*u - c*v)/this.det, y: (a*v - b*u)/this.det };
  }

  groundDirection(x, y) {
    const {a,b,c,d} = this.matrix;
    const u = d*x - c*y, v = a*y - b*x, n = Math.hypot(u,v);
    return n > 0 && Number.isFinite(n) ? {x:u/n, y:v/n} : {x:0,y:0};
  }

  scenePoint(x, y, elevation = 0) {
    return {x:x/this.pixelsPerUnit, y:elevation, z:y*this.depthRatio/this.pixelsPerUnit};
  }

  // The camera owns no gameplay information. An application may intersect
  // this ray with the current floor's walk surface and reject a miss.
  ray(x, y, distance = 850) {
    const p = this.worldPoint(x, y), q = this.scenePoint(p.x, p.y);
    const e = this.eye;
    return {origin:{x:q.x + distance*e.x, y:distance*e.y, z:q.z + distance*e.z},
      direction:{x:-e.x, y:-e.y, z:-e.z}};
  }

  // Include occluders in hits. A nearer wall, an inactive floor or an
  // entity outside the replicated interaction set must block the pick.
  pickSurface(x, y, surface, intersect, canInteract = () => false) {
    if (!finite(x, y) || x < 0 || y < 0 || x >= this.width || y >= this.height ||
        !Number.isSafeInteger(surface) || surface < 0) return null;
    const ray = this.ray(x, y);
    let first = null;
    for (const hit of intersect(ray)) {
      if (!Number.isFinite(hit.distance) || hit.distance < 0) return null;
      if (!first || hit.distance < first.distance ||
          (hit.distance === first.distance && hit.kind === 'blocker')) first = hit;
    }
    if (!first || first.surface !== surface ||
        !(first.kind === 'ground' || (first.kind === 'actor' && first.id != null && canInteract(first.id)))) return null;
    const elevation = ray.origin.y + first.distance * ray.direction.y;
    const point = this.worldPoint(x, y, elevation);
    const b = this.bounds;
    if (point.x < b.left || point.x > b.right || point.y < b.top || point.y > b.bottom) return null;
    return {...point, elevation, surface, kind:first.kind, id:first.id};
  }

  applyCamera(camera, distance = 850) {
    const o = this.ray(this.width / 2, this.height / 2, distance).origin;
    const center = this.scenePoint(this.x, this.y);
    const w = this.width / (2 * this.effectiveZoom * this.pixelsPerUnit);
    const h = w * this.height / this.width;
    Object.assign(camera, {left:-w, right:w, top:h, bottom:-h, zoom:1});
    camera.position.set(o.x, o.y, o.z);
    // Pin the screen up axis at the zenith too.
    const {a,b,c,d} = this.matrix;
    camera.up.set(-b, Math.hypot(a,c/this.depthRatio)*this.cosPitch, -d/this.depthRatio);
    camera.lookAt(center.x, center.y, center.z);
    camera.updateProjectionMatrix();
    camera.updateMatrixWorld();
  }
}

export function viewMove(view, dx, dy) {
  if (!view?.groundDirection) return {x:dx, y:dy};
  const {x,y} = view.groundDirection(dx,dy);
  return {x:Math.trunc(x*32767),y:Math.trunc(y*32767)};
}

// Picking may miss. Never retry a rejected surface against the plane behind it.
export function inputPoint(view,x,y) {
  return view.pickPoint ? view.pickPoint(x,y) : view.worldPoint(x,y);
}

export function actorDistanceSquared(point,actor) {
  if (point.surface != null) return point.kind==='actor' && point.id===actor.id ? 0 : Infinity;
  const dx=actor.x-point.x, dy=actor.y-20-point.y;
  return dx*dx+dy*dy;
}
