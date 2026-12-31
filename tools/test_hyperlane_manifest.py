#!/usr/bin/env python3
"""Offline read-back controls for the peer's trusted-relayer ISM binding."""
import argparse
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import deploy_hyperlane_peer as peer


def address(value: int) -> str:
    return "0x" + f"{value:040x}"


class ManifestTrustTest(unittest.TestCase):
    def setUp(self):
        self.plan = {
            "rpc": "http://unused.invalid", "chainId": 31337,
            "mailbox": address(1), "localDomain": 31337, "remoteDomain": 9999,
            "remotePeer": "0x" + "ab" * 32, "owner": address(2),
            "relayer": address(3), "ism": address(4), "assets": [],
        }
        self.actual = {
            **self.plan, "paused": False, "assets": {},
            "ismMailbox": self.plan["mailbox"],
            "ismRelayer": self.plan["relayer"], "ismModuleType": 6,
        }

    def test_each_trust_field_is_bound(self):
        self.assertEqual(peer.compare(self.plan, self.actual), [])
        mutations = {
            "ism": (address(8), "ism"),
            "ismMailbox": (address(8), "ism.mailbox"),
            "ismRelayer": (address(8), "ism.relayer"),
            "ismModuleType": (5, "ism.moduleType"),
        }
        for field, (changed, label) in mutations.items():
            with self.subTest(field=field):
                issues = peer.compare(self.plan, {**self.actual, field: changed})
                self.assertTrue(any(i.startswith(label + ":") for i in issues), issues)

    def test_read_peer_queries_the_reported_ism(self):
        peer_addr = address(9)
        p = self.plan
        responses = {
            (peer_addr, "mailbox()(address)"): p["mailbox"],
            (peer_addr, "localDomain()(uint32)"): p["localDomain"],
            (peer_addr, "remoteDomain()(uint32)"): p["remoteDomain"],
            (peer_addr, "remotePeer()(bytes32)"): p["remotePeer"],
            (peer_addr, "ism()(address)"): p["ism"],
            (peer_addr, "owner()(address)"): p["owner"],
            (peer_addr, "paused()(bool)"): False,
            (p["ism"], "mailbox()(address)"): p["mailbox"],
            (p["ism"], "relayer()(address)"): p["relayer"],
            (p["ism"], "moduleType()(uint8)"): 6,
        }
        def synthetic_call(addr, signature, *, rpc_url):
            self.assertEqual(rpc_url, p["rpc"])
            return responses[(addr, signature)]
        with patch.object(peer.base, "cast_value", side_effect=synthetic_call), \
             patch.object(peer.base, "code_at", return_value="0x60"):
            self.assertEqual(peer.compare(p, peer.read_peer(peer_addr, p)), [])
        with patch.object(peer.base, "cast_value", side_effect=synthetic_call), \
             patch.object(peer.base, "code_at", side_effect=["0x60", "0x"]):
            with self.assertRaisesRegex(peer.base.VerifyError, "no ISM code"):
                peer.read_peer(peer_addr, p)

    def test_verify_rejects_tampered_manifest_trust(self):
        p = self.plan
        data = {**p, "peer": {"address": address(9), "txHash": "0x01",
                              "runtimeCodeKeccak": "digest"},
                "ism": {"address": p["ism"], "txHash": "0x02"}}
        with tempfile.TemporaryDirectory() as directory, \
             patch.object(peer.base, "rpc_chain_id", return_value=p["chainId"]), \
             patch.object(peer.base, "code_at", return_value="0x60"), \
             patch.object(peer.base, "keccak", return_value="digest"), \
             patch.object(peer.base, "rpc", return_value={"contractAddress": address(9)}), \
             patch.object(peer, "read_peer", return_value=self.actual):
            path = Path(directory) / "manifest.json"
            path.write_text(json.dumps(data))
            args = argparse.Namespace(manifest=str(path), rpc=p["rpc"])
            self.assertEqual(peer.cmd_verify(args), 0)
            for field, change, label in (
                ("relayer", address(8), "ism.relayer"),
                ("ism", {"address": address(8), "txHash": "0x02"}, "ism:"),
            ):
                with self.subTest(field=field):
                    path.write_text(json.dumps({**data, field: change}))
                    with self.assertRaisesRegex(peer.base.VerifyError, label):
                        peer.cmd_verify(args)


if __name__ == "__main__":
    unittest.main()
