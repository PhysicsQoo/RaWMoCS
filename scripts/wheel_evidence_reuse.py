"""Reuse a pinned engineering witness, never a release artifact or approval.

The witness covers the exact source/toolchain used in the historical run.
A later candidate may reuse only the engineering fact if its tracked
changes are confined to explicitly reviewed non-build paths. Publication
must still use the stable admission's own exact artifacts and review.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import zipfile

HEAD = "74f92d673bb53fa53ddd8bf9bd3f9e367e70083c"
REVISION = "0daac8ee9b6171fefec058d410a97f3b9dbdb1b5"
TREE = "aa151ac8c40df0cd3dee1579084085b2c162e345"
RUN = 46282267922
ARTIFACT = 15318911864
ZIP_SHA = "634f7e81bb48c35c78bf8ea202ba0bcb6654c89583d5535e9c45b232f6062eed"
WITNESS_SHA = "5fd0acd9ecafd825687ed433ba51b1ec71e6b1cf19fbbe7b3815ca04310061d9"
ENV_SHA = "cb06da296c0ca2e982c0c5d03000476e8ee8afac78ed82057f417f01cb3b1507"
WORKFLOW = ".github/workflows/rust-science.yml"
# Exact reviewed routing-only workflow versions, not a wildcard exception.
WORKFLOW_BLOBS = {"b84caf8138f1d0a475d453f9b784f912c3cc4ac2",
                  "41e9d033e1dc793675ebb6d646d98668d6a52219"}
NON_BUILD = {"scripts/ci_scope.py", "scripts/test_ci_scope.py",
             "scripts/wheel_release.py", "scripts/test_wheel_release.py",
             "scripts/stable_release.py", "scripts/test_stable_release.py",
             "scripts/wheel_evidence_reuse.py", "scripts/test_wheel_evidence_reuse.py"}
MARKER = b"RAWMOCS_TEST_ONLY_MODIFIED_MPFR_GET_STR"
PLATFORM = "manylinux_2_28_x86_64"


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def digest(b):
    return hashlib.sha256(b).hexdigest()


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo)


def verify_diff(raw):
    rows = raw.split(b"\0")
    require(rows.pop() == b"" and len(rows) % 2 == 0, "malformed raw diff")
    changes = []
    for header, name in zip(rows[::2], rows[1::2]):
        m = re.fullmatch(rb":([0-7]{6}) ([0-7]{6}) ([0-9a-f]{40}) ([0-9a-f]{40}) ([AM])", header)
        require(m is not None, "nonregular, deleted or unsupported change")
        before, after, _, blob, status = m.groups()
        path = name.decode("utf-8")
        require(after == b"100644" and ((status == b"A" and before == b"000000") or
                (status == b"M" and before == b"100644")), "mode change")
        require(path not in changes, "duplicate path")
        require(path in NON_BUILD or (path == WORKFLOW and blob.decode() in WORKFLOW_BLOBS),
                "build input or unreviewed change: " + path)
        changes.append(path)
    return sorted(changes)


def scope(repo, current):
    require(re.fullmatch(r"[0-9a-f]{40}", current), "exact revision required")
    require(git(repo, "rev-parse", "--verify", current + "^{commit}").decode().strip() == current,
            "current revision mismatch")
    require(git(repo, "rev-parse", HEAD + "^{tree}").decode().strip() == TREE, "historical tree mismatch")
    require(subprocess.run(["git", "merge-base", "--is-ancestor", HEAD, current], cwd=repo).returncode == 0,
            "historical candidate not ancestor")
    require(git(repo, "rev-parse", current + ":" + WORKFLOW).decode().strip() in WORKFLOW_BLOBS,
            "unreviewed build workflow")
    return verify_diff(git(repo, "diff", "--raw", "--no-abbrev", "--no-renames", "-z", HEAD, current))


def audit(blob):
    require(digest(blob) == ZIP_SHA, "historical artifact digest mismatch")
    import io
    with zipfile.ZipFile(io.BytesIO(blob)) as z:
        require(len(z.namelist()) == len(set(z.namelist())) and z.testzip() is None, "artifact ZIP integrity")
        raw = z.read("relink-evidence/relink-witness.json")
        require(digest(raw) == WITNESS_SHA, "witness receipt digest")
        w = json.loads(raw)
        require(w["status"] == "WHEEL_MODIFIED_MPFR_RELINK_WITNESS_PASS" and
                w["revision"] == REVISION and w["platform"] == PLATFORM and
                w["distribution_authorized"] is False and w["publication_authorized"] is False and
                w["modified_wheel_distributed"] is False, "historical witness identity")
        original = z.read("relink-evidence/original.log")
        modified = z.read("relink-evidence/modified.log")
        require(b"REL LINK API PASS" in original and b"REL LINK API PASS" in modified and
                MARKER not in original and MARKER in modified, "runtime witness mismatch")
        require(digest(z.read("build-environment.txt")) == ENV_SHA, "toolchain evidence mismatch")
        candidate = json.loads(z.read("wheel-source-candidate.json"))
        require(candidate["revision"] == REVISION and candidate["version"] == w["version"] and
                candidate["source"]["sha256"] == w["source_sha256"] and
                candidate["wheel"]["sha256"] == w["wheel_sha256"], "candidate witness mismatch")
        for key in ("source", "wheel"):
            item = candidate[key]
            require(digest(z.read(item["filename"])) == item["sha256"], "candidate byte mismatch")
        require(w["wheel_sha256"] != w["modified_wheel_sha256"] and
                w["original_source_sha256"] != w["modified_source_sha256"], "no changed binary/source")
        return w


def replay(repo, current, artifact):
    changes = scope(repo, current)
    witness = audit(artifact.read_bytes())
    return {"status": "W4_ENGINEERING_WITNESS_REUSE_PASS", "current_revision": current,
            "historical_revision": REVISION, "historical_head": HEAD, "historical_tree": TREE,
            "historical_run": RUN, "historical_artifact": ARTIFACT, "artifact_sha256": ZIP_SHA,
            "witness_sha256": WITNESS_SHA, "environment_sha256": ENV_SHA,
            "historical_wheel_sha256": witness["wheel_sha256"],
            "historical_source_sha256": witness["source_sha256"], "reviewed_changes": changes,
            "current_binary_qualified": False, "distribution_authorized": False,
            "publication_authorized": False}


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("repo", type=Path)
    p.add_argument("current")
    p.add_argument("artifact", type=Path)
    p.add_argument("out", type=Path)
    a = p.parse_args()
    result = replay(a.repo, a.current, a.artifact)
    a.out.write_text(json.dumps(result, sort_keys=True, indent=2) + "\n")
    print(result["status"], result["current_revision"], flush=True)
