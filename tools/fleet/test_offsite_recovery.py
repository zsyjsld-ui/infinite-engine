"""Optional Linux loopback SSH and total source loss test, with synthetic players only."""
import argparse
from contextlib import contextmanager
import json
import os
import pwd
from pathlib import Path
import secrets
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time

if __name__=="__main__":
    sys.path.insert(0,str(Path(__file__).resolve().parent))

import agent
import fleet
import offsite
import rehearsal
import test_save_upgrade as game
import vault
from agent import require


def probe(restore):
    rehearsal.isolate(225)
    entry=secrets.token_hex(32)
    Path("/entry").write_text(entry)
    proof=Path("/proof.json")
    with game.boot("/launch",True) as (call,state):
        if restore:
            account,epoch,rev,clock,payload=json.loads(proof.read_text())
            game.check_image(call,state,account,epoch,(rev,bytes.fromhex(clock),bytes.fromhex(payload)))
            resumed,_=game.play(call,state,entry,account)
            require(resumed>epoch,"恢复后角色未继续推进")
            print("player content verified, epoch",epoch,"->",resumed,flush=True)
            return
        host=agent.assess(state,{},"")
        Path("/assets").mkdir()
        cfg=dict(group=host["group"],public="/assets",nodes={"1":"local"},starter=1)
        store=vault.Vault(cfg,Path("/"))
        account=secrets.randbits(63) or 1
        for i in range(2):
            epoch,(rev,clock,payload)=game.play(call,state,entry,account)
            item=store.capture(call,lambda _:None)
            require(store.verify(item)==host["backupId"],"存档历史异常")
            Path(f"/proof-{i}").write_text(json.dumps([account,epoch,rev,clock.hex(),payload.hex()]))
            if i==0:
                while time.time()<item["finish"]+1:
                    time.sleep(.05)
        Path("/group").write_text(host["group"])


def isolated(root,binary,mode):
    shutil.copyfile(binary,root/"launch")
    (root/"launch").chmod(0o500)
    rehearsal.runtime(root)
    cmd=rehearsal.namespace(mode,1)
    cmd[-3]=str(Path(__file__).resolve())
    subprocess.run(cmd,cwd=root,stdin=subprocess.DEVNULL,env=rehearsal.ENV,check=True,timeout=230)


@contextmanager
def loopback(source):
    # Use an ephemeral non-root daemon and a pinned test host key. Do not
    # consult or modify the user's existing SSH keys, config or known_hosts.
    require(os.getuid()!=0,"请用普通账号运行隔离测试")
    with tempfile.TemporaryDirectory(dir=Path.home()) as tmp:
        base=Path(tmp)
        for name in ("server","client"):
            subprocess.run(["ssh-keygen","-q","-t","ed25519","-N","","-f",str(base/name)],check=True)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1",0))
            port=sock.getsockname()[1]
        run=shlex.join([sys.executable,"-I","-B",str(Path(offsite.__file__).resolve()),
                        "--config",str(source/"fleet.json"),"serve"])
        (base/"authorized").write_text('restrict,command="'+run+'" '+(base/"client.pub").read_text())
        (base/"known").write_text(f"[127.0.0.1]:{port} "+(base/"server.pub").read_text())
        (base/"daemon").write_text(f"""ListenAddress 127.0.0.1
Port {port}
PidFile {base}/pid
HostKey {base}/server
AuthorizedKeysFile {base}/authorized
AuthenticationMethods publickey
PasswordAuthentication no
AllowUsers {pwd.getpwuid(os.getuid()).pw_name}
DisableForwarding yes
PermitTTY no
""")
        (base/"config").write_text(f"""Host resource-test
 HostName 127.0.0.1
 Port {port}
 UserKnownHostsFile {base}/known
 GlobalKnownHostsFile /dev/null
 IdentitiesOnly yes
 IdentityAgent none
 IdentityFile {base}/client
""")
        (base/"ssh").write_text("#!/bin/sh\nexec /usr/bin/ssh -F "+shlex.quote(str(base/"config"))+' "$@"\n')
        (base/"ssh").chmod(0o500)
        with subprocess.Popen(["/usr/sbin/sshd","-D","-e","-f",str(base/"daemon")]) as daemon:
            try:
                time.sleep(.25)
                require(daemon.poll() is None,"回环 SSH 启动失败")
                yield dict(os.environ,PATH=tmp+":"+rehearsal.ENV["PATH"])
            finally:
                daemon.terminate()
                daemon.wait(timeout=5)


def run(binary,shared=False):
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as tmp:
        root=Path(tmp)
        receiver=root/"receiver"
        receiver.mkdir()
        config=receiver/"replica.json"
        cmd=[sys.executable,"-B","-I",str(Path(offsite.__file__).resolve()),"--config",str(config)]
        with tempfile.TemporaryDirectory(dir=root) as temporary:
            source=Path(temporary)
            isolated(source,binary,"--capture")
            group=(source/"group").read_text()
            fleet.save(source/"fleet.json",dict(group=group,starter=1,nodes={"1":"local"},public=str(source/"assets")))
            upstream=vault.Vault(source/"fleet.json")
            latest,prior=upstream.generations()
            proofs=[(source/f"proof-{i}").read_bytes() for i in range(2)]
            options=["--shared"] if shared else []
            subprocess.run(cmd+["init",*options,"--launch",str(binary),"--sha256",agent.digest(binary),
                           "--source","resource-test","--group",group],check=True)
            store,cfg=offsite.open_replica(config)
            with loopback(source) as env:
                for entries in ([prior],[latest,prior],[latest,prior]):
                    upstream._publish(entries)
                    subprocess.run(cmd+["sync"],env=env,timeout=60,check=True)
                    ack=json.loads((upstream.root/"offsite.json").read_bytes())
                    require(ack["at"]==entries[0]["start"],"确认时间不符")
                    if shared and len(entries)==1:
                        key=ack["history"]["points"][0][1]
                        fleet.save(upstream.root/"protect.json",dict(id=key))
            if shared:
                state=store.load()
                require(state["holds"]==[key] and len(state["rows"])==2,"保护请求未确认")
                head,old=map(store.read_point,state["rows"])
                store.audit()
                store.sweep(int(time.time()))
            else:
                head,old=store.generations()
            require(ack["sent"]==0 and head["lanes"]==latest["lanes"] and old["lanes"]==prior["lanes"],
                    "增量备份验证失败")
        require(not source.exists(),"模拟源盘仍存在")
        print("source and SSH removed, verified lanes",len(head["lanes"]),flush=True)
        subprocess.run(cmd+["pin","--launch",str(receiver/cfg["version"]),
                            "--sha256",cfg["version"]],check=True,timeout=180)
        for name,idx in [("latest",1),("point" if shared else "before",0),("damaged",0)]:
            if name=="damaged":
                unique=set(offsite.keys(head))-set(offsite.keys(old))
                (store.blocks/next(iter(unique))).write_bytes(b"broken")
                if shared:
                    store.load()
                    (store.root/("series"+store.slot)).unlink()
                else:
                    store.path.unlink()
            dest=root/name
            dest.mkdir()
            recover=dest/"data/node-1/recover"
            recover.parent.mkdir(parents=True)
            options=["--before",str(head["finish"])] if name=="before" else []
            if name=="point":
                options=["--point",key]
            subprocess.run(cmd+["recover",str(recover),*options],check=True,timeout=180)
            (dest/"proof.json").write_bytes(proofs[idx])
            isolated(dest,receiver/cfg["version"],"--resume")
            print(name,"restored",flush=True)


if __name__=="__main__":
    if sys.argv[1:] in (["--capture","1"],["--resume","1"]):
        probe(sys.argv[1]=="--resume")
    else:
        parser=argparse.ArgumentParser(description=__doc__)
        parser.add_argument("binary",type=Path)
        parser.add_argument("--shared",action="store_true")
        args=parser.parse_args()
        run(args.binary.resolve(strict=True),args.shared)
