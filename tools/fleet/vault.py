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

from agent import require, sha, sync
import fleet

BLOCK = 65536
STABLE_BLOCK = 80*1024
MAX_SIZE = 40*1024**2+512
# At most one short run before each independent >=16 KiB record,
# plus the envelope, last short run and digest.
MAX_BLOCKS = 2*(MAX_SIZE//16384)+4
MAX_INDEX = 512+MAX_BLOCKS*71
KEEP = 24


class Busy(OSError):
    """The game host explicitly yielded the link to foreground traffic."""


class Unavailable(OSError):
    """A voter snapshot or pinned export is temporarily unavailable."""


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
            headers={"Authorization":"Bearer "+secret,"Origin":"http://127.0.0.1:"+port}
            if op in ("archive","archive-block"):
                headers["X-Infinite-Archive"]="stable"
            conn.request("GET" if body is None else "POST","/api/"+op,body,headers=headers)
            r=conn.getresponse()
            if r.status==429:
                raise Busy("游戏服出口繁忙")
            if r.status in (409,503):
                raise Unavailable("存档副本尚未达成一致或本次导出已过期")
            require(r.status==200,"存档副本未达成一致或 SSH 隧道不可用")
            limit={"archive":MAX_INDEX,"archive-block":STABLE_BLOCK}.get(op,BLOCK)
            size=r.length
            require(size is not None and 0<size<=limit,"备份响应异常")
            data=r.read()
            if op=="archive":
                stable=r.getheader("X-Infinite-Archive")=="stable"
                require(data.startswith(b"IEB2 " if stable else b"IEB1 "),"备份协议不匹配")
            return data
        finally:
            conn.close()
    return pull


def parse_index(raw,group,lane):
    require(0<len(raw)<=MAX_INDEX and raw.count(b"\n")<=MAX_BLOCKS+1,"分块清单过大")
    lines=raw.decode("ascii").splitlines()
    fields=lines[0].split() if lines else []
    require(len(fields)==9 and fields[0] in ("IEB1","IEB2") and fields[1]==group,"备份格式错误")
    tag,_,manifest,n,history,index,seq,size,want=fields
    require(sha(manifest) and re.fullmatch("[0-9a-f]{32}",history) and
            index==str(lane) and re.fullmatch("[2-8]",n) and re.fullmatch("[0-9]{1,20}",seq)
            and int(seq)<2**64 and re.fullmatch("[0-9]{1,8}",size) and 0<int(size)<=MAX_SIZE,
            "分线或分块清单错误")
    size=int(size)
    row=dict(seq=int(seq),digest=sha(want),blocks=[])
    if tag=="IEB2":
        require(1<=len(lines)-1<=MAX_BLOCKS,"稳定分块数量异常")
        row["sizes"]=[]
        for line in lines[1:]:
            length,_,key=line.partition(" ")
            require(re.fullmatch("[1-9][0-9]{0,4}",length) and int(length)<=STABLE_BLOCK,
                    "稳定分块长度异常")
            row["sizes"].append(int(length))
            row["blocks"].append(sha(key))
        require(sum(row["sizes"])==size,"稳定分块总长异常")
    else:
        require(len(lines)-1==(size+BLOCK-1)//BLOCK,"固定分块数量异常")
        row["blocks"]=[sha(k) for k in lines[1:]]
    # The original IEB1 prefix binds upgrades, saved generations and exports.
    return "IEB1 "+" ".join(fields[1:5]),int(n),size,row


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

    @staticmethod
    def point(item,identity):
        return dict(at=item["start"],identity=identity,
                    digest=digest("\n".join(r["digest"] for r in item["lanes"]).encode()))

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
            yield self.point(item,identity)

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
                        isinstance(lane["blocks"],list) and 1<=len(lane["blocks"])<=MAX_BLOCKS and
                        all(sha(k) for k in lane["blocks"]),"备份分块清单异常")
                if "sizes" in lane:
                    sizes=lane["sizes"]
                    require(isinstance(sizes,list) and len(sizes)==len(lane["blocks"]) and
                            all(type(n) is int and 0<n<=STABLE_BLOCK for n in sizes)
                            and sum(sizes)<=MAX_SIZE,"备份分块长度异常")
                else:
                    require(len(lane["blocks"])<=641,"固定分块清单异常")
        return entries

    def store(self,key,data):
        require(digest(data)==key,"备份分块摘要异常")
        require(shutil.disk_usage(self.root).free>64*1024**2+len(data),"请检查资源服剩余磁盘空间")
        with tempfile.NamedTemporaryFile(dir=self.blocks,delete=False) as tmp:
            tmp.write(data)
            tmp.flush()
            os.fsync(tmp.fileno())
        Path(tmp.name).replace(self.blocks/key)

    def reuse_fixed(self,prior,key,offset,length,size):
        # During an upgrade, try both the unchanged prefix and the suffix
        # shifted by a header/record edit. Only the NEW digest can admit bytes.
        keys=prior["blocks"]
        last=self.blocks/keys[-1]
        if last.is_symlink() or not last.is_file():
            return False
        tail=last.stat().st_size
        if not 0<tail<=BLOCK:
            return False
        old_size=(len(keys)-1)*BLOCK+tail
        for start in dict.fromkeys((offset+old_size-size,offset)):
            if not 0<=start<=old_size-length:
                continue
            first,skip=divmod(start,BLOCK)
            end=(start+length+BLOCK-1)//BLOCK
            data=bytearray()
            for i in range(first,end):
                path=self.blocks/keys[i]
                if path.is_symlink() or not path.is_file() or path.stat().st_size>BLOCK:
                    break
                data.extend(path.read_bytes())
            candidate=data[skip:skip+length]
            if len(candidate)==length and digest(candidate)==key:
                self.store(key,candidate)
                return True
        return False

    def verify(self,item):
        prefix=item["prefix"].split(" ")
        histories=[]
        require(len(prefix)==5 and prefix[:2]==["IEB1",self.group] and
                sha(prefix[2]) and re.fullmatch("[0-9a-f]{32}",prefix[4]) and
                2<=len(item["lanes"])<=8 and prefix[3]==str(len(item["lanes"])),"组号或分线不一致")
        for lane,row in enumerate(item["lanes"]):
            check=hashlib.sha256()
            total=0
            for i,key in enumerate(row["blocks"]):
                path=self.blocks/sha(key)
                require(not path.is_symlink() and path.is_file(),"损坏的分块")
                length=path.stat().st_size
                total+=length
                valid=(length==row["sizes"][i] if "sizes" in row else 0<length<=BLOCK)
                require(valid and total<=MAX_SIZE,"备份分块长度异常")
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

    def capture(self,pull,pause=time.sleep,progress=None):
        with self.locked():
            saved=self.generations()
            previous=saved[0] if saved else None
            # Retain up to one interrupted full batch, bounding both bytes
            # and inodes even if block sizes vary. Published blocks stay pinned.
            live={k for entry in saved for r in entry["lanes"] for k in r["blocks"]}
            abandoned=[p for p in self.blocks.iterdir() if p.name not in live and
                       re.fullmatch("[0-9a-f]{64}",p.name) and p.is_file()]
            space=8*MAX_SIZE
            for i,path in enumerate(sorted(abandoned,key=lambda p:p.stat().st_mtime,reverse=True)):
                space-=path.stat().st_size
                if i>=8*MAX_BLOCKS or space<0:
                    path.unlink()
            item=dict(start=int(time.time()),lanes=[],sent=0,reused=0)
            started=time.monotonic()
            count=0
            legacy=False

            def report(stage):
                if progress:
                    elapsed=time.monotonic()-started
                    rate=int(item["sent"]/elapsed) if elapsed>=1 else 0
                    progress(dict(stage=stage,lane=lane+1,count=count,legacy=legacy,
                                  remaining=remaining,rate=rate,sent=item["sent"],reused=item["reused"]))

            def fetch(op,body):
                for attempt in range(4):
                    try:
                        return pull(op,body)
                    except (OSError,http.client.HTTPException) as error:
                        busy=isinstance(error,Busy)
                        if isinstance(error,Unavailable):
                            report("index")
                        else:
                            report("paused" if busy else "retry")
                        if attempt==3:
                            raise
                        pause(2**(attempt+1) if busy else 1+attempt)
                        report("index" if op=="archive" else "transfer")

            for lane in range(8):
                remaining=0
                report("index")
                raw=fetch("archive",self.group+"/"+str(lane))
                prefix,count,size,row=parse_index(raw,self.group,lane)
                require(prefix==item.setdefault("prefix",prefix),"备份期间拓扑发生变化")
                if previous:
                    require(prefix==previous["prefix"] and len(previous["lanes"])==count and
                            row["seq"]>=previous["lanes"][lane]["seq"],
                            "历史或进度回退，已保留旧备份")
                legacy="sizes" not in row
                # Plan just this lane. The sender pins one image at a time.
                missing={}
                prior=previous["lanes"][lane] if previous and not legacy else None
                offset=0
                for i,key in enumerate(row["blocks"]):
                    length=min(BLOCK,size-i*BLOCK) if legacy else row["sizes"][i]
                    start=offset
                    offset+=length
                    if key in missing:
                        require(missing[key][1]==length,"重复分块长度异常")
                        continue
                    path=self.blocks/key
                    if (not path.is_symlink() and path.is_file() and path.stat().st_size==length
                            and digest(path.read_bytes())==key):
                        continue
                    if prior and "sizes" not in prior and self.reuse_fixed(prior,key,start,length,size):
                        continue
                    missing[key]=(i,length)
                    remaining+=length
                item["reused"]+=size-remaining
                report("transfer")
                for key,(i,length) in missing.items():
                    data=fetch("archive-block",row["digest"]+"/"+str(i))
                    require(len(data)==length,"不完整的备份分块")
                    self.store(key,data)
                    item["sent"]+=length
                    remaining-=length
                    report("transfer")
                    # Legacy hosts ignore the layout header and do not pace.
                    if legacy:
                        pause(length/32000)
                item["lanes"].append(row)
                if lane+1==count:
                    break
            report("verify")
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

    def export(self,folder,generation=0,*,host=None):
        # Pin the selected catalogue only while copying. A concurrent capture
        # can keep downloading, and need not wait for the rehearsal to boot.
        with self.publication() if host is not None else self.locked():
            entries=self.generations()
            require(0<=generation<len(entries),"没有这次备份")
            item=entries[generation]
            identity=self.verify(item)
            if host is not None:
                require(host["group"]==self.group and identity==host["backupId"] and
                        len(item["lanes"])==len(host["slots"]),"演练备份与首机存档不符")
                require(type(item.get("finish")) is int and 0<item["start"]<=item["finish"]<=time.time(),
                        "演练备份时间异常")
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
            return item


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
