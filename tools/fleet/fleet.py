#!/usr/bin/python3
"""Private, SSH-operated release controller. Never run inside the public asset tree."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import fcntl
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time

from agent import Refused, require, origin, digest, sha, sync, LIMIT, TRANSIENT, acceptance_scope


def remote(alias, request):
    require(re.fullmatch("[a-zA-Z0-9][a-zA-Z0-9_.-]{0,95}", alias), "请使用受信的 SSH 别名")
    proc = subprocess.run(["ssh", "-T", "-oBatchMode=yes", "-oStrictHostKeyChecking=yes",
                           "-oClearAllForwardings=yes", "-oConnectTimeout=8", "-oForwardAgent=no",
                           alias, "infinite-fleet-v1"], input=json.dumps(request)+"\n",
                          text=True, capture_output=True, timeout=600 if request["op"] != "status" else 15)
    require(proc.stdout and len(proc.stdout) < 16384, alias + " 无响应，检查 SSH 和升级助手")
    reply = json.loads(proc.stdout)
    require(not proc.returncode and "error" not in reply, alias + " " + reply.get("error", "操作未确认"))
    return reply


def save(path, state):
    with tempfile.NamedTemporaryFile("w", dir=path.parent, delete=False) as f:
        json.dump(state, f, indent=2)
        f.flush()
        os.fsync(f.fileno())
    Path(f.name).replace(path)
    sync(path.parent)


def initialize(c, folder):
    """Issue only the first node credential, before a world ID exists."""
    import login
    host=c.get("starter")
    require(type(host)==int and not c.get("group") and set(c["nodes"])==set(c["routes"])=={str(host)}
            and not (folder/"login.json").exists() and not (folder/"versions.json").exists(),
            "仅支持全新的单机配置")
    ip,wss=c["routes"][str(host)]
    path=folder/("node-%d.json"%host)
    row=dict(id=host,ip=ip,origin=c["origin"])
    require(not path.is_symlink(),"凭据路径不能是链接")
    if path.exists():
        previous=json.loads(path.read_text())
        require(previous==dict(row,key=previous["key"]),"已有不同的首机配置")
        row=previous
    else:
        row["key"]=secrets.token_hex(32)
    login.Broker(dict(secret=secrets.token_hex(32),starter=host,nodes=[dict(row,wss=wss)])).pool.shutdown()
    save(path,row)
    print("首台游戏服凭据已准备。请在该机安装专用文件，单机开服后运行 prepare --portal 管理目录。")


def bind(c, path, portal):
    from vault import tunnel
    require(type(c.get("starter"))==int and not c.get("group") and len(c["nodes"])==1,
            "只可首次绑定单机存档组")
    host=c["starter"]
    require((path.resolve().parent/("node-%d.json"%host)).is_file(),"请先执行 init")
    state=json.loads(tunnel(portal)("0/state",None))
    s=state["setup"]
    require(state["id"]==host and s["starter"] and s["members"]==[host] and s["phase"]=="running"
            and s["address"].rsplit(":",1)[0].strip("[]")==c["routes"][str(host)][0]
            and re.fullmatch("[a-f0-9]{12}",s["group"]), "无法确认首机身份或存档组")
    c["group"]=s["group"]
    save(path,c)


def prepare(c, folder):
    """Refresh a private inventory, never distributing the account signing key to workers."""
    import login
    active = folder / "login.json"
    old = json.loads(active.read_text()) if active.exists() else {
        "secret":secrets.token_hex(32), "nodes":[], "group":c["group"]}
    require(old["group"] == c["group"] and set(c["routes"]) == set(c["nodes"]), "组号或入口清单不一致")
    alternates = c.get("alternates", {})
    transports = c.get("webtransport", {})
    require(set(alternates) | set(transports) <= set(c["nodes"]), "未知备用入口")
    known = {row["id"]:row for row in old["nodes"]}
    rows = []
    for name in c["nodes"]:
        ip, wss = c["routes"][name]
        i = int(name)
        previous = known.get(i)
        # Reuse the first credential through the two-stage bootstrap.
        if not old["nodes"] and c.get("starter")==i:
            path=folder/("node-%d.json"%i)
            if path.exists():
                require(not path.is_symlink(), "请核对首机凭据")
                previous=json.loads(path.read_text())
                require(previous["id"]==i and previous["origin"]==c["origin"],"首机身份不符")
        require(not previous or previous["ip"] == ip, "节点地址已变化，请先核实身份并轮换密钥")
        rows.append(dict(id=i, ip=ip, wss=wss, alternates=alternates.get(name, []),
                         webtransport=transports.get(name, {}), key=previous["key"] if previous else secrets.token_hex(32)))
    cfg = {"group":c["group"], "secret":old["secret"], "nodes":rows, "probe":c.get("probe", False)}
    cfg["proxySource"] = c.get("proxySource", old.get("proxySource", False))
    if c.get("starter") is not None:
        cfg["starter"]=c["starter"]
        require(len(rows)<=9, "单机存档组最多接入八台扩容宿主")
    require(old.get("starter")==cfg.get("starter") or not old["nodes"], "已登记的存档模式不允许更改")
    login.Broker(cfg).pool.shutdown()
    for row in rows:
        save(folder / ("node-%d.json" % row["id"]),
             dict(id=row["id"], origin=c["origin"], key=row["key"], ip=row["ip"]))
    save(active,cfg)
    print("已生成独立登录配置及各机专用文件。请私下分发，单机存档组支持自动加载新增节点。")


def publish(public, tag, file, state, expected=None):
    require(re.fullmatch("[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", tag), "版本名称无效")
    require(0 < file.stat().st_size <= LIMIT, "文件过大或为空")
    version = digest(file)
    require(expected is None or version == expected, '待发布文件已变化')
    require(state["versions"].get(tag, version) == version, "同名版本已存在，请使用新版本号")
    directory = public / "releases" / version
    require(directory.resolve() == directory, "公开版本目录不能包含符号链接")
    # The private web controller runs with umask 077. Only newly created
    # public release directories must be traversable by the asset reader.
    for folder in (directory.parent,directory):
        if not folder.exists():
            folder.mkdir()
            folder.chmod(0o755)
            sync(folder.parent)
        require(folder.is_dir() and not folder.is_symlink(), "版本目录异常")
    target = directory / "launch"
    if not target.exists():
        with tempfile.NamedTemporaryFile(dir=directory, delete=False) as out:
            temp = Path(out.name)
            try:
                with file.open("rb") as binary:
                    shutil.copyfileobj(binary, out)
                out.flush()
                require(digest(temp) == version, "文件在复制期间改变")
                os.fchmod(out.fileno(), 0o644)
                os.fsync(out.fileno())
                os.link(temp, target)
                sync(directory)
            finally:
                temp.unlink(missing_ok=True)
    require(not target.is_symlink() and digest(target) == version, "已发布文件异常")
    state["versions"][tag] = version
    return version


def healthy(rows, group, expected, starter=None):
    require(all(r["ready"] and r["id"] == i and r["group"] == group and
                r["version"] == expected[i] for i, r in rows.items()), "组、版本、存档或副本未就绪")
    voters = set(next(iter(rows.values()))["members"])
    workers = set(rows)-voters
    if starter is not None:
        require(voters=={starter} and starter in rows and rows[starter].get("starter") and
                not any(r["armed"] for r in rows.values()),"请确认原单机存档组")
        require(not workers and not rows[starter]["workers"],"已有扩容宿主，暂不支持自动切换首机版本。请保留投票节点")
    require(len(voters) == (1 if starter else 3) and voters <= set(rows) and
            all(set(r["members"]) == voters and r["extra"] == (i in workers) for i, r in rows.items())
            and set().union(*(set(r["workers"]) for r in rows.values())) == workers,
            "固定副本或新增宿主与清单不符")
    slots = sorted(next(iter(rows.values()))["slots"])
    require(slots and all(sorted(r["slots"]) == slots for r in rows.values()) and
            sorted(s for r in rows.values() for s in r["owners"]) == slots,
            "等待每条分线都有唯一主用")
    armed = [rows[i] for i in voters if rows[i]["armed"]]
    if armed:
        primary = {r["primary"] for r in armed}
        require(len(armed) == 3 and len(primary) == 1 and primary <= voters, "管理主控正在切换")


class BackupError(Refused):
    """A new upgrade cannot start until a verified recovery point is available."""


class AcceptanceError(Refused):
    """The candidate has not passed this transaction's player journey."""


class Controller:
    def __init__(self, config, journal, rpc=remote):
        self.nodes = {int(k): v for k,v in config["nodes"].items()}
        self.group = config["group"]
        self.starter=config.get("starter")
        require(self.starter is None or type(self.starter)==int and self.starter>0 and self.starter in self.nodes,
                "主存档节点未登记")
        require(re.fullmatch("[0-9a-f]{12}", self.group) and (1 if self.starter else 3) <= len(self.nodes) <= 12 and
                len(self.nodes) == len(set(self.nodes.values())) == len(config["nodes"]), "请核对组号与节点清单")
        self.config = config
        self.path = journal
        self.rpc = rpc
        self.state = json.loads(journal.read_text()) if journal.exists() else {"versions": {}}

    def write(self):
        save(self.path, self.state)

    def call(self, i, op, batch=None):
        q = {"op": op, "id": i, "group": self.group}
        if batch:
            q.update({k: batch[k] for k in ("old", "new", "tx")})
        if op=="switch":
            q["accepted"]=batch["accepted"]
            if self.starter:
                q["backup"]=batch["backup"]
        return self.rpc(self.nodes[i], q)

    def inspect(self):
        with ThreadPoolExecutor(max_workers=6) as pool:
            return dict(zip(self.nodes, pool.map(lambda i:self.call(i, "status"), self.nodes)))

    def wait(self, expected, baseline=None):
        deadline = time.monotonic()+100
        good = 0
        while True:
            try:
                rows = self.inspect()
                healthy(rows, self.group, expected,self.starter)
                if baseline:
                    require(all((r["members"],r["slots"],r["armed"]) ==
                                (baseline[i]["members"],baseline[i]["slots"],baseline[i]["armed"])
                                for i,r in rows.items()), "投票席位、分线或管理接管配置变化")
                good += 1
                if good == 2:
                    return rows
            except TRANSIENT:
                good = 0
                if time.monotonic() >= deadline:
                    raise
            require(time.monotonic() < deadline, "健康观察超时")
            time.sleep(5)

    def restore(self):
        batch = self.state.get("pending")
        require(batch and batch["group"] == self.group and batch["nodes"] ==
                {str(i): a for i,a in self.nodes.items()}, "无待恢复批次或节点清单已改变")
        done = batch["touched"]
        while done:
            i = done[-1]
            print("恢复节点", i, flush=True)
            # Never take a second healthy voter down while another member
            # is unavailable. The failed node may still need its old binary.
            others = [n for n in self.nodes if n != i]
            with ThreadPoolExecutor(max_workers=6) as pool:
                for n,r in zip(others, pool.map(lambda n:self.call(n, "status"), others)):
                    require(r["id"] == n and r["group"] == self.group and
                            r["version"] == batch["new" if n in done else "old"] and
                            (r["ready"] or r.get("localReady") and r.get("missing") == [i]),
                            "还有其他不可用节点，已保留恢复进度")
            self.call(i, "restore", batch)
            self.wait({n:batch["new" if n in done[:-1] else "old"] for n in self.nodes})
            done.pop()
            self.write()
        self.state.pop("pending")
        self.write()

    def rollout(self, version, baseline_version=None):
        require("pending" not in self.state, "先执行 recover 恢复未完成批次")
        rows = self.inspect()
        old = sha(next(iter(rows.values()))["version"])
        require(baseline_version is None or old == baseline_version, "线上版本已改变")
        expected = dict.fromkeys(self.nodes, old)
        healthy(rows, self.group, expected,self.starter)
        if old == version:
            print("全组已运行该版本")
            return
        batch = {"tx": secrets.token_hex(16), "nodes": {str(i):a for i,a in self.nodes.items()},
                 "group": self.group, "old": old, "new": sha(version), "touched": []}
        print("预下载并校验全组版本，游戏服务继续运行", flush=True)
        with ThreadPoolExecutor(max_workers=3) as pool:
            list(pool.map(lambda i:self.call(i, "stage", batch), self.nodes))
        baseline = rows
        rows = self.wait(expected, baseline)
        with ExitStack() as locks:
            vault=None
            if self.starter:
                from vault import Vault
                try:
                    vault = Vault(self.config, self.path.parent)
                    batch["backup"] = locks.enter_context(vault.release_point(rows[self.starter]))
                except TRANSIENT as e:
                    raise BackupError("异地备份校验未通过，请检查备份时间、分线及存档历史") from e
            rows=self.accept(batch,rows,expected,baseline,vault)
            self._switch_batch(batch, rows, expected, baseline)

    def report(self,record):
        print("玩家验收",record["status"],record.get("stage",""),record["version"][:12],
              "浏览器",record["browser"],flush=True)

    def accept(self,batch,rows,expected,baseline,vault):
        import acceptance
        node=self.starter or min(next(iter(rows.values()))["members"])
        host=rows[node]
        record=dict(version=batch["new"],scope="backup" if vault else "synthetic",status="running")
        enabled="browser" in self.config
        record["browser"]={"status":"waiting" if enabled else "disabled"}
        self.report(record.copy())
        start=time.monotonic()
        stage=acceptance.check(self.path.parent,self.config,self.state["versions"],batch,node,vault,host)
        if stage is None:
            record["probe"]=acceptance.PROBE
        if enabled and stage is None:
            import browser
            record["browser"]={"status":"running"}
            spec=self.config["browser"]
            if isinstance(spec,dict) and spec.get("auto") is True:
                record["browser"]["mode"]=browser.mode(spec)
            self.report(record.copy())
            result=browser.check(self.path.parent,self.config,batch["new"],self.state.get("browserBaseline",{}))
            if "stage" in result or "metrics" not in result:
                stage="browser"
            record["browser"]=dict(result,status="failed" if stage else "passed")
        elif enabled:
            record["browser"]={"status":"skipped"}
        if stage is None:
            # A real boot takes time. Revalidate the source and the pinned
            # recovery point before writing a pending batch or stopping a node.
            try:
                rows=self.inspect()
                healthy(rows,self.group,expected,self.starter)
                require(all(all(r[k]==baseline[i][k] for k in ("members","slots","armed"))
                            for i,r in rows.items()),"节点配置已改变")
            except TRANSIENT:
                stage="changed"
            if stage is None and vault:
                try:
                    with vault.release_point(rows[node]) as point:
                        require(point==batch["backup"],"恢复点变化")
                except TRANSIENT:
                    stage="backup"
        elif not stage:
            stage="isolation"
        record.update(status="failed" if stage else "passed",at=int(time.time()),
                      ms=max(1,int((time.monotonic()-start)*1000)))
        if stage:
            record["stage"]=stage
        self.state["acceptance"]=record
        self.write()
        self.report(record)
        if stage:
            raise AcceptanceError("玩家验收未通过，已在停服前拦截。请查看服务端版本中的验收结果。")
        batch["accepted"]=acceptance_scope(batch,probe=record["probe"])
        return rows

    def _switch_batch(self, batch, rows, expected, baseline):
        old,version = batch["old"],batch["new"]
        self.state["pending"] = batch
        self.write()
        try:
            while len(batch["touched"]) < len(rows):
                # Re-evaluate ownership and leadership after each handover.
                i = min(set(rows)-set(batch["touched"]), key=lambda n: (
                    not rows[n]["extra"], n == rows[n]["primary"], rows[n]["players"],
                    len(rows[n]["owners"]), n))
                if self.starter and not 0<=time.time()-batch["backup"]["at"]<=300:
                    raise BackupError("异地备份已过期，请等待新备份")
                batch["touched"].append(i)
                self.write()
                print("切换节点", i, " 进度", len(batch["touched"]), "/", len(rows), flush=True)
                self.call(i, "switch", batch)
                expected[i] = version
                rows = self.wait(expected, baseline)
        except (Exception, KeyboardInterrupt):
            print("检查未通过，按相反顺序恢复", flush=True)
            self.restore()
            raise
        self.state.update(current=version, previous=old)
        # Failed or rolled-back batches must never lower the comparison bar.
        sample=self.state["acceptance"]["browser"]
        if sample["status"]=="passed":
            self.state["browserBaseline"]=dict(sample,version=version)
        del self.state["pending"]
        self.write()
        print("全组健康，已切换至", version)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--config", type=Path, default=Path("fleet.json"))
    sub = p.add_subparsers(dest="action", required=True)
    for cmd in ("list", "status", "recover", "rollback", "init"):
        sub.add_parser(cmd)
    sub.add_parser("prepare").add_argument("--portal",type=Path)
    release = sub.add_parser("publish")
    release.add_argument("tag")
    release.add_argument("binary", type=Path)
    sub.add_parser("rollout").add_argument("tag")
    sub.add_parser("check-browser").add_argument("tag")
    args = p.parse_args()
    c = json.loads(args.config.read_text())
    origin(c["origin"])
    public = Path(c["public"]).resolve(strict=True)
    folder = args.config.resolve().parent
    require(public not in (folder, *folder.parents), "管理目录必须独立于公开资源目录")
    with (folder / "fleet.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if args.action=="init":
            return initialize(c,folder)
        if args.action=="prepare" and args.portal:
            bind(c,args.config,args.portal)
        fleet = Controller(c, folder / "versions.json")
        state = fleet.state
        if args.action == "prepare":
            require("pending" not in state, "请先完成当前升级批次")
            prepare(c, folder)
        elif args.action == "publish":
            version = publish(public, args.tag, args.binary, state)
            fleet.write()
            print(args.tag, c["origin"]+"/assets/releases/"+version+"/launch", version)
        elif args.action == "check-browser":
            import browser
            require("pending" not in state and "browser" in c,"请先配置浏览器测试入口并完成中断批次")
            report=browser.check(folder,c,state["versions"][args.tag],state.get("browserBaseline",{}))
            print(json.dumps(report))
            require("stage" not in report,"浏览器验收未通过")
        elif args.action == "rollout":
            fleet.rollout(state["versions"][args.tag])
        elif args.action == "rollback":
            fleet.rollout(state["previous"])
        elif args.action == "recover":
            fleet.restore()
        else:
            for tag, version in state["versions"].items():
                print(tag, version, "全组已确认" if state.get("current") == version else "")
            if "pending" in state:
                print("存在未完成批次，已触及节点", state["pending"]["touched"])
            if args.action == "status":
                rows = fleet.inspect()
                for i,s in rows.items():
                    print("节点", i, s["version"][:12], "就绪" if s["ready"] else "待检查",
                          "分线", s["owners"], "在线", s["players"], "管理主控" if i == s["primary"] else "")
                healthy(rows, fleet.group, dict.fromkeys(rows,next(iter(rows.values()))["version"]),fleet.starter)


if __name__ == "__main__":
    try:
        main()
    except TRANSIENT as e:
        sys.exit("未完成，请核对 status 和本机升级记录。"+str(e))
