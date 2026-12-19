"""Linux tests for tiered retention, shared-host admission and portal hold requests."""
import calendar
import io
import json
import os
import signal
import time
import unittest
from unittest.mock import patch

import agent
import capacity
import fleet
import longterm
import offsite
import test_offsite
import vault
import web


class LongHistory(unittest.TestCase):
    def setUp(self):
        self.test=test_offsite.Independent()
        self.test.setUp()
        self.addCleanup(self.test.doCleanups)
        self.home=self.test.home
        self.src=self.test.src
        self.cfg=dict(group=self.src.group,node=1,version="1"*64,source="trusted",kib=256)
        # CI hosts can have much less than the real website reserve.
        floor=patch.object(longterm,"FLOOR",0)
        floor.start()
        self.addCleanup(floor.stop)

    def enable(self):
        self.store=longterm.initialize(self.home,self.cfg,self.test.dest)
        self.test.dest=self.store
        return self.store

    def capture(self,at=None):
        with patch("time.time",return_value=at or int(time.time())):
            self.test.capture()
        self.test.pull()
        return self.store.load()["rows"][0]

    def test_retention_by_capture_clock_and_tiers(self):
        now=calendar.timegm((2026,12,19,12,0,0))
        rows=[]
        for i in range(5500):
            rows.append(dict(start=now-i*300,id=str(i)))
        for i in range(20,1200):
            rows.append(dict(start=now-i*86400,id=str(i+10000)))
        kept=longterm.retain(rows,["1000","10364"])
        self.assertEqual(len(set(row["id"] for row in kept)),len(kept))
        self.assertLess(len(kept),650)
        self.assertTrue({"1000","10364"}.issubset({r["id"] for r in kept}))
        tiers=[longterm.policy(r["start"],now)[0] for r in kept]
        self.assertEqual(tiers.count(0),288)
        self.assertGreaterEqual(tiers.count(1),144)
        self.assertGreaterEqual(tiers.count(2),83)
        self.assertGreaterEqual(tiers.count(3),39)
        self.assertGreaterEqual(tiers.count(4),27)
        self.assertEqual(kept,longterm.retain(kept,["1000","10364"]))

    def test_migration_pins_blocks_and_preserves_old_catalogue(self):
        self.test.capture()
        self.test.pull()
        old=self.test.dest
        raw=old.path.read_bytes()
        config=self.home/"replica.json"
        fleet.save(config,self.cfg)
        offsite.enable_shared(config,200)
        migrated,cfg=offsite.open_replica(config)
        self.assertTrue(cfg["shared"])
        self.assertEqual(migrated.generations()[0]["lanes"],old.generations()[0]["lanes"])
        self.assertEqual(raw,old.path.read_bytes())
        for f in old.blocks.iterdir():
            f.unlink()
        self.assertEqual(migrated.audit(),1)
        with self.assertRaises(agent.Refused):
            offsite.enable_shared(config,200)

    def test_irrecoverable_head_or_secret_must_not_start_over(self):
        store=self.enable()
        self.capture()
        for path in [store.head,store.key]:
            previous=path.read_bytes()
            path.unlink()
            with self.assertRaises(vault.Damaged):
                self.test.pull()
            self.assertFalse(path.exists())
            vault.atomic_file(path,previous)
        self.assertEqual(store.audit(),1)

    def test_replayed_valid_indexes_or_forged_hold_lists_fail_closed(self):
        store=self.enable()
        row=self.capture()
        old=(store.root/("series"+store.slot)).read_bytes()
        store.protect(row["id"],True)
        active=store.root/("series"+store.slot)
        backup=store.root/("series"+store.slot+".copy")
        raw=active.read_bytes()
        active.write_bytes(old)
        self.assertEqual(store.load()["holds"],[row["id"]])
        self.assertTrue(store.degraded)
        with self.assertRaises(agent.Refused):
            store.sweep(int(time.time()))
        backup.write_bytes(vault.encode(dict(json.loads(raw),holds=[])))
        with self.assertRaises(vault.Damaged):
            self.test.pull()
        backup.write_bytes(old)
        with self.assertRaises(vault.Damaged):
            store.load()
        active.write_bytes(raw)
        self.assertEqual(store.load()["holds"],[row["id"]])

    def test_crash_at_each_publication_boundary_keeps_verified_history(self):
        store=self.enable()
        row=self.capture()
        for stop in (1,2,3):
            pid=os.fork()
            if not pid:
                count=0
                write=longterm.write
                def crash(path,data):
                    nonlocal count
                    write(path,data)
                    count+=1
                    if count==stop:
                        os.kill(os.getpid(),signal.SIGKILL)
                with patch("longterm.write",crash):
                    store.protect(row["id"],True)
                os._exit(2)
            self.assertEqual(os.waitpid(pid,0)[1],signal.SIGKILL)
            state=store.load()
            self.assertEqual(state["holds"],[row["id"]] if stop==3 else [])
            self.assertEqual(store.audit(),1)

    def test_sweep_keeps_pinned_and_shared_blocks_only(self):
        store=self.enable()
        start=int(time.time())-2*longterm.DAY
        old=self.capture(start)
        store.protect(old["id"],True)
        for i in range(1,5):
            self.capture(start+i)
        self.assertEqual(len(store.load()["rows"]),3)
        before=len(list(store.blocks.iterdir()))
        store.sweep(int(time.time()))
        self.assertLess(len(list(store.blocks.iterdir())),before)
        self.assertEqual(store.audit(),3)
        self.assertEqual(store.account(),store.load()["used"])
        store.protect(old["id"],False)
        self.capture()
        with self.assertRaises(agent.Refused):
            store.selected(old["id"])

    def test_bad_manifest_prevents_cleanup_and_exact_selection_never_falls_back(self):
        store=self.enable()
        old=self.capture()
        new=self.capture()
        paths=[store.points/(new["manifest"]+s) for s in ("",".copy")]
        before=set(store.blocks.iterdir())
        paths[0].write_bytes(b"torn")
        self.assertEqual(store.selected(new["id"])["start"],new["start"])
        paths[1].unlink()
        with self.assertRaises(vault.Damaged):
            store.sweep(int(time.time()))
        self.assertEqual(before,set(store.blocks.iterdir()))
        with self.assertRaises(vault.Damaged):
            store.export(self.home/"failed",new["id"])
        self.assertFalse((self.home/"failed").exists())
        self.assertEqual(store.recovery()[0],store.selected(old["id"]))

    def test_quota_disk_and_pressure_abort_without_acknowledging(self):
        store=self.enable()
        row=self.capture()
        ack=self.test.ack.read_bytes()
        self.test.capture()
        for guard in (patch.object(store,"cap",1024),patch.object(longterm,"FLOOR",10**18)):
            with guard,self.assertRaises(vault.LowSpace):
                self.test.pull()
        with patch.object(store,"sample",side_effect=capacity.Deferred("io")),self.assertRaises(capacity.Deferred):
            self.test.pull()
        self.assertEqual(self.test.ack.read_bytes(),ack)
        self.assertEqual(store.load()["rows"],[row])
        self.assertGreater(self.test.pull()["sent"],0)

    def test_board_hold_needs_fresh_nonce_and_receiver_confirmation(self):
        store=self.enable()
        key=self.capture()["id"]
        config=self.test.game.root/"fleet.json"
        fleet.save(config,dict(json.loads(config.read_bytes()),origin="https://test.example"))
        board=web.Board(config)
        board.at=time.monotonic()
        board.drill_host=dict(backupId=store.load()["identity"])
        base=board.snapshot()
        request=f'{base["group"]}/{base["nonce"]}/protect/'
        for bad in ["../"+key,"0"*24,"F"*24]:
            with self.assertRaises(agent.Refused):
                board.command(request+bad)
        result=board.command(request+key)
        self.assertEqual(result["offsite"]["history"]["pending"],key)
        self.assertFalse(store.load()["holds"])
        with self.assertRaises(agent.Refused):
            board.command(request+key)
        self.capture()
        saved=board.snapshot()["offsite"]["history"]
        self.assertFalse(saved["pending"])
        offline=offsite.receipt(self.src.root,None,int(time.time()))
        self.assertTrue(offline["unknown"])
        self.assertEqual(saved,offline["history"])
        with self.assertRaises(agent.Refused):
            offsite.request_hold(self.src.root,key,offline)
        self.assertTrue(any(k==key and n>=8 for _,k,n in saved["points"]))
        store.protect(key,False)
        self.test.pull()
        self.assertFalse(store.load()["holds"])
        self.assertFalse((self.src.root/"protect.json").exists())

    def test_nightly_scrub_reports_torn_archived_block_freezes_gc_and_requires_audit(self):
        store=self.enable()
        old=self.capture()
        changed=self.capture()
        before=int(time.time())
        unique=set(offsite.keys(store.selected(old["id"])))-set(offsite.keys(store.selected(changed["id"])))
        path=store.blocks/next(iter(unique))
        good=path.read_bytes()
        path.write_bytes(b"torn")
        with self.assertRaises(vault.Damaged):
            store.scrub(before)
        garbage=store.blocks/("a"*64)
        garbage.write_bytes(b"unreferenced")
        store.sweep(before)
        self.assertTrue(garbage.exists())
        self.test.pull()
        self.assertEqual(json.loads(self.test.ack.read_bytes())["history"]["alert"],old["id"])
        with self.assertRaises(vault.Damaged):
            store.audit()
        path.write_bytes(good)
        self.assertEqual(store.audit(),2)
        store.scrub(before)
        self.assertEqual(store.load()["reviewed"],before)
        store.sweep(before)
        self.assertFalse(garbage.exists())
        self.assertFalse(store.load()["alert"])

    def test_bounded_reports_reject_untrusted_rows(self):
        data=dict(used=12,cap=100,available=20,checked=1,audit=0,
                  points=[[5000-i,f"{i:024x}",0] for i in range(longterm.MAX_POINTS)])
        self.assertLess(len(vault.encode(longterm.safe_view(data,5000))),60000)
        for row in [[1,"<html>",0],[1,"1"*24,42],[5001,"1"*24,0],[1,"1"*24,True]]:
            with self.assertRaises(agent.Refused):
                longterm.safe_view(dict(data,points=[row]),5000)

    def test_unreadable_hold_reports_alert_without_stalling_new_captures(self):
        store=self.enable()
        old=self.capture()
        newer=self.capture()
        broken=set(offsite.keys(store.selected(old["id"])))-set(offsite.keys(store.selected(newer["id"])))
        (store.blocks/next(iter(broken))).unlink()
        fleet.save(self.src.root/"protect.json",dict(id=old["id"]))
        current=self.capture()
        self.assertNotEqual(current,newer)
        report=json.loads(self.test.ack.read_bytes())["history"]
        self.assertEqual(report["alert"],old["id"])
        self.assertEqual(report["points"][0][1],current["id"])
        self.assertFalse(store.load()["holds"])

    def test_admission_and_scrub_must_not_sample_the_same_cpu_tick(self):
        store=self.enable()
        with patch("time.monotonic",return_value=10) as now,patch("longterm.guard") as admit:
            watcher=admit.return_value
            watcher.sample.return_value=True
            store.start_watch()
            store.sample()
            now.return_value=10.999
            store.sample()
            watcher.sample.assert_not_called()
            now.return_value=11
            with self.assertRaises(capacity.Deferred):
                store.sample()
            watcher.sample.assert_called_once_with(running=True)
            admit.side_effect=capacity.Deferred("io")
            with self.assertRaises(capacity.Deferred):
                store.start_watch()

    def test_drill_waits_for_spare_cpu_without_delaying_normal_pulls(self):
        with patch("capacity.memory",return_value=4096),patch("capacity.pressure",return_value=0), \
                patch("capacity.ticks") as ticks,patch("time.sleep") as sleep:
            ticks.side_effect=[(100*i,35*i,0,0) for i in range(4)]
            with self.assertRaises(capacity.Deferred) as caught:
                longterm.guard(drill=True)
            self.assertEqual(caught.exception.report["reason"],"cpu")
            self.assertEqual([args[0] for args,_ in sleep.call_args_list],[2,2,2])
            ticks.side_effect=[(0,0,0,0),(100,42,0,0),(200,76,0,0)]
            self.assertEqual(longterm.guard(drill=True).streak,0)
            ticks.side_effect=[(0,0,0,0),(100,42,0,0)]
            sleep.reset_mock()
            self.assertEqual(longterm.guard().streak,0)
            sleep.assert_called_once_with(.35)

    def test_host_memory_floor_differs_between_pulls_and_drills(self):
        with patch("capacity.admit",return_value="quiet"),patch("capacity.memory") as memory:
            memory.return_value=1535
            with self.assertRaises(capacity.Deferred):
                longterm.guard()
            memory.return_value=1536
            self.assertEqual(longterm.guard(),"quiet")
            with self.assertRaises(capacity.Deferred):
                longterm.guard(drill=True)
            memory.return_value=3072
            self.assertEqual(longterm.guard(drill=True),"quiet")

    def test_shared_scheduler_yields_and_avoids_daytime_drills(self):
        store=self.enable()
        self.capture()
        for busy,night,expect in [(True,True,False),(False,False,False),(False,True,True)]:
            with patch("offsite.open_replica",return_value=(store,dict(self.cfg,shared=True))), \
                    patch("offsite.pull",side_effect=ConnectionError()) as pull, \
                    patch("longterm.guard",return_value=None,side_effect=capacity.Deferred("cpu") if busy else None), \
                    patch("longterm.quiet_hour",return_value=night), patch.object(store,"sweep"), \
                    patch("time.sleep",side_effect=KeyboardInterrupt),patch("sys.stderr",io.StringIO()), \
                    patch("offsite.restore") as boot,self.assertRaises(KeyboardInterrupt):
                offsite.replicate(None,True)
            self.assertEqual(pull.called,not busy)
            self.assertEqual(boot.called,expect)
        self.assertGreater(store.load()["checked"],0)


if __name__=="__main__":
    unittest.main()
