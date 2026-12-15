// Reproducible mixed-atlas WebGL2 workload. No external images or game data.
import { finish, stage } from '../web/staging.mjs';

export function crowdScene(count = 100, markers = false) {
  const rawTextures = {};
  const sets = [];
  for (let i=0;i<8;i++) {
    const texture='layer-'+i, indexed=i%3===1, semantic=i%3===2;
    const bytes=new Uint8Array(32*32*(indexed?1:4));
    for(let j=0;j<1024;j++) {
      // The optional faceted tokens keep the four layers and full quad
      // extents while leaving the ground visible between actors.
      const layer=i%4, x=j%32-16+layer, y=Math.floor(j/32)+i%3;
      if (markers) {
        const span=y<10 ? y*0.75 : 6+(y-10)*0.14;
        if (y<1 || y>29 || Math.abs(x)>span || (layer===1 && y>10) ||
            (layer===2 && (y<10 || x<1)) || (layer===3 && y!==12 && y!==26)) continue;
      }
      const value=markers ? (x<0?48:96)+i*13 : (i*33+j%23)%255+1;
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

// A deterministic 16,384 x 16,384 world. The same route can be run with
// spatialIndex=false to compare against a complete traversal.
export function landscape(spatialIndex = true, markers = false) {
  return finish(landscapeSteps(spatialIndex, markers));
}

export function prepareLandscape(spatialIndex = true, markers = false, options) {
  return stage(landscapeSteps(spatialIndex, markers), options);
}

function* landscapeSteps(spatialIndex, markers) {
  const {scene,options} = crowdScene(100,markers);
  scene.spatialIndex = spatialIndex;
  scene.clampCameraBounds = false;
  scene.groundImages = [];
  scene.decor = [];
  scene.visualChunks = [];
  scene.decorAssets = {
    boulder:[{texture:'stone',x:0,y:0,w:8,h:8,offX:-4,offY:-6}],
    light:[{texture:'stone',x:0,y:0,w:8,h:8,offX:-6,offY:-4},
           {texture:'stone',x:0,y:0,w:8,h:8,offX:9,offY:-14}],
  };
  for (const [name,rgba] of [['earth',[23,54,54,255]],['moss',[25,59,55,255]],['stone',[87,148,124,165]]]) {
    const bytes=new Uint8Array(8*8*4);
    for (let i=0;i<64;i++) {
      bytes.set(rgba,i*4);
      if (name==='stone' && (i%8-3.5)**2+(Math.floor(i/8)-3.5)**2>13) bytes[i*4+3]=0;
    }
    scene.rawTextures[name]={width:8,height:8,bytes};
  }
  for (let y=0;y<256;y++) for (let x=0;x<256;x++) {
    if (x===0) yield;
    const px=x*64+(y*7)%37, py=y*64+(x*13)%35;
    scene.decor.push({asset:(x+y)%5?'boulder':'light',x:px,y:py,depth:py,frameMs:160});
    if (x%4===0 && y%4===0) scene.groundImages.push({x:x*64,y:y*64,w:256,h:256,
      texture:(x+y)%8?'earth':'moss',linear:false});
    if (x%8===0 && y%8===0) scene.visualChunks.push({
      key:'test-v1/'+x+'/'+y,x:x*64,y:y*64,w:512,h:512,
    });
  }
  function move(x,y) {
    for(const actor of options.remotes) {
      actor.x+=x-scene.spawn.x;
      actor.y+=y-scene.spawn.y;
    }
    scene.spawn={x,y};
  }
  move(8192,8192);
  return {scene,options,move};
}

function spark(effect,index) {
  const {phase:t,heal}=effect;
  const angle=index*Math.PI/8+t, radius=9+24*t;
  return {x:Math.cos(angle)*radius,y:Math.sin(angle)*radius-20,
    radius:1.5,color:heal?0x5bf298:0xffcf68,alpha:0.9-0.6*t};
}

// Identical input for budget on/off and both camera modes. A fixed phase
// lets profilers replay the same dense spell sequence at any frame rate.
export function battleFrame(options,position,now,phase=now) {
  const bars=[], labels=[], vfx=[];
  const owner=options.owner, selected=options.remotes[45]?.id;
  const actors=[{id:owner,...position},...options.remotes];
  for (const [i,{id,x,y}] of actors.entries()) {
    const self=id===owner, target=id===selected;
    const t=((phase+i*91)%900)/900;
    const ratio=0.12+((i*17+57)%83)/100;
    bars.push({entityId:id,x,y:y-37,widthPx:self?64:40,ratio,
      r:self?0.18:target?1:0.82,g:self?1:target?0.76:0.4,b:self?0.84:0.25});
    labels.push({entityId:id,kind:'actor',x,y:y-44,pill:true,
      text:self?'自己':target?'锁定目标':'队员 '+i,r:self?0.4:1,g:target?0.8:1,b:self?0.94:0.56});
    const heal=i%5===3;
    labels.push({entityId:id,kind:heal?'healing':'damage',x,y:y-54-16*t,
      sourceId:target?owner:actors[(i+1)%actors.length].id,
      text:(heal?'+':'−')+(74+(71*i)%361),alpha:self||target?1:1-t*0.65,
      scale:self||target?1.9:1.35,r:heal?0.4:1,g:heal?1:self?0.32:0.86,b:0.45});
    const effect={x,y,sourceId:id,cosmetic:true,startedAt:now-t*900,durationMs:900};
    vfx.push({...effect,layer:'ground',kind:'ice-wave',scale:1.1,alpha:0.68});
    vfx.push({...effect,kind:heal?'star-heal':'firework-burst',scale:0.65,alpha:0.74});
    vfx.push({...effect,kind:'sparks',circleCount:16,phase:t,heal});
  }
  const {x,y}=position;
  vfx.push({x:x+22,y:y+3,kind:'firework-burst',sourceId:'p2',danger:true,radius:48,
    scale:0.9,startedAt:now-260,durationMs:620,tint:[1,0.21,0.08]});
  vfx.push({x:x-76+phase%720/10,y,kind:'fireball',sourceId:'p3',targetId:owner});
  const flights=[{x:x+22,y:y+3,blast:true,radius:48}];
  return {...options,sampleCircle:spark,worldOverlay:{...options.worldOverlay,selectedTargetId:selected,bars,labels,vfx,flights}};
}
