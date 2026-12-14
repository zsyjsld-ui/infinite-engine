"""Linux, no privileges or network required. Synthetic releases and node state."""
import copy
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import agent
import fleet
import login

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
        version=fleet.publish(self.folder,"v1",launch,db)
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


class LoginTest(unittest.TestCase):
    def setUp(self):
        self.cfg={"secret":"f"*64,"nodes":[
            dict(id=i,ip=f"10.0.0.{i}",key=str(i)*64,wss=f"wss://game{i}.example.org")
            for i in (1,2,3)]}
        self.b=login.Broker(self.cfg)
        self.addCleanup(self.b.pool.shutdown)
        self.token=login.issue(self.b.secret,77,2)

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

    def test_distinct_keys_and_private_targets(self):
        for changes in [dict(ip="8.8.8.8"),dict(key=self.cfg["secret"]),dict(wss="ws://example.org")]:
            cfg=copy.deepcopy(self.cfg)
            cfg["nodes"][0].update(changes)
            with self.assertRaises(ValueError):
                login.Broker(cfg)


if __name__ == "__main__":
    unittest.main()
