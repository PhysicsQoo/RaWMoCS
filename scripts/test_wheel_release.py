import json
import unittest
from test_wheel_evidence_reuse import EvidenceReuseTests
from copy import deepcopy
from wheel_release import PLATFORMS, SCOPE, digest, reviewed_payload, validate_pin


class WheelReleaseContract(unittest.TestCase):
    def setUp(self):
        self.v, self.rev = "0.5.1", "a" * 40
        self.pin = {"platforms": {p: {
            "producer": {"id": i * 2 + 1, "digest": "sha256:" + "b" * 64},
            "consumer": {"id": i * 2 + 2, "digest": "sha256:" + "c" * 64}
        } for i, p in enumerate(PLATFORMS)}, "review_sha256": "d" * 64}
        self.assets = {}
        platforms = {}
        for p in PLATFORMS:
            w = f"rawmocs-{self.v}-cp312-cp312-{p}.whl"
            s = f"rawmocs-{self.v}-{p}-wheel-source.tar.gz"
            self.assets[w] = w.encode()
            self.assets[s] = s.encode()
            platforms[p] = {"wheel": {"name": w, "sha256": digest(self.assets[w])},
                            "source": {"name": s, "sha256": digest(self.assets[s])}}
        self.assets["wheel-distribution.json"] = json.dumps(
            {"version": self.v, "revision": self.rev, "platforms": platforms}).encode()
        self.review = {"status": "APPROVED_FOR_REDISTRIBUTION", "version": self.v,
                       "revision": self.rev, "scope": SCOPE, "review_reference": "fixture only",
                       "assets": {n: digest(b) for n, b in self.assets.items()}}

    def check(self, review=None, assets=None):
        raw = json.dumps(self.review if review is None else review).encode()
        pin = self.pin | {"review_sha256": digest(raw)}
        return reviewed_payload({"version": self.v, "revision": self.rev, "wheels": pin},
                                self.assets if assets is None else assets, raw)

    def test_exact_review(self):
        self.assertEqual(set(self.check()), set(self.assets) | {"wheel-review.json"})

    def test_missing_platform_or_duplicate_id(self):
        for change in ("missing", "duplicate", "extra"):
            p = deepcopy(self.pin)
            keys = list(p["platforms"])
            if change == "missing":
                del p["platforms"][keys[0]]
            elif change == "duplicate":
                p["platforms"][keys[1]]["producer"]["id"] = p["platforms"][keys[0]]["producer"]["id"]
            else:
                p["platforms"]["win_amd64"] = p["platforms"][keys[0]]
            with self.assertRaises(ValueError):
                validate_pin(p)

    def test_wrong_review_identity(self):
        for k, v in (("status", "HOLD"), ("revision", "c" * 40), ("scope", "wasm"),
                     ("version", "0.5.0"), ("review_reference", "")):
            with self.assertRaises(ValueError):
                self.check(self.review | {k: v})

    def test_tampered_assets_and_unapproved_bytes(self):
        name = next(iter(self.assets))
        for assets in (self.assets | {name: b"tampered"}, self.assets | {"extra.whl": b"x"}):
            with self.assertRaises(ValueError):
                self.check(assets=assets)
        with self.assertRaises(ValueError):
            self.check(self.review | {"assets": {}})

    def test_wrong_review_digest(self):
        with self.assertRaises(ValueError):
            reviewed_payload({"version": self.v, "revision": self.rev, "wheels": self.pin},
                             self.assets, json.dumps(self.review).encode())


if __name__ == "__main__":
    unittest.main()
