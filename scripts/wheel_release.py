"""Read-only native wheel release payload contract; no upload, build or approval."""
import hashlib
import json
from pathlib import Path
import re
import tempfile
from wheel_source.verify import verify, require
from python_package_candidate import audit_wheel, identity

PLATFORMS = {
    "manylinux_2_28_x86_64": "rawmocs-manylinux-x86_64",
    "manylinux_2_28_aarch64": "rawmocs-manylinux-aarch64",
    "macosx_11_0_arm64": "rawmocs-python-macos-15",
    "macosx_10_12_x86_64": "rawmocs-python-macos-15-intel",
}
SCOPE = "native-wheel-corresponding-source-licenses-relink"
HEX = re.compile(r"[0-9a-f]{64}")


def digest(blob):
    return hashlib.sha256(blob).hexdigest()


def validate_pin(pin):
    require(set(pin) == {"platforms", "review_sha256"}, "wheel request fields")
    require(isinstance(pin["review_sha256"], str) and HEX.fullmatch(pin["review_sha256"]),
            "wheel review digest")
    require(set(pin["platforms"]) == set(PLATFORMS), "exact wheel platform set")
    ids = []
    for p in pin["platforms"].values():
        require(set(p) == {"producer", "consumer"}, "producer/consumer pins")
        for a in p.values():
            require(set(a) == {"id", "digest"} and type(a["id"]) is int and a["id"] > 0
                    and isinstance(a["digest"], str) and re.fullmatch(r"sha256:[0-9a-f]{64}", a["digest"]),
                    "wheel artifact pin")
            ids.append(a["id"])
    require(len(ids) == len(set(ids)), "duplicate wheel artifact ID")


def candidate_payload(version, revision, producers, consumers, repo):
    """Verify four exact producer/consumer pairs from one admitted revision.

    Caller must already verify run provenance and ZIP SHA256 for every artifact.
    repo must be a checkout of the admitted revision. No network/build required.
    """
    require(set(producers) == set(consumers) == set(PLATFORMS), "exact wheel platform set")
    assets = {}
    platform_receipts = {}
    with tempfile.TemporaryDirectory() as tmp:
        for platform in PLATFORMS:
            p, c = producers[platform], consumers[platform]
            folder = Path(tmp) / platform
            folder.mkdir()
            wheel = f"rawmocs-{version}-cp312-cp312-{platform}.whl"
            source = f"rawmocs-{version}-wheel-source.tar.gz"
            for name in (wheel, source, "package-candidate.json", "wheel-source-candidate.json"):
                (folder / name).write_bytes(p[name])
            require({n for n in p if n.endswith(".whl")} == {wheel}, "unexpected producer wheel set")
            require({n for n in p if n.endswith("-wheel-source.tar.gz")} == {source}, "unexpected producer source set")
            receipt = verify(folder, repo, revision, platform)
            require(receipt["version"] == version, "wheel version mismatch")
            require(p["package-candidate.json"] == c["package-candidate.json"], "consumer wheel receipt mismatch")
            require(json.loads(c["wheel-source-review.json"]) == receipt, "consumer source review mismatch")
            pkg = json.loads(p["package-candidate.json"])
            require(pkg["identity"] == identity(), "package identity mismatch")
            require(pkg["wheel"] == audit_wheel(folder / wheel, pkg["identity"], platform),
                    "independent wheel RECORD mismatch")
            for logs in (p["contract.log"], c["contract.log"]):
                require(b"Ran 9 tests" in logs and logs.rstrip().endswith(b"OK"),
                        "native API evidence missing")
            # A source filename unique to each platform avoids collisions; the bytes
            # and original source filename remain bound by the candidate receipt.
            source_name = f"rawmocs-{version}-{platform}-wheel-source.tar.gz"
            require(wheel not in assets and source_name not in assets, "asset name collision")
            assets[wheel] = p[wheel]
            assets[source_name] = p[source]
            platform_receipts[platform] = {
                "wheel": {"name": wheel, "sha256": digest(p[wheel])},
                "source": {"name": source_name, "sha256": digest(p[source])},
                "source_receipt_sha256": digest(p["wheel-source-candidate.json"]),
                "consumer_receipt_sha256": digest(c["wheel-source-review.json"]),
            }
    # One modified-library witness for this exact release source, not each
    # platform and not routine CI. Never include the modified wheel in assets.
    p=producers["manylinux_2_28_x86_64"]
    raw=p["relink-evidence/relink-witness.json"]
    witness=json.loads(raw)
    x=platform_receipts["manylinux_2_28_x86_64"]
    marker=b"RAWMOCS_TEST_ONLY_MODIFIED_MPFR_GET_STR"
    original=p["relink-evidence/original.log"];modified=p["relink-evidence/modified.log"]
    require(witness["status"]=="WHEEL_MODIFIED_MPFR_RELINK_WITNESS_PASS" and
            witness["revision"]==revision and witness["version"]==version and
            witness["platform"]=="manylinux_2_28_x86_64" and
            witness["wheel_sha256"]==x["wheel"]["sha256"] and
            witness["source_sha256"]==x["source"]["sha256"] and
            witness["modified_wheel_sha256"]!=witness["wheel_sha256"] and
            witness["original_source_sha256"]!=witness["modified_source_sha256"] and
            witness["modified_wheel_distributed"] is False and
            witness["publication_authorized"] is False and witness["distribution_authorized"] is False,
            "exact release relink witness mismatch")
    require(b"REL LINK API PASS" in original and b"REL LINK API PASS" in modified and
            marker not in original and marker in modified, "modified library runtime marker missing")
    manifest = {"schema": 1, "version": version, "revision": revision,
                "platforms": platform_receipts, "relink": {
                    "receipt": witness, "receipt_sha256": digest(raw),
                    "original_log_sha256": digest(original), "modified_log_sha256": digest(modified)}}
    assets["wheel-distribution.json"] = (json.dumps(manifest, sort_keys=True, indent=2) + "\n").encode()
    return assets


def reviewed_payload(request, assets, raw_review):
    """Fail closed unless the owner-approved review binds every payload byte."""
    validate_pin(request["wheels"])
    require(digest(raw_review) == request["wheels"]["review_sha256"], "wheel review digest mismatch")
    review = json.loads(raw_review)
    require(set(review) == {"status", "version", "revision", "scope", "review_reference", "assets"},
            "wheel review fields")
    require(review["status"] == "APPROVED_FOR_REDISTRIBUTION" and
            review["version"] == request["version"] and review["revision"] == request["revision"] and
            review["scope"] == SCOPE and isinstance(review["review_reference"], str)
            and review["review_reference"].strip(), "wheel redistribution review identity")
    manifest = json.loads(assets["wheel-distribution.json"])
    require(manifest["version"] == request["version"] and manifest["revision"] == request["revision"]
            and set(manifest["platforms"]) == set(PLATFORMS), "distribution manifest identity")
    expected = {"wheel-distribution.json"}
    for platform, item in manifest["platforms"].items():
        for key, name in (("wheel", f"rawmocs-{request['version']}-cp312-cp312-{platform}.whl"),
                          ("source", f"rawmocs-{request['version']}-{platform}-wheel-source.tar.gz")):
            require(item[key] == {"name": name, "sha256": digest(assets[name])}, "manifest asset mismatch")
            expected.add(name)
    require(set(assets) == expected, "unexpected distribution asset set")
    require(review["assets"] == {n: digest(b) for n, b in assets.items()}, "unapproved wheel asset bytes")
    return assets | {"wheel-review.json": raw_review}
