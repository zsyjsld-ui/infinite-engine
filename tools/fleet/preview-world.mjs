// Disposable test scene. Only the player is a network session. The other
// mesh instances give the camera a visible scene even on an empty server.
import {crowdWorld} from '/world.mjs';

export function createApplicationExtension({view}) {
  const canvas=document.createElement('canvas');
  canvas.style.cssText='position:fixed;inset:0;width:100%;height:100%;z-index:1';
  document.body.append(canvas);
  const renderer=crowdWorld(canvas,{yaw:35,pitch:38});
  const render=renderer.render.bind(renderer);
  const remotes=Array.from({length:64},(_,i)=>({id:1000+i,x:0,y:0}));
  renderer.render=frame=>{
    for(let i=0;i<remotes.length;i++) {
      remotes[i].x=frame.ground.x+((i%8)-4)*44;
      remotes[i].y=frame.ground.y+((i>>3)-4)*23;
    }
    return render({...frame,options:{...frame.options,remotes}});
  };
  view.setWorldRenderer(renderer);
  return {dispose(){view.setWorldRenderer(null);canvas.remove()}};
}
