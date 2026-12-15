#!/usr/bin/python3
"""Resource-host backups. Pull agreed, independent lane images over the local SSH tunnel."""
from contextlib import contextmanager
import argparse
import shutil
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import tempfile
import time

from agent import require, sha, sync, TRANSIENT
import fleet

BLOCK = 65536
KEEP = 24


def digest(data):
    return hashlib.sha256(data).hexdigest()


def tunnel(portal):
    path=portal/"starter.link"
    require(not path.is_symlink() and not path.stat().st_mode & 0o077, "请保护单机管理入口文件")
    port,secret=path.read_text().strip().split("/")
    require(0<int(port)<65536 and int(sha(secret),16), "入口参数有误")
    def pull(op,body):
        conn=http.client.HTTPConnection("127.0.0.1",int(port),timeout=12)
        try:
            conn.request("GET" if body is None else "POST","/api/"+op,body,headers={
                "Authorization":"Bearer "+secret,"Origin":"http://127.0.0.1:"+port})
            r=conn.getresponse()
            require(r.status==200,"存档副本未达成一致或 SSH 隧道不可用")
            data=r.read(BLOCK+1)
            require(0<len(data)<=BLOCK,"备份响应异常")
            return data
        finally:
            conn.close()
    return pull


class Vault:
    def __init__(self,config,folder=None):
        if folder is None:
            cfg=json.loads(config.read_text())
            folder=config.resolve().parent
        else:
            cfg=config
            folder=folder.resolve(strict=True)
        self.group=cfg["group"]
        require(re.fullmatch("[0-9a-f]{12}",self.group) and str(cfg.get("starter")) in cfg["nodes"],
                "需要单机存档组")
        public=Path(cfg["public"]).resolve(strict=True)
        self.public=public
        self.root=folder/"backups"/self.group
        require(public not in (self.root,*self.root.parents) and self.root not in public.parents and self.root.resolve()==self.root,
                "备份目录必须在私有位置")
        self.blocks=self.root/"blocks"
        self.blocks.mkdir(mode=0o700,parents=True,exist_ok=True)
        require(self.blocks.resolve()==self.blocks, "异常的备份路径")
        self.path=self.root/"generations.json"

    @contextmanager
    def locked(self):
        with (self.root/"backup.lock").open("a") as f:
            fcntl.flock(f,fcntl.LOCK_EX|fcntl.LOCK_NB)
            yield

    @contextmanager
    def publication(self,exclusive=False):
        # A switch may use a verified generation while the next one downloads.
        # Only replacing the catalogue and pruning its blocks must wait.
        with (self.root/"publication.lock").open("a") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH)
            yield

    @contextmanager
    def release_point(self,host):
        with self.publication():
            entries=self.generations()
            require(entries,"尚无完整异地备份")
            item=entries[0]
            require(len(item["lanes"])==len(host["slots"]),"备份分线不完整")
            identity=self.verify(item)
            require(identity==host.get("backupId"),"备份与主机存档历史或配置不一致")
            require(type(item.get("finish")) is int and item["start"]<=item["finish"]<=time.time(),
                    "备份时间异常")
            require(0<=time.time()-item["start"]<=300,"异地备份超过五分钟，请等待新备份")
            yield dict(at=item["start"],identity=identity,
                       digest=digest("\n".join(r["digest"] for r in item["lanes"]).encode()))

    def generations(self):
        if not self.path.exists():
            return []
        entries=json.loads(self.path.read_text())
        require(isinstance(entries,list) and 0<len(entries)<=KEEP,"备份目录异常")
        for g in entries:
            require(isinstance(g,dict) and isinstance(g["prefix"],str) and
                    g["prefix"].split()[:2]==["IEB1",self.group] and
                    type(g["start"]) is int and isinstance(g["lanes"],list) and
                    2<=len(g["lanes"])<=8,"备份清单异常")
            for lane in g["lanes"]:
                require(isinstance(lane,dict) and type(lane["seq"]) is int and
                        isinstance(lane["blocks"],list) and 1<=len(lane["blocks"])<=641 and
                        all(sha(k) for k in lane["blocks"]),"备份分块清单异常")
        return entries

    def store(self,key,data):
        require(digest(data)==key,"备份分块摘要异常")
        require(shutil.disk_usage(self.root).free>64*1024**2+len(data),"请检查资源服剩余磁盘空间")
        with tempfile.NamedTemporaryFile(dir=self.blocks,delete=False) as tmp:
            tmp.write(data)
            tmp.flush()
            os.fsync(tmp.fileno())
        Path(tmp.name).replace(self.blocks/key)

    def verify(self,item):
        prefix=item["prefix"].split(" ")
        histories=[]
        require(len(prefix)==5 and prefix[:2]==["IEB1",self.group] and
                sha(prefix[2]) and re.fullmatch("[0-9a-f]{32}",prefix[4]) and
                2<=len(item["lanes"])<=8 and prefix[3]==str(len(item["lanes"])),"组号或分线不一致")
        for lane,row in enumerate(item["lanes"]):
            check=hashlib.sha256()
            for i,key in enumerate(row["blocks"]):
                path=self.blocks/sha(key)
                require(not path.is_symlink() and path.is_file() and 0<path.stat().st_size<=BLOCK,"损坏的分块")
                data=path.read_bytes()
                require(digest(data)==key,"备份校验未通过")
                if i==0:
                    header,sep,_=data.partition(b"\n")
                    h=header.decode("ascii").split(" ")
                    require(sep and h[:5]==prefix and len(h)==10 and h[5]==str(lane)
                            and re.fullmatch("[0-9a-f]{32}",h[6]) and h[7]==str(row["seq"])
                            and 0<=row["seq"]<2**64 and h[8].isdigit() and 0<int(h[8])<2**128
                            and sha(h[9]),"存档头不匹配")
                    histories.append(h[6])
                check.update(data)
            require(row["blocks"] and check.hexdigest()==row["digest"],"分线摘要异常")
        return digest(" ".join(prefix+histories).encode("ascii"))

    def capture(self,pull,pause=time.sleep):
        with self.locked():
            saved=self.generations()
            previous=saved[0] if saved else None
            # Bound space used by abandoned attempts without deleting any
            # block referenced by a published generation. Keep recent partials.
            live={k for entry in saved for r in entry["lanes"] for k in r["blocks"]}
            abandoned=[p for p in self.blocks.iterdir() if p.name not in live and
                       re.fullmatch("[0-9a-f]{64}",p.name) and p.is_file()]
            if len(abandoned)>8*641:
                for path in sorted(abandoned,key=lambda p:p.stat().st_mtime,reverse=True)[8*641:]:
                    path.unlink()
            item=dict(start=int(time.time()),lanes=[],sent=0)
            count=8
            for lane in range(8):
                for attempt in range(4):
                    try:
                        lines=pull("archive",self.group+"/"+str(lane)).decode("ascii").splitlines()
                        break
                    except TRANSIENT:
                        if attempt==3:
                            raise
                        pause(1+attempt)
                fields=lines[0].split() if lines else []
                require(len(fields)==9 and fields[:2]==["IEB1",self.group],"备份格式错误")
                _,_,manifest,n,history,index,seq,size,want=fields
                require(sha(manifest) and re.fullmatch("[0-9a-f]{32}",history) and
                        index==str(lane) and 2<=int(n)<=8 and int(seq)>=0 and
                        0<int(size)<=40*1024**2+512 and len(lines)-1==(int(size)+BLOCK-1)//BLOCK,
                        "分线或分块清单错误")
                count=int(n)
                prefix=" ".join(fields[:5])
                require(prefix==item.setdefault("prefix",prefix),"备份期间拓扑发生变化")
                if previous:
                    require(prefix==previous["prefix"] and len(previous["lanes"])==count and
                            int(seq)>=previous["lanes"][lane]["seq"],
                            "历史或进度回退，已保留旧备份")
                keys=[sha(k) for k in lines[1:]]
                row=dict(seq=int(seq),digest=sha(want),blocks=keys)
                for i,key in enumerate(keys):
                    path=self.blocks/key
                    if (not path.is_symlink() and path.is_file() and path.stat().st_size<=BLOCK
                            and digest(path.read_bytes())==key):
                        continue
                    data=pull("archive-block",want+"/"+str(i))
                    require(len(data)==min(BLOCK,int(size)-i*BLOCK),"不完整的备份分块")
                    self.store(key,data)
                    item["sent"]+=len(data)
                    # Limit sustained backup payload to 256 kbit/s on a 5 Mbit/s uplink.
                    pause(len(data)/32000)
                item["lanes"].append(row)
                if lane+1==count:
                    break
            self.verify(item)
            sync(self.blocks)
            item["finish"]=int(time.time())
            if previous and previous["lanes"]==item["lanes"]:
                saved=saved[1:]
            current=[item]+saved[:KEEP-1]
            with self.publication(exclusive=True):
                fleet.save(self.path,current)
                live={k for entry in current for r in entry["lanes"] for k in r["blocks"]}
                for path in self.blocks.iterdir():
                    if re.fullmatch("[0-9a-f]{64}",path.name) and path.name not in live and path.is_file():
                        path.unlink()
            return item

    def export(self,folder,generation=0):
        with self.locked():
            entries=self.generations()
            require(0<=generation<len(entries),"没有这次备份")
            item=entries[generation]
            self.verify(item)
            require(not folder.exists() and not folder.is_symlink(),"只允许导出到新目录")
            require(self.public not in (folder.resolve(),*folder.resolve().parents),"不能导出到公开目录")
            folder.parent.mkdir(mode=0o700,parents=True,exist_ok=True)
            with tempfile.TemporaryDirectory(dir=folder.parent) as tmp:
                root=Path(tmp)
                files=[]
                for i,row in enumerate(item["lanes"]):
                    name=root/f"{i}.ieb"
                    with name.open("xb") as f:
                        for key in row["blocks"]:
                            f.write((self.blocks/key).read_bytes())
                        f.flush()
                        os.fsync(f.fileno())
                    require(digest(name.read_bytes())==row["digest"],"导出校验失败")
                    files.append(row["digest"])
                with (root/"index").open("x") as f:
                    f.write("\n".join([item["prefix"],*files])+"\n")
                    f.flush()
                    os.fsync(f.fileno())
                sync(root)
                root.rename(folder)
                sync(folder.parent)


def main():
    os.umask(0o077)
    p=argparse.ArgumentParser()
    p.add_argument("--config",type=Path,default=Path("fleet.json"))
    sub=p.add_subparsers(dest="op",required=True)
    sub.add_parser("capture").add_argument("portal",type=Path)
    sub.add_parser("list")
    out=sub.add_parser("export")
    out.add_argument("destination",type=Path)
    out.add_argument("--generation",type=int,default=0)
    args=p.parse_args()
    vault=Vault(args.config)
    if args.op=="capture":
        item=vault.capture(tunnel(args.portal))
        print("已校验",len(item["lanes"]),"条分线，新增",item["sent"],"字节")
    elif args.op=="export":
        vault.export(args.destination,args.generation)
        print("导出完成，仅用于原机已永久隔离后的空白新目录")
    else:
        for i,g in enumerate(vault.generations()):
            print(i,time.strftime("%Y-%m-%d %H:%M:%S",time.localtime(g["start"])),
                  [r["seq"] for r in g["lanes"]])


if __name__=="__main__":
    main()
