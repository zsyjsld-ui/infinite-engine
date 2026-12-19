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

import acceptance
import delivery
import exchange
import capacity
import browser
import preview
import preview_site
import agent
import fleet
import login
import rehearsal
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


class PeerSelectionTest(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        ctrl=delivery.Control(Path(tmp.name),dict(group=GROUP))
        self.secret="39"*32
        self.ex=exchange.Exchange(dict(secret=self.secret,group=GROUP),ctrl.path)
        self.sessions={}
        self.now=exchange.time.monotonic()

    def poll(self,account,capacity=0,results=None,prefer=False,stripes=False,supply="",kbps=0,**options):
        token=login.issue(login.key(self.secret),account,1)
        data=dict(version=OLD,session=self.sessions.get(account,""),join=True,share=capacity>0,
                  quality=dict(budget=capacity,results=results or []))
        data.update(options)
        self.now+=.4
        with patch.object(exchange.time,"monotonic",return_value=self.now):
            code,_,reply=self.ex.handle(token,data,prefer_offer=prefer,stripes=stripes,supply=supply,origin_kbps=kbps)
        self.assertEqual(code,200)
        self.assertEqual(reply["selection"],1)
        self.sessions[account]=reply["session"]
        return reply["peers"]

    def seeds(self):
        for i,speed in enumerate([512,1024,3072,2048],1):
            self.poll(i,speed)

    def test_capacity_then_receiver_specific_failure_cooldown_preserves_good_links(self):
        self.seeds()
        first=self.poll(5)
        self.assertEqual([p["kbps"] for p in first],[3072,2048])
        bad,good=[p["pair"] for p in first]
        next_peers=self.poll(5,results=[[bad,"fail",0],[good,"ok",1820]])
        self.assertEqual(next_peers[0]["pair"],good)
        self.assertEqual(next_peers[1]["kbps"],1024)
        self.assertEqual(self.poll(6)[0]["kbps"],3072)
        self.assertNotIn(self.sessions[3],json.dumps(next_peers))
        self.assertNotIn("history",json.dumps(next_peers))
        self.assertEqual(self.poll(5,results=[[bad,"ok",8192]]),next_peers)

    def test_offer_direction_does_not_change_consent_or_drop_a_receiver(self):
        self.poll(1,2048,prefer=True)
        remote=self.poll(2)[0]
        self.assertFalse(remote["dial"])
        self.assertTrue(remote["serves"])
        local=self.poll(1,2048,prefer=True)[0]
        self.assertTrue(local["dial"])
        self.assertFalse(local["serves"])
        self.assertEqual(local["pair"],remote["pair"])
        # Neither a changed hint nor a receiver staying read-only changes roles.
        self.assertEqual(self.poll(2,prefer=True),[remote])
        self.assertEqual(self.poll(1,2048),[local])
        self.assertEqual(self.poll(1),[])
        self.assertEqual(self.poll(2),[])

    def test_reverse_dial_respects_voluntary_exit_then_allows_recovery(self):
        self.poll(1,2048)
        pair=self.poll(2,2048)[0]["pair"]
        self.assertEqual(self.poll(2,2048,results=[[pair,"drop",0]]),[])
        self.assertEqual(self.poll(1,2048),[])
        self.now+=9
        self.assertEqual(self.poll(2,2048),[])
        self.assertNotEqual(self.poll(1,2048)[0]["pair"],pair)

    def test_recent_measured_rate_and_slot_load_influence_reselection(self):
        self.seeds()
        peers=self.poll(5)
        self.poll(5,results=[[peers[0]["pair"],"ok",200]])
        self.poll(5,join=False)
        self.assertEqual([p["kbps"] for p in self.poll(5)],[2048,1024])
        # The same link is unproven for an unrelated player.
        self.assertEqual(self.poll(6)[0]["kbps"],3072)
        self.poll(3,0)
        self.assertNotIn(3072,[p["kbps"] for p in self.poll(6)])

    def test_cold_scheduling_requires_two_capable_volunteers(self):
        self.poll(1,2048,stripes=True)
        self.assertNotIn("stripe",self.poll(2,2048)[0])
        self.assertNotIn("stripe",self.poll(1,2048,stripes=True)[0])
        remote=self.poll(2,2048,stripes=True)[0]
        local=self.poll(1,2048,stripes=True)[0]
        self.assertEqual(remote["pair"],local["pair"])
        self.assertEqual(remote["stripe"]^local["stripe"],1)
        self.assertTrue(0<=remote["stripe"]<2**25)
        self.assertNotIn("stripe",self.poll(2,512,stripes=True)[0])
        self.assertNotIn("stripe",self.poll(1,2048,stripes=True)[0])
        self.assertNotIn("stripe",self.poll(3,stripes=True)[0])

    def test_mixed_crowd_is_fair_and_late_joiners_do_not_displace_a_pair(self):
        self.assertFalse(self.poll(1,2048,supply="pack",stripes=True))
        self.assertFalse(self.poll(2,2048,supply="auto",stripes=True))
        pair=self.poll(3,2048,supply="auto",stripes=True)[0]
        self.assertIn("stripe",pair)
        primary=self.poll(4,supply="auto")
        self.assertEqual(len(primary),1)
        self.assertEqual(self.poll(1,2048,supply="pack")[0]["pair"],primary[0]["pair"])
        second=self.poll(5,supply="auto")
        self.assertEqual(len(second),1)
        self.assertNotEqual(second[0]["pair"],primary[0]["pair"])
        self.assertFalse(self.poll(6,2048,supply="auto",stripes=True))
        self.now+=2
        extra=self.poll(6,2048,supply="auto",stripes=True)
        self.assertEqual(len(extra),1)
        self.assertNotIn("stripe",extra[0])
        self.assertEqual(self.poll(3,2048,supply="auto",stripes=True)[0],pair)
        self.assertTrue(all(len(u["links"])<=2 for u in self.ex.users.values()))
        self.assertNotIn("pack",json.dumps(primary))
        self.assertEqual(self.poll(1,0,supply="auto",join=False),[])

    def test_invalid_first_report_does_not_block_later_joins(self):
        with self.assertRaises(agent.Refused):
            self.poll(1,report="broken")
        self.assertEqual(self.poll(2,2048,supply="auto"),[])
        self.assertEqual(len(self.poll(3,2048,supply="auto")),1)

    def test_receipts_need_distinct_recent_accounts_and_verified_volume(self):
        report=[0,524288,0]
        def recent():
            with patch.object(exchange.time,"monotonic",return_value=self.now):
                return self.ex.summary()["recent"]
        for i,k in enumerate([1,190,200,220],1):
            self.poll(i,report=report,kbps=k)
        self.sessions.pop(3)
        self.poll(3,report=report,kbps=210)
        self.poll(5,report=[0,10,0],kbps=400)
        self.poll(6,report=report,kbps=100001)
        self.poll(7,report=report,kbps=120,join=False)
        self.assertNotIn("originMedian",recent())
        self.poll(5,report=report,kbps=100000)
        self.assertEqual((recent()["originPlayers"],recent()["originMedian"]),(5,210))
        self.poll(5,join=False)
        self.assertNotIn("originMedian",recent())
        self.poll(5,report=report,kbps=440)
        self.now+=16
        self.assertNotIn("originMedian",recent())

    def test_small_frames_require_per_peer_opt_in(self):
        self.poll(1,2048, slices=True)
        self.poll(2,2048)
        peers=self.poll(3)
        self.assertEqual(sorted(p["slices"] for p in peers),[False,True])
        self.poll(1,2048)
        self.assertFalse(any(p["slices"] for p in self.poll(3)))
        with self.assertRaises(agent.Refused):
            self.poll(4,2048,slices=1)

    def test_progress_requires_two_sliced_peers_and_expires_on_downgrade(self):
        self.poll(1,2048,slices=True,receipts=True)
        self.poll(2,2048,slices=True)
        peers=self.poll(3,slices=True,receipts=True)
        self.assertEqual(sorted(p["receipts"] for p in peers),[False,True])
        self.assertFalse(any(p["receipts"] for p in self.poll(3,slices=True)))
        for options in (dict(receipts=True),dict(slices=True,receipts=1)):
            with self.assertRaises(agent.Refused):
                self.poll(4,2048,**options)

    def test_legacy_peers_and_quality_validation_are_bounded(self):
        self.poll(1,1,quality=None)
        self.assertEqual(self.poll(2)[0]["kbps"],2048)
        p="1"*24
        for data in (dict(budget=True,results=[]),dict(budget=8193,results=[]),dict(budget=10,results=[
            [p,"ok",1],[p,"drop",0]]),dict(budget=100,results=[[p,"fail",30]]),
            dict(budget=1,results=[["bad","ready",0]]),dict(budget=1,results=[],account=7)):
            with self.assertRaises(agent.Refused):
                self.poll(2,quality=data)

    def test_unrelated_pair_cannot_disconnect_or_rank_another_account(self):
        self.seeds()
        victim=self.poll(5)
        self.poll(6,results=[[victim[0]["pair"],"fail",0]])
        self.assertEqual(self.poll(5),victim)
        self.assertFalse(self.ex.users[self.sessions[6]]["history"])


class AutoDeliveryTest(unittest.TestCase):
    def setUp(self):
        folder=tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder=Path(folder.name)
        self.config=dict(group=GROUP)
        clock=patch.object(delivery,"time")
        self.clock=clock.start()
        self.addCleanup(clock.stop)
        self.now=1000
        self.clock.time.return_value=self.clock.monotonic.return_value=self.now
        self.control=delivery.Control(self.folder,self.config)
        self.total=0
        self.blocks=0
        self.recent=dict(peerBytes=2**21,sourceBytes=2**20,uploaders=2,receivers=2,samples=5,players=3,p95=900)

    def tick(self,count=1,*,active=2,target=4400,used=4000,other=0,missing=False,gap=3,**recent):
        c=self.control
        for _ in range(count):
            self.now+=gap
            self.clock.time.return_value=self.clock.monotonic.return_value=self.now
            rev,rate,_=delivery.settings(c.path,GROUP)
            self.blocks+=used*125*gap
            self.total+=(used+other)*125*gap
            row=dict(group=GROUP,revision=rev,floor=rate,active=active,anonymous=0,target=target,
                     bytes=self.blocks,totalBytes=self.total,ceiling=4400,reductions=0)
            metrics=dict(self.recent,**recent)
            x=dict(metrics,group=GROUP,revision=rev,recent=metrics)
            with patch.object(delivery,"sample",side_effect=[row,None if missing else x]):
                c.refresh()
        return c.view()

    def test_crowd_telemetry_is_bounded_and_visible(self):
        self.assertEqual(self.tick(2,active=100)["active"],100)
        self.assertEqual(self.tick(active=256)["active"],256)
        self.assertFalse(self.tick(active=257)["online"])

    def test_receipts_can_release_only_automatic_limits(self):
        self.assertEqual(self.tick(4)["floor"],1536)
        self.assertNotIn("originMedian",self.tick(originPlayers=4,originMedian=20))
        self.assertNotIn("originMedian",self.tick(originPlayers=5,originMedian=True))
        slow=dict(originPlayers=5,originMedian=190)
        d=self.tick(**slow)
        self.assertTrue(d["slowReceipts"])
        self.assertEqual(d["floor"],0)
        self.assertIn("回源较慢",d["reason"])
        self.control.apply("1024")
        d=self.tick(5,**slow)
        self.assertEqual(d["floor"],1024)
        self.assertTrue(d["slowReceipts"])
        self.assertFalse(self.tick(active=20,**slow)["slowReceipts"])
        self.assertFalse(self.tick(originPlayers=5,originMedian=800)["slowReceipts"])
        self.assertNotIn("slowReceipts",self.tick(missing=True))

    def test_auto_sustained_pressure_recovery_and_cooldown(self):
        self.assertTrue(self.tick()["auto"])
        self.assertEqual(self.tick(2)["floor"],0)
        self.assertEqual(self.tick(1,used=900)["floor"],0)
        self.assertFalse(self.tick(3)["applied"])
        self.assertEqual(self.tick()["floor"],1536)
        self.assertEqual(self.tick(4,used=1200)["floor"],1536)
        self.assertEqual(self.tick(1,used=1200)["floor"],0)
        self.assertEqual(self.tick(9)["floor"],0)
        self.assertEqual(self.tick(3)["floor"],1536)

    def test_auto_uses_shared_traffic_backoff_and_wait_times(self):
        self.tick()
        d=self.tick(3,used=2000,other=2000)
        self.assertEqual((d["floor"],d["used"],d["total"]),(768,2000,4000))
        self.assertEqual(self.tick(3,target=3000,used=2100)["floor"],1024)
        self.assertEqual(self.tick(3,p95=2900)["floor"],2048)
        self.assertEqual(self.tick(p95=4100,players=1)["floor"],2048)
        d=self.tick(p95=4100)
        self.assertEqual(d["floor"],0)
        self.assertIn("切图",d["reason"])

    def test_no_auto_cap_from_weak_peer_reports_or_spare_bandwidth(self):
        for changes in (dict(uploaders=1),dict(receivers=1),dict(peerBytes=300),dict(sourceBytes=2**26),
                        dict(used=1500),dict(active=1),dict(missing=True)):
            self.assertEqual(self.tick(5,**changes)["floor"],0)
        self.assertEqual(self.tick(3)["floor"],1536)
        self.assertEqual(self.tick(missing=True)["floor"],0)

    def test_fluctuating_reader_counts_use_median_and_manual_same_rate_wins(self):
        self.tick()
        self.assertEqual(self.tick(active=2)["floor"],0)
        self.assertEqual(self.tick(active=4)["floor"],0)
        self.assertEqual(self.tick(active=3)["floor"],1024)
        self.control.apply("1024")
        d=self.tick(15,active=0,used=0,missing=True)
        self.assertFalse(d["auto"])
        self.assertEqual(d["liveFloor"],1024)

    def test_self_throttling_does_not_alternate_between_auto_modes(self):
        self.assertEqual(self.tick(4,active=4,target=2800,used=2550)["floor"],512)
        self.assertEqual(self.tick(20,active=4,target=2800,used=2030)["floor"],512)
        self.assertEqual(self.tick(3,active=4,used=2030)["floor"],768)
        self.assertEqual(self.tick(20,active=4,used=3050)["floor"],768)
        self.assertEqual(self.tick(5,active=1,used=760)["floor"],0)

    def test_auto_cap_renewal_expiry_and_counter_restart(self):
        d=self.tick(4)
        c=self.control
        first=c.until
        renewed=self.tick(10)
        self.assertGreater(c.until,first)
        self.assertEqual(d["revision"],renewed["revision"])
        self.assertTrue(renewed["applied"])
        self.clock.time.return_value=c.until
        self.assertEqual(delivery.settings(c.path,GROUP)[1],0)
        self.assertEqual(self.tick(gap=65)["floor"],0)
        self.assertEqual(self.tick(13)["floor"],1536)
        self.total=self.blocks=0
        self.assertEqual(self.tick()["floor"],0)

    def test_manual_intent_survives_restart_and_overrides_inflight_auto_read(self):
        d=self.tick(3)
        c=self.control
        def switch(port,path):
            if path.endswith("/delivery"):
                c.apply("1536")
                return dict(group=GROUP,revision=d["revision"],floor=0,active=2,anonymous=0,target=4400,
                            bytes=5000000,totalBytes=5000000,ceiling=4400,reductions=0)
            return None
        with patch.object(delivery,"sample",side_effect=switch):
            c.refresh()
        self.control=delivery.Control(self.folder,self.config)
        self.assertFalse(self.tick(25,p95=5000)["auto"])
        self.assertEqual(self.control.view()["floor"],1536)
        self.control.apply("auto")
        self.assertTrue(self.tick()["auto"])
        self.control.apply("all")
        self.assertEqual(self.tick(8)["floor"],0)
        self.assertFalse(self.control.view()["auto"])
        self.tick(missing=True)
        with self.assertRaises(agent.Refused):
            self.control.apply("auto")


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
        # This suite simulates the external nodes, including their binaries.
        # Exercise the real gate and its protocol checks in PlayerCheckTest.
        gate=patch.object(acceptance,"check",return_value=None)
        self.gate=gate.start()
        self.addCleanup(gate.stop)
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

    def starter_board(self):
        self.config=dict(group=GROUP,starter=1,nodes={"1":"node1"})
        self.rows={1:dict(self.rows[1],members=[1],workers=[],armed=False,primary=0,
                         starter=True,owners=[1,2])}
        b=self.board()
        return b

    def test_delivery_changes_are_private_persistent_and_require_fresh_confirmation(self):
        b=self.board()
        b.delivery=delivery.Control(self.folder,b.config)
        ctrl=b.delivery
        record=lambda:delivery.settings(ctrl.path,GROUP)
        rev,rate,key=record()
        self.assertEqual(rate,0)
        body=GROUP+"/"+b.snapshot()["nonce"]+"/delivery/"
        with self.assertRaises(agent.Refused):
            b.command(body+"2048")
        def refresh(version,rate):
            row=dict(group=GROUP,revision=version,active=2,anonymous=1,target=2000,bytes=50,floor=rate)
            with patch.object(delivery,"sample",side_effect=[row,None]):
                ctrl.refresh()
        refresh(rev,0)
        for invalid in ("0","250","100001","0256","-1"):
            with self.assertRaises(agent.Refused):
                b.command(body+invalid)
        reply=b.command(body+"2048")
        self.assertFalse(reply["delivery"]["applied"])
        self.assertNotIn(key.hex(),json.dumps(reply))
        self.assertFalse(reply["busy"])
        self.assertEqual(record()[1:],(2048,key))
        with self.assertRaises(agent.Refused):
            b.command(body+"all")
        self.assertEqual(delivery.Control(self.folder,b.config).view()["floor"],2048)
        refresh(record()[0],2048)
        self.assertTrue(b.snapshot()["delivery"]["applied"])
        b.command(GROUP+"/"+reply["nonce"]+"/delivery/all")
        self.assertEqual(record()[1],0)
        self.assertFalse(self.changes)

    def test_exchange_requires_permission_and_never_returns_credentials_or_another_version(self):
        b=self.board()
        ctrl=delivery.Control(self.folder,b.config)
        private="39"*32
        ex=exchange.Exchange(dict(secret=private,group=GROUP),ctrl.path)
        def poll(account,version=OLD,**args):
            token=login.issue(login.key(private),account,1)
            code,_,row=ex.handle(token,dict(version=version,join=True,**args))
            self.assertEqual(code,200)
            self.assertNotIn(token,json.dumps(row))
            return row
        self.assertEqual(ex.handle("",dict(version=OLD))[0],401)
        first=poll(1,share=True)
        self.assertEqual(poll(2,NEW)["peers"],[])
        self.assertEqual(poll(1)["peers"],[])
        second=poll(3,report=[10,20,123])
        pair=second["peers"][0]["pair"]
        self.assertNotIn(first["session"],json.dumps(second))
        self.assertNotIn(first["ticket"],json.dumps(second))
        self.assertEqual(ex.summary()["p95"],123)
        self.assertEqual(ex.summary()["recent"]["receivers"],1)
        poll(3,report=[1024,0,720])
        self.assertEqual(ex.summary()["recent"]["players"],1)
        with patch.object(exchange.time,"monotonic",return_value=exchange.time.monotonic()+31):
            other=exchange.Exchange(dict(secret=private,group=GROUP),ctrl.path)
            other.samples=ex.samples.copy()
            self.assertEqual(other.summary()["recent"]["samples"],0)
            self.assertEqual(other.summary()["samples"],2)
        self.assertEqual(ex.handle(login.issue(login.key(private),4,1),
                         dict(version=OLD,session=first["session"]))[0],403)
        with patch.object(exchange.time,"monotonic",return_value=exchange.time.monotonic()+1):
            poll(3,session=second["session"],signals=[dict(pair=pair,type="offer",sdp="test")])
            answer=poll(1,session=first["session"],share=True)
            self.assertEqual(answer["signals"][0]["pair"],pair)
            self.assertFalse(answer["peers"][0]["dial"])
        with patch.object(exchange.time,"monotonic",return_value=exchange.time.monotonic()+3):
            row=poll(1,session=first["session"],share=False)
            self.assertEqual(row["peers"],[])
        with patch.object(exchange.time,"monotonic",return_value=exchange.time.monotonic()+130):
            self.assertEqual(ex.summary()["samples"],0)
            self.assertFalse(ex.users)

    def publish_on(self,b):
        b.command(GROUP+"/"+b.snapshot()["nonce"]+"/publish/v2")
        b.worker.join(5)
        b.refresh()
        self.assertTrue(b.snapshot()["ready"])

    def seed(self,b):
        source=BackupTest()
        source.seq,source.calls,source.break_last=5,0,False
        v=vault.Vault(b.config_path)
        item=v.capture(source.pull,pause=lambda _:None)
        self.rows[1]["backupId"]=vault.digest((item["prefix"]+(" "+"b"*32)*2).encode())
        return v,item

    def test_starter_requires_verified_backup_even_during_capture(self):
        b=self.starter_board()
        self.publish_on(b)
        v,item=self.seed(b)
        (v.blocks/item["lanes"][1]["blocks"][0]).write_bytes(b"damaged")
        # Neither progress nor a stale green browser snapshot authorizes a switch.
        for ok in (False,True):
            b.update(backup=dict(active=True,ok=ok,at=item["start"]))
            try:
                b.command(GROUP+"/"+b.snapshot()["nonce"]+"/rollout/v2")
            except agent.Refused:
                pass
            else:
                b.worker.join(5)
                b.refresh()
            self.assertEqual(self.changes,[])
            self.assertEqual(self.rows[1]["version"],OLD)

    def test_board_revalidates_previous_generation_before_showing_it_as_available(self):
        b=self.starter_board()
        v,item=self.seed(b)
        class ProbeComplete(Exception):
            pass
        def sample(expected):
            def pause_before_pull(portal):
                state=b.snapshot()["backup"]
                self.assertTrue(state["active"])
                self.assertEqual(state["ok"],expected)
                raise ProbeComplete
            with patch.object(vault,"tunnel",side_effect=pause_before_pull):
                with self.assertRaises(ProbeComplete):
                    b.backups(None)
        sample(True)
        (v.blocks/item["lanes"][0]["blocks"][0]).write_bytes(b"bad")
        sample(False)

    def test_backup_board_distinguishes_storage_pressure_from_damage(self):
        import errno
        b=self.starter_board()
        self.seed(b)
        class Done(Exception):
            pass
        for failure,reason in ((vault.LowSpace("reserve"),"space"),
                               (OSError(errno.ENOSPC,"full"),"space"),
                               (OSError(errno.EDQUOT,"quota"),"space"),
                               (vault.Damaged("checksum"),"damaged")):
            with patch.object(vault,"tunnel"),patch.object(vault.Vault,"capture",side_effect=failure), \
                    patch.object(web.time,"sleep",side_effect=Done),self.assertRaises(Done):
                b.backups(None)
            state=b.snapshot()["backup"]
            self.assertFalse(state["ok"] or state["active"])
            self.assertEqual(state["reason"],reason)

    def test_progress_never_refreshes_or_revalidates_the_previous_recovery_point(self):
        b=self.starter_board()
        _,item=self.seed(b)
        class Stop(Exception):
            pass
        def stream(pull,progress):
            self.assertTrue(b.snapshot()["backup"]["ok"])
            b.update(backup=dict(b.snapshot()["backup"],ok=False))
            progress(dict(stage="transfer",sent=42))
            status=b.snapshot()["backup"]
            self.assertEqual(status["transfer"]["sent"],42)
            self.assertEqual(status["at"],item["start"])
            self.assertFalse(status["ok"])
            self.assertGreaterEqual(status["age"],0)
            raise Stop
        with patch.object(vault,"tunnel"),patch.object(vault.Vault,"capture",side_effect=stream):
            with self.assertRaises(Stop):
                b.backups(None)

    def test_one_host_requires_explicit_starter_and_all_lanes(self):
        cfg=dict(self.config,nodes={"1":"node1"})
        with self.assertRaises(agent.Refused):
            fleet.Controller(cfg,self.path)
        b=self.starter_board()
        ctrl=fleet.Controller(b.config,self.path,self.rpc)
        with self.assertRaises(fleet.BackupError):
            ctrl.rollout(NEW)
        self.assertEqual(self.changes,[])
        self.seed(b)
        ctrl.rollout(NEW)
        self.assertEqual(self.changes,[("switch",1)])
        for update in (dict(workers=[2]),dict(owners=[1]),dict(starter=False),dict(armed=True)):
            row=dict(self.rows[1],**update)
            with self.assertRaises(agent.Refused):
                fleet.healthy({1:row},GROUP,{1:NEW},1)

    def test_recheck_after_staging_and_pin_during_switch(self):
        b=self.starter_board()
        v,item=self.seed(b)
        def rpc(alias,q):
            if q["op"]=="switch":
                self.assertEqual(q["backup"]["identity"],self.rows[1]["backupId"])
                self.assertEqual(q["backup"]["at"],item["start"])
                with (v.root/"publication.lock").open("a") as lock:
                    with self.assertRaises(BlockingIOError):
                        vault.fcntl.flock(lock,vault.fcntl.LOCK_EX|vault.fcntl.LOCK_NB)
            return self.rpc(alias,q)
        ctrl=fleet.Controller(b.config,self.path,rpc)
        with patch.object(fleet.time,"time",return_value=item["start"]+301):
            with self.assertRaises(fleet.BackupError):
                ctrl.rollout(NEW)
        with patch.dict(self.rows[1],backupId=NEW):
            with self.assertRaises(fleet.BackupError):
                ctrl.rollout(NEW)
        with patch.dict(self.rows[1],owners=[1,2,3],slots=[1,2,3]):
            with self.assertRaises(fleet.BackupError):
                ctrl.rollout(NEW)
        self.assertEqual(self.changes,[])
        with v.locked():
            ctrl.rollout(NEW)
        self.assertEqual(self.changes,[("switch",1)])
        def damage(alias,q):
            if q["op"]=="stage":
                (v.blocks/item["lanes"][0]["blocks"][0]).write_bytes(b"bad")
            return self.rpc(alias,q)
        ctrl.rpc=damage
        with self.assertRaises(fleet.BackupError):
            ctrl.rollout(OLD)
        self.assertEqual(self.changes,[("switch",1)])
        self.assertNotIn("pending",ctrl.state)

    def rehearsal_board(self):
        check=patch.object(capacity,"admit")
        self.admission=check.start()
        self.addCleanup(check.stop)
        b=self.starter_board()
        store,item=self.seed(b)
        state={"versions":{}}
        version=fleet.publish(b.public,"v2",b.inbox/"v2",state)
        fleet.save(b.journal,state)
        self.rows[1]["version"]=version
        b.refresh()
        for name,value in (("runtime",None),("boot",None),("disk",None)):
            if name=="disk":
                mock=patch.object(rehearsal.shutil,"disk_usage",return_value=type("Disk",(),{"free":5*1024**3}))
            else:
                mock=patch.object(rehearsal,name,return_value=value)
            mocked=mock.start()
            self.addCleanup(mock.stop)
            if name=="boot":
                self.launch=mocked
            elif name=="disk":
                self.space=mocked
        return b,store,item

    def test_rehearsal_waits_for_backup_and_rechecks_after_sampling(self):
        b,store,_=self.rehearsal_board()
        b.backup_active.set()
        self.assertEqual(b.rehearse(),20)
        self.assertEqual(b.snapshot()["drill"],dict(status="waiting",stage="transfer"))
        self.admission.assert_not_called()
        b.backup_active.clear()
        self.admission.side_effect=b.backup_active.set
        b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["stage"],"transfer")
        b.backup_active.clear()
        self.admission.side_effect=capacity.Deferred("io")
        self.assertEqual(b.rehearse(),20)
        self.assertEqual(b.snapshot()["drill"],dict(status="waiting",stage="capacity",reason="io"))
        path=store.root/"rehearsal.json"
        self.assertFalse(path.exists())
        self.launch.assert_not_called()
        self.admission.side_effect=None
        self.launch.side_effect=lambda *_:(0,rehearsal.time.monotonic_ns())
        self.assertEqual(b.rehearse(),60)
        self.assertEqual(b.snapshot()["drill"]["status"],"passed")
        previous=path.read_bytes()
        b.backup_active.set()
        b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["status"],"passed")
        with patch.object(rehearsal.time,"time",return_value=b.snapshot()["drill"]["next"]):
            self.assertEqual(b.rehearse(),20)
        self.assertEqual(path.read_bytes(),previous)
        self.assertEqual(self.launch.call_count,1)

    def test_rehearsal_pins_the_export_not_the_running_server_and_survives_restart(self):
        b,store,item=self.rehearsal_board()
        def launch(root,node):
            self.assertEqual(node,1)
            self.assertEqual(b.snapshot()["drill"]["status"],"running")
            self.assertEqual((root/"launch").read_bytes(),(b.inbox/"v2").read_bytes())
            self.assertTrue((root/"data/node-1/recover/index").is_file())
            with (store.root/"publication.lock").open("a") as f:
                vault.fcntl.flock(f,vault.fcntl.LOCK_EX|vault.fcntl.LOCK_NB)
            return 0,rehearsal.time.monotonic_ns()
        self.launch.side_effect=launch
        with store.locked():
            b.rehearse()
        result=b.snapshot()["drill"]
        self.assertEqual((result["status"],result["lanes"],result["point"]),("passed",2,item["start"]))
        self.assertEqual(result["next"]-result["at"],86400)
        self.assertEqual(result["ms"],result["estimateMs"])
        self.assertNotIn("identity",result)
        again=web.Board(b.config_path,self.rpc)
        again.refresh()
        again.rehearse()
        self.assertEqual(again.snapshot()["drill"],result)
        self.assertEqual(self.launch.call_count,1)
        self.assertEqual(store.generations(),[item])
        self.assertFalse(list(store.root.glob("rehearsal-*")))
        self.assertFalse(self.changes)
        self.rows[1]["version"]=OLD
        again.refresh()
        self.assertTrue(again.snapshot()["drill"]["historical"])
        again.rehearse()
        self.assertEqual(again.snapshot()["drill"]["stage"],"version")
        self.assertEqual(self.launch.call_count,1)

    def test_rehearsal_failure_backoff_and_new_history_never_inherits_a_pass(self):
        b,store,item=self.rehearsal_board()
        self.launch.return_value=(22,None)
        b.rehearse()
        fail=b.snapshot()["drill"]
        self.assertEqual((fail["status"],fail["stage"]),("failed","restore"))
        self.assertEqual(fail["next"]-fail["at"],900)
        self.assertNotIn("estimateMs",fail)
        b.rehearse()
        self.assertEqual(self.launch.call_count,1)
        with patch.object(rehearsal.time,"time",return_value=fail["next"]):
            self.launch.side_effect=lambda *_:(0,rehearsal.time.monotonic_ns())
            b.rehearse()
            self.assertEqual(b.snapshot()["drill"]["status"],"passed")
            self.rows[1]["backupId"]=NEW
            b.refresh()
            b.rehearse()
            self.assertEqual(b.snapshot()["drill"]["stage"],"backup")
            self.assertEqual(self.launch.call_count,2)
        self.assertFalse(list(store.root.glob("rehearsal-*")))

    def test_rehearsal_never_launches_a_modified_release_or_overlaps_upgrade(self):
        b,store,item=self.rehearsal_board()
        b.update(busy=True)
        b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["stage"],"upgrade")
        b.update(busy=False)
        binary=b.public/"releases"/self.rows[1]["version"]/"launch"
        binary.write_bytes(b"corrupt")
        b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["stage"],"version")
        self.launch.assert_not_called()
        self.assertEqual(store.generations(),[item])

    def test_rehearsal_rejects_a_corrupt_block_and_preserves_the_backup(self):
        b,store,item=self.rehearsal_board()
        path=store.blocks/item["lanes"][-1]["blocks"][0]
        path.write_bytes(b"damaged")
        b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["stage"],"backup")
        self.launch.assert_not_called()
        self.assertEqual(path.read_bytes(),b"damaged")

    def test_rehearsal_needs_space_and_cleans_up_after_timeout(self):
        b,store,item=self.rehearsal_board()
        self.space.return_value.free=0
        b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["stage"],"disk")
        self.launch.assert_not_called()
        self.space.return_value.free=5*1024**3
        self.launch.side_effect=rehearsal.subprocess.TimeoutExpired("isolated",180)
        with patch.object(rehearsal.time,"time",return_value=b.snapshot()["drill"]["next"]):
            b.rehearse()
        self.assertEqual(b.snapshot()["drill"]["stage"],"timeout")
        self.assertFalse(list(store.root.glob("rehearsal-*")))

    def test_isolation_failure_and_timeout_never_retry_on_the_host(self):
        with patch.object(rehearsal.subprocess,"Popen") as spawn,patch.object(rehearsal.os,"killpg") as kill:
            child=spawn.return_value.__enter__.return_value
            child.pid=123
            child.wait.return_value=1
            self.assertEqual(rehearsal.boot(self.folder,1),(1,None))
            self.assertEqual(spawn.call_count,1)
            args,kwargs=spawn.call_args
            self.assertIn("--net",args[0])
            self.assertIn("--kill-child",args[0])
            self.assertTrue(kwargs["start_new_session"])
            self.assertEqual(set(kwargs["env"]),{"PATH","LANG","HOME"})
            child.wait.side_effect=[rehearsal.subprocess.TimeoutExpired("unshare",180),-9]
            with self.assertRaises(rehearsal.subprocess.TimeoutExpired):
                rehearsal.boot(self.folder,1)
            kill.assert_called_once_with(123,rehearsal.signal.SIGKILL)

    def test_rehearsal_needs_every_lane_ready_and_distinct_listeners(self):
        sound=dict(failed=0,overdue=False,blocked=False,storage="Healthy")
        live=dict(sound,maintenance=False,checkpoints=dict(count=2,blocked=0,rows=[[1],[2]]))
        parts=[dict(epoch="1",slot=i,players=0,archive=sound,maintenance=False,
                    entry=dict(mode="Open"),socket="127.0.0.1:"+str(1000+i)) for i in (1,2)]
        setup=dict(members=[1],group=GROUP,starter=True,extra=False,workers=[],
                   phase="running",hostError=0,partitions=parts)
        state=dict(id=1,live=live,setup=setup,stopped=False,replicas=[1,1,1])
        self.assertTrue(rehearsal.healthy(state,1,2))
        for change in (dict(epoch="0"),dict(socket=parts[0]["socket"]),dict(maintenance=True),
                       dict(entry=dict(mode="Closed")),dict(players=1)):
            with patch.dict(parts[1],change):
                self.assertFalse(rehearsal.healthy(state,1,2))
        state["replicas"][1]=None
        self.assertFalse(rehearsal.healthy(state,1,2))

    def test_rehearsal_estimate_excludes_failures_and_uses_recent_median(self):
        record=dict(status="passed",times=[1500,45000,2300],ms=2300)
        self.assertEqual(rehearsal.public(record)["estimateMs"],2300)
        record["status"]="failed"
        self.assertNotIn("estimateMs",rehearsal.public(record))

    def test_unhealthy_map_blocks_release_even_if_roles_are_healthy(self):
        archive=dict(failed=0,overdue=False,blocked=False,storage="Healthy")
        live=dict(archive,maintenance=False,players=1)
        parts=[dict(epoch="3",slot=n,players=1,archive=archive,maintenance=False) for n in (1,2)]
        setup=dict(storage=dict(hosts=[1,1,1]),members=[1],group=GROUP,starter=True,
                   extra=False,workers=[],phase="running",hostError=0,partitions=parts)
        state=dict(setup=setup,replicas=[3,3,3],stopped=False,id=1,live=live)
        with patch.object(agent,"running",return_value=True),patch.object(agent,"installed",return_value=NEW), \
                patch.object(agent,"api",side_effect=lambda path:state if path=="0/state" else {}):
            self.assertFalse(agent.status()["ready"])
            live["checkpoints"]=dict(count=2,blocked=1,rows=[[1],[2]])
            self.assertFalse(agent.status()["ready"])
            live["checkpoints"]["blocked"]=0
            self.assertTrue(agent.status()["ready"])
            live["checkpoints"]["rows"]=[[1],[3]]
            self.assertFalse(agent.status()["ready"])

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

    def test_failed_journey_is_visible_and_never_starts_a_batch(self):
        b=self.board()
        self.publish_on(b)
        self.gate.return_value="reconnect"
        b.command(GROUP+"/"+b.snapshot()["nonce"]+"/rollout/v2")
        b.worker.join(5)
        b.refresh()
        result=b.snapshot()
        self.assertEqual((result["acceptance"]["status"],result["acceptance"]["stage"]),("failed","reconnect"))
        self.assertIn("停服前拦截",result["message"])
        self.assertNotIn("pending",json.loads(b.journal.read_text()))
        self.assertEqual(result["current"],OLD)
        self.assertFalse(self.changes)

    def browser_setup(self):
        self.config["browser"]={"origin":"https://preview.example.org",
            "games":["wss://play.example.org"],"account":123,"slot":1,"classic":OLD,"3d":NEW}
        key=self.folder/"browser.key"
        key.write_text("9"*64)
        key.chmod(0o600)
        return key

    def test_browser_failure_visible_before_any_switch_and_no_cookie_in_journal(self):
        self.browser_setup()
        b=self.board()
        self.publish_on(b)
        def inspect(request):
            self.assertEqual(login.identity(bytes.fromhex("9"*64),request["cookie"]),(123,1))
            self.assertEqual(request["build"],b.snapshot()["versions"][0]["sha"])
            self.assertEqual(b.snapshot()["acceptance"]["browser"]["status"],"running")
            return dict(stage="display",view="3d",secret="private")
        with patch.object(browser,"launch",side_effect=inspect) as run:
            b.command(GROUP+"/"+b.snapshot()["nonce"]+"/rollout/v2")
            b.worker.join(5)
            b.refresh()
        self.assertEqual(run.call_count,1)
        self.assertEqual(b.snapshot()["acceptance"]["browser"],
                         dict(status="failed",view="3d",stage="display"))
        self.assertFalse(self.changes)
        self.assertNotIn("pending",json.loads(b.journal.read_text()))
        for secret in ("IEPLAY1","private","9"*64):
            self.assertNotIn(secret,b.journal.read_text()+json.dumps(b.snapshot()))

    def test_browser_pressure_keeps_nodes_and_successful_baseline_untouched(self):
        self.browser_setup()
        self.config["public"]=str(self.folder/"assets")
        baseline={"scope":"previous"}
        self.ctrl.state["browserBaseline"]=baseline
        with patch.object(capacity,"admit",side_effect=capacity.Deferred("cpu")):
            with self.assertRaises(fleet.AcceptanceError):
                self.ctrl.rollout(NEW)
        row=self.ctrl.state["acceptance"]["browser"]
        self.assertEqual((row["status"],row["stage"],row["reason"]),("failed","capacity","cpu"))
        self.assertNotIn("pending",self.ctrl.state)
        self.assertEqual(self.ctrl.state["browserBaseline"],baseline)
        self.assertFalse(self.changes)

    def test_browser_budget_compares_only_with_a_completed_switch(self):
        self.browser_setup()
        self.config["public"]=str(self.folder/"assets")
        metrics={k:dict(firstMs=1900,p95=31,reconnectMs=3000) for k in browser.VIEWS}
        with patch.object(browser,"launch",return_value=metrics) as run:
            self.ctrl.rollout(NEW)
            baseline=copy.deepcopy(self.ctrl.state["browserBaseline"])
            self.assertEqual(baseline["metrics"],metrics)
            self.changes.clear()
            slow=copy.deepcopy(metrics)
            slow["3d"]["p95"]=75
            run.return_value=slow
            with self.assertRaises(fleet.AcceptanceError):
                self.ctrl.rollout(OLD)
            result=self.ctrl.state["acceptance"]["browser"]
            self.assertEqual((result["stage"],result["view"],result["metric"],result["previous"]),
                             ("performance","3d","p95",31))
            self.assertEqual(self.ctrl.state["browserBaseline"],baseline)
            self.assertFalse(self.changes)
            self.config["browser"]["origin"]="https://different.example.org"
            self.assertNotIn("stage",browser.check(self.folder,self.config,OLD,baseline))
            slow["classic"]["firstMs"]=15001
            self.assertEqual(browser.check(self.folder,self.config,OLD,{})["stage"],"performance")

    def test_browser_rejects_incomplete_reports_and_isolation_failures(self):
        import subprocess
        key=self.browser_setup()
        self.config["public"]=str(self.folder/"assets")
        def check():
            return browser.check(self.folder,self.config,NEW,{})["stage"]
        with patch.object(browser,"launch") as run:
            key.chmod(0o644)
            self.assertEqual(check(),"config")
            key.chmod(0o600)
            live=self.folder/"login.json"
            live.write_text(json.dumps(dict(secret="9"*64)))
            self.assertEqual(check(),"config")
            live.write_text(json.dumps(dict(secret="8"*64)))
            self.config["browser"]["origin"]="http://example.org"
            self.assertEqual(check(),"config")
            self.config["browser"]["origin"]="https://preview.example.org"
            run.assert_not_called()
            for invalid in ({},None,{"stage":"unexpected"},{"classic":{"firstMs":True}}):
                run.return_value=invalid
                self.assertEqual(check(),"environment")
            run.side_effect=subprocess.TimeoutExpired("node",115)
            self.assertEqual(check(),"timeout")
            self.gate.return_value="save"
            with self.assertRaises(fleet.AcceptanceError):
                self.ctrl.rollout(NEW)
            self.assertEqual(self.ctrl.state["acceptance"]["browser"]["status"],"skipped")
            self.assertFalse(self.changes)

    def test_preflight_rechecks_the_source_before_the_first_stop(self):
        def lose_node(*args):
            self.rows[2]["ready"]=False
        self.gate.side_effect=lose_node
        with self.assertRaises(fleet.AcceptanceError):
            self.ctrl.rollout(NEW)
        self.assertEqual(self.ctrl.state["acceptance"]["stage"],"changed")
        self.assertFalse(self.changes)
        self.assertNotIn("pending",self.ctrl.state)

    def test_starter_rechecks_the_exact_pinned_point_after_acceptance(self):
        b=self.starter_board()
        v,item=self.seed(b)
        def damage(*args):
            with (v.root/"publication.lock").open("a") as f:
                with self.assertRaises(BlockingIOError):
                    vault.fcntl.flock(f,vault.fcntl.LOCK_EX|vault.fcntl.LOCK_NB)
            (v.blocks/item["lanes"][0]["blocks"][0]).write_bytes(b"broken")
        self.gate.side_effect=damage
        self.publish_on(b)
        b.update(backup=dict(active=True,ok=True,at=item["start"]))
        b.command(GROUP+"/"+b.snapshot()["nonce"]+"/rollout/v2")
        b.worker.join(5)
        b.refresh()
        self.assertEqual(b.snapshot()["acceptance"]["stage"],"backup")
        self.assertFalse(b.snapshot()["backup"]["ok"])
        self.assertFalse(self.changes)
        self.assertNotIn("pending",json.loads(b.journal.read_text()))

    def test_agent_rejects_missing_or_cross_batch_checks(self):
        request=dict(op="switch",id=1,group=GROUP,old=OLD,new=NEW,tx="a"*32)
        with patch.object(agent,"ROOT",self.folder),patch.object(agent,"status",return_value=self.rows[1]), \
                patch.object(agent,"installed",return_value=OLD),patch.object(agent,"stop") as stop:
            passed=agent.acceptance_scope(request,probe=acceptance.PROBE)
            legacy={k:v for k,v in passed.items() if k!="probe"}
            for scope in (None,legacy,dict(passed,probe="unknown"),
                          dict(passed,tx="b"*32),dict(passed,new=OLD)):
                with self.assertRaisesRegex(agent.Refused,"玩家验收"):
                    agent.dispatch(dict(request,accepted=scope))
            stop.assert_not_called()

    def test_worker_first_primary_last_and_manual_rollback(self):
        self.ctrl.rollout(NEW)
        self.assertEqual(self.changes,[("switch",i) for i in (4,3,2,1)])
        self.ctrl.rollout(self.ctrl.state["previous"])
        self.assertEqual(self.ctrl.state["current"],OLD)
        self.assertEqual(self.ctrl.state["previous"],NEW)
        self.assertEqual(self.gate.call_count,2)
        self.assertEqual(self.ctrl.state["acceptance"]["probe"],acceptance.PROBE)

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

    def test_starter_agent_checks_history_and_deadline_before_stopping(self):
        request=dict(op="switch",id=1,group=GROUP,old=OLD,new=NEW,tx="a"*32)
        row=dict(self.rows[1],starter=True,workers=[],owners=[1,2],backupId=OLD)
        with patch.object(agent,"ROOT",self.folder),patch.object(agent,"status",return_value=row), \
                patch.object(agent,"installed",return_value=OLD),patch.object(agent,"stop") as stop:
            with self.assertRaises(agent.Refused):
                agent.dispatch(request)
            request["backup"]=dict(identity=NEW,digest=NEW,at=int(agent.time.time()))
            with self.assertRaises(agent.Refused):
                agent.dispatch(request)
            request["backup"].update(identity=OLD,at=100)
            request["accepted"]=agent.acceptance_scope(request,probe=acceptance.PROBE)
            # Good at preflight, stale after hashing the local binary.
            with patch.object(agent,"digest",side_effect=[OLD,NEW,NEW]), \
                    patch.object(agent.time,"time",side_effect=[399,401]):
                with self.assertRaises(agent.Refused):
                    agent.dispatch(request)
            stop.assert_not_called()

    def test_failed_reverse_probe_blocks_switch_before_pending(self):
        self.gate.return_value="rollback"
        with self.assertRaises(fleet.AcceptanceError):
            self.ctrl.rollout(NEW)
        journal=json.loads(self.path.read_text())
        self.assertNotIn("pending",journal)
        self.assertEqual(journal["acceptance"]["stage"],"rollback")
        self.assertNotIn("probe",journal["acceptance"])
        self.assertFalse(self.changes)

    def test_interrupted_switch_restarts_only_confirmed_idle_original(self):
        q=dict(op="restore",id=1,group=GROUP,old=OLD,new=NEW,tx="a"*32)
        unit=dict(ActiveState="inactive",Result="success",ExecMainStatus="0",MainPID="0")
        def show(op,p,key,value):
            self.assertEqual((op,p,value),("show","-p","--value"))
            return unit[key]
        with patch.object(agent,"ROOT",self.folder),patch.object(agent,"DATA",self.folder), \
                patch.object(agent,"installed",return_value=OLD),patch.object(agent,"running",return_value=False), \
                patch.object(agent,"system",side_effect=show),patch.object(agent,"start") as start, \
                patch.object(agent,"wait_ready",return_value=self.rows[1]) as ready:
            agent.record_switch(q)
            with self.assertRaises(agent.Refused):
                agent.dispatch(q)
            agent.record_switch(q,stopped=True)
            for bad in (dict(tx="b"*32),dict(id=2),dict(group="1234567890ab"),dict(new="4"*64)):
                with self.assertRaises(agent.Refused):
                    agent.dispatch(dict(q,**bad))
            for key,value in (("ActiveState","failed"),("Result","exit-code"),("ExecMainStatus","1"),("MainPID","23")):
                with patch.dict(unit,{key:value}),self.assertRaises(agent.Refused):
                    agent.dispatch(q)
            for name in ("STOP","DRAIN","DRAINED"):
                marker=self.folder/name
                marker.touch()
                with self.assertRaises(agent.Refused):
                    agent.dispatch(q)
                self.assertTrue(marker.exists())
                marker.unlink()
            start.assert_not_called()
            self.assertEqual(agent.dispatch(q),self.rows[1])
            ready.assert_called_once_with(q,OLD)
            with self.assertRaises(agent.Refused):
                agent.dispatch(q)
            start.assert_called_once()

    def test_process_exit_on_each_side_of_atomic_install_recovers_same_batch(self):
        # Exercise the actual fsync, hard links, journal and rename. Only the
        # service manager and status probes are simulated in this directory.
        for edge in ("before","after","restoring"):
            with self.subTest(edge=edge),tempfile.TemporaryDirectory() as tmp:
                root=Path(tmp)
                with patch.object(agent,"ROOT",root),patch.object(agent,"DATA",root):
                    (root/"versions").mkdir()
                    def build(name):
                        binary=root/name
                        binary.write_bytes(b"\x7fELF\2\1"+bytes(12)+b">\0"+name.encode())
                        version=agent.digest(binary)
                        os.link(binary,agent.cache(version))
                        return version
                    old=build("server")
                    new=build("candidate")
                    q=dict(op="switch",id=1,group=GROUP,old=old,new=new,tx="b"*32)
                    q["accepted"]=agent.acceptance_scope(q,probe=acceptance.PROBE)
                    original=dict(self.rows[1],version=old)
                    def start():
                        if edge=="after" or (edge=="restoring" and agent.installed()==old):
                            raise SystemExit(75)
                    link=os.link
                    def install(src,dst):
                        if edge=="before":
                            raise SystemExit(75)
                        link(src,dst)
                    with patch.object(agent,"status",return_value=original),patch.object(agent,"stop"), \
                            patch.object(agent,"start",side_effect=start),patch.object(agent,"wait_ready",return_value={}), \
                            patch.object(os,"link",side_effect=install),self.assertRaises(SystemExit):
                        agent.dispatch(q)
                        if edge=="restoring":
                            agent.dispatch(dict(q,op="restore"))
                    self.assertEqual(agent.installed(),new if edge=="after" else old)
                    with patch.object(agent,"running",return_value=False),patch.object(agent,"stop"), \
                            patch.object(agent,"confirm_stopped"),patch.object(agent,"start") as restart, \
                            patch.object(agent,"wait_ready",return_value=original):
                        self.assertEqual(agent.dispatch(dict(q,op="restore")),original)
                    restart.assert_called_once()
                    self.assertEqual(agent.installed(),old)
                    self.assertEqual(json.loads((root/"last-switch").read_text()),agent.switch_id(q))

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
        request["accepted"]=agent.acceptance_scope(request,probe=acceptance.PROBE)
        with patch.object(agent,"ROOT",self.folder),patch.object(agent,"status",return_value=self.rows[1]), \
                patch.object(agent,"installed",side_effect=[OLD,NEW]), \
                patch.object(agent,"digest",side_effect=[OLD,NEW]), \
                patch.object(agent,"activate",side_effect=[agent.Refused("unhealthy"),{}]) as activate:
            with self.assertRaises(agent.Refused):
                agent.dispatch(request)
            self.assertEqual([c.args[1] for c in activate.call_args_list],[NEW,OLD])


class CapacityTest(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.proc=Path(tmp.name)
        self.groups=self.proc/"groups"
        for path in ["self","pressure","groups/owner/web"]:
            (self.proc/path).mkdir(parents=True)
        for name,value in [("PROC",self.proc),("GROUPS",self.groups)]:
            mocked=patch.object(capacity,name,value)
            mocked.start()
            self.addCleanup(mocked.stop)
        (self.proc/"meminfo").write_text("MemAvailable: 4194304 kB\n")
        (self.proc/"self/cgroup").write_text("0::/owner/web\n")
        (self.groups/"cgroup.controllers").write_text("memory cpu")
        (self.proc/"stat").write_text("cpu0 10 0 0 30 0 0 0 0\n")
        mask=patch.object(capacity.os,"sched_getaffinity",return_value={0})
        mask.start()
        self.addCleanup(mask.stop)

    def test_credit_excludes_protected_pages_and_respects_each_limit(self):
        folder=self.groups/"owner/web"
        (folder/"memory.max").write_text(str(2048<<20))
        (folder/"memory.current").write_text(str(848<<20))
        fields=dict(file=600,active_file=520,inactive_file=80,shmem=100,file_mapped=100,
                    file_dirty=50,file_writeback=50,unevictable=30)
        def write(**changes):
            (folder/"memory.stat").write_text("".join(f"{k} {v<<20}\n" for k,v in dict(fields,**changes).items()))
        write()
        self.assertEqual(capacity.memory(),1380)
        write(active_file=10)
        self.assertEqual(capacity.memory(),1260)
        write(file_dirty=-1)
        self.assertEqual(capacity.memory(),1200)
        write(shmem=600)
        self.assertEqual(capacity.memory(),1200)
        write(file=2000,active_file=1600)
        self.assertEqual(capacity.cache_credit(folder,900<<20),512<<20)
        self.assertEqual(capacity.cache_credit(folder,100<<20),100<<20)
        write()
        (folder.parent/"memory.max").write_text(str(3072<<20))
        (folder.parent/"memory.current").write_text(str(1800<<20))
        self.assertEqual(capacity.memory(),1272)
        (self.proc/"meminfo").write_text("MemAvailable: 1024000 kB")
        self.assertEqual(capacity.memory(),1000)
        (folder.parent/"memory.pressure").write_text("full avg10=1.00 total=123")
        with self.assertRaises(capacity.Deferred) as failed:
            capacity.admit()
        self.assertEqual(failed.exception.report["reason"],"reclaim")

    def test_only_transient_io_can_delay_admission(self):
        with patch.object(capacity.time,"sleep") as sleep,patch.object(capacity,"admit") as admit:
            admit.side_effect=[capacity.Deferred("io"),"ready"]
            self.assertEqual(capacity.window(),"ready")
            sleep.assert_called_once_with(.5)
            sleep.reset_mock()
            admit.side_effect=capacity.Deferred("io")
            with self.assertRaises(capacity.Deferred):
                capacity.window()
            self.assertEqual([args[0] for args,_ in sleep.call_args_list],[.5,1,2,2])
            sleep.reset_mock()
            admit.side_effect=capacity.Deferred("memory")
            with self.assertRaises(capacity.Deferred):
                capacity.window()
            sleep.assert_not_called()

    def test_parent_budget_and_missing_memory_stats(self):
        for group,left in [("owner",384),("owner/web",1950)]:
            (self.groups/group/"memory.max").write_text(str(2048<<20))
            (self.groups/group/"memory.current").write_text(str((2048-left)<<20))
        self.assertEqual(capacity.memory(),384)
        with self.assertRaises(capacity.Deferred) as failed:
            capacity.admit()
        self.assertEqual(failed.exception.report,dict(stage="capacity",reason="memory",
                                                     availableMiB=384,requiredMiB=capacity.START_MIB))
        (self.proc/"self/cgroup").write_text("0::/\n")
        (self.groups/"memory.max").write_text(str(1024<<20))
        (self.groups/"memory.current").write_text(str(700<<20))
        self.assertEqual(capacity.memory(),324)
        (self.proc/"meminfo").write_text("MemFree: 9999999 kB")
        with self.assertRaises(capacity.Deferred) as failed:
            capacity.admit()
        self.assertEqual(failed.exception.report["reason"],"measurement")

    def test_transient_contention_and_niced_ticks_do_not_block(self):
        cpu=self.proc/"stat"
        for cause,line in [("cpu","cpu0 {0} 0 0 30 0 0 0 0"),
                           ("steal","cpu0 50 0 0 30 0 0 0 {0}")]:
            guard=capacity.Watch()
            cpu.write_text(line.format(20))
            guard.sample()
            for n in (40,60):
                cpu.write_text(line.format(n))
                self.assertTrue(guard.sample())
            cpu.write_text(line.format(80))
            with self.assertRaises(capacity.Deferred) as failed:
                guard.sample()
            self.assertEqual(failed.exception.report["reason"],cause)
        cpu.write_text("cpu0 50 0 0 30 0 0 0 0")
        guard=capacity.Watch()
        guard.sample()
        for n in range(1,5):
            cpu.write_text(f"cpu0 50 {100*n} 0 30 0 0 0 0")
            self.assertFalse(guard.sample(running=True))

    def test_pressure_and_interrupt_without_replaying_authorization(self):
        import subprocess
        for name,reason in [("io","io"),("memory","reclaim")]:
            file=self.proc/"pressure"/name
            file.write_text("full avg10=5.00 avg60=0.00 avg300=0.00 total=123")
            with self.assertRaises(capacity.Deferred) as failed:
                capacity.admit()
            self.assertEqual(failed.exception.report["reason"],reason)
            file.unlink()
        class Pending:
            calls=[]
            def communicate(inner,data,timeout):
                inner.calls.append(data)
                if len(inner.calls)==2:
                    (self.proc/"meminfo").write_text("MemAvailable: 409600 kB")
                raise subprocess.TimeoutExpired("node",timeout)
        with self.assertRaises(capacity.Deferred) as failed:
            capacity.communicate(Pending(),b"short-lived",capacity.Watch())
        self.assertEqual(Pending.calls,[b"short-lived",None])
        self.assertEqual(failed.exception.report["requiredMiB"],capacity.STOP_MIB)


class PreviewTest(unittest.TestCase):
    def setUp(self):
        # Deterministic even in constrained CI. CapacityTest covers real parsing.
        admission=patch.object(capacity,"admit")
        self.admission=admission.start()
        self.addCleanup(admission.stop)
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root=Path(tmp.name).resolve()
        self.public=self.root/"assets"
        self.public.mkdir()
        self.config=dict(public=str(self.public),browser=dict(auto=True))
        self.db=dict(versions={})
        program=self.root/"trusted"
        program.write_bytes(b"\x7fELF\2\1"+bytes(12)+b">\0preview")
        self.build=fleet.publish(self.public,"preview",program,self.db)

    def run_check(self):
        return browser.check(self.root,self.config,self.build,{})

    def test_bad_configuration_or_changed_release_cannot_launch(self):
        with patch.object(preview,"run") as start:
            for spec in (dict(port=8923),dict(origin="http://localhost"),dict(account=1),
                         dict(origin="https://test.example.org",classic=OLD),dict(auto=False)):
                self.config["browser"]={"auto":True,**spec}
                self.assertIn(self.run_check()["stage"],("config","bundle"))
            self.config["browser"]=dict(auto=True)
            (self.public/"releases"/self.build/"launch").write_bytes(b"changed")
            self.assertEqual(self.run_check()["stage"],"version")
            start.assert_not_called()
            self.assertFalse(list(self.root.glob("preview-*")))

    def test_custom_preview_is_private_and_never_reuses_its_identity(self):
        import socket
        spec=dict(auto=True,origin="https://preview.example.org",classic=OLD,**{"3d":NEW})
        self.config["browser"]=spec
        metrics={v:dict(firstMs=1500,p95=30,reconnectMs=2000) for v in browser.VIEWS}
        def ready(jail,listener,params,exercise):
            self.assertEqual(listener.getsockname(),("127.0.0.1",spec["port"]))
            self.assertFalse((jail/"data").exists())
            self.assertFalse((jail/"preview.map").exists())
            self.assertEqual(agent.digest(jail/"launch"),self.build)
            self.assertEqual(login.identity(login.key(params["secret"]),params["cookie"])[1],1)
            return exercise()
        with socket.socket() as occupied,patch.object(preview,"run",side_effect=ready) as child, \
                patch.object(browser,"launch",return_value=metrics) as launch:
            occupied.bind(("127.0.0.1",0))
            spec["port"]=occupied.getsockname()[1]
            self.assertEqual(self.run_check()["stage"],"endpoint")
            child.assert_not_called()
            occupied.close()
            for _ in range(2):
                report=self.run_check()
                self.assertEqual(report["metrics"],metrics)
                self.assertEqual(report["mode"],"public")
                self.assertNotIn("cookie",json.dumps(report))
            a,b=[c.args[0] for c in launch.call_args_list]
            for key in ("cookie","account"):
                self.assertNotEqual(a[key],b[key])
            self.assertNotIn("secret",a)
            self.assertNotIn("assets",a)
            self.assertFalse(list(self.root.glob("preview-*")))

    def test_split_entrance_pins_the_game_host_and_requires_both_samples(self):
        import socket
        spec=self.config["browser"]
        spec.update(origin="https://portal.preview.example.org",classic=OLD,**{"3d":NEW})
        with socket.socket() as free:
            free.bind(("127.0.0.1",0))
            spec["port"]=free.getsockname()[1]
        for game in ("wss://portal.preview.example.org:8443","ws://game.example.org","wss://host/path",None):
            spec["game"]=game
            self.assertEqual(self.run_check()["stage"],"config")
        spec["game"]="wss://game.preview.example.org"
        metrics={v:dict(firstMs=1600,p95=34,reconnectMs=1700) for v in browser.VIEWS}
        def gateway(jail,listener,params,exercise):
            self.assertNotEqual(params["socketCookie"],params["cookie"])
            self.assertEqual(params["game"],spec["game"].lower().replace(":443",""))
            return exercise()
        with patch.object(preview,"run",side_effect=gateway),patch.object(browser,"launch",return_value=metrics) as run:
            self.assertEqual(self.run_check()["stage"],"environment")
            for row in metrics.values():
                row.update(entryMs=121,resumeEntryMs=141)
            a=self.run_check()
            request=run.call_args.args[0]
            self.assertEqual(request["games"],[spec["game"]])
            self.assertEqual(a["mode"],"split")
            self.assertEqual(a["metrics"],metrics)
            self.assertNotIn(request["socketCookie"],json.dumps(a))
            spec["game"]="wss://GAME.preview.example.org:443"
            self.assertEqual(a["scope"],self.run_check()["scope"])
            spec["game"]="wss://other.preview.example.org"
            self.assertNotEqual(a["scope"],self.run_check()["scope"])

    def test_preview_mount_is_private_bounded_and_optional(self):
        cmd=rehearsal.namespace("--preview",3)
        self.assertEqual(cmd[cmd.index("--propagation")+1],"private")
        with patch.object(Path,"mkdir"),patch.object(rehearsal.subprocess,"run") as mount, \
             patch.object(os.path,"ismount",return_value=True):
            mount.return_value.returncode=0
            self.assertTrue(rehearsal.preview_storage())
            args=mount.call_args[0][0]
            self.assertIn("size=64m,nr_inodes=4096,nosuid,nodev,noexec,mode=0700",args)
            self.assertEqual(args[-2:],["tmpfs","scratch"])
            mount.return_value.returncode=1
            self.assertFalse(rehearsal.preview_storage())
            mount.side_effect=FileNotFoundError()
            self.assertFalse(rehearsal.preview_storage())

    def test_capacity_refusal_precedes_candidate_copy(self):
        self.admission.side_effect=capacity.Deferred("io")
        with patch.object(preview,"run") as start,patch.object(capacity.time,"sleep"):
            self.assertEqual(self.run_check(),dict(stage="capacity",reason="io",mode="local"))
            start.assert_not_called()
        self.assertFalse(list(self.root.glob("preview-*")))

    def test_bundled_site_contains_only_synthetic_boot_assets(self):
        import hashlib
        client=self.root/"client"
        (client/"web").mkdir(parents=True)
        (client/"examples").mkdir()
        (client/"examples/crowd-world.mjs").write_bytes(b"// world")
        (client/"web/index.html").write_bytes(b'<canvas id="world"></canvas>')
        (client/"web/app.mjs").write_bytes(b"// client")
        (client/"web/secret.json").write_bytes(b"private")
        (client/"client.wasm").write_bytes(b"\0asm"+bytes(524288))
        (self.root/"preview-world.mjs").write_bytes(b"// extension")
        preview_site.pack(client,client/"client.wasm",self.root/"preview-client")
        jail=self.root/"work"
        jail.mkdir(mode=0o700)
        with patch.object(preview_site,"HERE",self.root):
            pins=preview_site.prepare(jail)
        self.assertNotEqual(pins["classic"],pins["3d"])
        self.assertFalse(list(jail.rglob("secret.json")))
        site=jail/"site"
        for mode,pin in pins.items():
            self.assertIn(pin,(site/mode/"index.html").read_text())
            raw=(site/"assets/releases"/(pin+".json")).read_bytes()
            self.assertEqual(hashlib.sha256(raw).hexdigest(),pin)
            files=json.loads(raw)["files"]
            self.assertEqual(len(files["/client.wasm"]["blocks"]),2)
            self.assertEqual(files["/map.bin"]["blocks"],
                             [hashlib.sha256((jail/"preview.map").read_bytes()).hexdigest()])

    @unittest.skipUnless(os.environ.get("INFINITE_TEST_PREVIEW"),"requires preview-capable launch and WASM")
    def test_real_temporary_entry_is_scoped_and_disappears_after_failure(self):
        import http.client,socket,subprocess
        from urllib.parse import urlsplit
        self.build=fleet.publish(self.public,"new",Path(os.environ["INFINITE_TEST_PREVIEW"]),self.db)
        requests=[]
        def probe(request):
            site=urlsplit(request["origin"])
            self.assertTrue(request["local"])
            self.assertEqual((site.scheme,site.hostname),("http","127.0.0.1"))
            def fetch(path,**headers):
                conn=http.client.HTTPConnection(site.hostname,site.port,timeout=3)
                try:
                    conn.request("GET",path,headers=headers)
                    r=conn.getresponse()
                    return r.status,r.headers,r.read()
                finally:
                    conn.close()
            auth={"Cookie":"infinite-preview="+request["cookie"]}
            self.assertEqual(fetch("/classic/")[0],403)
            self.assertEqual(fetch("/internal/quality",**auth)[0],404)
            self.assertEqual(fetch("/classic/",**auth)[0],200)
            manifest="/assets/releases/"+request["classic"]+".json"
            self.assertEqual(fetch(manifest,**auth)[0],403)
            proof={"X-Infinite-Preview":request["assets"]}
            status,_,body=fetch(manifest,**proof)
            self.assertEqual(status,200)
            block=json.loads(body)["files"]["/client.wasm"]["blocks"][0]
            status,_,data=fetch("/assets/blocks/"+block[:2]+"/"+block+".bin",**proof)
            self.assertEqual(status,200)
            self.assertEqual(vault.digest(data),block)
            status,headers,payload=fetch("/session",**auth)
            self.assertEqual(status,200)
            self.assertEqual(headers["X-Infinite-Build"],self.build)
            self.assertEqual(json.loads(payload)["ws"],request["games"][0]+"/line/1/ws")
            if requests:
                self.assertEqual(fetch("/session",Cookie="infinite-preview="+requests[0]["cookie"])[0],403)
            requests.append(request)
            if len(requests)==1:
                return dict(stage="display",view="3d")
            raise subprocess.TimeoutExpired("node",115)
        with patch.object(browser,"launch",side_effect=probe):
            for expected in ("display","timeout"):
                row=self.run_check()
                self.assertEqual(row["stage"],expected)
                if expected=="display":
                    self.assertIn(row["storage"],("memory","disk"))
                self.assertFalse(list(self.root.glob("preview-*")))
                site=urlsplit(requests[-1]["origin"])
                with socket.socket() as s:
                    s.settimeout(1)
                    self.assertNotEqual(s.connect_ex((site.hostname,site.port)),0)


class PlayerCheckTest(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("INFINITE_TEST_LAUNCH"),"requires a trusted Linux launch binary")
    def test_isolated_player_journey_with_real_binaries(self):
        candidate=Path(os.environ["INFINITE_TEST_LAUNCH"])
        current=Path(os.environ.get("INFINITE_TEST_PREVIOUS",candidate))
        with tempfile.TemporaryDirectory() as tmp:
            folder=Path(tmp).resolve()
            public=folder/"assets"
            public.mkdir()
            db=dict(versions={})
            old=fleet.publish(public,"old",current,db)
            new=fleet.publish(public,"new",candidate,db)
            stage=acceptance.check(folder,dict(public=str(public)),db["versions"],
                                   dict(old=old,new=new),1,None,{})
            self.assertIsNone(stage)
            self.assertFalse(list(folder.glob("acceptance-*")))

    def test_wrong_map_account_or_epoch_cannot_enter(self):
        import base64,struct
        payload=struct.pack("<4sBBHQQQIII32s",b"NC01",7,1,1,17,9,3,2,2,5,bytes(32))
        grant=dict(token=base64.b64encode(payload).decode(),nodeId=2,mapId=5,channelId=1,mapEpoch="3")
        lane=dict(map=5,epoch="3",channel=1)
        self.assertEqual(acceptance.ticket(grant,2,lane,17),payload)
        for edit in (dict(mapId=6),dict(channelId=2),dict(mapEpoch="4"),dict(nodeId=3)):
            with self.assertRaises(agent.Refused):
                acceptance.ticket(dict(grant,**edit),2,lane,17)
        with self.assertRaises(agent.Refused):
            acceptance.ticket(grant,2,lane,18)
        hello=bytearray(96)
        struct.pack_into("<4sB3xQQQ",hello,0,b"NB01",128,5,17,10)
        struct.pack_into("<II",hello,32,50,16)
        hello[72]=14
        self.assertEqual(acceptance.welcome(hello,17),5)
        for body,account in ((hello,18),(hello[:95],17),(bytes(96),17)):
            with self.assertRaises(agent.Refused):
                acceptance.welcome(body,account)

    def test_both_owner_formats_need_a_complete_movement_payload(self):
        inner=b"NM04\x81\0\0\0"
        regular=b"NB01\x81"+bytes(39)+len(inner).to_bytes(4,"little")+inner
        compact=b"NB01\x83\0\0\0\x60\0\x08"+inner
        self.assertFalse(acceptance.owner(b"NB01\x82"+bytes(27)))
        for frame in (regular,compact):
            self.assertTrue(acceptance.owner(frame))
            for damaged in (frame[:8],frame[:-1],frame[:-8]+bytes(8)):
                with self.assertRaises(agent.Refused):
                    acceptance.owner(damaged)

    def test_loopback_console_allows_large_archives_only_within_vault_limits(self):
        from io import BytesIO
        from unittest.mock import Mock
        child=Mock(stdout=BytesIO(("http://127.0.0.1:8010/\n"+OLD+"\n").encode()))
        child.poll.return_value=None
        call=rehearsal.console(child)
        with patch.object(rehearsal.http.client,"HTTPConnection") as client:
            reply=client.return_value.getresponse.return_value
            reply.status=200
            for name,limit in (("archive",vault.MAX_INDEX),("archive-block",vault.STABLE_BLOCK),
                               ("0/state",65536)):
                reply.length=limit
                reply.read.return_value=bytes(limit)
                self.assertEqual(len(call(name)),limit)
                reply.length+=1
                with self.assertRaises(agent.Refused):
                    call(name)

    def test_restart_rejects_changed_history_or_any_lane_regression(self):
        before=dict(group=GROUP,backupId=OLD,partitions=[
            dict(slot=n,map=n+10,channel=2,epoch=str(4*n)) for n in (1,2,3,4)])
        after=copy.deepcopy(before)
        for lane in after["partitions"]:
            lane["epoch"]=str(int(lane["epoch"])+1)
        acceptance.check_restart(before,after)
        for field,value in (("map",42),("slot",2),("channel",1),("epoch","16")):
            bad=copy.deepcopy(after)
            bad["partitions"][-1][field]=value
            with self.assertRaises(agent.Refused):
                acceptance.check_restart(before,bad)
        for bad in (dict(after,backupId=NEW),dict(after,group="changed"),
                    dict(after,partitions=after["partitions"][:-1])):
            with self.assertRaises(agent.Refused):
                acceptance.check_restart(before,bad)

    def test_saved_role_requires_the_exact_session_in_a_complete_checkpoint(self):
        import hashlib,struct
        row=struct.pack("<QBQQ",1,1,88,17)+bytes(13)+b"IOP1data"
        image=b"IK\x01\x00"+bytes(56)+struct.pack("<I",1)+bytes([1,2,17,len(row)])+row
        image+=hashlib.sha256(image).digest()
        acceptance.saved_role(image,2,17,88)
        def replace(old,new):
            body=image[:-32].replace(old,new,1)
            return body+hashlib.sha256(body).digest()
        acceptance.saved_role(replace(b"IOP1",b"IOP2"),2,17,88)
        for malformed in (replace(b"IOP1",b"IOP3"),replace(b"IOP1",b"????"),
                          replace(row,bytes(8)+row[8:])):
            with self.assertRaises(agent.Refused):
                acceptance.saved_role(malformed,2,17,88)
        for args in ((2,17,89),(2,18,88),(1,17,88)):
            with self.assertRaises(agent.Refused):
                acceptance.saved_role(image,*args)
        with self.assertRaises(agent.Refused):
            acceptance.saved_role(image[:-1]+bytes([image[-1]^1]),2,17,88)

    def test_both_builds_are_verified_and_a_failed_map_check_cannot_be_reused(self):
        with tempfile.TemporaryDirectory() as tmp:
            private=Path(tmp)
            public=private/"assets"
            public.mkdir()
            db=dict(versions={})
            source=private/"test-program"
            for tag in ("old","new"):
                source.write_bytes(b"\x7fELF\2\1"+bytes(12)+b">\0"+tag.encode())
                fleet.publish(public,tag,source,db)
            batch=db["versions"].copy()
            def run():
                return acceptance.check(private,dict(public=str(public)),db["versions"],batch,1,None,{})
            def boot(root,node,players,backup):
                self.assertTrue(players)
                self.assertFalse(backup)
                self.assertEqual(agent.digest(root/"previous"),batch["old"])
                self.assertEqual(agent.digest(root/"launch"),batch["new"])
                return 32,None
            with patch.object(rehearsal,"boot",side_effect=boot) as child,patch.object(rehearsal,"runtime"), \
                    patch.object(rehearsal.shutil,"disk_usage",return_value=type("Disk",(),{"free":5*1024**3})):
                self.assertEqual(run(),"map")
                # A starter must also hold the exact rollback binary,
                # even though the first boot comes from a backup.
                previous=public/"releases"/batch["old"]/"launch"
                pristine=previous.read_bytes()
                previous.write_bytes(b"changed")
                with patch("vault.Vault",autospec=True) as store:
                    store.root=private
                    self.assertEqual(acceptance.check(private,dict(public=str(public)),
                                     db["versions"],batch,1,store,{}),"version")
                    store.export.assert_not_called()
                previous.write_bytes(pristine)
                candidate=public/"releases"/batch["new"]/"launch"
                candidate.write_bytes(b"changed")
                self.assertEqual(run(),"version")
                self.assertEqual(child.call_count,1)
                self.assertFalse(list(private.glob("acceptance-*")))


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

    def stable_pull(self,op,body):
        if op=="archive-block":
            self.calls+=1
            return self.blocks[int(body.split("/")[1])]
        self.lane=int(body.split("/")[1])
        seq=self.seq
        prefix=f"{GROUP} {OLD} 2 {'a'*32}"
        head=f"IEB1 {prefix} {self.lane} {'b'*32} {seq} 3 {NEW}\n".encode()
        self.blocks=[head,b"S"*vault.STABLE_BLOCK,bytes([self.lane])*200]
        size=sum(map(len,self.blocks))
        want=vault.digest(b"".join(self.blocks))
        return (f"IEB2 {prefix} {self.lane} {seq} {size} {want}\n"+
                "".join(f"{len(b)} {vault.digest(b)}\n" for b in self.blocks)).encode()

    def test_stable_pause_resume_and_no_double_throttling(self):
        old=self.capture()
        self.seq=100
        delays,events=[],[]
        def busy(op,body):
            data=self.stable_pull(op,body)
            if op=="archive-block" and self.lane==1 and body.endswith("/2"):
                raise vault.Busy()
            return data
        with self.assertRaises(vault.Busy):
            self.v.capture(busy,delays.append,events.append)
        self.assertEqual(delays,[2,4,8])
        self.assertEqual(events[-1]["stage"],"paused")
        self.assertEqual(events[-1]["remaining"],200)
        self.assertEqual(self.v.generations(),[old])
        self.calls=0
        item=self.v.capture(self.stable_pull,self.fail,events.append)
        self.assertEqual((self.calls,item["sent"]),(1,200))
        self.assertEqual(events[-1]["stage"],"verify")
        self.assertEqual(item["sent"]+item["reused"],sum(sum(r["sizes"]) for r in item["lanes"]))
        self.assertEqual(self.v.capture(self.stable_pull,self.fail)["sent"],0)
        self.assertEqual(len(self.v.generations()),2)
        for i in (0,1):
            dst=self.root/str(i)
            self.v.export(dst,i)
            self.assertTrue((dst/"0.ieb").read_bytes().startswith(b"IEB1 "))
            self.assertTrue((dst/"index").read_text().startswith("IEB1 "))

    def test_upgrade_rebuilds_stable_ranges_locally_after_header_growth(self):
        self.capture()
        self.seq=10
        sent=[]
        def upgrade(op,body):
            if op=="archive-block":
                block=self.blocks[int(body.split("/")[1])]
                sent.append(block)
                return block
            header=self.pull(op,body).splitlines()[0].replace(b"IEB1 ",b"IEB2 ")
            head,tail=b"".join(self.blocks).split(b"\n",1)
            self.blocks=[head+b"\n",tail[:80000],tail[80000:]]
            return header+b"\n"+b"".join(f"{len(b)} {vault.digest(b)}\n".encode() for b in self.blocks)
        item=self.v.capture(upgrade,self.fail)
        self.assertEqual(len(sent),1)
        self.assertTrue(sent[0].startswith(b"IEB1 ") and len(sent[0])<512)
        self.assertGreaterEqual(item["reused"],4*vault.BLOCK)
        self.assertEqual(self.v.capture(upgrade,self.fail)["sent"],0)

    def test_retry_only_missing_blocks_and_repair_local_corruption(self):
        failures=[]
        def interrupted(op,body):
            if op=="archive-block" and body.endswith("/1") and not failures:
                failures.append(body)
                raise ConnectionResetError()
            return self.stable_pull(op,body)
        delays,events=[],[]
        item=self.v.capture(interrupted,delays.append,events.append)
        self.assertEqual(delays,[1])
        self.assertIn("retry",[e["stage"] for e in events])
        self.assertEqual(self.calls,5)
        (self.v.blocks/item["lanes"][0]["blocks"][1]).write_bytes(b"?"*vault.STABLE_BLOCK)
        self.assertEqual(self.v.capture(self.stable_pull,self.fail)["sent"],vault.STABLE_BLOCK)

    def test_malformed_variable_ranges_never_replace_a_generation(self):
        saved=self.capture()
        raw=self.stable_pull("archive",GROUP+"/0")
        for bad in (raw.replace(b"81920 ",b"81921 "),raw.replace(b"81920 ",b"81919 "),
                    raw.replace(b"81920 ",b"0 "),raw.replace(b"IEB2 ",b"IEB1 "),
                    raw+b"1 "+NEW.encode()+b"\n",b"\n"*(vault.MAX_BLOCKS+2)):
            with self.assertRaises(agent.Refused):
                self.v.capture(lambda *_:bad,self.fail)
            self.assertEqual(self.v.generations(),[saved])
        def corrupted(op,body):
            data=self.stable_pull(op,body)
            return bytes(len(data)) if op=="archive-block" else data
        with self.assertRaises(agent.Refused):
            self.v.capture(corrupted,self.fail)
        self.assertEqual(self.v.generations(),[saved])
        row=self.v.capture(self.stable_pull,self.fail)
        row["lanes"][0]["sizes"][0]+=1
        fleet.save(self.v.path,[row])
        with self.assertRaises(agent.Refused):
            self.v.export(self.root/"broken")

    def test_tunnel_negotiates_with_old_hosts_and_bounds_large_indexes(self):
        link=self.root/"starter.link"
        link.write_text("12345/"+OLD)
        link.chmod(0o600)
        pull=vault.tunnel(self.root)
        with patch.object(vault.http.client,"HTTPConnection") as socket:
            conn=socket.return_value
            r=conn.getresponse.return_value
            r.status=200
            for header,data in [(None,b"IEB1 old"),("stable",b"IEB2 "+bytes(70000))]:
                r.length=len(data)
                r.read.return_value=data
                r.getheader.return_value=header
                self.assertEqual(pull("archive",GROUP+"/0"),data)
                self.assertEqual(conn.request.call_args[1]["headers"]["X-Infinite-Archive"],"stable")
            r.getheader.return_value=None
            with self.assertRaises(agent.Refused):
                pull("archive",GROUP+"/0")
            r.length=vault.MAX_INDEX+1
            with self.assertRaises(agent.Refused):
                pull("archive",GROUP+"/0")
            r.status=409
            with self.assertRaises(vault.Unavailable):
                pull("archive",GROUP+"/0")
            r.status=429
            with self.assertRaises(vault.Busy):
                pull("archive-block",NEW+"/1")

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
        existing=dict(backup=dict(ok=True),drill=dict(status="passed"),
                      acceptance=dict(status="failed",stage="reconnect"))
        board.data=copy.deepcopy(existing)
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
        self.assertEqual({k:board.data[k] for k in existing},existing)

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

    def test_login_preserves_only_bounded_ticket_lifetimes(self):
        from unittest.mock import MagicMock
        data=dict(mapId=2,channelId=1,mapEpoch="7",nodeId=1,token="one")
        response=MagicMock(status=200)
        response.getheader.return_value=""
        with patch.object(login.http.client,"HTTPConnection") as connection:
            connection.return_value.getresponse.return_value=response
            for ttl in (None,10000,"10000",True,0,-1,60001):
                response.read.return_value=json.dumps(dict(data,ticketTtlMs=ttl))
                code,_,grant=self.b.nodes[0].request(2,100,login.SESSION)
                self.assertEqual(code,200)
                self.assertEqual(grant.get("ticketTtlMs"),10000 if ttl==10000 else None)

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
            self.assertNotIn("wtCommandAssist",result)
            for value in [True, "1", 2, 1]:
                response.read.return_value=json.dumps(dict(data,wtCommandAssist=value))
                self.assertEqual("wtCommandAssist" in node.request(2,100,login.SESSION)[2],
                                 type(value) is int and value == 1)
            response.read.return_value=json.dumps(dict(data,wtCertHashSha256="broken",wtCommandAssist=1))
            self.assertNotIn("wtCommandAssist",node.request(2,100,login.SESSION)[2])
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
