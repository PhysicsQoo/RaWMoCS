# Stable release automation

After changing package versions and their exact path dependency requirements,
run `python scripts/verify_stable_version_scope.py --sync-local-locks` (add
`--offline` when the required Cargo cache is available) and review the four
tracked locks for CLI, Python, flat crates.io package and isolated core
benchmarks. The command resolves each with Cargo in temporary storage and
refuses changes beyond local package versions; it does not update external
dependencies or publish. The default command without options remains the
read-only stable-version verification used by admission.

Use the single stable admission and OIDC publication path. Run the read-only Stable package admission workflow on release/vX.Y.Z (or dispatch on main), pin the exact revision, run ID, crate/source artifact IDs and ZIP SHA256 digests in stable-request.json, and provide releases/vX.Y.Z.md. Do not substitute rebuilt artifacts without matching the admitted bytes. Only the request and the exact version-specific redistribution review files may change after admission.

The source-release workflow runs on main with explicit [publish-stable] intent or stable-trusted dispatch. stable-preflight is read-only. A short-lived OIDC token is used only in the registry job; it reproduces the exact admitted crate, verifies registry download bytes and stops on conflicts. The publication job verifies the registry, exact Git tag, CI-created draft, all assets, and final release identity. No RC bootstrap or version-specific recovery path remains. Historical versions remain available at their tags; their old workflows are not current publication procedures.

WASM is a target of the same Rust solver. A WASM-bearing release requires separately verified same-revision artifacts and source/license admission in the stable release contract; no temporary CI artifact is a public release.

## Same-version WASM assets

When the source contains the WASM build recipe, the release request must include a wasm object with run, id, digest and review_sha256. The WASM run must equal admission_run: the same Stable package admission run verifies crate, source, WASM and actual unified publisher asset replay on the exact release revision. The artifact is rawmocs-wasm-candidate. Release branches trigger read-only admission; routine Rust science PRs use the same composite build action for recipe changes. Its second clean build must have replayed from vendored corresponding source offline. Add the review JSON at releases/vX.Y.Z-wasm-review.json after admission; this is an explicit human decision, not an automated legal assertion. It must include status APPROVED_FOR_REDISTRIBUTION, version, revision, candidate_digest, nonempty review_reference and scope binary-corresponding-source-licenses. Only this review and the immutable request may differ from the admitted source. Never create an approval receipt merely because CI passed.

The existing stable publisher validates the exact artifact and produces rawmocs-X.Y.Z-wasm.zip, rawmocs-X.Y.Z-wasm-source.zip, wasm-provenance.json, wasm-review.json and wasm-SHA256SUMS. The normal crate/source assets remain unchanged. The Playground pin is set only after official release readback, not against a transient Actions artifact.

## Same-version native Python wheels

Stable admission now requires four native CPython 3.12 wheels (manylinux_2_28 x86_64/aarch64, macOS 11+ arm64 and macOS 10.12+ x86_64 tags), each built from an offline vendored source archive, with an independent installation and source audit on the matching runner. Actual runtime tests cover the admitted runners; the macOS minimum deployment tag is not a runtime test on the oldest OS. One Linux x86_64 modified-MPFR relink witness is required for the exact stable candidate. The ordinary Rust Science workflow and stable admission share the same composite actions. Do not use routine CI artifacts to authorize publication.

The stable request must add a `wheels` object containing `platforms` keyed by all four wheel platform tags, each with `producer` and `consumer` objects containing `id` and `digest`, and `review_sha256`. All eight artifacts must come from the exact stable admission run/revision. The assets job publishes a read-only `rawmocs-wheel-distribution-manifest` artifact. The release owner reviews its exact payload hashes and creates `releases/vX.Y.Z-wheel-review.json` with status `APPROVED_FOR_REDISTRIBUTION`, version, revision, scope `native-wheel-corresponding-source-licenses-relink`, nonempty review_reference, and `assets` mapping all nine payload names (four wheels, four corresponding-source archives and wheel-distribution.json) to SHA256. No automated approval is permitted. The publisher replays the admitted bytes without rebuilding wheels. Historical requests and published versions remain historical, not new publication intents.
