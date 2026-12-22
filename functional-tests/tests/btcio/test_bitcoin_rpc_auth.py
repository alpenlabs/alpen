"""Checkpoint sync and datatool authenticate to a hosted RPC backed by regtest."""

import os
from base64 import b64encode
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread

import flexitest
import requests

from common.base_test import StrataNodeTest
from common.config import ServiceType
from common.datatool import run_datatool
from common.services import StrataService
from envconfigs.checkpoint_sync import CheckpointSyncEnv


@contextmanager
def _hosted_rpc(upstream: str, path: str, expected: list[str]):
    """Reject any change to the path or the complete list of Authorization headers."""
    accepted = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            # The request target may contain an API key.
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            valid = self.path == path and self.headers.get_all("Authorization", []) == expected
            accepted.append(valid)
            if not valid:
                self.send_error(401, "Must be authenticated!")
                return
            response = requests.post(
                upstream, data=body, headers={"Content-Type": "application/json"}, timeout=5
            )
            self.send_response(response.status_code)
            self.send_header("Connection", "close")
            self.send_header("Content-Length", str(len(response.content)))
            self.end_headers()
            self.wfile.write(response.content)

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}{path}", accepted
        finally:
            server.shutdown()
            worker.join()


@flexitest.register
class TestBitcoinRpcAuth(StrataNodeTest):
    def __init__(self, ctx: flexitest.InitContext):
        ctx.set_env(CheckpointSyncEnv(pre_generate_blocks=110))

    def main(self, ctx):
        bitcoin = self.get_service(ServiceType.Bitcoin)
        btc_rpc = bitcoin.create_rpc().proxy
        checkpoint: StrataService = self.get_service(ServiceType.StrataCheckpointNode)
        # Reuse the original TOML with the regtest node's Basic credentials.
        checkpoint.stop()
        basic = b64encode(b"00123:true").decode()
        for path, auth, expected in [
            ("/v2/fixture-key", {}, []),
            ("/public", {"auth": "none"}, []),
            ("/basic", {"user": "00123", "password": "true"}, [f"Basic {basic}"]),
            ("/bearer", {"bearer_token": "abc=="}, ["Bearer abc=="]),
        ]:
            with _hosted_rpc(bitcoin.props["rpc_url"], path, expected) as (url, accepted):
                options = ["--bitcoin-rpc-url", url]
                for key, value in auth.items():
                    options.extend([f"--bitcoin-rpc-{key.replace('_', '-')}", value])
                run_datatool([*options, "gen-l1-anchor", "-g", str(btc_rpc.getblockcount())])
                assert accepted and all(accepted), "unexpected datatool path or authorization"
                accepted.clear()

                env = dict(os.environ, BITCOIND_RPC_URL=url)
                env.update({f"BITCOIND_RPC_{key.upper()}": value for key, value in auth.items()})
                node = StrataService(checkpoint.props, checkpoint.cmd, checkpoint.stdout, env=env)
                node.stop_timeout = checkpoint.stop_timeout
                node.start()
                try:
                    rpc = node.wait_for_rpc_ready()
                    btc_rpc.generatetoaddress(1, btc_rpc.getnewaddress())
                    node.wait_for_asm_manifest_commitment_at(btc_rpc.getblockcount(), rpc=rpc)
                finally:
                    node.stop()
                assert accepted and all(accepted), "unexpected checkpoint path or authorization"
        return True
