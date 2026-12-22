# Strata Datatool

This is a tool for doing basic operations with Strata keys and data.

## Usage

The basic flow to generate the params files looks like this:

```sh
# Generate keys for the different parties each on different machines.
strata-datatool genxpriv sequencer.bin
strata-datatool genxpriv operator1.bin
strata-datatool genxpriv operator2.bin
```

Accepted `--bitcoin-network` and `BITCOIN_NETWORK` values are those supported by
[`bitcoin::Network`].

[`bitcoin::Network`]: https://docs.rs/bitcoin/latest/bitcoin/enum.Network.html

```sh
strata-datatool --bitcoin-network bitcoin genxpriv bitcoin-sequencer.bin

# Generate the pubkeys, also on their original machines.
strata-datatool genseqpubkey -f sequencer.bin
strata-datatool genoppubkey -f operator1.bin
strata-datatool genoppubkey -f operator2.bin

# Generate the genesis L1 anchor file (requires Bitcoin RPC connection).
cargo build --bin strata-datatool --features btc-client
strata-datatool \
    --bitcoin-rpc-url http://localhost:18332 \
    --bitcoin-rpc-user rpcuser \
    --bitcoin-rpc-password rpcpass \
    gen-l1-anchor \
    --genesis-l1-height 100 \
    --output l1-anchor.json

# Generate the OL params (provides the genesis OL block id consumed by ASM params).
# --genesis-accounts is optional and takes a JSON map of account id to genesis
# snark account data. Each entry is pre-registered in the genesis state. 
strata-datatool gen-ol-params \
    --l1-anchor-file l1-anchor.json \
    --genesis-accounts genesis-accounts.json \
    --bridge-denomination-sats 200000000 \
    --max-withdrawal-descriptor-len 81 \
    -o ol-params.json

# Generate the ASM params from the operator/sequencer pubkeys and the OL params.
strata-datatool gen-asm-params \
    -n 'hello-world-network' \
    -s <sequencer-x-only-pubkey> \
    -b <operator1-compressed-pubkey> \
    -b <operator2-compressed-pubkey> \
    --ol-params ol-params.json \
    --checkpoint-predicate-file provers/sp1/generated/guest-checkpoint.predicate \
    --safe-harbour-address <p2tr-bosd-descriptor> \
    --l1-anchor-file l1-anchor.json \
    -o asm-params.json \
    --cli-config alpen-cli-profile.toml
```

## Bitcoin RPC access

With the default `btc-client` feature, `gen-l1-anchor` needs a Bitcoin RPC URL.
The parameter generators use the same settings when you omit `--l1-anchor-file`.
File-based and offline operations ignore RPC settings.

Use the [Bitcoin RPC environment variables](../../docker/README.md#bitcoin-rpc-authentication)
to keep secrets out of command arguments. For example, set `BITCOIND_RPC_URL`
to the complete hosted URL in your secret manager, then run
`strata-datatool gen-l1-anchor -g 100 -o l1-anchor.json`.
A URL alone sends no Authorization header. You can also set
`BITCOIND_RPC_BEARER_TOKEN` for Bearer or both `BITCOIND_RPC_USER` and
`BITCOIND_RPC_PASSWORD` for Basic.

Global options `--bitcoin-rpc-url`, `--bitcoin-rpc-auth` (`none`, `basic` or
`bearer`), `--bitcoin-rpc-user`, `--bitcoin-rpc-password` and
`--bitcoin-rpc-bearer-token` override the environment. Changing the URL clears
inherited credentials. Put the URL and credentials in the same layer.

## OL params file

`gen-ol-params` writes the nested layout, with the network's first OL spec in
`genesis.spec`:

```json
{
  "genesis": {
    "spec": 1,
    "header": { ... },
    "accounts": { ... },
    "last_l1_block": { "height": ..., "blkid": "..." }
  },
  "runtime": {
    "bridge_params": { ... }
  }
}
```

`genesis.spec` is required and has no default. Networks launched from this
release start at `1` (V1), which is what `gen-ol-params` writes. A nested file
that an earlier build of this release wrote without the field describes a V1
network: add `"spec": 1` under `genesis` or regenerate it. `2` (V2) and `3` (V3)
also parse and start a network under that spec. The current checkpoint guest
proves V3; V1 epochs continue to use the published `v0.4.0-rc.1` bundle and V2
epochs the one published from `v0.5.0-rc.2`.

The flat layout 0.3.0 wrote, with `header`, `accounts`, `last_l1_block` and
`bridge_params` at the top level, no longer parses. Networks launched on 0.3.0
started under V0, so convert such a file by hand: keep every value, move
`header`, `accounts` and `last_l1_block` under `genesis` with `"spec": 0`, and
move `bridge_params` under `runtime`. Don't regenerate it, and don't use
`"spec": 1`.

## ASM params file

`gen-asm-params` writes the layout ASM v0.6.0 reads, with the genesis fields
under `genesis` and an empty `runtime` part:

```json
{
  "genesis": {
    "magic": "...",
    "anchor": { ... },
    "subprotocols": [ ... ]
  },
  "runtime": {}
}
```

`runtime` holds one optional section per ASM spec after genesis. Spec 2 reads
`runtime.spec_v2`; without it, spec 2 keeps the chain's confirmation depths.
The spec 2 guest bakes in its network's section, so a network that adds one
must use the guest built from the same file. `gen-asm-params` doesn't write the
section yet, so add it by hand.

Files written before ASM v0.6.0 have `magic`, `anchor` and `subprotocols` at
the top level and no longer parse. Convert one by moving those fields under
`genesis` unchanged and adding `"runtime": {}`.

## Alpen CLI network profile

`gen-asm-params --cli-config <path>` additionally emits the network fields the
`alpen` wallet CLI reads from its `config.toml`, derived from the same inputs
as the ASM and OL params so they cannot drift apart:

- `network` — the L1 network from the genesis anchor
- `magic_bytes` — the SPS-50 magic bytes
- `bridge_pubkey` — the aggregated MuSig2 key of the bridge operator set
- `bridge_denomination_sats` — the bridge denomination, used for both deposits
  and withdrawals
- `recovery_delay` — the deposit-request reclaim delay in Bitcoin blocks
- `max_withdrawal_amount_sats` and `max_withdrawal_descriptor_len` — the OL's
  withdrawal limits, from `--ol-params`

Deposits are locked at the ASM bridge denomination while withdrawals are
validated by the OL STF against the OL bridge denomination, so the two are one
network value: `--deposit-sats` defaults to the `--ol-params` denomination and
`gen-asm-params` rejects a value that differs from it. Withdrawals are batched
in multiples of that denomination, capped at `max_withdrawal_amount_sats` when
the OL params set a cap. For uncapped networks, the generated snippet omits
`max_withdrawal_amount_sats`.

Merge the generated snippet into the CLI's `config.toml`, replacing any of
these keys the file already defines — TOML rejects duplicate keys, so
appending the snippet to a config that already has `bridge_pubkey` fails to
parse. The command refuses to overwrite an existing file, so don't point it
at a live config.

These values are consensus-critical: hand-editing them can produce deposit
transactions the bridge won't recognize, or withdrawals the OL rejects.

### Migrating CLI configs from the ASM params file

The wallet CLI previously read these values from an `asm-params.json` file
resolved via the `STRATA_NETWORK_PARAMS` environment variable or the
`asm_params_path` config key; both are removed. Existing deployments must add
the fields above to `config.toml`. The former
`withdrawal_denomination_sats` key is replaced by `bridge_denomination_sats`,
which now drives both deposits and withdrawals.

## Envvars

Alternatively, instead of passing `-f`, you can pass `-E` and define either
`STRATA_SEQ_KEY` or `STRATA_OP_KEY` to pass the seed keys to the program.

## Generating Predicate Metadata

Before proceeding, make sure that you have SP1 correctly set up by following the installation instructions provided [here](https://docs.succinct.xyz/docs/sp1/getting-started/install)

Build the SP1 guest artifacts first. The build writes predicate metadata files
for each guest, which consumers can use wherever they need the corresponding
predicate.

```bash
BUILD_ELF=1 BUILD_VKEY=1 cargo build -p strata-sp1-guest-builder --release
```

The guest builder writes predicate metadata next to the guest ELFs under
`provers/sp1/generated/`.

```bash
strata-datatool gen-asm-params \
    --checkpoint-predicate-file provers/sp1/generated/guest-checkpoint.predicate \
    ...

strata-datatool gen-ol-params \
    --genesis-accounts genesis-accounts.json \
    ...
```
