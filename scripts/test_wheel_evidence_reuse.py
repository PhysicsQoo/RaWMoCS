import unittest
from wheel_evidence_reuse import verify_diff, audit, WORKFLOW, WORKFLOW_BLOBS


def row(path, status="M", old="100644", new="100644", blob="b"*40):
    return (f":{old} {new} {'a'*40} {blob} {status}\0{path}\0").encode()


class EvidenceReuseTests(unittest.TestCase):
    def test_publisher_and_exact_reviewed_workflow(self):
        for blob in WORKFLOW_BLOBS:
            self.assertEqual(verify_diff(row("scripts/wheel_release.py") + row(WORKFLOW, blob=blob)),
                             [WORKFLOW, "scripts/wheel_release.py"])

    def test_unknown_changes_fail_closed(self):
        for path in ("crates/rawmocs-python/src/lib.rs", "crates/rawmocs-python/Cargo.lock",
                     "pyproject.toml", "scripts/wheel_source/wheel_source.py",
                     "scripts/wheel_source/verify.py", "scripts/wheel_source/relink_witness.py",
                     ".github/workflows/stable-package-admission.yml", WORKFLOW):
            with self.subTest(path=path), self.assertRaises(ValueError):
                verify_diff(row(path))

    def test_deleted_or_mode_changed_publisher_fails(self):
        for raw in (row("scripts/wheel_release.py", "D", new="000000"),
                    row("scripts/wheel_release.py", new="100755"),
                    row("scripts/wheel_release.py") * 2,
                    b"bad"):
            with self.assertRaises(ValueError):
                verify_diff(raw)

    def test_tampered_or_missing_artifact_fails(self):
        for blob in (b"", b"tampered"):
            with self.assertRaises(ValueError):
                audit(blob)


if __name__ == "__main__":
    unittest.main()
