"""Offline first-boot checks. No package installation, cloud account or service required."""
import ipaddress
import os
import runpy
import subprocess
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import patch, MagicMock

installer = types.SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("install.py"))))
globals_ = installer.install.__globals__
local = ipaddress.ip_address("fd7a:115c:a1e0:4::1")
hub = "fd7a:115c:a1e0:1::1"
ticket = "IEA1-1@[%s]:8911/" % hub + "z" * 43
example = "tskey-auth-" + "x" * 32


class MeshTest(unittest.TestCase):
    def test_reject_public_hub_wrong_endpoint_and_wrong_route(self):
        with patch.dict(globals_, mesh_address=lambda _: local), patch("socket.create_connection") as connect:
            for addr in ("203.0.113.1", "100.64.0.3", "2001:db8::1", "10.0.0.1"):
                with self.assertRaises(ValueError):
                    installer.group_address(addr, ticket, "")
            connect.assert_not_called()
            conn = connect.return_value.__enter__.return_value
            conn.getsockname.return_value = ("fd00::1", 8911)
            with self.assertRaises(ValueError):
                installer.group_address(hub, ticket, "")
            conn.getsockname.return_value = (str(local), 8911)
            hello = conn.makefile.return_value.__enter__.return_value
            hello.read.return_value = b"bad"
            with self.assertRaises(ValueError):
                installer.group_address(hub, ticket, "")
            hello.read.return_value = b"IE-PAIR1"
            self.assertEqual(installer.group_address(hub, ticket, ""), local)
            conn.sendall.assert_not_called()

    def test_seed_and_expansion_credentials_are_separate(self):
        def binary(url, digest, path):
            path.write_bytes(b"example")
        for seed in (True, False):
            with tempfile.TemporaryDirectory() as directory, patch.dict(
                    globals_, download=binary, group_address=lambda *args: local, MESH_KEY=example,
                    shutil=MagicMock(disk_usage=lambda _: types.SimpleNamespace(free=2**31))):
                unit = Path(directory) / "example.service"
                root = Path(directory) / "server"
                spec = "\n".join(("https://example.org/app", "a" * 64, "2" if seed else "4",
                                  "seed" if seed else hub, "1", "5", "-" if seed else ticket))
                installer.install(root, unit, spec)
                text = unit.read_text()
                self.assertNotIn(example, text)
                self.assertNotIn(ticket, text)
                self.assertEqual("--join-file" in text, not seed)
                self.assertEqual((root / "join").exists(), not seed)
                self.assertIn("tailscaled.service", text)
                self.assertIn("--voter [%s]:9100" % local, text)
                self.assertIn("--partitioned", text)
                with self.assertRaises(ValueError):
                    installer.install(root, unit, spec)

    @unittest.skipIf(os.name == "nt", "Linux /run file sharing semantics")
    def test_auth_file_is_private_and_short_lived(self):
        files = []
        def command(args, **kwargs):
            self.assertNotIn(example, str(args))
            if "status" in args:
                return subprocess.CompletedProcess(args, 0, b'{"BackendState":"NeedsLogin"}')
            if "up" in args:
                path = Path(args[2].split("file:", 1)[1])
                self.assertEqual(path.read_text(), example)
                if os.name == "posix":
                    self.assertEqual(path.stat().st_mode & 0o077, 0)
                files.append(path)
        with tempfile.TemporaryDirectory() as directory, patch.object(Path, "is_file", return_value=True), \
             patch.dict(globals_, tempfile=types.SimpleNamespace(
                 NamedTemporaryFile=lambda **kw: tempfile.NamedTemporaryFile(mode="w", dir=directory))), \
             patch.object(subprocess, "run", side_effect=command), \
             patch.object(subprocess, "check_output", return_value=str(local).encode()):
            self.assertEqual(installer.mesh_address(example), local)
            self.assertEqual(len(files), 1)
            self.assertFalse(files[0].exists())

    def test_existing_device_is_not_replaced(self):
        with patch.object(Path, "is_file", return_value=True), patch.object(subprocess, "run") as command:
            command.return_value.stdout = b'{"BackendState":"Running"}'
            with self.assertRaises(ValueError):
                installer.mesh_address(example)
            self.assertFalse(any("up" in call.args[0] for call in command.call_args_list))


if __name__ == "__main__":
    unittest.main()
