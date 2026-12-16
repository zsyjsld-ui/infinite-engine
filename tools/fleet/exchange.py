#!/usr/bin/python3
"""Bounded same-origin asset rendezvous. No player traffic on the login listener."""
from collections import deque
import hashlib
import hmac
import http.server
import json
import math
from pathlib import Path
import re
import secrets
import sys
import threading
import time

import delivery
import login
from agent import Refused, require


class Exchange:
    def __init__(self,config,path):
        self.login_key=login.key(config["secret"])
        self.group=config["group"]
        self.path=path
        self.lock=threading.Lock()
        self.users={}
        self.samples=deque(maxlen=4096)
        self.revision,self.floor,self.key=delivery.settings(path,self.group)
        self.checked=0

    def expire(self,now):
        if now-self.checked>=1:
            rev,rate,key=delivery.settings(self.path,self.group)
            require(key==self.key,"Restart exchange after key rotation")
            self.revision,self.floor,self.checked=rev,rate,now
            for tag,user in list(self.users.items()):
                if now-user["at"]>25:
                    self.remove(tag)
        while self.samples and self.samples[0][0]<now-120:
            self.samples.popleft()

    def remove(self,tag):
        user=self.users.pop(tag,None)
        if user:
            for other in user["links"]:
                if other in self.users:
                    self.users[other]["links"].pop(tag,None)

    def summary(self):
        with self.lock:
            self.expire(time.monotonic())
            times=sorted(x[3] for x in self.samples if x[3])
            # A long UI history is useful, but should not steer current traffic.
            # Count accounts, never tabs, and do not export session identities.
            now=time.monotonic()
            rows=[x for x in self.samples if now-x[0]<=30]
            waits=sorted(x[3] for x in rows if x[3])
            recent=dict(peerBytes=sum(x[1] for x in rows),sourceBytes=sum(x[2] for x in rows),
                        receivers=len({x[4] for x in rows if x[1]}),
                        uploaders=len({x["alias"] for x in self.users.values() if x["share"] and now-x["at"]<=10}),
                        samples=len(waits),players=len({x[4] for x in rows if x[3]}),
                        p95=waits[math.ceil(len(waits)*.95)-1] if waits else 0)
            return dict(group=self.group,revision=self.revision,recent=recent,
                        peerBytes=sum(x[1] for x in self.samples),sourceBytes=sum(x[2] for x in self.samples),
                        uploaders=sum(x["share"] for x in self.users.values()),samples=len(times),
                        p95=times[math.ceil(len(times)*.95)-1] if times else 0)

    def handle(self,token,payload):
        require(type(payload) is dict and set(payload)<={"version","session","join","share","signals","report","leave"},"Bad message")
        version=payload.get("version")
        require(type(version) is str and re.fullmatch("[0-9a-f]{64}",version),"Bad version")
        who=login.identity(self.login_key,token)
        now=time.monotonic()
        session=payload.get("session","")
        require(type(session) is str and len(session)<=64,"Bad session")
        with self.lock:
            self.expire(now)
            user=self.users.get(session)
            if user and (user["version"]!=version or (who and user["account"]!=who[0])):
                return 403,{},{}
            if not user:
                if not who:
                    return 401,{},{}
                if len(self.users)>=1024:
                    return 503,{},{}
                session=secrets.token_hex(24)
                # The per-account alias is stable across tabs, slots and reconnects.
                alias=hmac.new(self.key,("player/"+str(who[0])).encode(),hashlib.sha256).hexdigest()[:32]
                old=[k for k,v in self.users.items() if v["account"]==who[0]]
                if len(old)>=3:
                    self.remove(min(old,key=lambda tag:self.users[tag]["at"]))
                user=dict(account=who[0],alias=alias,at=now-1,version=version,share=False,links={},queue=[],until=now+3600)
                self.users[session]=user
            if payload.get("leave") is True or now>=user["until"]:
                self.remove(session)
                return 200,{},dict(left=True)
            if now-user["at"]<.35:
                return 429,{"Retry-After":"1"},{}
            user["at"]=now
            report=payload.get("report")
            if report is not None:
                require(type(report) is list and len(report)==3 and
                        all(type(x) is int and 0<=x<=limit for x,limit in zip(report,[1<<30,1<<30,600000])),"Invalid sample")
                self.samples.append((now,*report,user["alias"]))
            join=payload.get("join") is True
            user["share"]=join and payload.get("share") is True
            for other,(pair,dial) in list(user["links"].items()):
                if not join or not (self.users[other]["share"] if dial else user["share"]):
                    self.users[other]["links"].pop(session,None)
                    del user["links"][other]
            if join and len(user["links"])<2:
                # Two contributors can exchange content, but reserve a slot on
                # each of them for a downloader. Avoid always picking the first
                # two accounts, or picking two tabs on the same uplink.
                busy={self.users[k]["account"] for k in user["links"]}
                candidates=list(self.users.items())
                secrets.SystemRandom().shuffle(candidates)
                for other,remote in candidates:
                    if user["share"] and user["links"]:
                        break
                    if (remote["account"]==user["account"] or remote["account"] in busy or not remote["share"] or
                            remote["version"]!=version or len(remote["links"])>=(1 if user["share"] else 2) or
                            now-remote["at"]>10):
                        continue
                    busy.add(remote["account"])
                    pair=secrets.token_hex(12)
                    user["links"][other]=(pair,True)
                    remote["links"][session]=(pair,False)
                    if len(user["links"])>=2:
                        break
            signals=payload.get("signals",[])
            require(type(signals) is list and len(signals)<=2,"Invalid message count")
            for msg in signals:
                require(type(msg) is dict and set(msg)=={"pair","type","sdp"} and
                        type(msg["sdp"]) is str and 0<len(msg["sdp"])<=8192,"Invalid description")
                for other,(pair,dial) in user["links"].items():
                    if pair==msg["pair"] and msg["type"]==("offer" if dial else "answer"):
                        inbox=self.users[other]["queue"]
                        if len(inbox)<2:
                            inbox.append(msg)
            inbox,user["queue"]=user["queue"],[]
            key=login.sign(self.key,user["alias"]+"."+str(int(time.time())+120))
            return 200,{},dict(session=session,ticket=key,floor=self.floor,revision=self.revision,
                               peers=[dict(pair=p,dial=d,serves=self.users[k]["share"]) for k,(p,d) in user["links"].items()],signals=inbox)


class Handler(login.Handler):
    def do_GET(self):
        if self.path!="/internal/exchange":
            return self.reply(404,{},{})
        self.reply(200,{},self.server.exchange.summary())

    def do_POST(self):
        lengths=self.headers.get_all("Content-Length",[])
        if (self.path!="/session/assets" or self.headers.get("Content-Type")!="application/json"
                or len(lengths)!=1 or not re.fullmatch("[0-9]{1,5}",lengths[0]) or int(lengths[0])>20000
                or "Transfer-Encoding" in self.headers or self.headers.get("Sec-Fetch-Site","same-origin")!="same-origin"):
            return self.reply(400,{},{})
        try:
            payload=json.loads(self.rfile.read(int(lengths[0])))
            self.reply(*self.server.exchange.handle(self.credential(),payload))
        except (OSError,ValueError,TypeError,KeyError,AttributeError,RecursionError,Refused):
            self.reply(400,{},{})


class Server(login.Server):
    def __init__(self,exchange,port=8924):
        self.exchange=exchange
        self.capacity=threading.BoundedSemaphore(24)
        http.server.ThreadingHTTPServer.__init__(self,("127.0.0.1",port),Handler)


if __name__=="__main__":
    cfg=Path(sys.argv[1])
    with Server(Exchange(json.loads(cfg.read_text()),cfg.with_name("delivery.json"))) as server:
        server.serve_forever()
