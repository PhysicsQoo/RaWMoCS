import unittest
from stable_release import BASE_SHA,index_state,intent,validate_request,verify_run,NAMES,STEPS,REPO
from copy import deepcopy
from unittest.mock import patch
from stable_release import verify_exact_draft, preflight
from release_source import digest
from wheel_release import PLATFORMS
class StableReleaseTests(unittest.TestCase):
    def setUp(self):
        self.v="0.4.1";self.sha="a"*64;self.rev="b"*40
        self.base={"vers":"0.4.0","cksum":BASE_SHA,"yanked":False}
        self.r={"version":self.v,"revision":self.rev,"admission_run":123,"notes":"releases/v0.4.1.md","artifacts":{k:{"id":i+1,"digest":"sha256:"+self.sha} for i,k in enumerate(NAMES)},"wasm":{"run":123,"id":3,"digest":"sha256:"+self.sha,"review_sha256":self.sha}}
        self.r["wheels"]={"platforms":{p:{"producer":{"id":10+2*i,"digest":"sha256:"+self.sha},"consumer":{"id":11+2*i,"digest":"sha256:"+self.sha}} for i,p in enumerate(PLATFORMS)},"review_sha256":self.sha}
    def test_wheel_pins_required_and_unique(self):
        r=deepcopy(self.r);del r["wheels"]
        with self.assertRaises(ValueError):validate_request(r)
        r=deepcopy(self.r);r["wheels"]["platforms"][next(iter(PLATFORMS))]["producer"]["id"]=r["artifacts"]["crate"]["id"]
        with self.assertRaises(ValueError):validate_request(r)
    def test_pypi_expected_selection_and_partial_resume(self):
        from stable_release import python_distributions, pypi_missing
        names = [f"rawmocs-{self.v}-cp312-cp312-{p}.whl" for p in PLATFORMS]
        names += [f"rawmocs-{self.v}.tar.gz"]
        assets = {n: n.encode() for n in names}
        assets["wheel-source.tar.gz"] = b"not for PyPI"
        self.assertEqual(set(python_distributions(self.r, assets)), set(names))
        rows = [{"filename": n, "digests": {"sha256": digest(assets[n])},
                 "yanked": False, "url": f"https://files.pythonhosted.org/packages/mock/{n}"}
                for n in names]
        payload = {"info": {"name": "rawmocs", "version": self.v}, "urls": rows}
        lookup = lambda url: (404, b"") if "pypi.org/" in url else (200, assets[url.rsplit("/", 1)[-1]])
        self.assertEqual(set(pypi_missing(self.r, assets, get_file=lookup)), set(names))
        from json import dumps
        def registry(rows):
            return lambda url: (200, dumps(payload | {"urls": rows}).encode()) if "pypi.org/" in url else lookup(url)
        self.assertEqual(set(pypi_missing(self.r, assets, get_file=registry(rows[:2]))), set(names[2:]))
        self.assertEqual(pypi_missing(self.r, assets, get_file=registry(rows)), {})
        for bad in (rows[:1] + rows, [rows[0] | {"yanked": True}],
                    [rows[0] | {"filename": "unexpected.whl"}],
                    [rows[0] | {"url": "https://example.org/other"}],
                    [rows[0] | {"digests": {"sha256": self.sha}}]):
            with self.assertRaises(ValueError):
                pypi_missing(self.r, assets, get_file=registry(bad))
        with self.assertRaises(ValueError):
            pypi_missing(self.r, assets, get_file=lambda url: registry(rows)(url) if "pypi.org/" in url else (200, b"wrong bytes"))
        with self.assertRaises(ValueError):
            python_distributions(self.r, {n: assets[n] for n in names[:-1]})

    def test_pypi_requires_link_in_immutable_metadata(self):
        from stable_release import verify_pypi_metadata
        from io import BytesIO
        from zipfile import ZipFile
        v = self.v
        metadata = f"Name: rawmocs\nVersion: {v}\n".encode()
        link = b"Project-URL: Corresponding Source, https://github.com/PhysicsQoo/RaWMoCS/releases\n"
        def payload(wheel_metadata):
            raw = BytesIO()
            with ZipFile(raw, "w") as z:
                z.writestr(f"rawmocs-{v}.dist-info/METADATA", wheel_metadata)
            return {f"rawmocs-{v}-cp312-cp312-{p}.whl": raw.getvalue() for p in PLATFORMS} | {f"rawmocs-{v}.tar.gz": b"fixture"}
        with patch("stable_release.archive_files", return_value={"PKG-INFO": metadata + link}):
            verify_pypi_metadata(self.r, payload(metadata + link))
            for m in (metadata, metadata + link + link, metadata.replace(b"rawmocs", b"other") + link):
                with self.assertRaises(ValueError):
                    verify_pypi_metadata(self.r, payload(m))
        with patch("stable_release.archive_files", return_value={"PKG-INFO": metadata}):
            with self.assertRaises(ValueError):
                verify_pypi_metadata(self.r, payload(metadata + link))

    def test_pypi_stage_preserves_bytes_and_requires_public_source(self):
        from stable_release import stage_pypi
        from pathlib import Path
        from tempfile import TemporaryDirectory
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            output = root / "output"
            stage = root / "stage"
            stage.mkdir()
            draft = {"draft": True}
            f = f"rawmocs-{self.v}.tar.gz"
            approved = {f: b"admitted bytes"}
            with patch("stable_release.authorize_pypi", return_value=self.rev), \
                 patch("stable_release.head", return_value=self.rev), \
                 patch("stable_release.preflight", return_value="MATCH"), \
                 patch("stable_release.releases",return_value=[draft]), \
                 patch("stable_release.verify_release") as public, \
                 patch("stable_release.verify_pypi_metadata"), \
                 patch("stable_release.tempfile.mkdtemp",return_value=str(stage)), \
                 patch("stable_release.pypi_missing",return_value=approved) as missing, \
                 patch.dict("os.environ",{"GITHUB_OUTPUT":str(output)}):
                with self.assertRaises(ValueError):
                    stage_pypi(self.r,approved)
                self.assertFalse(output.exists())
                draft["draft"] = False
                stage_pypi(self.r,approved)
                public.assert_called_once()
                self.assertEqual([p.name for p in stage.iterdir()],[f])
                self.assertEqual((stage/f).read_bytes(),approved[f])
                self.assertEqual(output.read_text(),"needed=true\ndirectory=stage\n")
                missing.return_value = {}
                stage_pypi(self.r,approved)
                self.assertTrue(output.read_text().endswith("needed=false\n"))

    def test_pypi_requires_explicit_channel_and_dispatch(self):
        from stable_release import authorize_pypi
        for bad in (False, "true", 1):
            with self.assertRaises(ValueError):
                validate_request(self.r | {"pypi": bad})
        validate_request(self.r | {"pypi": True})
        with patch("stable_release.authorize", return_value=self.rev):
            with patch.dict("os.environ", {"GITHUB_EVENT_NAME": "push"}):
                with self.assertRaises(ValueError):
                    authorize_pypi(self.r | {"pypi": True})
            with patch.dict("os.environ", {"GITHUB_EVENT_NAME": "workflow_dispatch"}):
                with self.assertRaises(ValueError):
                    authorize_pypi(self.r)
                self.assertEqual(authorize_pypi(self.r | {"pypi": True}), self.rev)

    def test_pypi_readback_waits_for_complete_set_and_preserves_conflicts(self):
        from stable_release import verify_pypi
        file = {f"rawmocs-{self.v}.tar.gz": b"admitted bytes"}
        with patch("stable_release.authorize_pypi") as authorize, \
             patch("stable_release.time.sleep") as sleep, \
             patch("stable_release.pypi_missing", side_effect=(file, file, {})) as check:
            verify_pypi(self.r, file)
            authorize.assert_called_once_with(self.r)
            self.assertEqual(check.call_count, 3)
            self.assertEqual(sleep.call_count, 2)
        with patch("stable_release.authorize_pypi"), patch("stable_release.time.sleep") as sleep, \
             patch("stable_release.pypi_missing", return_value=file) as check:
            with self.assertRaisesRegex(ValueError, "PyPI incomplete"):
                verify_pypi(self.r, file)
            self.assertEqual(check.call_count, 9)
            self.assertEqual(sleep.call_count, 8)
        with patch("stable_release.authorize_pypi"), patch("stable_release.time.sleep") as sleep, \
             patch("stable_release.pypi_missing", side_effect=ValueError("PyPI file hash conflict")) as check:
            with self.assertRaisesRegex(ValueError, "file hash conflict"):
                verify_pypi(self.r, file)
            check.assert_called_once()
            sleep.assert_not_called()


    def _pypi_readback_fixture(self):
        names = [f"rawmocs-{self.v}-cp312-cp312-{p}.whl" for p in PLATFORMS]
        names.append(f"rawmocs-{self.v}.tar.gz")
        assets = {n: n.encode() for n in names}
        rows = [{"filename": n, "digests": {"sha256": digest(assets[n])},
                 "yanked": False, "url": f"https://files.pythonhosted.org/packages/mock/{n}"}
                for n in names]
        return assets, rows

    def test_pypi_readback_delayed_partial_visibility(self):
        from json import dumps
        from unittest.mock import call
        from stable_release import verify_pypi
        assets, rows = self._pypi_readback_fixture()
        lookups = []
        downloads = []
        def registry(url):
            if "pypi.org/" in url:
                lookups.append(url)
                if len(lookups) <= 6:
                    return 404, b""
                visible = rows[:2] if len(lookups) == 7 else rows
                doc = {"info": {"name": "rawmocs", "version": self.v}, "urls": visible}
                return 200, dumps(doc).encode()
            name = url.rsplit("/", 1)[-1]
            downloads.append(name)
            return 200, assets[name]

        with patch("stable_release.authorize_pypi") as authorize, \
             patch("stable_release.get", side_effect=registry), \
             patch("stable_release.time.sleep") as sleep, \
             patch("stable_release.stage_pypi", side_effect=AssertionError("unexpected upload staging")) as stage:
            verify_pypi(self.r, assets)
            authorize.assert_called_once_with(self.r)
            stage.assert_not_called()
            self.assertEqual(len(lookups), 8)
            self.assertEqual(sleep.call_args_list, [call(x) for x in (3, 6, 12, 24, 30, 30, 30)])
            self.assertEqual(downloads, [x["filename"] for x in rows[:2] + rows])

    def test_pypi_readback_permanent_missing_bounded(self):
        from unittest.mock import call
        from stable_release import verify_pypi
        assets, _ = self._pypi_readback_fixture()
        with patch("stable_release.authorize_pypi"), \
             patch("stable_release.get", return_value=(404, b"")) as get, \
             patch("stable_release.time.sleep") as sleep, \
             patch("stable_release.stage_pypi", side_effect=AssertionError("unexpected upload staging")) as stage:
            with self.assertRaisesRegex(ValueError, "PyPI incomplete"):
                verify_pypi(self.r, assets)
            self.assertEqual(get.call_args_list, [call(f"https://pypi.org/pypi/rawmocs/{self.v}/json")] * 9)
            self.assertEqual(sleep.call_args_list, [call(x) for x in (3, 6, 12, 24, 30, 30, 30, 30)])
            stage.assert_not_called()

    def test_pypi_readback_conflicts_fail_without_retry(self):
        from json import dumps
        from stable_release import verify_pypi
        assets, rows = self._pypi_readback_fixture()
        info = {"name": "rawmocs", "version": self.v}
        conflicts = [
            (info | {"version": "0.0.0"}, rows, "project/version conflict", 1),
            (info, [rows[0] | {"digests": {"sha256": self.sha}}], "file hash conflict", 1),
            (info, [rows[0] | {"yanked": True}], "unexpected, duplicate or yanked", 1),
            (info, rows[:1], "downloaded bytes conflict", 2),
        ]
        for metadata, visible, message, calls in conflicts:
            with self.subTest(message=message), \
                 patch("stable_release.authorize_pypi"), \
                 patch("stable_release.time.sleep") as sleep, \
                 patch("stable_release.get", side_effect=[(200, dumps({"info": metadata, "urls": visible}).encode()),
                                                           (200, b"wrong bytes")]) as get:
                with self.assertRaisesRegex(ValueError, message):
                    verify_pypi(self.r, assets)
                self.assertEqual(get.call_count, calls)
                sleep.assert_not_called()

    def test_registry_new_and_resume(self):
        rows=[self.base,{"vers":"0.4.0-rc.1","cksum":"c"*64,"yanked":False}]
        self.assertEqual(index_state(rows,self.v,self.sha),"READY")
        self.assertEqual(index_state(rows+[{"vers":self.v,"cksum":self.sha,"yanked":False}],self.v,self.sha),"MATCH")
    def test_registry_rejects_conflicts(self):
        for row in ({"vers":self.v,"cksum":"d"*64,"yanked":False},{"vers":self.v,"cksum":self.sha,"yanked":True},self.base):
            with self.assertRaises(ValueError):index_state([self.base,row],self.v,self.sha)
        with self.assertRaises(ValueError):index_state([],self.v,self.sha)
    def test_intent(self):
        intent("workflow_dispatch",{"inputs":{"registry_mode":"stable-trusted"}},self.rev)
        intent("push",{"ref":"refs/heads/main","after":self.rev,"head_commit":{"id":self.rev,"message":"[publish-stable]"}},self.rev)
        for mode in ("stable-preflight","trusted","none"):
            with self.assertRaises(ValueError):intent("workflow_dispatch",{"inputs":{"registry_mode":mode}},self.rev)
        with self.assertRaises(ValueError):intent("push",{"ref":"refs/heads/main","after":self.rev,"head_commit":{"id":self.rev,"message":"ordinary"}},self.rev)
    def test_request(self):
        validate_request(self.r)
        for key,val in (("version","0.4.1-rc.1"),("version","0.4.0"),("revision","main"),("notes","../x"),("admission_run",True),("artifacts",{})):
            r=self.r|{key:val}
            with self.assertRaises(ValueError):validate_request(r)
    def test_admission_identity(self):
        d={"id":123,"head_sha":self.rev,"repository":{"full_name":REPO},"head_repository":{"full_name":REPO},"path":".github/workflows/stable-package-admission.yml","head_branch":"release/v0.4.1","event":"push","status":"completed","conclusion":"success"}
        jobs={"total_count":len(STEPS),"jobs":[{"name":k,"status":"completed","conclusion":"success","steps":[{"name":s,"conclusion":"success"} for s in STEPS[k]]} for k in STEPS]}
        verify_run(self.r,d,jobs)
        bad=deepcopy(jobs);bad["jobs"][-1]["conclusion"]="skipped"
        with self.assertRaises(ValueError):verify_run(self.r,d,bad)
        bad=deepcopy(jobs);bad["jobs"][0]["name"]=NAMES["crate"]
        with self.assertRaises(ValueError):verify_run(self.r,d,bad)
        with self.assertRaises(ValueError):validate_request(self.r|{"wasm":self.r["wasm"]|{"run":124}})
        for k,v in (("head_sha","c"*40),("conclusion","failure"),("head_branch","other"),("event","pull_request")):
            with self.assertRaises(ValueError):verify_run(self.r,d|{k:v},jobs)
        j=deepcopy(jobs);j["jobs"][0]["steps"][0]["conclusion"]="skipped"
        with self.assertRaises(ValueError):verify_run(self.r,d,j)
    def test_exact_draft_rejects_wrong_identity_or_bytes(self):
        assets={"package":b"verified"}
        d={"tag_name":"v"+self.v,"draft":True,"prerelease":False,"name":"RaWMoCS v"+self.v,
           "author":{"login":"github-actions[bot]"},"target_commitish":"main","body":"notes",
           "assets":[{"name":"package","digest":"sha256:"+digest(b"verified"),"state":"uploaded"}]}
        with patch("stable_release.Path.read_text",return_value="notes"):
            verify_exact_draft(d,self.r,assets)
            for bad in ({"author":{"login":"other"}},{"target_commitish":"other"},{"body":"bad"},
                        {"assets":[]},{"prerelease":True},{"draft":False}):
                with self.assertRaises(ValueError):verify_exact_draft(d|bad,self.r,assets)
    def test_registry_ready_forbids_existing_tag_or_release(self):
        with patch("stable_release.checked_state",return_value="READY"), patch("stable_release.tag_commit",return_value=None), patch("stable_release.releases",return_value=[]):
            self.assertEqual(preflight(self.r,{}),"READY")
        with patch("stable_release.checked_state",return_value="READY"), patch("stable_release.tag_commit",return_value=self.rev), patch("stable_release.releases",return_value=[]):
            with self.assertRaises(ValueError):preflight(self.r,{})
if __name__=="__main__":unittest.main()
