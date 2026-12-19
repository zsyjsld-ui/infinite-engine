"""Local storage faults with synthetic, independently versioned lanes."""
import errno
import os
from pathlib import Path
import signal
import subprocess
import sys
import unittest
from unittest.mock import patch

import agent
import fleet
import test_fleet
import vault


class BackupFaults(unittest.TestCase):
    def setUp(self):
        self.src=test_fleet.BackupTest()
        self.src.setUp()
        self.addCleanup(self.src.doCleanups)
        self.v=self.src.v
        self.output=self.src.root/"recovered"

    def save(self,seq):
        self.src.seq=seq
        return self.v.capture(self.src.stable_pull,self.fail)

    def reopen(self):
        self.v=vault.Vault(self.src.root/"fleet.json")
        self.src.v=self.v

    def damage(self,item,lane):
        (self.v.blocks/item["lanes"][lane]["blocks"][0]).write_bytes(b"torn")

    def test_recovery_picks_one_complete_generation_and_cannot_authorize_switch(self):
        old,middle,new=[self.save(i) for i in range(5,8)]
        self.damage(new,0)
        self.damage(middle,1)
        host=dict(group=self.v.group,slots=[1,2],backupId=old["identity"])
        with self.assertRaises(vault.Damaged),self.v.release_point(host):
            self.fail("release must not pick a different generation")
        with self.assertRaises(vault.Damaged):
            self.v.export(self.output,host=host)
        with self.assertRaises(agent.Refused):
            self.v.export(self.output,None,host=host)
        self.assertFalse(self.output.exists())
        self.assertEqual(self.v.recovery(),(old,2,False))
        self.assertEqual(self.v.export(self.output,None),old)
        for i,lane in enumerate(old["lanes"]):
            self.assertEqual(vault.digest((self.output/f"{i}.ieb").read_bytes()),lane["digest"])
        self.damage(old,0)
        with self.assertRaises(vault.Damaged):
            self.v.recovery()

    def test_missing_or_damaged_catalogue_never_reinitializes_or_prunes(self):
        old,new=self.save(5),self.save(6)
        catalogue=self.v.path.read_bytes()
        self.assertEqual(catalogue,self.v.mirror.read_bytes())
        keys=set(self.v.blocks.iterdir())
        for bad in (None,b"[{",b"[]",b"\xff",catalogue.replace(b'"seq":6',b'"seq":3',1)):
            if bad is None:
                self.v.path.unlink()
            else:
                self.v.path.write_bytes(bad)
            self.reopen()
            with self.assertRaises(agent.Refused):
                self.save(3)
            self.assertEqual(self.v.recovery(),(new,0,True))
            self.assertEqual(keys,set(self.v.blocks.iterdir()))
            with self.assertRaises(vault.Damaged):
                self.v.export(self.output)
        self.damage(new,1)
        self.assertEqual(self.v.export(self.output,None),old)
        self.v.path.unlink()
        self.v.mirror.unlink()
        with self.assertRaises(vault.Damaged):
            self.save(7)
        self.assertEqual(keys,set(self.v.blocks.iterdir()))

    def test_exact_mirror_can_repair_only_after_fresh_verification(self):
        prior=self.save(5)
        self.v.path.unlink()
        with self.assertRaises(vault.Damaged):
            self.v.export(self.output)
        self.assertEqual(self.save(6)["identity"],prior["identity"])
        self.assertEqual(self.v.path.read_bytes(),self.v.mirror.read_bytes())
        self.assertEqual(self.v.generations()[1],prior)
        self.kill_writer(7,"rename-generations.json")
        self.v.path.unlink()
        with self.assertRaises(vault.Damaged):
            self.save(8)
        self.assertEqual(self.v.recovery()[1:],(0,True))
        self.assertFalse(self.v.path.exists())

    def test_stale_valid_primary_cannot_look_fresh(self):
        self.save(5)
        stale=self.v.path.read_bytes()
        new=self.save(6)
        self.v.path.write_bytes(stale)
        host=dict(slots=[1,2],backupId=new["identity"])
        with self.assertRaises(vault.Damaged),self.v.release_point(host):
            self.fail("stale catalogue approved a switch")
        self.assertEqual(self.v.recovery(),(new,0,True))
        self.save(7)
        self.assertEqual(self.v.generations()[1],new)

    def test_cli_default_is_strict_and_only_explicit_rescue_selects_an_older_copy(self):
        def command(*args):
            return subprocess.run([sys.executable,"-B",vault.__file__,"--config",
                                   self.src.root/"fleet.json",*args],capture_output=True,text=True)
        self.save(5)
        self.damage(self.save(6),1)
        failed=command("export",self.output)
        self.assertNotEqual(failed.returncode,0)
        self.assertIn("校验失败",failed.stderr)
        self.assertNotIn("Traceback",failed.stderr)
        self.assertFalse(self.output.exists())
        for result in (command("check"),command("export",self.output,"--latest-valid")):
            self.assertEqual(result.returncode,0,result.stderr)
            self.assertIn("批次 1",result.stdout)
            self.assertIn("可能丢失",result.stdout)
        self.assertTrue((self.output/"index").is_file())

    def test_concurrent_export_destination_survives(self):
        self.save(5)
        publish=vault.publish_export
        def race(root,dest):
            dest.mkdir()
            publish(root,dest)
        with patch.object(vault,"publish_export",race),self.assertRaises(FileExistsError):
            self.v.export(self.output)
        self.assertEqual(list(self.output.iterdir()),[])

    def test_shared_corruption_rejects_all_until_repaired(self):
        old=self.save(5)
        self.save(6)
        shared=self.v.blocks/old["lanes"][0]["blocks"][1]
        shared.write_bytes(bytes(vault.STABLE_BLOCK))
        with self.assertRaises(vault.Damaged):
            self.v.export(self.output,None)
        self.assertFalse(self.output.exists())
        self.assertEqual(self.save(6)["sent"],vault.STABLE_BLOCK)
        self.assertEqual(self.v.recovery()[1:],(0,False))
        self.assertEqual(self.v.verify(old),old["identity"])

    def test_other_lane_history_and_forked_mark_cannot_replace_a_good_backup(self):
        original=self.save(5)
        fetch=self.src.stable_pull
        for old,new in ((b"b"*32,b"c"*32),(test_fleet.NEW.encode(),b"c"*64)):
            def changed(op,body):
                raw=fetch(op,body)
                if op!="archive" or self.src.lane!=1:
                    return raw
                blocks=self.src.blocks
                before=vault.digest(b"".join(blocks)).encode()
                header=blocks[0]
                blocks[0]=header.replace(old,new)
                return raw.replace(before,vault.digest(b"".join(blocks)).encode()).replace(
                    vault.digest(header).encode(),vault.digest(blocks[0]).encode())
            with self.assertRaises(agent.Refused):
                self.v.capture(changed,self.fail)
            self.assertEqual(self.v.generations(),[original])

    def test_legacy_catalogue_can_be_upgraded_without_replacing_its_data(self):
        legacy=self.src.capture()
        legacy.pop("identity")
        for lane in legacy["lanes"]:
            del lane["mark"]
        self.v.mirror.unlink()
        self.v.fence.unlink()
        fleet.save(self.v.path,[legacy])
        self.assertEqual(self.v.generations(),[legacy])
        self.save(6)
        self.v.path.unlink()
        self.assertEqual(self.v.recovery()[1:],(0,True))

    def test_write_failure_preserves_previous_and_cleans_scratch(self):
        old=self.save(5)
        original=self.v.path.read_bytes()
        for code in (errno.ENOSPC,errno.EDQUOT,errno.EIO):
            with patch("os.fsync",side_effect=OSError(code,"blocked")),self.assertRaises(OSError):
                self.save(6)
            self.assertFalse(list(self.v.blocks.glob(".vault-*.tmp")))
            self.assertEqual(self.v.path.read_bytes(),original)
        with patch("os.fsync",side_effect=OSError(errno.ENOSPC,"full")),self.assertRaises(OSError):
            self.v.export(self.output,None)
        self.assertFalse(self.output.exists())
        self.assertEqual(self.v.recovery(),(old,0,False))

    def kill_writer(self,seq,edge):
        # Fork a single-purpose child. Stop after the real fsync or rename.
        pid=os.fork()
        if pid==0:
            replace=Path.replace
            fsync=os.fsync
            def interrupted(at):
                if at==edge:
                    os.kill(os.getpid(),signal.SIGKILL)
            def renamed(path,dest):
                answer=replace(path,dest)
                interrupted("rename-"+("block" if dest.parent==self.v.blocks else dest.name))
                return answer
            def synced(fd):
                fsync(fd)
                name=Path(os.readlink(f"/proc/self/fd/{fd}"))
                if name.parent==self.v.blocks:
                    interrupted("sync-block")
                if name.name.startswith(".vault-generations."):
                    interrupted("sync-"+name.name[7:-4])
            try:
                with patch.object(Path,"replace",renamed),patch("os.fsync",synced):
                    self.save(seq)
            finally:
                os._exit(77)
        _,status=os.waitpid(pid,0)
        self.assertTrue(os.WIFSIGNALED(status))
        self.assertEqual(os.WTERMSIG(status),signal.SIGKILL)
        self.reopen()

    def test_first_capture_interruption_is_resumable(self):
        for edge in ("sync-block","rename-block","rename-generations.fence","sync-generations.json"):
            self.kill_writer(5,edge)
            self.assertFalse(self.v.path.exists())
        self.save(5)
        self.assertFalse(self.v.initial.exists())
        self.assertFalse(list(self.v.blocks.glob(".vault-*.tmp")))

    def test_real_process_loss_across_publication_boundaries(self):
        self.save(5)
        with patch.object(vault,"KEEP",2):
            for i,edge in enumerate(("sync-block","rename-block","sync-generations.fence",
                                     "rename-generations.fence","sync-generations.json",
                                     "rename-generations.json","sync-generations.mirror",
                                     "rename-generations.mirror"),6):
                with self.subTest(edge=edge):
                    previous=self.v.generations()[0]
                    self.kill_writer(i,edge)
                    for path in (self.v.path,self.v.mirror):
                        for entry in self.v._read(path):
                            self.assertEqual(self.v.verify(entry),previous["identity"])
                    head=self.v.recovery()[0]
                    expected=i if edge in ("rename-generations.json","sync-generations.mirror",
                                           "rename-generations.mirror") else i-1
                    self.assertEqual([r["seq"] for r in head["lanes"]],[expected]*2)
                    self.save(i)
                    self.assertEqual(len(self.v.generations()),2)
                    self.assertEqual(self.v.path.read_bytes(),self.v.mirror.read_bytes())
                    self.assertFalse(list(self.v.root.rglob(".vault-*.tmp")))


if __name__=="__main__":
    unittest.main()
