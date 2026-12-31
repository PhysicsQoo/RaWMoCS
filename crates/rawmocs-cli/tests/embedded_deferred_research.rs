#![cfg(feature = "embedded-deferred-research")]
use rawmocs_mpfr::{
    CancellationToken, FailureKind, Precision, SolveOptions, SolverMode, solve_text,
    solve_text_deferred_research,
};

#[test]
fn per_call_opt_in_preserves_zero_unsat_and_cancel() {
    let opts = SolveOptions {
        precision: Precision::Digits30,
        mode: SolverMode::Auto,
        timeout_ms: Some(1000),
        ..Default::default()
    };
    for raw in [
        "p cnf 1 1\nc t wmc\nc p weight 1 0 0 0\n1 0\n",
        "p cnf 1 2\nc t wmc\n1 0\n-1 0\n",
    ] {
        let ordinary = solve_text(raw, opts).unwrap();
        let disabled = solve_text_deferred_research(raw, opts, false, None).unwrap();
        let enabled = solve_text_deferred_research(raw, opts, true, None).unwrap();
        for got in [&disabled, &enabled] {
            assert_eq!(ordinary.sat, got.sat);
            assert_eq!(ordinary.route, got.route);
            assert_eq!(ordinary.real_mpfr().binary(), got.real_mpfr().binary());
            assert_eq!(ordinary.imag_mpfr().binary(), got.imag_mpfr().binary());
            assert_eq!(ordinary.diagnostics.fallback, got.diagnostics.fallback);
            assert_eq!(got.diagnostics.deferred_reuse_hits(), 0);
        }
        let token = CancellationToken::new();
        token.cancel();
        let err = solve_text_deferred_research(raw, opts, true, Some(&token)).unwrap_err();
        assert_eq!(err.kind, FailureKind::Cancelled);
        assert_eq!(err.diagnostics.deferred_reuse_hits(), 0);
    }
}
