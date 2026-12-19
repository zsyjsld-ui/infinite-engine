#!/usr/bin/python3
"""Fixed-command node helper. All paths, the service and the HTTPS origin are local."""
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse

ROOT = Path("/opt/infinite-worker")
DATA = Path("/var/lib/infinite-worker")
UNIT = "infinite-worker.service"
LIMIT = 512 * 1024**2


class Refused(Exception):
    pass


def require(ok, reason):
    if not ok:
        raise Refused(reason)


def sha(value):
    require(isinstance(value, str) and re.fullmatch("[0-9a-f]{64}", value), "无效的版本摘要")
    return value


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        head = f.read(20)
        require(head[:6] == b"\x7fELF\x02\x01" and head[18:20] == b"\x3e\0", "需要 Linux x86-64 服务端")
        h.update(head)
        for block in iter(lambda: f.read(262144), b""):
            h.update(block)
    return h.hexdigest()


def sync(directory):
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def origin(value):
    u = urllib.parse.urlsplit(value)
    require(value.startswith("https://") and u.hostname and not u.username and
            not any(c in value[8:] for c in "/?#@\\") and value.isascii() and
            not any(c.isspace() for c in value), "请使用独立的 HTTPS 资源域名")
    return u


def fetch(want, target):
    # No proxy credentials, redirection or authority supplied by the SSH caller.
    host = origin((ROOT / "origin").read_text().strip())
    conn = http.client.HTTPSConnection(host.hostname, host.port, timeout=20)
    try:
        conn.request("GET", "/assets/releases/" + sha(want) + "/launch")
        r = conn.getresponse()
        size = int(r.getheader("Content-Length", "0"))
        require(r.status == 200 and not r.chunked and 0 < size <= LIMIT, "版本下载失败")
        require(shutil.disk_usage(ROOT).free > size + 64 * 1024**2, "版本缓存空间不足")
        with tempfile.NamedTemporaryFile(dir=ROOT, delete=False) as out:
            tmp = Path(out.name)
            try:
                while size:
                    block = r.read(min(size, 262144))
                    require(block, "下载被中断")
                    size -= len(block)
                    out.write(block)
                out.flush()
                require(digest(tmp) == want, "下载版本校验失败")
                os.fchmod(out.fileno(), 0o755)
                os.fsync(out.fileno())
                tmp.replace(target)
                sync(target.parent)
            finally:
                tmp.unlink(missing_ok=True)
    finally:
        conn.close()


def api(route):
    client = http.client.HTTPConnection("127.0.0.1", 8910, timeout=4)
    try:
        key = (DATA / "admin.key").read_text().strip()
        require(re.fullmatch("[0-9a-f]{64}", key), "管理密钥格式异常")
        client.request("GET", "/api/" + route, headers={
            "Authorization": "Bearer " + key, "Origin": "http://127.0.0.1:8910"})
        response = client.getresponse()
        require(response.status == 200, "本机管理台尚未就绪")
        return json.loads(response.read(65536))
    finally:
        client.close()


def system(*args):
    p = subprocess.run(["/usr/bin/systemctl", *args, UNIT], capture_output=True,
                       timeout=180, check=True, text=True)
    return p.stdout.strip()


def installed():
    binary = ROOT / "server"
    require(not binary.is_symlink() and binary.is_file(), "服务端安装路径异常")
    return digest(binary)


def running():
    pid = int(system("show", "-p", "MainPID", "--value"))
    return pid > 1 and (ROOT / "server").samefile("/proc/%s/exe" % pid)


def sound(data):
    return (data.get("failed") == 0 and not data.get("overdue", True) and
            not data.get("blocked", True) and data.get("storage") == "Healthy")


def status():
    require(running(), "运行进程与磁盘版本不一致")
    return assess(api("0/state"), api("pair/info"), installed())


def assess(state, info, version):
    """The live agent and offline rehearsals use the same readiness checks."""
    s, live = state["setup"], state["live"]
    control = info.get("control") or {}
    parts = s["partitions"]
    copies = state.get("replicas") or []
    active = [p for p in parts if int(p["epoch"])]
    sound_host = (not state["stopped"] and s["phase"] == "running" and not s["hostError"] and
             (not live or sound(live) and not live["maintenance"]) and
             all(sound(p["archive"]) and not p["maintenance"] for p in active))
    # Per-map image failures are independent of the role archive counters.
    if live or active:
        maps=(live or {}).get("checkpoints") or {}
        sound_host = sound_host and maps.get("blocked")==0 and maps.get("count",0)>0
        if parts:
            sound_host = sound_host and maps.get("count")==len(active) and sorted(
                row[0] for row in maps.get("rows",[]))==sorted(p["slot"] for p in active)
    storage=s.get("storage") or {}
    hosts=storage.get("hosts") or s["members"]
    missing = [n for n,v in zip(hosts,copies) if v is None] if len(hosts)==len(copies)==3 else (
        [] if len(copies)==3 and None not in copies else hosts)
    starter=s.get("starter",False)
    if starter:
        require(s["members"]==[state["id"]] and not s["extra"] and len(parts)>=2,"异常的单机存档配置")
    ready = sound_host and not missing and not storage.get("pending")
    return dict(starter=starter,backupId=s.get("backupId"),localReady=sound_host, missing=missing, id=state["id"], group=s["group"], members=s["members"], extra=s["extra"],
                workers=s["workers"], armed=control.get("armed", False),
                primary=control.get("primary", 0), version=version, ready=ready,
                slots=[p["slot"] for p in parts] or [0],
                owners=[p["slot"] for p in active] if parts else ([0] if live else []),
                players=sum(p["players"] for p in active) if parts else (live or {}).get("players") or 0)


TRANSIENT = (OSError, ValueError, KeyError, TypeError, Refused, subprocess.SubprocessError,
             http.client.HTTPException)


def wait_ready(request, version):
    end = time.monotonic() + 75
    good = 0
    while time.monotonic() < end:
        try:
            s = status()
            if (s["id"], s["group"], s["version"], s["ready"]) == (
                    request["id"], request["group"], version, True):
                good += 1
                if good >= 3:
                    return s
            else:
                good = 0
        except TRANSIENT:
            good = 0
        time.sleep(3)
    raise Refused("启动后健康检查未通过")


def stop():
    # Existing ExecStop requests a graceful STOP. Never kill, clear markers,
    # manipulate the voter directories, or replace a still-running service.
    require(system("show", "-p", "SendSIGKILL", "--value") == "no", "服务未启用安全停机")
    live = running()
    system("stop")
    confirm_stopped(require_success=live)


def confirm_stopped(*,require_success):
    state = system("show", "-p", "ActiveState", "--value")
    if require_success:
        require(state == "inactive" and system("show", "-p", "Result", "--value") == "success" and
                system("show", "-p", "ExecMainStatus", "--value") == "0", "正常停机未确认")
    require(state in ("inactive", "failed") and
            system("show", "-p", "MainPID", "--value") == "0" and
            not any((DATA / m).exists() for m in ("STOP", "DRAIN", "DRAINED")), "存档排空未确认")


def start():
    if system("show", "-p", "ActiveState", "--value") == "failed":
        system("reset-failed")
    system("start")


def cache(version):
    return ROOT / "versions" / sha(version)


def switch_id(q):
    return {k:q[k] for k in ("id","group","old","new","tx")}


def record_switch(q, *, stopped=False):
    journal=switch_id(q)
    if stopped:
        journal["stopped"]=True
    with (ROOT / "last-switch.tmp").open("w") as out:
        json.dump(journal, out)
        out.flush()
        os.fsync(out.fileno())
    (ROOT / "last-switch.tmp").replace(ROOT / "last-switch")
    sync(ROOT)


def activate(request, version):
    binary = cache(version)
    require(digest(binary) == version, "本地版本校验失败")
    # SSH, local verification and scheduling can consume the remaining age
    # window. An interrupted batch can still restore its exact old binary.
    if request.get("backup") and version == request["new"]:
        require(0<=time.time()-request["backup"]["at"]<=300, "异地备份已过期，请等待新备份")
    stop()
    # Only this durable phase permits resuming an inactive original.
    # The intent written before stop() is not evidence of a clean drain.
    record_switch(request,stopped=True)
    tmp = ROOT / ".next"
    tmp.unlink(missing_ok=True)
    if not binary.samefile(ROOT / "server"):
        os.link(binary, tmp)
        tmp.replace(ROOT / "server")
        sync(ROOT)
    start()
    record_switch(request)
    return wait_ready(request, version)


def acceptance_scope(q,*,probe):
    # The SSH controller attests one transaction. A previous pass cannot be
    # reused for another release, group or selected backup.
    return dict(group=q["group"],old=q["old"],new=q["new"],tx=q["tx"],backup=q.get("backup"),probe=probe)


def dispatch(q):
    op = q["op"]
    require(op in ("status", "stage", "switch", "restore"), "不支持的操作")
    if op == "status":
        return status()
    old, new = sha(q["old"]), sha(q["new"])
    current = installed()
    if op == "restore":
        require(current in (old, new), "存在其他版本，暂停恢复")
        # Only undo the exact local transaction. A controller cannot use
        # restore to activate an arbitrary cached file or a different group.
        if current == old and running():
            return status()
        journal=json.loads((ROOT / "last-switch").read_text())
        identity=switch_id(q)
        stopped=journal==dict(identity,stopped=True)
        require(stopped or journal==identity, "无匹配的升级记录")
        if current == old:
            # Interrupted between a confirmed drain and the atomic rename,
            # or after restoring the original but before its service started.
            require(stopped, "原版停机状态不明确，请检查日志与存档")
            confirm_stopped(require_success=True)
            start()
            record_switch(q)
            return wait_ready(q,old)
        return activate(q, old)
    s = status()
    require(s["ready"] and (s["id"], s["group"], current) ==
            (q["id"], q["group"], old), "节点身份、健康或基线版本已变")
    if s.get("starter"):
        require(not s["workers"] and sorted(s["slots"])==sorted(s["owners"]),"请先安全退出并移除扩容宿主")
        if op=="switch":
            point=q.get("backup") or {}
            require(sha(point.get("identity"))==s.get("backupId") and sha(point.get("digest"))
                    and type(point.get("at")) is int and 0<=time.time()-point["at"]<=300,
                    "请核对异地备份、存档历史和两机时间")
    if op == "stage":
        cache(old).parent.mkdir(mode=0o700, exist_ok=True)
        if not cache(old).exists():
            os.link(ROOT / "server", cache(old))
            sync(cache(old).parent)
        require(digest(cache(old)) == old, "旧版本缓存异常")
        if not cache(new).exists():
            fetch(new, cache(new))
        require(digest(cache(new)) == new, "待升级版本校验失败")
        return s
    require(q.get("accepted")==acceptance_scope(q,probe="save-roundtrip-v1"),"缺少本次玩家验收记录，请更新资源服管理工具")
    require(digest(cache(old)) == old and digest(cache(new)) == new, "未完成版本预检")
    require(re.fullmatch("[0-9a-f]{32}", q["tx"]), "无效升级批次")
    record_switch(q)
    try:
        return activate(q, new)
    except TRANSIENT:
        if installed() != old:
            activate(q, old)
        raise Refused("升级中断，已保留或恢复原版")


def install(config, dropins=Path("/etc/systemd/system/infinite-worker.service.d")):
    # Local installation only. The forced SSH command never accepts arguments.
    import ipaddress
    origin(config["origin"])
    secret = sha(config["key"])
    require(int(secret,16) > 0 and 0 < int(config["id"]) <= 2**32-1, "授权格式错误")
    ip = ipaddress.ip_address(config["ip"])
    address = "[%s]" % ip if ip.version == 6 else str(ip)
    command = system("show", "-p", "ExecStart", "--value")
    require(" --node %d " % int(config["id"]) in command and
            " --voter %s:9100 " % address in command and str(ROOT / "server") in command and
            " --partitioned" in command, "本机身份或部署模式不匹配")
    dropins.mkdir(mode=0o755, exist_ok=True)
    files = [(ROOT/"origin", config["origin"]+"\n"), (ROOT/"entry.key", secret+"\n"),
             (dropins/"50-infinite-entry.conf",
              "[Service]\nLoadCredential=infinite-entry:"+str(ROOT/"entry.key")+
              "\nEnvironment=INFINITE_ENTRY_KEY_FILE=%d/infinite-entry\n")]
    for path, text in files:
        require(not path.is_symlink() and (not path.exists() or path.read_text()==text),
                "已有不同配置，拒绝替换")
    for path, text in files:
        if not path.exists():
            with path.open("x") as f:
                os.fchmod(f.fileno(),0o600)
                f.write(text)
                f.flush()
                os.fsync(f.fileno())
            sync(path.parent)


def main():
    os.umask(0o077)
    try:
        with (ROOT / "roll.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            reply = dispatch(json.loads(sys.stdin.buffer.readline(2048)))
        print(json.dumps(reply))
    except TRANSIENT as e:
        print(json.dumps({"error": str(e) if isinstance(e, Refused) else "节点操作未确认，请检查服务和存档状态"}))
        return 1
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--install"]:
        os.umask(0o077)
        install(json.load(sys.stdin))
        subprocess.run(["/usr/bin/systemctl","daemon-reload"], check=True)
        print("已配置，下一次服务启动生效")
    else:
        sys.exit(main())
