import { rasterGlyph, width, height } from './hud-glyphs.mjs';

self.onmessage=({data})=>{
  const ctx=new OffscreenCanvas(width,2*height).getContext('2d',{willReadFrequently:true});
  if (!ctx) return self.postMessage(null);
  const glyphs=data.map(({text,size})=>rasterGlyph(ctx,text,size));
  self.postMessage(glyphs,glyphs.filter(Boolean).map(g=>g.mask.buffer));
};
