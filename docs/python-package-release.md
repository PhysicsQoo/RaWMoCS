# Python package release admission

RaWMoCS v0.5.2 distributed admitted Python artifacts on GitHub Release only.
The PyPI channel is for the next independently authorized stable release,
not a backfill. Use CPython 3.12 wheels on manylinux_2_28 x86_64/aarch64
and macOS Intel/ARM64; no Windows Python or other interpreter is qualified.

## Reuse the stable admission

The existing stable package admission builds and tests four wheels and one
sdist. The existing publisher replays exact admission inputs, ABI/platform,
source inventory, licenses, relink witness, installed numerical/SAT/failure
contracts and explicit redistribution review. The PyPI path selects just the
five admitted distributions. It does not compile or alter a wheel, package
metadata, the sdist or corresponding source archives. The GitHub release
must first contain the exact corresponding source archives, notices and
relink instructions for each platform. The distributions' Corresponding
Source link points to the GitHub release index: select the tag matching the
installed package version. Build this link into the admitted artifacts.

## Trusted Publishing and release recovery

Configure the protected GitHub Environment `pypi` for `main` only with
the project's release approval rules. In PyPI configure project `rawmocs`,
owner `PhysicsQoo`, repository `RaWMoCS`, workflow `source-release.yml`,
environment `pypi`. If the project is new, use a pending Trusted Publisher.
See the [PyPI instructions](https://docs.pypi.org/trusted-publishers/creating-a-project-through-oidc/).
Use OIDC, not a long-lived token. Do not assume a public 404 means the name
can be claimed.

Only an approved stable request with `"pypi": true` can publish to PyPI.
First use the existing `stable-preflight` dispatch. Then, under the usual
separate formal publication authorization, explicitly dispatch
`stable-trusted` from `main`; a main push alone cannot publish to PyPI.
The request, admitted source revision, crate version, GitHub tag and Python
distributions must match, and corresponding source must already be public.

The publisher checks the exact version JSON and hashes downloaded files
before retrying. A complete matching set is a no-op; a matching partial set
uploads only missing authorized files. Unknown, mismatched or yanked files
block further upload, rather than being skipped or replaced. After any
partial upload, retain the existing tag and source release; resume the same
approved request only once the registry comparison is consistent. Full
cross-channel acceptance requires exact PyPI readback as well as the
existing GitHub, crates.io, WASM and CLI receipts. This does not change the
QuPRS pin or constitute separate solver admission.

PyPI project display casing is set by the project name on the pending
Trusted Publisher. To display `RaWMoCS`, use that spelling there. Keep the
Python distribution metadata, artifact filenames and import as `rawmocs`;
changing that metadata under the pinned builder also changes artifact names.
