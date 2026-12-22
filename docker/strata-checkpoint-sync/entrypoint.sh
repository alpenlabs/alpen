#!/bin/sh
set -eu
umask 027

CONFIG_PATH=${CONFIG_PATH:-/config/config.toml}
OL_PARAMS_PATH=${OL_PARAMS_PATH:-}
ASM_PARAMS_PATH=${ASM_PARAMS_PATH:-}

[ -f "${CONFIG_PATH}" ] || { echo "error: missing config '${CONFIG_PATH}'" >&2; exit 1; }
[ -f "${ASM_PARAMS_PATH}" ] || { echo "error: missing asm params '${ASM_PARAMS_PATH}'" >&2; exit 1; }
[ -f "${OL_PARAMS_PATH}" ] || { echo "error: missing ol params '${OL_PARAMS_PATH}'" >&2; exit 1; }

# This binary is built without the `sequencer` feature, so it has no block
# assembly, writer, or checkpoint-proving code. A config with is_sequencer=true
# would start a broken half-sequencer (mempool + fork-choice, no block
# production). Reject it instead of silently misbehaving.
if grep -Eq '^[[:space:]]*is_sequencer[[:space:]]*=[[:space:]]*true' "${CONFIG_PATH}"; then
    echo "error: is_sequencer=true in '${CONFIG_PATH}', but this is a checkpoint-sync image (built without the sequencer feature)" >&2
    exit 1
fi

for arg in "$@"; do
    if [ "${arg}" = "--sequencer" ]; then
        echo "error: --sequencer passed, but this is a checkpoint-sync image (built without the sequencer feature)" >&2
        exit 1
    fi
done

# Mount chain parameters generated with the correct L1 genesis anchor.
# Strata reads BITCOIND_RPC_* directly. Keep secrets out of process arguments.
exec strata \
  --config "${CONFIG_PATH}" \
  --ol-params "${OL_PARAMS_PATH}" \
  --asm-params "${ASM_PARAMS_PATH}" \
  -o "bitcoind.network=${BITCOIN_NETWORK:-signet}" \
  "$@"
