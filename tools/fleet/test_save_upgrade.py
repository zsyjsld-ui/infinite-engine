"""Optional Linux crash test. Only copied binaries and synthetic accounts enter the namespace."""
import argparse
import contextlib
import json
from pathlib import Path
import secrets
import shutil
import subprocess
import sys
import tempfile
import time

if __name__=="__main__":
    sys.path.insert(0,str(Path(__file__).resolve().parent))

import acceptance
import agent
import fleet
import rehearsal
import vault
from agent import require


@contextlib.contextmanager
def boot(binary,initial=False,crash=False):
    cmd=[binary,"--partitioned","--node","1","--data","/data","--port","0","--voter","127.0.0.1:0","--pair-port","0","--seconds","180","--entry-key","/entry","--game-mbps","100"]
    with subprocess.Popen(cmd,stdout=subprocess.PIPE,env=rehearsal.ENV) as child:
        try:
            call=rehearsal.console(child)
            state=json.loads(call("0/state"))
            if initial:
                call("deploy","0/"+state["version"])
            deadline=time.monotonic()+82
            while True:
                state=json.loads(call("0/state"))
                if rehearsal.healthy(state,1,4):
                    break
                require(time.monotonic()<deadline,"recovery did not finish")
                time.sleep(.25)
            yield call,state
            if crash:
                child.kill()
                require(child.wait()==-9,"服务端未按预期中断")
            else:
                Path("/data/STOP").touch(exist_ok=False)
                require(child.wait(timeout=40)==0 and not Path("/data/STOP").exists(),"停服失败")
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


def play(call,state,entry,account):
    home=state["setup"]["partitions"][0]
    with acceptance.gateway(1,entry) as gate:
        raw=acceptance.ticket(acceptance.session(gate,account,home["slot"]),1,home,account)
        with acceptance.player(home,raw,account) as epoch:
            acceptance.presence(call,home["slot"])
        acceptance.presence(call)
    cutoff=time.monotonic()+20
    while True:
        try:
            return epoch,acceptance.verify_save(call,state,account,epoch)
        except agent.Refused:
            if time.monotonic()>=cutoff: raise
            time.sleep(.5)


def check_image(call,state,account,epoch,previous):
    revision,clock,payload=acceptance.verify_save(call,state,account,epoch)
    old_revision,old_clock,old_payload=previous
    require(payload==old_payload and (revision>old_revision or
            (revision==old_revision and clock==old_clock)),"已确认的角色内容有变化")
    return revision,clock,payload


def probe():
    rehearsal.isolate(225)
    entry=secrets.token_hex(32)
    Path("/entry").write_text(entry)
    account=secrets.randbits(63) or 1
    with boot("/previous",True) as (call,state):
        old,image=play(call,state,entry,account)
        host=agent.assess(state,{},"")
        Path("/assets").mkdir()
        cfg=dict(group=host["group"],public="/assets",nodes={"1":"local"},starter=1)
        store=vault.Vault(cfg,Path("/"))
        item=store.capture(call,lambda _:None)
        require(store.verify(item)==host["backupId"],"备份与原始存档不符")
        Path("/capture.json").write_text(json.dumps(host))
        print("original",old,len(item["lanes"]),"lanes",flush=True)
    for write in (False,True):
        with boot("/launch",crash=True) as (call,state):
            image=check_image(call,state,account,old,image)
            if write:
                later,image=play(call,state,entry,account)
                require(later>old,"升级后角色代次未推进")
                old=later
        print("SIGKILL candidate",write,"confirmed",old,flush=True)
        t=time.monotonic()
        with boot("/previous") as (call,state):
            image=check_image(call,state,account,old,image)
            recovered,image=play(call,state,entry,account)
            print("recovered",old,"resumed",recovered,"in",round(time.monotonic()-t,2),flush=True)
            require(recovered>old,"回退后角色代次未推进")
            old=recovered
            if write:
                latest=store.capture(call,lambda _:None)
                require(store.generations()==[latest,item],"未保留上一批完整备份")


def run(previous,candidate):
    with tempfile.TemporaryDirectory() as tmp:
        folder=Path(tmp).resolve()
        jail=folder/"jail"
        jail.mkdir()
        db=dict(versions={})
        public=folder/"assets"
        public.mkdir()
        for source,name,tag in [(previous,"previous","old"),(candidate,"launch","new")]:
            version=fleet.publish(public,tag,source,db)
            shutil.copyfile(public/"releases"/version/"launch",jail/name)
            require(agent.digest(jail/name)==version,"测试程序摘要异常")
            (jail/name).chmod(0o500)
        rehearsal.runtime(jail)
        # Reuse the real isolation options, with this test as the namespace init.
        command=rehearsal.namespace("--crash-probe",1)
        command[-3]=str(Path(__file__).resolve())
        subprocess.run(command,cwd=jail,stdin=subprocess.DEVNULL,env=rehearsal.ENV,check=True,timeout=230)
        host=json.loads((jail/"capture.json").read_text())
        config=dict(group=host["group"],public=str(public),nodes={"1":"local"},starter=1)
        store=vault.Vault(config,jail)
        generations=store.generations()
        item,prior=generations
        point=store.point(item,host["backupId"])
        stage=acceptance.check(folder,config,db["versions"],dict(db["versions"],backup=point),1,store,host)
        require(store.generations()==generations and store.verify(item)==host["backupId"],"原备份发生变化")
        require(stage is None,f"首机版本验收失败 {stage}")
        print("starter restore and rollback passed")
        # Damage only this synthetic vault. Boot the selected older export
        # through the actual Rust restore path, including all four lanes.
        pinned={key for lane in prior["lanes"] for key in lane["blocks"]}
        changed=next(key for row in item["lanes"] for key in row["blocks"] if key not in pinned)
        (store.blocks/changed).write_bytes(b"torn")
        rescue=folder/"rescue"
        rescue.mkdir()
        shutil.copyfile(public/"releases"/db["versions"]["old"]/"launch",rescue/"launch")
        require(agent.digest(rescue/"launch")==db["versions"]["old"],"恢复程序摘要异常")
        (rescue/"launch").chmod(0o500)
        recovered=store.export(rescue/"data/node-1/recover",None)
        require(recovered==prior,"选错恢复点")
        rehearsal.runtime(rescue)
        code,ready=rehearsal.boot(rescue,1)
        require(code==0 and ready and store.verify(prior)==host["backupId"],"备用恢复点无法开服")
        print("fallback generation boot passed")


if __name__=="__main__":
    if sys.argv[1:]==["--crash-probe","1"]:
        probe()
    else:
        parser=argparse.ArgumentParser(description=__doc__)
        parser.add_argument("previous",type=Path)
        parser.add_argument("candidate",type=Path)
        args=parser.parse_args()
        run(args.previous,args.candidate)
