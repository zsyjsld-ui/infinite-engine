"""Private long-term receiver for a Linux host shared with other services."""
from contextlib import closing
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import sqlite3
import tempfile
import time

import agent
import capacity
import vault
from agent import require, sha, sync
from vault import Vault, Damaged, LowSpace, atomic_file, digest, encode

GIB=1024**3
DAY=86400
MAX_POINTS=1024
MAX_HOLDS=64
INDEX_LIMIT=512*1024
MANIFEST_LIMIT=4*1024**2
ID=r"[0-9a-f]{24}"
# Leave the website and system a separate reserve, including while a
# publication, drill or compaction is in progress.
FLOOR=20*GIB


def policy(at,latest):
    age=latest-at
    if age<DAY:
        return 0,at//300
    if age<7*DAY:
        return 1,at//3600
    if age<90*DAY:
        return 2,at//DAY
    if age<365*DAY:
        return 3,(at//DAY+3)//7
    stamp=time.gmtime(at)
    return 4,(stamp.tm_year,stamp.tm_mon)


def retain(rows,holds):
    # Use the verified capture clock, never the wall clock at cleanup time.
    # Only a newer publication can advance retention. Keep the newest in
    # each window, plus any points pinned by the owner.
    kept=[]
    seen=set()
    for row in rows:
        slot=policy(row["start"],rows[0]["start"])
        if len(kept)<2 or slot not in seen or row["id"] in holds:
            kept.append(row)
        seen.add(slot)
    require(len(kept)<=MAX_POINTS,"历史恢复点已达上限，请扩充归档，未删除月度备份")
    return kept


def quiet_hour():
    return 2<=time.localtime().tm_hour<6


def guard(drill=False):
    # A scheduled boot can wait for a longer quiet interval. Keep ordinary
    # pulls responsive so foreground load does not widen the backup window.
    monitor=capacity.admit(cpu_limit=35,interval=2) if drill else capacity.admit()
    if capacity.memory()<(3072 if drill else 1536):
        raise capacity.Deferred("memory")
    return monitor


def bounded_file(path,limit):
    require(not path.is_symlink() and path.is_file() and 0<path.stat().st_size<=limit,
            "历史备份文件缺失或大小异常")
    return path.read_bytes()


def write(path,raw):
    # All writers hold the receiver lock. Only clean this exact scratch name.
    scratch=path.parent/(".vault-"+path.name+".tmp")
    scratch.unlink(missing_ok=True)
    atomic_file(path,raw)


def summary(history):
    rows=history["rows"]
    latest=rows[0]["start"]
    return dict(used=history["used"],cap=history["cap"],available=history["available"],
                checked=history["checked"],audit=history["audit"],reviewed=history.get("reviewed",0),
                alert=history.get("alert"),
                points=[[r["start"],r["id"],policy(r["start"],latest)[0]+
                         (8 if r["id"] in history["holds"] else 0)] for r in rows])


def safe_view(data,at):
    # Never return arbitrary peer-supplied text, paths or markup to the panel.
    result={}
    for name in ("used","cap","available","checked","audit"):
        n=data[name]
        require(type(n) is int and 0<=n<2**53,"统计字段异常")
        result[name]=n
    reviewed=data.get("reviewed",0)
    require(type(reviewed) is int and 0<=reviewed<2**34,"巡检时间异常")
    result["reviewed"]=reviewed
    points=data["points"]
    require(isinstance(points,list) and 1<=len(points)<=MAX_POINTS,"恢复点数量异常")
    clean=[]
    seen=set()
    for entry in points:
        require(isinstance(entry,list) and len(entry)==3,"恢复点格式异常")
        clock,key,kind=entry
        require(type(clock) is int and 0<clock<=(clean[-1][0] if clean else at)
                and re.fullmatch(ID,key) and key not in seen and type(kind) is int
                and kind in (0,1,2,3,4,8,9,10,11,12),"恢复点时间或编号异常")
        seen.add(key)
        clean.append([clock,key,kind])
    require(clean[0][0]==at and result["available"]<=result["cap"],"恢复点与回执不符")
    alert=data.get("alert")
    require(alert is None or isinstance(alert,str) and alert in seen,"巡检警报编号异常")
    return dict(result,points=clean,alert=alert)


class History(Vault):
    """An authenticated, two-slot index over immutable, deduplicated manifests.

    The legacy 24-generation vault remains separate, so even an old collector
    cannot reclaim long-term blocks. Only the receiver knows the index key.
    """
    def __init__(self,home,cfg):
        self.home=home
        self.group=cfg["group"]
        require(re.fullmatch("[0-9a-f]{12}",self.group),"组号异常")
        base=home/"retained"
        require(not base.is_symlink(),"归档目录不可链接")
        self._paths(base,None)
        self.points=self.root/"points"
        self.points.mkdir(mode=0o700,exist_ok=True)
        require(self.points.resolve()==self.points,"归档清单不可链接")
        self.key=home/"history.key"
        self.head=home/"history.head"
        self.dirty=self.root/".writing"
        self.cap=cfg.get("quotaGiB",200)*GIB
        self.monitor=None
        self.next_sample=0
        self.degraded=False

    def start_watch(self):
        self.monitor=guard()
        # Admission already sampled the CPU counters. A second read within
        # the same scheduler tick has no denominator, even on an idle host.
        self.next_sample=time.monotonic()+1

    def sample(self):
        if self.monitor and time.monotonic()>=self.next_sample:
            self.next_sample=time.monotonic()+1
            if self.monitor.sample(running=True) or capacity.memory()<1536:
                raise capacity.Deferred("busy")

    def secret(self):
        raw=bounded_file(self.key,32)
        require(len(raw)==32 and not self.key.stat().st_mode & 0o077,"请保护本机归档密钥")
        return raw

    def load(self,*,strict=False):
        try:
            secret=self.secret()
            anchor=bounded_file(self.head,65)
            require(len(anchor)==65 and anchor[:1] in (b"0",b"1"),"存档索引锚点异常")
            slot=anchor[:1].decode("ascii")
            for suffix in ("",".copy"):
                try:
                    raw=bounded_file(self.root/("series"+slot+suffix),INDEX_LIMIT)
                    tag=hmac.digest(secret,raw,"sha256").hex().encode()
                    require(hmac.compare_digest(anchor[1:],tag),"历史索引认证失败")
                    state=json.loads(raw)
                    require(state["group"]==self.group and state["format"]==1,"归档组号不符")
                    if strict:
                        require(not suffix and bounded_file(self.root/("series"+slot+".copy"),INDEX_LIMIT)==raw,
                                "历史索引副本损坏")
                    self.slot=slot
                    self.degraded=bool(suffix)
                    return state
                except (agent.Refused,OSError):
                    continue
        except (agent.Refused,OSError,ValueError,KeyError,TypeError) as exc:
            raise Damaged("异地归档密钥、锚点或索引损坏，禁止重置") from exc
        raise Damaged("两份历史索引均未通过本机认证，停止写入")

    def publish(self,state):
        # A crash before the final switch leaves the previous pair intact.
        slot="0" if self.slot=="1" else "1"
        raw=encode(state)
        require(len(raw)<=INDEX_LIMIT,"历史索引超限")
        anchor=slot.encode()+hmac.digest(self.secret(),raw,"sha256").hex().encode()
        for suffix in ("",".copy"):
            path=self.root/("series"+slot+suffix)
            write(path,raw)
            require(path.read_bytes()==raw,"异地索引回读失败")
        sync(self.root)
        write(self.head,anchor)
        sync(self.home)
        self.slot=slot

    def account(self):
        used=0
        for folder in (self.blocks,self.points):
            with os.scandir(folder) as files:
                for entry in files:
                    self.sample()
                    used+=entry.stat(follow_symlinks=False).st_blocks*512
        return used

    def space(self,extra=0):
        self.sample()
        free=shutil.disk_usage(self.root).free
        # Include the active index pair, staging copies and directory growth.
        self.available=max(0,min(self.cap-self.used-4*INDEX_LIMIT,free-FLOOR))
        if extra>self.available or free<=FLOOR:
            raise LowSpace("异地配额或网站磁盘余量不足，历史备份已保留")

    def _begin(self):
        self.state=self.load()
        self.used=self.account() if self.dirty.exists() else self.state["used"]
        self.space(4*INDEX_LIMIT)
        rows=self.state["rows"]
        previous=[self.read_point(rows[0])] if rows else []
        if not self.dirty.exists():
            self.dirty.touch(mode=0o600,exist_ok=False)
            sync(self.root)
        return previous

    def put(self,path,data):
        self.space(len(data)+4096)
        prior=path.lstat().st_blocks*512 if path.is_symlink() or path.exists() else 0
        write(path,data)
        self.used+=path.lstat().st_blocks*512-prior

    def store(self,key,data):
        require(digest(data)==sha(key),"异地分块校验失败")
        self.put(self.blocks/key,data)

    def record(self,item):
        # Timestamps are kept in the authenticated index, so an unchanged
        # world never duplicates a multi-megabyte block list.
        raw=encode({k:item[k] for k in ("prefix","identity","lanes")})
        key=digest(raw)
        for suffix in ("",".copy"):
            target=self.points/(key+suffix)
            if not target.is_symlink() and target.is_file() and target.stat().st_size==len(raw) and target.read_bytes()==raw:
                continue
            self.put(target,raw)
            require(target.read_bytes()==raw,"历史清单回读失败")
        row=dict(start=item["start"],finish=item["finish"],manifest=key)
        row["id"]=digest(encode(row))[:24]
        return row

    def read_point(self,row,*,strict=False):
        for suffix in ("",".copy"):
            try:
                raw=bounded_file(self.points/(row["manifest"]+suffix),MANIFEST_LIMIT)
                require(digest(raw)==row["manifest"],"恢复点清单损坏")
                item=dict(json.loads(raw),start=row["start"],finish=row["finish"])
                self._validate([item])
                if strict:
                    require(not suffix and bounded_file(self.points/(row["manifest"]+".copy"),MANIFEST_LIMIT)==raw,
                            "历史清单副本损坏")
                if suffix:
                    self.degraded=True
                return item
            except (OSError,agent.Refused):
                pass
        raise Damaged("历史恢复点的主副清单均损坏")

    def commit_received(self,item,hold=None):
        state=self.state
        old=state["rows"]
        if hold:
            pinned=next((r for r in old if r["id"]==hold),None)
            if pinned and hold not in state["holds"] and len(state["holds"])<MAX_HOLDS:
                try:
                    self.verify(self.read_point(pinned,strict=True))
                except (agent.Refused,OSError):
                    # A bad historical point must never block new captures.
                    state["alert"]=state.get("alert") or hold
                else:
                    state["holds"].append(hold)
        row=self.record(item)
        if not old or row["id"]!=old[0]["id"]:
            require(all(r["id"]!=row["id"] for r in old),"恢复点编号冲突")
            state["rows"]=retain([row,*old],set(state["holds"])|{state.get("alert")})
        sync(self.blocks)
        sync(self.points)
        self.space(4*INDEX_LIMIT)
        state.update(used=self.used,available=self.available,cap=self.cap,identity=item["identity"])
        self.publish(state)
        self.dirty.unlink()
        sync(self.root)
        return summary(state)

    def generations(self):
        # Normal online checks need only the head. Offline selection streams
        # older manifests one at a time in _recovery().
        rows=self.load()["rows"]
        return [self.read_point(rows[0])] if rows else []

    def generation(self,index):
        if isinstance(index,str):
            return self.selected(index)
        return super().generation(index)

    def selected(self,point):
        row=next((r for r in self.load()["rows"] if r["id"]==point),None)
        require(row,"未找到指定恢复点，未改用其他批次")
        return self.read_point(row)

    def _recovery(self,before=None):
        state=self.load()
        for index,row in enumerate(state["rows"]):
            if before is not None and row["finish"]>=before:
                continue
            try:
                item=self.read_point(row)
                require(self.verify(item)==state["identity"],"异地备份历史有变化")
                return item,index,self.degraded
            except Damaged:
                continue
        raise Damaged("没有可用的同源完整恢复点")

    def protect(self,point,keep):
        with self.locked():
            state=self.load()
            item=self.selected(point)
            if keep and point not in state["holds"]:
                require(len(state["holds"])<MAX_HOLDS,"人工保护已达上限")
                self.verify(item)
                state["holds"].append(point)
            if not keep:
                require(point in state["holds"],"该恢复点未锁定")
                state["holds"].remove(point)
            self.publish(state)

    def mark_drill(self):
        with self.locked():
            state=self.load()
            state["checked"]=int(time.time())
            self.publish(state)

    def audit(self):
        with self.locked():
            state=self.load(strict=True)
            require(state["rows"],"尚无可核验的历史")
            for row in state["rows"]:
                self.sample()
                require(self.verify(self.read_point(row,strict=True))==state["identity"],"历史校验失败")
            require(not self.degraded,"已使用副本清单，请修复损坏的主清单")
            state.update(audit=int(time.time()),alert=None,review=[])
            self.publish(state)
            return len(state["rows"])

    def scrub(self,now):
        # Work through a frozen list of IDs. New arrivals cannot starve old
        # monthly points, and expired IDs do not refer to a different batch.
        with self.locked():
            state=self.load(strict=True)
            if not state["rows"] or state.get("alert"):
                return
            todo=state.get("review",[])
            if not todo:
                if now-state.get("reviewed",0)<DAY:
                    return
                todo=[row["id"] for row in state["rows"]]
            rows={r["id"]:r for r in state["rows"]}
            deadline=time.monotonic()+5
            budget=GIB
            for _ in range(min(16,len(todo))):
                self.sample()
                point=todo.pop()
                if point not in rows:
                    continue
                try:
                    item=self.read_point(rows[point],strict=True)
                    require(self.verify(item)==state["identity"],"历史核验不符")
                except (agent.Refused,OSError):
                    state["alert"]=point
                    self.publish(state)
                    raise Damaged("历史巡检发现异常，冻结回收，请按编号核验并修复")
                budget-=sum(sum(r["sizes"]) if "sizes" in r else vault.BLOCK*len(r["blocks"])
                            for r in item["lanes"])
                if budget<=0 or time.monotonic()>=deadline:
                    break
            state["review"]=todo
            if not todo:
                state["reviewed"]=now
            self.publish(state)

    def sweep(self,now):
        # Build a disposable on-disk set. Never trust a persisted refcount
        # for deletion or load hundreds of large manifests into Python RAM.
        with self.locked():
            state=self.load(strict=True)
            if state.get("alert") or not state["rows"] or now-state["swept"]<DAY:
                return
            require(not self.degraded,"已使用副本，暂停清理")
            # Even at the quota limit, permit reclamation of unreferenced
            # data. The scratch index may never use the website reserve.
            require(shutil.disk_usage(self.root).free>FLOOR+2*GIB,"清理工作空间不足")
            live=set()
            with tempfile.TemporaryDirectory(dir=self.root) as tmp, closing(
                    sqlite3.connect(str(Path(tmp)/"live"))) as db:
                db.execute("CREATE TABLE refs(k BLOB PRIMARY KEY) WITHOUT ROWID")
                for row in state["rows"]:
                    self.sample()
                    if row["manifest"] in live:
                        continue
                    item=self.read_point(row,strict=True)
                    require(not self.degraded and item["identity"]==state["identity"],
                            "存在异常清单，已暂停清理")
                    live.add(row["manifest"])
                    db.executemany("INSERT OR IGNORE INTO refs VALUES (?)",
                                   ((bytes.fromhex(k),) for r in item["lanes"] for k in r["blocks"]))
                db.commit()
                require(self.load(strict=True)==state and not self.degraded,"清理前索引核对失败")
                self.dirty.touch(mode=0o600)
                sync(self.root)
                for folder in (self.blocks,self.points):
                    with os.scandir(folder) as files:
                        for entry in files:
                            self.sample()
                            name=entry.name
                            if not entry.is_file(follow_symlinks=False):
                                continue
                            if folder==self.blocks and re.fullmatch("[0-9a-f]{64}",name):
                                if not db.execute("SELECT 1 FROM refs WHERE k=?",(bytes.fromhex(name),)).fetchone():
                                    os.unlink(entry.path)
                            if folder==self.points and re.fullmatch("[0-9a-f]{64}([.]copy)?",name):
                                if name[:64] not in live:
                                    os.unlink(entry.path)
                    sync(folder)
            self.used=self.account()
            self.space()
            state.update(used=self.used,available=self.available,cap=self.cap,swept=now)
            self.publish(state)
            self.dirty.unlink()
            sync(self.root)


def initialize(home,cfg,old):
    # Explicit one-time upgrade. Leave the old catalogue and its inodes
    # intact. A failed copy cannot enable automatic pruning of the old vault.
    store=History(home,cfg)
    with old.locked(),store.locked():
        entries=old.generations()
        if store.head.exists() or store.head.is_symlink():
            state=store.load()
            require(not entries or state["rows"] and store.read_point(state["rows"][0])["lanes"]==
                    entries[0]["lanes"],"已存在不同的长期历史，禁止覆盖")
            return store
        require(not any((store.root/name).exists() for name in ("series0","series1")),
                "缺少历史锚点，禁止重新初始化")
        if not store.key.exists():
            write(store.key,secrets.token_bytes(32))
            sync(home)
        store.secret()
        store.slot="1"
        store.used=store.account()
        store.space(4*INDEX_LIMIT)
        state=dict(format=1,group=store.group,identity=None,rows=[],holds=[],checked=0,audit=0,swept=0)
        for item in entries:
            identity=old.verify(item)
            require(item.get("identity")==identity and state["identity"] in (None,identity),"迁移历史不一致")
            state["identity"]=identity
            for row in item["lanes"]:
                for key in row["blocks"]:
                    path=store.blocks/key
                    if not path.exists():
                        os.link(old.blocks/key,path)
                        store.used+=path.stat().st_blocks*512
            store.verify(item)
            state["rows"].append(store.record(item))
        store.space(4*INDEX_LIMIT)
        state.update(used=store.used,available=store.available,cap=store.cap)
        for folder in (store.blocks,store.points,store.root,store.root.parent,store.root.parent.parent,home):
            sync(folder)
        store.publish(state)
    return store
