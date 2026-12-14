// Reproducible mixed-atlas WebGL2 workload. No external images or game data.
export function crowdScene(count = 100) {
  const rawTextures = {};
  const sets = [];
  for (let i=0;i<8;i++) {
    const texture='layer-'+i, indexed=i%3===1, semantic=i%3===2;
    const bytes=new Uint8Array(32*32*(indexed?1:4));
    for(let j=0;j<1024;j++) {
      const value=(i*33+j%23)%255+1;
      if(indexed) bytes[j]=value;
      else bytes.set(semantic?[value,160,j%4,255]:[value,180-i*13,35+i*18,155],4*j);
    }
    rawTextures[texture]={bytes,width:32,height:32,format:indexed?'indexed8':semantic?'indexed-v1':'actor-rgba'};
    const clip={texture,frameMs:100,framesPerDirection:1,directionAngles:[0],
      frames:[{texture,x:0,y:0,w:32,h:32,offX:-16+i%4,offY:-31+i%3}]};
    sets.push({idle:clip,walk:clip});
  }
  const palette=new Uint8Array(256*4*2);
  for(let i=1;i<512;i++) palette.set([i%256,120,255-i%256,i>255?200:135],i*4);
  const scene={mode:'battle',spawn:{x:320,y:200},cameraBounds:{left:0,top:0,right:640,bottom:400},
    gridWidth:20,gridHeight:25,tileIds:[],tiles:{},navigation:{columnWidth:32,rowHeight:16},
    rawTextures,palettes:{lut:{bytes:palette,rows:2}},
    paperdoll:{paletteId:'lut',bodies:{1:sets[0],2:sets[4]},hair:{1:sets[1],2:sets[5]},
      armors:{1:sets[2],2:sets[6]},weapons:{1:sets[3],2:sets[7]}}};
  const remotes=[], appearances=new Map(),owner='p0';
  for(let i=0;i<count;i++) {
    const id='p'+i, k=1+i%2;
    appearances.set(id,{model:k,style:k,armor:k,weapon:k,palette:i%2});
    if(i) remotes.push({id,x:135+i%10*39,y:90+Math.floor(i/10)*25});
  }
  return {scene,options:{owner,remotes,appearances,worldOverlay:{selectedTargetId:'p1',shields:new Map([['p3',1]])}}};
}

export function benchmark(SpriteView,canvas,count=100) {
  const {scene,options}=crowdScene(count);
  const view=new SpriteView(canvas,scene);
  const gl=view.gl;
  const samples=[];
  for(let i=0;i<36;i++) {
    const start=performance.now();
    view.draw(scene.spawn,i*16,options);
    if(i>=6) samples.push(performance.now()-start);
  }
  const pixels=new Uint8Array(canvas.width*canvas.height*4);
  gl.readPixels(0,0,canvas.width,canvas.height,gl.RGBA,gl.UNSIGNED_BYTE,pixels);
  samples.sort((a,b)=>a-b);
  return {pixels,draws:view.drawCalls,sprites:view.drawnSprites,submitMedianMs:samples[15],
    submitP95Ms:samples[28],error:gl.getError()};
}
