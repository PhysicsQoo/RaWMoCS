//! Opt-in arithmetic for numeric ADD terminals. This module does not admit a
//! solver route or decide Boolean feasibility. It certifies rounding of the
//! supplied decimal arithmetic expression, not upstream coefficient accuracy.
use crate::{
    factor_prejoin::decimal, CancellationToken, Control, FailureKind, Precision, SolveFailure,
};
use rug::{float::Round, Float};
use std::{collections::HashMap, time::Instant};

const MAX_NODES: usize = 1_000_000;
const MAX_LIVE: usize = 131_072;
const PRECISION_LADDER: [u32; 3] = [160, 256, 432];

/// Reference to a prior node, multiplied by i^quarter_turns (0 through 3).
#[derive(Clone, Copy, Debug)]
pub struct Edge {
    pub node: usize,
    pub quarter_turns: u8,
}

/// Exact decimal constants and Gaussian-rational expression operations.
#[derive(Clone, Copy, Debug)]
pub enum Terminal<'a> {
    Atom { real: &'a str, imag: &'a str },
    Add(Edge, Edge),
    Multiply(Edge, Edge),
}

#[derive(Clone)]
struct Interval(Float, Float);

impl Interval {
    fn point(p: u32, value: &rug::Rational) -> Self {
        Self(
            Float::with_val_round(p, value, Round::Down).0,
            Float::with_val_round(p, value, Round::Up).0,
        )
    }

    fn neg(self) -> Self {
        Self(-self.1, -self.0)
    }

    fn add(&self, rhs: &Self, p: u32) -> Self {
        Self(
            Float::with_val_round(p, &self.0 + &rhs.0, Round::Down).0,
            Float::with_val_round(p, &self.1 + &rhs.1, Round::Up).0,
        )
    }

    fn sub(&self, rhs: &Self, p: u32) -> Self {
        Self(
            Float::with_val_round(p, &self.0 - &rhs.1, Round::Down).0,
            Float::with_val_round(p, &self.1 - &rhs.0, Round::Up).0,
        )
    }

    fn mul(&self, rhs: &Self, p: u32) -> Self {
        let mut lo = Float::with_val(p, f64::INFINITY);
        let mut hi = Float::with_val(p, f64::NEG_INFINITY);
        for x in [&self.0, &self.1] {
            for y in [&rhs.0, &rhs.1] {
                let l = Float::with_val_round(p, x * y, Round::Down).0;
                let h = Float::with_val_round(p, x * y, Round::Up).0;
                if l < lo {
                    lo = l;
                }
                if h > hi {
                    hi = h;
                }
            }
        }
        Self(lo, hi)
    }

    fn valid(&self) -> bool {
        self.0.is_finite() && self.1.is_finite() && self.0 <= self.1
    }

    fn rounded(&self, target: u32) -> Option<Float> {
        let lo = Float::with_val(target, &self.0);
        let hi = Float::with_val(target, &self.1);
        (lo.is_finite() && hi.is_finite() && lo == hi).then(|| {
            if lo == 0 {
                Float::new(target)
            } else {
                lo
            }
        })
    }
}

type IntervalPair = (Interval, Interval);

fn rotate((re, im): IntervalPair, turns: u8) -> IntervalPair {
    match turns {
        0 => (re, im),
        1 => (im.neg(), re),
        2 => (re.neg(), im.neg()),
        _ => (im, re.neg()),
    }
}

fn reject(kind: FailureKind, message: impl Into<String>) -> SolveFailure {
    SolveFailure {
        kind,
        reason: message.into(),
        diagnostics: Box::default(),
    }
}

fn checkpoint(control: Control<'_>, where_: &'static str) -> Result<(), SolveFailure> {
    control.check(where_).map_err(|reason| {
        let kind = if reason == "solver cancelled" {
            FailureKind::Cancelled
        } else {
            FailureKind::Timeout
        };
        reject(kind, reason)
    })
}

fn children(t: Terminal<'_>) -> Option<[Edge; 2]> {
    match t {
        Terminal::Add(l, r) | Terminal::Multiply(l, r) => Some([l, r]),
        Terminal::Atom { .. } => None,
    }
}

/// Certify both real and imaginary components round to unique values under
/// MPFR nearest rounding at the requested width. Retries reuse the same
/// deadline and stop at 432 working bits. Failure contains no count; a caller
/// may invoke its existing fallback with its original remaining budget. At
/// 432 requested bits there is no guard-bit headroom, so valid inputs may
/// decline. A nonfinite target value is never returned as a count.
pub fn evaluate_terminal_dag(
    nodes: &[Terminal<'_>],
    root: Edge,
    precision: Precision,
    deadline: Instant,
    cancel: Option<&CancellationToken>,
) -> Result<(Float, Float), SolveFailure> {
    let control = Control {
        deadline,
        token: cancel,
    };
    checkpoint(control, "ADD terminal deadline")?;
    if nodes.len() > MAX_NODES {
        return Err(reject(FailureKind::ResourceLimit, "ADD terminal node cap"));
    }
    if root.node >= nodes.len() || root.quarter_turns > 3 {
        return Err(reject(
            FailureKind::InvalidInput,
            "invalid ADD terminal root",
        ));
    }
    let mut uses = vec![0u32; root.node + 1];
    uses[root.node] = 1;
    for i in (0..=root.node).rev() {
        if i & 255 == 0 {
            checkpoint(control, "ADD terminal scan deadline")?;
        }
        if uses[i] == 0 {
            continue;
        }
        if let Some(edges) = children(nodes[i]) {
            for e in edges {
                if e.node >= i || e.quarter_turns > 3 {
                    return Err(reject(
                        FailureKind::InvalidInput,
                        "invalid ADD terminal edge",
                    ));
                }
                // Every node adds at most two edges; the node cap bounds this count.
                uses[e.node] += 1;
            }
        }
    }
    let target = precision.bits();
    for p in PRECISION_LADDER.into_iter().filter(|&p| p >= target) {
        checkpoint(control, "ADD interval deadline")?;
        let mut remaining = uses.clone();
        let mut live = HashMap::<usize, IntervalPair>::new();
        for i in 0..=root.node {
            if i & 255 == 0 {
                checkpoint(control, "ADD interval deadline")?;
            }
            if uses[i] == 0 {
                continue;
            }
            let value = match nodes[i] {
                Terminal::Atom { real, imag } => {
                    let re = decimal(real).map_err(|e| reject(FailureKind::InvalidInput, e))?;
                    let im = decimal(imag).map_err(|e| reject(FailureKind::InvalidInput, e))?;
                    (Interval::point(p, &re), Interval::point(p, &im))
                }
                op => {
                    let mut take = |e: Edge| -> IntervalPair {
                        remaining[e.node] -= 1;
                        let value = if remaining[e.node] == 0 {
                            live.remove(&e.node).expect("validated ADD operand")
                        } else {
                            live[&e.node].clone()
                        };
                        rotate(value, e.quarter_turns)
                    };
                    let [l, r] = children(op).expect("arithmetic node");
                    let (u, v) = take(l);
                    let (x, y) = take(r);
                    if matches!(op, Terminal::Add(_, _)) {
                        (u.add(&x, p), v.add(&y, p))
                    } else {
                        (
                            u.mul(&x, p).sub(&v.mul(&y, p), p),
                            u.mul(&y, p).add(&v.mul(&x, p), p),
                        )
                    }
                }
            };
            if !value.0.valid() || !value.1.valid() {
                return Err(reject(
                    FailureKind::RouteRejected,
                    "nonfinite ADD terminal enclosure",
                ));
            }
            if live.len() >= MAX_LIVE {
                return Err(reject(FailureKind::ResourceLimit, "ADD live terminal cap"));
            }
            live.insert(i, value);
        }
        let (re, im) = rotate(
            live.remove(&root.node).expect("validated ADD root"),
            root.quarter_turns,
        );
        // Check again before making a result observable, even for tiny DAGs.
        checkpoint(control, "ADD interval deadline")?;
        if let (Some(re), Some(im)) = (re.rounded(target), im.rounded(target)) {
            return Ok((re, im));
        }
    }
    Err(reject(
        FailureKind::RouteRejected,
        "ADD rounding undecided at working precision cap",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CheckpointProbe;
    use std::{sync::mpsc, time::Duration};
    fn edge(node: usize, quarter_turns: u8) -> Edge {
        Edge {
            node,
            quarter_turns,
        }
    }
    fn atom<'a>(real: &'a str, imag: &'a str) -> Terminal<'a> {
        Terminal::Atom { real, imag }
    }
    fn limit() -> Instant {
        Instant::now() + Duration::from_secs(6)
    }

    #[test]
    fn rounding_and_gaussian_operations() {
        let large = format!("1{:0>99}1", "");
        let nodes = [
            atom(&large, "2"),
            atom("-1e100", "1"),
            Terminal::Add(edge(0, 0), edge(1, 0)),
            atom("-4", "5"),
            Terminal::Multiply(edge(2, 1), edge(3, 0)),
        ];
        for p in [
            Precision::Digits30,
            Precision::Digits60,
            Precision::Digits100,
            Precision::Digits130,
        ] {
            let (re, im) = evaluate_terminal_dag(&nodes, edge(4, 0), p, limit(), None).unwrap();
            // (1+3i)*i*(-4+5i) = 7-19i. The large terms cancel exactly.
            assert_eq!(
                (re, im),
                (Float::with_val(p.bits(), 7), Float::with_val(p.bits(), -19))
            );
        }
        let duplicate = [atom("1", "-2"), Terminal::Add(edge(0, 0), edge(0, 2))];
        let z = evaluate_terminal_dag(&duplicate, edge(1, 3), Precision::Digits30, limit(), None)
            .unwrap();
        assert_eq!(z, (Float::new(100), Float::new(100)));
    }

    #[test]
    fn bad_refs_decimal_and_unvisited_nodes() {
        let p = Precision::Digits30;
        let n = [
            atom("0.1", "-0.3"),
            Terminal::Add(edge(1, 0), edge(0, 0)),
            atom("NaN", "0"),
        ];
        let q = evaluate_terminal_dag(&n, edge(0, 0), p, limit(), None).unwrap();
        assert_eq!(
            q,
            (
                Float::with_val(100, decimal("0.1").unwrap()),
                Float::with_val(100, decimal("-0.3").unwrap())
            )
        );
        for e in [edge(1, 0), edge(2, 0), edge(0, 4), edge(9, 0)] {
            assert_eq!(
                evaluate_terminal_dag(&n, e, p, limit(), None)
                    .unwrap_err()
                    .kind,
                FailureKind::InvalidInput
            );
        }
    }

    #[test]
    fn finite_working_bounds_cannot_certify_infinite_target() {
        let suffix = (rug::Integer::from(10).pow(120) - rug::Integer::from(5).pow(120)).to_string();
        let below_two = format!("1.{suffix:0>120}");
        let mut nodes = vec![atom("1", "0"), atom("2", "0"), atom(&below_two, "0")];
        let mut exponent = (rug::float::exp_max() - 1) as u32;
        assert!(exponent > 120);
        let (mut base, mut acc) = (1, 0);
        while exponent != 0 {
            if exponent & 1 != 0 {
                let term = Terminal::Multiply(edge(acc, 0), edge(base, 0));
                acc = nodes.len();
                nodes.push(term);
            }
            exponent >>= 1;
            if exponent != 0 {
                let term = Terminal::Multiply(edge(base, 0), edge(base, 0));
                base = nodes.len();
                nodes.push(term);
            }
        }
        let ok = evaluate_terminal_dag(&nodes, edge(acc, 0), Precision::Digits30, limit(), None)
            .unwrap();
        assert!(ok.0.is_finite());
        let root = nodes.len();
        nodes.push(Terminal::Multiply(edge(acc, 0), edge(2, 0)));
        let err = evaluate_terminal_dag(&nodes, edge(root, 0), Precision::Digits30, limit(), None)
            .unwrap_err();
        assert_eq!(err.kind, FailureKind::RouteRejected);
    }

    #[test]
    fn no_value_at_unresolved_rounding_midpoint() {
        // At target 100 bits the exact nearest-rounding boundary above 1 is
        // 1+2^-100. Add a decimal epsilon below the 432-bit interval's width.
        let digits = rug::Integer::from(5).pow(100).to_string();
        let midpoint_plus_eps = format!("1.{digits:0>100}{:0>69}1", "");
        let n = [atom(&midpoint_plus_eps, "0")];
        let e =
            evaluate_terminal_dag(&n, edge(0, 0), Precision::Digits30, limit(), None).unwrap_err();
        assert_eq!(e.kind, FailureKind::RouteRejected);
        assert!(e.reason().contains("undecided"));
    }

    #[test]
    fn bounded_and_cancelled_results_do_not_escape() {
        let p = Precision::Digits30;
        let n = [atom("1", "0")];
        assert_eq!(
            evaluate_terminal_dag(&n, edge(0, 0), p, Instant::now(), None)
                .unwrap_err()
                .kind,
            FailureKind::Timeout
        );
        let token = CancellationToken::new();
        let (hit, seen) = mpsc::channel();
        let (res, sync) = mpsc::channel();
        *token.checkpoint_probe.lock().unwrap() = Some(CheckpointProbe {
            reason: "ADD interval deadline",
            reached: hit,
            resume: sync,
        });
        std::thread::scope(|s| {
            let result =
                s.spawn(|| evaluate_terminal_dag(&n, edge(0, 0), p, limit(), Some(&token)));
            seen.recv_timeout(Duration::from_secs(6)).unwrap();
            token.cancel();
            res.send(()).unwrap();
            assert_eq!(
                result.join().unwrap().unwrap_err().kind,
                FailureKind::Cancelled
            );
        });
        let huge = vec![atom("1", "0"); MAX_NODES + 1];
        assert_eq!(
            evaluate_terminal_dag(&huge, edge(0, 0), p, limit(), None)
                .unwrap_err()
                .kind,
            FailureKind::ResourceLimit
        );
    }

    use rug::ops::Pow;
}
