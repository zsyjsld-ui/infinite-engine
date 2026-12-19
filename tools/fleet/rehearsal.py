"""Boot a checked copy of the starter in a disposable Linux namespace."""
from contextlib import contextmanager
import ctypes
import fcntl
import encodings.idna  # preload before chroot
import errno
import http.client
import json
import os
from pathlib import Path
import re
import resource
import shutil
import signal
import statistics
import socket
import subprocess
import sys
import tempfile
import time

if __name__=="__main__":
    # The isolated interpreter ignores PYTHONPATH and the working directory.
    sys.path.insert(0,str(Path(__file__).resolve().parent))

import agent
import capacity
import fleet
from agent import require, sha, TRANSIENT
from vault import Vault, digest, MAX_INDEX, STABLE_BLOCK

DAY=86400
RETRY=900
TIMEOUT=180
ENV={"PATH":"/usr/sbin:/usr/bin:/sbin:/bin","LANG":"C","HOME":"/"}
STAGES={20:"isolation",21:"boot",22:"restore",23:"health",24:"shutdown",25:"timeout"}


def preview_storage():
    # Only the synthetic server's new data directory belongs here. The
    # executable, backup, restore and compatibility checks remain on disk.
    Path("scratch").mkdir(mode=0o700)
    try:
        result=subprocess.run(["mount","-i","-n","-t","tmpfs","-o",
                               "size=64m,nr_inodes=4096,nosuid,nodev,noexec,mode=0700",
                               "tmpfs","scratch"],check=False,timeout=3,
                              stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    except OSError:
        return False
    return result.returncode==0 and os.path.ismount("scratch")


def isolate(lifetime=TIMEOUT,*,temporary=False):
    # Only the dedicated, single-threaded PID 1 may start a rehearsal.
    mapping=Path("/proc/self/uid_map").read_text().split()
    require(os.getpid()==1 and os.geteuid()==0 and len(mapping)==3 and
            mapping[0]=="0" and mapping[2]=="1" and
            [name for _,name in socket.if_nameindex()]==["lo"],"隔离环境不可用")
    # The namespace must expire even if the web controller is interrupted.
    signal.signal(signal.SIGALRM,lambda *_:os._exit(25))
    signal.alarm(lifetime)
    subprocess.run(["ip","link","set","lo","up"],check=True,timeout=5)
    os.nice(10)
    for key,limit in [(resource.RLIMIT_CORE,0),(resource.RLIMIT_AS,2*1024**3),
                      (resource.RLIMIT_CPU,120),(resource.RLIMIT_FSIZE,512*1024**2)]:
        _,hard=resource.getrlimit(key)
        cap=limit if hard==resource.RLIM_INFINITY else min(hard,limit)
        resource.setrlimit(key,(cap,cap))
    ram=temporary and preview_storage()
    libc=ctypes.CDLL(None,use_errno=True)
    os.chroot(".")
    os.chdir("/")
    # No new privileges. Disable root's special capability grants on exec.
    PR_SET_NO_NEW_PRIVS,PR_SET_SECUREBITS=38,28
    NOROOT_LOCKED=1|2
    require(libc.prctl(PR_SET_NO_NEW_PRIVS,1,0,0,0)==0 and
            libc.prctl(PR_SET_SECUREBITS,NOROOT_LOCKED,0,0,0)==0,"不能限制子进程权限")
    return ram


def console(child):
    url=child.stdout.readline(64).decode("ascii").strip()
    match=re.fullmatch(r"http://127\.0\.0\.1:([0-9]{1,5})/",url)
    require(match and 0<int(match[1])<65536,"演练端口异常")
    key=sha(child.stdout.readline(68).decode("ascii").strip())
    def call(path,body=None):
        require(child.poll() is None,"演练进程已退出")
        client=http.client.HTTPConnection("127.0.0.1",int(match[1]),timeout=60)
        try:
            client.request("GET" if body is None else "POST","/api/"+path,body,
                           headers={"Origin":url[:-1],"Authorization":"Bearer "+key})
            reply=client.getresponse()
            limit={"archive":MAX_INDEX,"archive-block":STABLE_BLOCK}.get(path,65536)
            require(reply.status==200 and reply.length is not None and reply.length<=limit,"演练请求失败")
            return reply.read()
        finally:
            client.close()
    return call


def healthy(state,node,count):
    row=agent.assess(state,{},"")
    if not (row["starter"] and row["ready"] and row["id"]==node and row["players"]==0 and
            not row["workers"] and row["slots"]==row["owners"] and len(set(row["slots"]))==count):
        return False
    lanes=state["setup"]["partitions"]
    return (len({p["socket"] for p in lanes})==count and
            all((p.get("entry") or {}).get("mode")=="Open" for p in lanes))


def confirm(call,state,root,header):
    tag,group,manifest,n,history=header.split()
    setup=state["setup"]
    require(tag=="IEB1" and setup["group"]!=group and
            (root/"membership/source-history").read_text()==history,"未导入历史")
    prefix=["IEB1",setup["group"],manifest,n,history]
    histories=[]
    for i,lane in enumerate(setup["partitions"]):
        ip,port=lane["socket"].split(":")
        require(ip=="127.0.0.1" and 0<int(port)<65536,"分线入口异常")
        with socket.create_connection((ip,int(port)),timeout=2):
            pass
        with (root/"recover"/f"{i}.ieb").open("rb") as image:
            original=image.readline(512).decode("ascii").split()
        histories.append(original[6])
        # Ask the restored voters for an agreed image of EACH lane.
        reply=call("archive",setup["group"]+"/"+str(i)).decode("ascii").splitlines()[0].split()
        require(reply[:6]==prefix+[str(i)] and int(reply[6])>=int(original[7]),"分线进度回退")
    expected=digest(" ".join(prefix+histories).encode("ascii"))
    require(expected==setup["backupId"],"演练历史不符")


def worker(node,players=False,preview_fd=None,*,backup=False):
    temporary=preview_fd is not None
    lifetime=225 if temporary else TIMEOUT
    stage=20
    def step(value):
        nonlocal stage
        # A failure even before the old program is ready belongs to
        # the reverse compatibility check, not the initial target boot.
        if stage!=36:
            stage=value

    @contextmanager
    def server(binary,first):
        step(21)
        root=data/f"node-{node}"
        index=root/"recover/index"
        header=index.read_text().splitlines()[0] if index.exists() else None
        if temporary:
            require(first and not root.parent.exists() and binary=="/launch","预发布必须从空目录启动")
        else:
            require(bool(header)==(not players or backup),"备份来源不符")
            if players:
                require(Path("/previous").is_file(),"缺少受检原版程序")
        count=int(header.split()[3]) if header else 4
        require(2<=count<=8 and (root/"membership").exists()!=first,"演练目录状态异常")
        cmd=[binary,"--partitioned","--node",str(node),"--data",str(data),
             "--port","0","--voter","127.0.0.1:0","--pair-port","0","--seconds",str(lifetime)]
        if temporary and Path("/preview.map").is_file():
            cmd.extend(["--preview-map","/preview.map"])
        if players:
            # The probe reads back a whole checkpoint over loopback.
            cmd.extend(["--entry-key","/entry","--game-mbps","100"])
        with subprocess.Popen(cmd,stdout=subprocess.PIPE,env=ENV) as child:
            try:
                call=console(child)
                state=json.loads(call("0/state"))
                require(state["id"]==node,"节点身份不符")
                if first:
                    require(not state.get("live"),"节点已开服")
                    step(22)
                    call("deploy","0/"+state["version"])
                step(23)
                stable=0
                deadline=time.monotonic()+90
                while stable<3:
                    require(time.monotonic()<deadline,"分线未就绪")
                    time.sleep(.5)
                    state=json.loads(call("0/state"))
                    stable=stable+1 if healthy(state,node,count) else 0
                if header:
                    confirm(call,state,root,header)
                require(healthy(json.loads(call("0/state")),node,count),"开服未稳定")
                yield call,state
                if players:
                    step(23)
                    require(healthy(json.loads(call("0/state")),node,count),"玩家离开后分线异常")
                step(24)
                stop=data/"STOP"
                stop.touch(exist_ok=False)
                require(child.wait(timeout=40)==0 and not stop.exists(),"未正常停服")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
    try:
        if players:
            import acceptance
        if temporary:
            import preview
        ram=isolate(lifetime,temporary=temporary)
        data=Path("/scratch/data" if ram else "/data")
        if temporary:
            preview.serve(preview_fd,server,step,"memory" if ram else "disk")
            ready=time.monotonic_ns()
        elif players:
            acceptance.journey(node,step,server,backup)
            ready=time.monotonic_ns()
        else:
            with server("/launch",True):
                ready=time.monotonic_ns()
        print(ready,flush=True)
        return 0
    except TRANSIENT+(IndexError,AttributeError):
        return stage


def runtime(root):
    # Copy only the stock launch runtime. No host mounts, credentials, DNS,
    # system service sockets or persistent data directories inside the jail.
    for path in ("/lib64/ld-linux-x86-64.so.2","/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"):
        if Path(path).is_file():
            target=root/path[1:]
            target.parent.mkdir(parents=True,exist_ok=True)
            shutil.copyfile(path,target)
            target.chmod(0o500)
    for name in ("libgcc_s.so.1","libpthread.so.0","libdl.so.2","libc.so.6","libm.so.6","librt.so.1"):
        for base in ("lib/x86_64-linux-gnu","lib64","usr/lib/x86_64-linux-gnu","usr/lib64"):
            source=Path("/")/base/name
            if source.is_file():
                (root/base).mkdir(parents=True,exist_ok=True)
                shutil.copyfile(source,root/base/name)
                break


def namespace(mode,arg):
    return ["unshare","--user","--map-root-user","--net","--ipc","--pid","--fork",
            "--kill-child","--mount","--propagation","private","--mount-proc",sys.executable,"-I","-B",str(Path(__file__).resolve()),
            mode,str(arg)]


def boot(root,node,*,players=False,backup=False):
    mode="--roundtrip-backup" if backup else "--roundtrip"
    cmd=namespace(mode if players else "--worker",node)
    with subprocess.Popen(cmd,cwd=root,stdin=subprocess.DEVNULL,stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL,env=ENV,start_new_session=True) as proc:
        try:
            code=proc.wait(timeout=TIMEOUT)
            return (code,None) if code else (0,int(proc.stdout.read(32)))
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid,signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.wait()
            raise


def attempt(store,host,source,notify):
    node=host["id"]
    record=dict(status="running",point=None,lanes=len(host["slots"]))
    notify(record.copy())
    stage="version"
    try:
        require(source.resolve()==source and source.is_file() and
                0<source.stat().st_size<=agent.LIMIT,"版本包不可用")
        # Reserve space for export, voters, journals and the resource service.
        stage="disk"
        require(shutil.disk_usage(store.root).free>source.stat().st_size+2*1024**3,"演练空间不足")
        with tempfile.TemporaryDirectory(prefix="rehearsal-",dir=store.root) as tmp:
            jail=Path(tmp)
            start=time.monotonic_ns()
            stage="version"
            binary=jail/"launch"
            shutil.copyfile(source,binary)
            require(agent.digest(binary)==host["version"],"程序摘要不符")
            binary.chmod(0o500)
            stage="backup"
            item=store.export(jail/"data"/f"node-{node}"/"recover",host=host)
            record["point"]=item["start"]
            notify(record.copy())
            stage="isolation"
            runtime(jail)
            code,ready=boot(jail,node)
            if code:
                stage=STAGES.get(code,"isolation")
                raise agent.Refused("演练未完成")
            require(start<ready<=time.monotonic_ns(),"开服计时异常")
            elapsed=(ready-start+999999)//1000000
            stage="disk"
        record.update(status="passed",ms=elapsed)
    except TRANSIENT as error:
        if isinstance(error,subprocess.TimeoutExpired):
            stage="timeout"
        elif isinstance(error,OSError) and error.errno==errno.ENOSPC:
            stage="disk"
        record.update(status="failed",stage=stage)
    return record


def public(record,historical=False):
    view={k:record[k] for k in ("status","at","next","lanes","point","ms","stage") if k in record}
    if record["status"]=="passed":
        samples=record["times"]
        require(isinstance(samples,list) and 1<=len(samples)<=3 and
                all(type(t) is int and t>0 for t in samples),"无效的演练耗时")
        view.update(samples=len(samples),estimateMs=round(statistics.median(samples)),historical=historical)
    return view


def schedule(config,host,defer,notify):
    """Check once. Neither the status lock nor the catalogue lock spans a boot."""
    store=Vault(config)
    with (store.root/"rehearsal.lock").open("a") as lock:
        fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
        path=store.root/"rehearsal.json"
        last=json.loads(path.read_text()) if path.exists() else None
        now=int(time.time())
        if not host:
            return public(last,True) if last else dict(status="waiting",stage="host")
        config_data=json.loads(config.read_text())
        require(type(host["id"]) is int and host["id"]==config_data["starter"] and
                host["group"]==store.group and host["starter"] and 2<=len(host["slots"])<=8,
                "首机状态不匹配")
        version=sha(host["version"])
        identity=sha(host["backupId"])
        same=last and last["version"]==version and last["identity"]==identity
        if same and last["at"]<=now<last["next"]:
            return public(last)
        catalogue=config.resolve().parent/"versions.json"
        if not catalogue.exists():
            return dict(status="waiting",stage="version")
        releases=json.loads(catalogue.read_text())
        if "pending" in releases:
            return dict(status="waiting",stage="upgrade")
        if version not in releases["versions"].values():
            return dict(status="waiting",stage="version")
        if not store.path.exists():
            return dict(status="waiting",stage="backup")
        # Yield only when a new drill is due. A delay must never overwrite
        # the previous result, consume the failure retry or block a backup.
        reason=defer()
        if not reason:
            try:
                capacity.admit()
            except capacity.Deferred as error:
                return dict(status="waiting",**error.report)
            reason=defer()
        if reason:
            return dict(status="waiting",stage=reason)
        source=store.public/"releases"/version/"launch"
        record=attempt(store,host,source,notify)
        now=int(time.time())
        times=last["times"] if same else []
        if record["status"]=="passed":
            times=(times+[record["ms"]])[-3:]
        record.update(at=now,next=now+(DAY if record["status"]=="passed" else RETRY),
                      version=version,identity=identity,times=times)
        fleet.save(path,record)
        return public(record)


if __name__=="__main__":
    if len(sys.argv)==3 and sys.argv[1]=="--preview":
        raise SystemExit(worker(1,True,int(sys.argv[2])))
    if len(sys.argv)!=3 or sys.argv[1] not in ("--worker","--roundtrip","--roundtrip-backup"):
        raise SystemExit("Start the private web controller to schedule rehearsals.")
    raise SystemExit(worker(int(sys.argv[2]),sys.argv[1]!="--worker",backup=sys.argv[1]=="--roundtrip-backup"))
