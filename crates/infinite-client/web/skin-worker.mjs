import {readSkinClip,prepareSkin} from './skin-clip.mjs';

self.onmessage=async ({data:{buffer,animation,fps}})=>{
  try {
    const clip=readSkinClip(buffer,animation);
    const asset=await prepareSkin(clip,{fps,yieldTask:()=>{}});
    const buffers=new Set([clip.positions,clip.normals,clip.weights,clip.joints,
      clip.indices,asset.ordered,asset.rows].map(array=>array.buffer));
    self.postMessage({asset},[...buffers]);
  } catch (error) {
    self.postMessage({error:error.message || 'Invalid skin'});
  }
};
