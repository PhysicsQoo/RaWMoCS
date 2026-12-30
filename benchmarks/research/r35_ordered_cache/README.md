# Bounded ordered-component cache experiment

This patch is intentionally **not applied** to library or test sources and is not part of normal CI. To study a local test-only general solver prototype, apply ordered-cache.patch in an isolated checkout at f1a8365bbdb468885e67c71b749b52766065161e. The patch binds a fresh ordinary-engine shadow replay to every cross-scope hit. The named test requires explicitly provided input fixtures; no private data or results are included. Do not use this as production or a performance result. Original solver, API, Cargo lock and default routes are unchanged.

Build from crates/rawmocs-cli with cargo test --release --locked --offline --lib general::r35::actual_ordered_canonical_reuse --no-run; invoke the named test only with R35_INPUT set to the fixture folder.
