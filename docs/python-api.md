# RaWMoCS native Python API

RaWMoCS provides signed-complex full weighted model counting (WMC) through a
native Python extension backed by the same Rust MPFR solver as the CLI.
There is no Python solver, implicit GPMC substitution, or equivalence verdict.
Boolean satisfiability and the numerical weighted count are separate.

## Install

Published v0.5.3 wheels support CPython 3.12 on manylinux 2.28 or newer
(x86-64 and AArch64) and macOS (x86-64 and arm64). Install a matching
prebuilt wheel:

```sh
python3.12 -m pip install --only-binary=:all: rawmocs
```

## Quickstart

```python
from rawmocs import solve

cnf = "p cnf 1 0\nc t wmc\nc p weight 1 -1 0 0\n"
result = solve(cnf)
real, imag = result.as_decimal()
assert result.sat and real == 0 and imag == 0
```

This is a satisfiable formula whose positive and negative literal weights
sum to zero. Omitting a literal weight independently defaults it to one.

```python
import rawmocs
result = rawmocs.solve_file("input.cnf", digits=100, mode="general")
print(result.sat, result.as_decimal(), result.route)
print(result.real_binary, result.diagnostics)
```

`solve` accepts str or UTF-8 bytes; `solve_file` accepts str or PathLike.
Digits 30/60/100/130 mean 100/200/333/432 working MPFR bits. Decimal
transport and lossless stored binary representations are both returned.
Neither is a certified exact mathematical WMC. Conversion to binary64
complex is explicit and lossy. SAT-zero remains distinct from UNSAT.

A solver failure raises `SolveError` with kind, reason and diagnostics,
never a count. Python argument type errors remain normal Python exceptions.
The native call releases the GIL during parsing and solving. A fresh
`CancellationToken` can be cancelled from another Python thread; cancellation
is cooperative, not a hard interrupt. Reference mode checks at its boundary.
The in-process binding does not provide hard time, OOM or RSS isolation.
Use a supervised CLI worker when such isolation is required.
No QuPRS default change or solver speedup is claimed.

## Source and licenses

RaWMoCS is MIT licensed. Bundled native numerical libraries retain their
respective licenses. The [GitHub release assets](https://github.com/PhysicsQoo/RaWMoCS/releases)
contain the matching wheel corresponding source, rebuild recipes and license
notices. See the [repository README](https://github.com/PhysicsQoo/RaWMoCS)
for the weighted CNF format and the native Rust and CLI interfaces.

## Development from source

From a clean source checkout with Rust, GMP/MPFR build tools and CPython 3.12:

```sh
python -m pip install maturin==1.8.3
maturin build --release --interpreter python --compatibility linux
python -m pip install crates/rawmocs-python/target/wheels/*.whl
python -m unittest discover -s python/tests -v
```

This is a local Linux development build, not the release or redistribution
procedure. Release artifacts are built and verified using the repository's
locked packaging workflow.
