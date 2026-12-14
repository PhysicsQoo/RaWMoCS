# Native Python wheel corresponding source (candidate)

The matching source archive contains the exact project source used for the
wheel, Cargo-locked vendor sources (including the bundled GMP and MPFR
sources), dependency and Rust distribution notices, and the build recipe.
The wheel embeds the same notice inventory. RaWMoCS is MIT licensed; the
numerical libraries retain their respective licenses. No additional
restriction on modifying those libraries or reverse engineering to debug
such modifications is imposed.

Extract the archive and install CPython 3.12, maturin 1.8.3, Rust 1.100.1 (including rust-src)
and platform build prerequisites (C compiler, make, m4, and a compatible
SDK). For Linux use the matching manylinux_2_28 architecture environment;
for macOS use the matching architecture and deployment target. With the
toolchain installed, rebuild from the archive without registry access:

    python wheel-source/recipe/wheel_source.py rebuild wheel-source /new/output --compatibility manylinux_2_28

On macOS omit the compatibility option. The recipe creates a fresh Cargo
home and target and uses the included vendored dependencies. A rebuilt
wheel can be installed independently with pip --no-index --no-deps.

To modify the combined work, copy the extracted source, edit the library
sources under vendor/ (including the GMP/MPFR sources inside gmp-mpfr-sys),
and refresh that crate's .cargo-checksum.json files mapping. Preserve its
package field (registry lock identity), remove deleted entries, and hash
every remaining or new file except .cargo-checksum.json with SHA-256:

    python - CRATE_DIR <<'PY'
    import hashlib, json, pathlib, sys
    root = pathlib.Path(sys.argv[1])
    p = root / ".cargo-checksum.json"
    obj = json.loads(p.read_text())
    obj["files"] = {f.relative_to(root).as_posix(): hashlib.sha256(f.read_bytes()).hexdigest()
                    for f in sorted(root.rglob("*")) if f.is_file() and f != p}
    p.write_text(json.dumps(obj, sort_keys=True))
    PY

Then rebuild using a new output directory and install the modified wheel.
A modified build is not the official released artifact. Neither the
candidate receipt nor a successful rebuild alone grants redistribution
authorization. Retain the source archive, platform recipe, link evidence,
license inventory and hash-bound human review for formal release.
