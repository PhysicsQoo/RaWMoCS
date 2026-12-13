set -eu
export GRID_FIXTURES="$PWD/p6"
cargo test --locked --offline --release --manifest-path p6/kernel/Cargo.toml --lib decimal_grid_checks -- --nocapture --test-threads=1 >p6/u.log 2>&1
LOCAL_GRID=1 cargo test --locked --offline --release --manifest-path p6/kernel/Cargo.toml --lib -- --test-threads=1 >p6/all.log 2>&1
