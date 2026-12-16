"""Build the two temporary scenes from the stock web client and WASM."""
import hashlib
import io
import shutil
import json
from pathlib import Path
import re
import struct
import sys
import zlib

HERE=Path(__file__).resolve().parent
BLOCK=512*1024


def pack(client,wasm,output,*,installed=False):
    """Copy an explicit list of public client files. Never copy a worktree."""
    web=client/"web"
    sources={"index.html":(client if installed else web)/"index.html","client.wasm":wasm,
             "world.mjs":client/("world.mjs" if installed else "examples/crowd-world.mjs")}
    sources.update({"web/"+p.name:p for p in web.glob("*.mjs") if re.fullmatch("[a-z0-9-]+[.]mjs",p.name)})
    if "web/app.mjs" not in sources:
        raise ValueError("missing client modules")
    output.mkdir(mode=0o700)
    (output/"web").mkdir()
    for name,path in sources.items():
        if not path.is_file() or path.is_symlink() or not 0<path.stat().st_size<=32*1024**2:
            raise ValueError("missing preview asset")
        shutil.copyfile(path,output/name)


def grid():
    # A high-contrast ground texture for the composited image check.
    def chunk(kind,body):
        return struct.pack(">I",len(body))+kind+body+struct.pack(">I",zlib.crc32(kind+body))
    pixels=b"".join(b"\0"+b"".join(b"\x32\x78\x32" if (x//8+y//8)%2 else b"\x5a\xa5\x5a"
                                     for x in range(128)) for y in range(128))
    return (b"\x89PNG\r\n\x1a\n"+chunk(b"IHDR",struct.pack(">IIBBBBB",128,128,8,2,0,0,0))+
            chunk(b"IDAT",zlib.compress(pixels))+chunk(b"IEND",b""))


def put(path,data):
    path.parent.mkdir(parents=True,exist_ok=True)
    path.write_bytes(data)


def prepare(jail):
    site=jail/"site"
    bundle=HERE/"preview-client"
    if bundle.is_dir():
        pack(bundle,bundle/"client.wasm",site,installed=True)
    else:
        repo=HERE.parent.parent
        pack(repo/"crates/infinite-client",repo/"target/wasm32-unknown-unknown/release/infinite_client.wasm",site)
    page=(site/"index.html").read_text("utf8")
    marker='<canvas id="world">'
    if page.count(marker)!=1:
        raise ValueError("missing player canvas")
    (site/"index.html").unlink()
    put(site/"web/preview-world.mjs",(HERE/"preview-world.mjs").read_bytes())
    collision=struct.pack("<4sHH6I",b"IMAP",1,3,16,16,768,192,0,0)+bytes(32)
    put(jail/"preview.map",collision)
    scene=dict(name="Preview",mapId=1,mode="battle",spawn=dict(x=40,y=40),
               cameraBounds=dict(left=0,top=0,right=1024,bottom=768),gridWidth=16,gridHeight=16,
               navigation=dict(columnWidth=48,rowHeight=12,blocked=[False]*256),
               tiles={},tileIds=[],decor=[],decorAssets={},
               groundImages=[dict(x=0,y=0,w=1024,h=768,texture="/grid.png")])
    def blocks(stream):
        keys=[]
        size=0
        while True:
            part=stream.read(BLOCK)
            if not part:
                break
            size+=len(part)
            key=hashlib.sha256(part).hexdigest()
            path=site/"assets/blocks"/key[:2]/(key+".bin")
            if not path.exists():
                put(path,part)
            keys.append(key)
        return dict(size=size,blocks=keys)

    def entry(data):
        return blocks(io.BytesIO(data))

    wasm=site/"client.wasm"
    with wasm.open("rb") as source:
        if source.read(4)!=b"\0asm":
            raise ValueError("invalid client module")
        source.seek(0)
        client=blocks(source)
    wasm.unlink()
    shared={"/client.wasm":client,"/map.bin":entry(collision),"/grid.png":entry(grid())}
    pins={}
    for mode in ("classic","3d"):
        if mode=="3d":
            scene["applicationModule"]="/web/preview-world.mjs"
        files=dict(shared)
        files["/scene.json"]=entry(json.dumps(scene).encode())
        raw=json.dumps(dict(format=1,files=files)).encode()
        key=hashlib.sha256(raw).hexdigest()
        url="assets/releases/"+key+".json"
        put(site/url,raw)
        tag='<meta name="infinite-assets" content="/'+url+'">'
        put(site/mode/"index.html",page.replace(marker,tag+marker).encode())
        pins[mode]=key
    return pins


if __name__=="__main__":
    if len(sys.argv)!=2:
        raise SystemExit("usage: preview_site.py NEW_DIRECTORY")
    repo=HERE.parent.parent
    pack(repo/"crates/infinite-client",repo/"target/wasm32-unknown-unknown/release/infinite_client.wasm",
         Path(sys.argv[1]))
