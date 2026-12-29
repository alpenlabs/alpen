# Docker

For a Mainnet full node, follow the [checkpoint-sync operator guide](mainnet/README.md).
The Mainnet stack pins the published image and all three network parameter files.

## Development quick start

```bash
# Copy and configure developer inputs. Set MNEMONIC for local signet mining.
cp .env.example .env

just docker-seq-up
just docker-seq-down
```

## Published image tags

CI tags images with the first seven characters of the commit. Release builds also
publish `<release>-<commit7>` at the same digest, for example
`public.ecr.aws/alpenlabs/strata:v0.6.0-81ea40e`. To backfill a release tag,
dispatch **CI — Build and Push Images** from the `<release>` tag (via
**Use workflow from** in the UI, or `gh workflow run ci-build.yml --ref <release>`).

## Architecture

The primary local stack is split into two compose files:

| Compose | Purpose |
|---|---|
| `compose-signet.yml` | Local signet `bitcoind` miner or fullnode |
| `compose-ol-seq.yml` | OL sequencer and external `strata-signer` |

Bitcoin is decoupled from the OL stack. `just docker-seq-up` starts signet, runs `gen-params-and-elfs.sh`, then starts the sequencer stack. Generated keys and params live under `configs/generated/` and are ignored by git.

The EE node (`alpen-client`) and its compose files live in the [alpen-ee](https://github.com/alpenlabs/alpen-ee) repo.

The external `strata-signer` reads the sequencer admin bearer token from
`STRATA_ADMIN_RPC_TOKEN`, so deployments do not need to hardcode that secret in
the signer config TOML.

The retained secondary compose file has a narrower test/debug purpose:

| Compose | Purpose |
|---|---|
| `compose-checkpoint-sync.yml` | Checkpoint-sync OL node using local or hosted Bitcoin RPC and pre-generated chain parameters |

## Just Recipes

| Recipe | Description |
|---|---|
| `just docker-seq-up` | Start signet + sequencer stack |
| `just docker-seq-down` | Stop everything |
| `just docker-signet-up` | Start signet only |
| `just docker-signet-down` | Stop signet only |
| `just docker-seq-build` | Rebuild sequencer images |

## Without Just

For controlled image builds, step-by-step debugging, or running individual services, use the commands behind the just recipes in `.justfile` under `group('docker')`.

## Bitcoin RPC authentication

For outbound Bitcoin RPC, `strata` reads the `[bitcoind]` TOML table, then the
environment, then `-o bitcoind.<key>=<value>` overrides. Each row below maps a
TOML or `-o` key to its environment variable.

| Key | Environment | Use |
|---|---|---|
| `rpc_url` | `BITCOIND_RPC_URL` | Full endpoint, including any path key |
| `rpc_auth` | `BITCOIND_RPC_AUTH` | Optional `basic`, `none` or `bearer` |
| `rpc_user` | `BITCOIND_RPC_USER` | Basic username |
| `rpc_password` | `BITCOIND_RPC_PASSWORD` | Basic password |
| `rpc_bearer_token` | `BITCOIND_RPC_BEARER_TOKEN` | Bearer token without the `Bearer ` prefix |

A user and password select Basic. A token selects Bearer. A URL alone or
`-o bitcoind.rpc_auth=none` omits the Authorization header. Changing the URL
clears inherited credentials, so supply remote credentials alongside the new URL.
Changing modes clears credentials for the previous mode. At the same URL you
can override one field of an existing Basic pair. Omit unused variables completely.
Empty values, incomplete pairs and conflicting choices in one layer fail at startup.

Checkpoint-sync Compose combines exported variables and `.env` into one layer, with the shell
winning per variable. **Remove old `BITCOIND_RPC_USER` and `BITCOIND_RPC_PASSWORD`
defaults from `.env` before switching to a hosted URL.** The entrypoint passes
secrets through the environment. Keep keys, tokens and URLs containing keys out
of shell history, command arguments and shared `docker compose config` output.
Anyone with Docker inspection privileges can read container environment variables.

### Checkpoint-sync examples

Run from `docker/` with unused `BITCOIND_RPC_*` variables unset. Place the chain's
`ol-params.json` and `asm-params.json` in `configs/generated/`. For hosted examples,
also put the chain's trusted `asm-execution-params.json` there. Use separate
Compose projects for different chains so their data volumes stay separate.

**Bundled signet with Basic.** With the local signet stack running and its generated
parameters in place, the mounted TOML supplies the bundled node's credentials.

```bash
docker compose -f compose-checkpoint-sync.yml up --build -d
```

**Testing a local build against hosted Bitcoin RPC.** For the published Mainnet
stack use the [Mainnet guide](mainnet/README.md). The development stack below
shares an external network with the local Signet project.
Choose one of the following authentication examples and substitute your provider's
endpoint. These Bash prompts keep credentials out of history.

```bash
docker network inspect alpen_network >/dev/null 2>&1 || docker network create alpen_network
export BITCOIN_NETWORK=bitcoin
export ASM_EXECUTION_PARAMS_PATH=./configs/generated/asm-execution-params.json
```

For a key in the URL path, enter the full URL (for example,
`https://rpc.example.com/v2/REPLACE_ME`).

```bash
read -rs -p 'Bitcoin RPC URL: ' BITCOIND_RPC_URL && echo
export BITCOIND_RPC_URL
docker compose -p hosted -f compose-checkpoint-sync.yml up --build -d
```

For Bearer, enter the token alone.

```bash
export BITCOIND_RPC_URL=https://rpc.example.com/bitcoin
read -rs -p 'Bitcoin bearer token: ' BITCOIND_RPC_BEARER_TOKEN && echo
export BITCOIND_RPC_BEARER_TOKEN
docker compose -p hosted -f compose-checkpoint-sync.yml up --build -d
```

To verify sync, query the local node after a known checkpoint is buried on Bitcoin.
Confirm the finalized epoch advances to that checkpoint. Share only epoch numbers.

```bash
curl -fsS http://localhost:8433 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"strata_getChainStatus","params":[]}' \
  | jq -e '.result.finalized.epoch'
```

The separate `just docker-seq-up` development workflow uses Bitcoin Core with
Basic authentication for parameter generation. For a remote Core node, set the
URL, username and password together in `.env`.

## ASM execution parameters

Node TOML requires `asm_execution = "asm-execution-params.json"`. Relative paths
resolve against the TOML file's directory. The referenced JSON carries the trusted
mapping from predicates to compiled native spec IDs (`targets`) and the spec the
chain starts under (`genesis_spec_id`); the genesis predicate is the one its target
lists. Distribute it with the network parameters and preserve existing mappings
across restarts. Upstream ASM validates the catalog structure, but does not
authenticate the mapping. These parameters are independent of checkpoint proving
settings.

```json
{
  "genesis_spec_id": 0,
  "targets": [
    { "predicate": "AlwaysAccept", "spec_id": 0 },
    { "predicate": "<spec 1 predicate>", "spec_id": 1 },
    { "predicate": "<spec 2 predicate>", "spec_id": 2 }
  ]
}
```

ASM v0.6.0 compiles specs 0, 1 and 2. A node executes a later spec only after an
admin update activates a predicate that its catalog maps to that spec, so add its
target before the activation reaches L1. Each predicate and each spec ID appears
at most once. Files written for ASM v0.4.0 name the genesis program with
`genesis_predicate`; replace it with `genesis_spec_id`, the spec ID of that
predicate's target. The node refuses the old field.

By default, Compose mounts `configs/dev/asm-execution-params.json` read-only at
`/app/configs/asm-execution-params.json`. Its `AlwaysAccept`
predicate and spec 0 are development parameters; deployments must supply their
network's trusted catalog. The node loads the file before opening its database.

ASM v0.4.0 also changes `asm-params.json`: admin `signers` are P2WPKH
addresses on the anchor's Bitcoin network. The bridge address is named
`safe_harbor_address`, and its admin confirmation depth is named
`safe_harbor_address_update`. Since ASM v0.5.0, `safe_harbor_address` is a
P2TR address on the anchor's network, not a descriptor. Datatool emits the new
format; existing parameter files must be converted separately.

Since ASM v0.6.0, `asm-params.json` has two parts: `{"genesis": {..}, "runtime":
{..}}`. The earlier top-level fields `magic`, `anchor` and `subprotocols` move
under `genesis` unchanged. `runtime` holds one optional section per later spec.
Spec 2 reads `runtime.spec_v2`; a network without it keeps its confirmation
depths. The node executes spec 2 with this section, and the spec 2 guest that
proves the ASM bakes in its network's copy, so the two must come from the same
network's params. Datatool writes `"runtime": {}`. To convert an existing file,
move the three fields under `genesis` and add `"runtime": {}`. The node refuses
the old layout.
