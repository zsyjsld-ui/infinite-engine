"""Use synthetic local CLI output. No daemon or network required."""
import unittest
from route import routes


class Routes(unittest.TestCase):
    def test_only_active_peer_evidence_is_exposed(self):
        def peer(ip, **kwargs):
            return {"Active": True, "TailscaleIPs": [ip], "Relay": "home", **kwargs}

        status = {"Peer": {
            "a": peer("a", CurAddr="endpoint", PeerRelay="other"),
            "b": peer("b", PeerRelay="other"),
            "c": peer("c"),
            "d": peer("d", Active=False),
            "e": peer("e", Online=False),
            "f": peer("f", Relay=""),
        }}
        self.assertEqual(routes(status, "bcdaefg"), "PR?D???")
        self.assertEqual(routes({}, "a"), "?")


if __name__ == "__main__":
    unittest.main()
