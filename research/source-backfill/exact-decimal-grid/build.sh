set -e
cargo build --offline --locked --release --config "paths=['$PWD/p6/kernel']" --manifest-path hybrid/rust/Cargo.toml -p quprs --features research-factored-e2e,rawmocs-native --example dag_corpus_hybrid >p6/$1.log 2>&1 || { grep -A14 '^error' p6/$1.log|head -40; exit 1; }
grep 'Compiling rawmocs' p6/$1.log
cp hybrid/rust/target/release/examples/dag_corpus_hybrid p6/$1
