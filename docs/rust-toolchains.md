# Rust toolchain policy

Ordinary development follows the stable channel selected by the root rust-toolchain.toml and the existing stable CI setup. Record exact rustc -Vv, cargo -V, repository revision and lock hashes when comparing performance; do not compare across changed toolchains without a fresh matched baseline.

Existing exact release admission and historical WASM corresponding-source replay remain locked to the compiler in their evidence (currently 1.100.1, with matching rust-src and Emscripten for WASM). The explicit RUSTUP_TOOLCHAIN override preserves that selection despite the root rolling stable file. For manual replay, export the exact admitted RUSTUP_TOOLCHAIN before invoking the existing release/rebuild scripts, and retain their unchanged checks. Updating a release compiler is a separate evidence-bound candidate, not implied by stable moving. No minimum supported Rust version or edition/resolver migration is asserted by this change.
