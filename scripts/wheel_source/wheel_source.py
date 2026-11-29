"""Native wheel corresponding-source candidate, not redistribution authorization."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile

MANIFEST = "crates/rawmocs-python/Cargo.toml"
LOCK = "crates/rawmocs-python/Cargo.lock"
NOTICE = "python/rawmocs/_distribution"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def run(*args, cwd=None, env=None):
    subprocess.run(args, cwd=cwd, env=env, check=True)


def output(*args, cwd=None, env=None):
    return subprocess.check_output(args, cwd=cwd, env=env)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def inventory(root):
    require(not any(p.is_symlink() for p in root.rglob("*")), "symlink in source")
    return {p.relative_to(root).as_posix(): digest(p.read_bytes())
            for p in sorted(root.rglob("*")) if p.is_file()}


def notice(name):
    n = Path(name).name.upper()
    return n.startswith(("LICENSE", "COPYING", "NOTICE", "COPYRIGHT", "AUTHORS")) and not n.endswith((".RS", ".C", ".H", ".PY"))


def copy_notices(root, dest):
    for p in sorted(root.rglob("*")):
        if p.is_file() and not p.is_symlink() and notice(p.name):
            target = dest / p.relative_to(root)
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(p, target)


def prepare(repo, source, revision, version):
    project = source / "project"
    source.mkdir()
    with tempfile.TemporaryDirectory() as tmp:
        run("maturin", "sdist", "--out", tmp, cwd=repo)
        archive = Path(tmp) / f"rawmocs-{version}.tar.gz"
        with tarfile.open(archive, "r:gz") as tar:
            require(all(m.isfile() or m.isdir() for m in tar.getmembers()), "unexpected sdist entry")
            tar.extractall(source, filter="data")
        (source / f"rawmocs-{version}").rename(project)
    # Every original sdist file must be tracked and byte-identical (apart from generated metadata).
    for name, h in inventory(project).items():
        if name != "PKG-INFO":
            require(digest(output("git", "show", revision + ":" + name, cwd=repo)) == h,
                    "sdist source mismatch: " + name)
    require((project / LOCK).read_bytes() == (repo / LOCK).read_bytes(), "lock drift")
    vendor = source / "vendor"
    run("cargo", "vendor", "--locked", "--versioned-dirs", "--manifest-path", MANIFEST,
        str(vendor), cwd=project)
    packages = tomllib.loads((project / LOCK).read_text())["package"]
    registry = [p for p in packages if p.get("source", "").startswith("registry+")]
    require(len(registry) == len(list(vendor.iterdir())), "vendor coverage mismatch")
    notices = project / NOTICE
    notices.mkdir()
    for p in registry:
        name = p["name"] + "-" + p["version"]
        root = vendor / name
        checksum = json.loads((root / ".cargo-checksum.json").read_text())
        require(checksum["package"] == p["checksum"], "registry checksum mismatch: " + name)
        actual = inventory(root)
        require({k: v for k, v in actual.items() if k != ".cargo-checksum.json"} == checksum["files"],
                "vendor file inventory mismatch: " + name)
        copy_notices(root, notices / "registry" / name)
    for name in ("rug-1.30.0", "gmp-mpfr-sys-1.7.1"):
        root = notices / "registry" / name
        require(root.is_dir() and any(p.is_file() for p in root.rglob("*")), "missing LGPL notices: " + name)
    sysroot = Path(output("rustc", "--print", "sysroot").decode().strip())
    # Match the previously admitted WASM inventory's toolchain source roots.
    rust = notices / "rust"
    rustlib = sysroot / "lib/rustlib/src/rust"
    require((rustlib / "library").is_dir(), "matching rust-src missing")
    for origin, dest in ((sysroot / "share/doc/rust", rust / "distribution"),
                         (sysroot / "share/doc/rust/html", rust / "html"),
                         (rustlib, rust / "source")):
        for p in sorted(origin.glob("*")):
            if p.is_file() and notice(p.name):
                dest.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(p, dest / p.name)
    copy_notices(rustlib / "library", rust / "library")
    names = {p.name.upper() for p in rust.rglob("*") if p.is_file()}
    require({"LICENSE-MIT", "LICENSE-APACHE"} <= names and
            any(n.startswith("COPYRIGHT") for n in names), "Rust runtime notices missing")
    (notices / "README.txt").write_text(
        "RaWMoCS is MIT licensed. Bundled Rust and numerical dependencies retain their own licenses.\n"
        "Rug, gmp-mpfr-sys, GMP and MPFR may be statically linked; their applicable LGPL terms remain in force.\n"
        "Corresponding source and offline rebuild/relink instructions are in the matching "
        "rawmocs wheel-source archive distributed alongside this wheel.\n"
        "No additional restriction on modification of the libraries or reverse engineering to debug modifications is imposed.\n"
        f"Project revision: {revision}\nVersion: {version}\n"
        "The notices are a conservative inventory, not a claim that every dependency is linked.\n")
    recipe = source / "recipe"
    recipe.mkdir()
    shutil.copyfile(Path(__file__), recipe / "wheel_source.py")
    shutil.copyfile(repo / "scripts/wheel_source/REBUILD.md", source / "REBUILD.md")
    config = {"revision": revision, "version": version,
              "python_lock_sha256": digest((project / LOCK).read_bytes()),
              "rustc": output("rustc", "-vV").decode().strip(),
              "maturin": output("maturin", "--version").decode().strip()}
    (source / "build-config.json").write_text(json.dumps(config, sort_keys=True, indent=2) + "\n")
    return config


def build(source, out, compatibility):
    config = json.loads((source / "build-config.json").read_text())
    require(output("rustc", "--version").decode().split()[1] == "1.100.1", "Rust version")
    require(output("maturin", "--version").decode().strip() == "maturin 1.8.3", "maturin version")
    require(sys.version_info[:2] == (3, 12), "CPython 3.12 required")
    project = source / "project"
    require(digest((project / LOCK).read_bytes()) == config["python_lock_sha256"], "lock mismatch")
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as home:
        home = Path(home)
        (home / "config.toml").write_text('[source.crates-io]\nreplace-with = "vendored-sources"\n'
            '[source.vendored-sources]\ndirectory = ' + json.dumps(str(source / "vendor")) + '\n')
        env = dict(os.environ, CARGO_HOME=str(home), CARGO_NET_OFFLINE="true",
                   CARGO_TARGET_DIR=str(home / "target"), GMP_MPFR_SYS_CACHE="_")
        cmd = ["maturin", "build", "--locked", "--offline", "--release", "--interpreter", sys.executable, "--out", str(out)]
        if compatibility != "auto":
            cmd += ["--compatibility", compatibility]
        run(*cmd, cwd=project, env=env)
    print("WHEEL_OFFLINE_VENDOR_BUILD_PASS", flush=True)


def verify_notices(wheel, source):
    expected = inventory(source / "project" / NOTICE)
    with zipfile.ZipFile(wheel) as z:
        names = {n for n in z.namelist() if n.startswith("rawmocs/_distribution/") and not n.endswith("/")}
        actual = {n.removeprefix("rawmocs/_distribution/"): digest(z.read(n)) for n in names}
        require(actual == expected and expected, "wheel notice inventory mismatch")
    return expected


def candidate(repo, out, compatibility):
    revision = output("git", "rev-parse", "HEAD", cwd=repo).decode().strip()
    require(revision == os.environ.get("GITHUB_SHA"), "revision mismatch")
    version = tomllib.loads((repo / "pyproject.toml").read_text())["project"]["version"]
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        source = Path(tmp) / "wheel-source"
        config = prepare(repo, source, revision, version)
        before = inventory(source)
        archive = out / f"rawmocs-{version}-wheel-source.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(source, arcname="wheel-source")
        # Build from an actual extraction of the archive, not from the original checkout.
        extract = Path(tmp) / "replay"
        with tarfile.open(archive, "r:gz") as tar:
            tar.extractall(extract, filter="data")
        replay = extract / "wheel-source"
        require(inventory(replay) == before, "source archive replay mismatch")
        build(replay, out, compatibility)
        require(inventory(replay) == before, "source mutated by build")
        wheels = list(out.glob("*.whl"))
        require(len(wheels) == 1, "expected exactly one wheel")
        licenses = verify_notices(wheels[0], replay)
        receipt = {"schema": 1, "status": "WHEEL_CORRESPONDING_SOURCE_CANDIDATE_PASS",
                   "revision": revision, "version": version, "build_config": config,
                   "compatibility": compatibility, "offline_vendor_build": True,
                   "source": {"filename": archive.name, "sha256": digest(archive.read_bytes()), "files": before},
                   "wheel": {"filename": wheels[0].name, "sha256": digest(wheels[0].read_bytes())},
                   "notices": licenses, "distribution_authorized": False, "publication_authorized": False}
        (out / "wheel-source-candidate.json").write_text(json.dumps(receipt, sort_keys=True, indent=2) + "\n")
    print(receipt["status"], revision, flush=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("mode", choices=["candidate", "rebuild"])
    p.add_argument("source", type=Path)
    p.add_argument("out", type=Path)
    p.add_argument("--compatibility", default="auto", choices=["auto", "manylinux_2_28"])
    a = p.parse_args()
    (candidate if a.mode == "candidate" else build)(a.source.resolve(), a.out.resolve(), a.compatibility)
