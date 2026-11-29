"""One scoped test-only modified MPFR relink witness; never a distributable wheel."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import zipfile

from verify import verify

MARKER = "RAWMOCS_TEST_ONLY_MODIFIED_MPFR_GET_STR"
MPFR = "vendor/gmp-mpfr-sys-1.7.1/mpfr-4.2.2-c/src/get_str.c"
CRATE = "vendor/gmp-mpfr-sys-1.7.1"


def sha(b):
    return hashlib.sha256(b).hexdigest()


def require(ok, message):
    if not ok:
        raise ValueError(message)


def run(folder, repo, revision, out):
    reviewed = verify(folder, repo, revision, "manylinux_2_28_x86_64")
    receipt = json.loads((folder / "wheel-source-candidate.json").read_text())
    archive = folder / receipt["source"]["filename"]
    official = folder / receipt["wheel"]["filename"]
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as temp:
        tmp = Path(temp)
        with tarfile.open(archive, "r:gz") as tar:
            tar.extractall(tmp, filter="data")
        source = tmp / "wheel-source"
        file = source / MPFR
        original = file.read_bytes()
        anchor = b"  /* Is the base argument valid? Valid values are -36 to -2 and 2 to 62. */"
        require(original.count(anchor) == 1, "MPFR source anchor changed")
        # Preserve numerical behavior; prove the changed library is really invoked.
        modified = b"#include <stdio.h>\n" + original.replace(
            anchor, f'  fputs ("{MARKER}\\n", stderr);\n'.encode() + anchor)
        file.write_bytes(modified)
        crate = source / CRATE
        checksum = crate / ".cargo-checksum.json"
        check = json.loads(checksum.read_text())
        check["files"][file.relative_to(crate).as_posix()] = sha(modified)
        checksum.write_text(json.dumps(check, sort_keys=True))
        rebuilt = tmp / "modified-wheel"
        recipe = source / "recipe/wheel_source.py"
        subprocess.run([sys.executable, str(recipe), "rebuild", str(source), str(rebuilt),
                        "--compatibility", "manylinux_2_28"], check=True)
        wheels = list(rebuilt.glob("*.whl"))
        require(len(wheels) == 1 and sha(wheels[0].read_bytes()) != reviewed["wheel_sha256"],
                "modified wheel must differ")
        for wheel, expected in ((official, False), (wheels[0], True)):
            with zipfile.ZipFile(wheel) as z:
                ext = [n for n in z.namelist() if n.startswith("rawmocs/_native") and n.endswith(".so")]
                require(len(ext) == 1 and (MARKER.encode() in z.read(ext[0])) == expected,
                        "native marker mismatch")
            env = tmp / ("modified-env" if expected else "original-env")
            subprocess.run([sys.executable, "-m", "venv", str(env)], check=True)
            py = env / "bin/python"
            subprocess.run([str(py), "-m", "pip", "install", "--no-index", "--no-deps",
                            "--only-binary=:all:", str(wheel)], check=True)
            result = subprocess.run([str(py), "-I", "-c",
                'import rawmocs; r=rawmocs.solve("p cnf 1 1\\nc t wmc\\n1 0\\n"); assert r.sat and r.as_decimal() == (1, 0); print("REL LINK API PASS")'],
                cwd=tmp, capture_output=True, text=True, check=True)
            require((MARKER in result.stderr) == expected, "runtime modified-library marker mismatch")
            (out / ("modified.log" if expected else "original.log")).write_text(result.stdout + result.stderr)
        result = dict(reviewed, status="WHEEL_MODIFIED_MPFR_RELINK_WITNESS_PASS",
                      modified_source_sha256=sha(modified),
                      original_source_sha256=sha(original),
                      modified_wheel_sha256=sha(wheels[0].read_bytes()),
                      modified_wheel_distributed=False)
        (out / "relink-witness.json").write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    print(result["status"], revision, flush=True)


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("folder", type=Path)
    p.add_argument("repo", type=Path)
    p.add_argument("revision")
    p.add_argument("out", type=Path)
    a = p.parse_args()
    run(a.folder.resolve(), a.repo.resolve(), a.revision, a.out.resolve())
