"""Linux, no privileges or network required. Synthetic releases and node state."""
import copy
from email.message import Message
import json
import os
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

import agent
import fleet
import login
import web
import vault

OLD = "1"*64
NEW = "2"*64
GROUP = "0123456789ab"


def snapshot():
    return {i:dict(id=i,group=GROUP,members=[1,2,3],workers=[4] if i==1 else [],
                   extra=i==4,armed=i!=4,primary=1 if i!=4 else 0,version=OLD,
                   slots=[1,2],owners=[i] if i<=2 else [],players=i if i<=2 else 0,ready=True)
            for i in range(1,5)}


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)
        self.rows = snapshot()
        self.config = dict(group=GROUP, nodes={str(i):"node%d"%i for i in self.rows})
        self.changes = []
        self.path = self.folder / "journal"
        self.ctrl = fleet.Controller(self.config,self.path,self.rpc)
        sleep = patch.object(fleet.time,"sleep")
        sleep.start()
        self.addCleanup(sleep.stop)

    def rpc(self,alias,q):
        i = q["id"]
        self.assertEqual(alias,"node%d"%i)
        if q["op"] in ("switch","restore"):
            self.changes.append((q["op"],i))
            self.rows[i]["version"] = q["new" if q["op"]=="switch" else "old"]
        return self.rows[i].copy()

    def board(self):
        public=self.folder/"www"
        public.mkdir()
        config=self.folder/"fleet.json"
        config.write_text(json.dumps(dict(self.config,origin="https://assets.example.org",public=str(public))))
        b=web.Board(config,self.rpc)
        (b.inbox/"v2").write_bytes(b"\x7fELF\2\1"+bytes(12)+b">\0demo")
        b.refresh()
        return b

    def test_storage_routes_report_missing_vote_and_block_upgrades_during_move(self):
        storage=dict(hosts=[1,3,2],pending=False)
        setup=dict(storage=storage,members=[1],group=GROUP,extra=True,workers=[],phase="running",
                   hostError=0,partitions=[dict(epoch="0",slot=1),dict(epoch="0",slot=2)])
        state=dict(setup=setup,replicas=[5,None,5],stopped=False,id=3,live=None)
        with patch.object(agent,"running",return_value=True),patch.object(agent,"installed",return_value=NEW), \
                patch.object(agent,"api",side_effect=lambda path: state if path=="0/state" else {}):
            self.assertEqual(agent.status()["missing"],[3])
            self.assertFalse(agent.status()["ready"])
            state["replicas"]=[5,5,5]
            self.assertTrue(agent.status()["ready"])
            storage["pending"]=True
            self.assertFalse(agent.status()["ready"])

    def test_one_host_requires_explicit_starter_and_all_lanes(self):
        cfg=dict(self.config,nodes={"1":"node1"})
        with self.assertRaises(agent.Refused):
            fleet.Controller(cfg,self.path)
        cfg["starter"]=1
        self.rows={1:dict(self.rows[1],members=[1],workers=[],armed=False,primary=0,
                          starter=True,owners=[1,2])}
        ctrl=fleet.Controller(cfg,self.path,self.rpc)
        ctrl.rollout(NEW)
        self.assertEqual(self.changes,[("switch",1)])
        for update in (dict(workers=[2]),dict(owners=[1]),dict(starter=False),dict(armed=True)):
            row=dict(self.rows[1],**update)
            with self.assertRaises(agent.Refused):
                fleet.healthy({1:row},GROUP,{1:NEW},1)

    def test_bootstrap_preserves_first_credential_and_checks_login_inventory(self):
        cfg=dict(starter=1,nodes={"1":"node1"},origin="https://assets.example.org",
                 routes={"1":["10.0.0.1","wss://one.example.org"]})
        fleet.initialize(cfg,self.folder)
        first=json.loads((self.folder/"node-1.json").read_text())
        self.assertFalse((self.folder/"login.json").exists())
        fleet.initialize(cfg,self.folder)
        cfg["group"]=GROUP
        cfg["proxySource"]=True
        fleet.prepare(cfg,self.folder)
        cfg["nodes"]["2"]="node2"
        cfg["routes"]["2"]=["10.0.0.2","wss://two.example.org"]
        fleet.prepare(cfg,self.folder)
        data=json.loads((self.folder/"login.json").read_text())
        self.assertIs(data["proxySource"],True)
        self.assertEqual(first["key"],data["nodes"][0]["key"])
        with self.assertRaises(ValueError):
            login.Broker(dict(data,starter=None))
        b=login.Broker(data)
        self.addCleanup(b.pool.shutdown)
        self.assertIsNone(b.enrollment("1","10.0.0.1",OLD))
        self.assertIsNone(b.enrollment("2","10.0.0.1",OLD))
        self.assertIsNone(b.enrollment("2","10.0.0.2","short"))
        self.assertNotEqual(b.enrollment("2","10.0.0.2",OLD),b.enrollment("2","10.0.0.2",NEW))

    def test_release_board_confirms_content_and_rolls_back(self):
        b=self.board()
        def apply(action):
            snap=b.snapshot()
            command="/".join([GROUP,snap["nonce"],action])
            self.assertTrue(b.command(command)["busy"])
            with self.assertRaises(agent.Refused):
                b.command(command)
            b.worker.join(timeout=5)
            self.assertFalse(b.worker.is_alive())
            b.refresh()
            return b.snapshot()
        s=apply("publish/v2")
        self.assertTrue(s["ready"])
        self.assertFalse(s["inbox"])
        self.assertEqual(s["current"],OLD)
        digest=s["versions"][0]["sha"]
        self.assertEqual(apply("rollout/v2")["current"],digest)
        self.assertEqual(apply("rollback/-")["current"],OLD)
        self.assertEqual(len(self.changes),8)

    def test_board_distinguishes_restored_and_incomplete_batches(self):
        b=self.board()
        def apply(op):
            b.command(GROUP+"/"+b.snapshot()["nonce"]+"/"+op)
            b.worker.join(timeout=5)
            b.refresh()
        apply("publish/v2")
        def fail(alias, q):
            if q["op"]=="switch" and q["id"]==3:
                raise agent.Refused("failed")
            return self.rpc(alias,q)
        b.rpc=fail
        apply("rollout/v2")
        self.assertEqual(b.snapshot()["current"],OLD)
        self.assertFalse(b.snapshot()["recover"])
        self.assertIn("已自动恢复", b.snapshot()["message"])

    def test_release_board_denies_wrong_group_pending_or_changed_file(self):
        b=self.board()
        nonce=b.snapshot()["nonce"]
        for group,args in [("f"*12,"publish/v2"),(GROUP,"publish/.."),(GROUP,"recover/-"),(GROUP,"rollout/v2")]:
            with self.assertRaises(agent.Refused):
                b.command(group+"/"+nonce+"/"+args)
        (b.inbox/"v2").write_bytes(b"\x7fELF\2\1"+bytes(12)+b">\0changed")
        b.command(GROUP+"/"+nonce+"/publish/v2")
        b.worker.join(timeout=5)
        b.refresh()
        self.assertFalse(b.snapshot()["versions"])
        self.assertFalse(self.changes)
        self.assertNotEqual(b.snapshot()["nonce"],nonce)

    def test_repeated_provisioning_keeps_per_machine_keys_private(self):
        c = dict(self.config,origin="https://assets.example.org",routes={
            str(i):[f"10.0.0.{i}",f"wss://host{i}.example.org"] for i in range(1,5)})
        fleet.prepare(c,self.folder)
        private=(self.folder/"login.json").read_text()
        cfg=json.loads(private)
        self.assertEqual(len({r["key"] for r in cfg["nodes"]}),4)
        fleet.prepare(c,self.folder)
        self.assertEqual((self.folder/"login.json").read_text(),private)
        data=(self.folder/"node-4.json").read_text()
        self.assertNotIn(cfg["secret"],data)
        self.assertNotIn(cfg["nodes"][0]["key"],data)
        cmd=f"{self.folder}/server --node 4 --voter 10.0.0.4:9100 --partitioned"
        with patch.object(agent,"ROOT",self.folder), patch.object(agent,"system",return_value=cmd):
            agent.install(json.loads(data),self.folder/"unit")
            agent.install(json.loads(data),self.folder/"unit")
            with self.assertRaises(agent.Refused):
                agent.install(dict(json.loads(data),key="e"*64),self.folder/"unit")
            self.assertTrue((self.folder/"entry.key").read_text().strip()==cfg["nodes"][-1]["key"])
            self.assertEqual((self.folder/"origin").read_text().strip(),c["origin"])
            self.assertEqual(len((self.folder/"unit/50-infinite-entry.conf").read_text().splitlines()),3)
        self.assertEqual((self.folder/"entry.key").stat().st_mode & 0o777,0o600)

    def test_second_outage_preserves_rollback_record_without_stopping_another_voter(self):
        self.ctrl.state["pending"] = {"group":GROUP,"nodes":self.config["nodes"],
                                     "old":OLD,"new":NEW,"tx":"d"*32,"touched":[2]}
        self.rows[2]["version"]=NEW
        self.rows[1]["ready"]=False
        with self.assertRaises(agent.Refused):
            self.ctrl.restore()
        self.assertEqual(self.changes,[])
        self.assertEqual(self.ctrl.state["pending"]["touched"],[2])

    def test_immutable_release_and_tamper(self):
        launch = self.folder/"build"
        launch.write_bytes(b"\x7fELF\2\1"+bytes(12)+b">\0demo")
        db={"versions":{}}
        prev=os.umask(0o077)
        try:
            version=fleet.publish(self.folder,"v1",launch,db)
        finally:
            os.umask(prev)
        for path in (self.folder/"releases",self.folder/"releases"/version):
            self.assertEqual(path.stat().st_mode & 0o777,0o755)
        file=self.folder/"releases"/version/"launch"
        self.assertEqual(file.read_bytes(),launch.read_bytes())
        file.write_bytes(launch.read_bytes()+b"changed")
        with self.assertRaises(agent.Refused):
            fleet.publish(self.folder,"v1",launch,db)
        with self.assertRaises(agent.Refused):
            fleet.publish(self.folder,"v1",file,db)
        with self.assertRaises(agent.Refused):
            fleet.publish(self.folder,"../escape",file,db)

    def test_never_stops_before_all_staged(self):
        def outage(alias,q):
            if q["op"]=="stage" and q["id"]==2:
                raise OSError("download failed")
            return self.rpc(alias,q)
        self.ctrl.rpc=outage
        with self.assertRaises(OSError):
            self.ctrl.rollout(NEW)
        self.assertEqual(self.changes,[])
        self.assertNotIn("pending",self.ctrl.state)

    def test_missing_workers_duplicate_owner_or_missing_control_block(self):
        for edit in [lambda r:r.pop(4),lambda r:r[3].update(owners=[1]),
                     lambda r:r[2].update(primary=0),lambda r:r[3].update(ready=False),
                     lambda r:r[2].update(group="000000000000"),lambda r:r[1].update(owners=[])]:
            rows=snapshot()
            edit(rows)
            with self.assertRaises(agent.Refused):
                fleet.healthy(rows,GROUP,dict.fromkeys(rows,OLD))

    def test_worker_first_primary_last_and_manual_rollback(self):
        self.ctrl.rollout(NEW)
        self.assertEqual(self.changes,[("switch",i) for i in (4,3,2,1)])
        self.ctrl.rollout(self.ctrl.state["previous"])
        self.assertEqual(self.ctrl.state["current"],OLD)
        self.assertEqual(self.ctrl.state["previous"],NEW)

    def test_lost_ack_and_interrupted_reverse_rollback(self):
        def ambiguous(alias,q):
            result=self.rpc(alias,q)
            if (q["op"],q["id"]) in (("switch",3),("restore",4)):
                raise OSError("lost reply")
            return result
        self.ctrl.rpc=ambiguous
        with self.assertRaises(OSError):
            self.ctrl.rollout(NEW)
        self.assertEqual(self.changes,[("switch",4),("switch",3),("restore",3),("restore",4)])
        self.assertEqual(json.loads(self.path.read_text())["pending"]["touched"],[4])
        ctrl=fleet.Controller(self.config,self.path,self.rpc)
        ctrl.restore()
        self.assertNotIn("pending",ctrl.state)
        self.assertTrue(all(r["version"]==OLD for r in self.rows.values()))

    def test_stop_not_confirmed_never_replaces_program(self):
        launch=self.folder/"server"
        launch.write_bytes(b"old")
        with patch.object(agent,"ROOT",self.folder), patch.object(agent,"digest",return_value=NEW), \
                patch.object(agent,"stop",side_effect=agent.Refused("not drained")):
            with self.assertRaises(agent.Refused):
                agent.activate({},NEW)
        self.assertEqual(launch.read_bytes(),b"old")

    def test_node_health_rejection_automatically_restores(self):
        request=dict(op="switch",id=1,group=GROUP,old=OLD,new=NEW,tx="a"*32)
        with patch.object(agent,"ROOT",self.folder),patch.object(agent,"status",return_value=self.rows[1]), \
                patch.object(agent,"installed",side_effect=[OLD,NEW]), \
                patch.object(agent,"digest",side_effect=[OLD,NEW]), \
                patch.object(agent,"activate",side_effect=[agent.Refused("unhealthy"),{}]) as activate:
            with self.assertRaises(agent.Refused):
                agent.dispatch(request)
            self.assertEqual([c.args[1] for c in activate.call_args_list],[NEW,OLD])


class BackupTest(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root=Path(tmp.name)
        public=self.root/"public"
        public.mkdir()
        config=self.root/"fleet.json"
        fleet.save(config,dict(public=str(public),nodes={"1":"game1"},group=GROUP,starter=1))
        self.v=vault.Vault(config)
        self.seq=5
        self.break_last=False
        self.calls=0

    def pull(self,op,body):
        value,index=body.split("/")
        n=int(index)
        if op=="archive-block":
            self.calls+=1
            return b"bad" if self.break_last and self.lane==1 else self.blocks[n]
        self.assertEqual(value,GROUP)
        self.lane=n
        prefix="IEB1 "+GROUP+" "+OLD+" 2 "+"a"*32
        seq=5 if n==0 else self.seq
        head=f"{prefix} {n} {'b'*32} {seq} 3 {NEW}\n".encode()
        data=head+bytes(vault.BLOCK*2)
        self.blocks=[data[i:i+vault.BLOCK] for i in range(0,len(data),vault.BLOCK)]
        return (f"{prefix} {n} {seq} {len(data)} {vault.digest(data)}\n"+
                "\n".join(map(vault.digest,self.blocks))).encode()

    def capture(self):
        return self.v.capture(self.pull,pause=lambda delay:None)

    def test_incremental_resume_and_no_partial_publication(self):
        first=self.capture()
        self.assertLess(self.calls,6)
        self.assertEqual(self.capture()["sent"],0)
        self.assertEqual(len(self.v.generations()),1)
        self.seq+=1
        self.break_last=True
        with self.assertRaises(agent.Refused):
            self.capture()
        self.assertEqual(self.v.generations()[0]["lanes"],first["lanes"])
        self.break_last=False
        self.assertEqual(self.capture()["sent"],vault.BLOCK)
        self.seq=4
        with self.assertRaises(agent.Refused):
            self.capture()
        self.assertEqual(len(self.v.generations()),2)

    def test_restore_preflights_corruption_and_never_overwrites(self):
        item=self.capture()
        out=self.root/"recover"
        self.v.export(out)
        self.assertEqual(len((out/"index").read_text().splitlines()),3)
        for path in [out,self.root/"public"/"export"]:
            with self.assertRaises(agent.Refused):
                self.v.export(path)
        (self.v.blocks/item["lanes"][-1]["blocks"][-1]).write_bytes(b"broken")
        with self.assertRaises(agent.Refused):
            self.v.export(self.root/"new")
        self.assertFalse((self.root/"new").exists())
        self.assertGreater(self.capture()["sent"],0)
        self.v.export(self.root/"new")


class LoginTest(unittest.TestCase):
    def setUp(self):
        self.cfg={"secret":"f"*64,"nodes":[
            dict(id=i,ip=f"10.0.0.{i}",key=str(i)*64,wss=f"wss://game{i}.example.org")
            for i in (1,2,3)]}
        self.b=login.Broker(self.cfg)
        self.addCleanup(self.b.pool.shutdown)
        self.token=login.issue(self.b.secret,77,2)

    def test_ticket_limit_uses_verified_account_across_slots_and_keeps_probes_separate(self):
        calls=[]
        node=self.b.nodes[0]
        self.b.route=lambda slot:(node,dict(epoch="3",maintenance=False))
        def request(slot,account,path):
            calls.append((slot,account))
            return 200,{},dict(mapEpoch="3",token="one")
        node.request=request
        grant=lambda account,slot:self.b.handle(login.issue(self.b.secret,account,slot),login.SESSION)
        with patch.object(login.time,"monotonic",return_value=1) as clock:
            for _ in range(8):
                self.assertEqual(self.b.handle(self.token+"!",login.SESSION)[0],401)
            for i in range(4):
                self.assertEqual(grant(77,i+1)[0],200)
            self.assertEqual(grant(77,5),(429,{"Retry-After":"4","X-Reconnect-Ms":"4000"},{}))
            self.assertEqual(len(calls),4)
            self.assertEqual(self.b.handle(self.token,login.PROBE)[0],200)
            self.assertEqual(grant(88,2)[0],200)
            self.assertEqual(self.b.summary()["limited"][login.SESSION],1)
            clock.return_value=5
            self.assertEqual(grant(77,5)[0],200)
            self.assertEqual(set(self.b.budgets[login.SESSION].counts),{77})

    def test_concurrent_duplicates_and_errors_release_the_account(self):
        entered,release=threading.Event(),threading.Event()
        other=login.issue(self.b.secret,78,2)
        def request(slot,account,path):
            if account==77:
                entered.set()
                self.assertTrue(release.wait(5))
                raise OSError("node unavailable")
            return login.FAIL
        node=self.b.nodes[0]
        node.request=request
        self.b.route=lambda slot:(node,dict(epoch="3",maintenance=False))
        first=self.b.pool.submit(self.b.handle,self.token,login.SESSION)
        try:
            self.assertTrue(entered.wait(5))
            self.assertEqual(self.b.handle(self.token,login.SESSION)[0],429)
            self.assertEqual(self.b.handle(other,login.SESSION),login.FAIL)
        finally:
            release.set()
        with self.assertRaises(OSError):
            first.result(5)
        node.request=lambda *args:login.FAIL
        self.assertEqual(self.b.handle(self.token,login.SESSION),login.FAIL)

    def test_bounded_history_and_overload_recover_without_retries_extending_the_window(self):
        budget=login.RequestBudget(2,1)
        with patch.object(login.time,"monotonic",return_value=0) as clock:
            for i in range(10):
                clock.return_value=i
                def check():
                    self.assertEqual(budget.run(999,lambda:login.FAIL)[0],429)
                    return login.FAIL
                self.assertEqual(budget.run(i*2,check),login.FAIL)
                self.assertEqual(budget.run(i*2+1,lambda:login.FAIL),login.FAIL)
                self.assertEqual(budget.run(999,lambda:login.FAIL)[0],429)
                self.assertLessEqual(len(budget.recent),8)
                self.assertNotIn(999,budget.counts)
            self.assertEqual((budget.busy,len(budget.active),budget.rejected),(0,0,20))

    def test_public_choice_limit_preserves_internal_placement_and_game_entry(self):
        self.b.budgets[login.CHOICES]=login.RequestBudget(1,1)
        self.b.route=lambda slot:(self.b.nodes[0],dict(epoch="3",maintenance=False))
        self.b.nodes[0].request=lambda *a:(200,{},dict(mapEpoch="3",token="one"))
        pick=login.issue_choices(self.b.secret,[2])
        with patch.object(login.time,"monotonic",return_value=0):
            self.assertEqual(self.b.handle(self.token,login.CHOICES)[0],401)
            self.assertEqual(self.b.handle(pick,login.CHOICES)[0],200)
            self.assertEqual(self.b.handle(pick,login.CHOICES)[0],429)
            self.assertEqual(self.b.select_slot([2]),2)
            self.assertEqual(self.b.handle(self.token,login.SESSION)[0],200)

    def test_login_http_returns_no_store_and_retry_hints_without_a_ticket(self):
        self.b.route=lambda slot:(self.b.nodes[0],dict(epoch="3",maintenance=False))
        self.b.nodes[0].request=lambda *args:(200,{},dict(mapEpoch="3",token="one"))
        with login.Server(self.b,0) as server:
            thread=threading.Thread(target=server.serve_forever,args=(0.02,))
            thread.start()
            def get(headers):
                conn=login.http.client.HTTPConnection(*server.server_address,timeout=3)
                try:
                    conn.request("GET",login.SESSION,headers=headers)
                    result=conn.getresponse()
                    return result.status,result.headers,json.loads(result.read())
                finally:
                    conn.close()
            try:
                # The same verified account shares its allowance across
                # cookie and bearer credentials and arbitrary forwarding headers.
                for _ in range(4):
                    self.assertEqual(get({"Cookie":login.COOKIE+"="+self.token})[0],200)
                status,headers,data=get({"Authorization":"Bearer "+self.token,
                                         "X-Forwarded-For":"192.0.2.1"})
                self.assertEqual((status,data),(429,{}))
                self.assertEqual(headers["Cache-Control"],"no-store")
                self.assertEqual(headers["Retry-After"],"4")
                self.assertEqual(headers["X-Reconnect-Ms"],"4000")
                self.assertEqual(get({"Authorization":"Bearer "+login.issue(self.b.secret,78,2)})[0],200)
            finally:
                server.shutdown()
                thread.join()

    def test_proxy_identity_is_opt_in_strict_and_normalized(self):
        with self.assertRaises(ValueError):
            login.Broker(dict(self.cfg,proxySource="true"))
        headers=Message()
        headers["X-Forwarded-For"]="192.0.2.1"
        def request():
            return self.b.sources.request(headers,self.b.secret,"bad",self.b.handle,login.SESSION)[0]
        self.assertEqual(request(),401)
        self.assertFalse(self.b.sources.watching)
        self.b.sources=login.SourceProtection(True)
        self.assertEqual(request(),400)
        def get(address):
            del headers["X-Infinite-Source"]
            headers["X-Infinite-Source"]=address
            return self.b.sources.source(headers)
        for value in ("","example.org","192.0.2.1, 192.0.2.2","fe80::1%1","[::1]"):
            self.assertIsNone(get(value))
        self.assertEqual(get("192.0.2.1"),get("::ffff:192.0.2.1"))
        self.assertEqual(get("2001:db8::1"),get("2001:db8::2"))
        self.assertNotEqual(get("2001:db8::1"),get("2001:db8:1::1"))
        headers["X-Infinite-Source"]="192.0.2.1"
        self.assertEqual(request(),400)

    def test_proxy_pause_is_temporary_local_and_not_triggered_by_expiry_or_a_burst(self):
        self.b.sources=login.SourceProtection(True)
        self.b.sources.CAPACITY=1
        headers=Message()
        headers["X-Infinite-Source"]="192.0.2.1"
        def ask(token,path=login.SESSION):
            return self.b.sources.request(headers,self.b.secret,token,self.b.handle,path)
        expired=login.sign(self.b.secret,"IEPLAY1.1.77.2")
        with patch.object(login.time,"monotonic",return_value=10) as clock:
            for i in range(12):
                clock.return_value=10+i
                for token in ("",expired,login.issue_choices(self.b.secret,[1,2])):
                    self.assertEqual(ask(token)[0],401)
            self.assertFalse(self.b.sources.watching)
            for _ in range(10):
                self.assertEqual(ask("invalid")[0],401)
            clock.return_value=23
            self.assertEqual(ask("invalid",login.CHOICES)[0],401)
            self.assertEqual(ask(self.token),(429,{"Retry-After":"60","X-Reconnect-Ms":"60000"},{}))
            headers.replace_header("X-Infinite-Source","192.0.2.2")
            self.assertEqual(ask("invalid")[0],401)
            headers.replace_header("X-Infinite-Source","::ffff:192.0.2.1")
            clock.return_value=82.7
            self.assertEqual(ask(self.token,login.PROBE)[1]["Retry-After"],"1")
            self.assertEqual(self.b.summary()["sources"],dict(enabled=True,active=1,bans=1,denied=2,untracked=1))
            clock.return_value=83
            self.assertEqual(ask("invalid")[0],401)
            self.assertEqual(self.b.summary()["sources"]["active"],0)

    def test_public_http_routes_share_proxy_pause_but_local_monitor_stays_available(self):
        self.b.sources=login.SourceProtection(True)
        # Timing is covered above. Avoid sleeping or changing the clock used
        # by the HTTP server and its worker threads.
        self.b.sources.MIN_SPAN=0
        with login.Server(self.b,0) as server:
            thread=threading.Thread(target=server.serve_forever,args=(0.02,))
            thread.start()
            def request(path,ip=None,token="invalid"):
                headers={"Authorization":"Bearer "+token}
                if ip:
                    headers["X-Infinite-Source"]=ip
                body=None
                if path==login.QUALITY:
                    headers["Content-Type"]="application/json"
                    body="{}"
                conn=login.http.client.HTTPConnection(*server.server_address,timeout=3)
                try:
                    conn.request("POST" if body else "GET",path,body,headers)
                    result=conn.getresponse()
                    return result.status,result.headers,json.loads(result.read())
                finally:
                    conn.close()
            try:
                self.assertEqual(request(login.SESSION)[0],400)
                ip="192.0.2.1"
                for path in (login.QUALITY,login.SESSION,login.PROBE,login.CHOICES)*2:
                    self.assertEqual(request(path,ip)[0],401)
                for path in (login.QUALITY,login.SESSION):
                    status,headers,body=request(path,ip,self.token)
                    self.assertEqual((status,body,headers["Cache-Control"]),(429,{},"no-store"))
                    self.assertEqual(int(headers["Retry-After"])*1000,int(headers["X-Reconnect-Ms"]))
                self.assertEqual(request(login.SESSION,"192.0.2.2")[0],401)
                status,_,body=request("/internal/quality")
                self.assertEqual((status,body["sources"]["active"],body["sources"]["denied"]),(200,1,2))
                self.assertNotIn(ip,json.dumps(body))
            finally:
                server.shutdown()
                thread.join()

    def test_portal_filters_login_counters_and_clears_stale_data_without_probes(self):
        data=self.b.summary()
        data["sources"].update(address="private",bans=3)
        data["limited"].update(secret="private")
        data["limited"][login.SESSION]=5
        filtered=dict(enabled=False,active=0,bans=3,denied=0,untracked=0,sessions=5,maintenance=0,choices=0)
        self.assertEqual(web.login_counts(data),filtered)
        self.assertIsNone(web.login_counts({"quality":{}}))
        for v in (-1,True,2**53,"private"):
            self.assertIsNone(web.login_counts(dict(data,sources=dict(data["sources"],active=v))))
        board=web.Board.__new__(web.Board)
        board.config={"group":GROUP}
        board.lock=threading.RLock()
        board.data={}
        def poll(status,group):
            with patch.object(web.http.client,"HTTPConnection") as conn, patch.object(web.time,"sleep",side_effect=StopIteration):
                reply=conn.return_value.getresponse.return_value
                reply.status=status
                reply.read.return_value=json.dumps(dict(data,group=group))
                with self.assertRaises(StopIteration):
                    board.quality()
                return board.data["loginLimits"]
        self.assertEqual(poll(200,GROUP),filtered)
        self.assertIsNone(poll(503,GROUP))
        self.assertIsNone(poll(200,"other"))

    def test_adding_a_worker_preserves_admission_history(self):
        from types import SimpleNamespace
        cfg=dict(self.cfg,starter=1,group=GROUP)
        broker=login.Broker(cfg)
        self.addCleanup(broker.pool.shutdown)
        server=SimpleNamespace(broker=broker)
        budget=broker.budgets[login.SESSION]
        cfg["nodes"].append(dict(id=4,ip="10.0.0.4",key="4"*64,wss="wss://game4.example.org"))
        source=SimpleNamespace(read_text=lambda:json.dumps(cfg))
        with patch.object(login.time,"monotonic",return_value=10):
            for _ in range(4):
                budget.run(77,lambda:login.FAIL)
            with patch.object(login.time,"sleep",side_effect=[None,StopIteration]):
                with self.assertRaises(StopIteration):
                    login.reload_starter(server,source)
            self.addCleanup(server.broker.pool.shutdown)
            self.assertEqual(len(server.broker.nodes),4)
            self.assertIs(server.broker.budgets[login.SESSION],budget)
            self.assertIs(server.broker.sources,broker.sources)
            server.broker.route=lambda slot:self.fail("quota reset during reload")
            self.assertEqual(server.broker.handle(self.token,login.SESSION)[0],429)

    def test_public_login_cannot_select_account_or_other_slot(self):
        for invalid in ("",self.token+"!",self.token.replace(".77.",".88."),
                        self.token.replace(".2.",".1."),login.issue(bytes(32),77,2)):
            self.assertEqual(self.b.handle(invalid,login.SESSION)[0],401)
        with patch.object(login.time,"time",return_value=login.time.time()+330):
            self.assertEqual(self.b.handle(self.token,login.SESSION)[0],401)
        self.assertEqual(self.b.handle(self.token,"/api/0/state")[0],404)
        self.assertEqual(self.b.cache,{})

    def test_stale_routes_fork_and_queue_fail_closed(self):
        state={"epoch":"9","maintenance":False}
        for node in self.b.nodes:
            node.request=lambda *args:(200,{},state)
        self.assertEqual(self.b.handle(self.token,login.SESSION)[0],503)
        self.b.cache.clear()
        for node in self.b.nodes[1:]:
            node.request=lambda *args:login.FAIL
        self.assertEqual(self.b.handle(self.token,login.PROBE)[2],state)
        first=self.b.nodes[0]
        first.request=lambda *args:(200,{},{"mapEpoch":"10"})
        self.assertEqual(self.b.handle(self.token,login.SESSION)[0],503)
        queue=(429,{"X-Reconnect-Ms":"4500"},{})
        first.request=lambda *args:queue
        self.assertEqual(self.b.handle(self.token,login.SESSION),queue)
        state["maintenance"]=True
        self.assertEqual(self.b.handle(self.token,login.SESSION)[1]["X-World-Maintenance"],"1")

    def test_recommendations_never_authorize_world_entry(self):
        self.cfg["probe"]=True
        self.cfg["nodes"][0]["alternates"]=["wss://alt.example.org"]
        b=login.Broker(self.cfg)
        self.addCleanup(b.pool.shutdown)
        state={"epoch":"3","maintenance":False,"used":94,"compute":61,"pressure":True}
        b.route=lambda slot:(b.nodes[0],dict(state,closed=slot==1,maintenance=slot==3))
        b.nodes[0].request=lambda *a:(200,{},dict(mapEpoch="3",token="one"))
        permit=login.issue_choices(b.secret,[1,2,3])
        self.assertEqual(b.handle(permit,login.SESSION)[0],401)
        self.assertEqual(b.handle(self.token,login.CHOICES)[0],401)
        self.assertEqual(b.handle(permit+"1",login.CHOICES)[0],401)
        rows=b.handle(permit,login.CHOICES)[2]["choices"]
        self.assertEqual([r["slot"] for r in rows],[2])
        self.assertNotIn("token",rows[0])
        self.assertEqual(rows[0]["used"],94)
        self.assertEqual(b.handle(self.token,login.SESSION)[2]["entryPaths"],rows[0]["paths"])
        self.assertNotIn("compute",b.handle(self.token,login.PROBE)[2])
        with patch.object(login.time,"time",return_value=login.time.time()+95):
            self.assertEqual(b.handle(permit,login.CHOICES)[0],401)
        self.cfg["nodes"][0]["alternates"]=["wss://GAME2.example.org:443"]
        with self.assertRaises(ValueError):
            login.Broker(self.cfg)

    def test_new_roles_rotate_machines_then_slots_and_bound_accounts_stay_put(self):
        b=self.b
        self.assertGreaterEqual(len(b.nodes),2)
        slots=[1,2,3,4]
        status={i:dict(maintenance=False,closed=False,epoch="3",used=20,compute=40) for i in slots}
        b.route=lambda slot:(b.nodes[int(slot==4)],status[slot])
        self.assertEqual([b.select_slot(slots) for _ in range(6)],[1,4,2,4,3,4])
        status[4]["slow"]=True
        self.assertNotIn(4,[b.select_slot(slots) for _ in range(4)])
        for i in slots[:3]:
            status[i]["closed"]=True
        self.assertEqual(b.select_slot(slots),4)
        status[4]["maintenance"]=True
        self.assertIsNone(b.select_slot(slots))
        seen=[]
        def grant(slot,account,path):
            seen.append((slot,account,path))
            return 429,{"X-Reconnect-Ms":"3000"},{}
        b.nodes[0].request=grant
        self.assertEqual(b.handle(self.token,login.SESSION)[0],429)
        self.assertEqual(seen,[(2,77,login.SESSION)])
        self.assertEqual(b.select_slot([2]),None)
        status[2]["closed"]=False
        self.assertEqual(b.select_slot([2]),2)

    def test_udp_requires_config_and_a_pin_from_the_current_issuer(self):
        from unittest.mock import MagicMock
        pin=login.base64.b64encode(bytes(range(32))).decode()
        url="https://game1.example.org:8443/wt"
        row=dict(self.cfg["nodes"][0], webtransport={"2":url})
        data=dict(mapId=2, channelId=1, mapEpoch="7", nodeId=1, token="one",
                  wt="https://private.example.org/wt", wtCertHashSha256=pin)
        response=MagicMock(status=200)
        response.getheader.return_value=""
        with patch.object(login.http.client,"HTTPConnection") as connection:
            connection.return_value.getresponse.return_value=response
            response.read.return_value=json.dumps(data)
            self.assertNotIn("wt",self.b.nodes[0].request(2,100,login.SESSION)[2])
            node=login.Node(row)
            result=node.request(2,100,login.SESSION)[2]
            self.assertEqual((result["wt"],result["wtCertHashSha256"]),(url,pin))
            response.read.return_value=json.dumps(dict(data,wtCertHashSha256="broken"))
            self.assertNotIn("wt",node.request(2,100,login.SESSION)[2])

    def test_quality_expires_and_cannot_steer_other_clients(self):
        self.b.probe=True
        self.b.cache[2]=(login.time.monotonic()+2,(self.b.nodes[0],{}))
        sample=dict(node=1,ms=50,jitter=6,miss=1)
        report=self.b.report
        self.assertEqual(report("",sample)[0],401)
        self.assertEqual(report(self.token,dict(sample,ms=True))[0],400)
        self.assertEqual(report(self.token,dict(sample,node=3))[0],409)
        self.assertEqual(report(self.token,sample)[0],200)
        self.assertEqual(report(self.token,sample)[0],429)
        self.assertEqual(self.b.summary()["quality"],{"1":dict(count=1,ms=50,jitter=6,miss=33)})
        with patch.object(login.time,"monotonic",return_value=login.time.monotonic()+121):
            self.assertEqual(self.b.summary()["quality"],{})

    def test_distinct_keys_and_private_targets(self):
        for changes in [dict(ip="8.8.8.8"),dict(key=self.cfg["secret"]),dict(wss="ws://example.org")]:
            cfg=copy.deepcopy(self.cfg)
            cfg["nodes"][0].update(changes)
            with self.assertRaises(ValueError):
                login.Broker(cfg)


if __name__ == "__main__":
    unittest.main()
