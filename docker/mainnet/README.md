# Run a Strata Mainnet checkpoint-sync node

The node reconstructs finalized Strata epochs from Bitcoin. It needs a synced,
unpruned Bitcoin Core Mainnet RPC with `txindex=1` and a dedicated Basic
authentication account. Check that `getblockchaininfo` reports `chain: "main"`,
`initialblockdownload: false` and `pruned: false`, and that `getindexinfo txindex`
reports a synced index at the tip. Keep Bitcoin RPC private.

Use Docker Engine 28+ with Docker Compose v2 and support for Linux AMD64
images. The [Compose file](../compose-checkpoint-sync-mainnet.yml)
pins the published image by digest. No build, key generation or parameter
download is needed after checkout.

If you run [Bitcoin Core](../compose-bitcoin-mainnet.yml) on the same host,
budget at least 800 GB for the unpruned blockchain and transaction index,
plus space for growth and the Strata database. With the default
`dbcache=1024` (1 GiB), the initial Bitcoin sync can take several days.

Local tests used Engine 29.10.2 and Compose 5.8.1 with AMD64 emulation.
They verified Mainnet genesis and network mismatch handling. The progress
and restart checks used a separate Bitcoin Core regtest fixture.

| Parameter revision | Compatible Strata image | Bitcoin anchor | ASM specs | Reorg-safe depth |
|---|---|---|---|---|
| [mainnet-r1](params/SHA256SUMS) | [v0.6.1-a6c6d56](https://github.com/alpenlabs/alpen/actions/runs/46650204407) | 961729 | 0, 1, 2 | 6 blocks |

## Start from a verified checkout

Set `REVISION` to the full commit ID of the approved parameter revision. The
[Mainnet workflow](../../.github/workflows/mainnet-params.yml) attests the
manifest on publication to `main`. With GitHub CLI and `sha256sum` installed,
check the signer, source commit and payloads before starting. Stop on any failure.

```sh
git clone https://github.com/alpenlabs/alpen.git
cd alpen
git switch --detach "${REVISION:?Set REVISION to the approved commit ID}"
gh attestation verify docker/mainnet/params/SHA256SUMS \
  --repo alpenlabs/alpen \
  --signer-workflow alpenlabs/alpen/.github/workflows/mainnet-params.yml \
  --source-ref refs/heads/main --source-digest "$(git rev-parse HEAD)"
(cd docker/mainnet/params && grep -v '^#' SHA256SUMS | sha256sum -c -)
cd docker
test -f mainnet/.env || install -m 600 mainnet/.env.example mainnet/.env
```

Edit `mainnet/.env` and set `BITCOIND_RPC_USER`, `BITCOIND_RPC_PASSWORD` and
`BITCOIND_RPC_URL`. Use a dedicated Basic auth account, including for hosted
RPC. The v0.6.1 entrypoint passes these values as command-line arguments.
Use a long random password with both letters and digits. Avoid whitespace,
shell metacharacters and values that parse as integers or booleans.
Keep the file private. Anyone with access to the container environment or
process arguments can read the credentials.

| Where Bitcoin runs | Settings in `mainnet/.env` |
|---|---|
| On the Docker host | Use `BITCOIND_RPC_URL=http://host.docker.internal:8332`. On native Linux bind Core to a private address reachable from the Docker bridge and allow only the required source subnet. A loopback-only listener is unreachable through the host gateway. |
| Separate Compose project | Start Bitcoin Core first. For [this Compose file](../compose-bitcoin-mainnet.yml), set `BITCOIND_NETWORK=strata-bitcoin-mainnet_default` and `BITCOIND_RPC_URL=http://bitcoind:8332`. For another project, use its network name and RPC address. |
| Remote | Use a trusted HTTPS endpoint such as `BITCOIND_RPC_URL=https://rpc.example.org/bitcoin`. Leave `BITCOIND_NETWORK` unset. |

For the Bitcoin connection, Compose joins Strata to `BITCOIND_NETWORK` when set
and creates a project network when it is unset.

Compose also creates the `strata-mainnet-rpc` bridge for local RPC clients.
Start Strata first, then pass `--network strata-mainnet-rpc` to `docker run`
when launching an Alpen full node on the same host. Set its `client_url` to
`http://strata-checkpoint-sync:8432`. Keep Bitcoin Core on its own network.
If you run multiple Strata Mainnet stacks on one Docker host, give each stack
its own RPC bridge name and use that name in the corresponding Alpen command.

The pinned release predates [public RPC resource limits](https://github.com/alpenlabs/alpen/pull/2527).
RPC and metrics publish to host loopback. Containers on the same network can
also reach them directly. Attach only trusted containers to Strata's networks.
To change ports, set `STRATA_RPC_PORT` or `STRATA_METRICS_PORT` and adjust
the checks below.

Use a clean shell. Exported variables take precedence over individual file
settings and can send credentials to the wrong endpoint. Avoid sharing rendered
Compose output.

```sh
# Run from docker/ in the same shell.
unset BITCOIND_RPC_URL BITCOIND_RPC_USER BITCOIND_RPC_PASSWORD BITCOIND_NETWORK
unset COMPOSE_FILE COMPOSE_PROJECT_NAME
strata_compose() {
  docker compose --env-file mainnet/.env "$@"
}
strata_compose config --quiet
strata_compose up -d --wait
strata_compose ps
```

## Check progress and persistence

A healthy container answers RPC. To verify sync, record the finalized epoch and
repeat after another checkpoint reaches six Bitcoin confirmations. While catching
up, expect this number to rise as historical checkpoints are processed. At the
tip it can stay unchanged between checkpoints.

```sh
finalized_epoch() {
  curl -fsS http://127.0.0.1:8433 -H 'Content-Type: application/json' \
    -d '{"jsonrpc":"2.0","id":1,"method":"strata_getChainStatus","params":[]}' \
    | jq -e '.result.finalized.epoch'
}
finalized_epoch
curl -fsS http://127.0.0.1:9616/metrics -o /dev/null
```

The `strata-mainnet` project stores the database in its `data` volume at
`/app/data`. Keep the project name and Docker host stable. To test recovery,
wait for a nonzero finalized epoch, then run the following commands.

```sh
before=$(finalized_epoch)
strata_compose up -d --force-recreate --wait
strata_compose logs | grep 'resuming from last finalized epoch'
after=$(finalized_epoch)
test "$after" -ge "$before"
```

Use `strata_compose stop` and `strata_compose start` to pause and resume.
`strata_compose down` retains the volume. Adding `--volumes` deletes local progress.
If the node stalls, check `strata_compose logs --tail 100`, RPC access, the network,
the anchor hash in [asm-params.json](params/asm-params.json) and the transaction
index. A checksum failure means the checkout is incomplete or inconsistent.
Restore the entire verified revision. Never substitute development parameters.

## Upgrade or publish parameters

Operators and infrastructure should pin the same full commit ID. Verify the new
checkout in a separate directory first. Keep the previous checkout intact until
verification succeeds. Stop the old project, reuse the private RPC settings and
run `strata_compose up -d --force-recreate --wait` from the new checkout's
`docker/` directory. Check the resumed epoch as above. Review database compatibility
before changing the node version.

Maintainers publish a revision through a reviewed parameter change on `main`.
Use only approved public sources. Preserve both genesis sections, historical ASM
targets and existing runtime sections. For a new spec, verify the predicate against
its upstream release and include the runtime used by its guest before activation.
A checkpoint key rotation alone leaves genesis and ASM mappings unchanged.

1. Update the affected JSON files together, the release references in
   `params/SHA256SUMS` and the compatibility table. Review the changes against
   the last published revision and the selected node release.
2. Increment the manifest revision. From `docker/mainnet/params`, run
   `sha256sum ol-params.json asm-params.json asm-execution-params.json`.
   Replace the three checksum lines in order. Keep the image pin for a
   compatible parameter-only update.
3. Verify the checksums as above. From the repository root, run
   `cargo nextest run --locked -p strata mainnet_checkpoint_sync_rebuilds_the_deployed_genesis`
   and test the Compose setup with the selected image.
4. After merge, verify the workflow attestation at the merge commit before
   distributing its ID. Prior revisions remain available at their original commits.
   This process requires no node tag, image rebuild or SP1 guest rebuild.
