"""Exercise the stock game protocol inside the private restore namespace."""
import base64
import contextlib
import fcntl
import hashlib
import http.client
import json
from pathlib import Path
import secrets
import shutil
import socket
import struct
import subprocess
import tempfile
import threading
import time

import login
from agent import require, sha, digest, LIMIT, TRANSIENT

PROBE="save-roundtrip-v1"
STAGES={30:"login",31:"enter",32:"map",33:"reconnect",34:"save",35:"resume",36:"rollback"}
ORIGIN="wss://game.invalid"


@contextlib.contextmanager
def gateway(node,entry):
    # Neither credential is shared with the production broker or the source host.
    broker=login.Broker(dict(secret=secrets.token_hex(32),starter=node,
        nodes=[dict(id=node,ip="127.0.0.1",key=entry,wss=ORIGIN)]))
    try:
        with login.Server(broker,0) as server:
            thread=threading.Thread(target=server.serve_forever,args=(.05,),daemon=True)
            thread.start()
            try:
                yield broker.secret,server.server_port
            finally:
                server.shutdown()
                thread.join()
    finally:
        broker.pool.shutdown()


def session(gate,account,slot,valid=True):
    secret,port=gate
    token=login.issue(secret,account,slot)
    if not valid:
        token=token[:-1]+("0" if token[-1]!="0" else "1")
    conn=http.client.HTTPConnection("127.0.0.1",port,timeout=5)
    try:
        conn.request("GET",login.SESSION,headers={"Authorization":"Bearer "+token})
        reply=conn.getresponse()
        require(reply.length is not None and reply.length<=16384,"登录响应异常")
        data=json.loads(reply.read())
        if not valid:
            require(reply.status==401 and not data,"无效登录凭证未被拒绝")
            return
        require(reply.status==200 and data["ws"]==f"{ORIGIN}/line/{slot}/ws","无法取得分线票据")
        return data
    finally:
        conn.close()


def ticket(grant,node,lane,account):
    raw=base64.b64decode(grant["token"],validate=True)
    require(len(raw)==76 and raw[:6]==b"NC01\x07\x01","入场票据格式异常")
    channel,actor,lease,epoch,target,authority,map_id=struct.unpack_from("<HQQQIII",raw,6)
    require(actor==account and lease>0 and
            target==authority==node==grant["nodeId"] and
            epoch==int(grant["mapEpoch"])==int(lane["epoch"]) and
            channel==grant["channelId"]==lane["channel"] and
            map_id==grant["mapId"]==lane["map"],"票据与角色、地图或代次不符")
    return raw


def binary(reader):
    # The stock server sends one complete, unmasked binary frame per message.
    header=reader.read(2)
    require(len(header)==2 and header[0]==0x82 and header[1]<128,"未收到二进制游戏帧")
    n=header[1]
    if n>=126:
        width=2 if n==126 else 8
        length=reader.read(width)
        require(len(length)==width,"帧长度缺失")
        n=int.from_bytes(length,"big")
    require(0<n<=1024*1024,"游戏帧大小异常")
    payload=reader.read(n)
    require(len(payload)==n,"游戏帧截断")
    return payload


def handshake(sock,reader):
    nonce=base64.b64encode(secrets.token_bytes(16))
    sock.sendall(b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\n"
                 b"Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: "+nonce+b"\r\n\r\n")
    require(reader.readline(1024).startswith(b"HTTP/1.1 101 "),"未能连接游戏入口")
    headers=http.client.parse_headers(reader)
    expected=base64.b64encode(hashlib.sha1(nonce+b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest()).decode()
    require(headers.get("Sec-WebSocket-Accept")==expected and
            headers.get("Upgrade","").lower()=="websocket","游戏入口握手不符")


def welcome(frame,account):
    require(len(frame)>=96 and frame[:8]==b"NB01\x80\0\0\0","未收到角色欢迎帧")
    epoch,actor,instance=struct.unpack_from("<QQQ",frame,8)
    stream=struct.unpack_from("<Q",frame,72)[0]
    count=struct.unpack_from("<I",frame,88)[0]
    require(epoch and actor==account and instance and stream and len(frame)==96+8*count and
            struct.unpack_from("<II",frame,32)==(50,16) and frame[92:96]==bytes(4),
            "角色身份不符")
    return epoch


def number(frame,pos,end):
    value=0
    for shift in range(0,64,7):
        require(pos<end,"记录被截断")
        b=frame[pos]
        pos+=1
        require(shift<63 or b<=1,"整数越界")
        value|=(b&127)<<shift
        if b<128:
            require(not shift or b,"整数编码异常")
            return value,pos
    raise ValueError("整数越界")


def owner(frame):
    # Accept both encodings in infinite-protocol/battle.rs. Validate the
    # embedded movement frame, not just the outer message kind.
    if frame[:8]==b"NB01\x81\0\0\0":
        require(len(frame)>=48,"缺少角色同步头")
        size,pos=struct.unpack_from("<I",frame,44)[0],48
    elif frame[:8]==b"NB01\x83\0\0\0":
        require(len(frame)>=11 and frame[8]<128,"压缩同步头错误")
        flags=frame[8]>>4
        pos=17 if flags&1 else 9
        for _ in range(1+int(not flags&2)+int(not flags&4)):
            _,pos=number(frame,pos,len(frame))
        size,pos=number(frame,pos,len(frame))
    else:
        return False
    require(size>=8 and pos+size==len(frame) and frame[pos:pos+4]==b"NM04" and
            ((frame[pos+4] in (129,131) and frame[pos+5:pos+8]==bytes(3)) or
             frame[pos+4:pos+6]==b"\x85\0"),"角色同步帧错误")
    return True


@contextlib.contextmanager
def player(lane,raw,account):
    # Resolve the public /line/<slot>/ws mapping only inside this namespace.
    port=19099+lane["slot"]
    require(lane["socket"]==f"127.0.0.1:{port}","分线监听地址不符")
    with socket.create_connection(("127.0.0.1",port),timeout=5) as sock, sock.makefile("rb") as reader:
        handshake(sock,reader)
        mask=secrets.token_bytes(4)
        sock.sendall(bytes((0x82,128+len(raw)))+mask+bytes(b^mask[i%4] for i,b in enumerate(raw)))
        epoch=welcome(binary(reader),account)
        for _ in range(16):
            if owner(binary(reader)):
                break
        else:
            raise ValueError("缺少角色同步")
        yield epoch
        # Closing TCP without a WebSocket close handshake simulates link loss.


def presence(call,slot=None):
    until=time.monotonic()+6
    while time.monotonic()<until:
        parts=json.loads(call("0/state"))["setup"]["partitions"]
        if (parts and (slot is None or sum(p["slot"]==slot for p in parts)==1) and
                all(lane["players"]==int(slot==lane["slot"]) for lane in parts)):
            return
        time.sleep(.1)
    raise ValueError("分线在线状态不符")


def saved_role(frame,slot,account,epoch):
    # Read only the private probe's row from a checksummed IK checkpoint.
    require(96<=len(frame)<=40*1024**2 and frame[:4]==b"IK\x01\x00" and
            hashlib.sha256(frame[:-32]).digest()==frame[-32:],"角色快照不完整")
    pos,end=64,len(frame)-32
    found=None
    count=int.from_bytes(frame[60:64],"little")
    require(count<=250000,"快照记录过多")
    for _ in range(count):
        require(pos<end and frame[pos]==1,"快照记录无效")
        pos+=1
        table,pos=number(frame,pos,end)
        key,pos=number(frame,pos,end)
        n,pos=number(frame,pos,end)
        require(pos+n<=end,"快照长度错误")
        if (table,key)==(slot,account):
            data=frame[pos:pos+n]
            # The engine decodes the full payload on restore. Recognize both
            # supported envelopes here, without accepting unknown generations.
            require(not found and n>42 and any(data[:8]) and data[8]==1 and
                    data[38:42] in (b"IOP1",b"IOP2") and
                    struct.unpack_from("<QQ",data,9)==(epoch,account),"恢复角色不符")
            # A final shutdown checkpoint can advance the revision and
            # simulation clock after disconnect. Keep those separate from
            # the account, role epoch and actual offline player bytes.
            payload=hashlib.sha256(data[8:30])
            payload.update(data[38:])
            found=(int.from_bytes(data[:8],"little"),bytes(data[30:38]),
                   payload.digest())
        pos+=n
    require(pos==end and found,"未恢复测试角色")
    return found


def verify_save(call,state,account,epoch,index=0):
    from vault import parse_index,digest
    group=state["setup"]["group"]
    _,_,size,row=parse_index(call("archive",f"{group}/{index}"),group,index)
    data=bytearray()
    for i,key in enumerate(row["blocks"]):
        block=call("archive-block",row["digest"]+"/"+str(i))
        require(digest(block)==key,"存档分块不匹配")
        data.extend(block)
    require(len(data)==size and digest(data)==row["digest"],"存档不匹配")
    return saved_role(memoryview(data)[data.index(b"\n")+1:],state["setup"]["partitions"][index]["slot"],account,epoch)


def check_restart(before,after):
    require(before["group"]==after["group"] and before["backupId"]==after["backupId"],
            "重启后存档历史不符")
    source,target=before["partitions"],after["partitions"]
    require(len(source)==len(target) and len(source)>=2 and all(
        (a["map"],a["slot"],a["channel"])==(b["map"],b["slot"],b["channel"]) and
        int(b["epoch"])>int(a["epoch"]) for a,b in zip(source,target)
    ),"重启后分线或代次不符")


def journey(node,stage,server,backup):
    entry=secrets.token_hex(32)
    Path("/entry").write_text(entry)
    account=secrets.randbits(63) or 1
    # A starter begins from the real pinned export. For a quorum-only fleet
    # exercise an isolated save made by its actual current release instead.
    with server("/launch" if backup else "/previous",True) as (call,state):
        original=state["setup"]
        home=original["partitions"][0]
        stage(30)
        with gateway(node,entry) as gate:
            session(gate,account,home["slot"],False)
            first=ticket(session(gate,account,home["slot"]),node,home,account)
            stage(31)
            with player(home,first,account) as epoch:
                presence(call,home["slot"])
        stage(34)
        presence(call)
    # Reopen the same isolated durable data with the exact target build.
    with server("/launch",False) as (call,state):
        stage(34)
        verify_save(call,state,account,epoch)
        written=state["setup"]
        check_restart(original,written)
        a,b=written["partitions"][:2]
        stage(30)
        with gateway(node,entry) as gate:
            def issue(lane):
                return ticket(session(gate,account,lane["slot"]),node,lane,account)
            session(gate,account,a["slot"],False)
            again=issue(a)
            stage(35)
            with player(a,again,account) as restored:
                require(restored>epoch,"存档角色代次未推进")
                presence(call,a["slot"])
            presence(call)
            stage(32)
            require(a["map"]!=b["map"] and a["slot"]!=b["slot"],"缺少另一张地图")
            target=issue(b)
            with player(b,target,account) as before:
                presence(call,b["slot"])
            stage(33)
            presence(call)
            fresh=issue(b)
            require(target[16:24]!=fresh[16:24],"重连未签发新租约")
            with player(b,fresh,account) as after:
                require(after>before,"重连未更新角色代次")
                presence(call,b["slot"])
            presence(call)
            stage(32)
            with player(a,issue(a),account) as returned:
                require(returned>restored,"返回原图的角色代次不符")
                presence(call,a["slot"])
            presence(call)

    # Automatic rollback keeps the live data. The original build must be
    # able to read and use the target's latest rows, not just its own backup.
    stage(36)
    with server("/previous",False) as (call,state):
        check_restart(written,state["setup"])
        reopened=state["setup"]["partitions"]
        with gateway(node,entry) as gate:
            for index,last in enumerate((returned,after)):
                verify_save(call,state,account,last,index)
                lane=reopened[index]
                raw=ticket(session(gate,account,lane["slot"]),node,lane,account)
                with player(lane,raw,account) as current:
                    require(current>last,"回退后角色代次未推进")
                    presence(call,lane["slot"])
                presence(call)


def check(folder,config,versions,batch,node,store,host):
    """Return a bounded failure stage. Only a successful child can pass."""
    import rehearsal
    stage="version"
    try:
        public=Path(config["public"]).resolve(strict=True)
        private=folder.resolve(strict=True)
        require(public not in (private,*private.parents),"验收目录不可公开")
        builds={"launch":sha(batch["new"]),"previous":sha(batch["old"])}
        sources={}
        for name,version in builds.items():
            path=public/"releases"/version/"launch"
            require(version in versions.values() and path.resolve()==path and
                    path.is_file() and 0<path.stat().st_size<=LIMIT,"程序未登记或路径无效")
            sources[name]=path
        stage="disk"
        if store is not None:
            private=store.root
        with (private/"rehearsal.lock").open("a") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            needed=sum(p.stat().st_size for p in sources.values())+2*1024**3
            require(shutil.disk_usage(private).free>needed,"验收空间不足")
            with tempfile.TemporaryDirectory(dir=private,prefix="acceptance-") as tmp:
                jail=Path(tmp)
                stage="version"
                for name,path in sources.items():
                    target=jail/name
                    shutil.copyfile(path,target)
                    require(digest(target)==builds[name],"程序摘要异常")
                    target.chmod(0o500)
                if store is not None:
                    stage="backup"
                    item=store.export(jail/"data"/f"node-{node}"/"recover",host=host)
                    require(store.point(item,host["backupId"])==batch["backup"],"恢复点变化")
                stage="isolation"
                rehearsal.runtime(jail)
                code,finished=rehearsal.boot(jail,node,players=True,backup=store is not None)
                if code:
                    return STAGES.get(code,rehearsal.STAGES.get(code,"isolation"))
                require(type(finished) is int and finished>0,"验收进程没有返回结果")
                stage="disk"
        return None
    except subprocess.TimeoutExpired:
        return "timeout"
    except TRANSIENT:
        return stage
