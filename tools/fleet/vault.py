#!/usr/bin/python3
"""Resource-host backups. Pull agreed, independent lane images over the local SSH tunnel."""
from contextlib import contextmanager
import argparse
import ctypes
import errno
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

from agent import Refused, require, sha, sync

BLOCK = 65536
STABLE_BLOCK = 80*1024
MAX_SIZE = 40*1024**2+512
# At most one short run before each independent >=16 KiB record,
# plus the envelope, last short run and digest.
MAX_BLOCKS = 2*(MAX_SIZE//16384)+4
MAX_INDEX = 512+MAX_BLOCKS*71
KEEP = 24
MAX_CATALOGUE = 112*1024**2
RESERVE = 64*1024**2


class Damaged(Refused):
    """The published catalogue or a required object cannot be trusted."""


class LowSpace(Refused):
    """A write would consume the resource host's emergency reserve."""


def atomic_file(path, data):
    # The caller holds the single capture lock and syncs the containing
    # directory before publishing references or reclaiming any old blocks.
    if shutil.disk_usage(path.parent).free<=RESERVE+len(data):
        raise LowSpace("请检查资源服剩余磁盘空间")
    tmp=path.parent/(".vault-"+path.name+".tmp")
    try:
        with tmp.open("xb") as out:
            os.fchmod(out.fileno(),0o600)
            out.write(data)
            out.flush()
            os.fsync(out.fileno())
        require(tmp.stat().st_size==len(data),"备份临时文件不完整")
        tmp.replace(path)
    finally:
        tmp.unlink(missing_ok=True)


def publish_export(root,folder):
    # Linux rename normally replaces an empty directory. A destination
    # created by another recovery while we copied must stay untouched.
    rename=getattr(ctypes.CDLL(None,use_errno=True),"renameat2",None)
    require(rename is not None,"系统不支持无覆盖导出")
    at_cwd,no_replace=-100,1
    if rename(at_cwd,os.fsencode(root),at_cwd,os.fsencode(folder),no_replace)!=0:
        error=ctypes.get_errno()
        raise OSError(error,os.strerror(error))


def encode(entries):
    return json.dumps(entries,sort_keys=True,separators=(",",":")).encode("ascii")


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
        self._paths(folder,public)

    @classmethod
    def replica(cls,folder,group):
        # A separate private directory. No fleet keys or asset tree here.
        require(re.fullmatch("[0-9a-f]{12}",group),"异地组号无效")
        store=cls.__new__(cls)
        store.group=group
        store._paths(folder.resolve(strict=True),None)
        return store

    def _paths(self,folder,public):
        self.public=public
        self.root=folder/"backups"/self.group
        require((public is None or public not in (self.root,*self.root.parents) and self.root not in public.parents)
                and self.root.resolve()==self.root,
                "备份目录必须在私有位置")
        self.blocks=self.root/"blocks"
        self.blocks.mkdir(mode=0o700,parents=True,exist_ok=True)
        require(self.blocks.resolve()==self.blocks, "异常的备份路径")
        self.path=self.root/"generations.json"
        self.mirror=self.root/"generations.mirror"
        self.fence=self.root/"generations.fence"
        self.initial=self.root/".initial-capture"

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
        # Only a genuinely new vault may start from an empty history.
        # Older vaults may have blocks but no mirror or initialization marker.
        if not self.path.exists() and not self.path.is_symlink():
            if (self.mirror.exists() or self.mirror.is_symlink() or
                    (not self.initial.is_file() and (self.fence.exists() or any(self.blocks.iterdir())))):
                raise Damaged("主备份清单缺失，保留原分块")
            return []
        return self._read(self.path)

    def _read(self,path,*,for_repair=False):
        try:
            require(not path.is_symlink() and path.is_file() and
                    0<path.stat().st_size<=MAX_CATALOGUE,"备份清单文件异常")
            entries=json.loads(path.read_bytes())
            self._validate(entries)
            seal=entries[0].pop("_seal",None)
            if seal is None:
                require(path==self.path and not self.mirror.exists() and
                        all("identity" not in entry for entry in entries),"清单缺少校验值")
            else:
                require(sha(seal)==digest(encode(entries)),"备份清单摘要不匹配")
            if (path==self.path and seal and self.fence.is_file() and
                    not self.fence.is_symlink() and self.fence.stat().st_size==64 and
                    self.fence.read_bytes()!=seal.encode("ascii")):
                # A crash before the first rename leaves both catalogues
                # behind the fence. Only a matching mirror proves that
                # the primary has been replaced by a stale but valid copy.
                try:
                    self._read(self.mirror,for_repair=True)
                except Damaged:
                    pass
                else:
                    raise Damaged("主清单与已发布的副本不符")
            if for_repair:
                # The fence is durable before either catalogue is replaced.
                # A mirror left one publish behind may only be used for rescue.
                require(seal and not self.fence.is_symlink() and self.fence.is_file() and
                        self.fence.stat().st_size==64 and self.fence.read_bytes()==seal.encode("ascii"),
                        "副本可能已落后，暂停备份")
            return entries
        except (Refused,KeyError,TypeError,ValueError,RecursionError,FileNotFoundError) as exc:
            raise Damaged("备份清单损坏，已暂停写入") from exc

    def _validate(self,entries):
        require(isinstance(entries,list) and 0<len(entries)<=KEEP,"备份目录异常")
        for g in entries:
            require(isinstance(g,dict) and isinstance(g["prefix"],str) and
                    g["prefix"].split()[:2]==["IEB1",self.group] and
                    type(g["start"]) is int and isinstance(g["lanes"],list) and
                    2<=len(g["lanes"])<=8,"备份清单异常")
            require(g["prefix"]==entries[0]["prefix"] and type(g["finish"]) is int and
                    0<g["start"]<=g["finish"] and len(g["lanes"])==len(entries[0]["lanes"]),
                    "备份历史或时间异常")
            if "identity" in g:
                sha(g["identity"])
            for lane in g["lanes"]:
                require(isinstance(lane,dict) and type(lane["seq"]) is int and
                        0<=lane["seq"]<2**64 and sha(lane["digest"]) and
                        isinstance(lane["blocks"],list) and 1<=len(lane["blocks"])<=MAX_BLOCKS and
                        all(sha(k) for k in lane["blocks"]),"备份分块清单异常")
                if "sizes" in lane:
                    sizes=lane["sizes"]
                    require(isinstance(sizes,list) and len(sizes)==len(lane["blocks"]) and
                            all(type(n) is int and 0<n<=STABLE_BLOCK for n in sizes)
                            and sum(sizes)<=MAX_SIZE,"备份分块长度异常")
                else:
                    require(len(lane["blocks"])<=641,"固定分块清单异常")

    def _publish(self,entries):
        # Keep the legacy JSON list layout. Both copies have their own
        # checksum. A crash between the two renames leaves the old mirror
        # readable, so neither generation's blocks may be pruned yet.
        self._validate(entries)
        head=dict(entries[0],_seal=digest(encode(entries)))
        raw=encode([head,*entries[1:]])
        require(len(raw)<=MAX_CATALOGUE,"备份清单过大")
        for path,data in ((self.fence,head["_seal"].encode("ascii")),
                          (self.path,raw),(self.mirror,raw)):
            atomic_file(path,data)
            sync(self.root)
        if self.initial.exists():
            self.initial.unlink()
            sync(self.root)

    def store(self,key,data):
        require(digest(data)==sha(key),"备份分块摘要异常")
        atomic_file(self.blocks/key,data)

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

    def verify(self,item,*,remember=False):
        try:
            return self._verify(item,remember)
        except (Refused,ValueError,FileNotFoundError) as exc:
            raise Damaged("备份分块、存档头或历史校验失败") from exc

    def _verify(self,item,remember):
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
                    if remember:
                        row["mark"]=h[9]
                    require(row.get("mark",h[9])==h[9],"分线日志标记不符")
                check.update(data)
            require(row["blocks"] and check.hexdigest()==row["digest"],"分线摘要异常")
        identity=digest(" ".join(prefix+histories).encode("ascii"))
        require(item.get("identity",identity)==identity,"存档历史不符")
        return identity

    def _prepare(self,saved):
        # The writer lock guarantees these scratch files have no active owner.
        for directory,pattern in ((self.root,r"[.]vault-generations[.](json|mirror|fence)[.]tmp"),
                                  (self.blocks,r"[.]vault-[0-9a-f]{64}[.]tmp")):
            for path in directory.glob(".vault-*.tmp"):
                if re.fullmatch(pattern,path.name):
                    path.unlink()
        if not saved and not self.initial.exists():
            # Allow a first-ever interrupted capture to resume. A missing
            # catalogue in an established vault must never mean "start over".
            self.initial.touch(mode=0o600,exist_ok=False)
            sync(self.root)
            sync(self.root.parent)
            sync(self.root.parent.parent)

    def _begin(self):
        # Called by both writers under locked(). Protect the previous
        # publication and bound the space used by interrupted downloads.
        try:
            saved=self.generations()
        except Damaged:
            # Use the exact mirrored history as a lower bound. Only a
            # fresh verified capture may republish it for online use.
            saved=self._read(self.mirror,for_repair=True)
        self._prepare(saved)
        previous=saved[0] if saved else None
        # Retain up to one interrupted full batch, bounding both bytes
        # and inodes even if block sizes vary. Published blocks stay pinned.
        live={k for entry in saved for r in entry["lanes"] for k in r["blocks"]}
        if self.mirror.exists():
            try:
                mirror=self._read(self.mirror)
            except Damaged:
                mirror=[]
            if mirror:
                require(previous and mirror[0]["prefix"]==previous["prefix"] and
                        len(mirror[0]["lanes"])==len(previous["lanes"]) and
                        all(a["seq"]<=b["seq"] for a,b in zip(mirror[0]["lanes"],previous["lanes"])),
                        "主清单进度落后于副本，暂停备份")
                live.update(k for entry in mirror for r in entry["lanes"] for k in r["blocks"])
            del mirror
        abandoned=[p for p in self.blocks.iterdir() if p.name not in live and
                   re.fullmatch("[0-9a-f]{64}",p.name) and p.is_file()]
        space=8*MAX_SIZE
        for i,path in enumerate(sorted(abandoned,key=lambda p:p.stat().st_mtime,reverse=True)):
            space-=path.stat().st_size
            if i>=8*MAX_BLOCKS or space<0:
                path.unlink()
        return saved

    @staticmethod
    def _continuity(previous,item):
        if previous:
            require(previous.get("identity",item["identity"])==item["identity"],
                    "分线存档历史变化，已保留旧备份")
            for prior,row in zip(previous["lanes"],item["lanes"]):
                # Elections may change the term, but never the committed
                # journal mark at an unchanged sequence.
                require(prior["seq"]!=row["seq"] or prior.get("mark",row["mark"])==row["mark"],
                        "同一进度日志标记不一致，已保留旧备份")

    def _commit(self,current):
        sync(self.blocks)
        with self.publication(exclusive=True):
            self._publish(current)
            live={k for entry in current for r in entry["lanes"] for k in r["blocks"]}
            for path in self.blocks.iterdir():
                if re.fullmatch("[0-9a-f]{64}",path.name) and path.name not in live and path.is_file():
                    path.unlink()

    def capture(self,pull,pause=time.sleep,progress=None):
        with self.locked():
            saved=self._begin()
            previous=saved[0] if saved else None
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
            item["identity"]=self.verify(item,remember=True)
            self._continuity(previous,item)
            item["finish"]=int(time.time())
            if previous and previous["lanes"]==item["lanes"]:
                saved=saved[1:]
            current=[item]+saved[:KEEP-1]
            self._commit(current)
            return item

    def _recovery(self,before=None):
        # Only an explicit offline rescue can use the mirror or older data.
        # Never substitute it for a switch, a drill, or an exact generation.
        mirror=False
        try:
            entries=self.generations()
        except Damaged:
            entries=self._read(self.mirror)
            mirror=True
        require(entries,"尚无完整异地备份")
        head=entries[0]
        for index,item in enumerate(entries):
            # A logical deletion can be present in a perfectly valid image.
            # Do not include a capture spanning the requested cutoff.
            if before is not None and item["finish"]>=before:
                continue
            try:
                identity=self.verify(item)
            except Damaged:
                continue
            if index:
                require(identity==head.get("identity") and
                        all(a["seq"]<=b["seq"] for a,b in zip(item["lanes"],head["lanes"])),
                        "无法确认旧批次与最新存档同源，请人工核对")
            return item,index,mirror
        raise Damaged("没有校验通过的完整备份，禁止拼接不同批次的分线")

    def recovery(self):
        with self.locked():
            return self._recovery()

    def generation(self,index):
        entries=self.generations()
        require(type(index) is int and 0<=index<len(entries),"没有这次备份")
        return entries[index]

    def export(self,folder,generation=0,*,host=None,before=None):
        # Pin the selected catalogue only while copying. A concurrent capture
        # can keep downloading, and need not wait for the rehearsal to boot.
        with self.publication() if host is not None else self.locked():
            require(before is None or generation is None,"仅离线救援允许指定截止时间")
            if generation is None:
                require(host is None,"在线检查不能回退到其他恢复点")
                item,index,mirror=self._recovery(before)
                describe(item,index,mirror)
            else:
                item=self.generation(generation)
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
                publish_export(root,folder)
                sync(folder.parent)
            return item


def describe(item,index,mirror):
    print("已校验完整备份", "副本清单" if mirror else "主清单", "批次",index,
          time.strftime("%Y-%m-%d %H:%M:%S",time.localtime(item["start"])),
          "分线进度",[r["seq"] for r in item["lanes"]])
    if index or mirror:
        print("警告：使用备用恢复点，可能丢失此后的进度。请在隔离环境复核后再接管。")


def main():
    os.umask(0o077)
    p=argparse.ArgumentParser()
    p.add_argument("--config",type=Path,default=Path("fleet.json"))
    sub=p.add_subparsers(dest="op",required=True)
    sub.add_parser("capture").add_argument("portal",type=Path)
    sub.add_parser("list")
    out=sub.add_parser("export")
    out.add_argument("destination",type=Path)
    sub.add_parser("check")
    choice=out.add_mutually_exclusive_group()
    choice.add_argument("--generation",type=int,default=0)
    choice.add_argument("--latest-valid",action="store_true")
    args=p.parse_args()
    vault=Vault(args.config)
    if args.op=="capture":
        item=vault.capture(tunnel(args.portal))
        print("已校验",len(item["lanes"]),"条分线，新增",item["sent"],"字节")
    elif args.op=="check":
        describe(*vault.recovery())
    elif args.op=="export":
        vault.export(args.destination,None if args.latest_valid else args.generation)
        print("导出完成，仅用于原机已永久隔离后的空白新目录")
    else:
        for i,g in enumerate(vault.generations()):
            print(i,time.strftime("%Y-%m-%d %H:%M:%S",time.localtime(g["start"])),
                  [r["seq"] for r in g["lanes"]])


if __name__=="__main__":
    try:
        main()
    except Refused as error:
        raise SystemExit(str(error)) from None
    except BlockingIOError:
        raise SystemExit("备份目录正忙，请等待本轮操作完成后重试") from None
    except OSError as error:
        if error.errno in (errno.ENOSPC,errno.EDQUOT):
            raise SystemExit("磁盘空间或配额不足，请保留备份目录，释放空间后重试") from None
        raise
