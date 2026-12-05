#!/bin/sh
# Apply path remapping after Cargo has computed crate identities.
exec "$@" --remap-path-prefix="$LITEVM_CARGO_HOME=/cargo" \
    --remap-path-prefix="$LITEVM_CARGO_REAL=/cargo" --remap-path-prefix="$LITEVM_SRC=/litevm"
