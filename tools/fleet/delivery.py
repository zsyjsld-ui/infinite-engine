"""Private policy and read-only origin feedback for public map blocks."""
import http.client
import json
from pathlib import Path
import re
import secrets
import time

import fleet
from agent import require

def settings(path,group):
    line=json.loads(path.read_text())
    require(isinstance(line,str) and re.fullmatch(
        r"IEAS1 [0-9a-f]{12} [0-9a-f]{16} [0-9]{1,6} [0-9a-f]{64}",line),"资源策略文件错误")
    _,owner,revision,rate,secret=line.split(" ")
    require(owner==group and (int(rate)==0 or 256<=int(rate)<=100000),"资源策略与服务器组不匹配")
    return revision,int(rate),bytes.fromhex(secret)


def change(path,group,rate,*,initial=False):
    require(re.fullmatch("[a-f0-9]{12}",group) and (rate==0 or 256<=rate<=100000),"请核对托底速度")
    key=secrets.token_bytes(32) if initial else settings(path,group)[2]
    revision=secrets.token_hex(8)
    fleet.save(path,f"IEAS1 {group} {revision} {rate} {key.hex()}")
    return dict(revision=revision,floor=rate)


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


class Control:
    def __init__(self,folder,cfg):
        self.path=Path(folder)/"delivery.json"
        self.group=cfg["group"]
        self.port=cfg.get("resourcePort",8920)
        require(type(self.port) is int and 1<=self.port<=65535,"请核对资源服端口")
        if not self.path.exists():
            change(self.path,self.group,0,initial=True)
        rev,rate,_=settings(self.path,self.group)
        self.policy=dict(revision=rev,floor=rate)
        self.previous=None
        self.at=0
        self.observed={}

    def apply(self,name):
        require(re.fullmatch(r"all|[1-9][0-9]{2,5}",name),"资源模式错误")
        self.policy=change(self.path,self.group,0 if name=="all" else int(name))

    def view(self):
        online=time.monotonic()-self.at<12 and bool(self.observed)
        info=self.observed if online else {}
        return dict(self.policy,**info,online=online,
                    applied=online and self.policy["revision"]==info["ack"] and self.policy["floor"]==info["liveFloor"])

    def refresh(self):
        stats=sample(self.port,"/internal/delivery")
        exchange=sample(8924,"/internal/exchange")
        if not isinstance(stats,dict) or stats.get("group")!=self.group or not (
            isinstance(stats.get("revision"),str) and re.fullmatch("[0-9a-f]{16}",stats["revision"]) and
            all(type(stats.get(k)) is int and 0<=stats[k]<=cap for k,cap in
                [("target",2**32-1),("bytes",2**63-1),("active",64),("anonymous",64),("floor",100000)])):
            self.observed={}
            return
        now=time.monotonic()
        rate=None
        if self.previous and now>self.at and stats["bytes"]>=self.previous["bytes"]:
            rate=round((stats["bytes"]-self.previous["bytes"])*.008/(now-self.at))
        self.at,self.previous=now,stats
        info=dict(ack=stats["revision"],liveFloor=stats["floor"],target=stats["target"],active=stats["active"],
                  anonymous=stats["anonymous"],used=rate)
        names=("peerBytes","sourceBytes","samples","p95","uploaders")
        if (isinstance(exchange,dict) and exchange.get("group")==self.group and
            exchange.get("revision")==stats["revision"] and
            all(type(exchange.get(k)) is int and 0<=exchange[k]<2**53 for k in names)):
            info["exchange"]={k:exchange[k] for k in names}
        self.observed=info

    def run(self):
        while True:
            self.refresh()
            time.sleep(3)
