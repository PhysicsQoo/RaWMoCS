//! Exact-local elimination and bounded prejoin contraction.
//! Source-pinned kernel: 379b47242cbd9b4a1e597afc6377cbaf0ac13bce, factor_prejoin.rs.
//! Diagnostic command surface removed; numerical/planner kernel unchanged.
#[cfg(test)]
use crate::parse_emitted;
use crate::{Control, FrontierStop, Outcome, PrejoinStats, Problem, SolveDiagnostics, C};
use rug::{ops::Pow, Assign, Float, Integer, Rational};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const WIDTH: usize = 19;
const RESIDUAL_CAP: usize = 256;
const WORK: usize = 40_000_000;
const LIVE: usize = 2_000_000;
const LOCAL_WORK: usize = 1_000_000;
const EXACT_BITS: u32 = 16_384;
// Match the existing source-phase bridge's 512-byte output buffer. Keep
// exponent and token allocation bounded: even 512 + 4096 decimal digits
// require fewer than EXACT_BITS binary bits before rational reduction.
const DECIMAL_TOKEN_MAX: usize = 512;
const DECIMAL_EXPONENT_MAX: i32 = 4096;
type Scope = BTreeSet<usize>;
type R = (Rational, Rational);
type Cell<T> = Option<T>;
// Experimental policy: constrain M1 reuse to an operation at the recorded
// replay peak, and only for structurally large plans. This byte count is
// the dense slot footprint, not a heap/RSS estimate or a resource limit.
#[cfg(feature = "m1-peak-reuse")]
fn m1_peak_allowed(peak: usize, live: usize, size: usize, extra: usize) -> bool {
    const MIN_SLOT_BYTES: usize = 32 * 1024 * 1024;
    live.saturating_add(size).saturating_add(extra) == peak
        && peak.saturating_mul(std::mem::size_of::<Cell<C>>()) >= MIN_SLOT_BYTES
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Factor<T> {
    scope: Vec<usize>,
    values: Vec<Cell<T>>,
}
#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct Cost {
    width: usize,
    work: usize,
    peak: usize,
    joins: usize,
}
fn deadline(d: Control<'_>) -> Result<(), String> {
    d.check("prejoin deadline")
}
pub(crate) fn decimal(s: &str) -> Result<Rational, String> {
    if s.len() > DECIMAL_TOKEN_MAX {
        return Err("exact decimal length".into());
    }
    let mut p = s.split(['e', 'E']);
    let a = p.next().ok_or("decimal")?;
    let e = p
        .next()
        .map_or(Ok(0), str::parse::<i32>)
        .map_err(|_| "decimal exponent")?;
    if p.next().is_some() || !(-DECIMAL_EXPONENT_MAX..=DECIMAL_EXPONENT_MAX).contains(&e) {
        return Err("decimal exponent".into());
    }
    let neg = a.starts_with('-');
    let a = a.strip_prefix(['-', '+']).unwrap_or(a);
    let (w, f) = a.split_once('.').unwrap_or((a, ""));
    if (w.is_empty() && f.is_empty()) || !w.bytes().chain(f.bytes()).all(|b| b.is_ascii_digit()) {
        return Err("decimal digits".into());
    }
    let mut n = Integer::from_str_radix(&format!("{w}{f}"), 10).map_err(|_| "decimal integer")?;
    if neg {
        n = -n;
    }
    let scale = e - f.len() as i32;
    let d = if scale < 0 {
        Integer::from(10).pow((-scale) as u32)
    } else {
        n *= Integer::from(10).pow(scale as u32);
        Integer::from(1)
    };
    Ok(Rational::from((n, d)))
}
fn one() -> R {
    (Rational::from(1), Rational::from(0))
}
fn checked(x: R) -> Result<R, String> {
    if [&x.0, &x.1].iter().any(|r| {
        r.numer()
            .significant_bits()
            .max(r.denom().significant_bits())
            > EXACT_BITS
    }) {
        return Err("exact local bit cap".into());
    }
    Ok(x)
}
fn rmul_full_reference(a: &R, b: &R) -> Result<R, String> {
    checked((
        Rational::from(&a.0 * &b.0) - Rational::from(&a.1 * &b.1),
        Rational::from(&a.0 * &b.1) + Rational::from(&a.1 * &b.0),
    ))
}
// Use a common denominator only when each pair has nested denominators.
// Integer intermediates are exact; canonicalization and the original final
// bit-cap check are applied before returning either component.
fn common_integer_pair(x: &R) -> Option<(Integer, Integer, Integer)> {
    let r = x.0.denom();
    let i = x.1.denom();
    if r == i {
        return Some((x.0.numer().clone(), x.1.numer().clone(), r.clone()));
    }
    if r > i && Integer::from(r % i) == 0 {
        let scale = Integer::from(r / i);
        return Some((
            x.0.numer().clone(),
            Integer::from(x.1.numer() * &scale),
            r.clone(),
        ));
    }
    if i > r && Integer::from(i % r) == 0 {
        let scale = Integer::from(i / r);
        return Some((
            Integer::from(x.0.numer() * &scale),
            x.1.numer().clone(),
            i.clone(),
        ));
    }
    None
}

fn rmul_common_denominator(a: &R, b: &R) -> Option<Result<R, String>> {
    // Small rationals benefit from GMP's existing canonical arithmetic.
    // Never expand non-nested pairs or bypass input/final bit caps.
    if [&a.0, &a.1, &b.0, &b.1]
        .iter()
        .all(|r| r.denom().significant_bits() < 512)
    {
        return None;
    }
    if [&a.0, &a.1, &b.0, &b.1].iter().any(|r| {
        r.numer()
            .significant_bits()
            .max(r.denom().significant_bits())
            > EXACT_BITS
    }) {
        return None;
    }
    let (ar, ai, ad) = common_integer_pair(a)?;
    let (br, bi, bd) = common_integer_pair(b)?;
    let den = Integer::from(&ad * &bd);
    let re = Integer::from(&ar * &br) - Integer::from(&ai * &bi);
    let im = Integer::from(&ar * &bi) + Integer::from(&ai * &br);
    Some(checked((
        Rational::from((re, den.clone())),
        Rational::from((im, den)),
    )))
}

fn rmul_full(a: &R, b: &R) -> Result<R, String> {
    rmul_common_denominator(a, b).unwrap_or_else(|| rmul_full_reference(a, b))
}
// Exact axes and Boolean support depend on exact rational equality.
// Shortcuts only for algebraic identities, never rounded MPFR comparisons.
fn rmul(a: &R, b: &R) -> Result<R, String> {
    if (a.0 == 0 && a.1 == 0) || (b.0 == 0 && b.1 == 0) {
        return Ok((Rational::from(0), Rational::from(0)));
    }
    if a.0 == 1 && a.1 == 0 {
        return checked(b.clone());
    }
    if b.0 == 1 && b.1 == 0 {
        return checked(a.clone());
    }
    if a.0 == -1 && a.1 == 0 {
        return checked((-b.0.clone(), -b.1.clone()));
    }
    if b.0 == -1 && b.1 == 0 {
        return checked((-a.0.clone(), -a.1.clone()));
    }
    if a.0 == 0 && a.1 == 1 {
        return checked((-b.1.clone(), b.0.clone()));
    }
    if b.0 == 0 && b.1 == 1 {
        return checked((-a.1.clone(), a.0.clone()));
    }
    if a.0 == 0 && a.1 == -1 {
        return checked((b.1.clone(), -b.0.clone()));
    }
    if b.0 == 0 && b.1 == -1 {
        return checked((a.1.clone(), -a.0.clone()));
    }
    // Non-unit real/imaginary axes require only two rational products.
    // Keep exact support and the same final bit-cap check as the full formula.
    if a.1 == 0 {
        return checked((Rational::from(&a.0 * &b.0), Rational::from(&a.0 * &b.1)));
    }
    if b.1 == 0 {
        return checked((Rational::from(&a.0 * &b.0), Rational::from(&a.1 * &b.0)));
    }
    if a.0 == 0 {
        return checked((-Rational::from(&a.1 * &b.1), Rational::from(&a.1 * &b.0)));
    }
    if b.0 == 0 {
        return checked((-Rational::from(&a.1 * &b.1), Rational::from(&a.0 * &b.1)));
    }
    rmul_full(a, b)
}
fn radd(a: Cell<R>, b: Cell<R>) -> Result<Cell<R>, String> {
    match (a, b) {
        (Some(a), Some(b)) => Ok(Some(checked((a.0 + b.0, a.1 + b.1))?)),
        (a, None) | (None, a) => Ok(a),
    }
}
fn reduce_axes<T: PartialEq>(mut f: Factor<T>) -> Factor<T> {
    for j in (0..f.scope.len()).rev() {
        let bit = 1 << j;
        if (0..f.values.len())
            .filter(|m| m & bit == 0)
            .all(|m| f.values[m] == f.values[m | bit])
        {
            f.scope.remove(j);
            f.values = f
                .values
                .into_iter()
                .enumerate()
                .filter_map(|(m, x)| (m & bit == 0).then_some(x))
                .collect();
        }
    }
    f
}
fn rscalar(s: Cell<R>, f: Cell<R>) -> Result<Cell<R>, String> {
    match (s, f) {
        (Some(a), Some(b)) => Ok(Some(rmul(&a, &b)?)),
        _ => Ok(None),
    }
}
fn mask(scope: &[usize], out: &[usize], m: usize, pivot: usize, positive: bool) -> usize {
    scope.iter().enumerate().fold(0, |a, (j, u)| {
        let set = if *u == pivot {
            positive
        } else {
            m & (1 << out.binary_search(u).expect("scope subset")) != 0
        };
        a | (usize::from(set) << j)
    })
}
type Local = (Vec<Factor<R>>, Scope, Cell<R>, Cost);
// Exact multiplicity of each live primal edge; a shared edge disappears
// only when its last supporting factor is removed.
type EdgeCounts = Vec<BTreeMap<usize, usize>>;
fn edge_add(edges: &mut EdgeCounts, scope: &[usize]) {
    for (i, &v) in scope.iter().enumerate() {
        for &u in &scope[i + 1..] {
            *edges[v].entry(u).or_default() += 1;
            *edges[u].entry(v).or_default() += 1;
        }
    }
}
fn edge_remove(edges: &mut EdgeCounts, scope: &[usize]) -> Result<(), String> {
    for (i, &v) in scope.iter().enumerate() {
        for &u in &scope[i + 1..] {
            for (a, b) in [(v, u), (u, v)] {
                let count = edges[a].get_mut(&b).ok_or("local edge missing")?;
                *count = count.checked_sub(1).ok_or("local edge underflow")?;
                if *count == 0 {
                    edges[a].remove(&b);
                }
            }
        }
    }
    Ok(())
}
fn local_contract<'a>(
    bucket: impl Iterator<Item = &'a Factor<R>> + Clone,
    out: &[usize],
    v: usize,
    size: usize,
) -> Result<Factor<R>, String> {
    let mut vals = Vec::with_capacity(size);
    for m in 0..size {
        let mut pair = [None, None];
        for (j, positive) in [false, true].into_iter().enumerate() {
            let mut x = Some(one());
            for f in bucket.clone() {
                let b = &f.values[mask(&f.scope, out, m, v, positive)];
                x = match (x, b) {
                    (Some(a), Some(b)) => Some(rmul(&a, b)?),
                    _ => None,
                };
                if x.is_none() {
                    break;
                }
            }
            pair[j] = x;
        }
        let [a, b] = pair;
        vals.push(radd(a, b)?);
    }
    Ok(reduce_axes(Factor {
        scope: out.to_vec(),
        values: vals,
    }))
}
#[cfg(test)]
fn local(p: &Problem, raw: &str, d: Control<'_>) -> Result<Local, String> {
    local_frontier(p, raw, d, true, true)
}
#[cfg(test)]
fn local_frontier(
    p: &Problem,
    raw: &str,
    d: Control<'_>,
    incremental: bool,
    widen: bool,
) -> Result<Local, String> {
    local_frontier_probe::<false, true>(p, raw, d, incremental, widen, None)
}
// Native-only phase attribution. Prefix replay is a research diagnostic and
// must never be accepted as a completed residual or WMC result.
#[cfg(test)]
fn local_frontier_probe<const PROFILE: bool, const ADJ: bool>(
    p: &Problem,
    raw: &str,
    d: Control<'_>,
    incremental: bool,
    widen: bool,
    step_cap: Option<usize>,
) -> Result<Local, String> {
    local_frontier_policy::<PROFILE, ADJ>(p, raw, d, incremental, widen, step_cap, false)
}

#[cfg(test)]
fn local_frontier_policy<const PROFILE: bool, const ADJ: bool>(
    p: &Problem,
    raw: &str,
    d: Control<'_>,
    incremental: bool,
    widen: bool,
    step_cap: Option<usize>,
    stop_at_bit_cap: bool,
) -> Result<Local, String> {
    local_frontier_diagnostic::<PROFILE, ADJ>(
        p,
        PilotWeights::Text(raw),
        d,
        LocalPolicy {
            incremental,
            widen,
            step_cap,
            stop_at_bit_cap,
        },
        &mut SolveDiagnostics::legacy(),
    )
}

struct LocalPolicy {
    incremental: bool,
    widen: bool,
    step_cap: Option<usize>,
    stop_at_bit_cap: bool,
}

#[cfg(feature = "isolated-and-research")]
struct IsolatedAndFactors {
    used: Vec<bool>,
    gone: Vec<bool>,
    factors: Vec<Factor<R>>,
    work: usize,
}

// Exact opt-in lowering of an isolated, fully defined weighted helper.
// Under z <-> AND(l_1..l_k), every parent assignment has precisely one z.
// Replace z by its existing literal weight evaluated at that value.
#[cfg(feature = "isolated-and-research")]
fn isolated_and_factors(
    p: &Problem,
    weights: &[[R; 2]],
    scopes: &[Vec<usize>],
    initial: usize,
    d: Control<'_>,
) -> Result<IsolatedAndFactors, String> {
    let mut used = vec![false; p.clauses.len()];
    let mut gone = vec![false; p.n + 1];
    let mut output = Vec::new();
    let mut work = 0usize;
    let mut occ = vec![Vec::new(); p.n + 1];
    for (i, c) in p.clauses.iter().enumerate() {
        deadline(d)?;
        for &l in c {
            occ[l.unsigned_abs() as usize].push(i);
        }
    }
    for z in 1..=p.n {
        deadline(d)?;
        let set = &occ[z];
        let k = set.len().saturating_sub(1);
        if !(2..=8).contains(&k) || set.iter().any(|&i| used[i]) {
            continue;
        }
        let zlit = z as i32;
        let mut positives = set
            .iter()
            .copied()
            .filter(|&i| p.clauses[i].contains(&zlit));
        let Some(i) = positives.next() else {
            continue;
        };
        if positives.next().is_some() || p.clauses[i].len() != k + 1 || scopes[i].len() != k + 1 {
            continue;
        }
        let mut parents = BTreeSet::new();
        let mut ok = true;
        for &j in set {
            if i == j {
                continue;
            }
            let c = &p.clauses[j];
            if c.len() != 2 {
                ok = false;
                break;
            }
            let pin = if c[0] == -zlit {
                c[1]
            } else if c[1] == -zlit {
                c[0]
            } else {
                ok = false;
                break;
            };
            if pin.unsigned_abs() as usize == z || !parents.insert(pin) {
                ok = false;
                break;
            }
        }
        // Comparing with a signed set rejects missing, duplicate, or
        // contradictory input definitions, regardless of clause/literal order.
        if !ok
            || parents.len() != k
            || p.clauses[i]
                .iter()
                .any(|&l| l != zlit && !parents.contains(&(-l)))
        {
            continue;
        }
        let scope: Vec<_> = scopes[i].iter().copied().filter(|&u| u != z).collect();
        let n = 1usize << scope.len();
        if work.saturating_add(n) > LOCAL_WORK
            || initial.saturating_add(work).saturating_add(n) > LIVE
        {
            break;
        }
        let mut index = 0;
        for pin in parents {
            let bit = scope
                .binary_search(&(pin.unsigned_abs() as usize))
                .map_err(|_| "AND lowering input scope")?;
            if pin > 0 {
                index |= 1 << bit;
            }
        }
        let [lo, hi] = &weights[z - 1];
        let mut values = vec![Some(lo.clone()); n];
        values[index] = Some(hi.clone());
        output.push(Factor { scope, values });
        for &j in set {
            used[j] = true;
        }
        gone[z] = true;
        work += n;
    }
    Ok(IsolatedAndFactors {
        used,
        gone,
        factors: output,
        work,
    })
}

enum PilotWeights<'a> {
    Text(&'a str),
    #[cfg(test)]
    Exact(Vec<[R; 2]>),
}

fn local_frontier_diagnostic<const PROFILE: bool, const ADJ: bool>(
    p: &Problem,
    raw: PilotWeights<'_>,
    d: Control<'_>,
    policy: LocalPolicy,
    diagnostics: &mut SolveDiagnostics,
) -> Result<Local, String> {
    let LocalPolicy {
        incremental,
        widen,
        step_cap,
        stop_at_bit_cap,
    } = policy;
    let started = if PROFILE { Some(Instant::now()) } else { None };
    let mut phase = started;
    let mut times = [0u128; 6];
    let tick = |phase: &mut Option<Instant>, slot: &mut u128| {
        if PROFILE {
            let now = Instant::now();
            *slot += now
                .duration_since(phase.replace(now).expect("profile clock"))
                .as_nanos();
        }
    };
    let mut steps = 0usize;
    if p.clauses.len() > 16_000 {
        return Err("source clause cap".into());
    }
    let weights = match raw {
        PilotWeights::Text(raw) => {
    let mut weights = vec![[one(), one()]; p.n];
    for line in raw.lines() {
        let a: Vec<_> = line.split_whitespace().collect();
        if a.len() == 7 && a[..3] == ["c", "p", "weight"] {
            let l: i32 = a[3].parse().map_err(|_| "weight literal")?;
            weights[l.unsigned_abs() as usize - 1][usize::from(l > 0)] =
                checked((decimal(a[4])?, decimal(a[5])?))?;
        }
    }
            weights
        }
        #[cfg(test)]
        PilotWeights::Exact(weights) => weights,
    };
    let scopes: Vec<Vec<usize>> = p
        .clauses
        .iter()
        .map(|c| {
            c.iter()
                .map(|l| l.unsigned_abs() as usize)
                .collect::<Scope>()
                .into_iter()
                .collect()
        })
        .collect();
    if scopes.iter().any(|s| s.len() > 9) {
        return Err("clause width cap".into());
    }
    let initial = 2 * p.n + scopes.iter().map(|s| 1usize << s.len()).sum::<usize>();
    if initial > LIVE {
        return Err("initial cells cap".into());
    }
    let mut fs = Vec::new();
    let mut scalar = Some(one());
    let insert =
        |fs: &mut Vec<Factor<R>>, scalar: &mut Cell<R>, f: Factor<R>| -> Result<(), String> {
            let f = reduce_axes(f);
            if f.scope.is_empty() {
                *scalar = rscalar(scalar.take(), f.values.into_iter().next().unwrap())?;
            } else {
                fs.push(f);
            }
            Ok(())
        };
    #[cfg(feature = "isolated-and-research")]
    let IsolatedAndFactors {
        used,
        gone,
        factors: isolated,
        work: fold_work,
    } = isolated_and_factors(p, &weights, &scopes, initial, d)?;
    #[cfg(feature = "isolated-and-research")]
    if diagnostics.legacy_stderr {
        eprintln!(
            "PREJOIN_ISOLATED_AND count={} cells={fold_work}",
            isolated.len()
        );
    }
    #[cfg(feature = "isolated-and-research")]
    for f in isolated {
        insert(&mut fs, &mut scalar, f)?;
    }
    let clauses = p.clauses.iter().zip(scopes);
    #[cfg(feature = "isolated-and-research")]
    let clauses = clauses
        .enumerate()
        .filter_map(|(j, pair)| (!used[j]).then_some(pair));
    for (c, scope) in clauses {
        deadline(d)?;
        let values = (0..1usize << scope.len())
            .map(|m| {
                c.iter()
                    .any(|l| {
                        (m & (1 << scope.binary_search(&(l.unsigned_abs() as usize)).unwrap()) != 0)
                            == (*l > 0)
                    })
                    .then(one)
            })
            .collect();
        insert(&mut fs, &mut scalar, Factor { scope, values })?;
    }
    for (i, [a, b]) in weights.into_iter().enumerate() {
        #[cfg(feature = "isolated-and-research")]
        if gone[i + 1] {
            continue;
        }
        insert(
            &mut fs,
            &mut scalar,
            Factor {
                scope: vec![i + 1],
                values: vec![Some(a), Some(b)],
            },
        )?;
    }
    tick(&mut phase, &mut times[0]);
    let indexed_nodes = 1..=p.n;
    #[cfg(feature = "isolated-and-research")]
    let indexed_nodes = indexed_nodes.filter(|&u| !gone[u]);
    let mut nodes: Scope = indexed_nodes.collect();
    #[cfg(not(feature = "isolated-and-research"))]
    let fold_work = 0;
    let mut cost = Cost {
        work: fold_work,
        peak: initial + fold_work,
        ..Cost::default()
    };
    // Stable factor IDs preserve the old vector's survivor/insertion order.
    let mut tables: BTreeMap<usize, Factor<R>> = fs.into_iter().enumerate().collect();
    let mut next = tables.len();
    let mut owners = vec![Scope::new(); p.n + 1];
    let mut edges: EdgeCounts = if ADJ {
        vec![BTreeMap::new(); p.n + 1]
    } else {
        Vec::new()
    };
    let mut live = 0usize;
    for (&id, f) in &tables {
        live += f.values.len();
        for &v in &f.scope {
            owners[v].insert(id);
        }
        if ADJ {
            edge_add(&mut edges, &f.scope);
        }
    }
    let neighbors = |v: usize,
                     owners: &[Scope],
                     tables: &BTreeMap<usize, Factor<R>>,
                     edges: &EdgeCounts|
     -> Scope {
        if ADJ {
            edges[v].keys().copied().collect()
        } else {
            owners[v]
                .iter()
                .flat_map(|id| tables[id].scope.iter().copied())
                .filter(|&u| u != v)
                .collect()
        }
    };
    let key =
        |v: usize, owners: &[Scope], tables: &BTreeMap<usize, Factor<R>>, edges: &EdgeCounts| {
            let degree = if ADJ {
                edges[v].len()
            } else {
                neighbors(v, owners, tables, edges).len()
            };
            (degree, owners[v].len(), usize::MAX - v)
        };
    // Exact ordered-set queue: no stale entries, one key per active variable.
    let mut queue: BTreeSet<_> = nodes
        .iter()
        .map(|&v| key(v, &owners, &tables, &edges))
        .collect();
    let mut keys: Vec<_> = (0..=p.n)
        .map(|v| {
            if v == 0 {
                None
            } else {
                Some(key(v, &owners, &tables, &edges))
            }
        })
        .collect();
    let mut local_width = 4;
    tick(&mut phase, &mut times[1]);
    while !nodes.is_empty() {
        if step_cap.is_some_and(|cap| steps >= cap) {
            break;
        }
        deadline(d)?;
        let k = if incremental {
            *queue.first().ok_or("local queue empty")?
        } else {
            nodes
                .iter()
                .map(|&v| key(v, &owners, &tables, &edges))
                .min()
                .ok_or("local pivot")?
        };
        let v = usize::MAX - k.2;
        let nb = neighbors(v, &owners, &tables, &edges);
        if nb.len() > local_width {
            // Preserve every previously admitted width-4 route. Widen only
            // if the old residual cap would otherwise reject the problem.
            if widen && local_width == 4 && nodes.len() > RESIDUAL_CAP {
                local_width = 6;
            }
            if nb.len() > local_width {
                break;
            }
        }
        let out: Vec<_> = nb.iter().copied().collect();
        let size = 1usize << out.len();
        let mut proposed = cost.clone();
        proposed.work += 2 * size * owners[v].len();
        proposed.peak = proposed.peak.max(live + 2 * size);
        proposed.width = proposed.width.max(out.len());
        if proposed.work > LOCAL_WORK || proposed.peak > LIVE {
            return Err("local budget".into());
        }
        // The opt-in frontier prepares the entire exact result, including
        // scalar folding, before touching ownership, queue, or live costs.
        let prepared = if stop_at_bit_cap {
            let bucket = owners[v].iter().map(|id| &tables[id]);
            let result = local_contract(bucket, &out, v, size).and_then(|mut f| {
                let folded = if f.scope.is_empty() {
                    Some(rscalar(
                        scalar.clone(),
                        f.values.pop().expect("scalar cell"),
                    )?)
                } else {
                    None
                };
                Ok((f, folded))
            });
            match result {
                Ok(result) => Some(result),
                Err(reason) if reason == "exact local bit cap" => {
                    diagnostics.frontier_stop = Some(FrontierStop {
                        steps,
                        remaining: nodes.len(),
                    });
                    if diagnostics.legacy_stderr {
                        eprintln!("PREJOIN_FRONTIER_STOP steps={steps} remaining={} reason=exact local bit cap", nodes.len());
                    }
                    break;
                }
                Err(reason) => return Err(reason),
            }
        } else {
            None
        };
        deadline(d)?;
        cost = proposed;
        if incremental {
            for u in std::iter::once(v).chain(nb.iter().copied()) {
                if !queue.remove(&keys[u].take().ok_or("local missing key")?) {
                    return Err("local queue drift".into());
                }
            }
        }
        tick(&mut phase, &mut times[2]);
        let ids = std::mem::take(&mut owners[v]);
        let mut bucket = Vec::with_capacity(ids.len());
        for id in ids {
            let f = tables.remove(&id).ok_or("local factor owner")?;
            live -= f.values.len();
            if ADJ {
                edge_remove(&mut edges, &f.scope)?;
            }
            for &u in &f.scope {
                if u != v && !owners[u].remove(&id) {
                    return Err("local incidence drift".into());
                }
            }
            bucket.push(f);
        }
        if ADJ && !edges[v].is_empty() {
            return Err("local pivot edge drift".into());
        }
        tick(&mut phase, &mut times[3]);
        let (f, folded) = match prepared {
            Some(result) => result,
            None => (local_contract(bucket.iter(), &out, v, size)?, None),
        };
        tick(&mut phase, &mut times[4]);
        if f.scope.is_empty() {
            scalar = match folded {
                Some(value) => value,
                None => rscalar(scalar.take(), f.values.into_iter().next().unwrap())?,
            };
        } else {
            live += f.values.len();
            for &u in &f.scope {
                owners[u].insert(next);
            }
            if ADJ {
                edge_add(&mut edges, &f.scope);
            }
            tables.insert(next, f);
            next += 1;
        }
        nodes.remove(&v);
        if incremental {
            for u in nb {
                let k = key(u, &owners, &tables, &edges);
                keys[u] = Some(k);
                if !queue.insert(k) {
                    return Err("local queue duplicate".into());
                }
            }
        }
        steps += 1;
        tick(&mut phase, &mut times[5]);
    }
    if PROFILE {
        tick(&mut phase, &mut times[2]);
        if diagnostics.legacy_stderr {
            eprintln!("LOCAL_PROFILE_NS init={} index={} select={} detach={} contract={} reinsert={} steps={} remaining={} work={} peak={}",times[0],times[1],times[2],times[3],times[4],times[5],steps,nodes.len(),cost.work,cost.peak);
        }
    }
    if step_cap.is_none() && nodes.len() > RESIDUAL_CAP {
        return Err("residual variable cap".into());
    }
    Ok((tables.into_values().collect(), nodes, scalar, cost))
}
fn restrict(
    fs: &[Factor<R>],
    scalar: &Cell<R>,
    cuts: &[usize],
    m: usize,
) -> Result<(Vec<Factor<R>>, Cell<R>), String> {
    let mut out = Vec::new();
    let mut scalar = scalar.clone();
    for f in fs {
        let mut f = f.clone();
        for (i, v) in cuts.iter().enumerate() {
            if let Ok(j) = f.scope.binary_search(v) {
                let bit = 1 << j;
                let value = m & (1 << i) != 0;
                f.scope.remove(j);
                f.values = f
                    .values
                    .into_iter()
                    .enumerate()
                    .filter_map(|(a, x)| ((a & bit != 0) == value).then_some(x))
                    .collect();
            }
        }
        let f = reduce_axes(f);
        if f.scope.is_empty() {
            scalar = rscalar(scalar, f.values.into_iter().next().unwrap())?;
        } else {
            out.push(f);
        }
    }
    Ok((out, scalar))
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Op {
    ids: Vec<usize>,
    dst: usize,
    out: Vec<usize>,
    pivot: Option<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    ops: Vec<Op>,
    cost: Cost,
    extra: usize,
}
// Research-only lifetime audit; never changes the selected plan or arithmetic.
fn audit_adjacent_materialization(p: &Plan) {
    let total_cells = p.ops.iter().map(|op| 1usize << op.out.len()).sum::<usize>();
    let mut count = [0usize; 4];
    let mut cells = [0usize; 4];
    let mut last_two = (0usize, 0usize);
    let mut top = Vec::new();
    let mut last_two_join_elim = (0usize, 0usize);
    for (i, pair) in p.ops.windows(2).enumerate() {
        let (a, b) = (&pair[0], &pair[1]);
        let adjacent_single_use = b.ids.iter().filter(|&&id| id == a.dst).count() == 1;
        let injective_outputs = b.out.iter().all(|v| a.out.binary_search(v).is_ok());
        let mut weight = 0;
        let mut join_elim_weight = 0;
        if adjacent_single_use && injective_outputs {
            let cls = 2 * usize::from(a.pivot.is_some()) + usize::from(b.pivot.is_some());
            weight = 1usize << a.out.len();
            top.push((weight, i, a, b));
            count[cls] += 1;
            cells[cls] += weight;
            if cls == 1 {
                join_elim_weight = weight;
            }
        }
        last_two = (last_two.1, last_two.1.max(last_two.0 + weight));
        last_two_join_elim = (
            last_two_join_elim.1,
            last_two_join_elim.1.max(last_two_join_elim.0 + join_elim_weight),
        );
    }
    top.sort_unstable_by_key(|(weight, i, _, _)| (std::cmp::Reverse(*weight), *i));
    for (weight, i, a, b) in top.into_iter().take(4) {
        eprintln!(
            "INTERMEDIATE_EDGE producer={} consumer={} cells={} widths={}/{} bucket={}/{} pivots={:?}/{:?} producer_in_consumer_slot={:?}",
            i, i + 1, weight, a.out.len(), b.out.len(), a.ids.len(), b.ids.len(),
            a.pivot, b.pivot, b.ids.iter().position(|id| *id == a.dst)
        );
    }
    eprintln!(
        "INTERMEDIATE_AUDIT ops={} output_cells={} pair_counts={:?} pair_cells={:?} nonoverlap_cells={} join_elim_cells={}",
        p.ops.len(), total_cells, count, cells, last_two.1, last_two_join_elim.1
    );
}

// Dense indices are local to a plan; original variable IDs and ordering remain
// unchanged. A mask represents the same undirected graph as the ordered sets.
fn mask_indices(mut m: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if m == 0 {
            return None;
        }
        let i = m.trailing_zeros() as usize;
        m &= m - 1;
        Some(i)
    })
}
#[derive(Clone, Copy)]
struct Mask<const N: usize>([u64; N]);
impl<const N: usize> Mask<N> {
    fn empty() -> Self {
        Self([0; N])
    }
    fn insert(&mut self, i: usize) {
        self.0[i / 64] |= 1u64 << (i % 64);
    }
    fn remove(&mut self, i: usize) {
        self.0[i / 64] &= !(1u64 << (i % 64));
    }
    fn count(self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }
    fn indices(self) -> impl Iterator<Item = usize> {
        self.0
            .into_iter()
            .enumerate()
            .flat_map(|(k, w)| mask_indices(w).map(move |i| 64 * k + i))
    }
    fn union(&mut self, b: Self) {
        for (a, b) in self.0.iter_mut().zip(b.0) {
            *a |= b;
        }
    }
    fn union_count(self, b: Self) -> usize {
        self.0
            .into_iter()
            .zip(b.0)
            .map(|(a, b)| (a | b).count_ones() as usize)
            .sum()
    }
    fn difference_count(self, b: Self) -> usize {
        self.0
            .into_iter()
            .zip(b.0)
            .map(|(a, b)| (a & !b).count_ones() as usize)
            .sum()
    }
}
fn fill_words<const N: usize>(graph: &[Mask<N>], nb: Mask<N>) -> usize {
    let mut remaining = nb;
    let mut fill = 0;
    for i in nb.indices() {
        remaining.remove(i);
        fill += remaining.difference_count(graph[i]);
    }
    fill
}
#[cfg(test)]
fn fill_count(graph: &[u64], nb: u64) -> usize {
    let graph: Vec<_> = graph.iter().map(|&w| Mask([w])).collect();
    fill_words(&graph, Mask([nb]))
}
fn plan(
    fs: &[Factor<R>],
    nodes: &Scope,
    policy: (Option<usize>, bool),
    retained: usize,
    d: Control<'_>,
) -> Result<Option<Plan>, String> {
    if nodes.len() <= 64 {
        plan_words::<1>(fs, nodes, policy, retained, d)
    } else {
        plan_words::<4>(fs, nodes, policy, retained, d)
    }
}
fn plan_words<const N: usize>(
    fs: &[Factor<R>],
    nodes: &Scope,
    policy: (Option<usize>, bool),
    retained: usize,
    d: Control<'_>,
) -> Result<Option<Plan>, String> {
    plan_words_impl::<N, true>(fs, nodes, policy, retained, d)
}
fn plan_words_impl<const N: usize, const MASK_PAIRS: bool>(
    fs: &[Factor<R>],
    nodes: &Scope,
    policy: (Option<usize>, bool),
    retained: usize,
    d: Control<'_>,
) -> Result<Option<Plan>, String> {
    let mut scopes: BTreeMap<usize, Scope> = fs
        .iter()
        .enumerate()
        .map(|(i, f)| (i, f.scope.iter().copied().collect()))
        .collect();
    let vars: Vec<_> = nodes.iter().copied().collect();
    if vars.len() > 64 * N || vars.len() > RESIDUAL_CAP {
        return Err("plan mask cap".into());
    }
    let mut graph = vec![Mask::<N>::empty(); vars.len()];
    let mut active = Mask::<N>::empty();
    for i in 0..vars.len() {
        active.insert(i);
    }
    for s in scopes.values() {
        let mut m = Mask::<N>::empty();
        for v in s {
            m.insert(vars.binary_search(v).map_err(|_| "plan owner")?);
        }
        for i in m.indices() {
            let mut nb = m;
            nb.remove(i);
            graph[i].union(nb);
        }
    }
    let mut live = fs.iter().map(|f| f.values.len()).sum::<usize>();
    let extra = retained + live;
    let mut cost = Cost {
        peak: live + extra,
        ..Cost::default()
    };
    let mut ops = Vec::new();
    let mut next = scopes.len();
    while active.count() != 0 {
        deadline(d)?;
        let i = active
            .indices()
            .min_by_key(|&i| {
                let nb = graph[i];
                let degree = nb.count();
                let fill = if policy.0.is_some() {
                    fill_words(&graph, nb)
                } else {
                    0
                };
                let v = vars[i];
                (
                    policy.0.map_or(degree, |p| fill + p * degree),
                    degree,
                    if policy.1 { usize::MAX - v } else { v },
                )
            })
            .ok_or("plan pivot")?;
        let v = vars[i];
        let neighbors = graph[i];
        let nb: Scope = neighbors.indices().map(|j| vars[j]).collect();
        if nb.len() > WIDTH {
            return Ok(None);
        }
        cost.width = cost.width.max(nb.len());
        active.remove(i);
        graph[i] = Mask::empty();
        let mut bucket: Vec<_> = scopes
            .iter()
            .filter(|(_, s)| s.contains(&v))
            .map(|(&i, s)| (i, s.clone()))
            .collect();
        for (i, _) in &bucket {
            scopes.remove(i);
        }
        // One exact mask per bucket scope; pair ranking is unchanged. The
        // sidecar follows the original survivor order and append-only dst IDs.
        let mut pair_masks: Vec<Mask<N>> = Vec::new();
        if MASK_PAIRS && bucket.len() > 2 {
            for (_, s) in &bucket {
                let mut m = Mask::<N>::empty();
                for u in s {
                    m.insert(vars.binary_search(u).map_err(|_| "pair owner")?);
                }
                pair_masks.push(m);
            }
        }
        while bucket.len() > 2 {
            let mut best = None;
            for i in 0..bucket.len() {
                for j in i + 1..bucket.len() {
                    let n = if MASK_PAIRS {
                        pair_masks[i].union_count(pair_masks[j])
                    } else {
                        bucket[i].1.union(&bucket[j].1).count()
                    };
                    if n < nb.len() && best.is_none_or(|k| (n, i, j) < k) {
                        best = Some((n, i, j));
                    }
                }
            }
            let Some((n, i, j)) = best else {
                break;
            };
            let size = 1usize << n;
            if live + size + extra > LIVE {
                break;
            }
            let (ib, b) = bucket.remove(j);
            let (ia, a) = bucket.remove(i);
            if MASK_PAIRS {
                let b = pair_masks.remove(j);
                let mut a = pair_masks.remove(i);
                a.union(b);
                pair_masks.push(a);
            }
            let u: Scope = a.union(&b).copied().collect();
            cost.work += 2 * size;
            cost.peak = cost.peak.max(live + size + extra);
            cost.joins += 1;
            live = live + size - (1 << a.len()) - (1 << b.len());
            ops.push(Op {
                ids: vec![ia, ib],
                dst: next,
                out: u.iter().copied().collect(),
                pivot: None,
            });
            bucket.push((next, u));
            next += 1;
        }
        let size = 1usize << nb.len();
        cost.work += 2 * size * bucket.len();
        cost.peak = cost.peak.max(live + size + extra);
        if cost.work > WORK || cost.peak > LIVE {
            return Ok(None);
        }
        live = live + size - bucket.iter().map(|(_, s)| 1usize << s.len()).sum::<usize>();
        ops.push(Op {
            ids: bucket.iter().map(|(i, _)| *i).collect(),
            dst: next,
            out: nb.iter().copied().collect(),
            pivot: Some(v),
        });
        scopes.insert(next, nb.clone());
        next += 1;
        for j in neighbors.indices() {
            graph[j].remove(i);
            let mut fill = neighbors;
            fill.remove(j);
            graph[j].union(fill);
        }
    }
    Ok(Some(Plan { ops, cost, extra }))
}
type Selected = (Vec<usize>, Vec<Plan>, Cost);
// A nonempty factor is stable iff every axis has at least one differing pair.
// The equality deliberately includes support (None differs from a zero weight).
#[cfg(test)]
fn no_cut_factor_stable<T: PartialEq>(f: &Factor<T>) -> bool {
    !f.scope.is_empty() && (0..f.scope.len()).all(|j| {
        let bit = 1 << j;
        (0..f.values.len()).filter(|m| m & bit == 0)
            .any(|m| f.values[m] != f.values[m | bit])
    })
}
#[cfg(test)]
fn no_cut_reuse_enabled() -> bool {
    std::env::var("RAWMOCS_PILOT_NO_CUT_REUSE").as_deref() == Ok("1")
}

#[cfg(test)]
thread_local! { static PILOT_SORT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn rank_two_cut(fs: &[Factor<R>], nodes: &Scope) -> Vec<usize> {
    #[cfg(test)]
    PILOT_SORT_CALLS.with(|c| c.set(c.get() + 1));
    let mut high: Vec<_> = nodes.iter().copied().collect();
    high.sort_by_key(|v| {
        let nb: Scope = fs
            .iter()
            .filter(|f| f.scope.contains(v))
            .flat_map(|f| f.scope.iter().copied())
            .filter(|u| u != v)
            .collect();
        (usize::MAX - nb.len(), *v)
    });
    high.truncate(12);
    high
}

fn choose(
    fs: &[Factor<R>],
    nodes: &Scope,
    scalar: &Cell<R>,
    local: &Cost,
    d: Control<'_>,
) -> Result<Selected, String> {
    #[cfg(test)]
    { return choose_with_sort(fs, nodes, scalar, local, d,
        std::env::var("RAWMOCS_PILOT_LAZY_SORT").as_deref() == Ok("1")); }
    #[cfg(not(test))]
    choose_with_sort(fs, nodes, scalar, local, d, false)
}

fn choose_with_sort(
    fs: &[Factor<R>],
    nodes: &Scope,
    scalar: &Cell<R>,
    local: &Cost,
    d: Control<'_>,
    lazy: bool,
) -> Result<Selected, String> {
    #[cfg(test)]
    let borrow_no_cut = if no_cut_reuse_enabled() {
        let mut stable = true;
        for f in fs {
            deadline(d)?;
            if !no_cut_factor_stable(f) {
                stable = false;
                break;
            }
        }
        stable
    } else {
        false
    };
    let retained = fs.iter().map(|f| f.values.len()).sum::<usize>();
    let eager = (!lazy).then(|| rank_two_cut(fs, nodes));
    for n in 0..=2 {
        let candidates: Vec<Vec<usize>> = match n {
            0 => vec![vec![]],
            1 => nodes.iter().map(|&v| vec![v]).collect(),
            _ => {
                deadline(d)?;
                let ranked;
                let high = if let Some(high) = eager.as_ref() {
                    high
                } else {
                    ranked = rank_two_cut(fs, nodes);
                    &ranked
                };
                high.iter()
                    .enumerate()
                    .flat_map(|(i, &v)| high.iter().skip(i + 1).map(move |&u| vec![v, u]))
                    .collect()
            }
        };
        let mut best: Option<Selected> = None;
        for cuts in candidates {
            deadline(d)?;
            let ns: Scope = nodes
                .iter()
                .copied()
                .filter(|v| !cuts.contains(v))
                .collect();
            let mut plans = Vec::new();
            let mut cost = local.clone();
            for m in 0..1usize << cuts.len() {
                #[cfg(test)]
                let f: std::borrow::Cow<'_, [Factor<R>]> = if cuts.is_empty() && borrow_no_cut {
                    std::borrow::Cow::Borrowed(fs)
                } else {
                    std::borrow::Cow::Owned(restrict(fs, scalar, &cuts, m)?.0)
                };
                #[cfg(not(test))]
                let (f, _) = restrict(fs, scalar, &cuts, m)?;
                let mut leaf: Option<Plan> = None;
                for p in [Some(0), Some(4), None] {
                    for reverse in [true, false] {
                        if let Some(x) = plan(&f, &ns, (p, reverse), retained, d)? {
                            if leaf.as_ref().is_none_or(|b| {
                                (x.cost.work, x.cost.peak, x.cost.width)
                                    < (b.cost.work, b.cost.peak, b.cost.width)
                            }) {
                                leaf = Some(x);
                            }
                        }
                    }
                }
                let Some(x) = leaf else {
                    break;
                };
                cost.work += x.cost.work + retained;
                cost.peak = cost.peak.max(x.cost.peak);
                cost.width = cost.width.max(x.cost.width);
                cost.joins += x.cost.joins;
                plans.push(x);
            }
            if plans.len() == 1 << cuts.len()
                && cost.work <= WORK
                && cost.peak <= LIVE
                && best.as_ref().is_none_or(|b| {
                    (cost.work, cost.peak, cost.width, &cuts)
                        < (b.2.work, b.2.peak, b.2.width, &b.0)
                })
            {
                best = Some((cuts, plans, cost));
            }
        }
        if let Some(b) = best {
            return Ok(b);
        }
    }
    Err("no bounded prejoin plan".into())
}
fn mpfr(x: Cell<R>, bits: u32) -> Cell<C> {
    x.map(|(a, b)| C {
        re: Float::with_val(bits, a),
        im: Float::with_val(bits, b),
    })
}
struct Scratch([Float; 4]);
impl Scratch {
    fn new(bits: u32) -> Self {
        Self(std::array::from_fn(|_| Float::new(bits)))
    }
    // Exactly the supported branch (1 * a) * b, including the original
    // canonicalization of zero and the first identity's imaginary sign.
    // All operands and scratch cells have the same MPFR precision.
    fn multiply_pair(&mut self, out: &mut C, a: &C, b: &C) {
        if (a.re == 0 && a.im == 0) || (b.re == 0 && b.im == 0) {
            out.re.assign(0);
            out.im.assign(0);
            return;
        }
        let a_one = a.re == 1 && a.im == 0;
        if b.re == 1 && b.im == 0 {
            if a_one {
                out.re.assign(1);
                out.im.assign(0);
            } else {
                out.re.assign(&a.re);
                out.im.assign(&a.im);
            }
            return;
        }
        if a_one {
            out.re.assign(&b.re);
            out.im.assign(&b.im);
            return;
        }
        let [ac, bd, ad, bc] = &mut self.0;
        ac.assign(&a.re * &b.re);
        bd.assign(&a.im * &b.im);
        ad.assign(&a.re * &b.im);
        bc.assign(&a.im * &b.re);
        out.re.assign(&*ac - &*bd);
        out.im.assign(&*ad + &*bc);
    }

    fn multiply(&mut self, a: &mut C, b: &C) {
        if (a.re == 0 && a.im == 0) || (b.re == 0 && b.im == 0) {
            a.re.assign(0);
            a.im.assign(0);
            return;
        }
        if b.re == 1 && b.im == 0 {
            return;
        }
        if a.re == 1 && a.im == 0 {
            a.re.assign(&b.re);
            a.im.assign(&b.im);
            return;
        }
        let [ac, bd, ad, bc] = &mut self.0;
        ac.assign(&a.re * &b.re);
        bd.assign(&a.im * &b.im);
        ad.assign(&a.re * &b.im);
        bc.assign(&a.im * &b.re);
        a.re.assign(&*ac - &*bd);
        a.im.assign(&*ad + &*bc);
    }
}
fn binary_branch(scratch: &mut Scratch, out: &mut C, a: &Cell<C>, b: &Cell<C>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            scratch.multiply_pair(out, a, b);
            true
        }
        _ => false,
    }
}

// Reuse only dead table entries, at the same precision. Support remains
// Option<C>; a numeric zero must never become an absent entry.
fn recycle_copy(pool: &mut Vec<C>, x: &C) -> C {
    if let Some(mut y) = pool.pop() {
        y.re.assign(&x.re);
        y.im.assign(&x.im);
        y
    } else {
        x.clone()
    }
}
fn cadd(a: Cell<C>, b: Cell<C>) -> Cell<C> {
    match (a, b) {
        (Some(mut a), Some(b)) => {
            a.re += &b.re;
            a.im += &b.im;
            Some(a)
        }
        (a, None) | (None, a) => a,
    }
}
#[cfg(test)]
fn execute(
    fs: Vec<Factor<R>>,
    scalar: Cell<R>,
    p: &Plan,
    bits: u32,
    d: Control<'_>,
) -> Result<Cell<C>, String> {
    execute_diagnostic(fs, scalar, p, bits, d, &mut SolveDiagnostics::legacy())
}

fn execute_diagnostic(
    fs: Vec<Factor<R>>,
    scalar: Cell<R>,
    p: &Plan,
    bits: u32,
    d: Control<'_>,
    diagnostics: &mut SolveDiagnostics,
) -> Result<Cell<C>, String> {
    // Admission candidate: exercise the measured direct kernel by default.
    // Keep an explicit same-binary reference arm until the science gate passes.
    if std::env::var("RAWMOCS_RESEARCH_DIRECT_BINARY").as_deref() != Ok("0") {
        execute_impl_diagnostic::<true>(fs, scalar, p, bits, d, diagnostics)
    } else {
        execute_impl_diagnostic::<false>(fs, scalar, p, bits, d, diagnostics)
    }
}

#[cfg(test)]
fn execute_impl<const BINARY: bool>(
    fs: Vec<Factor<R>>,
    scalar: Cell<R>,
    p: &Plan,
    bits: u32,
    d: Control<'_>,
) -> Result<Cell<C>, String> {
    execute_impl_diagnostic::<BINARY>(fs, scalar, p, bits, d, &mut SolveDiagnostics::legacy())
}

// Narrow E→E prototype: every producer output axis is either a consumer
// output axis or the consumer pivot. This is a bijection, not just a
// shape heuristic. A producer cell is evaluated exactly once.
fn adjacent_ee_slot(a: &Op, b: &Op, min_cells: usize) -> Option<usize> {
    let (Some(x), Some(y)) = (a.pivot, b.pivot) else {
        return None;
    };
    if x == y
        || a.out.len() > WIDTH
        || (1usize << a.out.len()) < min_cells
        || a.out.len() != b.out.len() + 1
        || !a
            .out
            .iter()
            .copied()
            .filter(|&u| u != y)
            .eq(b.out.iter().copied())
    {
        return None;
    }
    let mut hits = b.ids.iter().enumerate().filter(|(_, id)| **id == a.dst);
    let (slot, _) = hits.next()?;
    hits.next().is_none().then_some(slot)
}

struct EeCursor {
    index: usize,
    producer_pivot: usize,
    consumer_pivot: usize,
    flips: Vec<usize>,
}
impl EeCursor {
    fn new(scope: &[usize], out: &[usize], x: usize, y: usize) -> Result<Self, String> {
        let mut cursor = Self {
            index: 0,
            producer_pivot: 0,
            consumer_pivot: 0,
            flips: vec![0; out.len()],
        };
        for (j, &v) in scope.iter().enumerate() {
            let bit = 1 << j;
            if v == x {
                cursor.producer_pivot = bit;
            } else if v == y {
                cursor.consumer_pivot = bit;
            } else {
                cursor.flips[out.binary_search(&v).map_err(|_| "fusion scope")?] = bit;
            }
        }
        for i in 1..out.len() {
            cursor.flips[i] ^= cursor.flips[i - 1];
        }
        Ok(cursor)
    }
    fn at(&self, x: bool, y: bool) -> usize {
        self.index
            | if x { self.producer_pivot } else { 0 }
            | if y { self.consumer_pivot } else { 0 }
    }
}

type EeSlot = (Option<Factor<C>>, EeCursor);
fn ee_branch<const BINARY: bool>(
    bucket: &[EeSlot],
    x: bool,
    y: bool,
    fused: Option<&C>,
    out: &mut C,
    scratch: &mut Scratch,
) -> bool {
    let operands = bucket.iter().map(|(factor, cursor)| match factor {
        Some(f) => f.values[cursor.at(x, y)].as_ref(),
        None => fused,
    });
    if BINARY && bucket.len() == 2 {
        let mut ops = operands;
        if let (Some(a), Some(b)) = (ops.next().flatten(), ops.next().flatten()) {
            scratch.multiply_pair(out, a, b);
            return true;
        }
        return false;
    }
    out.re.assign(1);
    out.im.assign(0);
    for v in operands {
        let Some(v) = v else { return false };
        scratch.multiply(out, v);
    }
    true
}

fn ee_sum<'a>(a: bool, b: bool, left: &'a mut C, right: &'a C) -> Option<&'a C> {
    match (a, b) {
        (true, true) => {
            left.re += &right.re;
            left.im += &right.im;
            Some(left)
        }
        (true, false) => Some(left),
        (false, true) => Some(right),
        _ => None,
    }
}

fn charge_execution(
    cost: &mut Cost,
    op: &Op,
    size: usize,
    live: usize,
    extra: usize,
) -> Result<(), String> {
    cost.peak = cost.peak.max(live + size + extra);
    if op.pivot.is_some() {
        cost.width = cost.width.max(op.out.len());
        cost.work += 2 * size * op.ids.len();
    } else {
        cost.joins += 1;
        cost.work += 2 * size;
    }
    if cost.work > WORK || cost.peak > LIVE || cost.width > WIDTH {
        return Err("execution cap".into());
    }
    Ok(())
}

fn stream_adjacent_ee<const BINARY: bool>(
    a: &Op,
    b: &Op,
    slot: usize,
    tables: &mut BTreeMap<usize, Factor<C>>,
    bits: u32,
    d: Control<'_>,
    recycle: &mut Vec<C>,
    recycle_cap: usize,
) -> Result<(Factor<C>, usize, usize), String> {
    let (x, y) = (a.pivot.unwrap(), b.pivot.unwrap());
    let mut producer = a
        .ids
        .iter()
        .map(|id| {
            let f = tables.remove(id).ok_or("execution owner")?;
            let cursor = EeCursor::new(&f.scope, &b.out, x, y)?;
            Ok((Some(f), cursor))
        })
        .collect::<Result<Vec<EeSlot>, String>>()?;
    let mut consumer = b
        .ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            if i == slot {
                return Ok((None, EeCursor::new(&[], &b.out, x, y)?));
            }
            let f = tables.remove(id).ok_or("execution owner")?;
            let cursor = EeCursor::new(&f.scope, &b.out, x, y)?;
            Ok((Some(f), cursor))
        })
        .collect::<Result<Vec<EeSlot>, String>>()?;
    let consumed = |slots: &[EeSlot]| {
        slots
            .iter()
            .filter_map(|(f, _)| f.as_ref())
            .map(|f| f.values.len())
            .sum::<usize>()
    };
    let (ca, cb) = (consumed(&producer), consumed(&consumer));
    let mut scratch = Scratch::new(bits);
    let (mut l, mut r, mut u, mut v) = (C::one(bits), C::one(bits), C::one(bits), C::one(bits));
    let size = 1usize << b.out.len();
    let mut values = Vec::with_capacity(size);
    for m in 0..size {
        // Two producer and one consumer cells per iteration; poll at least as
        // often in logical cell count as the unfused executor.
        if m % 1024 == 0 {
            deadline(d)?;
        }
        let mut branch = |positive, out: &mut C| {
            let i = ee_branch::<BINARY>(&producer, false, positive, None, &mut l, &mut scratch);
            let j = ee_branch::<BINARY>(&producer, true, positive, None, &mut r, &mut scratch);
            let cell = ee_sum(i, j, &mut l, &r);
            ee_branch::<BINARY>(&consumer, false, positive, cell, out, &mut scratch)
        };
        let lo = branch(false, &mut u);
        let hi = branch(true, &mut v);
        values.push(ee_sum(lo, hi, &mut u, &v).map(|c| recycle_copy(recycle, c)));
        if m + 1 < size {
            let bit = (m + 1).trailing_zeros() as usize;
            for (_, cursor) in producer.iter_mut().chain(consumer.iter_mut()) {
                cursor.index ^= cursor.flips[bit];
            }
        }
    }
    for f in producer.into_iter().chain(consumer).filter_map(|(f, _)| f) {
        if recycle.len() == recycle_cap {
            break;
        }
        recycle.extend(
            f.values
                .into_iter()
                .flatten()
                .take(recycle_cap - recycle.len()),
        );
    }
    Ok((
        Factor {
            scope: b.out.clone(),
            values,
        },
        ca,
        cb,
    ))
}

fn execute_impl_diagnostic<const BINARY: bool>(
    fs: Vec<Factor<R>>,
    scalar: Cell<R>,
    p: &Plan,
    bits: u32,
    d: Control<'_>,
    diagnostics: &mut SolveDiagnostics,
) -> Result<Cell<C>, String> {
    let fusion = (!cfg!(feature = "m1-last-use-reuse")
        && std::env::var_os("RAWMOCS_RESEARCH_EE_FUSION").is_some())
    .then_some(131_072);
    execute_impl_fusion::<BINARY>(fs, scalar, p, bits, d, diagnostics, fusion)
}

// Scope-only optimistic leaf peak. This does not promise allocator/RSS
// savings, and capacity checks still run on each real donor in the executor.
// Separate leaves are minimized independently; the maximum per-leaf ideal
// peak is globally achievable in the logical model, but the union need not
// be globally inclusion-minimal when a smaller leaf is not limiting.
fn compact_leaf_ideal_peak(
    fs: &[Factor<R>], plan: &Plan, d: Control<'_>,
) -> Result<usize, String> {
    let mut tables: BTreeMap<usize, (&[usize], usize)> = fs.iter().enumerate()
        .map(|(i, f)| (i, (f.scope.as_slice(), f.values.len()))).collect();
    let mut live = tables.values().map(|x| x.1).sum::<usize>();
    let mut base = live + plan.extra;
    let mut ideal = base;
    for op in &plan.ops {
        deadline(d)?;
        let mut consumed = 0usize;
        let size = 1usize << op.out.len();
        let mut eligible = false;
        for id in &op.ids {
            let (scope, len) = tables.remove(id).ok_or("compact peak owner")?;
            consumed += len;
            if op.ids.len() == 2 && size >= 65_536 {
                if let Some(pivot) = op.pivot {
                    eligible |= len == 2 * size && scope.len() == op.out.len() + 1
                        && scope.contains(&pivot)
                        && scope.iter().copied().filter(|v| *v != pivot)
                             .eq(op.out.iter().copied());
                }
            }
        }
        let normal = live + size + plan.extra;
        base = base.max(normal);
        ideal = ideal.max(if eligible { live + plan.extra } else { normal });
        live = live + size - consumed;
        tables.insert(op.dst, (op.out.as_slice(), size));
    }
    if base != plan.cost.peak {
        return Err("compact peak plan drift".into());
    }
    Ok(ideal)
}

fn execute_impl_fusion<const BINARY: bool>(
    fs: Vec<Factor<R>>,
    scalar: Cell<R>,
    p: &Plan,
    bits: u32,
    d: Control<'_>,
    diagnostics: &mut SolveDiagnostics,
    fusion_min_cells: Option<usize>,
) -> Result<Cell<C>, String> {
    // Independent research arm: never combine with streaming fusion or
    // M1/M2, and preserve the original logical cap/ordering contracts.
    let compact_mode = std::env::var("RAWMOCS_RESEARCH_PIVOT_COMPACT");
    let compact_enabled = fusion_min_cells.is_none()
        && !cfg!(feature = "m1-last-use-reuse")
        && !cfg!(feature = "m2-buffer-reuse")
        && matches!(compact_mode.as_deref(), Ok("1") | Ok("peak"));
    let compact_ideal_peak = if BINARY && compact_enabled
        && compact_mode.as_deref() == Ok("peak")
    {
        let started = Instant::now();
        let ideal = compact_leaf_ideal_peak(&fs, p, d)?;
        eprintln!("RESEARCH_COMPACT_PEAK base={} ideal={} screen_ns={}",p.cost.peak,ideal,started.elapsed().as_nanos());
        Some(ideal)
    } else {
        None
    };
    if std::env::var_os("RAWMOCS_AUDIT_ADJACENT_MATERIALIZATION").is_some() {
        audit_adjacent_materialization(p);
    }
    let mut tables: BTreeMap<usize, Factor<C>> = fs
        .into_iter()
        .enumerate()
        .map(|(i, f)| {
            (
                i,
                Factor {
                    scope: f.scope,
                    values: f.values.into_iter().map(|x| mpfr(x, bits)).collect(),
                },
            )
        })
        .collect();
    let mut live = tables.values().map(|f| f.values.len()).sum::<usize>();
    let mut cost = Cost {
        peak: live + p.extra,
        ..Cost::default()
    };
    let mut scratch = Scratch::new(bits);
    // Bound additional retained cells by unused certified peak headroom.
    // The original replay cost remains unchanged; the pool is extra storage.
    let recycle_cap = 32_768.min(LIVE.saturating_sub(p.cost.peak));
    let mut recycle = Vec::new();
    let mut binary_ops = 0usize;
    let mut binary_visits = 0usize;
    let mut binary_join_visits = 0usize;
    let (mut left, mut right) = (C::one(bits), C::one(bits));
    let mut ops = p.ops.iter().peekable();
    while let Some(op) = ops.next() {
        deadline(d)?;
        let size = 1usize << op.out.len();
        if let (Some(min), Some(&next)) = (fusion_min_cells, ops.peek()) {
            // Keep the original logical work/width/peak contract even when a
            // table is avoided; do not admit work the old executor rejected.
            let next_size = 1usize << next.out.len();
            if live + next_size + p.extra + 2 <= p.cost.peak {
                if let Some(slot) = adjacent_ee_slot(op, next, min) {
                    charge_execution(&mut cost, op, size, live, p.extra)?;
                    let ca = op
                        .ids
                        .iter()
                        .map(|id| {
                            tables
                                .get(id)
                                .map(|f| f.values.len())
                                .ok_or("execution owner")
                        })
                        .sum::<Result<usize, _>>()?;
                    charge_execution(&mut cost, next, next_size, live + size - ca, p.extra)?;
                    let (out, consumed_a, consumed_b) = stream_adjacent_ee::<BINARY>(
                        op,
                        next,
                        slot,
                        &mut tables,
                        bits,
                        d,
                        &mut recycle,
                        recycle_cap,
                    )?;
                    debug_assert_eq!(ca, consumed_a);
                    if BINARY {
                        for (step, cells) in [(op, size), (next, next_size)] {
                            if step.ids.len() == 2 {
                                binary_ops += 1;
                                binary_visits += 2 * cells;
                            }
                        }
                    }
                    live = live + next_size - consumed_a - consumed_b;
                    tables.insert(next.dst, out);
                    ops.next();
                    if diagnostics.legacy_stderr {
                        eprintln!("PREJOIN_EE_FUSION avoided_slots={size} producer_evaluations={size} consumer_cells={next_size}");
                    }
                    continue;
                }
            }
        }
        #[allow(unused_mut)]
        let mut bucket: Vec<_> = op
            .ids
            .iter()
            .map(|i| tables.remove(i).ok_or("execution owner"))
            .collect::<Result<_, _>>()?;
        charge_execution(&mut cost, op, size, live, p.extra)?;
        let mut indices = vec![0; bucket.len()];
        let mut pivots = vec![0usize; bucket.len()];
        let mut flips = Vec::new();
        for (i, f) in bucket.iter().enumerate() {
            let mut b = vec![0usize; op.out.len()];
            for (j, &u) in f.scope.iter().enumerate() {
                if Some(u) == op.pivot {
                    pivots[i] = 1 << j;
                } else {
                    b[op.out.binary_search(&u).map_err(|_| "execution scope")?] = 1 << j;
                }
            }
            for j in 1..b.len() {
                b[j] ^= b[j - 1];
            }
            flips.push(b);
        }
        // A factor covering every output variable has a unique input cell
        // (or two cells for its pivot) for each output assignment. Only after
        // both branches have been evaluated may these cells be moved.
        #[cfg(feature = "m1-last-use-reuse")]
        let donor = {
            #[cfg(feature = "m1-peak-reuse")]
            let enabled = diagnostics.oneshot_cli_peak_reuse
                && m1_peak_allowed(p.cost.peak, live, size, p.extra);
            #[cfg(not(feature = "m1-peak-reuse"))]
            let enabled = true;
            if enabled {
                bucket.iter().position(|f| {
                    f.scope
                        .iter()
                        .copied()
                        .filter(|&v| Some(v) != op.pivot)
                        .eq(op.out.iter().copied())
                })
            } else {
                None
            }
        };
        // Exact-size pivot-independent donor: its index equals the output
        // index. Both branch reads finish before that slot is overwritten.
        // No retained excess capacity, no shrink or extra table allocation.
        #[cfg(feature = "m2-buffer-reuse")]
        let buffer_donor = donor.filter(|&i| {
            pivots[i] == 0 && bucket[i].values.len() == size && bucket[i].values.capacity() == size
        });
        let direct = BINARY && bucket.len() == 2;
        // Sorted full donor, arbitrary eliminated bit, exact capacity.
        // In ascending m, both original reads for n>m have indices >m.
        let compact_donor = if compact_enabled && direct
            && compact_ideal_peak.is_none_or(|ideal| live + size + p.extra > ideal)
            && size >= 65_536 && op.pivot.is_some()
        {
            bucket.iter().enumerate().position(|(i, f)| {
                pivots[i].is_power_of_two() && pivots[i] <= size
                    && f.scope.len() == op.out.len() + 1
                    && f.scope.iter().copied().filter(|v| Some(*v) != op.pivot)
                        .eq(op.out.iter().copied())
                    && f.values.len() == 2 * size
                    && f.values.capacity() == 2 * size
            })
        } else {
            None
        };
        if direct {
            binary_ops += 1;
            binary_visits += size * if op.pivot.is_some() { 2 } else { 1 };
            if op.pivot.is_none() {
                binary_join_visits += size;
            }
        }
        #[cfg(not(feature = "m2-buffer-reuse"))]
        let mut values = if compact_donor.is_some() { Vec::new() } else { Vec::with_capacity(size) };
        #[cfg(feature = "m2-buffer-reuse")]
        let mut values = if buffer_donor.is_some() {
            Vec::new()
        } else {
            Vec::with_capacity(size)
        };
        for m in 0..size {
            if m % 4096 == 0 {
                deadline(d)?;
            }
            // Validate before either input read, including absent output.
            if let Some(i) = compact_donor {
                let pivot = pivots[i];
                let low_mask = pivot - 1;
                let mapped = (m & low_mask) | ((m & !low_mask) << 1);
                if indices[i] != mapped || mapped < m || (mapped | pivot) >= 2 * size {
                    return Err("pivot compact index invariant".into());
                }
            }
            let mut branch = |positive: bool, x: &mut C| {
                if direct {
                    let a = &bucket[0].values[indices[0] | if positive { pivots[0] } else { 0 }];
                    let b = &bucket[1].values[indices[1] | if positive { pivots[1] } else { 0 }];
                    return binary_branch(&mut scratch, x, a, b);
                }
                x.re.assign(1);
                x.im.assign(0);
                for (i, f) in bucket.iter().enumerate() {
                    let Some(y) = &f.values[indices[i] | if positive { pivots[i] } else { 0 }]
                    else {
                        return false;
                    };
                    scratch.multiply(x, y);
                }
                true
            };
            let a = branch(false, &mut left);
            let b = op.pivot.is_some() && branch(true, &mut right);
            let result = match (a, b) {
                (true, true) => {
                    left.re += &right.re;
                    left.im += &right.im;
                    Some(&left)
                }
                (true, false) => Some(&left),
                (false, true) => Some(&right),
                _ => None,
            };
            let cell = result.map(|x| {
                if let Some(i) = compact_donor {
                    // Both reads finished; the lower source is dead.
                    if let Some(mut owned) = bucket[i].values[indices[i]].take() {
                        owned.re.assign(&x.re);
                        owned.im.assign(&x.im);
                        return owned;
                    }
                }
                #[cfg(feature = "m1-last-use-reuse")]
                if recycle.is_empty() {
                    if let Some(i) = donor {
                        let j = indices[i];
                        // Both branch reads are finished. No later output
                        // assignment can read either of these donor cells.
                        let cells = &mut bucket[i].values;
                        let owned = cells[j].take().or_else(|| {
                            if pivots[i] != 0 {
                                cells[j | pivots[i]].take()
                            } else {
                                None
                            }
                        });
                        if let Some(mut y) = owned {
                            y.re.assign(&x.re);
                            y.im.assign(&x.im);
                            return y;
                        }
                    }
                }
                recycle_copy(&mut recycle, x)
            });
            #[cfg(feature = "m2-buffer-reuse")]
            if let Some(i) = buffer_donor {
                debug_assert_eq!(indices[i], m);
                // The old slot is dead even when the new result is absent.
                // Drop it rather than adding another retained pool entry.
                bucket[i].values[m] = cell;
            } else {
                values.push(cell);
            }
            #[cfg(not(feature = "m2-buffer-reuse"))]
            if let Some(i) = compact_donor {
                bucket[i].values[m] = cell;
            } else {
                values.push(cell);
            }
            if m + 1 < size {
                let bit = (m + 1).trailing_zeros() as usize;
                for (i, x) in indices.iter_mut().enumerate() {
                    *x ^= flips[i][bit];
                }
            }
        }
        live = live + size - bucket.iter().map(|f| f.values.len()).sum::<usize>();
        if let Some(i) = compact_donor {
            values = std::mem::take(&mut bucket[i].values);
            values.truncate(size);
            values.shrink_to_fit();
            eprintln!("RESEARCH_PIVOT_COMPACT cells={size} capacity={} donor={i} pivot_bit={}",values.capacity(),pivots[i].trailing_zeros());
        }
        #[cfg(feature = "m2-buffer-reuse")]
        if let Some(i) = buffer_donor {
            values = std::mem::take(&mut bucket[i].values);
            debug_assert_eq!(values.len(), size);
            debug_assert_eq!(values.capacity(), size);
            if diagnostics.legacy_stderr {
                eprintln!("M2_BUFFER_REUSE cells={size}");
            }
        }
        // No references to consumed factors survive the operation.
        // Do not scan an entire dead table once the bounded pool is full.
        for f in bucket {
            if recycle.len() == recycle_cap {
                break;
            }
            for x in f.values.into_iter().flatten() {
                recycle.push(x);
                if recycle.len() == recycle_cap {
                    break;
                }
            }
        }
        tables.insert(
            op.dst,
            Factor {
                scope: op.out.clone(),
                values,
            },
        );
    }
    if cost != p.cost {
        return Err("plan replay drift".into());
    }
    if BINARY {
        let stats = diagnostics.binary.get_or_insert_with(Default::default);
        stats.leaves += 1;
        stats.ops += binary_ops;
        stats.visits += binary_visits;
        stats.join_visits += binary_join_visits;
        if diagnostics.legacy_stderr {
            eprintln!(
                "PREJOIN_RESEARCH_BINARY ops={binary_ops} visits={binary_visits} join_visits={binary_join_visits}"
            );
        }
    }
    let mut out = mpfr(scalar, bits);
    for f in tables.into_values() {
        if !f.scope.is_empty() || f.values.len() != 1 {
            return Err("uneliminated".into());
        }
        out = match (out, f.values.into_iter().next().unwrap()) {
            (Some(mut a), Some(b)) => {
                scratch.multiply(&mut a, &b);
                Some(a)
            }
            _ => None,
        };
    }
    Ok(out)
}
#[cfg(test)]
pub(crate) fn solve(p: &Problem, raw: &str, bits: u32) -> Result<Outcome, String> {
    solve_diagnostic(
        p,
        raw,
        bits,
        (Instant::now() + Duration::from_secs(45)).into(),
        false,
        &mut SolveDiagnostics::legacy(),
    )
}

pub(crate) fn solve_diagnostic(
    p: &Problem,
    raw: &str,
    bits: u32,
    d: Control<'_>,
    frontier: bool,
    diagnostics: &mut SolveDiagnostics,
) -> Result<Outcome, String> {
    solve_ingress(p, PilotWeights::Text(raw), bits, d, frontier, diagnostics)
}

fn solve_ingress(
    p: &Problem, raw: PilotWeights<'_>, bits: u32, d: Control<'_>,
    frontier: bool, diagnostics: &mut SolveDiagnostics,
) -> Result<Outcome, String> {
    let start = Instant::now();
    let planning_budget =
        (d.deadline.saturating_duration_since(start) * 2 / 3).min(Duration::from_secs(30));
    let pd = d.with_deadline(start + planning_budget);
    let planning_error = |e: String| {
        if e == "prejoin deadline" && Instant::now() < d.deadline {
            "prejoin planning budget".into()
        } else {
            e
        }
    };
    let (fs, nodes, scalar, local) = local_frontier_diagnostic::<false, true>(
        p,
        raw,
        pd,
        LocalPolicy {
            incremental: true,
            widen: true,
            step_cap: None,
            stop_at_bit_cap: frontier,
        },
        diagnostics,
    )
    .map_err(planning_error)?;
    let local_ns = start.elapsed().as_nanos();
    let phase = Instant::now();
    let (cuts, plans, cost) = choose(&fs, &nodes, &scalar, &local, pd).map_err(planning_error)?;
    let choose_ns = phase.elapsed().as_nanos();
    let plan_ns = start.elapsed().as_nanos();
    let mut out = None;
    let mut restrict_ns = 0;
    let mut execute_ns = 0;
    for (m, plan) in plans.iter().enumerate() {
        let phase = Instant::now();
        let (f, s) = restrict(&fs, &scalar, &cuts, m)?;
        restrict_ns += phase.elapsed().as_nanos();
        let phase = Instant::now();
        out = cadd(out, execute_diagnostic(f, s, plan, bits, d, diagnostics)?);
        execute_ns += phase.elapsed().as_nanos();
    }
    diagnostics.prejoin = Some(PrejoinStats {
        residual: nodes.len(),
        cuts: cuts.len(),
        leaves: plans.len(),
        width: cost.width,
        work: cost.work,
        peak: cost.peak,
        joins: cost.joins,
        plan_ns,
        local_ns,
        choose_ns,
        restrict_ns,
        execute_ns,
    });
    if diagnostics.legacy_stderr {
        eprintln!("PREJOIN_PHASE_NS local={local_ns} choose={choose_ns} restrict={restrict_ns} execute={execute_ns}");
        eprintln!("PREJOIN_COMPLETE residual={} cuts={} leaves={} width={} work={} peak={} joins={} plan_ns={}",nodes.len(),cuts.len(),plans.len(),cost.width,cost.work,cost.peak,cost.joins,plan_ns);
    }
    match out {
        None => Ok(Outcome::unsat(bits)),
        Some(count) if count.re.is_finite() && count.im.is_finite() => {
            Ok(Outcome { sat: true, count })
        }
        _ => Err("nonfinite prejoin".into()),
    }
}
#[cfg(test)]
const PAIR_PROBE_CAP: usize = 512;
#[cfg(test)]
fn pair_scan(raw: &str, use_mask: bool) -> Result<String, String> {
    let mut lines = raw.lines();
    let head: Vec<_> = lines
        .next()
        .ok_or("pair header")?
        .split_whitespace()
        .collect();
    if head.len() != 5 || head[0] != "PAIR_SNAPSHOT_V1" {
        return Err("pair header".into());
    }
    let nums = head[1..]
        .iter()
        .map(|s| s.parse::<usize>().map_err(|_| "pair integer"))
        .collect::<Result<Vec<_>, _>>()?;
    let (pivot, width, full, count) = (nums[0], nums[1], nums[2], nums[3]);
    if width > WIDTH || count < 3 || count != full.min(PAIR_PROBE_CAP) {
        return Err("pair snapshot cap".into());
    }
    let scopes: Vec<Scope> = lines
        .map(|l| {
            l.split_whitespace()
                .map(|s| s.parse::<usize>().map_err(|_| "pair scope integer"))
                .collect::<Result<Scope, _>>()
        })
        .collect::<Result<_, _>>()?;
    if scopes.len() != count
        || scopes
            .iter()
            .any(|s| s.len() > WIDTH + 1 || !s.contains(&pivot))
    {
        return Err("pair scope drift".into());
    }
    let vars: Vec<_> = scopes
        .iter()
        .flatten()
        .copied()
        .collect::<Scope>()
        .into_iter()
        .collect();
    if vars.len() > 64 {
        return Err("pair probe single-word cap".into());
    }
    let mut masks = Vec::new();
    if use_mask {
        for s in &scopes {
            let mut m = Mask::<1>::empty();
            for v in s {
                m.insert(vars.binary_search(v).map_err(|_| "pair mask index")?);
            }
            masks.push(m);
        }
    }
    let mut best = None;
    let mut sum = 0usize;
    for i in 0..count {
        for j in i + 1..count {
            let n = if use_mask {
                masks[i].union_count(masks[j])
            } else {
                scopes[i].union(&scopes[j]).count()
            };
            sum += n;
            if n < width && best.is_none_or(|k| (n, i, j) < k) {
                best = Some((n, i, j));
            }
        }
    }
    Ok(format!("PAIR_SCAN_V1 pivot={pivot} width={width} full={full} sampled={count} pairs={} cardinality_sum={sum} best={best:?}",count*(count-1)/2))
}
#[cfg(test)]
mod tests {
    #[cfg(feature = "isolated-and-research")]
    #[test]
    fn isolated_weighted_and_retains_both_signed_weights_and_refuses_extra_consumers() {
        let verify = |body: &str, n: usize, cert: bool, initial: usize| {
            let raw = format!("p cnf {n} {}\nc t wmc\n{body}", body.lines().count());
            let p = parse_emitted(&raw, 100).unwrap();
            let scopes: Vec<Vec<usize>> = p
                .clauses
                .iter()
                .map(|c| {
                    c.iter()
                        .map(|v| v.unsigned_abs() as usize)
                        .collect::<Scope>()
                        .into_iter()
                        .collect()
                })
                .collect();
            let mut weights = vec![[one(), one()]; n];
            weights[2] = [
                (Rational::from(2), Rational::from(3)),
                (Rational::from(-7), Rational::from(5)),
            ];
            let IsolatedAndFactors {
                used,
                gone,
                factors: fs,
                work,
            } = isolated_and_factors(
                &p,
                &weights,
                &scopes,
                initial,
                (Instant::now() + Duration::from_secs(1)).into(),
            )
            .unwrap();
            if cert {
                assert!(used.iter().all(|x| *x));
                assert_eq!(
                    gone.iter()
                        .enumerate()
                        .filter_map(|(i, &b)| b.then_some(i))
                        .collect::<Vec<_>>(),
                    [3]
                );
                assert_eq!(work, 4);
                assert_eq!(fs.len(), 1);
                assert_eq!(fs[0].scope, [1, 2]);
                assert_eq!(
                    fs[0].values,
                    vec![
                        Some(weights[2][0].clone()),
                        Some(weights[2][0].clone()),
                        Some(weights[2][1].clone()),
                        Some(weights[2][0].clone())
                    ]
                );
            } else {
                assert!(
                    fs.is_empty() && work == 0 && !used.contains(&true) && !gone.contains(&true)
                );
            }
        };
        verify("2 -3 0\n-2 1 3 0\n-3 -1 0\n", 3, true, 16);
        verify("2 -3 0\n-2 1 3 0\n-3 -1 0\n3 4 0\n", 4, false, 20);
        verify("2 -3 0\n-2 1 3 0\n-3 -1 0\n", 3, false, LIVE - 3);
        verify("2 -3 0\n-2 1 3 0\n", 3, false, 16);
    }

    use super::*;

    // Diagnostic only: re-run the exact local prefix with a bounded step cap.
    // A failed contraction is never reused. Earlier successful prefixes keep
    // all remaining factors, including weights, before MPFR execution.
    #[test]
    #[ignore = "source-locked frontier scout; no production policy changes"]
    fn original_exact_frontier_scout() {
        let raw = std::fs::read_to_string(std::env::var("RAWMOCS_TEST_ORIGINAL").unwrap()).unwrap();
        let bits = 432;
        let p = parse_emitted(&raw, bits).unwrap();
        let d = Control::from(Instant::now() + Duration::from_secs(30));
        let start = Instant::now();
        let original = local(&p, &raw, d);
        match original {
            Ok((fs, nodes, scalar, local_cost)) => {
                println!(
                    "FRONTIER_LOCAL_COMPLETE remaining={} factors={} work={} peak={} width={}",
                    nodes.len(),
                    fs.len(),
                    local_cost.work,
                    local_cost.peak,
                    local_cost.width
                );
                match choose(&fs, &nodes, &scalar, &local_cost, d) {
                    Ok((cuts, plans, cost)) => println!(
                        "FRONTIER_ORIGINAL_PLAN cuts={} leaves={} width={} work={} peak={}",
                        cuts.len(),
                        plans.len(),
                        cost.width,
                        cost.work,
                        cost.peak
                    ),
                    Err(reason) => println!("FRONTIER_ORIGINAL_REJECT reason={reason}"),
                }
                return;
            }
            Err(reason) if reason == "exact local bit cap" => {
                println!("FRONTIER_ORIGINAL_REJECT reason={reason}");
            }
            Err(reason) => {
                println!("FRONTIER_ORIGINAL_REJECT reason={reason}");
                return;
            }
        }
        let mut lo = 0usize;
        let mut hi = p.n;
        let initial =
            local_frontier_probe::<false, true>(&p, &raw, d, true, true, Some(0)).unwrap();
        assert_eq!(initial.1.len(), p.n);
        // Success is monotone for deterministic capped prefixes until the
        // first failed exact multiplication/addition. Keep a known-good cap.
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            match local_frontier_probe::<false, true>(&p, &raw, d, true, true, Some(mid)) {
                Ok(_) => lo = mid,
                Err(reason) if reason == "exact local bit cap" => hi = mid,
                Err(reason) => {
                    println!("FRONTIER_SEARCH_STOP reason={reason}");
                    return;
                }
            }
        }
        println!(
            "FRONTIER_BOUND last_safe={lo} first_rejected={hi} search_ns={}",
            start.elapsed().as_nanos()
        );
        assert!(
            matches!(local_frontier_probe::<false,true>(&p,&raw,d,true,true,Some(hi)),Err(ref e) if e=="exact local bit cap")
        );
        let (fs, nodes, scalar, local_cost) =
            local_frontier_probe::<false, true>(&p, &raw, d, true, true, Some(lo)).unwrap();
        assert_eq!(nodes.len(), p.n - lo);
        let max_bits = fs
            .iter()
            .flat_map(|f| f.values.iter())
            .chain(std::iter::once(&scalar))
            .filter_map(|x| x.as_ref())
            .flat_map(|(a, b)| [a, b])
            .map(|x| {
                x.numer()
                    .significant_bits()
                    .max(x.denom().significant_bits())
            })
            .max()
            .unwrap_or(0);
        assert!(max_bits <= EXACT_BITS);
        let tx = local_frontier_policy::<false, true>(&p, &raw, d, true, true, None, true).unwrap();
        assert_eq!(tx.0, fs);
        assert_eq!(tx.1, nodes);
        assert_eq!(tx.2, scalar);
        assert_eq!(tx.3, local_cost);
        println!("FRONTIER_TRANSACTION_EXACT_MATCH");
        println!(
            "FRONTIER_SAFE remaining={} factors={} work={} peak={} width={} exact_bits={max_bits}",
            nodes.len(),
            fs.len(),
            local_cost.work,
            local_cost.peak,
            local_cost.width
        );
        if nodes.len() > RESIDUAL_CAP {
            println!("FRONTIER_PLAN_REJECT reason=residual variable cap");
            return;
        }
        let (cuts, plans, cost) = match choose(&fs, &nodes, &scalar, &local_cost, d) {
            Ok(x) => x,
            Err(reason) => {
                println!("FRONTIER_PLAN_REJECT reason={reason}");
                return;
            }
        };
        println!(
            "FRONTIER_PLAN cuts={} leaves={} width={} work={} peak={}",
            cuts.len(),
            plans.len(),
            cost.width,
            cost.work,
            cost.peak
        );
        let mut out = None;
        for (m, plan) in plans.iter().enumerate() {
            let (f, s) = match restrict(&fs, &scalar, &cuts, m) {
                Ok(x) => x,
                Err(reason) => {
                    println!("FRONTIER_EXEC_REJECT reason={reason}");
                    return;
                }
            };
            let value = match execute(f, s, plan, bits, d) {
                Ok(x) => x,
                Err(reason) => {
                    println!("FRONTIER_EXEC_REJECT reason={reason}");
                    return;
                }
            };
            out = cadd(out, value);
        }
        let (sat, count) = match out {
            Some(count) => (true, count),
            None => (false, Outcome::unsat(bits).count),
        };
        assert!(count.re.is_finite() && count.im.is_finite());
        println!(
            "FRONTIER_RESULT sat={} real={} imag={} diagnostic_ns={}",
            sat,
            count.re.to_string_radix(10, Some(134)),
            count.im.to_string_radix(10, Some(134)),
            start.elapsed().as_nanos()
        );
    }
    #[test]
    fn direct_binary_matches_ordered_products_and_support() {
        for bits in [100, 200, 333, 432] {
            let mut values = vec![None];
            for (r, i) in [
                (0.0, 0.0),
                (-0.0, 0.0),
                (0.0, -0.0),
                (-0.0, -0.0),
                (1.0, 0.0),
                (1.0, -0.0),
                (-1.0, -0.0),
                (0.0, 1.0),
                (-0.0, -1.0),
                (-0.125, 0.375),
                (0.5, -0.25),
            ] {
                values.push(Some(C {
                    re: Float::with_val(bits, r),
                    im: Float::with_val(bits, i),
                }));
            }
            values.push(Some(C {
                re: Float::with_val(
                    bits,
                    decimal("0.123456789012345678901234567890123456789").unwrap(),
                ),
                im: Float::with_val(bits, decimal("-1e-80").unwrap()),
            }));
            let mut scratch = Scratch::new(bits);
            let mut out = C::one(bits);
            for a in &values {
                for b in &values {
                    let present = binary_branch(&mut scratch, &mut out, a, b);
                    match (a, b) {
                        (Some(a), Some(b)) => {
                            assert!(present);
                            let mut expected = C::one(bits);
                            scratch.multiply(&mut expected, a);
                            scratch.multiply(&mut expected, b);
                            assert_eq!(out.re, expected.re);
                            assert_eq!(out.im, expected.im);
                            assert_eq!(out.re.is_sign_negative(), expected.re.is_sign_negative());
                            assert_eq!(out.im.is_sign_negative(), expected.im.is_sign_negative());
                            assert_eq!(out.re.prec(), bits);
                            assert_eq!(out.im.prec(), bits);
                        }
                        _ => assert!(!present),
                    }
                }
            }
        }
    }

    #[test]
    fn direct_binary_replays_join_and_elimination() {
        let z = (Rational::from(0), Rational::from(0));
        let c = (decimal("-0.125").unwrap(), decimal("0.375").unwrap());
        let fs = vec![
            Factor {
                scope: vec![1, 2],
                values: vec![None, Some(c.clone()), Some(z), Some(one())],
            },
            Factor {
                scope: vec![1, 2],
                values: vec![Some(one()), Some(one()), Some(c.clone()), Some(c)],
            },
        ];
        for join in [false, true] {
            let mut ops = vec![Op {
                ids: vec![0, 1],
                dst: 2,
                out: if join { vec![1, 2] } else { vec![2] },
                pivot: if join { None } else { Some(1) },
            }];
            if join {
                ops.push(Op {
                    ids: vec![2],
                    dst: 3,
                    out: vec![2],
                    pivot: Some(1),
                });
            }
            ops.push(Op {
                ids: vec![if join { 3 } else { 2 }],
                dst: if join { 4 } else { 3 },
                out: vec![],
                pivot: Some(2),
            });
            let plan = Plan {
                ops,
                cost: Cost {
                    width: 1,
                    work: if join { 14 } else { 10 },
                    peak: if join { 12 } else { 10 },
                    joins: usize::from(join),
                },
                extra: 0,
            };
            for bits in [100, 200, 333, 432] {
                let d = Control::from(Instant::now() + Duration::from_secs(5));
                let off = execute_impl::<false>(fs.clone(), Some(one()), &plan, bits, d)
                    .unwrap()
                    .unwrap();
                let on = execute_impl::<true>(fs.clone(), Some(one()), &plan, bits, d)
                    .unwrap()
                    .unwrap();
                assert_eq!(off.re, on.re);
                assert_eq!(off.im, on.im);
                assert_eq!(on.re, Float::with_val(bits, -0.25));
                assert_eq!(on.im, Float::with_val(bits, 0.75));
                assert_eq!(off.re.is_sign_negative(), on.re.is_sign_negative());
                assert_eq!(off.im.is_sign_negative(), on.im.is_sign_negative());

                // Reuse these same signed factors and their analytic count.
                // Explicitly partition the support into two/four disjoint
                // leaves, then execute and sum with the production routines.
                // This is executor coverage, not an auto-planner selection.
                for cuts in [vec![1], vec![1, 2]] {
                    let remaining: Scope = (1..=2).filter(|v| !cuts.contains(v)).collect();
                    let mut total = None;
                    for m in 0..(1usize << cuts.len()) {
                        let (leaf, scalar) = restrict(&fs, &Some(one()), &cuts, m).unwrap();
                        let leaf_plan = super::plan(&leaf, &remaining, (Some(0), false), 0, d)
                            .unwrap()
                            .unwrap();
                        total = cadd(
                            total,
                            execute_diagnostic(
                                leaf,
                                scalar,
                                &leaf_plan,
                                bits,
                                d,
                                &mut SolveDiagnostics::default(),
                            )
                            .unwrap(),
                        );
                    }
                    let count = total.unwrap();
                    assert_eq!(count.re, Float::with_val(bits, -0.25));
                    assert_eq!(count.im, Float::with_val(bits, 0.75));
                }
            }
        }
    }

    // A selector-dependent clique forces a genuine planner cut at the
    // width boundary, but each selected leaf contracts only unary factors.
    #[test]
    fn prejoin_cut_planner_width_boundary() {
        let n = WIDTH + 2;
        let nodes: Scope = (1..=n).collect();
        let mut fs: Vec<_> = (2..=n)
            .flat_map(|v| (v + 1..=n).map(move |u| (v, u)))
            .map(|(v, u)| Factor {
                scope: vec![1, v, u],
                values: (0..8)
                    .map(|m| {
                        let bit = if m & 1 == 0 { 2 } else { 4 };
                        (m & bit != 0).then(one)
                    })
                    .collect(),
            })
            .collect();
        fs.push(Factor {
            scope: vec![1],
            values: vec![
                Some(one()),
                Some((decimal("-2").unwrap(), decimal("3").unwrap())),
            ],
        });
        let d = Control::from(Instant::now() + Duration::from_secs(10));
        let retained = fs.iter().map(|f| f.values.len()).sum();
        assert!(plan(&fs, &nodes, (Some(0), false), retained, d)
            .unwrap()
            .is_none());
        let (cuts, leaves, cost) = choose(&fs, &nodes, &Some(one()), &Cost::default(), d).unwrap();
        assert_eq!(cuts, vec![1]);
        assert_eq!(leaves.len(), 2);
        assert_eq!(cost.width, 0);
        assert!(cost.work <= WORK && cost.peak <= LIVE);
        for bits in [100, 200, 333, 432] {
            let mut total = None;
            for (m, leaf_plan) in leaves.iter().enumerate() {
                let (leaf, scalar) = restrict(&fs, &Some(one()), &cuts, m).unwrap();
                total = cadd(
                    total,
                    execute_diagnostic(
                        leaf,
                        scalar,
                        leaf_plan,
                        bits,
                        d,
                        &mut SolveDiagnostics::default(),
                    )
                    .unwrap(),
                );
            }
            // Each selector polarity forces 19 of the 20 data variables;
            // the remaining free variable contributes two assignments.
            let count = total.unwrap();
            assert_eq!(count.re, Float::with_val(bits, -2));
            assert_eq!(count.im, Float::with_val(bits, 6));
        }
    }

    #[test]
    fn recycled_complex_copy_matches_clone_including_signed_zero() {
        for bits in [100, 333] {
            let mut pool = vec![C::one(bits), C::one(bits)];
            for x in [
                C {
                    re: Float::with_val(bits, -0.0),
                    im: Float::with_val(bits, 0),
                },
                C {
                    re: Float::with_val(bits, decimal("0.12345678901234567890123456789").unwrap()),
                    im: Float::with_val(bits, decimal("-1e-80").unwrap()),
                },
                C::one(bits),
            ] {
                let y = recycle_copy(&mut pool, &x);
                assert_eq!(y.re, x.re);
                assert_eq!(y.im, x.im);
                assert_eq!(y.re.prec(), bits);
                assert_eq!(y.im.prec(), bits);
                assert_eq!(y.re.is_sign_negative(), x.re.is_sign_negative());
                assert_eq!(y.im.is_sign_negative(), x.im.is_sign_negative());
            }
            assert!(pool.is_empty());
        }
    }
    #[test]
    fn multiword_plan_matches_single_word_and_crosses_boundaries() {
        let d = Control::from(Instant::now() + Duration::from_secs(10));
        let make = |n: usize| -> Vec<Factor<R>> {
            (1..n)
                .map(|i| Factor {
                    scope: vec![i, i + 1],
                    values: vec![Some(one()); 4],
                })
                .collect()
        };
        for n in [1, 5, 64] {
            let fs = make(n);
            let nodes: Scope = (1..=n).collect();
            for p in [Some(0), Some(4), None] {
                for reverse in [true, false] {
                    assert_eq!(
                        plan_words::<1>(&fs, &nodes, (p, reverse), 0, d).unwrap(),
                        plan_words::<4>(&fs, &nodes, (p, reverse), 0, d).unwrap()
                    );
                }
            }
        }
        let mut m = Mask::<4>::empty();
        for i in [0, 63, 64, 127, 128, 191, 192, 255] {
            m.insert(i);
        }
        assert_eq!(
            m.indices().collect::<Vec<_>>(),
            vec![0, 63, 64, 127, 128, 191, 192, 255]
        );
        m.remove(64);
        assert_eq!(m.count(), 7);
        let g = vec![Mask::<4>::empty(); 256];
        assert_eq!(fill_words(&g, m), 21);
        let n = 170;
        let fs = make(n);
        let nodes: Scope = (1..=n).collect();
        let p = plan(&fs, &nodes, (Some(0), false), 0, d).unwrap().unwrap();
        assert_eq!(p.ops.iter().filter(|op| op.pivot.is_some()).count(), n);
        assert_eq!(p.cost.width, 1);
        assert!(plan_words::<1>(&fs, &nodes, (Some(0), false), 0, d).is_err());
    }
    #[test]
    fn counted_edges_preserve_shared_support() {
        let mut edges = vec![BTreeMap::new(); 5];
        edge_add(&mut edges, &[1, 2, 3]);
        edge_add(&mut edges, &[1, 2, 4]);
        assert_eq!(edges[1][&2], 2);
        edge_remove(&mut edges, &[1, 2, 3]).unwrap();
        assert_eq!(edges[1][&2], 1);
        assert!(!edges[1].contains_key(&3));
        assert!(edges[3].is_empty());
        edge_remove(&mut edges, &[1, 2, 4]).unwrap();
        assert!(edges.iter().all(BTreeMap::is_empty));
    }
    #[test]
    fn local_probe_preserves_complete_frontier_and_can_stop_early() {
        let raw = "p cnf 6 3\nc t wmc\nc p weight 1 -2 3 0\n1 2 0\n-2 3 0\n4 5 0\n";
        let p = parse_emitted(raw, 200).unwrap();
        let d = Control::from(Instant::now() + Duration::from_secs(5));
        let full = local_frontier(&p, raw, d, true, true).unwrap();
        assert_eq!(
            full,
            local_frontier_probe::<true, true>(&p, raw, d, true, true, None).unwrap()
        );
        assert_eq!(
            full,
            local_frontier_probe::<false, false>(&p, raw, d, true, true, None).unwrap()
        );
        assert_eq!(
            full,
            local_frontier_probe::<false, true>(&p, raw, d, true, true, Some(6)).unwrap()
        );
        let prefix = local_frontier_probe::<false, true>(&p, raw, d, true, true, Some(2)).unwrap();
        assert_eq!(prefix.1.len(), 4);
        assert!(prefix.3.work <= full.3.work);
    }
    #[test]
    fn bounded_pair_scan_preserves_exact_pair_choice() {
        let raw = "PAIR_SNAPSHOT_V1 1 4 4 4\n1 2\n1 3\n1 2\n1 3 4\n";
        let a = pair_scan(raw, false).unwrap();
        let b = pair_scan(raw, true).unwrap();
        assert_eq!(a, b);
        assert!(a.contains("pairs=6"));
        assert!(a.contains("best=Some((2, 0, 2))"));
        assert!(pair_scan("PAIR_SNAPSHOT_V1 1 4 4 3\n1 2\n1 3\n1 2\n", true).is_err());
    }
    #[test]
    fn pair_mask_plans_match_ordered_set_reference() {
        // Full ordered plan, not just aggregate work. Duplicates and dense
        // buckets exercise repeated merges, tie breaks and appended masks.
        for n in [9usize, 70] {
            let nodes: Scope = (1..=n).collect();
            for seed in 0..12usize {
                let mut fs = Vec::new();
                for j in 0..(n * 2) {
                    let scope: Vec<_> = [
                        1 + (j + seed) % n,
                        1 + (j + 1 + seed) % n,
                        1 + (j + 3 + seed) % n,
                    ]
                    .into_iter()
                    .collect::<Scope>()
                    .into_iter()
                    .collect();
                    fs.push(Factor {
                        values: vec![Some(one()); 1 << scope.len()],
                        scope,
                    });
                }
                let d = Control::from(Instant::now() + Duration::from_secs(10));
                for p in [Some(0), Some(4), None] {
                    for reverse in [true, false] {
                        let a =
                            plan_words_impl::<4, false>(&fs, &nodes, (p, reverse), 0, d).unwrap();
                        let b =
                            plan_words_impl::<4, true>(&fs, &nodes, (p, reverse), 0, d).unwrap();
                        assert_eq!(a, b);
                        if n <= 64 {
                            assert_eq!(
                                a,
                                plan_words_impl::<1, true>(&fs, &nodes, (p, reverse), 0, d)
                                    .unwrap()
                            );
                        }
                    }
                }
            }
        }
        let mut a = Mask::<4>::empty();
        let mut b = Mask::<4>::empty();
        for i in [0, 63, 64, 129, 255] {
            a.insert(i);
        }
        for i in [63, 65, 129, 200, 255] {
            b.insert(i);
        }
        assert_eq!(a.union_count(b), 7);
    }
    #[test]
    fn mask_fill_matches_set_reference() {
        // Every undirected graph on five vertices, every neighborhood.
        for edges in 0..1024u64 {
            let mut graph = [0u64; 5];
            let mut bit = 0;
            for i in 0..5 {
                for j in i + 1..5 {
                    if edges & (1 << bit) != 0 {
                        graph[i] |= 1 << j;
                        graph[j] |= 1 << i;
                    }
                    bit += 1;
                }
            }
            for nb in 0..32u64 {
                let mut expected = 0;
                for (i, &neighbors) in graph.iter().enumerate() {
                    for j in i + 1..5 {
                        if nb & (1 << i) != 0 && nb & (1 << j) != 0 && neighbors & (1 << j) == 0 {
                            expected += 1;
                        }
                    }
                }
                assert_eq!(fill_count(&graph, nb), expected);
            }
        }
        assert_eq!(
            mask_indices(u64::MAX).collect::<Vec<_>>(),
            (0..64).collect::<Vec<_>>()
        );
        assert_eq!(fill_count(&[0u64; 64], u64::MAX), 2016);
    }
    #[test]
    fn common_denominator_matches_reference_and_final_bit_cap() {
        let mut values = vec![
            (Rational::from((2, 3)), Rational::from((3, 5))),
            (Rational::from(1), Rational::from(-2)),
        ];
        for exp in [160u32, 200, 500, 1000, 2500, 4900] {
            let den = Integer::from(10).pow(exp);
            let smaller = Integer::from(10).pow(exp - 3);
            for (r, i) in [(7, -11), (-13, 17), (19, 23), (7, 7)] {
                values.push((
                    Rational::from((Integer::from(r), den.clone())),
                    Rational::from((Integer::from(i), smaller.clone())),
                ));
                values.push((
                    Rational::from((Integer::from(i), smaller.clone())),
                    Rational::from((Integer::from(r), den.clone())),
                ));
                values.push((
                    Rational::from((Integer::from(r), den.clone())),
                    Rational::from((Integer::from(i), den.clone())),
                ));
            }
        }
        let mut hits = 0;
        let mut rejects = 0;
        for a in &values {
            for b in &values {
                let reference = rmul_full_reference(a, b);
                if let Some(got) = rmul_common_denominator(a, b) {
                    hits += 1;
                    if got.is_err() {
                        rejects += 1;
                    }
                    assert_eq!(got, reference);
                }
                assert_eq!(rmul_full(a, b), reference);
            }
        }
        assert!(hits > 1000 && rejects > 0);
        let nonnested = (
            Rational::from((Integer::from(1), Integer::from(2).pow(600))),
            Rational::from((Integer::from(1), Integer::from(5).pow(600))),
        );
        assert!(rmul_common_denominator(&nonnested, &values[1]).is_none());
        let a = (
            Rational::from((Integer::from(1), Integer::from(10).pow(200))),
            Rational::from((Integer::from(1), Integer::from(10).pow(200))),
        );
        let b = (a.0.clone(), -a.1.clone());
        let got = rmul_common_denominator(&a, &b).unwrap().unwrap();
        assert_eq!(got.1, 0);
        assert_eq!(got, rmul_full_reference(&a, &b).unwrap());
    }
    #[test]
    fn exact_rational_identity_shortcuts_match_full_formula() {
        let values = [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1), (2, 3), (-3, 2)];
        let mut x: Vec<R> = values
            .into_iter()
            .map(|(r, i)| (Rational::from(r), Rational::from(i)))
            .collect();
        x.push((
            decimal("-1.0000000000000000").unwrap(),
            decimal("1.2246467991473532e-16").unwrap(),
        ));
        x.push((
            decimal("0.12345678901234567890123456789").unwrap(),
            decimal("-1e-80").unwrap(),
        ));
        x.push((decimal("1e80").unwrap(), decimal("1e-80").unwrap()));
        for v in [
            "2",
            "-3",
            "0.125",
            "-0.1234567890123456789",
            "1e80",
            "1e-80",
        ] {
            let q = decimal(v).unwrap();
            x.push((q.clone(), Rational::from(0)));
            x.push((Rational::from(0), q));
        }
        for a in &x {
            for b in &x {
                assert_eq!(rmul(a, b).unwrap(), rmul_full_reference(a, b).unwrap());
            }
        }
        // A supported exact zero is still Some, not Boolean impossibility.
        let z = Some(rmul(&x[0], &x[7]).unwrap());
        assert!(z.is_some());
        assert_eq!(z, Some((Rational::from(0), Rational::from(0))));
        assert_eq!(rscalar(None, Some(one())).unwrap(), None);
    }
    #[test]
    fn incremental_frontier_matches_full_scan() {
        // Deterministic weighted fixtures include free axes, duplicate
        // factors, cancellation and dense residual scopes.
        for seed in 0..48usize {
            let n = 8;
            let mut raw = format!("p cnf {n} 7\nc t wmc\n");
            for v in 1..=n {
                raw.push_str(&format!(
                    "c p weight {v} {} {} 0\n",
                    (v + seed) % 5,
                    (v + 2 * seed) % 3
                ));
            }
            for j in 0..7 {
                for k in 0..(2 + (j + seed) % 5) {
                    let v = 1 + (seed + j + 3 * k) % n;
                    let l = if (seed + j + k) % 2 == 0 {
                        v as i32
                    } else {
                        -(v as i32)
                    };
                    raw.push_str(&format!("{l} "));
                }
                raw.push_str("0\n");
            }
            let p = parse_emitted(&raw, 100).unwrap();
            let d = Control::from(Instant::now() + Duration::from_secs(5));
            assert_eq!(
                local_frontier(&p, &raw, d, false, false).unwrap(),
                local_frontier(&p, &raw, d, true, false).unwrap()
            );
        }
        // More than 256 variables with degree five, each in a six-variable
        // clause; the old frontier stops, adaptive width six eliminates.
        let n = 258;
        let mut raw = format!("p cnf {n} {}\nc t wmc\n", n / 6);
        for j in (1..=n).step_by(6) {
            for v in j..j + 6 {
                raw.push_str(&format!("{v} "));
            }
            raw.push_str("0\n");
        }
        let p = parse_emitted(&raw, 100).unwrap();
        let d = Control::from(Instant::now() + Duration::from_secs(5));
        assert!(local_frontier(&p, &raw, d, true, false).is_err());
        let a = local_frontier(&p, &raw, d, true, true).unwrap();
        let b = local_frontier(&p, &raw, d, false, true).unwrap();
        assert_eq!(a, b);
        assert!(a.1.is_empty());
        assert_eq!(a.3.width, 5);
    }
    #[test]
    fn exact_local_support_and_free_axes() {
        for bits in [100, 333] {
            for (raw, sat, re, im) in [
                ("p cnf 3 0\nc t wmc\n", true, 8, 0),
                ("p cnf 1 0\nc t wmc\nc p weight 1 -1 0 0\n", true, 0, 0),
                ("p cnf 1 2\nc t wmc\n1 0\n-1 0\n", false, 0, 0),
                (
                    "p cnf 2 1\nc t wmc\nc p weight 1 -2 3 0\n1 2 0\n",
                    true,
                    -3,
                    6,
                ),
            ] {
                let p = parse_emitted(raw, bits).unwrap();
                let a = solve(&p, raw, bits).unwrap();
                assert_eq!(a.sat, sat);
                assert_eq!(a.count.re, re);
                assert_eq!(a.count.im, im);
            }
        }
    }
    #[test]
    fn bounded_prejoin_replay_matches_exact_enumeration() {
        // Dense scope forces the interval executor rather than local elimination.
        let raw="p cnf 6 2\nc t wmc\nc p weight 1 -2 3 0\nc p weight -3 1 -1 0\n1 2 3 4 5 6 0\n-1 -2 3 -4 5 -6 0\n";
        for bits in [100, 333] {
            let p = parse_emitted(raw, bits).unwrap();
            let a = solve(&p, raw, bits).unwrap();
            let mut expected = Outcome::unsat(bits);
            for m in 0..64 {
                let yes = |l: i32| (m & (1 << (l.unsigned_abs() - 1)) != 0) == (l > 0);
                if p.clauses.iter().all(|c| c.iter().copied().any(yes)) {
                    expected.sat = true;
                    let mut x = C::one(bits);
                    for (i, w) in p.weights.iter().enumerate() {
                        x = x.mul(
                            if m & (1 << i) != 0 {
                                &w.positive
                            } else {
                                &w.negative
                            },
                            bits,
                        );
                    }
                    expected.count = expected.count.add(&x, bits);
                }
            }
            assert_eq!(a.sat, expected.sat);
            assert_eq!(a.count.re, expected.count.re);
            assert_eq!(a.count.im, expected.count.im);
        }
    }
}

#[cfg(all(test, feature = "m1-peak-reuse"))]
#[test]
fn m1_peak_reuse_requires_peak_and_structural_pressure() {
    let cap = (32 * 1024 * 1024) / std::mem::size_of::<Cell<C>>();
    assert!(!m1_peak_allowed(cap - 1, cap - 1, 0, 0)); // below policy
    assert!(!m1_peak_allowed(cap + 1, cap - 1, 1, 0)); // not at planned peak
    assert!(m1_peak_allowed(cap, cap - 5, 3, 2)); // exactly at big peak
    assert!(m1_peak_allowed(usize::MAX, usize::MAX - 1, 1, 1)); // bounded computation
}

#[cfg(test)]
#[test]
#[ignore = "requires a separately pinned fixture and running budget"]
fn structural_high_side_handoff_pilot() -> Result<(),String> {
    use std::fmt::Write;
    let file=std::env::var("RAWMOCS_PILOT_CNF").expect("input fixture");
    let raw=std::fs::read_to_string(file).unwrap();
    let mut lines=raw.lines();
    let head: Vec<_> = lines.next().unwrap().split_whitespace().collect();
    assert_eq!(&head[..2], ["p","cnf"]);
    let n=head[2].parse::<usize>().unwrap();
    let declared=head[3].parse::<usize>().unwrap();
    assert!((1..=4096).contains(&n) && (1..=16000).contains(&declared));
    assert_eq!(lines.next().unwrap(),"c t wmc");
    let mut rows=Vec::new();
    let mut clauses=Vec::new();
    for line in lines {
        let t:Vec<_>=line.split_whitespace().collect();
        assert_eq!(t.last(),Some(&"0"));
        if t[0]=="c" {assert!(clauses.is_empty()); assert_eq!(&t[..3],["c","p","weight"]); assert_eq!(t.len(),7);
            rows.push((t[3].parse::<i32>().unwrap(),t[4],t[5]));
        } else {
            clauses.push(t[..t.len()-1].iter().map(|l|l.parse::<i32>().unwrap()).collect::<Vec<_>>());
        }
    }
    fn encode(n:usize, rows:&[(i32,&str,&str)],clauses:&[Vec<i32>])->String {
        let mut out=format!("p cnf {n} {}\nc t wmc\n", clauses.len());
        for (l,r,i) in rows {writeln!(out,"c p weight {l} {r} {i} 0").unwrap();}
        for c in clauses {for l in c {write!(out,"{l} ").unwrap();} out.push_str("0\n");}
        out
    }
    assert!(raw.split_whitespace().eq(encode(n,&rows,&clauses).split_whitespace()));
    assert_eq!(clauses.len(),declared);
    let mut previous=None;
    for round in 0..7 {
        for direct in if round%2==0 {[false,true]} else {[true,false]} {
            if let Ok(arm)=std::env::var("RAWMOCS_PILOT_ARM") {
                assert!(matches!(arm.as_str(),"direct"|"text"));
                if round!=0 || direct!=(arm=="direct") { continue; }
            }
            let start=Instant::now();
            let control=Control{deadline:start+Duration::from_secs(6),token:None};
            let cs=clauses.clone();
            let mut diag=SolveDiagnostics::default();
            let (answer, ingress, serialization)=if direct {
                let mut weight=vec![[one(),one()];n];
                let mut seen=vec![[false;2];n];
                let mut canonical_bytes=format!("p cnf {n} {declared}\nc t wmc\n").len();
                let len=|x:i32| x.unsigned_abs().checked_ilog10().unwrap_or(0) as usize+1+usize::from(x<0);
                for c in &cs {
                    deadline(control)?;
                    canonical_bytes+=2;
                    for &l in c {assert!((1..=n).contains(&(l.unsigned_abs() as usize)));canonical_bytes+=len(l)+1;}
                }
                for &(l,r,i) in &rows {
                    deadline(control)?;
                    let j=(l.unsigned_abs()-1) as usize;
                    let k=usize::from(l>0); assert!(j<n && !seen[j][k]);seen[j][k]=true;
                    canonical_bytes+="c p weight    0\n".len()+len(l)+r.len()+i.len();
                    weight[j][k]=checked((decimal(r)?,decimal(i)?))?;
                }
                assert!(canonical_bytes<=2_000_000);
                let ingress=start.elapsed().as_nanos();
                let p=Problem{n,clauses:cs,weights:Vec::new()};
                (solve_ingress(&p,PilotWeights::Exact(weight),100,control,false,&mut diag)?,ingress,0)
            } else {
                let raw=encode(n,&rows,&cs);
                let serialization=start.elapsed().as_nanos();
                let p=super::parse_emitted_control(&raw,100,None)?;
                let ingress=start.elapsed().as_nanos();
                (solve_ingress(&p,PilotWeights::Text(&raw),100,control,false,&mut diag)?,ingress,serialization)
            };
            deadline(control)?;
            let elapsed=start.elapsed().as_nanos();
            let pair=(answer.sat,answer.count.re.to_string_radix(16,None),answer.count.im.to_string_radix(16,None));
            if let Some(ref before)=previous {assert_eq!(before,&pair);} else {previous=Some(pair);}
            let st=diag.prejoin.unwrap();
            println!("PILOT round={round} direct={direct} full={elapsed} ingress={ingress} serialize={serialization} local={} choose={} restrict={} execute={} work={} peak={} sat={} real={} imag={}",st.local_ns,st.choose_ns,st.restrict_ns,st.execute_ns,st.work,st.peak,answer.sat,answer.count.re.to_string_radix(10,Some(34)),answer.count.im.to_string_radix(10,Some(34)));
        }
    }
    Ok(())
}

#[test]
#[ignore = "private fixture diagnostic"]
fn no_cut_shapes_match_materialized_restriction() -> Result<(), String> {
    // An axis is globally irrelevant iff every pair of entries differing on
    // that axis agrees. The set is independent of the elimination order for
    // irrelevant axes. This deliberately compares Option values: zero != UNSAT.
    fn axes<T: PartialEq>(f: &Factor<T>) -> Vec<usize> {
        f.scope.iter().enumerate().filter_map(|(j,v)| {
            let b=1<<j;
            (0..f.values.len()).filter(|k|k&b==0)
                .any(|k|f.values[k]!=f.values[k|b]).then_some(*v)
        }).collect()
    }
    // Exhaust all 2-axis tables over {UNSAT, SAT-zero, SAT-one}.
    for mut code in 0..81usize {
        let mut values=vec![];
        for _ in 0..4 {
            values.push(match code%3 { 0=>None, 1=>Some(0), _=>Some(1) });
            code/=3;
        }
        let f=Factor{scope:vec![1,2],values};
        let projected = reduce_axes(f.clone());
        assert_eq!(axes(&f), projected.scope);
        assert_eq!(no_cut_factor_stable(&f), f.scope == projected.scope);
    }
    let raw=std::fs::read_to_string(std::env::var("RAWMOCS_PILOT_CNF").unwrap()).unwrap();
    let p=super::parse_emitted_control(&raw,100,None)?;
    let d=Control{deadline:Instant::now()+Duration::from_secs(6),token:None};
    let (fs,nodes,scalar,local)=local_frontier_diagnostic::<false,true>(
        &p,PilotWeights::Text(&raw),d,LocalPolicy{
            incremental:true,widen:true,step_cap:None,stop_at_bit_cap:false
        },&mut SolveDiagnostics::default())?;
    let start=Instant::now();
    let witness:Vec<_>=fs.iter().map(axes).filter(|s|!s.is_empty()).collect();
    let shape_ns=start.elapsed().as_nanos();
    let start=Instant::now();
    let (materialized,s)=restrict(&fs,&scalar,&[],0)?;
    let materialized_ns=start.elapsed().as_nanos();
    assert_eq!(witness,materialized.iter().map(|f|f.scope.clone()).collect::<Vec<_>>());
    assert_eq!(materialized.iter().map(|f|f.values.len()).sum::<usize>(),witness.iter().map(|s|1usize<<s.len()).sum::<usize>());
    let (cuts,_,_)=choose(&fs,&nodes,&scalar,&local,d)?;
    println!("NO_CUT_SHAPE residual={} input_factors={} input_numeric_cells={} reduced_factors={} reduced_numeric_cells={} scalar_fold={} selected_cuts={} shape_ns={shape_ns} materialized_ns={materialized_ns}",
        nodes.len(),fs.len(),fs.iter().map(|f|f.values.len()).sum::<usize>(),materialized.len(),
        materialized.iter().map(|f|f.values.len()).sum::<usize>(),s!=scalar,cuts.len());
    Ok(())
}

#[test]
fn no_cut_borrow_preserves_scalar_and_cap_fallback() -> Result<(), String> {
    let d = Control::from(Instant::now() + Duration::from_secs(6));
    let nodes = Scope::from([1]);
    let z = |re, im| (Rational::from(re), Rational::from(im));
    let live = Factor { scope: vec![1], values: vec![Some(one()), Some(z(1, 1))] };
    // A constant along an axis is a scalar for planning, even if its input
    // scope is not empty. Summing the live axis still counts both assignments.
    let cases = [
        (vec![], Some(z(2, 3)), Some(z(1, 8))),
        (vec![1], Some(z(2, 3)), Some(z(1, 8))),
        (vec![1], Some(z(0, 0)), Some(z(0, 0))),
        (vec![1], None, None),
    ];
    for (scope, constant, expected) in cases {
        let fs = vec![
            live.clone(),
            Factor { values: vec![constant; 1 << scope.len()], scope },
        ];
        let (cuts, leaves, _) = choose(&fs, &nodes, &Some(one()), &Cost::default(), d)?;
        assert!(cuts.is_empty());
        assert_eq!(leaves.len(), 1);
        let (leaf, scalar) = restrict(&fs, &Some(one()), &[], 0)?;
        let observed = execute_impl::<false>(leaf, scalar, &leaves[0], 100, d)?;
        assert_eq!(
            observed.map(|c| (c.re, c.im)),
            mpfr(expected, 100).map(|c| (c.re, c.im))
        );
    }
    // Each input is individually legal. Multiplication during scalar folding
    // exceeds the cap; the planner must reject rather than borrow past it.
    let huge = (Rational::from(Integer::from(1) << (EXACT_BITS - 1)), Rational::from(0));
    checked(huge.clone())?;
    for scope in [vec![], vec![1]] {
        let fs = vec![
            live.clone(),
            Factor { values: vec![Some(huge.clone()); 1 << scope.len()], scope },
        ];
        assert!(matches!(
            choose(&fs, &nodes, &Some(z(2, 0)), &Cost::default(), d),
            Err(ref message) if message == "exact local bit cap"
        ));
    }
    Ok(())
}

#[test]
fn lazy_sort_preserves_cut_order_cost_and_complex_count() {
    fn run(k: usize, lazy: bool) -> (Selected, usize) {
        let n = if k == 0 { 4 } else { WIDTH + 1 + 2*k };
        let nodes: Scope = (1..=n).collect();
        let first = k + 1;
        let mut fs: Vec<_> = (first..=n)
            .flat_map(|v| (v+1..=n).map(move |u| (v,u)))
            .map(|(v,u)| Factor {
                scope: (1..=k).chain([v,u]).collect(),
                values: (0usize..1 << (k+2)).map(|m| {
                    let parity = (m & ((1 << k)-1)).count_ones() % 2;
                    (m & (1 << (k + parity as usize)) != 0).then(one)
                }).collect(),
            }).collect();
        fs.extend((1..=k).map(|v| Factor {
            scope: vec![v], values: vec![Some(one()),
                Some((Rational::from(-2), Rational::from(3)))],
        }));
        let d = Control::from(Instant::now() + Duration::from_secs(6));
        PILOT_SORT_CALLS.with(|c| c.set(0));
        let sel = choose_with_sort(&fs,&nodes,&Some(one()),&Cost::default(),d,lazy).unwrap();
        let calls = PILOT_SORT_CALLS.with(|c| c.get());
        let (cuts,plans,cost) = &sel;
        assert_eq!(cuts, &(1..=k).collect::<Vec<_>>());
        assert_eq!(plans.len(),1 << k);
        assert!(cost.work <= WORK && cost.peak <= LIVE && cost.width <= WIDTH);
        let mut total = None;
        for (i,plan) in plans.iter().enumerate() {
            let (ls,scalar)=restrict(&fs,&Some(one()),cuts,i).unwrap();
            let n = execute_impl::<false>(ls,scalar,plan,100,d).unwrap();
            total=cadd(total,n);
        }
        let total=total.unwrap();
        // Each full selector assignment forces all but one data bit.
        let exact=match k {0=>(2,0),1=>(-2,6),_=>(-16,-12)};
        assert_eq!((total.re,total.im),(Float::with_val(100,exact.0),Float::with_val(100,exact.1)));
        (sel,calls)
    }
    for k in 0..=2 {
        let (eager,ec)=run(k,false);
        let (lazy,lc)=run(k,true);
        assert_eq!(eager,lazy,"full plan, pivot order and resource bounds at {k}-cut");
        assert_eq!(ec,1);
        assert_eq!(lc,usize::from(k==2), "unnecessary 2-cut ranking for {k}-cut");
    }
}
#[cfg(test)]
mod adjacent_ee_fusion_tests {
    use super::*;

    fn plan() -> Plan {
        Plan {
            ops: vec![
                Op {
                    ids: vec![0, 1],
                    dst: 3,
                    out: vec![2, 3],
                    pivot: Some(1),
                },
                Op {
                    ids: vec![2, 3],
                    dst: 4,
                    out: vec![3],
                    pivot: Some(2),
                },
                Op {
                    ids: vec![4],
                    dst: 5,
                    out: vec![],
                    pivot: Some(3),
                },
            ],
            cost: Cost {
                width: 2,
                work: 26,
                peak: 18,
                joins: 0,
            },
            extra: 0,
        }
    }

    #[test]
    fn adjacent_ee_preserves_cells_and_exact_mpfr() {
        let p = plan();
        let values = [
            None,
            Some((Rational::from(0), Rational::from(0))),
            Some(one()),
            Some((
                decimal("0.12345678901234567890123456789").unwrap(),
                decimal("-0.375").unwrap(),
            )),
            Some((
                decimal("-0.12345678901234567890123456789").unwrap(),
                decimal("0.375").unwrap(),
            )),
        ];
        for seed in 0..41 {
            let mut i = seed;
            let factors: Vec<_> = [vec![1, 3], vec![1, 2, 3], vec![2]]
                .into_iter()
                .map(|scope| {
                    let values = (0..1usize << scope.len())
                        .map(|_| {
                            i = (19 * i + 13) % 107;
                            values[i % values.len()].clone()
                        })
                        .collect();
                    Factor { scope, values }
                })
                .collect();
            fn check<const B: bool>(p: &Plan, fs: Vec<Factor<R>>, bits: u32) {
                let d = (Instant::now() + Duration::from_secs(2)).into();
                let mut g = SolveDiagnostics::legacy();
                let a = execute_impl_fusion::<B>(fs.clone(), Some(one()), p, bits, d, &mut g, None)
                    .unwrap();
                let b =
                    execute_impl_fusion::<B>(fs, Some(one()), p, bits, d, &mut g, Some(4)).unwrap();
                assert_eq!(a.is_some(), b.is_some());
                if let (Some(a), Some(b)) = (a, b) {
                    assert_eq!(a.re, b.re);
                    assert_eq!(a.im, b.im);
                    assert_eq!(a.re.is_sign_negative(), b.re.is_sign_negative());
                    assert_eq!(a.im.is_sign_negative(), b.im.is_sign_negative());
                    assert_eq!(b.re.prec(), bits);
                    assert_eq!(b.im.prec(), bits);
                }
            }
            for bits in [53, 100, 432] {
                check::<false>(&p, factors.clone(), bits);
                check::<true>(&p, factors.clone(), bits);
            }
        }
    }

    #[test]
    fn adjacent_ee_guard_and_deadline() {
        let mut p = plan();
        assert_eq!(adjacent_ee_slot(&p.ops[0], &p.ops[1], 4), Some(1));
        assert_eq!(adjacent_ee_slot(&p.ops[0], &p.ops[1], 5), None);
        p.ops[1].out.push(4);
        assert_eq!(adjacent_ee_slot(&p.ops[0], &p.ops[1], 4), None);
        p.ops[1].out.pop();
        p.ops[1].ids.push(3);
        assert_eq!(adjacent_ee_slot(&p.ops[0], &p.ops[1], 4), None);
        p.ops[1].ids.pop();
        let fs = [vec![1, 3], vec![1, 2, 3], vec![2]]
            .into_iter()
            .map(|scope| Factor {
                values: vec![Some(one()); 1 << scope.len()],
                scope,
            })
            .collect();
        assert!(execute_impl_fusion::<false>(
            fs,
            Some(one()),
            &p,
            53,
            (Instant::now() - Duration::from_millis(1)).into(),
            &mut SolveDiagnostics::legacy(),
            Some(4)
        )
        .err()
        .unwrap()
        .contains("deadline"));
    }
}
