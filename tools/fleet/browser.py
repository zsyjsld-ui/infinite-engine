"""Browser preflight for a temporary preview or an operator's HTTPS site."""
import hashlib
import json
import os
from pathlib import Path
import signal
import stat
import subprocess

import capacity
import login
from agent import require, sha, origin, TRANSIENT

VIEWS=("classic","3d")
STAGES=("environment","page","login","version","assets","socket","ticket",
        "display","reconnect","performance","script")
# Milliseconds. Compare only runs of the same browser and test site.
LIMITS={"firstMs":15000,"p95":120,"reconnectMs":10000}
MARGIN={"firstMs":1500,"p95":20,"reconnectMs":1500}


def launch(request):
    # Transfer short-lived browser credentials only over stdin.
    # Keep the private fleet folder and inherited deployment credentials out.
    script=Path(__file__).resolve().with_suffix(".mjs")
    env={k:os.environ[k] for k in ("PATH","HOME","LANG","PLAYWRIGHT_BROWSERS_PATH") if k in os.environ}
    guard=capacity.window()
    with subprocess.Popen(["nice","-n","10","node",str(script)],cwd=script.parent,env=env,start_new_session=True,
                          stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL) as proc:
        try:
            out,_=capacity.communicate(proc,json.dumps(request).encode("ascii"),guard)
        except BaseException:
            # Give Playwright a chance to close its own Chromium process tree.
            try:
                proc.terminate()
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid,signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()
            raise
        require(proc.returncode==0 and 0<len(out)<=1024,"浏览器未正常结束")
        return json.loads(out)


def mode(spec):
    if "game" in spec:
        return "split"
    return "public" if "origin" in spec else "local"


def check(folder,config,build,baseline):
    stage="config"
    try:
        spec=config["browser"]
        if isinstance(spec,dict) and "auto" in spec:
            import preview
            result=preview.check(folder,config,build,baseline,measure)
            return dict(result,mode=mode(spec))
        require(isinstance(spec,dict) and set(spec)<=set(VIEWS)|{"origin","games","account","slot","channel"},
                "请核对浏览器验收配置")
        site=spec["origin"]
        origin(site)
        login.endpoint("wss://"+site[8:])
        games=spec["games"]
        require(isinstance(games,list) and 1<=len(games)<=12,"请指定测试 WSS 入口")
        for game in games:
            login.endpoint(game)
        channel=spec.get("channel")
        require(channel in (None,"chrome","msedge"),"不支持的浏览器")
        account,slot=spec["account"],spec["slot"]
        require(type(account) is int and type(slot) is int,"请指定测试角色")
        folder=folder.resolve(strict=True)
        require(Path(config["public"]).resolve() not in (folder,*folder.parents),"不可公开验收凭据")
        keyfile=folder/"browser.key"
        info=keyfile.lstat()
        require(stat.S_ISREG(info.st_mode) and info.st_uid==os.geteuid() and
                not info.st_mode&0o077 and info.st_size<=66,"请限制验收密钥权限")
        secret=login.key(keyfile.read_text().strip())
        live=folder/"login.json"
        if live.exists():
            require(login.key(json.loads(live.read_text())["secret"])!=secret,"请使用独立登录服务")
        request=dict(origin=site,games=games,build=sha(build),account=str(account),slot=slot,
                     cookie=login.issue(secret,account,slot,ttl=135))
        if channel:
            request["channel"]=channel
        for view in VIEWS:
            request[view]=sha(spec[view])
        return measure(request,[site,games,channel,slot],baseline)
    except TRANSIENT+(AttributeError,):
        return dict(stage=stage)


def measure(request,identity,baseline):
    stage="environment"
    try:
        scope=hashlib.sha256(json.dumps(identity).encode()).hexdigest()
        result=launch(request)
        require(isinstance(result,dict),"浏览器结果无效")
        if result.get("stage") in STAGES:
            return dict(stage=result["stage"],view=result.get("view") if result.get("view") in VIEWS else None)
        metrics={}
        for view in VIEWS:
            row=result[view]
            require(isinstance(row,dict) and all(type(row[k]) is int and 0<row[k]<=120000 for k in LIMITS),
                    "浏览器采样不完整")
            metrics[view]={k:row[k] for k in LIMITS}
            if request.get("socketCookie"):
                for key in ("entryMs","resumeEntryMs"):
                    require(type(row[key]) is int and 0<row[key]<=120000,"缺少独立入口采样")
                    metrics[view][key]=row[key]
        report=dict(scope=scope,metrics=metrics)
        previous=baseline.get("metrics",{}) if baseline.get("scope")==scope else {}
        for view,row in metrics.items():
            for key in LIMITS:
                value=row[key]
                old=previous.get(view,{}).get(key)
                if value>LIMITS[key] or old and value>max(old*1.5,old+MARGIN[key]):
                    return dict(report,stage="performance",view=view,metric=key,previous=old)
        return report
    except capacity.Deferred as error:
        return error.report
    except subprocess.TimeoutExpired:
        return dict(stage="timeout")
    except TRANSIENT+(AttributeError,):
        return dict(stage=stage)
