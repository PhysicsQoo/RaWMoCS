set -e
SCOPE_INDEX=1 cargo test --offline --locked --release --manifest-path p9/clean/Cargo.toml --lib -- --nocapture --test-threads=1 >p9/clean.log 2>&1
tail -3 p9/clean.log
