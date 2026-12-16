"""Private policy and read-only origin feedback for public map blocks."""
import http.client
import json
from pathlib import Path
import re
import secrets
import threading
import time

import fleet
from agent import Refused, require

LEASE=60


def record(path,group):
    line=json.loads(path.read_text())
    require(isinstance(line,str) and re.fullmatch(
        r"IEAS[12] [0-9a-f]{12} [0-9a-f]{16} [0-9]{1,6} [0-9a-f]{64}(?: [0-9]{1,12})?",line),"资源策略文件错误")
    kind,owner,revision,rate,secret,*extra=line.split(" ")
    require(owner==group and (int(rate)==0 or 256<=int(rate)<=100000),"资源策略与服务器组不匹配")
    require((kind=="IEAS2")==bool(extra) and (not extra or bool(int(rate))==bool(int(extra[0]))),"策略有效期错误")
    return revision,int(rate),bytes.fromhex(secret),int(extra[0]) if extra else None


def settings(path,group):
    revision,rate,key,until=record(path,group)
    if until is not None and not 0<until-int(time.time())<=LEASE:
        rate=0
    return revision,rate,key


def change(path,group,rate,*,initial=False,auto=False,renew=False):
    require(re.fullmatch("[a-f0-9]{12}",group) and (rate==0 or 256<=rate<=100000),"请核对托底速度")
    if initial:
        key=secrets.token_bytes(32)
    else:
        previous,old_rate,key,expiry=record(path,group)
    if renew:
        require(not initial and auto and expiry and rate==old_rate,"策略已变更")
    revision=previous if renew else secrets.token_hex(8)
    until=int(time.time())+LEASE if auto and rate else 0
    kind="IEAS2" if auto else "IEAS1"
    fleet.save(path,f"{kind} {group} {revision} {rate} {key.hex()}"+(f" {until}" if auto else ""))
    return dict(revision=revision,floor=rate,auto=auto),until


def sample(port,path):
    conn=http.client.HTTPConnection("127.0.0.1",port,timeout=.6)
    try:
        conn.request("GET",path)
        res=conn.getresponse()
        if res.status==200:
            return json.loads(res.read(2048))
    except (OSError,ValueError,http.client.HTTPException):
        pass
    finally:
        conn.close()
    return None


class Advisor:
    """Only origin counters can establish pressure. Player reports are advisory."""
    def __init__(self):
        self.pending=[]
        self.resume=0

    def choose(self,now,current,d):
        recent=d.get("recent")
        total=d.get("total")
        active=d["active"]
        target=d["target"]
        if total is None or d["used"] is None or not target:
            return self.reset(now,current,"正在采集资源服出口数据")
        if not recent:
            return self.reset(now,current,"互传监测不可用，优先保障回源")
        # A single player or a slow device cannot trigger a fleet-wide cap.
        wait=recent["p95"] if recent["players"]>=3 and recent["samples"]>=5 else 0
        if wait>=4000:
            return self.reset(now,current,"近期切图较慢，优先保障回源")
        if d.get("slowReceipts"):
            # Receipts can only release an automatic cap. They can neither
            # set a global speed nor reduce another player's allocation.
            return self.reset(now,current,"多名玩家回源较慢，优先全员供给")
        peer=recent["peerBytes"]
        if (recent["uploaders"]<2 or recent["receivers"]<2 or peer<1024*1024 or
                peer*5<peer+recent["sourceBytes"]):
            return self.reset(now,current,"近期有效互传不足，优先保障回源")
        if now<self.resume:
            return current,"刚恢复全员供给，正在观察负载"

        # Count other files on this uplink, but never raise the Rust origin's
        # adaptive limit. Avoid replacing a fast direct link with slower peers.
        available=max(0,target-max(0,total-d["used"]))
        fair=available//max(1,active)
        pressure=total*100>=target*85 or (d["backoff"] and total*100>=target*65)
        # If the imposed cap itself explains low utilization, do not mistake
        # it for disappearing demand. Probe a higher tier as capacity returns.
        capped=current and active and d["used"]*100>=active*current*85
        relief=total*100<target*60 and (not capped or fair>4096)
        goal=current
        reason="每组可用带宽充足，优先全员供给" if fair>4096 else "出口压力较低，优先全员供给"
        if current:
            reason="互传有效，保留回源补给"
            if not active or relief or fair>6144:
                goal=0
                reason="出口压力缓解，恢复全员供给"
        if active and (pressure or capped) and fair<=4096:
            goal=min(2048,max(512,(fair*4//5)//256*256))
            reason="出口持续繁忙，优先互传并按人补给" if pressure else "互传有效，按可用带宽补给"
        if goal and wait>=2500:
            goal=2048
            reason="切图等待上升，提高回源补给"
        if goal==current:
            self.pending.clear()
            return current,reason
        # Varying numbers of concurrent readers often straddle adjacent tiers.
        # Confirm the direction of change, not an exact rate on every poll.
        if self.pending:
            last=self.pending[-1]
            if bool(last)!=bool(goal) or (last>current)!=(goal>current):
                self.pending.clear()
        self.pending.append(goal)
        required=5 if goal==0 else 3
        if len(self.pending)<required:
            return current,("正在确认出口恢复" if not goal else "正在确认带宽和切图负载")
        return self.reset(now,current,reason,sorted(self.pending)[required//2])

    def reset(self,now,current,reason,goal=0):
        self.pending.clear()
        if current and not goal:
            self.resume=now+30
        return goal,reason


def counters(data,names):
    return isinstance(data,dict) and all(type(data.get(k)) is int and 0<=data[k]<2**53 for k in names)


class Control:
    def __init__(self,folder,cfg):
        self.path=Path(folder)/"delivery.json"
        self.group=cfg["group"]
        self.port=cfg.get("resourcePort",8920)
        require(type(self.port) is int and 1<=self.port<=65535,"请核对资源服端口")
        if not self.path.exists():
            change(self.path,self.group,0,initial=True,auto=True)
        rev,rate,_,until=record(self.path,self.group)
        self.policy=dict(revision=rev,floor=rate,auto=until is not None)
        self.until=until
        self.lock=threading.Lock()
        self.advisor=Advisor()
        self.reason="正在采集资源服出口数据"
        self.previous=None
        self.at=0
        self.observed={}

    def apply(self,name):
        require(re.fullmatch(r"all|auto|[1-9][0-9]{2,5}",name),"资源模式错误")
        with self.lock:
            require(name!="auto" or self.observed.get("supportsAuto"),"请更新资源服和互传进程")
            rate=0 if name in ("all","auto") else int(name)
            self.policy,self.until=change(self.path,self.group,rate,auto=name=="auto")
            self.advisor=Advisor()
            self.reason="正在采集资源服出口数据"
            self.previous=None

    def view(self):
        with self.lock:
            online=time.monotonic()-self.at<12 and bool(self.observed)
            info=self.observed if online else {}
            return dict(self.policy,**info,online=online,reason=self.reason if self.policy["auto"] else "",
                        applied=online and self.policy["revision"]==info["ack"] and self.policy["floor"]==info["liveFloor"])

    def refresh(self):
        # No network wait under the manual control lock.
        stats=sample(self.port,"/internal/delivery")
        exchange=sample(8924,"/internal/exchange")
        with self.lock:
            if not isinstance(stats,dict) or stats.get("group")!=self.group or not (
                isinstance(stats.get("revision"),str) and re.fullmatch("[0-9a-f]{16}",stats["revision"]) and
                all(type(stats.get(k)) is int and 0<=stats[k]<=cap for k,cap in
                    [("target",2**32-1),("bytes",2**63-1),("active",256),("anonymous",256),("floor",100000)])):
                self.previous=None
                self.observed={}
                return
            now=time.monotonic()
            info=self.measure(now,stats,exchange)
            self.observed=info
            if not self.policy["auto"] or stats["revision"]!=self.policy["revision"]:
                return
            rate=self.policy["floor"]
            if rate!=stats["floor"]:
                if rate and stats["floor"]==0:
                    self.advisor.reset(now,rate,"")
                    self.policy,self.until=change(self.path,self.group,0,auto=True)
                    self.reason="自动补给已过期，恢复全员供给"
                return
            goal,self.reason=self.advisor.choose(now,rate,info)
            renew=goal==rate and rate and self.until-int(time.time())<=LEASE//2
            if goal!=rate or renew:
                self.policy,self.until=change(self.path,self.group,goal,auto=True,renew=bool(renew))

    def measure(self,now,stats,exchange):
        previous,elapsed=self.previous,now-self.at
        self.at,self.previous=now,stats
        info=dict(ack=stats["revision"],liveFloor=stats["floor"],target=stats["target"],active=stats["active"],
                  anonymous=stats["anonymous"],used=None,total=None,backoff=False)
        full=counters(stats,("totalBytes","ceiling","reductions")) and stats["ceiling"]>=stats["target"]
        if full:
            info["ceiling"]=stats["ceiling"]
        if previous and 0<elapsed<=10 and stats["bytes"]>=previous["bytes"]:
            blocks=stats["bytes"]-previous["bytes"]
            info["used"]=round(blocks*.008/elapsed)
            if full and counters(previous,("totalBytes","reductions")):
                sent=stats["totalBytes"]-previous["totalBytes"]
                if elapsed>=1 and sent>=0 and stats["reductions"]>=previous["reductions"]:
                    info["total"]=round(sent*.008/elapsed)
                    info["backoff"]=stats["reductions"]>previous["reductions"] or stats["target"]*4<stats["ceiling"]*3
        names=("peerBytes","sourceBytes","samples","p95","uploaders")
        if (counters(exchange,names) and exchange.get("group")==self.group and exchange.get("revision")==stats["revision"]):
            info["exchange"]={k:exchange[k] for k in names}
            recent=exchange.get("recent")
            fields=names+("receivers","players")
            if counters(recent,fields):
                info["recent"]={k:recent[k] for k in fields}
                if (counters(recent,("originPlayers","originMedian")) and
                        5<=recent["originPlayers"]<=1024 and 0<recent["originMedian"]<=100000):
                    n,kbps=recent["originPlayers"],recent["originMedian"]
                    # Per-stream receipts include queueing and the last mile.
                    # Compare conservatively against both policy and fair share.
                    expected=stats["target"]//max(n,stats["active"])
                    expected=min(expected,stats["floor"] or expected)
                    info.update(originPlayers=n,originMedian=kbps,
                                slowReceipts=kbps<768 and kbps*2<expected)
        info["supportsAuto"]=full and "recent" in info
        return info

    def run(self):
        while True:
            try:
                self.refresh()
            except (OSError,ValueError,Refused):
                with self.lock:
                    self.reason="策略更新失败，请检查私有目录和磁盘空间"
                    self.previous=None
            time.sleep(3)
