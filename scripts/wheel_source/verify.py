"""Independently replay the wheel/source artifact contract without rebuilding."""
import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import subprocess
import tarfile
import tomllib
import zipfile

PREFIX = "project/python/rawmocs/_distribution/"
LOCK = "project/crates/rawmocs-python/Cargo.lock"


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def safe(name):
    p = PurePosixPath(name)
    require(not p.is_absolute() and ".." not in p.parts and "\\" not in name
            and p.as_posix() == name and name != ".", "unsafe member: " + name)
    return name


def read_source(path):
    files = {}
    seen = set()
    with tarfile.open(path, "r:gz") as tar:
        for m in tar:
            n = safe(m.name)
            require(n not in seen, "duplicate source member: " + n)
            seen.add(n)
            require(n == "wheel-source" or n.startswith("wheel-source/"), "wrong source root")
            require(m.isdir() or m.isfile(), "nonregular source member: " + n)
            if m.isfile():
                files[n.removeprefix("wheel-source/")] = tar.extractfile(m).read()
    return files


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo)


def verify(folder, repo, revision, platform):
    rec = json.loads((folder / "wheel-source-candidate.json").read_text())
    pkg = json.loads((folder / "package-candidate.json").read_text())
    require(rec["status"] == "WHEEL_CORRESPONDING_SOURCE_CANDIDATE_PASS" and
            rec["offline_vendor_build"] is True and rec["distribution_authorized"] is False and
            rec["publication_authorized"] is False, "source receipt not a candidate")
    require(rec["revision"] == pkg["revision"] == revision and
            git(repo, "rev-parse", "HEAD").decode().strip() == revision, "revision mismatch")
    require(rec["version"] == pkg["identity"]["version"], "version mismatch")
    require(rec["wheel"]["filename"] == pkg["wheel"]["filename"] and
            rec["wheel"]["sha256"] == pkg["wheel"]["sha256"], "wheel receipt mismatch")
    v = rec["version"]
    name = f"rawmocs-{v}-cp312-cp312-{platform}.whl"
    source = f"rawmocs-{v}-wheel-source.tar.gz"
    require(rec["wheel"]["filename"] == name and rec["source"]["filename"] == source, "artifact names")
    require(sorted(p.name for p in folder.glob("*.whl")) == [name], "wheel count")
    require(sorted(p.name for p in folder.glob("*-wheel-source.tar.gz")) == [source], "source count")
    wheel = folder / name
    archive = folder / source
    require(sha(wheel.read_bytes()) == rec["wheel"]["sha256"] and
            sha(archive.read_bytes()) == rec["source"]["sha256"], "artifact digest mismatch")
    files = read_source(archive)
    require({k: sha(b) for k, b in files.items()} == rec["source"]["files"], "source inventory mismatch")
    cfg = json.loads(files["build-config.json"])
    require(cfg == rec["build_config"] and cfg["revision"] == revision and cfg["version"] == v
            and cfg["python_lock_sha256"] == sha(files[LOCK]) == pkg["identity"]["python_lock_sha256"]
            and "release: 1.100.1" in cfg["rustc"] and cfg["maturin"] == "maturin 1.8.3",
            "build configuration mismatch")
    for n, data in files.items():
        if n.startswith("project/") and n != "project/PKG-INFO" and not n.startswith(PREFIX):
            require(data == git(repo, "show", revision + ":" + n.removeprefix("project/")),
                    "project source mismatch: " + n)
        elif not n.startswith(("project/", "vendor/")):
            require(n in {"build-config.json", "REBUILD.md", "recipe/wheel_source.py"},
                    "unexpected source member: " + n)
    for n, p in (("REBUILD.md", "scripts/wheel_source/REBUILD.md"),
                 ("recipe/wheel_source.py", "scripts/wheel_source/wheel_source.py")):
        require(files[n] == git(repo, "show", revision + ":" + p), "recipe mismatch: " + n)
    for root in ("crates/rawmocs-python/src", "crates/rawmocs-cli/src", "crates/rawmocs-core/src", "python/rawmocs"):
        tracked = git(repo, "ls-tree", "-r", "--name-only", revision, "--", root).decode().splitlines()
        require(tracked and all("project/" + n in files for n in tracked), "incomplete project tree: " + root)
    packages = tomllib.loads(files[LOCK].decode())["package"]
    registry = {p["name"] + "-" + p["version"]: p["checksum"] for p in packages
                if p.get("source", "").startswith("registry+")}
    roots = {n.split("/")[1] for n in files if n.startswith("vendor/")}
    require(roots == set(registry), "vendor package coverage")
    for crate, h in registry.items():
        prefix = "vendor/" + crate + "/"
        check = json.loads(files[prefix + ".cargo-checksum.json"])
        actual = {n.removeprefix(prefix): sha(b) for n, b in files.items()
                  if n.startswith(prefix) and n != prefix + ".cargo-checksum.json"}
        require(check["package"] == h and actual == check["files"], "vendor checksum mismatch: " + crate)
    notices = {n.removeprefix(PREFIX): sha(b) for n, b in files.items() if n.startswith(PREFIX)}
    require(notices == rec["notices"] and notices, "notice receipt mismatch")
    for n in notices:
        if n.startswith("registry/"):
            require("vendor/" + n.removeprefix("registry/") in files and
                    notices[n] == sha(files["vendor/" + n.removeprefix("registry/")]), "vendor notice mismatch: " + n)
    required = {
        "registry/rug-1.30.0/LICENSE-LGPL.md", "registry/rug-1.30.0/LICENSE-GPL.md",
        "registry/gmp-mpfr-sys-1.7.1/LICENSE-LGPL.md",
        "registry/gmp-mpfr-sys-1.7.1/LICENSE-GPL.md",
        "registry/gmp-mpfr-sys-1.7.1/gmp-6.3.0-c/COPYING.LESSERv3",
        "registry/gmp-mpfr-sys-1.7.1/gmp-6.3.0-c/COPYINGv3",
        "registry/gmp-mpfr-sys-1.7.1/mpfr-4.2.2-c/COPYING.LESSER",
        "registry/gmp-mpfr-sys-1.7.1/mpfr-4.2.2-c/COPYING", "README.txt"}
    require(required <= notices.keys(), "required numerical library notices missing")
    rust_names = {PurePosixPath(n).name for n in notices if n.startswith("rust/")}
    require({"LICENSE-MIT", "LICENSE-APACHE"} <= rust_names and
            any(n.upper().startswith("COPYRIGHT") for n in rust_names), "Rust notices missing")
    with zipfile.ZipFile(wheel) as z:
        require(len(z.namelist()) == len(set(z.namelist())), "duplicate wheel member")
        actual = {n.removeprefix("rawmocs/_distribution/"): sha(z.read(n))
                  for n in z.namelist() if n.startswith("rawmocs/_distribution/") and not n.endswith("/")}
        require(actual == notices, "wheel embedded notices mismatch")
    return {"status": "WHEEL_SOURCE_INDEPENDENT_REPLAY_PASS", "revision": revision,
            "version": v, "platform": platform, "wheel_sha256": rec["wheel"]["sha256"],
            "source_sha256": rec["source"]["sha256"], "source_files": len(files),
            "notice_files": len(notices), "distribution_authorized": False,
            "publication_authorized": False}


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("folder", type=Path)
    p.add_argument("repo", type=Path)
    p.add_argument("revision")
    p.add_argument("platform")
    p.add_argument("out", type=Path)
    a = p.parse_args()
    result = verify(a.folder, a.repo, a.revision, a.platform)
    a.out.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    print(result["status"], result["revision"], result["platform"], flush=True)
