#!/usr/bin/python3
"""Bounded same-origin asset rendezvous. No player traffic on the login listener."""
from collections import deque
import hashlib
import hmac
import heapq
import http.server
import json
import math
from pathlib import Path
import re
import secrets
import sys
import threading
import time
from typing import NamedTuple

import delivery
import login
from agent import Refused, require


class Pair(NamedTuple):
    id: str
    receives: bool  # The matching role, independent of who starts WebRTC.
    dial: bool
    supplemental: bool = False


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
            # Only the latest successful receipt per account can vote. Keep
            # these distinct from origin writes, which may stop at a proxy.
            speeds={}
            for u in self.users.values():
                at,rev,kbps=u.get("speed",(0,None,0))
                if rev==self.revision and now-at<=15 and at>speeds.get(u["alias"],(-1,0))[0]:
                    speeds[u["alias"]]=(at,kbps)
            rates=sorted(rate for _,rate in speeds.values())
            if len(rates)>=5:
                recent.update(originPlayers=len(rates),originMedian=rates[len(rates)//2])
            return dict(group=self.group,revision=self.revision,recent=recent,
                        peerBytes=sum(x[1] for x in self.samples),sourceBytes=sum(x[2] for x in self.samples),
                        uploaders=sum(x["share"] for x in self.users.values()),samples=len(times),
                        p95=times[math.ceil(len(times)*.95)-1] if times else 0)

    @staticmethod
    def quality(payload):
        # Optional after selection=1. Never accept an identity or a global
        # reputation score. Each observation is scoped to one current pair.
        data=payload.get("quality")
        if data is None:
            return 2048,[]
        require(type(data) is dict and set(data)=={"budget","results"} and
                type(data["budget"]) is int and 0<=data["budget"]<=8192 and
                type(data["results"]) is list and len(data["results"])<=2,"Invalid peer report")
        seen=set()
        for row in data["results"]:
            require(type(row) is list and len(row)==3 and type(row[0]) is str and
                    re.fullmatch("[0-9a-f]{24}",row[0]) and row[0] not in seen and
                    row[1] in ("ok","ready","drop","fail") and type(row[2]) is int and
                    0<=row[2]<=8192 and bool(row[2])==(row[1]=="ok"),"Invalid pair result")
            seen.add(row[0])
        return data["budget"],data["results"]

    def feedback(self,user,rows,now):
        history=user["history"]
        for pair,outcome,kbps in rows:
            other=next((tag for tag,link in user["links"].items() if link.id==pair),None)
            if not other:
                continue
            remote=self.users[other]
            key=remote["alias"]
            score=history.pop(key,None)
            if not score or now-score["at"]>120:
                score=dict(good=0,bad=0,rate=0,until=0)
            score["at"]=now
            if outcome in ("fail","drop"):
                score["bad"]=min(8,score["bad"]+(outcome=="fail"))
                score["until"]=now+(30 if outcome=="fail" else 10)
                remote["links"].pop(user["tag"],None)
                del user["links"][other]
            else:
                score["good"]=min(8,score["good"]+1)
                if kbps:
                    score["rate"]=(score["rate"]+kbps)//2 if score["rate"] else kbps
            if len(history)>=16:
                history.pop(next(iter(history)))
            history[key]=score

    def match(self,user,now):
        # Leave a second slot on each contributor for a download-only player.
        limit=1 if user["share"] else 2
        if len(user["links"])>=limit:
            return
        mixed=user["mixed"]
        fresh=now-user["created"]<5
        # Give new downloaders a first link before allocating spare links.
        # Volunteers with mounted packs initially leave both slots for demand.
        if mixed and fresh and (user["packed"] or user["links"]):
            return
        slots=limit-len(user["links"])
        if mixed:
            slots=min(slots,1)
        busy={self.users[k]["account"] for k in user["links"]}
        busy.add(user["account"])
        candidates={}
        for other,remote in self.users.items():
            account=remote["account"]
            # A late volunteer may borrow a spare download slot after the
            # initial matching round. Never displace a healthy pair.
            extra=(mixed and remote["mixed"] and user["share"] and not user["packed"]
                   and now-user["created"]>=2 and len(remote["links"])==1)
            if (account in busy or not remote["share"] or remote["version"]!=user["version"] or
                    (len(remote["links"])>=limit and not extra) or now-remote["at"]>10):
                continue
            if mixed and remote["mixed"]:
                # Give simultaneous cold volunteers one poll to find each
                # other. Receivers can use mounted packs during that round.
                if (now-user["created"]<2 and user["share"] and remote["packed"] or
                        now-remote["created"]<2 and not user["share"] and not remote["packed"]):
                    continue
                if user["packed"] and remote["packed"] and now-remote["created"]<5:
                    continue
                if not user["share"] and user["links"] and remote["links"]:
                    continue
            # A sharing peer can become the dialler on the next poll.
            # Respect the other end's cooldown without copying its history.
            reverse=remote["history"].get(user["alias"])
            if reverse and now<reverse["until"]:
                continue
            rate=remote["budget"]
            reliability=2/3
            prior=user["history"].get(remote["alias"])
            if prior and now-prior["at"]<=120:
                if now<prior["until"]:
                    continue
                if prior["rate"]:
                    rate=min(rate,prior["rate"])
                reliability=(2+prior["good"])/(3+prior["good"]+prior["bad"])
            # Load matters even for a fast peer. Randomize equal candidates.
            rank=rate*reliability/(1+len(remote["links"]))
            # A pack is a hint, never proof. No paths, digests or cache
            # inventories are collected or sent to a partner.
            if mixed and remote["mixed"] and remote["packed"]:
                rank*=0.5 if user["share"] else 3
            candidate=(rank*(0.25 if extra else 1),other)
            if account not in candidates or candidate>candidates[account]:
                candidates[account]=candidate
        for _,other in heapq.nlargest(slots,candidates.values()):
            pair=secrets.token_hex(12)
            # Keep the role fixed for the life of this pair. The preference
            # affects SDP direction only, never upload consent or slot limits.
            remote=self.users[other]
            dial=user["prefer_offer"] or not remote["prefer_offer"]
            extra=mixed and bool(user["links"] or remote["links"])
            user["links"][other]=Pair(pair,True,dial,extra)
            remote["links"][user["tag"]]=Pair(pair,False,not dial,extra)

    def handle(self,token,payload,*,prefer_offer=False,stripes=False,supply="",origin_kbps=0):
        require(type(payload) is dict and set(payload)<={"version","session","join","share","signals","report","leave","quality","slices","receipts"},"Bad message")
        require(type(payload.get("slices",False)) is bool,"Invalid frame support")
        require(type(payload.get("receipts",False)) is bool and
                (not payload.get("receipts") or payload.get("slices")),"Invalid receipt support")
        budget,results=self.quality(payload)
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
                user=dict(tag=session,account=who[0],alias=alias,at=now-1,version=version,share=False,
                          budget=0,history={},links={},queue=[],created=now,until=now+3600,
                          mixed=False,packed=False,stripes=False,slices=False,receipts=False,prefer_offer=False)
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
            user["share"]=join and payload.get("share") is True and budget>0
            user["budget"]=budget if user["share"] else 0
            user["slices"]=payload.get("slices",False)
            user["receipts"]=payload.get("receipts",False)
            user["prefer_offer"]=prefer_offer
            user["stripes"]=stripes
            user["mixed"]=supply in ("auto","pack")
            user["packed"]=user["share"] and supply=="pack"
            if (join and report and report[1]>=32768 and type(origin_kbps) is int
                    and 0<origin_kbps<=100000):
                user["speed"]=(now,self.revision,origin_kbps)
            if not join:
                user.pop("speed",None)
            self.feedback(user,results,now)
            for other,link in list(user["links"].items()):
                if not join or not (self.users[other]["share"] if link.receives else user["share"]):
                    self.users[other]["links"].pop(session,None)
                    del user["links"][other]
            if join:
                self.match(user,now)
            signals=payload.get("signals",[])
            require(type(signals) is list and len(signals)<=2,"Invalid message count")
            for msg in signals:
                require(type(msg) is dict and set(msg)=={"pair","type","sdp"} and
                        type(msg["sdp"]) is str and 0<len(msg["sdp"])<=8192,"Invalid description")
                for other,link in user["links"].items():
                    if link.id==msg["pair"] and msg["type"]==("offer" if link.dial else "answer"):
                        inbox=self.users[other]["queue"]
                        if len(inbox)<2:
                            inbox.append(msg)
            active={link.id for link in user["links"].values()}
            inbox=[msg for msg in user["queue"] if msg["pair"] in active]
            user["queue"]=[]
            key=login.sign(self.key,user["alias"]+"."+str(int(time.time())+120))
            peers=[]
            for k,link in user["links"].items():
                other=self.users[k]
                peer=dict(pair=link.id,dial=link.dial,serves=other["share"],kbps=other["budget"],
                          slices=other["slices"],receipts=user["receipts"] and other["receipts"])
                if (stripes and other["stripes"] and user["share"] and other["share"]
                        and not (link.supplemental or user["packed"] or other["packed"])
                        and min(user["budget"],other["budget"])>=768):
                    # Complementary offsets without collecting file names or inventories.
                    peer["stripe"]=2*int(link.id[:6],16)+int(link.dial)
                peers.append(peer)
            return 200,{},dict(session=session,ticket=key,floor=self.floor,revision=self.revision,
                               selection=1,slices=True,receipts=True,peers=peers,signals=inbox)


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
            prefer=self.headers.get("X-Infinite-Offer")=="1"
            stripes=self.headers.get("X-Infinite-Stripes")=="1"
            speed=self.headers.get("X-Infinite-Origin-Kbps","")
            kbps=int(speed) if re.fullmatch("[0-9]{1,6}",speed) else 0
            self.reply(*self.server.exchange.handle(self.credential(),payload,prefer_offer=prefer,stripes=stripes,
                       supply=self.headers.get("X-Infinite-Supply",""),origin_kbps=kbps))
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
