#!/usr/bin/python3
"""Opt-in release companion for an authenticated resource-host portal."""
import argparse
import errno
import fcntl
import json
import hashlib
import http.client
import os
from pathlib import Path
import re
import secrets
import socketserver
import stat
import threading
import time

import fleet
import delivery
from agent import LIMIT, TRANSIENT, Refused, digest, origin, require


def login_counts(data):
    """Copy only counters understood by the portal, including during rolling upgrades."""
    sources, limited = data.get("sources"), data.get("limited")
    if not isinstance(sources,dict) or not isinstance(limited,dict) or type(sources.get("enabled")) is not bool:
        return None
    values = {k:sources.get(k) for k in ("active","bans","denied","untracked")}
    values.update(sessions=limited.get("/session"), maintenance=limited.get("/session/maintenance"),
                  choices=limited.get("/session/choices"))
    if all(type(v) is int and 0<=v<2**53 for v in values.values()):
        return dict(values, enabled=sources["enabled"])
    return None


class Observed(fleet.Controller):
    def __init__(self, board):
        super().__init__(board.config, board.journal, board.rpc)
        self.board = board
        self.restored = False

    def restore(self):
        super().restore()
        self.restored = True

    def inspect(self):
        rows = super().inspect()
        self.board.observed(rows)
        return rows

    def report(self,record):
        message="玩家验收已完成"
        if record["status"]=="running":
            message=("正在验证浏览器测试入口，游戏服继续运行" if record["browser"]["status"]=="running"
                     else "正在隔离验收目标版本，游戏服继续运行")
        self.board.update(acceptance=record,message=message)

    def call(self, i, op, batch=None):
        if op in ("switch", "restore"):
            step = len(batch["touched"])
            restoring = op == "restore"
            self.board.update(active=i, done=(len(self.nodes)-step if restoring else step-1),
                              message=("正在恢复旧版 · 节点 " if restoring else "正在排空并切换 · 节点 ")+str(i))
            result = super().call(i, op, batch)
            self.board.update(message="正在检查全部副本、分线与管理主控")
            return result
        return super().call(i, op, batch)


class Board:
    def __init__(self, config, rpc=fleet.remote):
        self.config = json.loads(config.read_text())
        self.public = Path(self.config["public"]).resolve(strict=True)
        self.folder = config.resolve().parent
        self.rpc = rpc
        origin(self.config["origin"])
        require(self.public not in (self.folder,*self.folder.parents), "版本清单不可公开")
        self.journal = self.folder / "versions.json"
        self.inbox = self.folder / "inbox"
        self.inbox.mkdir(mode=0o700, exist_ok=True)
        require(self.inbox.resolve()==self.inbox, "待发布目录必须独立")
        self.lock = threading.RLock()
        self.data = dict(busy=False, ready=False, recover=False, current=None, previous=None,
                         active=0, done=0, nodes=[], versions=[], inbox=[], total=len(self.config["nodes"]),
                         group=self.config["group"], message="正在读取各机版本", nonce=secrets.token_hex(16))
        self.at = 0
        self.result = ""
        self.changed = threading.Event()
        self.worker = None
        self.config_path=config
        self.delivery=None
        self.drill_host=None
        self.drill_wake=threading.Event()
        self.backup_active=threading.Event()
        self.update(starter=self.config.get("starter"))

    def backups(self,portal):
        from vault import Damaged, LowSpace, Vault, tunnel
        while True:
            self.backup_active.set()
            state=dict(active=True,ok=False,at=0,lanes=0,sent=0)
            try:
                store=Vault(self.config_path)
                require(store.group==self.config["group"],"请重启版本服务")
                try:
                    past=store.generations()
                except Damaged:
                    # Keep the board red. A fresh capture may repair from
                    # the matching mirror, never from a stale generation.
                    past=[]
                    state["reason"]="damaged"
                if past:
                    state.update(at=past[0]["start"],lanes=len(past[0]["lanes"]))
                    # Never infer recoverability from the age of the directory.
                    # A damaged previous generation must not prevent repair.
                    try:
                        store.verify(past[0])
                        state["ok"]=True
                    except Damaged:
                        state["reason"]="damaged"
                    except TRANSIENT:
                        pass
                del past
                self.update(backup=state.copy())
                def progress(transfer):
                    # A release preflight can invalidate the previous generation
                    # while we download. Progress alone must never re-enable it.
                    with self.lock:
                        self.data["backup"]=dict(self.data["backup"],transfer=transfer)
                    state["transfer"]=transfer
                item=store.capture(tunnel(portal),progress=progress)
                state.update(at=item["start"],lanes=len(item["lanes"]),sent=item["sent"],ok=True)
                state.pop("reason",None)
            except TRANSIENT as error:
                state["ok"]=False
                if isinstance(error,LowSpace) or (isinstance(error,OSError) and
                                                  error.errno in (errno.ENOSPC,errno.EDQUOT)):
                    state["reason"]="space"
                elif isinstance(error,Damaged):
                    state["reason"]="damaged"
            state["active"]=False
            self.update(backup=state)
            self.backup_active.clear()
            if state["ok"]:
                self.drill_wake.set()
            time.sleep(60 if state["ok"] else 15)

    def drill_delay(self):
        with self.lock:
            if self.data["busy"] or self.data["recover"]:
                return "upgrade"
            if self.backup_active.is_set():
                return "transfer"
        return None

    def rehearse(self):
        import rehearsal
        with self.lock:
            if self.drill_delay()=="upgrade":
                self.update(drill=dict(status="waiting",stage="upgrade"))
                return 60
            host=self.drill_host if time.monotonic()-self.at<=60 else None
        try:
            result=rehearsal.schedule(self.config_path,host,self.drill_delay,lambda d:self.update(drill=d))
        except BlockingIOError:
            result=dict(status="running")
        except TRANSIENT+(AttributeError,IndexError):
            result=dict(status="failed",stage="disk")
        with self.lock:
            if result.get("status")=="passed" and (self.data["busy"] or
                    not host or not self.drill_host or any(host.get(k)!=self.drill_host.get(k)
                    for k in ("version","backupId","group"))):
                result["historical"]=True
            self.update(drill=result)
        return 20 if result.get("stage") in ("capacity","transfer") else 60

    def rehearsals(self):
        while True:
            self.drill_wake.clear()
            delay=self.rehearse()
            self.drill_wake.wait(delay)

    def update(self, **fields):
        with self.lock:
            self.data.update(fields)

    def snapshot(self):
        with self.lock:
            result = self.data.copy()
            if self.delivery:
                result['delivery']=self.delivery.view()
            if self.config.get("starter"):
                from offsite import receipt
                root=self.folder/"backups"/self.config["group"]
                result["offsite"]=receipt(root,self.drill_host,int(time.time()))
            if result.get("backup",{}).get("at"):
                backup=result["backup"]
                result["backup"]=dict(backup,age=int(time.time())-backup["at"])
            if (result.get("drill",{}).get("status")=="passed" and
                    (result["busy"] or result.get("stale") or time.monotonic()-self.at>60 or
                     result.get("backup",{}).get("ok") is False or
                     time.time()>=result["drill"]["next"])):
                result["drill"]=dict(result["drill"],historical=True)
            if not result["busy"] and time.monotonic()-self.at > 60:
                result.update(ready=False, stale=True, message="检查已过期，请核对版本服务和 SSH 连接")
            return result

    def quality(self):
        # Aggregate only. Never forward the login response or credentials to the browser.
        while True:
            conn = http.client.HTTPConnection("127.0.0.1", 8922, timeout=1)
            clean = []
            limits = None
            try:
                conn.request("GET","/internal/quality")
                res = conn.getresponse()
                data = json.loads(res.read(8192))
                if res.status==200 and data["group"]==self.config["group"]:
                    limits = login_counts(data)
                    for i in self.config["nodes"] if self.config.get("probe") else ():
                        r = data["quality"].get(i)
                        if (r and type(r["count"]) is int and 1<=r["count"]<=4096
                                and type(r["miss"]) is int and 0<=r["miss"]<=100
                                and all(r[k] is None or type(r[k]) is int and 0<=r[k]<=1500
                                        for k in ("ms","jitter"))):
                            clean.append(dict(id=int(i),count=r["count"],ms=r["ms"],jitter=r["jitter"],miss=r["miss"]))
            except (OSError,http.client.HTTPException,KeyError,ValueError,TypeError,AttributeError):
                clean = []
            finally:
                conn.close()
            self.update(quality=clean, loginLimits=limits)
            time.sleep(10)

    def observed(self, rows):
        nodes = [dict(id=i, primary=i==r["primary"], extra=r["extra"], version=r["version"],
                      players=r["players"], ready=r["ready"]) for i,r in sorted(rows.items())]
        self.update(nodes=nodes)

    def catalogue(self, c):
        releases = c.state["versions"]
        available = []
        for path in sorted(self.inbox.iterdir()):
            if (path.name in releases or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}",path.name)
                    or path.is_symlink() or not path.is_file() or not 0 < path.stat().st_size <= LIMIT):
                continue
            try:
                available.append(dict(name=path.name, sha=digest(path)))
            except (Refused,OSError):
                continue
            if len(available)==16:
                break
        fingerprint = hashlib.sha256(json.dumps(c.state,sort_keys=True).encode()).hexdigest()
        return dict(revision=fingerprint, acceptance=c.state.get("acceptance"), versions=[dict(name=k,sha=v) for k,v in reversed(list(releases.items()))][:96],
                    previous=c.state.get("previous"), inbox=available, recover="pending" in c.state)

    def refresh(self):
        with self.lock:
            if self.data["busy"]:
                return
            nonce = self.data["nonce"]
        new = dict(ready=False, current=None, stale=False)
        try:
            c = Observed(self)
            new.update(self.catalogue(c))
            rows = fleet.Controller.inspect(c)
            version = next(iter(rows.values()))["version"]
            if all(r["version"]==version for r in rows.values()):
                new["current"] = version
            try:
                fleet.healthy(rows, c.group, dict.fromkeys(rows, version),c.starter)
                message="单机升级会短暂停服，建议先核对异地备份。" if c.starter else "全部节点已确认，可逐台切换。"
                new.update(ready=True,message=self.result or message)
            except Refused as e:
                new["message"] = str(e)
            if new["recover"]:
                new["message"] = "升级批次未完成，请检查节点后恢复旧版。"
        except TRANSIENT:
            rows = None
            new["stale"] = True
            new["message"] = "版本检查失败，请核对 SSH、清单与节点服务。"
        with self.lock:
            if nonce != self.data["nonce"] or self.data["busy"]:
                return
            self.at = time.monotonic()
            starter=self.config.get("starter")
            host=rows.get(starter) if rows and starter else None
            if host!=self.drill_host:
                previous=self.drill_host or {}
                self.drill_host=host
                if any((host or {}).get(k)!=previous.get(k) for k in ("version","backupId","group")):
                    if "drill" in self.data:
                        self.update(drill=dict(self.data["drill"],historical=True))
                    self.drill_wake.set()
            if rows:
                self.observed(rows)
            else:
                new["nodes"] = []
            if any(self.data.get(k)!=v for k,v in new.items()):
                new["nonce"] = secrets.token_hex(16)
            self.update(**new)

    def command(self, text):
        if text == "status":
            return self.snapshot()
        require(text.count("/")==3,"管理请求格式异常")
        group, nonce, op, name = text.split("/")
        with self.lock:
            s = self.snapshot()
            require(not s["busy"] and not s.get("stale") and group==s["group"] and nonce==s["nonce"] and
                    time.monotonic()-self.at <= 60, "状态已改变")
            if op=="protect":
                from offsite import request_hold
                require(self.config.get("starter"),"需要独立分线存档组")
                request_hold(self.folder/"backups"/group,name,s.get("offsite"))
                self.update(nonce=secrets.token_hex(16))
                return self.snapshot()
            if op=="delivery":
                require(self.delivery and s["delivery"]["online"],"资源服未连接")
                self.delivery.apply(name)
                self.update(nonce=secrets.token_hex(16))
                return self.snapshot()
            require(op in ("publish","rollout","rollback","recover") and
                    (op=="recover") == s["recover"], "批次不匹配")
            if op in ("rollback","recover"):
                require(name=="-", "意外的参数")
                target = s["previous"]
            else:
                entries=s["inbox" if op=="publish" else "versions"]
                target=next((r["sha"] for r in entries if r["name"]==name),None)
                require(target and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}",name), "未登记的文件")
            if op in ("rollout","rollback"):
                if self.config.get("starter"):
                    b=s.get("backup",{})
                    require(b.get("ok") is True and 0<=time.time()-b.get("at",0)<=300,
                            "请先完成一次异地备份")
                require(s["ready"] and target and target!=s["current"], "不可切换")
            self.update(busy=True,active=0,done=0,ready=False,nonce=secrets.token_hex(16),
                        message="正在校验文件" if op=="publish" else "正在核对版本与节点，准备切换")
            self.worker=threading.Thread(target=self.execute,args=(op,name,target,s))
            self.worker.start()
            return self.snapshot()

    def execute(self, op, name, target, expected):
        result="操作未完成，请检查 SSH、节点状态和恢复记录。"
        try:
            with (self.folder/"fleet.lock").open("a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                c=Observed(self)
                current=self.catalogue(c)
                require(all(expected[k]==v for k,v in current.items()), "版本清单变化")
                if op=="publish":
                    path=self.inbox/name
                    require(not path.is_symlink() and digest(path)==target, "文件已变化")
                    fleet.publish(self.public,name,path,c.state,expected=target)
                    c.write()
                    result="已发布 "+name+"，游戏服仍使用当前版本。"
                elif op=="recover":
                    c.restore()
                    result="已完成中断批次的恢复。"
                else:
                    try:
                        c.rollout(target, baseline_version=expected["current"])
                    except (fleet.AcceptanceError,fleet.BackupError) as error:
                        if isinstance(error,fleet.BackupError) or c.state["acceptance"]["stage"]=="backup":
                            with self.lock:
                                self.update(backup=dict(self.data.get("backup",{}),ok=False))
                        result=str(error)
                        return
                    except TRANSIENT:
                        if c.restored:
                            result="切换检查未通过，已自动恢复旧版。请检查失败节点的启动日志。"
                            return
                        raise
                    result="全组已完成切换并通过健康检查。"
        except TRANSIENT:
            result="操作未完成，请核对当前版本和恢复记录。"
        finally:
            with self.lock:
                self.result=result
                self.at=0
                self.update(active=0, busy=False, message=result, nonce=secrets.token_hex(16))
            self.changed.set()

    def run(self):
        while True:
            self.changed.clear()
            self.refresh()
            self.changed.wait(20)


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(1)
        try:
            data=self.request.makefile("rb").read(133)
            require(len(data)<=132,"请求过长")
            reply=self.server.board.command(data.decode("ascii"))
            body=json.dumps(reply,ensure_ascii=False,separators=(",",":")).encode()
            # Keep version management available even at the portal limit.
            if len(body)>65536 and (reply.get("offsite") or {}).get("history"):
                history=reply["offsite"]["history"]
                history["omitted"]=len(history.pop("points"))
                body=json.dumps(reply,ensure_ascii=False,separators=(",",":")).encode()
        except TRANSIENT:
            body=b"busy"
        self.request.sendall(body)


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--config",type=Path,default=Path("fleet.json"))
    p.add_argument("--portal",type=Path,required=True)
    args=p.parse_args()
    os.umask(0o077)
    board=Board(args.config)
    root=args.portal.resolve(strict=True)
    require(board.public not in (root,*root.parents) and root.stat().st_uid==os.geteuid()
            and not root.stat().st_mode & 0o022, "请使用可信管理入口目录")
    with (root/"release.lock").open("a") as lock:
        fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        path=root/"release.sock"
        if path.exists():
            require(stat.S_ISSOCK(path.lstat().st_mode),"版本服务路径冲突")
            path.unlink()
        with socketserver.UnixStreamServer(str(path),Handler) as server:
            server.board=board
            try:
                board.delivery=delivery.Control(board.folder,board.config)
                threading.Thread(target=board.delivery.run,daemon=True).start()
            except TRANSIENT:
                print("资源分发设置不可用，请检查私有目录和组号。其他管理服务继续运行。",flush=True)
            threading.Thread(target=board.run,daemon=True).start()
            if board.config.get("starter"):
                threading.Thread(target=board.backups,args=(root,),daemon=True).start()
                threading.Thread(target=board.rehearsals,daemon=True).start()
            threading.Thread(target=board.quality,daemon=True).start()
            try:
                server.serve_forever()
            finally:
                path.unlink(missing_ok=True)


if __name__=="__main__":
    main()
