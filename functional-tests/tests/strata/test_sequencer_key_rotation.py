"""Coordinated sequencer key rotation across OL block proposals and L1 checkpoints.

Verifies that an ASM sequencer key update defines one activation boundary for
both checkpoint envelope authentication and OL block proposal verification:
- Before enactment, the initial key signs OL blocks and L1 checkpoints.
- Once ASM enacts the rotation, the retired key is rejected for OL block
  proposals (and cannot advance the chain).
- Switching `strata-signer` to the rotated key resumes both OL block production
  and checkpoint finalization without restarting `strata`, and continues working
  after a `strata` restart even though `asm-params.json` retains the genesis key.
"""

import logging
from pathlib import Path

import flexitest

from common.base_test import StrataNodeTest
from common.config import EpochSealingConfig, ServiceType
from common.datatool import ensure_priv_key, generate_sequencer_pubkey
from common.envelope import extract_envelope_pubkey
from common.services.strata import StrataService
from common.test_cli import create_sequencer_key_update
from common.wait import wait_until
from envconfigs.strata import StrataEnvConfig
from tests.checkpoint.helpers import mine_until_finalized_epoch, strip_ansi, tx_block_height

logger = logging.getLogger(__name__)

ADMIN_CONFIRMATION_DEPTH = 6
SLOTS_PER_EPOCH = 4
OL_BLOCK_TIME_MS = 1_000


@flexitest.register
class TestSequencerKeyRotation(StrataNodeTest):
    """Verify coordinated sequencer key rotation across OL blocks, checkpoints, and restarts."""

    def __init__(self, ctx: flexitest.InitContext):
        ctx.set_env(
            StrataEnvConfig(
                pre_generate_blocks=110,
                epoch_sealing=EpochSealingConfig(slots_per_epoch=SLOTS_PER_EPOCH),
                ol_block_time_ms=OL_BLOCK_TIME_MS,
                fund_test_cli_wallet=True,
                admin_confirmation_depth=ADMIN_CONFIRMATION_DEPTH,
            )
        )

    def main(self, ctx):
        bitcoin = self.get_service(ServiceType.Bitcoin)
        strata = self.get_service(ServiceType.Strata)
        signer = self.get_service(ServiceType.StrataSigner)

        btc_rpc = bitcoin.create_rpc()
        rpc = strata.wait_for_rpc_ready(timeout=30)
        mine_addr = btc_rpc.proxy.getnewaddress()

        signer_key_path = Path(signer.props["sequencer_key_path"])
        old_pubkey = generate_sequencer_pubkey(signer_key_path)

        # Baseline: initial key signs OL blocks and finalizes epoch 1.
        mine_until_finalized_epoch(
            bitcoin=bitcoin,
            strata=strata,
            strata_rpc=rpc,
            target_epoch=1,
            timeout=120,
            step=1.0,
        )
        assert self._checkpoint_envelope_pubkey(rpc, btc_rpc, epoch=1) == old_pubkey

        # Generate the replacement sequencer key and broadcast the ASM update.
        rotated_key_path = Path(strata.props["datadir"]) / "sequencer_root_key_rotated"
        ensure_priv_key(rotated_key_path)
        new_pubkey = generate_sequencer_pubkey(rotated_key_path)
        assert new_pubkey != old_pubkey, "rotated sequencer key must differ from genesis key"

        strata_log_path = Path(strata.props["datadir"]) / "service.log"
        strata_log_offset = strata_log_path.stat().st_size

        update = create_sequencer_key_update(
            seq_no=1,
            sequencer_pubkey=new_pubkey,
            admin_xpriv=self._read_admin_xpriv(strata),
            btc_url=bitcoin.props["rpc_url"],
            btc_user=bitcoin.props["rpc_user"],
            btc_password=bitcoin.props["rpc_password"],
        )

        # Mine the reveal tx; the update remains queued until `boundary`.
        btc_rpc.proxy.generatetoaddress(1, mine_addr)
        reveal_height = tx_block_height(btc_rpc, update["reveal_txid"])
        strata.wait_for_asm_manifest_commitment_at(reveal_height, rpc=rpc, timeout=60)
        boundary = reveal_height + ADMIN_CONFIRMATION_DEPTH
        assert btc_rpc.proxy.getblockcount() < boundary

        # Before activation, the initial key still produces OL blocks.
        strata.wait_for_additional_blocks(2, rpc=rpc)

        # Pause the signer and pace L1 up to `boundary` one block at a time so
        # any already-signed pre-rotation checkpoint broadcasts and confirms at
        # or before `boundary` (where ASM still validates under `old_pubkey`),
        # then mine one empty block past `boundary` so ASM persists the rotated
        # anchor state.
        signer.stop()
        for height in range(btc_rpc.proxy.getblockcount() + 1, boundary + 1):
            btc_rpc.proxy.generatetoaddress(1, mine_addr)
            strata.wait_for_asm_manifest_commitment_at(height, rpc=rpc, timeout=60)
        btc_rpc.proxy.generateblock(mine_addr, [])
        strata.wait_for_asm_manifest_commitment_at(boundary + 1, rpc=rpc, timeout=60)

        strata_log_tail = self._read_log_tail(strata_log_path, strata_log_offset)
        assert "updating sequencer key" in strata_log_tail, (
            f"expected ASM sequencer key enactment log by boundary {boundary}"
        )

        # After enactment, the retired key must be rejected for OL block proposals.
        status_at_boundary = strata.get_sync_status(rpc)
        height_at_boundary = status_at_boundary["tip"]["slot"]
        epoch_at_boundary = status_at_boundary["tip"]["epoch"]

        signer_log_path = Path(signer.props["datadir"]) / "service.log"
        signer_log_offset = signer_log_path.stat().st_size
        signer.start()
        signer.wait_for_ready(timeout=20)
        wait_until(
            lambda: (
                "invalid signature for template"
                in self._read_log_tail(signer_log_path, signer_log_offset)
            ),
            error_with="retired sequencer key was not rejected for OL block templates",
            timeout=30,
            step=0.5,
        )
        assert strata.get_cur_block_height(rpc) == height_at_boundary, (
            "retired sequencer key must not advance OL block height after rotation"
        )
        signer.stop()

        # Hand over `strata-signer` to the rotated key without restarting `strata`.
        signer_key_path.write_text(rotated_key_path.read_text())
        signer.start()
        signer.wait_for_ready(timeout=20)

        strata.wait_for_additional_blocks(SLOTS_PER_EPOCH, rpc=rpc)
        post_rotation_epoch = max(
            epoch_at_boundary + 1,
            strata.get_sync_status(rpc)["finalized"]["epoch"] + 1,
        )
        mine_until_finalized_epoch(
            bitcoin=bitcoin,
            strata=strata,
            strata_rpc=rpc,
            target_epoch=post_rotation_epoch,
            timeout=120,
            step=1.0,
        )
        assert self._checkpoint_envelope_pubkey(rpc, btc_rpc, post_rotation_epoch) == new_pubkey
        assert rpc.strata_getRejectedCheckpoints(0) == []

        # Restart `strata` (whose `asm-params.json` still has the genesis key)
        # and verify both OL blocks and checkpoints continue under the rotated key.
        signer.stop()
        strata.stop()
        strata.start()
        rpc = strata.wait_for_rpc_ready(timeout=30)
        signer.start()
        signer.wait_for_ready(timeout=20)

        strata.wait_for_additional_blocks(SLOTS_PER_EPOCH, rpc=rpc)
        post_restart_epoch = max(
            post_rotation_epoch + 1,
            strata.get_sync_status(rpc)["finalized"]["epoch"] + 1,
        )
        mine_until_finalized_epoch(
            bitcoin=bitcoin,
            strata=strata,
            strata_rpc=rpc,
            target_epoch=post_restart_epoch,
            timeout=120,
            step=1.0,
        )
        assert self._checkpoint_envelope_pubkey(rpc, btc_rpc, post_restart_epoch) == new_pubkey
        assert rpc.strata_getRejectedCheckpoints(0) == []

        logger.info(
            "sequencer key rotation verified across boundary=%s (epochs %s and %s finalized)",
            boundary,
            post_rotation_epoch,
            post_restart_epoch,
        )
        return True

    @staticmethod
    def _read_admin_xpriv(strata: StrataService) -> str:
        admin_key_path = Path(strata.props["datadir"]) / "bridge-operator_keys"
        if not admin_key_path.exists():
            raise AssertionError(f"admin key file not found: {admin_key_path}")
        admin_xpriv = admin_key_path.read_text().strip()
        if not admin_xpriv:
            raise AssertionError(f"admin key file is empty: {admin_key_path}")
        return admin_xpriv

    @staticmethod
    def _read_log_tail(log_path: Path, offset: int) -> str:
        with log_path.open("r", errors="replace") as handle:
            handle.seek(offset)
            return strip_ansi(handle.read())

    @staticmethod
    def _checkpoint_envelope_pubkey(strata_rpc, btc_rpc, epoch: int) -> str:
        info = strata_rpc.strata_getCheckpointInfo(epoch)
        assert info is not None, f"missing checkpoint info for epoch {epoch}"
        status = info["confirmation_status"]
        assert status["status"] == "finalized", f"epoch {epoch} not finalized: {status}"
        txid = status["l1_reference"]["txid"]
        tx = btc_rpc.proxy.getrawtransaction(txid, 1)
        witness = tx["vin"][0].get("txinwitness")
        assert witness and len(witness) >= 2, f"checkpoint tx {txid} missing tapscript witness"
        pubkey = extract_envelope_pubkey(bytes.fromhex(witness[-2]))
        assert pubkey is not None, f"checkpoint tx {txid} missing envelope pubkey prefix"
        return pubkey.hex()
