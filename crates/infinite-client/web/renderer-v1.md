# SpriteView rendering policies v1

[renderer.mjs](./renderer.mjs) exports `defineSpriteViewV1(options)`. It returns a
`SpriteView` subclass. Existing callers can continue to instantiate `SpriteView`
directly. The options are shallow-copied and frozen per class. Keep mutable
state per view or scene. Each callback is optional.

```js
import {defineSpriteViewV1} from './renderer.mjs';

const View = defineSpriteViewV1({
  groundDecor(scene, decor) {
    if (decor.layer === 'floor') return {depth:decor.depth ?? 0};
  },
  actorDepth(point) { return point.y; },
  labelStyle(label) {
    if (label.large) return {font:'16px serif', height:24, fill:'#ffeebb'};
  },
});
const prepared = await View.prepare(canvas);
const view = new View(canvas, scene, null, {}, {prepared});
view.draw(position, performance.now(), {owner, actorSurfaces});
```

Use the same class for shader preparation and construction. The fifth argument
and preparation are optional. A lost context rebuilds programs with the same
policies. Coordinates are logical world pixels unless otherwise noted.

## Textures, scenery and picking

* `bitmapLoader(cacheOptions, onUpload)` returns an async `(key, signal)`
  decoder. The cache owns the returned bitmap. Preserve cancellation.
  A per-instance fourth constructor argument `onBitmap(view, key, page, bitmap)`
  observes a decode synchronously before release. Do not retain or close that
  bitmap. For a separate decode call `view.decodeTexture(url, signal)` and close
  its result. `view.textureKey(url)` resolves the current cache key.
* `groundDecor(scene, decor, frames, keys)` runs at geometry setup. Return
  `{depth, decor?}` to draw a ground layer, `false` to suppress it, or nothing
  for regular depth sorting. Optional `keys.set(url, cacheKey)` aliases a
  texture for this scene. `hideGroundDecor(entry, options)` can hide it per
  draw. `preparedGroundDecor` and `preparedDecor` expose read-only views of
  the ground entries and original scene entries respectively.
* `loadDecorFrames(scene, signal)` may asynchronously return a resolver
  `(asset, frames) => replacements`. Each replacement has a `key` frame and
  optional `mid` frame for the second half of an animation interval.
  Include offsets on both frames. The base crop remains until both textures
  are ready. Changes of scene abort the request. `onDecorError(scene, error)`
  handles failures. `decorAlpha(entry, position, x, y, w, h, frameNumber)`
  sets opacity based on the original bounds.
* `view.sceneryCoversPoint(x, y, depth, test?)` checks foreground crops from
  the previous draw. The optional callback `(view, frame, u, v, paletteId,
  row) => boolean` receives normalized coordinates and defaults to the
  constructor option `testScenery`. Without a callback it uses crop bounds.

## Camera and actors

Draw options `cameraSmoothing`, `cameraDeltaSeconds`, `trackOwnerExactly`,
`boundCamera(point, bounds, width, height, zoom, bottomInset)` returning
`{point, scale}`, and `resolutionFor(width, height)` control tracking and
backing resolution. A positive resolution multiplier leaves logical picking
unchanged. Pass an output object `entryFrame` for the `ground` and `owner`
submission flags in the 2D pass.

* `actorDepth(point, id, cacheOptions)` returns a sort key.
  `actorStyle(options, id, alpha, flash, sample)` returns optional `alpha`
  and `flash` overrides. `fadeShadow` applies opacity to surface shadows.
* `view.prewarmActorSurface(id, surface)` uploads a canvas ahead of drawing.
  `surfaceKey(canvas, id)` can select a shared cache key. A surface with
  `atlas: {canvas, x, y, revision}` shares one texture by canvas and uses
  `width` and `height` for the physical crop, `x,y,w,h` for placement.
  Advance the revision whenever the canvas changes.
* Enable `actorOutlines` to consume an `actorOutlines` map keyed by actor ID
  in draw options. Each entry supplies a second surface or a GPU description
  `{gpu:true, maskWidth, maskHeight, range, tint, opacity, x, y, w, h}`.
  The mask samples the body at the requested dimensions with `range + 2`
  pixels of padding per side. Range is an integer from 1 to 10. Tint is
  normalized RGB. Optional `excludeOutlinePixel` is an RGBA byte tuple.

## Composition

* `drawDrop(view, drop, now, serverNow)` replaces the drop painter.
  `underlayDrops` places drops before ground effects. In that mode,
  `dropVisible(drop, bounds)` can reject offscreen drops.
* `collectSorted(options, bounds, submit)` queues additional objects
  synchronously with `submit(depth, data, draw)`. The engine calls
  `draw(view, data, now)` in ascending depth and stable insertion order.
  Bounds have `left, top, right, bottom`. `drawStall(view, stall)` returns
  true when drawn, false when hidden, or undefined to use the default.
  `stallLabel(stall, drawn)` returns label overrides or false to hide.
* `rotatedStyle(frame)` returns `{additive, onPresented}`. The renderer manages
  batch boundaries and calls the callback after a successful submission.
  `afterOverlay(view, options, now)` paints above text before the final flush.
* `labelStyle(label)` selects canvas text with `font, height, stroke, fill,
  lineWidth, pixelScale, alignTop`. Set `stroke` to false for fill only.
  `view.labelRegion(text, style)` gives `{u0,v0,u1,v1,w,h}` or null. Draw it
  immediately with `view.quad(view.labelTexture, ...)` before atlas recycling.
* Painters can use `view.texture(url, highPriority)`, `view.sprite(frame, x, y,
  alpha, highPriority, paletteId, row, tint)`, `view.quad(texture, x, y, w, h,
  u0, v0, u1, v1, alpha, r, g, b)` and `view.quadSolid(x,y,w,h,r,g,b,a)`.
  `effectFragment` is trusted application GLSL ES 3.00 source assigning
  `color` from `vUv` and `vColor`. Never accept source from untrusted data.
  Submit it via `view.effectQuad(x0,y0,x1,y1,u0,v0,u1,v1,r,g,b,a)`.
