"""Verify stable package versions or explicitly sync local path locks; no publish."""
import argparse
from pathlib import Path
import json
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def load(p):
    return tomllib.loads((ROOT / p).read_text())


def git(*args):
    return subprocess.check_output(["git", "-C", str(ROOT), *args])


def version_scope():
    pub = load("packaging/rawmocs/Cargo.toml")
    V = pub["package"]["version"]
    assert re.fullmatch(r"\d+\.\d+\.\d+", V) and tuple(map(int, V.split("."))) > (0, 4, 0)
    cli = load("crates/rawmocs-cli/Cargo.toml")
    py = load("crates/rawmocs-python/Cargo.toml")
    core = load("crates/rawmocs-core/Cargo.toml")
    bench = load("benchmarks/rust_core/Cargo.toml")
    assert pub["package"]["name"] == "rawmocs" and pub["package"]["publish"] == ["crates-io"]
    assert pub["lib"]["name"] == pub["bin"][0]["name"] == "rawmocs"
    assert all(m["package"]["version"] == V for m in (pub, cli, py))
    assert load("pyproject.toml")["project"]["version"] == V
    assert all(m["package"]["publish"] is False for m in (cli, py, core, bench))
    assert py["dependencies"]["rawmocs_mpfr"]["version"] == "=" + V
    assert all(not isinstance(d, dict) or not ({"path", "git"} & d.keys()) for d in pub["dependencies"].values())
    core_version = core["package"]["version"]
    bench_version = bench["package"]["version"]
    return V, {
        "crates/rawmocs-cli/Cargo.lock": {"rawmocs-cli": V, "rawmocs-core": core_version},
        "crates/rawmocs-python/Cargo.lock": {"rawmocs-cli": V, "rawmocs-python": V, "rawmocs-core": core_version},
        "packaging/rawmocs/Cargo.lock": {"rawmocs": V},
        "benchmarks/rust_core/Cargo.lock": {"rawmocs-benchmarks": bench_version, "rawmocs-core": core_version},
    }


def local_version_only(before, after, versions):
    """Require exact parsed lock equality apart from specified local versions."""
    expected = tomllib.loads(before.decode())
    seen = set()
    for entry in expected["package"]:
        if "source" not in entry:
            name = entry["name"]
            if name not in versions or name in seen:
                raise ValueError(f"Unexpected local lock package: {name}")
            seen.add(name)
            entry["version"] = versions[name]
    if seen != set(versions) or tomllib.loads(after.decode()) != expected:
        raise ValueError("Cargo lock differs from the required local version-only synchronization")


def verify():
    V, specs = version_scope()
    for path, versions in specs.items():
        content = (ROOT / path).read_bytes()
        local_version_only(content, content, versions)
    # Record the exact source trees, allowing new admitted solver changes in future versions.
    dirs = ["crates/rawmocs-core/src", "crates/rawmocs-cli/src", "crates/rawmocs-python/src",
            "python/rawmocs", "python/tests"]
    trees = {d: git("rev-parse", "HEAD:" + d).decode().strip() for d in dirs}
    print(json.dumps({"status": "STABLE_RELEASE_VERSION_SCOPE_PASS",
                      "revision": git("rev-parse", "HEAD").decode().strip(),
                      "version": V, "source_trees": trees, "publication_authorized": False}, indent=2))


def sync_local_locks(*, offline=False):
    """Update only the four tracked locks, after isolated Cargo resolution."""
    V, specs = version_scope()
    before = {path: (ROOT / path).read_bytes() for path in specs}
    with tempfile.TemporaryDirectory(prefix="rawmocs-local-lock-sync-") as directory:
        temp = Path(directory)
        ignore = shutil.ignore_patterns("target", ".git", "__pycache__", "*.pyc")
        shutil.copyfile(ROOT / "Cargo.toml", temp / "Cargo.toml")
        shutil.copytree(ROOT / "crates", temp / "crates", ignore=ignore)
        shutil.copytree(ROOT / "benchmarks/rust_core", temp / "benchmarks/rust_core", ignore=ignore)
        # Flat crates.io package has no direct source tree; use the existing
        # stager and copy the tracked lock before asking Cargo to synchronize it.
        stage = temp / "standalone"
        subprocess.run([sys.executable, str(ROOT / "scripts/stage_single_rust_crate.py"),
                        str(ROOT), str(stage)], check=True, stdout=subprocess.DEVNULL)
        (stage / "Cargo.lock").write_bytes(before["packaging/rawmocs/Cargo.lock"])
        after = {}
        for path, versions in specs.items():
            manifest = (stage / "Cargo.toml" if path == "packaging/rawmocs/Cargo.lock"
                        else (temp / path).with_name("Cargo.toml"))
            command = ["cargo", "update", "--workspace", "--manifest-path", str(manifest)]
            if offline:
                command.append("--offline")
            subprocess.run(command, cwd=ROOT, check=True)
            after[path] = manifest.with_name("Cargo.lock").read_bytes()
            local_version_only(before[path], after[path], versions)
        if any((ROOT / path).read_bytes() != content for path, content in before.items()):
            raise ValueError("Source lock changed during sync; retry on an unchanged checkout")
        if version_scope() != (V, specs):
            raise ValueError("Source versions changed during sync")
        for path, content in after.items():
            if content != before[path]:
                (ROOT / path).write_bytes(content)
                print(f"Synchronized {path}")
            else:
                print(f"Already synchronized {path}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--sync-local-locks", action="store_true",
                        help="sync tracked local path-package locks after version edits")
    parser.add_argument("--offline", action="store_true",
                        help="use the local Cargo cache for lock synchronization")
    args = parser.parse_args()
    if args.sync_local_locks:
        sync_local_locks(offline=args.offline)
    else:
        if args.offline:
            parser.error("--offline requires --sync-local-locks")
        verify()


if __name__ == "__main__":
    main()
