// Shared by the worker and the synchronous four-glyph fallback.
export const width=112, height=40;

export function rasterGlyph(ctx,text,size,scratch) {
  ctx.font='bold '+size+'px system-ui';
  ctx.textAlign='center';
  ctx.textBaseline='middle';
  ctx.lineWidth=3;
  const m=ctx.measureText(text);
  const w=Math.ceil(Math.max(m.actualBoundingBoxLeft,m.actualBoundingBoxRight))+5;
  const h=Math.ceil(Math.max(m.actualBoundingBoxAscent,m.actualBoundingBoxDescent))+5;
  if (!(w<=width/2 && h<=height/2)) return;
  ctx.clearRect(0,0,width,height*2);
  ctx.strokeText(text,width/2,height/2);
  ctx.fillText(text,width/2,height*1.5);
  // Only the two glyph rectangles are sampled. Keep the original pitch
  // between outline and fill and an aligned R8 row on every context.
  const cols=(2*w+7)&~7, rows=height+2*h;
  const left=(width-cols)/2, top=height/2-h;
  const data=ctx.getImageData(left,top,cols,rows).data;
  const mask=scratch ? scratch.subarray(0,cols*rows) : new Uint8Array(cols*rows);
  for (let i=0,j=3;i<mask.length;i+=4,j+=16) {
    mask[i]=data[j];
    mask[i+1]=data[j+4];
    mask[i+2]=data[j+8];
    mask[i+3]=data[j+12];
  }
  return {w,h,advance:m.width,cols,rows,left,top,mask};
}
