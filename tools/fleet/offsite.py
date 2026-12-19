#!/usr/bin/python3
"""Pull a verified fleet snapshot into an independently retained Linux vault."""
import argparse
import fcntl
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time

if __name__=="__main__":
    sys.path.insert(0,str(Path(__file__).resolve().parent))

import agent
import fleet
import vault
import capacity
import longterm
from agent import require, sha, sync
from vault import Vault, digest, encode

MANIFEST_LIMIT=4*1024**2
DEADLINE=3600


def send(out,data,kib=None):
    out.write(struct.pack("!I",len(data)))
    if kib is None:
        out.write(data)
        out.flush()
        return
    # Pace large manifests too. Never accumulate burst credit on a stall.
    for i in range(0,len(data),vault.BLOCK):
        chunk=data[i:i+vault.BLOCK]
        start=time.monotonic()
        out.write(chunk)
        out.flush()
        time.sleep(max(0,len(chunk)/(kib*1024)-(time.monotonic()-start)))


def read(stream,limit):
    header=stream.read(4)
    require(len(header)==4,"异地备份连接中断")
    size,=struct.unpack("!I",header)
    require(0<size<=limit,"异地备份消息长度异常")
    data=stream.read(size)
    require(len(data)==size,"异地备份数据不完整")
    return data


def manifest(item):
    return encode(dict(prefix=item["prefix"],identity=item["identity"],lanes=item["lanes"]))


def keys(item):
    return list(dict.fromkeys(k for lane in item["lanes"] for k in lane["blocks"]))


def valid(path,key):
    return (not path.is_symlink() and path.is_file() and 0<path.stat().st_size<=vault.STABLE_BLOCK
            and digest(path.read_bytes())==key)


def requested(root):
    path=root/"protect.json"
    if not path.exists():
        return None
    data=json.loads(longterm.bounded_file(path,256))
    require(re.fullmatch(longterm.ID,data["id"]),"保护请求异常")
    return data["id"]


@contextmanager
def protect_lock(root):
    with (root/"protect.lock").open("a") as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        yield


def request_hold(root,point,view):
    require(re.fullmatch(longterm.ID,point) and view and not view.get("unknown") and view["confirmedAge"]<=900,"异地回执不可用")
    history=view.get("history")
    require(history and not history["pending"] and
            sum(kind>=8 for _,_,kind in history["points"])<longterm.MAX_HOLDS and
            any(k==point and kind<8 for _,k,kind in history["points"]),"恢复点不可保护")
    with protect_lock(root):
        fleet.save(root/"protect.json",dict(id=point))


def serve(store,incoming,out):
    # Fixed command. No remote paths, shell commands, catalogue edits or
    # delete requests. Never pin the resource host during a WAN transfer.
    entries=store.generations()
    require(entries,"资源服尚无备份")
    item=entries[0]
    del entries
    identity=store.verify(item)
    require(item.get("identity")==identity and item["finish"]<=time.time(),"请先更新资源服备份")
    raw=manifest(item)
    stamp=digest(raw)
    hello=encode(dict(protocol="IEO1",history=1,start=item["start"],finish=item["finish"],digest=stamp))
    send(out,hello)
    request=json.loads(read(incoming,256))
    rate=request["kib"]
    require(type(rate) is int and 64<=rate<=1024,"异地备份限速异常")
    extended=request.get("history")==1
    if extended:
        target=requested(store.root)
        send(out,encode(dict(protect=target)))
    if request["have"]!=stamp:
        send(out,raw,rate)
    order=keys(item)
    bitmap=read(incoming,len(order))
    require(len(bitmap)==len(order) and max(bitmap)<=1,"异地分块请求异常")
    sent=0
    for key,wanted in zip(order,bitmap):
        if not wanted:
            continue
        path=store.blocks/key
        require(not path.is_symlink() and path.is_file() and
                0<path.stat().st_size<=vault.STABLE_BLOCK,"资源服分块已过期")
        data=path.read_bytes()
        require(digest(data)==key,"资源服分块已损坏")
        send(out,data,rate)
        sent+=len(data)
    token=digest(hello+bitmap).encode()
    send(out,token)
    require(read(incoming,64)==token,"异地端未确认持久化")
    row=dict(identity=identity,at=item["start"],confirmed=int(time.time()),sent=sent)
    if extended:
        row["history"]=longterm.safe_view(json.loads(read(incoming,60000)),row["at"])
    if extended and target:
        with protect_lock(store.root):
            fleet.save(store.root/"offsite.json",row)
            if requested(store.root)==target:
                (store.root/"protect.json").unlink()
                sync(store.root)
    else:
        fleet.save(store.root/"offsite.json",row)


def receipt(root,host,now):
    path=root/"offsite.json"
    try:
        if not path.exists() and not path.is_symlink():
            return None
        require(not path.is_symlink() and path.is_file() and path.stat().st_size<=65536,"回执异常")
        row=json.loads(path.read_bytes())
        at,confirmed,sent=row["at"],row["confirmed"],row["sent"]
        require(all(type(v) is int for v in (at,confirmed,sent)) and
                0<at<=confirmed<=now and 0<=sent<=8*vault.MAX_SIZE and
                sha(row["identity"]),"回执历史未确认")
        if host is None and "history" in row:
            # An outage is when the owner most needs the last known list.
            # Historical views never authorize a write.
            result=dict(unknown=True)
        else:
            require(row["identity"]==(host or {}).get("backupId"),"回执历史未确认")
            result=dict(age=now-at,confirmedAge=now-confirmed,sent=sent)
        if "history" in row:
            history=result["history"]=longterm.safe_view(row["history"],at)
            pending=requested(root)
            history["pending"]=next((key for _,key,kind in history["points"]
                                     if key==pending and kind<8),None)
        return result
    except agent.TRANSIENT+(RecursionError,):
        return dict(unknown=True)


def retained(item,saved):
    # The first available point of an hour/day survives rapid churn.
    if saved and saved[0]["lanes"]==item["lanes"]:
        saved=saved[1:]
    rows=[item]+saved
    keep=set(range(min(8,len(rows))))
    for seconds in (3600,86400):
        buckets={}
        for i,row in enumerate(rows):
            buckets[row["start"]//seconds]=i
        keep.update(list(buckets.values())[:8])
    return [rows[i] for i in sorted(keep)]


def validate(store,item,previous):
    store._validate([item])
    require(set(item)=={"start","finish","prefix","identity","lanes"} and
            item["finish"]<=int(time.time())+60 and sha(item["identity"]),"异地清单异常")
    for lane in item["lanes"]:
        require(set(lane)-{"sizes"}=={"seq","digest","mark","blocks"} and sha(lane["mark"]),
                "异地分线清单异常")
    if previous:
        require(item["prefix"]==previous["prefix"] and len(item["lanes"])==len(previous["lanes"])
                and item["start"]>=previous["start"] and item["finish"]>=previous["finish"]
                and all(a["seq"]>=b["seq"] for a,b in zip(item["lanes"],previous["lanes"])),
                "异地备份的历史或进度回退")
        store._continuity(previous,item)


def receive(store,incoming,out,kib):
    with store.locked():
        saved=store._begin()
        previous=saved[0] if saved else None
        hello=read(incoming,256)
        point=json.loads(hello)
        require(point["protocol"]=="IEO1","异地备份协议不匹配")
        stamp=sha(point["digest"])
        have=digest(manifest(previous)) if previous else None
        shared=isinstance(store,longterm.History)
        extended=shared and point.get("history")==1
        send(out,encode(dict(have=have,kib=kib,history=int(extended))))
        hold=None
        if extended:
            hold=json.loads(read(incoming,128))["protect"]
            require(hold is None or re.fullmatch(longterm.ID,hold),"保护请求异常")
        if stamp==have:
            item=dict(prefix=previous["prefix"],identity=previous["identity"],lanes=previous["lanes"])
        else:
            raw=read(incoming,MANIFEST_LIMIT)
            require(digest(raw)==stamp,"异地清单摘要异常")
            item=json.loads(raw)
            require(isinstance(item,dict) and set(item)=={"prefix","identity","lanes"},"清单字段异常")
        item.update(start=point["start"],finish=point["finish"])
        validate(store,item,previous)
        lengths={}
        for row in item["lanes"]:
            for i,key in enumerate(row["blocks"]):
                size=row["sizes"][i] if "sizes" in row else None
                prior=lengths.get(key)
                require(not prior or not size or prior==size,"同一分块长度不一致")
                lengths[key]=prior or size
        order=list(lengths)
        bitmap=bytearray()
        for i,key in enumerate(order):
            if shared and i%128==0:
                store.sample()
            bitmap.append(not valid(store.blocks/key,key))
        bitmap=bytes(bitmap)
        send(out,bitmap)
        sent=0
        for key,wanted in zip(order,bitmap):
            if wanted:
                size=lengths[key]
                data=read(incoming,size or vault.BLOCK)
                require(size is None or len(data)==size,"异地分块长度错误")
                store.store(key,data)
                sent+=len(data)
        token=digest(hello+bitmap).encode()
        require(read(incoming,64)==token,"分块传输未完成")
        store.verify(item)
        total=sum(sum(row["sizes"]) if "sizes" in row else
                  sum((store.blocks/k).stat().st_size for k in row["blocks"]) for row in item["lanes"])
        item.update(sent=sent,reused=total-sent)
        if shared:
            report=store.commit_received(item,hold)
        else:
            store._commit(retained(item,saved))
        send(out,token)
        if extended:
            send(out,encode(report))
        return item


@contextmanager
def bounded():
    def expired(*_):
        raise TimeoutError("异地备份超时")
    old=signal.signal(signal.SIGALRM,expired)
    signal.alarm(DEADLINE)
    try:
        yield
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGALRM,old)


def pull(store,cfg):
    cmd=["ssh","-T","-oBatchMode=yes","-oStrictHostKeyChecking=yes","-oClearAllForwardings=yes",
         "-oForwardAgent=no","-oForwardX11=no","-oControlPath=none","-oConnectTimeout=15",
         "-oServerAliveInterval=15","-oServerAliveCountMax=3",cfg["source"]]
    with subprocess.Popen(cmd,stdin=subprocess.PIPE,stdout=subprocess.PIPE) as proc:
        try:
            with bounded():
                item=receive(store,proc.stdout,proc.stdin,cfg["kib"])
                proc.stdin.close()
                require(proc.wait(timeout=30)==0,"异地回执未确认，请检查资源服")
                return item
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def private(folder):
    require(folder.resolve(strict=True)==folder.absolute() and folder.is_dir() and
            not folder.stat().st_mode & 0o077 and folder.stat().st_uid==os.getuid(),
            "请使用本人专用的 0700 私有目录")


def validate_config(cfg):
    require(type(cfg.get("shared",False)) is bool and type(cfg.get("quotaGiB",200)) is int and
            4<=cfg.get("quotaGiB",200)<=4096,"共享主机配额设置有误")
    require(re.fullmatch("[a-zA-Z0-9][a-zA-Z0-9_.-]{0,95}",cfg["source"])
            and re.fullmatch("[0-9a-f]{12}",cfg["group"]) and sha(cfg["version"])
            and type(cfg["node"]) is int and 0<cfg["node"]<2**32 and
            type(cfg["kib"]) is int and 64<=cfg["kib"]<=1024,"异地备份配置有误")


def pin(config,cfg,source,store=None):
    validate_config(cfg)
    require(source.is_file() and 0<source.stat().st_size<=agent.LIMIT,"缺少可信服务端")
    with tempfile.TemporaryDirectory(dir=config.parent) as tmp:
        copy=Path(tmp)/"launch"
        with source.open("rb") as src, copy.open("xb") as out:
            shutil.copyfileobj(src,out)
            out.flush()
            os.fchmod(out.fileno(),0o500)
            os.fsync(out.fileno())
        require(agent.digest(copy)==cfg["version"],"离线恢复程序摘要不符")
        copy.replace(config.parent/cfg["version"])
        sync(config.parent)
    if store is not None:
        # Changing the active recovery binary is separate from receiving
        # data. A failed rehearsal leaves the previous pin in effect.
        restore(store,cfg,strict=True)
    fleet.save(config,cfg)


def open_replica(config):
    private(config.parent)
    require(config.is_file() and not config.is_symlink() and not config.stat().st_mode & 0o077,
            "请检查异地端配置及私有磁盘是否已挂载")
    cfg=json.loads(config.read_bytes())
    validate_config(cfg)
    if cfg.get("shared"):
        return longterm.History(config.parent,cfg),cfg
    return Vault.replica(config.parent,cfg["group"]),cfg


def enable_shared(config,quota):
    store,cfg=open_replica(config)
    require(not cfg.get("shared"),"长期分层备份已启用")
    updated=dict(cfg,shared=True,quotaGiB=quota)
    validate_config(updated)
    longterm.initialize(config.parent,updated,store)
    fleet.save(config,updated)


def restore(store,cfg,destination=None,before=None,*,strict=False,point=None):
    import rehearsal
    node=cfg["node"]
    home=store.home if cfg.get("shared") else store.root.parent.parent
    source=home/cfg["version"]
    require(source.is_file() and not source.is_symlink() and source.stat().st_size<=agent.LIMIT,
            "请补齐可信的离线恢复程序")
    parent=home
    if destination is not None:
        destination=destination.absolute()
        parent=destination.parent
        private(parent)
        require(not destination.exists() and not destination.is_symlink()
                and store.root.parent not in destination.parents,"请指定备份库外不存在的新目录")
    reserve=longterm.FLOOR if cfg.get("shared") else 0
    require(shutil.disk_usage(parent).free>source.stat().st_size+2*1024**3+reserve,"恢复演练空间不足")
    require(point is None or cfg.get("shared") and re.fullmatch(longterm.ID,point),"指定恢复点无效")
    with tempfile.TemporaryDirectory(prefix="rescue-",dir=parent) as tmp:
        jail=Path(tmp)
        start=time.monotonic_ns()
        runner=jail/"test"
        runner.mkdir()
        launch=runner/"launch"
        shutil.copyfile(source,launch)
        require(agent.digest(launch)==cfg["version"],"恢复程序校验失败")
        launch.chmod(0o500)
        # Keep a pristine export outside the boot namespace. The verified
        # files are pinned even if the next pull finishes during this boot.
        export=jail/"recover"
        item=store.export(export,0 if strict else point,before=before)
        shutil.copytree(export,runner/"data"/f"node-{node}"/"recover")
        rehearsal.runtime(runner)
        code,ready=rehearsal.boot(runner,node)
        require(code==0 and ready and start<ready<=time.monotonic_ns(),
                "隔离开服或分线核验失败，未交付恢复目录")
        if destination is not None:
            expected=[item["prefix"]]+[r["digest"] for r in item["lanes"]]
            require((export/"index").read_bytes()==("\n".join(expected)+"\n").encode("ascii") and
                    all(digest((export/f"{i}.ieb").read_bytes())==want
                        for i,want in enumerate(expected[1:])),"交付前复核失败，保留原备份")
            vault.publish_export(export,destination)
            sync(parent)
        print("隔离开服通过，耗时",(ready-start+999999)//1000000,"毫秒，恢复点距今",
              int(time.time())-item["start"],"秒",flush=True)
        return item


def replicate(config,watch):
    next_check=0
    version=None
    while True:
        delay=300
        try:
            store,cfg=open_replica(config)
            shared=cfg.get("shared")
            if shared and watch:
                store.monitor=longterm.guard()
                if longterm.quiet_hour():
                    try:
                        store.scrub(int(time.time()))
                        store.sweep(int(time.time()))
                    except (agent.Refused,sqlite3.Error,OSError) as exc:
                        print("历史巡检或清理已暂停。",problem(exc),file=sys.stderr,flush=True)
            try:
                item=pull(store,cfg)
                age=int(time.time())-item["start"]
                print("异地备份已校验，恢复点距今",age,"秒，新增",item["sent"],
                      "字节，复用",item["reused"],"字节",flush=True)
            except agent.TRANSIENT+(RecursionError,) as exc:
                if not watch:
                    raise
                print("同步未完成，保留已有备份。",problem(exc),file=sys.stderr,flush=True)
                delay=60
            if not watch:
                return
            # The independent drill must still work if the source is down.
            due=version!=cfg["version"] or time.monotonic()>=next_check
            if shared and due:
                due=longterm.quiet_hour() and time.time()-store.load()["checked"]>=longterm.DAY
                if due:
                    longterm.guard(drill=True)
            if due:
                version=cfg["version"]
                next_check=time.monotonic()+900
                restore(store,cfg,strict=True)
                if shared:
                    store.mark_drill()
                next_check=time.monotonic()+86400
        except capacity.Deferred as exc:
            print("网站主机繁忙，已让出资源，稍后重试。",exc.report["reason"],flush=True)
            delay=60
        except agent.TRANSIENT+(RecursionError,sqlite3.Error) as exc:
            if not watch:
                raise
            print("请检查异地配置与演练。",problem(exc),file=sys.stderr,flush=True)
            delay=60
        time.sleep(delay)


def problem(exc):
    if isinstance(exc,vault.LowSpace):
        return "备份磁盘空间或独立配额不足，请检查网站预留空间"
    if isinstance(exc,agent.Refused):
        return str(exc)
    if isinstance(exc,OSError):
        return f"请检查磁盘、目录和连接 ({exc.errno})"
    return "请检查配置、备份格式和隔离环境"


def main():
    os.umask(0o077)
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config",type=Path,default=Path("replica.json"))
    sub=parser.add_subparsers(dest="op",required=True)
    for cmd in ("serve","sync","run","check","list"):
        sub.add_parser(cmd)
    init=sub.add_parser("init")
    init.add_argument("--group",required=True)
    init.add_argument("--source",required=True)
    init.add_argument("--node",type=int,default=1)
    init.add_argument("--kib",type=int,default=256)
    init.add_argument("--shared",action="store_true")
    for setup in (init,sub.add_parser("enable-shared")):
        setup.add_argument("--quota-gib",type=int,default=200)
    for op in ("protect","unprotect"):
        sub.add_parser(op).add_argument("point")
    sub.add_parser("audit")
    for cmd in (init,sub.add_parser("pin")):
        cmd.add_argument("--launch",type=Path,required=True)
        cmd.add_argument("--sha256",required=True)
    recover=sub.add_parser("recover")
    recover.add_argument("destination",type=Path)
    selection=recover.add_mutually_exclusive_group()
    selection.add_argument("--before",type=int,help="exclusive capture finish time (Unix seconds)")
    selection.add_argument("--point",help="exact retained point id")
    args=parser.parse_args()
    config=args.config.absolute()
    if args.op=="serve":
        with bounded():
            serve(Vault(config),sys.stdin.buffer,sys.stdout.buffer)
        return
    if args.op=="init":
        private(config.parent)
        require(not any(config.parent.iterdir()),"请为独立副本准备空目录")
        cfg=dict(group=args.group,source=args.source,node=args.node,kib=args.kib,version=args.sha256)
        validate_config(dict(cfg,quotaGiB=args.quota_gib))
        pin(config,cfg,args.launch)
        if args.shared:
            enable_shared(config,args.quota_gib)
        print("已保存离线恢复程序，请立即执行 sync 和 check")
        return
    if args.op=="enable-shared":
        enable_shared(config,args.quota_gib)
        return
    if args.op in ("run","sync"):
        replicate(config,args.op=="run")
        return
    store,cfg=open_replica(config)
    if args.op in ("protect","unprotect","audit"):
        require(cfg.get("shared"),"请先启用长期备份")
        if args.op=="audit":
            print("完整核验通过",store.audit(),"个恢复点")
        else:
            store.protect(args.point,args.op=="protect")
            print("本机恢复点保护状态已更新")
    elif args.op=="pin":
        pin(config,dict(cfg,version=args.sha256),args.launch,store)
    elif args.op=="list":
        with store.locked():
            print("下列批次仅列清单，恢复时逐块校验")
            if cfg.get("shared"):
                state=store.load()
                for row in state["rows"]:
                    print(time.strftime("%Y-%m-%d %H:%M:%S",time.localtime(row["start"])),
                          row["id"],"已保护" if row["id"] in state["holds"] else "")
                return
            try:
                entries=store.generations()
            except vault.Damaged:
                entries=store._read(store.mirror)
                print("警告，使用备用清单")
            for i,item in enumerate(entries):
                print("批次",i,"采集开始",time.strftime("%Y-%m-%d %H:%M:%S",time.localtime(item["start"])),
                      "完成时间戳",item["finish"],"分线进度",[r["seq"] for r in item["lanes"]])
    elif args.op=="check":
        restore(store,cfg)
    elif args.op=="recover":
        restore(store,cfg,args.destination,args.before,point=args.point)
        print("已交付独立恢复目录，请先永久隔离旧组，再向空白新机导入")


if __name__=="__main__":
    try:
        main()
    except agent.TRANSIENT+(RecursionError,) as error:
        raise SystemExit(problem(error)) from None
