"""One short-lived, authenticated browser entrance to a synthetic starter."""
import base64
import fcntl
import hmac
import json
import mmap
import os
from pathlib import Path
import secrets
import select
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlsplit

import capacity
import login
from agent import require, origin, sha, digest, LIMIT, TRANSIENT


class Handler(login.Handler):
    # Only exact, cookie-authenticated preview routes are reachable. Never
    # expose the internal broker, arbitrary paths, a CONNECT or a console.
    rbufsize=0

    def do_POST(self):
        self.reply(405,{},{})

    def do_GET(self):
        s=self.server
        separate=self.path=="/line/1/ws" and s.socket_cookie is not None
        host=urlsplit(s.game).netloc if separate else s.host
        if s.site.startswith("http://") or separate:
            prefix="__Host-infinite-ws=" if separate else "infinite-preview="
            cookies=[v.strip().partition("=")[2] for line in self.headers.get_all("Cookie",[])
                     for v in line.split(";") if v.strip().startswith(prefix)]
            cookie=cookies[0] if len(cookies)==1 else ""
        else:
            cookie=self.credential()
        # AssetRelease deliberately omits cookies. Its run-specific asset
        # credential cannot authorize a login or a WebSocket upgrade.
        if self.path.startswith("/assets/"):
            proof=self.headers.get("X-Infinite-Preview","")
            allowed=proof.isascii() and hmac.compare_digest(proof,s.assets)
        else:
            expected=s.socket_cookie if separate else s.cookie
            allowed=cookie.isascii() and hmac.compare_digest(cookie,expected)
        if self.headers.get_all("Host")!=[host] or self.headers.get_all("Authorization") or not allowed:
            self.reply(403,{},{})
            return
        if self.path in (login.SESSION,login.PROBE):
            status,headers,data=s.broker.handle(cookie,self.path)
            if status==200 and self.path==login.SESSION:
                data["ws"]=s.game+"/line/1/ws"
                headers["X-Infinite-Build"]=s.build
            self.reply(status,headers,data)
        elif self.path=="/line/1/ws":
            self.upgrade()
        elif (asset:=s.files.get(self.path)) is not None:
            mime,data=asset
            self.send_response(200)
            self.send_header("Content-Type",mime)
            self.send_header("Cache-Control","no-store")
            self.send_header("Content-Length",str(len(data)))
            self.send_header("X-Content-Type-Options","nosniff")
            self.end_headers()
            self.wfile.write(data)
        else:
            self.reply(404,{},{})

    def upgrade(self):
        raw=self.headers.get("Sec-WebSocket-Key","")
        if (self.headers.get_all("Origin")!=[self.server.site] or
                self.headers.get("Upgrade","").lower()!="websocket" or
                self.headers.get("Sec-WebSocket-Version")!="13" or
                len(raw)!=24 or not raw.isascii()):
            self.reply(403,{},{})
            return
        try:
            if len(base64.b64decode(raw,validate=True))!=16:
                raise ValueError()
        except ValueError:
            self.reply(400,{},{})
            return
        self.close_connection=True
        # Rebuild a single, fixed handshake. No player cookie or proxy
        # header ever reaches the private listener.
        with socket.create_connection(("127.0.0.1",19100),timeout=4) as game:
            game.sendall(("GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
                          "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                          "Sec-WebSocket-Key: "+raw+"\r\n\r\n").encode("ascii"))
            peer=self.connection
            idle=time.monotonic()+8
            # The last tab may have closed before an upstream TLS proxy
            # relays its FIN. Stop our own game link before checking presence.
            while not self.server.stopping.is_set() and time.monotonic()<idle:
                readable=select.select([peer,game],[],[],.2)[0]
                for src in readable:
                    idle=time.monotonic()+8
                    chunk=src.recv(65536)
                    if not chunk:
                        return
                    (game if src is peer else peer).sendall(chunk)


class Entrance(login.Server):
    def __init__(self,listener,params,entry):
        socketserver.BaseServer.__init__(self,listener.getsockname(),Handler)
        self.socket=listener
        self.stopping=threading.Event()
        self.capacity=threading.BoundedSemaphore(16)
        self.site=params["origin"]
        self.host=urlsplit(self.site).netloc
        self.game=params.get("game") or "ws"+self.site[4:]
        self.socket_cookie=params.get("socketCookie")
        self.cookie=params["cookie"]
        self.assets=params["assets"]
        self.build=params["build"]
        self.files={}
        root=Path("/site")
        types={".html":"text/html; charset=utf-8",".mjs":"text/javascript; charset=utf-8",
               ".json":"application/json",".bin":"application/octet-stream"}
        for path in root.rglob("*"):
            if path.is_file():
                url="/"+path.relative_to(root).as_posix()
                if url.endswith("/index.html"):
                    url=url[:-10]
                # Pin the prepared file before starting the candidate. The
                # handler never resolves a request path against the live jail.
                # Unlink large files so a candidate cannot truncate a mapping.
                if path.stat().st_size>=128*1024:
                    with path.open("rb") as file:
                        body=mmap.mmap(file.fileno(),0,access=mmap.ACCESS_READ)
                    path.unlink()
                else:
                    body=path.read_bytes()
                self.files[url]=(types[path.suffix],body)
        self.broker=login.Broker(dict(secret=params["secret"],starter=1,nodes=[dict(
            id=1,ip="127.0.0.1",key=entry,wss="wss://preview.invalid")]))


def serve(fd,server,step,storage):
    from acceptance import presence
    step(40)
    params=json.loads(sys.stdin.buffer.readline(4096))
    require(digest(Path("/launch"))==params["build"],"候选版本变化")
    entry=secrets.token_hex(32)
    Path("/entry").write_text(entry)
    with socket.socket(fileno=fd) as listener, Entrance(listener,params,entry) as gateway:
        try:
            with server("/launch",True) as (call,_):
                step(41)
                thread=threading.Thread(target=gateway.serve_forever,args=(.05,),daemon=True)
                thread.start()
                try:
                    print("READY",storage,flush=True)
                    done=sys.stdin.buffer.readline(16)
                finally:
                    gateway.stopping.set()
                    gateway.shutdown()
                    thread.join()
                require(done==b"STOP\n","预发布控制器已退出")
                presence(call)
        finally:
            gateway.broker.pool.shutdown()
            gateway.files.clear()


def run(jail,listener,params,exercise):
    import rehearsal
    fd=listener.fileno()
    cmd=rehearsal.namespace("--preview",fd)
    with subprocess.Popen(cmd,cwd=jail,pass_fds=(fd,),env=rehearsal.ENV,start_new_session=True,
                          stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL) as proc:
        try:
            proc.stdin.write(json.dumps(params).encode("ascii")+b"\n")
            proc.stdin.flush()
            if not select.select([proc.stdout],[],[],55)[0]:
                return dict(stage="timeout")
            ready=proc.stdout.readline(32)
            if ready not in (b"READY memory\n",b"READY disk\n"):
                code=proc.wait(timeout=5)
                return dict(stage="isolation" if code in (1,20) else "startup")
            result=exercise()
            proc.stdin.write(b"STOP\n")
            proc.stdin.flush()
            code=proc.wait(timeout=45)
            if code or not proc.stdout.readline(32).strip().isdigit():
                reason={41:"presence",23:"health",24:"shutdown"}.get(code,"worker")
                return dict(stage="cleanup",reason=reason)
            return dict(result,storage="memory" if ready==b"READY memory\n" else "disk")
        finally:
            if proc.poll() is None:
                try:
                    os.killpg(proc.pid,signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()


def check(folder,config,build,baseline,measure):
    import rehearsal
    import preview_site
    from vault import Vault
    stage="config"
    try:
        spec=config["browser"]
        require(spec["auto"] is True and set(spec)<={"auto","origin","game","port","channel","classic","3d"},
                "请核对临时验收配置")
        external="origin" in spec
        game=spec.get("game")
        if "game" in spec:
            host,game_port=login.endpoint(game)
            require(external and host!=urlsplit(spec["origin"]).hostname,"请使用独立的 WSS 测试域名")
            game="wss://"+host+(":"+str(game_port) if game_port!=443 else "")
        channel=spec.get("channel")
        require(channel in (None,"chrome","msedge"),"浏览器配置错误")
        custom="classic" in spec or "3d" in spec
        port=0
        if external:
            site=spec["origin"]
            origin(site)
            login.endpoint("wss://"+site[8:])
            port=spec.get("port",8923)
            require(type(port) is int and 1024<=port<=65535,"测试端口错误")
        else:
            require(not custom and "port" not in spec,"仅允许随机回环端口")
        public=Path(config["public"]).resolve(strict=True)
        private=folder.resolve(strict=True)
        require(public not in (private,*private.parents),"验收目录不可公开")
        if config.get("starter"):
            private=Vault(config,private).root
        stage="version"
        source=public/"releases"/sha(build)/"launch"
        require(source.resolve()==source and source.is_file() and 0<source.stat().st_size<=LIMIT,
                "程序路径或大小异常")
        stage="disk"
        with (private/"rehearsal.lock").open("a") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            require(shutil.disk_usage(private).free>source.stat().st_size+2*1024**3,"验收空间不足")
            # The browser checks again after the candidate has booted.
            capacity.window()
            with tempfile.TemporaryDirectory(prefix="preview-",dir=private) as tmp:
                jail=Path(tmp)
                stage="version"
                target=jail/"launch"
                shutil.copyfile(source,target)
                require(digest(target)==build,"候选程序已变化")
                target.chmod(0o500)
                stage="bundle"
                pins={k:sha(spec[k]) for k in ("classic","3d")} if custom else preview_site.prepare(jail)
                stage="isolation"
                rehearsal.runtime(jail)
                stage="endpoint"
                with socket.socket() as listener:
                    listener.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
                    listener.bind(("127.0.0.1",port))
                    listener.listen(16)
                    if not external:
                        site="http://127.0.0.1:"+str(listener.getsockname()[1])
                    account=secrets.randbits(63) or 1
                    secret=secrets.token_hex(32)
                    params=dict(origin=site,build=build,secret=secret,assets=secrets.token_hex(32),
                                cookie=login.issue(login.key(secret),account,1,ttl=200))
                    request=dict(origin=site,games=[game or "ws"+site[4:]],slot=1,account=str(account),
                                 build=build,cookie=params["cookie"],local=not external,**pins)
                    if game:
                        # A second hostname receives no login or asset credential.
                        params["game"]=game
                        params["socketCookie"]=request["socketCookie"]=secrets.token_hex(32)
                    if not custom:
                        request["assets"]=params["assets"]
                    if channel:
                        request["channel"]=channel
                    scope=["preview",site if external else "loopback",custom,channel]
                    if game:
                        scope.append(game)
                    stage="startup"
                    result=run(jail,listener,params,lambda:measure(request,scope,baseline))
                    stage="cleanup"
        return result
    except capacity.Deferred as error:
        return error.report
    except subprocess.TimeoutExpired:
        return dict(stage="timeout")
    except TRANSIENT+(AttributeError,):
        return dict(stage=stage)
