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
fn decimal_parts(s: &str) -> Result<(bool, &str, &str, i32), String> {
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
    Ok((neg, w, f, e))
}

pub(crate) fn validate_decimal(s: &str) -> Result<(), String> {
    decimal_parts(s).map(|_| ())
}

pub(crate) fn decimal(s: &str) -> Result<Rational, String> {
    let (neg, w, f, e) = decimal_parts(s)?;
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
        raw,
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

fn local_frontier_diagnostic<const PROFILE: bool, const ADJ: bool>(
    p: &Problem,
    raw: &str,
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
    let mut weights = vec![[one(), one()]; p.n];
    for line in raw.lines() {
        let a: Vec<_> = line.split_whitespace().collect();
        if a.len() == 7 && a[..3] == ["c", "p", "weight"] {
            let l: i32 = a[3].parse().map_err(|_| "weight literal")?;
            weights[l.unsigned_abs() as usize - 1][usize::from(l > 0)] =
                checked((decimal(a[4])?, decimal(a[5])?))?;
        }
    }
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
fn choose(
    fs: &[Factor<R>],
    nodes: &Scope,
    scalar: &Cell<R>,
    local: &Cost,
    d: Control<'_>,
) -> Result<Selected, String> {
    let retained = fs.iter().map(|f| f.values.len()).sum::<usize>();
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
    for n in 0..=2 {
        let candidates: Vec<Vec<usize>> = match n {
            0 => vec![vec![]],
            1 => nodes.iter().map(|&v| vec![v]).collect(),
            _ => high
                .iter()
                .enumerate()
                .flat_map(|(i, &v)| high.iter().skip(i + 1).map(move |&u| vec![v, u]))
                .collect(),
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
                let (f, _) = restrict(fs, scalar, &cuts, m)?;
                let mut leaf: Option<Plan> = None;
                for p in [Some(0), Some(4), None] {
                    for reverse in [true, false] {
                        if let Some(x) = plan(&f, &ns, (p, reverse), retained, d)?
                            && leaf.as_ref().is_none_or(|b| {
                                (x.cost.work, x.cost.peak, x.cost.width)
                                    < (b.cost.work, b.cost.peak, b.cost.width)
                            })
                        {
                            leaf = Some(x);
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
    match pool.pop() {
        Some(mut y) => {
            y.re.assign(&x.re);
            y.im.assign(&x.im);
            y
        }
        None => x.clone(),
    }
}
// Research-only delayed contraction, one non-adjacent binary E->E per leaf.
// Returns virtual plan indices, not a new plan or arithmetic reassociation.
fn deferred_pair(p: &Plan) -> Option<(usize, usize)> {
    let mut best = None;
    let mut by = BTreeMap::new();
    let mut users = BTreeMap::<usize, Vec<usize>>::new();
    for (i, o) in p.ops.iter().enumerate() {
        for id in &o.ids {
            users.entry(*id).or_default().push(i);
        }
    }
    for (i, o) in p.ops.iter().enumerate() {
        let candidate = (|| {
            let inner = o.pivot?;
            if o.ids.len() != 2 || o.ids[0] == o.ids[1] || o.out.contains(&inner) {
                return None;
            }
            let a: &&Op = by.get(&o.ids[0])?;
            let b: &&Op = by.get(&o.ids[1])?;
            let uses = users.get(&o.dst)?;
            if uses.len() != 1 || uses[0] <= i + 1 {
                return None;
            }
            let j = uses[0];
            let c = &p.ops[j];
            let outer = c.pivot?;
            if c.ids.len() != 2
                || c.ids[0] == c.ids[1]
                || !o.out.contains(&outer)
                || c.out.contains(&outer)
            {
                return None;
            }
            let scope: Scope = c.out.iter().copied().chain([outer]).collect();
            if scope.iter().copied().ne(o.out.iter().copied()) {
                return None;
            }
            let u: Scope = a.out.iter().chain(&b.out).copied().collect();
            if u != o.out.iter().copied().chain([inner]).collect() {
                return None;
            }
            if o.ids
                .iter()
                .any(|x| users.get(x).is_none_or(|u| u.len() != 1 || u[0] != i))
            {
                return None;
            }
            let retained = (1usize << a.out.len()) + (1usize << b.out.len());
            if retained > (1usize << o.out.len()) || o.out.len() < 12 {
                return None;
            }
            Some((o.out.len(), i, j))
        })();
        if let Some(t) = candidate
            && best.is_none_or(|b: (usize, usize, usize)| t.0 > b.0)
        {
            best = Some(t)
        }
        by.insert(o.dst, o);
    }
    best.map(|(_, i, j)| (i, j))
}
// per-input bit projections on the consumer output coordinates, with two
// independent pivot bits. Prefix xor supports incremental binary counting.
fn deferred_projection(
    f: &Factor<C>,
    c: &Op,
    inner: usize,
) -> Result<(Vec<usize>, usize, usize), String> {
    let mut flip = vec![0; c.out.len()];
    let (mut ip, mut op) = (0, 0);
    for (j, &v) in f.scope.iter().enumerate() {
        if v == inner {
            ip = 1 << j
        } else if Some(v) == c.pivot {
            op = 1 << j
        } else {
            flip[c.out.binary_search(&v).map_err(|_| "deferred scope")?] = 1 << j
        }
    }
    for j in 1..flip.len() {
        flip[j] ^= flip[j - 1];
    }
    Ok((flip, ip, op))
}
fn deferred_output(
    pair: (&Op, &Op),
    inputs: &[Factor<C>],
    sib: &Factor<C>,
    bits: u32,
    d: Control<'_>,
    scratch: &mut Scratch,
    recycle: &mut Vec<C>,
) -> Result<Vec<Cell<C>>, String> {
    let (prod, cons) = pair;
    if inputs.len() != 2 || sib.scope.contains(&prod.pivot.ok_or("deferred pivot")?) {
        return Err("deferred scope".into());
    }
    let inner = prod.pivot.ok_or("deferred pivot")?;
    let projection = [
        deferred_projection(&inputs[0], cons, inner)?,
        deferred_projection(&inputs[1], cons, inner)?,
        deferred_projection(sib, cons, inner)?,
    ];
    let mut idx = [0usize; 3];
    let size = 1usize << cons.out.len();
    let (mut pl, mut ph, mut low, mut high) =
        (C::one(bits), C::one(bits), C::one(bits), C::one(bits));
    let mut values = Vec::with_capacity(size);
    let first = cons.ids[0] == prod.dst;
    for m in 0..size {
        if m % 4096 == 0 {
            deadline(d)?
        }
        let mut branch = |positive: bool, dest: &mut C| {
            let j0 = idx[0] | if positive { projection[0].2 } else { 0 };
            let j1 = idx[1] | if positive { projection[1].2 } else { 0 };
            let a = binary_branch(
                scratch,
                &mut pl,
                &inputs[0].values[j0],
                &inputs[1].values[j1],
            );
            let b = binary_branch(
                scratch,
                &mut ph,
                &inputs[0].values[j0 | projection[0].1],
                &inputs[1].values[j1 | projection[1].1],
            );
            let pv = match (a, b) {
                (true, true) => {
                    pl.re += &ph.re;
                    pl.im += &ph.im;
                    Some(&pl)
                }
                (true, false) => Some(&pl),
                (false, true) => Some(&ph),
                _ => None,
            };
            let j2 = idx[2] | if positive { projection[2].2 } else { 0 };
            if let (Some(p), Some(s)) = (pv, &sib.values[j2]) {
                if first {
                    scratch.multiply_pair(dest, p, s)
                } else {
                    scratch.multiply_pair(dest, s, p)
                }
                true
            } else {
                false
            }
        };
        let a = branch(false, &mut low);
        let b = branch(true, &mut high);
        let result = match (a, b) {
            (true, true) => {
                low.re += &high.re;
                low.im += &high.im;
                Some(&low)
            }
            (true, false) => Some(&low),
            (false, true) => Some(&high),
            _ => None,
        };
        values.push(result.map(|x| recycle_copy(recycle, x)));
        if m + 1 < size {
            let bit = (m + 1).trailing_zeros() as usize;
            for i in 0..3 {
                idx[i] ^= projection[i].0[bit]
            }
        }
    }
    Ok(values)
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

fn execute_impl_diagnostic<const BINARY: bool>(
    fs: Vec<Factor<R>>,
    scalar: Cell<R>,
    p: &Plan,
    bits: u32,
    d: Control<'_>,
    diagnostics: &mut SolveDiagnostics,
) -> Result<Cell<C>, String> {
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
    // Keep the existing virtual replay Cost (conservative for the detached
    // producer), and leave default/legacy/M1/M2 behavior untouched.
    let pair = if BINARY
        && !cfg!(feature = "m1-last-use-reuse")
        && diagnostics.legacy_stderr
        && std::env::var("RAWMOCS_RESEARCH_DEFERRED_EE").as_deref() == Ok("1")
        && p.cost.peak.saturating_add(recycle_cap).saturating_add(4) <= LIVE
    {
        deferred_pair(p)
    } else {
        None
    };
    let mut held: Option<Vec<Factor<C>>> = None;
    for (step, op) in p.ops.iter().enumerate() {
        deadline(d)?;
        if let Some((pi, ci)) = pair {
            if step == pi {
                let bucket = op
                    .ids
                    .iter()
                    .map(|i| tables.remove(i).ok_or("deferred owner"))
                    .collect::<Result<Vec<_>, _>>()?;
                let size = 1usize << op.out.len();
                let retained = bucket.iter().map(|f| f.values.len()).sum::<usize>();
                if retained > size || held.is_some() {
                    return Err("deferred live bound".into());
                }
                cost.peak = cost.peak.max(live + size + p.extra);
                cost.width = cost.width.max(op.out.len());
                cost.work += 2 * size * bucket.len();
                if cost.work > WORK || cost.peak > LIVE || cost.width > WIDTH {
                    return Err("execution cap".into());
                }
                live = live + size - retained;
                binary_ops += 1;
                binary_visits += 2 * size;
                held = Some(bucket);
                continue;
            } else if step == ci {
                let prod = &p.ops[pi];
                let inputs = held.take().ok_or("deferred inputs missing")?;
                let sid = *op
                    .ids
                    .iter()
                    .find(|&&x| x != prod.dst)
                    .ok_or("deferred sibling")?;
                let sibling = tables.remove(&sid).ok_or("deferred sibling owner")?;
                let size = 1usize << op.out.len();
                let virtual_size = 1usize << prod.out.len();
                cost.peak = cost.peak.max(live + size + p.extra);
                cost.width = cost.width.max(op.out.len());
                cost.work += 2 * size * 2;
                if cost.work > WORK || cost.peak > LIVE || cost.width > WIDTH {
                    return Err("execution cap".into());
                }
                let values = deferred_output(
                    (prod, op),
                    &inputs,
                    &sibling,
                    bits,
                    d,
                    &mut scratch,
                    &mut recycle,
                )?;
                live = live + size - virtual_size - sibling.values.len();
                binary_ops += 1;
                binary_visits += 2 * size;
                let retained = inputs.iter().map(|f| f.values.len()).sum::<usize>();
                for f in inputs.into_iter().chain([sibling]) {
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
                eprintln!("DEFERRED_EE producer={} consumer={} gap={} virtual_slots={} retained={} evaluated={}",prod.dst,op.dst,ci-pi,virtual_size,retained,2*size);
                continue;
            }
        }
        #[allow(unused_mut)]
        let mut bucket: Vec<_> = op
            .ids
            .iter()
            .map(|i| tables.remove(i).ok_or("execution owner"))
            .collect::<Result<_, _>>()?;
        let size = 1usize << op.out.len();
        cost.peak = cost.peak.max(live + size + p.extra);
        if op.pivot.is_some() {
            cost.width = cost.width.max(op.out.len());
            cost.work += 2 * size * bucket.len();
        } else {
            cost.joins += 1;
            cost.work += 2 * size;
        }
        if cost.work > WORK || cost.peak > LIVE || cost.width > WIDTH {
            return Err("execution cap".into());
        }
        let mut indices = vec![0; bucket.len()];
        let mut pivots = vec![0; bucket.len()];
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
        if direct {
            binary_ops += 1;
            binary_visits += size * if op.pivot.is_some() { 2 } else { 1 };
            if op.pivot.is_none() {
                binary_join_visits += size;
            }
        }
        #[cfg(not(feature = "m2-buffer-reuse"))]
        let mut values = Vec::with_capacity(size);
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
            values.push(cell);
            if m + 1 < size {
                let bit = (m + 1).trailing_zeros() as usize;
                for (i, x) in indices.iter_mut().enumerate() {
                    *x ^= flips[i][bit];
                }
            }
        }
        live = live + size - bucket.iter().map(|f| f.values.len()).sum::<usize>();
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
    if held.is_some() {
        return Err("deferred owner leak".into());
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
mod deferred_ee_research_tests {
    use super::*;

    // Independent coordinate-projection traversal, ordinary materialization.
    fn reference(op: &Op, a: &Factor<C>, b: &Factor<C>, bits: u32) -> Factor<C> {
        let mut scratch = Scratch::new(bits);
        let mut values = Vec::new();
        for m in 0..1usize << op.out.len() {
            let mut branches = [None, None];
            for (positive, slot) in branches.iter_mut().enumerate() {
                let idx = |f: &Factor<C>| {
                    f.scope.iter().enumerate().fold(0, |v, (j, u)| {
                        let bit = if Some(*u) == op.pivot {
                            positive
                        } else {
                            (m >> op.out.binary_search(u).unwrap()) & 1
                        };
                        v | (bit << j)
                    })
                };
                let mut x = C::one(bits);
                if binary_branch(&mut scratch, &mut x, &a.values[idx(a)], &b.values[idx(b)]) {
                    *slot = Some(x)
                }
            }
            let [l, r] = branches;
            values.push(cadd(l, r));
        }
        Factor {
            scope: op.out.clone(),
            values,
        }
    }
    #[test]
    fn deferred_ee_preserves_support_rounding_and_zero_sign() {
        let prod = Op {
            ids: vec![0, 1],
            dst: 3,
            out: vec![1, 2],
            pivot: Some(0),
        };
        for bits in [53, 100, 432] {
            for k in 0..16 {
                let value = |j: usize| -> Cell<C> {
                    let pair = match j % 8 {
                        0 => return None,
                        1 => (-0.0, 0.0),
                        2 => (0.0, -0.0),
                        3 => (1.0, -0.0),
                        4 => (-1.0, 0.0),
                        5 => (0.0, 1.0),
                        6 => (0.37, -0.23),
                        _ => (-0.11, 0.71),
                    };
                    Some(C {
                        re: Float::with_val(bits, pair.0),
                        im: Float::with_val(bits, pair.1),
                    })
                };
                let a = Factor {
                    scope: vec![0, 1],
                    values: (0..4).map(|j| value(j + k)).collect(),
                };
                let b = Factor {
                    scope: vec![0, 2],
                    values: (0..4).map(|j| value(j * 3 + k + 1)).collect(),
                };
                let sib = Factor {
                    scope: vec![1, 2],
                    values: (0..4).map(|j| value(j * 5 + k + 2)).collect(),
                };
                let temp = reference(&prod, &a, &b, bits);
                for ids in [vec![3, 2], vec![2, 3]] {
                    let cons = Op {
                        ids,
                        dst: 4,
                        out: vec![2],
                        pivot: Some(1),
                    };
                    let expected = if cons.ids[0] == 3 {
                        reference(&cons, &temp, &sib, bits)
                    } else {
                        reference(&cons, &sib, &temp, bits)
                    };
                    let mut scratch = Scratch::new(bits);
                    let actual = deferred_output(
                        (&prod, &cons),
                        &[a.clone(), b.clone()],
                        &sib,
                        bits,
                        (Instant::now() + Duration::from_secs(5)).into(),
                        &mut scratch,
                        &mut Vec::new(),
                    )
                    .unwrap();
                    for (x, y) in actual.iter().zip(expected.values.iter()) {
                        match (x, y) {
                            (Some(x), Some(y)) => {
                                assert_eq!(x.re, y.re);
                                assert_eq!(x.im, y.im);
                                assert_eq!(x.re.is_sign_negative(), y.re.is_sign_negative());
                                assert_eq!(x.im.is_sign_negative(), y.im.is_sign_negative());
                            }
                            (None, None) => {}
                            _ => panic!("support mismatch"),
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn deferred_ee_selection_rejects_extra_scope_and_duplicate_owner() {
        let s: Vec<_> = (1..=12).collect();
        let mut a = vec![0];
        a.extend(1..=6);
        let mut b = vec![0];
        b.extend(7..=12);
        let ops = vec![
            Op {
                ids: vec![10, 11],
                dst: 20,
                out: a,
                pivot: None,
            },
            Op {
                ids: vec![12, 13],
                dst: 21,
                out: b,
                pivot: None,
            },
            Op {
                ids: vec![20, 21],
                dst: 22,
                out: s.clone(),
                pivot: Some(0),
            },
            Op {
                ids: vec![14, 15],
                dst: 23,
                out: vec![1],
                pivot: None,
            },
            Op {
                ids: vec![22, 23],
                dst: 24,
                out: (2..=12).collect(),
                pivot: Some(1),
            },
        ];
        let p = Plan {
            ops,
            cost: Cost::default(),
            extra: 0,
        };
        assert_eq!(deferred_pair(&p), Some((2, 4)));
        let mut q = p.clone();
        q.ops[4].out.push(13);
        assert!(deferred_pair(&q).is_none());
        let mut q = p.clone();
        q.ops[3].ids.push(20);
        assert!(deferred_pair(&q).is_none());
        let mut q = p.clone();
        q.ops[3].ids.push(22);
        assert!(deferred_pair(&q).is_none());
    }
}

// Every input slot is linear. Degree equality checks closure, including empty buckets.
#[cfg(test)]
fn ledger(
    scopes: Vec<Vec<usize>>,
    mut nodes: Scope,
    trace: &[(usize, Vec<usize>)],
    retained: usize,
    d: Control<'_>,
) -> Result<Plan, String> {
    d.check("certificate entry deadline")?;
    if nodes.len() > RESIDUAL_CAP {
        return Err("plan mask cap".into());
    }
    let mut degree = BTreeMap::<usize, usize>::new();
    let mut slots = Vec::new();
    let mut live = 0usize;
    for s in scopes {
        d.check("certificate scope deadline")?;
        if s.len() > WIDTH || !s.windows(2).all(|w| w[0] < w[1]) {
            return Err("scope".into());
        }
        for &u in &s {
            if u == 0 || !nodes.contains(&u) {
                return Err("domain".into());
            }
            *degree.entry(u).or_default() += 1;
        }
        live += 1 << s.len();
        if live > LIVE {
            return Err("initial size".into());
        }
        slots.push(Some(s));
    }
    let extra = retained.checked_add(live).ok_or("trace budget")?;
    let initial_peak = live.checked_add(extra).ok_or("trace budget")?;
    if initial_peak > LIVE {
        return Err("trace budget".into());
    }
    let mut cost = Cost {
        peak: initial_peak,
        ..Cost::default()
    };
    let mut ops = Vec::new();
    for (v, ids) in trace {
        d.check("certificate operation deadline")?;
        let pivot = (*v != 0).then_some(*v);
        if let Some(u) = pivot {
            if !nodes.remove(&u) || ids.len() != degree.get(&u).copied().unwrap_or(0) {
                return Err("closure".into());
            }
        } else if ids.len() != 2 {
            return Err("join arity".into());
        }
        let mut union = Scope::new();
        let mut release = 0;
        for (offset, &id) in ids.iter().enumerate() {
            if offset % 64 == 0 {
                d.check("certificate bucket deadline")?;
            }
            let s = slots
                .get_mut(id)
                .and_then(Option::take)
                .ok_or("dead slot")?;
            if pivot.is_some() && !s.contains(v) {
                return Err("wrong owner".into());
            }
            release += 1 << s.len();
            for u in s {
                *degree.get_mut(&u).expect("live") -= 1;
                if u != *v {
                    union.insert(u);
                }
            }
            if union.len() > WIDTH {
                return Err("width".into());
            }
        }
        let size = 1 << union.len();
        cost.width = cost.width.max(union.len());
        cost.peak = cost.peak.max(live + size + extra);
        if pivot.is_some() {
            let added = 2usize.checked_mul(size).and_then(|n| n.checked_mul(ids.len())).ok_or("trace budget")?;
            cost.work = cost.work.checked_add(added).ok_or("trace budget")?;
        } else {
            cost.work += 2 * size;
            cost.joins += 1
        }
        if cost.peak > LIVE || cost.work > WORK {
            return Err("trace budget".into());
        }
        live = live + size - release;
        let out: Vec<_> = union.into_iter().collect();
        for &u in &out {
            *degree.entry(u).or_default() += 1;
        }
        ops.push(Op {
            ids: ids.clone(),
            dst: slots.len(),
            out: out.clone(),
            pivot,
        });
        slots.push(Some(out));
    }
    if !nodes.is_empty() || slots.iter().flatten().any(|s| !s.is_empty()) {
        return Err("incomplete".into());
    }
    d.check("certificate final deadline")?;
    Ok(Plan { ops, cost, extra })
}

#[cfg(test)]
fn verified_zero_cut(
    fs: &[Factor<R>],
    nodes: &Scope,
    scalar: &Cell<R>,
    local: &Cost,
    trace: &[(usize, Vec<usize>)],
    d: Control<'_>,
) -> Result<Selected, String> {
    d.check("certificate verify deadline")?;
    let retained = fs.iter().map(|f| f.values.len()).sum::<usize>();
    let (f, _) = restrict(fs, scalar, &[], 0)?;
    d.check("certificate restriction deadline")?;
    let p = ledger(
        f.into_iter().map(|f| f.scope).collect(),
        nodes.clone(),
        trace,
        retained,
        d,
    )?;
    let mut c = local.clone();
    c.work += p.cost.work + retained;
    c.peak = c.peak.max(p.cost.peak);
    c.width = c.width.max(p.cost.width);
    c.joins += p.cost.joins;
    if c.work > WORK || c.peak > LIVE {
        return Err("combined budget".into());
    }
    d.check("certificate verify final deadline")?;
    Ok((vec![], vec![p], c))
}
#[test]
fn ce8_mutations() {
    let check = |s: &[(usize, Vec<usize>)]| {
        ledger(vec![vec![1], vec![1, 2], vec![2]], [1, 2, 3].into(), s, 8, ce8_control())
    };
    let ok = [(1, vec![0, 1]), (2, vec![2, 3]), (3, vec![])];
    assert_eq!(check(&ok).unwrap().cost.work, 12);
    for bad in [
        vec![0],
        vec![0, 0],
        vec![0, 2],
        vec![0, 3],
        vec![0, usize::MAX],
    ] {
        let mut a = ok.clone();
        a[0].1 = bad;
        assert!(check(&a).is_err())
    }
    assert!(check(&ok[..2]).is_err());
    let mut a = ok.clone();
    a[2].0 = 2;
    assert!(check(&a).is_err());
    assert!(check(&[(0, vec![0, 1]), (1, vec![3]), (2, vec![2, 4]), (3, vec![])]).is_ok());
    assert!(check(&[(0, vec![0]), (1, vec![1, 3]), (2, vec![2, 4]), (3, vec![])]).is_err());
    assert!(ledger(vec![(1..=20).collect()], (1..=20).collect(), &[], 1, ce8_control()).is_err());
}

#[test]
fn ce8_all_small_primal_graphs() {
    // All 1024 labelled graphs on five variables, including isolated nodes.
    for mask in 0..1024 {
        let mut fs = Vec::new();
        let mut k = 0;
        for i in 1..=5 {
            for j in i + 1..=5 {
                if (mask >> k) & 1 == 1 {
                    fs.push(Factor {
                        scope: vec![i, j],
                        values: vec![None, Some(one()), Some(one()), Some(one())],
                    });
                }
                k += 1;
            }
        }
        let nodes = (1..=5).collect();
        let scalar = Some(one());
        let local = Cost::default();
        let reference = choose(
            &fs,
            &nodes,
            &scalar,
            &local,
            (Instant::now() + Duration::from_secs(5)).into(),
        )
        .unwrap();
        assert!(reference.0.is_empty());
        let trace: Vec<_> = reference.1[0]
            .ops
            .iter()
            .map(|o| (o.pivot.unwrap_or(0), o.ids.clone()))
            .collect();
        assert_eq!(
            reference,
            verified_zero_cut(&fs, &nodes, &scalar, &local, &trace, ce8_control()).unwrap()
        );
    }
}

#[test]
fn ce8_product_boundary_rejects_oversize_residual() {
    // Independent verification must not accept a certificate outside the
    // existing plan mask cap even when the trace has zero arithmetic work.
    let nodes: Scope = (1..=RESIDUAL_CAP + 1).collect();
    let trace: Vec<_> = nodes.iter().map(|&v| (v, vec![])).collect();
    assert!(ledger(vec![], nodes, &trace, 0, ce8_control()).is_err());
}
#[test]
fn ce8_product_boundary_checks_initial_peak_without_ops() {
    // An empty plan must not bypass the same peak policy as nonempty plans.
    assert!(ledger(vec![], Scope::new(), &[], LIVE + 1, ce8_control()).is_err());
}


#[cfg(test)]
fn ce8_control() -> Control<'static> {
    (Instant::now() + Duration::from_secs(5)).into()
}

#[test]
fn ce8_expired_certificate_rejected_even_empty() {
    let expired: Control<'_> = Instant::now().into();
    let err = ledger(vec![], Scope::new(), &[], 0, expired).unwrap_err();
    assert!(err.contains("deadline"), "{err}");
}

#[test]
fn ce8_cancelled_certificate_rejected_even_empty() {
    let token = crate::CancellationToken::new();
    token.cancel();
    let d = Control { deadline: Instant::now() + Duration::from_secs(5), token: Some(&token) };
    assert_eq!(ledger(vec![], Scope::new(), &[], 0, d).unwrap_err(), "solver cancelled");
}


// Research seam only: a rejected trace may fall back to the stock planner,
// but only under the original absolute deadline and cancellation token.
#[cfg(test)]
fn ce8_verified_or_choose(
    fs: &[Factor<R>], nodes: &Scope, scalar: &Cell<R>, local: &Cost,
    trace: &[(usize, Vec<usize>)], d: Control<'_>,
) -> Result<(Selected, bool), String> {
    match verified_zero_cut(fs, nodes, scalar, local, trace, d) {
        Ok(selected) => Ok((selected, true)),
        Err(_) => {
            d.check("certificate fallback deadline")?;
            Ok((choose(fs, nodes, scalar, local, d)?, false))
        }
    }
}

#[test]
fn ce8_cancel_during_operation_stops_without_fallback() {
    let token = crate::CancellationToken::new();
    let (reached_tx, reached_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(0);
    *token.checkpoint_probe.lock().unwrap() = Some(crate::CheckpointProbe {
        reason: "certificate operation deadline", reached: reached_tx, resume: resume_rx,
    });
    let fs = vec![Factor { scope: vec![1], values: vec![Some(one()), Some((Rational::from(2), Rational::from(1)))] }];
    let nodes: Scope = [1].into();
    let scalar = Some(one());
    let local = Cost::default();
    let d = Control { deadline: Instant::now() + Duration::from_secs(10), token: Some(&token) };
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| ce8_verified_or_choose(&fs, &nodes, &scalar, &local, &[(1, vec![0])], d));
        reached_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        token.cancel();
        resume_tx.send(()).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(result.unwrap_err(), "solver cancelled");
    assert!(token.checkpoint_probe.lock().unwrap().is_none());
}

#[test]
fn ce8_wrong_trace_fallback_recomputes_original_complex_count() {
    let fs = vec![Factor { scope: vec![1, 2], values: vec![None, Some(one()), Some((Rational::from(3), Rational::from(-2))), Some(one())] }];
    let nodes: Scope = [1,2].into();
    let scalar = Some(one());
    let local = Cost::default();
    let d = ce8_control();
    let reference = choose(&fs, &nodes, &scalar, &local, d).unwrap();
    assert!(reference.0.is_empty());
    let trace: Vec<_> = reference.1[0].ops.iter().map(|o|(o.pivot.unwrap_or(0),o.ids.clone())).collect();
    let (correct, reused) = ce8_verified_or_choose(&fs, &nodes, &scalar, &local, &trace, d).unwrap();
    assert!(reused);
    assert_eq!(correct, reference);
    let (fallback, reused) = ce8_verified_or_choose(&fs, &nodes, &scalar, &local, &[(1, vec![999])], d).unwrap();
    assert!(!reused);
    assert_eq!(fallback, reference);
    for p in [correct.1, fallback.1] {
        let (f, a) = restrict(&fs, &scalar, &[], 0).unwrap();
        let value = execute(f, a, &p[0], 100, d).unwrap().unwrap();
        assert_eq!(value.re, 5);
        assert_eq!(value.im, -2);
    }
    let expired: Control<'_> = Instant::now().into();
    let err = ce8_verified_or_choose(&fs, &nodes, &scalar, &local, &[(1, vec![999])], expired).unwrap_err();
    assert!(err.contains("deadline"), "{err}");
}

// Test-only, in-memory experiment. This is a contract epoch for the exact
// signed research parent, not a cryptographic binary provenance claim.
#[cfg(test)]
const CE9_SOURCE: &str = "rawmocs-0.5.4/66110568/prejoin-verify-v1";

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ce9Binding {
    raw: String,
    bits: u32,
    source: &'static str,
    policy: (&'static str, bool, bool, bool, bool, bool, bool),
}
#[cfg(test)]
impl Ce9Binding {
    fn new(raw: &str, bits: u32) -> Self {
        Self {
            raw: raw.to_owned(), bits, source: CE9_SOURCE,
            policy: Self::current_policy(),
        }
    }
    fn current_policy() -> (&'static str, bool, bool, bool, bool, bool, bool) {
        ("prejoin-zero-cut", std::env::var("RAWMOCS_RESEARCH_DIRECT_BINARY").as_deref()!=Ok("0"),
         std::env::var("RAWMOCS_RESEARCH_DEFERRED_EE").as_deref()==Ok("1"),
         cfg!(feature="m1-last-use-reuse"), cfg!(feature="m1-peak-reuse"),
         cfg!(feature="m2-buffer-reuse"), cfg!(feature="isolated-and-research"))
    }
    fn matches(&self, raw: &str, bits: u32) -> bool {
        self.source == CE9_SOURCE && self.bits == bits && self.policy == Self::current_policy()
            && self.raw.as_bytes() == raw.as_bytes()
    }
}
#[cfg(test)]
const CE9_RAW: &str = "p cnf 6 2\nc t wmc\nc p weight 1 -2 3 0\nc p weight -3 1 -1 0\n1 2 3 4 5 6 0\n-1 -2 3 -4 5 -6 0\n";

#[test]
fn ce9_same_input_binding_rejects_separate_mutations() {
    let b = Ce9Binding::new(CE9_RAW, 100);
    assert!(b.matches(CE9_RAW, 100));
    assert!(!b.matches(&CE9_RAW.replace("-2 3 0","-2 4 0"), 100));
    assert!(!b.matches(CE9_RAW, 333));
    let mut stale = b.clone(); stale.source = "other-source";
    assert!(!stale.matches(CE9_RAW,100));
    let mut different_policy = b.clone(); different_policy.policy.1 = !different_policy.policy.1;
    assert!(!different_policy.matches(CE9_RAW,100));
}


#[cfg(test)]
struct Ce9Certificate {
    binding: Ce9Binding,
    trace: Vec<(usize, Vec<usize>)>,
}

// Test-only entry seam: parse and reconstruct the current local factors on
// every call. Reuse only the late zero-cut schedule, never old factor values.
// Same original planning sub-deadline for verify and choose fallback.
#[cfg(test)]
fn ce9_prepare<'a>(raw: &str, bits: u32, d: Control<'a>) -> Result<(Local, Control<'a>), String> {
    d.check("certificate parse deadline")?;
    let problem = crate::parse_emitted_control(raw, bits, d.token)?;
    d.check("certificate parsed deadline")?;
    let start = Instant::now();
    let pd = d.with_deadline(start + (d.deadline.saturating_duration_since(start)*2/3).min(Duration::from_secs(30)));
    let local = local_frontier(&problem, raw, pd, true, true)?;
    pd.check("certificate local deadline")?;
    Ok((local, pd))
}
#[cfg(test)]
fn ce9_capture(raw: &str, bits: u32, d: Control<'_>) -> Result<Ce9Certificate, String> {
    let ((fs,nodes,scalar,local), pd) = ce9_prepare(raw,bits,d)?;
    let (cuts,plans,_) = choose(&fs,&nodes,&scalar,&local,pd)?;
    if !cuts.is_empty() || plans.len()!=1 || nodes.is_empty() {
        return Err("not a nonempty zero-cut certificate".into());
    }
    let binding = Ce9Binding::new(raw,bits);
    let trace = plans[0].ops.iter().map(|o|(o.pivot.unwrap_or(0),o.ids.clone())).collect();
    pd.check("certificate capture deadline")?;
    Ok(Ce9Certificate{binding,trace})
}
#[cfg(test)]
fn ce9_run(raw: &str, bits: u32, cert: &Ce9Certificate, d: Control<'_>) -> Result<(Outcome,bool),String> {
    let ((fs,nodes,scalar,local),pd)=ce9_prepare(raw,bits,d)?;
    let (selected,reuse) = if cert.binding.matches(raw,bits) {
        ce8_verified_or_choose(&fs,&nodes,&scalar,&local,&cert.trace,pd)?
    } else {
        pd.check("certificate binding fallback deadline")?;
        (choose(&fs,&nodes,&scalar,&local,pd)?,false)
    };
    let (cuts,plans,_)=selected;
    let mut out = None;
    for (m,plan) in plans.iter().enumerate() {
        d.check("certificate execute deadline")?;
        let (f,s)=restrict(&fs,&scalar,&cuts,m)?;
        out=cadd(out,execute(f,s,plan,bits,d)?);
    }
    d.check("certificate final count deadline")?;
    let o=match out {
        None=>Outcome::unsat(bits),
        Some(count) if count.re.is_finite() && count.im.is_finite()=>Outcome{sat:true,count},
        _=>return Err("nonfinite prejoin".into())
    };
    Ok((o,reuse))
}
#[test]
fn ce9_actual_parsed_cnf_reuse_and_clean_binding_fallback() {
    let d=ce8_control();
    let mut cert=ce9_capture(CE9_RAW,100,d).unwrap();
    assert!(!cert.trace.is_empty());
    let check=|raw:&str,bits:u32,c:&Ce9Certificate,expected_re:i32,expected_im:i32,reused:bool| {
        let (o,r)=ce9_run(raw,bits,c,ce8_control()).unwrap();
        let p=parse_emitted(raw,bits).unwrap();
        let stock=solve(&p,raw,bits).unwrap();
        assert_eq!(r,reused);
        assert!(o.sat && stock.sat);
        assert_eq!(o.count.re,expected_re);
        assert_eq!(o.count.im,expected_im);
        assert_eq!(o.count.re,stock.count.re);
        assert_eq!(o.count.im,stock.count.im);
    };
    check(CE9_RAW,100,&cert,14,108,true);
    let changed=CE9_RAW.replace("-2 3 0","-2 4 0");
    check(&changed,100,&cert,29,139,false);
    check(CE9_RAW,333,&cert,14,108,false);
    cert.binding.source="stale-source";
    check(CE9_RAW,100,&cert,14,108,false);
    cert.binding.source=CE9_SOURCE;
    cert.binding.policy.1=!cert.binding.policy.1;
    check(CE9_RAW,100,&cert,14,108,false);
    cert.binding.policy.1=!cert.binding.policy.1;
    cert.trace[0].1=vec![usize::MAX];
    check(CE9_RAW,100,&cert,14,108,false);
    assert!(ce9_run("not DIMACS",100,&cert,ce8_control()).is_err());
    let expired:Control<'_>=Instant::now().into();
    assert!(ce9_run(CE9_RAW,100,&cert,expired).is_err());
}

// Research replay only: actual private inputs stay external to the repository.
#[test]
fn ce10_authentic_fixture_cold_reuse_and_scoped_refusal() {
    let dir = std::path::PathBuf::from(std::env::var("CE10_FIXTURE_DIR").expect("must bind archived fixtures"));
    let raw = std::fs::read_to_string(dir.join("g03.cnf")).unwrap();
    let negative = std::fs::read_to_string(dir.join("qpeexact8.cnf")).unwrap();
    let bits=333;
    let deadline=|| Control::from(Instant::now()+Duration::from_secs(10));
    let start=Instant::now();
    let cert=ce9_capture(&raw,bits,deadline()).unwrap();
    assert!(!cert.trace.is_empty());
    let capture_ns=start.elapsed().as_nanos();
    let start=Instant::now();
    let (out,reused)=ce9_run(&raw,bits,&cert,deadline()).unwrap();
    let reuse_ns=start.elapsed().as_nanos();
    let start=Instant::now();
    let p=parse_emitted(&raw,bits).unwrap();
    let stock=solve(&p,&raw,bits).unwrap();
    let stock_ns=start.elapsed().as_nanos();
    println!("G03 ops={} bits={} capture_ns={} reuse_ns={} stock_ns={} reuse={} sat={} re={} im={}",cert.trace.len(),bits,capture_ns,reuse_ns,stock_ns,reused,out.sat,out.count.re,out.count.im);
    assert!(reused && out.sat && stock.sat);
    assert_eq!(out.count.re,stock.count.re);
    assert_eq!(out.count.im,stock.count.im);
    assert_eq!(out.count.re,-32);
    assert_eq!(out.count.im,0);
    let start=Instant::now();
    match ce9_capture(&negative,bits,deadline()) {
        Err(e) => assert_eq!(e,"not a nonempty zero-cut certificate"),
        Ok(_) => panic!("expected the archived empty-residual input to refuse capture"),
    }
    let refuse_ns=start.elapsed().as_nanos();
    let start=Instant::now();
    let (out,reused)=ce9_run(&negative,bits,&cert,deadline()).unwrap();
    let fallback_ns=start.elapsed().as_nanos();
    let start=Instant::now();
    let p=parse_emitted(&negative,bits).unwrap();
    let stock=solve(&p,&negative,bits).unwrap();
    let stock_ns=start.elapsed().as_nanos();
    println!("QPEexact8 bits={} refuse_ns={} fallback_ns={} stock_ns={} reuse={} sat={} re={} im={}",bits,refuse_ns,fallback_ns,stock_ns,reused,out.sat,out.count.re,out.count.im);
    assert!(!reused && !out.sat && !stock.sat);
    assert_eq!(out.count.re,stock.count.re);
    assert_eq!(out.count.im,stock.count.im);
    assert_eq!(out.count.re,0);
    assert_eq!(out.count.im,0);
}

// Research-only: weight-only authentic fixture mutations. Strict raw skeleton
// equality (including literal IDs/line ordering), same precision and policy;
// the current local factors are always reconstructed by ce9_run.
#[cfg(test)]
fn ce12_fixture_skeleton(raw: &str) -> Option<Vec<String>> {
    raw.lines().map(|line| {
        let t: Vec<_> = line.split_whitespace().collect();
        if t.starts_with(&["c", "p", "weight"]) {
            if t.len()!=7 || t[6]!="0" {return None;}
            Some(format!("c p weight {} <value> <value> 0",t[3]))
        } else {Some(line.to_owned())}
    }).collect()
}
#[cfg(test)]
fn ce12_rebind_fixture(raw:&str,bits:u32,c:&Ce9Certificate,d:Control<'_>) -> Result<(Outcome,bool),String> {
    let a=ce12_fixture_skeleton(&c.binding.raw);
    let b=ce12_fixture_skeleton(raw);
    if a.is_none() || a!=b || c.binding.bits!=bits || c.binding.source!=CE9_SOURCE
        || c.binding.policy!=Ce9Binding::current_policy() {
        return ce9_run(raw,bits,c,d);
    }
    // Do not reuse counts/values or assume plan validity: ce9_run verifies
    // the original operations against current live factors, then executes.
    let mut bound=c.binding.clone(); bound.raw=raw.to_owned();
    let candidate=Ce9Certificate{binding:bound,trace:c.trace.clone()};
    ce9_run(raw,bits,&candidate,d)
}
#[test]
fn ce12_crossweight_authentic_g03_rebuild_and_verify() {
    let dir=std::path::PathBuf::from(std::env::var("CE10_FIXTURE_DIR").unwrap());
    let raw=std::fs::read_to_string(dir.join("g03.cnf")).unwrap(); let bits=333;
    let c=ce9_capture(&raw,bits,ce8_control()).unwrap();
    let a="c p weight 1 -1.0 0.0 0"; let b="c p weight -1 1.0 0.0 0";
    assert_eq!(raw.matches(a).count(),1);assert_eq!(raw.matches(b).count(),1);
    // Both literal weights multiplied by Gaussian integer (2+i): every
    // assignment includes exactly one of the two, so count scales exactly.
    let scaled=raw.replace(a,"c p weight 1 -2.0 -1.0 0").replace(b,"c p weight -1 2.0 1.0 0");
    let zero=raw.replace(a,"c p weight 1 0.0 0.0 0").replace(b,"c p weight -1 0.0 0.0 0");
    for (name,input,er,ei) in [("scaled",&scaled,-64,-32),("zero",&zero,0,0)] {
        assert_ne!(input,&raw); assert_eq!(ce12_fixture_skeleton(input),ce12_fixture_skeleton(&raw));
        let start=Instant::now();let (out,used)=ce12_rebind_fixture(input,bits,&c,ce8_control()).unwrap();let ns=start.elapsed().as_nanos();
        let p=parse_emitted(input,bits).unwrap();let stock=solve(&p,input,bits).unwrap();
        assert_eq!((out.sat,&out.count.re,&out.count.im),(stock.sat,&stock.count.re,&stock.count.im));assert_eq!(out.count.re,er);assert_eq!(out.count.im,ei);
        println!("CE12 {} reuse={} sat={} re={} im={} ns={}",name,used,out.sat,out.count.re,out.count.im,ns);
        if name=="scaled" {assert!(used&&out.sat);}
    }
    let mut invalid=Ce9Certificate{binding:c.binding.clone(),trace:c.trace.clone()};invalid.trace[0].1=vec![usize::MAX];
    let (out,used)=ce12_rebind_fixture(&scaled,bits,&invalid,ce8_control()).unwrap();assert!(!used&&out.sat);assert_eq!(out.count.re,-64);assert_eq!(out.count.im,-32);
    let (out,used)=ce12_rebind_fixture(&scaled,100,&c,ce8_control()).unwrap();assert!(!used&&out.sat);assert_eq!(out.count.re,-64);assert_eq!(out.count.im,-32);
    println!("CE12 invalid-certificate and changed-precision fallback exact");
}

// Research-only: actual QuPRS native parameter-pair generated independently.
#[test]
fn ce13_quprs_parameter_pair_rebuild_and_verify() {
    let dir=std::path::PathBuf::from(std::env::var("CE13_FIXTURE_DIR").unwrap());
    let a=std::fs::read_to_string(dir.join("variant1.cnf")).unwrap();
    let b=std::fs::read_to_string(dir.join("variant2.cnf")).unwrap();
    let bits=333;
    assert_ne!(a,b);
    assert_eq!(ce12_fixture_skeleton(&a),ce12_fixture_skeleton(&b));
    let t=Instant::now();
    let c=ce9_capture(&a,bits,ce8_control()).unwrap();
    let capture=u128::from(t.elapsed().as_nanos());
    let t=Instant::now();
    let (out,used)=ce12_rebind_fixture(&b,bits,&c,ce8_control()).unwrap();
    let reuse=t.elapsed().as_nanos();
    let t=Instant::now();
    let p=parse_emitted(&b,bits).unwrap();
    let stock=solve(&p,&b,bits).unwrap();
    let stock_ns=t.elapsed().as_nanos();
    println!("CE13 ops={} capture_ns={} repeat_ns={} stock_ns={} reuse={} sat={} re={} im={} exact_stock={}",c.trace.len(),capture,reuse,stock_ns,used,out.sat,out.count.re,out.count.im,out.count.re==stock.count.re&&out.count.im==stock.count.im);
    assert!(out.sat&&stock.sat);
    assert_eq!(out.count.re,stock.count.re);
    assert_eq!(out.count.im,stock.count.im);
    let mut bad=Ce9Certificate{binding:c.binding.clone(),trace:c.trace.clone()};bad.trace[0].1=vec![usize::MAX];
    let (fallback,using_bad)=ce12_rebind_fixture(&b,bits,&bad,ce8_control()).unwrap();
    assert!(!using_bad&&fallback.sat);
    assert_eq!(fallback.count.re,stock.count.re);assert_eq!(fallback.count.im,stock.count.im);
    println!("CE13 invalid current op correctly rejected; fresh fallback exact");
}
