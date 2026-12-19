"""Local independent replica tests. No SSH account or real game data required."""
from contextlib import contextmanager
import io
import json
from pathlib import Path
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

import agent
import fleet
import offsite
import test_fleet
import vault
import web


class Independent(unittest.TestCase):
    def setUp(self):
        self.game=test_fleet.BackupTest()
        self.game.setUp()
        self.addCleanup(self.game.doCleanups)
        self.src=self.game.v
        self.home=self.game.root/"independent"
        self.home.mkdir(mode=0o700)
        self.dest=vault.Vault.replica(self.home,self.src.group)
        self.ack=self.src.root/"offsite.json"

    def capture(self):
        self.game.seq+=1
        return self.src.capture(self.game.stable_pull,self.fail)

    @contextmanager
    def pipe(self):
        cmd=[sys.executable,"-I","-B",offsite.__file__,"--config",str(self.game.root/"fleet.json"),"serve"]
        with subprocess.Popen(cmd,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE) as proc:
            try:
                yield proc
            finally:
                proc.stdin.close()
                proc.stdout.close()
                code=proc.wait(timeout=10)
            self.assertEqual(code,0,proc.stderr.read())

    def pull(self):
        with self.pipe() as proc:
            return offsite.receive(self.dest,proc.stdout,proc.stdin,1024)

    def test_dedup_unchanged_incremental_and_receiver_repair(self):
        src=self.capture()
        full=self.pull()
        self.assertEqual(full["sent"],src["sent"])
        self.assertEqual(full["start"],src["start"])
        self.assertEqual(self.pull()["sent"],0)
        self.assertEqual(len(self.dest.generations()),1)
        (self.dest.blocks/full["lanes"][0]["blocks"][1]).write_bytes(b"torn")
        self.assertEqual(self.pull()["sent"],vault.STABLE_BLOCK)
        changed=self.capture()
        delta=self.pull()
        self.assertEqual(delta["sent"],changed["sent"])
        self.assertLess(delta["sent"],full["sent"]//100)
        self.assertEqual(self.dest.verify(delta),src["identity"])
        self.assertEqual(len(self.dest.generations()),2)

    def test_fixed_layout_and_catalogue_repair(self):
        first=self.game.capture()
        self.pull()
        self.dest.path.unlink()
        self.assertEqual(self.pull()["sent"],0)
        self.assertEqual(self.dest.generations()[0]["lanes"],first["lanes"])

    def test_interrupted_first_copy_reuses_durable_blocks(self):
        src=self.capture()
        save=self.dest.store
        def interrupted(key,data):
            save(key,data)
            raise ConnectionResetError()
        with patch.object(self.dest,"store",interrupted),self.assertRaises(ConnectionResetError):
            self.pull()
        self.assertFalse(self.ack.exists())
        self.assertEqual(self.dest.generations(),[])
        self.assertEqual(self.pull()["sent"],src["sent"]-src["lanes"][0]["sizes"][0])

    def test_source_corruption_then_whole_source_loss(self):
        original=self.capture()
        saved=self.pull()
        ack=self.ack.read_bytes()
        item=self.capture()
        (self.src.blocks/item["lanes"][0]["blocks"][0]).write_bytes(b"broken")
        with self.assertRaises(agent.Refused):
            self.pull()
        self.src.path.unlink()
        self.src.mirror.unlink()
        for path in self.src.blocks.iterdir():
            path.unlink()
        with self.assertRaises(agent.Refused):
            self.pull()
        self.assertEqual(self.ack.read_bytes(),ack)
        self.assertEqual(self.dest.generations(),[saved])
        self.assertEqual(self.dest.verify(saved),original["identity"])

    def test_full_disk_cannot_ack_or_prune(self):
        self.capture()
        saved=self.pull()
        ack=self.ack.read_bytes()
        self.capture()
        with patch("vault.atomic_file",side_effect=vault.LowSpace("full")),self.assertRaises(vault.LowSpace):
            self.pull()
        self.assertEqual(self.ack.read_bytes(),ack)
        self.assertEqual(self.dest.generations(),[saved])
        self.dest.verify(saved)
        self.assertGreater(self.pull()["sent"],0)

    def test_lost_ack_can_retry_after_successful_commit(self):
        self.capture()
        write=offsite.send
        def drop(out,data):
            if len(data)==64:
                raise ConnectionError()
            write(out,data)
        with patch("offsite.send",drop),self.assertRaises(ConnectionError):
            self.pull()
        self.assertFalse(self.ack.exists())
        self.assertEqual(len(self.dest.generations()),1)
        self.assertEqual(self.pull()["sent"],0)
        self.assertTrue(self.ack.exists())
        self.assertEqual(len(self.dest.generations()),1)

    def test_no_time_or_sequence_rollback(self):
        src=self.capture()
        self.pull()
        self.capture()
        newer=self.pull()
        ack=self.ack.read_bytes()
        for stale in [src,dict(newer,start=newer["start"]-60,finish=newer["finish"]-60)]:
            self.src._publish([stale])
            with self.assertRaises(agent.Refused):
                self.pull()
        self.assertEqual(self.ack.read_bytes(),ack)
        self.assertEqual(self.dest.generations()[0],newer)

    def test_reject_unrelated_lineage_and_malformed_paths_before_requesting_blocks(self):
        original=self.capture()
        self.pull()
        for field,value in [("identity","0"*64),("prefix",original["prefix"]+"x"),
                            ("mark","1"*64),("blocks",["../other"]),("sizes",[1])]:
            item=json.loads(offsite.manifest(original))
            if field in item:
                item[field]=value
            else:
                item["lanes"][0][field]=value
            raw=vault.encode(item)
            incoming,out=io.BytesIO(),io.BytesIO()
            offsite.send(incoming,vault.encode(dict(protocol="IEO1",start=original["start"],
                         finish=original["finish"],digest=vault.digest(raw))))
            offsite.send(incoming,raw)
            incoming.seek(0)
            with self.assertRaises(agent.Refused):
                offsite.receive(self.dest,incoming,out,256)
            out.seek(0)
            offsite.read(out,256)
            self.assertEqual(out.read(),b"")

    def test_past_only_recovery_and_damaged_head(self):
        with patch("time.time",return_value=1000):
            self.capture()
        first=self.pull()
        with patch("time.time",return_value=2000):
            self.capture()
        latest=self.pull()
        self.assertEqual(self.dest._recovery(2000)[0],first)
        with self.assertRaises(vault.Damaged):
            self.dest._recovery(1000)
        (self.dest.blocks/latest["lanes"][0]["blocks"][0]).unlink()
        self.assertEqual(self.dest.recovery(),(first,1,False))
        self.dest.path.unlink()
        self.assertEqual(self.dest.recovery(),(first,1,True))

    def test_hourly_daily_points_survive_rapid_changes(self):
        history=[]
        for t in range(0,10*86400,300):
            history=offsite.retained(dict(start=t,lanes=[t]),history)
            self.assertLessEqual(len(history),vault.KEEP)
        points=[r["start"] for r in history]
        self.assertEqual(points[:8],list(range(t,t-2400,-300)))
        self.assertTrue(all(i*86400 in points for i in range(2,10)))
        self.assertTrue(all((240-i)*3600 in points for i in range(1,9)))

    def test_board_only_reports_original_age_and_safe_fields(self):
        with patch("time.time",return_value=int(time.time())-2400):
            original=self.capture()
        self.pull()
        config=self.game.root/"fleet.json"
        fleet.save(config,dict(json.loads(config.read_bytes()),origin="https://test.example"))
        board=web.Board(config)
        self.assertEqual(board.snapshot()["offsite"],dict(unknown=True))
        board.drill_host=dict(backupId=original["identity"])
        view=board.snapshot()["offsite"]
        self.assertEqual(set(view),{"age","confirmedAge","sent"})
        self.assertGreaterEqual(view["age"],2400)
        self.assertLess(view["confirmedAge"],60)
        self.ack.write_text("bad")
        self.assertEqual(board.snapshot()["offsite"],dict(unknown=True))

    def test_recovery_never_publishes_on_failed_boot_or_overwrites(self):
        self.capture()
        self.pull()
        launch=self.home/"test"
        launch.write_bytes(b"\x7fELF\x02\x01"+bytes(12)+b"\x3e\0")
        cfg=dict(node=1,version=agent.digest(launch))
        launch.rename(self.home/cfg["version"])
        target=self.home/"rescue"
        with patch("rehearsal.boot",return_value=(24,None)),self.assertRaises(agent.Refused):
            offsite.restore(self.dest,cfg,target)
        self.assertFalse(target.exists())
        def damage(root,node):
            (root.parent/"recover"/"0.ieb").write_bytes(b"corrupt")
            return 0,time.monotonic_ns()
        with patch("rehearsal.boot",damage),self.assertRaises(agent.Refused):
            offsite.restore(self.dest,cfg,target)
        self.assertFalse(target.exists())
        target.mkdir()
        with self.assertRaises(agent.Refused):
            offsite.restore(self.dest,cfg,target)
        with self.assertRaises(agent.Refused):
            offsite.restore(self.dest,cfg,self.dest.root/"bad")

    def test_periodic_drill_runs_offline_and_rechecks_new_binary(self):
        cfg=dict(version="a"*64)
        calls=[]
        def pause(seconds):
            calls.append(seconds)
            if len(calls)==2:
                cfg["version"]="b"*64
            if len(calls)==3:
                raise KeyboardInterrupt
        with patch("offsite.open_replica",return_value=(self.dest,cfg)), \
                patch("offsite.pull",side_effect=ConnectionError()), \
                patch("offsite.restore") as drill,patch("sys.stderr",io.StringIO()), \
                patch("time.sleep",pause),self.assertRaises(KeyboardInterrupt):
            offsite.replicate(self.home/"replica.json",True)
        self.assertEqual(calls,[60,60,60])
        self.assertEqual(drill.call_count,2)
        drill.assert_called_with(self.dest,cfg,strict=True)

    def test_strict_drill_rejects_an_older_good_replica(self):
        self.capture()
        self.pull()
        self.capture()
        latest=self.pull()
        (self.dest.blocks/latest["lanes"][0]["blocks"][0]).unlink()
        launch=self.home/"binary"
        launch.write_bytes(b"\x7fELF\x02\x01"+bytes(12)+b"\x3e\0")
        cfg=dict(node=1,version=agent.digest(launch),group=self.src.group,source="resource",kib=256)
        config=self.home/"replica.json"
        offsite.pin(config,cfg,launch)
        with self.assertRaises(agent.Refused):
            offsite.pin(config,dict(cfg,version="0"*64),launch)
        launch.write_bytes(launch.read_bytes()+b"candidate")
        candidate=dict(cfg,version=agent.digest(launch))
        with patch("offsite.restore",side_effect=agent.Refused("failed")),self.assertRaises(agent.Refused):
            offsite.pin(config,candidate,launch,self.dest)
        self.assertEqual(offsite.open_replica(config)[1],cfg)
        with patch("rehearsal.boot") as boot,self.assertRaises(vault.Damaged):
            offsite.restore(self.dest,cfg,strict=True)
        boot.assert_not_called()

    def test_invalid_config_and_oversized_frame(self):
        cfg=dict(source="example",group=self.src.group,node=1,kib=256,version="0"*64)
        offsite.validate_config(cfg)
        for bad in [dict(source="-v"),dict(source="a b"),dict(kib=0),dict(group="../.."),dict(node=True)]:
            with self.assertRaises(agent.Refused):
                offsite.validate_config(dict(cfg,**bad))
        for malformed in (b"",b"\xff"*4,b"\x00\x00\x00\x04x"):
            with self.assertRaises(agent.Refused):
                offsite.read(io.BytesIO(malformed),256)


if __name__=="__main__":
    unittest.main()
