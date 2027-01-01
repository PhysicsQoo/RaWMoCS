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
trait LocalRead {
    fn scope(&self) -> &[usize];
    fn at(&self, i: usize) -> Option<&R>;
}
impl LocalRead for Factor<R> {
    fn scope(&self) -> &[usize] { &self.scope }
    fn at(&self, i: usize) -> Option<&R> { self.values[i].as_ref() }
}
fn local_contract<'a, F: LocalRead + 'a>(
    bucket: impl Iterator<Item = &'a F> + Clone,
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
                let b = f.at(mask(f.scope(), out, m, v, positive));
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
struct IsolatedAndFactors<T = Factor<R>> {
    used: Vec<bool>,
    gone: Vec<bool>,
    factors: Vec<T>,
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
    isolated_and_factors_with(p, weights, scopes, initial, d, |scope, index, lo, hi| {
        let mut values = vec![Some(lo.clone()); 1usize << scope.len()];
        values[index] = Some(hi.clone());
        Factor { scope, values }
    })
}

// Share the exact recognizer and admission bookkeeping; only the representation
// of an already accepted factor differs in the research initializer.
#[cfg(feature = "isolated-and-research")]
fn isolated_and_factors_with<T>(
    p: &Problem,
    weights: &[[R; 2]],
    scopes: &[Vec<usize>],
    initial: usize,
    d: Control<'_>,
    mut emit: impl FnMut(Vec<usize>, usize, &R, &R) -> T,
) -> Result<IsolatedAndFactors<T>, String> {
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
        output.push(emit(scope, index, lo, hi));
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    let r82 = std::env::var_os("RAWMOCS_R82_TRACE").is_some();
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("entry", steps, None); }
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_weights", steps, None); }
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_scopes", steps, None); }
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_isolated_lower", steps, None); }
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_isolated_insert", steps, Some(r82_memory::vec_bytes(fs.iter()))); }
    // Research comparison: capture descriptors only from accepted, reduced
    // isolated factors. Stock ownership is unchanged.
    #[cfg(all(test, feature = "isolated-and-research"))]
    let mut r84 = std::env::var_os("RAWMOCS_R84_COMPARE").map(|_| r84_borrow::Audit::new(&fs));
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_clauses", steps, Some(r82_memory::vec_bytes(fs.iter()))); }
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
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_weights_insert", steps, Some(r82_memory::vec_bytes(fs.iter()))); }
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
    #[cfg(all(test, feature = "isolated-and-research"))]
    let mut r81 = if std::env::var_os("RAWMOCS_R81_TRACE").is_some() {
        println!("R81 local initializer n={} clauses={} initial_raw_slots={} fold_slots={} admission_seed={} actual_table_slots={}", p.n,p.clauses.len(),initial,fold_work,cost.peak,live);
        Some((live,live,None::<usize>))
    } else { None };
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("after_indexes", steps, Some(r82_memory::vec_bytes(tables.values()))); }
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
        #[cfg(all(test, feature = "isolated-and-research"))]
        if let Some((table_peak, modeled_contract_peak, step)) = &mut r81 {
            *table_peak=(*table_peak).max(live);
            if live+2*size > *modeled_contract_peak {
                *modeled_contract_peak=live+2*size;
                *step=Some(steps);
            }
        }
        let mut proposed = cost.clone();
        proposed.work += 2 * size * owners[v].len();
        proposed.peak = proposed.peak.max(live + 2 * size);
        proposed.width = proposed.width.max(out.len());
        if proposed.work > LOCAL_WORK || proposed.peak > LIVE {
            return Err("local budget".into());
        }
        #[cfg(all(test, feature = "isolated-and-research"))]
        if step_cap.is_none() && std::env::var_os("RAWMOCS_R77_TRACE").is_some() {
            r75_exceptional_factor::compare_first_typed_bucket(
                &owners[v], &tables, &out, v, steps,
            )?;
        }
        // The opt-in frontier prepares the entire exact result, including
        // scalar folding, before touching ownership, queue, or live costs.
        #[cfg(all(test, feature = "isolated-and-research"))]
        if let Some(audit) = &mut r84 {
            audit.check(&owners[v], &tables, &out, v, size, steps)?;
        }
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
        #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
        if r82 { r82_memory::sample("contract_output_live", steps, None); }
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
        #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
        if r82 { r82_memory::sample("before_bucket_drop", steps, None); }
        steps += 1;
        tick(&mut phase, &mut times[5]);
    }
    if PROFILE {
        tick(&mut phase, &mut times[2]);
        if diagnostics.legacy_stderr {
            eprintln!("LOCAL_PROFILE_NS init={} index={} select={} detach={} contract={} reinsert={} steps={} remaining={} work={} peak={}",times[0],times[1],times[2],times[3],times[4],times[5],steps,nodes.len(),cost.work,cost.peak);
        }
    }
    #[cfg(all(test, feature = "isolated-and-research"))]
    if let Some((table_peak, modeled_contract_peak, step)) = r81 {
        let table_peak=table_peak.max(live);
        assert_eq!(cost.peak,(initial+fold_work).max(modeled_contract_peak));
        println!("R81 local lifetime steps={} max_table_slots={} max_live_plus_2output={} step={:?} final_live={} original_cost_peak={} seed_dominates={}",steps,table_peak,modeled_contract_peak,step,live,cost.peak,initial+fold_work>=modeled_contract_peak);
    }
    #[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
    if r82 { r82_memory::sample("final_tables", steps, Some(r82_memory::vec_bytes(tables.values()))); }
    if step_cap.is_none() && nodes.len() > RESIDUAL_CAP {
        return Err("residual variable cap".into());
    }
    #[cfg(all(test, feature = "isolated-and-research"))]
    if let Some(audit) = r84 { audit.finish(&tables, steps); }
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
    #[cfg(all(test, feature = "isolated-and-research"))]
    let r78_phase = if std::env::var_os("RAWMOCS_R78_TRACE").is_some() {
        let mut units = 0usize;
        let mut exceptions = 0usize;
        let mut absent = 0usize;
        let mut unit_except = 0usize;
        let mut typed_slots = 0usize;
        for f in &fs {
            let mut n = 0usize;
            let mut f_absent = 0usize;
            for c in &f.values {
                match c {
                    None => { absent += 1; f_absent += 1; }
                    Some((re, im)) if *re == 1 && *im == 0 => units += 1,
                    Some(_) => { exceptions += 1; n += 1; }
                }
            }
            if f_absent == 0 && n == 1 {
                unit_except += 1;
                typed_slots += f.values.len();
            }
        }
        println!("R78 conversion input factors={} units={} exceptions={} none={} typed_factors={} typed_slots={} initial_ops={} first_width={} bits={}", fs.len(),units,exceptions,absent,unit_except,typed_slots,p.ops.len(),p.ops.first().map_or(0,|x|x.out.len()),bits);
        Some(Instant::now())
    } else { None };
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
    #[cfg(all(test, feature = "isolated-and-research"))]
    if let Some(t) = r78_phase {
        let present = tables.values().flat_map(|f| &f.values).filter(|x|x.is_some()).count();
        println!("R78 converted cells={} present={} mpfr_components={} conversion_ns={}",tables.values().map(|f|f.values.len()).sum::<usize>(),present,2*present,t.elapsed().as_nanos());
    }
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

#[cfg(all(test, feature = "isolated-and-research"))]
mod r75_exceptional_factor {
    use super::*;

    // Research-only representation: the verified full-support AND factor's
    // default is precisely 1+0i. Ownership/definition checks are external
    // to this local contraction prototype; never route unchecked input here.
    struct UnitExcept {
        scope: Vec<usize>,
        index: usize,
        value: R,
    }

    enum Input<'a> {
        Dense(&'a Factor<R>),
        Exceptional(&'a UnitExcept),
    }

    // Same variable order, per-row multiplication order, checked arithmetic,
    // absent support, and reduction as the existing local contraction.
    fn contract(
        bucket: &[Input<'_>],
        out: &[usize],
        pivot: usize,
    ) -> Result<(Factor<R>, usize, usize), String> {
        let mut result = Vec::with_capacity(1usize << out.len());
        let mut visits = 0;
        let mut exceptional_products = 0;
        for m in 0..(1usize << out.len()) {
            let mut pair = [None, None];
            for (i, pos) in [false, true].into_iter().enumerate() {
                let mut value = Some(one());
                for f in bucket {
                    visits += 1;
                    let next = match f {
                        Input::Dense(f) => &f.values[mask(&f.scope, out, m, pivot, pos)],
                        Input::Exceptional(f) => {
                            if mask(&f.scope, out, m, pivot, pos) != f.index {
                                // value originates from checked rmul or 1;
                                // multiplying an identity is exactly redundant.
                                continue;
                            }
                            exceptional_products += 1;
                            if let Some(x) = value.take() {
                                value = Some(rmul(&x, &f.value)?);
                            }
                            continue;
                        }
                    };
                    value = match (value, next) {
                        (Some(a), Some(b)) => Some(rmul(&a, b)?),
                        _ => None,
                    };
                    if value.is_none() {
                        break;
                    }
                }
                pair[i] = value;
            }
            let [a, b] = pair;
            result.push(radd(a, b)?);
        }
        Ok((
            reduce_axes(Factor { scope: out.to_vec(), values: result }),
            visits,
            exceptional_products,
        ))
    }

    #[test]
    #[ignore = "private source-bound fixture; explicitly opt in"]
    fn real_owned_and_bucket_exact_and_sparse_slots() {
        let raw = std::fs::read_to_string(std::env::var("RAWMOCS_R75_FIXTURE").unwrap()).unwrap();
        let pins = std::fs::read_to_string(std::env::var("RAWMOCS_R75_PINS").unwrap()).unwrap();
        let p = parse_emitted(&raw, 333).unwrap();
        let scopes = p.clauses.iter().map(|c| c.iter().map(|l| l.unsigned_abs() as usize)
            .collect::<Scope>().into_iter().collect::<Vec<_>>()).collect::<Vec<_>>();
        let mut weights = vec![[one(), one()]; p.n];
        for line in raw.lines() {
            let a: Vec<_> = line.split_whitespace().collect();
            if a.len() == 7 && a[..3] == ["c", "p", "weight"] {
                let l: i32 = a[3].parse().unwrap();
                weights[l.unsigned_abs() as usize - 1][usize::from(l > 0)] =
                    checked((decimal(a[4]).unwrap(), decimal(a[5]).unwrap())).unwrap();
            }
        }
        let d = Control::from(Instant::now() + Duration::from_secs(5));
        let dense = isolated_and_factors(&p, &weights, &scopes, 2*p.n, d).unwrap();
        assert!(dense.used.iter().all(|&x| x));
        assert_eq!(dense.factors.len(), 2);
        let mut lines = pins.lines();
        let pivot: usize = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut compact = Vec::new();
        for l in lines {
            let mut fields = l.split_whitespace();
            let z: usize = fields.next().unwrap().parse().unwrap();
            let literals = fields.map(|x| x.parse::<i32>().unwrap()).collect::<Vec<_>>();
            let scope = literals.iter().map(|l| l.unsigned_abs() as usize)
                .collect::<Scope>().into_iter().collect::<Vec<_>>();
            assert_eq!(weights[z-1][0],one());
            let index = literals.iter().filter(|&&l| l > 0)
                .fold(0, |m, l| m | 1 << scope.binary_search(&(*l as usize)).unwrap());
            compact.push(UnitExcept{scope,index,value:weights[z-1][1].clone()});
        }
        // Compare the source-derived sparse descriptor with the actual
        // native recognizer's full dense table, not a synthetic oracle.
        for (f,s) in dense.factors.iter().zip(&compact) {
            assert_eq!(f.scope,s.scope);
            for (i,c) in f.values.iter().enumerate() {
                assert_eq!(c.as_ref().unwrap().clone(),if i==s.index {s.value.clone()} else {one()});
            }
        }
        let out = compact.iter().flat_map(|f| f.scope.iter().copied())
            .filter(|&v| v!=pivot).collect::<Scope>().into_iter().collect::<Vec<_>>();
        let dense_answer=local_contract(dense.factors.iter(), &out,pivot,1<<out.len()).unwrap();
        let inputs=compact.iter().map(Input::Exceptional).collect::<Vec<_>>();
        let (answer,visits,products)=contract(&inputs,&out,pivot).unwrap();
        assert_eq!(answer,dense_answer);
        assert_eq!(answer.values.len(),256);
        assert_eq!(dense.work,512);
        assert_eq!((visits,products),(1024,4));
        println!("R75 actual local bucket: dense_payload_slots={} compact_exception_payloads={} output_cells={} visits={} exceptional_products={} identity_skips={}",dense.work,compact.len(),answer.values.len(),visits,products,visits-products);
    }

    #[test]
    fn mixed_support_numeric_zero_and_signed_weight() {
        let absent=Factor{scope:vec![1,2],values:vec![None,Some(one()),Some(one()),Some(one())]};
        let zero=UnitExcept{scope:vec![1,2],index:1,value:(Rational::from(0),Rational::from(0))};
        let signed=UnitExcept{scope:vec![1,2],index:3,value:(Rational::from(-2),Rational::from(3))};
        let materialize=|f:&UnitExcept| {
            let mut values=vec![Some(one());1<<f.scope.len()];
            values[f.index]=Some(f.value.clone());
            Factor{scope:f.scope.clone(),values}
        };
        let f0=materialize(&zero);let f1=materialize(&signed);
        let expected=local_contract([&absent,&f0,&f1].into_iter(),&[2],1,2).unwrap();
        let (actual,_,_)=contract(&[Input::Dense(&absent),Input::Exceptional(&zero),Input::Exceptional(&signed)],&[2],1).unwrap();
        assert_eq!(actual,expected);
        assert_eq!(actual.values,[Some((0.into(),0.into())),Some(((-1).into(),3.into()))]);
        assert_ne!(actual.values[0],None);
    }

    pub(super) fn compare_first_typed_bucket(
        ids: &Scope, tables: &BTreeMap<usize, Factor<R>>,
        out: &[usize], v: usize, steps: usize,
    ) -> Result<(), String> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static VISITED: AtomicBool = AtomicBool::new(false);
        let typed = ids.iter().filter(|&&i|i<738).count();
        if typed==0 || VISITED.swap(true,Ordering::Relaxed) {
            return Ok(());
        }
        let mut compact = BTreeMap::new();
        for &i in ids.iter().filter(|&&i|i<738) {
            let f=&tables[&i];
            let different=f.values.iter().enumerate().filter(|(_,c)| c.as_ref()!=Some(&one())).collect::<Vec<_>>();
            assert_eq!(different.len(),1);
            let (index,value)=different[0];
            compact.insert(i,UnitExcept{scope:f.scope.clone(),index,value:value.as_ref().unwrap().clone()});
        }
        let expected=local_contract(ids.iter().map(|id|&tables[id]),out,v,1<<out.len())?;
        let bucket=ids.iter().map(|id|match compact.get(id) {
            Some(f)=>Input::Exceptional(f), None=>Input::Dense(&tables[id])
        }).collect::<Vec<_>>();
        let (actual,visits,exceptional)=contract(&bucket,out,v)?;
        assert_eq!(actual,expected);
        let input_dense=ids.iter().filter(|&&i|i<738).map(|i|tables[i].values.len()).sum::<usize>();
        let output_exceptions=actual.values.iter().filter(|c|c.as_ref()!=Some(&one())).count();
        println!("R77 actual first typed local pivot step={} pivot={} width={} owners={} typed={} dense_typed_inputs={} exact_out_cells={} out_not_unit={} visits={} exception_products={}",
                 steps,v,out.len(),ids.len(),typed,input_dense,actual.values.len(),output_exceptions,visits,exceptional);
        Ok(())
    }

    #[test]
    #[ignore = "private original QWalk5 fixture; explicitly opt in"]
    fn qwalk5_native_local_route_exposure() {
        let raw = std::fs::read_to_string(std::env::var("RAWMOCS_R77_FIXTURE").unwrap()).unwrap();
        let p=parse_emitted(&raw,333).unwrap();
        let d=Control::from(Instant::now()+Duration::from_secs(15));
        let start=Instant::now();
        match local_frontier_probe::<true,true>(&p,&raw,d,true,true,None) {
            Ok((fs,nodes,_,cost)) => println!("R77 local status=success residual={} factors={} live={} width={} work={} peak={} elapsed_ns={}",nodes.len(),fs.len(),fs.iter().map(|f| f.values.len()).sum::<usize>(),cost.width,cost.work,cost.peak,start.elapsed().as_nanos()),
            Err(e) => println!("R77 local status=refused reason={e} elapsed_ns={}",start.elapsed().as_nanos()),
        }
    }

    #[test]
    #[ignore = "private original QWalk5 fixture; explicitly opt in"]
    fn qwalk5_native_initializer_and_first_contraction() {
        let raw = std::fs::read_to_string(std::env::var("RAWMOCS_R77_FIXTURE").unwrap()).unwrap();
        let pins = std::fs::read_to_string(std::env::var("RAWMOCS_R77_PINS").unwrap()).unwrap();
        let p = parse_emitted(&raw, 333).unwrap();
        let mut weights = vec![[one(), one()]; p.n];
        for line in raw.lines() {
            let a: Vec<_> = line.split_whitespace().collect();
            if a.len() == 7 && a[..3] == ["c", "p", "weight"] {
                let l: i32 = a[3].parse().unwrap();
                weights[l.unsigned_abs() as usize - 1][usize::from(l > 0)] =
                    checked((decimal(a[4]).unwrap(), decimal(a[5]).unwrap())).unwrap();
            }
        }
        let d = Control::from(Instant::now() + Duration::from_secs(15));
        let init = Instant::now();
        let (fs, nodes, _, cost) = local_frontier_probe::<false, true>(
            &p, &raw, d, true, true, Some(0)
        ).unwrap();
        let init_ns = init.elapsed().as_nanos();
        let conversion = Instant::now();
        let mut compact = Vec::new();
        for l in pins.lines() {
            let mut fields = l.split_whitespace();
            let z: usize = fields.next().unwrap().parse().unwrap();
            let literals = fields.map(|x| x.parse::<i32>().unwrap()).collect::<Vec<_>>();
            let scope = literals.iter().map(|l| l.unsigned_abs() as usize)
                .collect::<Scope>().into_iter().collect::<Vec<_>>();
            assert_eq!(weights[z-1][0],one());
            let index = literals.iter().filter(|&&l| l > 0)
                .fold(0, |m, l| m | 1 << scope.binary_search(&(*l as usize)).unwrap());
            compact.push(UnitExcept{scope,index,value:weights[z-1][1].clone()});
        }
        let conversion_ns = conversion.elapsed().as_nanos();
        assert_eq!(compact.len(), 738);
        let mut cells = 0;
        for (f,s) in fs.iter().zip(&compact) {
            assert_eq!(f.scope,s.scope);
            for (i,c) in f.values.iter().enumerate() {
                assert_eq!(c.as_ref().unwrap().clone(),if i==s.index {s.value.clone()} else {one()});
                cells += 1;
            }
        }
        assert_eq!(cells,29680);
        let key = |v:usize| {
            let ids=fs.iter().enumerate().filter_map(|(i,f)|f.scope.contains(&v).then_some(i)).collect::<Vec<_>>();
            let neighbors=ids.iter().flat_map(|i|fs[*i].scope.iter().copied())
                .filter(|&u|u!=v).collect::<Scope>();
            (neighbors.len(),ids.len(),usize::MAX-v)
        };
        let pivot = usize::MAX - nodes.iter().map(|&v|key(v)).min().unwrap().2;
        let owners=fs.iter().enumerate().filter_map(|(i,f)|f.scope.contains(&pivot).then_some(i))
            .collect::<Vec<_>>();
        let out=owners.iter().flat_map(|&i|fs[i].scope.iter().copied())
            .filter(|&v|v!=pivot).collect::<Scope>().into_iter().collect::<Vec<_>>();
        let typed = owners.iter().filter(|&&i|i<compact.len()).count();
        let max_width=if nodes.len()>RESIDUAL_CAP{6}else{4};
        println!("R77 native init nodes={} factors={} helper_slots={} exceptions={} stock_cost_work={} modeled_peak={} live_cells={} init_ns={} descriptor_build_ns={} pivot={} pivot_width={} owners={} typed_owners={} local_eligible={}",
                 nodes.len(),fs.len(),cells,compact.len(),cost.work,cost.peak,
                 fs.iter().map(|f|f.values.len()).sum::<usize>(),init_ns,conversion_ns,pivot,out.len(),owners.len(),typed,out.len()<=max_width);
        if out.len()<=max_width {
            let expected=local_contract(owners.iter().map(|&i| &fs[i]), &out,pivot,1<<out.len()).unwrap();
            let bucket=owners.iter().map(|&i| if i<compact.len(){Input::Exceptional(&compact[i])}else{Input::Dense(&fs[i])}).collect::<Vec<_>>();
            let (actual,visits,exceptional)=contract(&bucket,&out,pivot).unwrap();
            assert_eq!(actual,expected);
            println!("R77 actual selected first local bucket exact: output_cells={} visits={} exceptional_products={} typed_owners={}",actual.values.len(),visits,exceptional,typed);
        }
    }
}

#[cfg(all(test, feature = "isolated-and-research"))]
mod r78_qwalk_execution {
    use super::*;
    #[test]
    #[ignore = "private original QWalk5 source, explicit opt-in"]
    fn qwalk5_stock_prejoin_end_to_end_exposure() {
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let bits=333;
        let p=parse_emitted(&raw,bits).unwrap();
        let mut diagnostic=SolveDiagnostics::legacy();
        let start=Instant::now();
        let d=Control::from(start+Duration::from_secs(45));
        match solve_diagnostic(&p,&raw,bits,d,false,&mut diagnostic) {
            Ok(out) => println!("R78 stock success sat={} real={} imag={} elapsed_ns={} diagnostic={:?}",out.sat,out.count.re,out.count.im,start.elapsed().as_nanos(),diagnostic),
            Err(e) => println!("R78 stock refused reason={} elapsed_ns={} diagnostic={:?}",e,start.elapsed().as_nanos(),diagnostic),
        }
    }
}

#[cfg(all(test, feature = "isolated-and-research"))]
mod r79_compact_first_consumer {
    use super::*;
    enum Stored {
        Dense(Factor<C>),
        UnitExcept { scope: Vec<usize>, index: usize, exception: Cell<C> },
    }
    impl Stored {
        fn scope(&self) -> &[usize] {
            match self { Self::Dense(f) => &f.scope, Self::UnitExcept { scope, .. } => scope }
        }
        fn get<'a>(&'a self, i: usize, unit: &'a Cell<C>) -> &'a Cell<C> {
            match self {
                Self::Dense(f) => &f.values[i],
                Self::UnitExcept { index, exception, .. } => if i == *index { exception } else { unit },
            }
        }
    }
    fn compact(f: &Factor<R>, bits: u32) -> Stored {
        let mut exception = None;
        let mut eligible = true;
        for (i, c) in f.values.iter().enumerate() {
            match c {
                None => { eligible = false; break; },
                Some((a, b)) if *a == 1 && *b == 0 => {},
                Some(_) if exception.is_none() => exception = Some(i),
                Some(_) => { eligible = false; break; },
            }
        }
        if eligible {
            if let Some(i) = exception {
                return Stored::UnitExcept { scope: f.scope.clone(), index: i, exception: mpfr(f.values[i].clone(), bits) };
            }
        }
        Stored::Dense(Factor { scope: f.scope.clone(), values: f.values.iter().cloned().map(|v| mpfr(v, bits)).collect() })
    }
    fn index(scope: &[usize], op: &Op, m: usize, positive: bool) -> usize {
        scope.iter().enumerate().fold(0, |a,(i,v)| {
            let b = if Some(*v)==op.pivot { positive } else { m & (1<<op.out.binary_search(v).unwrap()) != 0 };
            a | (usize::from(b)<<i)
        })
    }
    fn consume(bucket: &[Stored], op: &Op, bits: u32, d: Control<'_>) -> Result<Vec<Cell<C>>,String> {
        let unit=Some(C::one(bits));
        let mut scratch=Scratch::new(bits);
        let mut values=Vec::with_capacity(1<<op.out.len());
        for m in 0..1<<op.out.len() {
            if m%4096==0 { deadline(d)?; }
            let mut branch=|pos:bool| -> Cell<C> {
                let mut x=C::one(bits);
                if bucket.len()==2 {
                    let a=bucket[0].get(index(bucket[0].scope(),op,m,pos),&unit);
                    let b=bucket[1].get(index(bucket[1].scope(),op,m,pos),&unit);
                    return binary_branch(&mut scratch,&mut x,a,b).then_some(x);
                }
                for f in bucket {
                    let y=f.get(index(f.scope(),op,m,pos),&unit).as_ref()?;
                    scratch.multiply(&mut x,y);
                }
                Some(x)
            };
            let a=branch(false);
            let b=if op.pivot.is_some(){branch(true)} else{None};
            values.push(cadd(a,b));
        }
        Ok(values)
    }
    fn equal(a:&Cell<C>,b:&Cell<C>)->bool{
        match (a,b) {
            (None,None)=>true,
            (Some(a),Some(b))=>a.re==b.re && a.im==b.im
            && a.re.prec()==b.re.prec() && a.im.prec()==b.im.prec()
            && a.re.is_sign_negative()==b.re.is_sign_negative()
            && a.im.is_sign_negative()==b.im.is_sign_negative(),
            _=>false
        }
    }
    #[test]
    #[ignore = "private exact QWalk5 fixture; explicit opt-in"]
    fn qwalk_first_native_consumer_compact_payload() {
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let bits=333;
        let p=parse_emitted(&raw,bits).unwrap();
        let d=Control::from(Instant::now()+Duration::from_secs(15));
        let mut diagnostics=SolveDiagnostics::legacy();
        let (fs,nodes,scalar,local)=local_frontier_diagnostic::<false,true>(&p,&raw,d,LocalPolicy{incremental:true,widen:true,step_cap:None,stop_at_bit_cap:false},&mut diagnostics).unwrap();
        let (cuts,plans,_)=choose(&fs,&nodes,&scalar,&local,d).unwrap();
        assert!(cuts.is_empty());
        let (fs,_)=restrict(&fs,&scalar,&cuts,0).unwrap();
        let is_typed=|f:&Factor<R>| f.values.iter().all(Option::is_some)
            && f.values.iter().filter(|c| c.as_ref().is_some_and(|(a,b)| *a!=1 || *b!=0)).count()==1;
        let first=&plans[0].ops[0];
        println!("R79 first planned op ids={:?} typed_initial={}", first.ids, first.ids.iter().filter(|&&i| i<fs.len() && is_typed(&fs[i])).count());
        // Select the earliest actual consumer with only initial operands and
        // at least one typed operand. Never reconstruct generated factors.
        let (step,op)=plans[0].ops.iter().enumerate().find(|(_,op)| {
            op.ids.iter().all(|&i|i<fs.len()) && op.ids.iter().any(|&i|is_typed(&fs[i]))
        }).expect("no typed initial-only consumer");
        let raw_inputs=op.ids.iter().map(|&i| &fs[i]).collect::<Vec<_>>();
        let dense_start=Instant::now();
        let dense=raw_inputs.iter().map(|f| Stored::Dense(Factor {scope:f.scope.clone(),values:f.values.iter().cloned().map(|v|mpfr(v,bits)).collect()})).collect::<Vec<_>>();
        let dense_ns=dense_start.elapsed().as_nanos();
        let compact_start=Instant::now();
        let typed=raw_inputs.iter().map(|f| compact(f,bits)).collect::<Vec<_>>();
        let compact_ns=compact_start.elapsed().as_nanos();
        let mut typed_cells=1usize; // shared unit, allocated once by consumer
        let mut ntyped=0;
        for f in &typed {
            match f {
                Stored::Dense(f)=>typed_cells+=f.values.iter().filter(|v|v.is_some()).count(),
                Stored::UnitExcept{..}=>{ntyped+=1;typed_cells+=1;}
            }
        }
        let dense_cells=raw_inputs.iter().flat_map(|f|&f.values).filter(|v|v.is_some()).count();
        assert!(ntyped>0);
        let a_start=Instant::now();
        let a=consume(&dense,op,bits,d).unwrap();
        let a_ns=a_start.elapsed().as_nanos();
        let b_start=Instant::now();
        let b=consume(&typed,op,bits,d).unwrap();
        let b_ns=b_start.elapsed().as_nanos();
        assert_eq!(a.len(),b.len());
        assert!(a.iter().zip(&b).all(|(a,b)|equal(a,b)));
        // Numeric zero is present; absence must remain dense.
        let z=Factor{scope:vec![1],values:vec![Some(one()),Some((Rational::from(0),Rational::from(0)))]};
        let absent=Factor{scope:vec![1],values:vec![Some(one()),None]};
        assert!(matches!(compact(&z,bits),Stored::UnitExcept{..}));
        assert!(matches!(compact(&absent,bits),Stored::Dense(_)));
        let (kept,scalar)=restrict(&[z.clone()],&Some(one()),&[1],1).unwrap();
        assert!(kept.is_empty() && scalar==z.values[1]);
        let (excluded,scalar)=restrict(&[z],&Some(one()),&[1],0).unwrap();
        assert!(excluded.is_empty() && scalar==Some(one()));
        println!("R79 earliest typed initial-only op step={} ids={:?} pivot={:?} width={} typed={} dense_mpfr_cells={} compact_mpfr_cells={} exact_out={} dense_convert_ns={} compact_convert_ns={} dense_consume_ns={} compact_consume_ns={}",step,op.ids,op.pivot,op.out.len(),ntyped,dense_cells,typed_cells,a.len(),dense_ns,compact_ns,a_ns,b_ns);
    }
}

#[cfg(all(test, feature = "isolated-and-research"))]
mod r80_initial_typed_lifetime {
    use super::*;
    #[test]
    #[ignore = "private QWalk5 fixture; explicit opt-in"]
    fn qwalk_initial_typed_lifetime_peak_bound() {
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let bits=333;
        let p=parse_emitted(&raw,bits).unwrap();
        let d=Control::from(Instant::now()+Duration::from_secs(15));
        let mut diagnostics=SolveDiagnostics::legacy();
        let (fs,nodes,scalar,local)=local_frontier_diagnostic::<false,true>(&p,&raw,d,LocalPolicy{incremental:true,widen:true,step_cap:None,stop_at_bit_cap:false},&mut diagnostics).unwrap();
        let (cuts,plans,chosen)=choose(&fs,&nodes,&scalar,&local,d).unwrap();
        assert!(cuts.is_empty() && plans.len()==1);
        let (fs,_)=restrict(&fs,&scalar,&cuts,0).unwrap();
        let plan=&plans[0];
        // Counts model table slots, not actual MPFR allocations/RSS.
        // Each typed initial factor has one payload, plus one global shared
        // identity. Intermediate output sizes and original extra remain dense.
        let mut slots = BTreeMap::<usize,(usize,usize)>::new();
        let mut typed=0;
        for (i,f) in fs.iter().enumerate() {
            let n=f.values.len();
            let is_typed=f.values.iter().all(Option::is_some)
                && f.values.iter().filter(|c|c.as_ref().is_some_and(|(a,b)|*a!=1||*b!=0)).count()==1;
            if is_typed {typed+=1;}
            slots.insert(i,(n,if is_typed {n-1}else{0}));
        }
        let mut live:usize=slots.values().map(|x|x.0).sum();
        let mut saved:usize=slots.values().map(|x|x.1).sum();
        let initial_saved=saved;
        let mut dense_peak=live+plan.extra;
        let mut compact_peak=live+plan.extra-saved+1;
        let mut dense_step=None;
        let mut compact_step=None;
        let mut saved_at_dense_peak=saved;
        let mut last_typed=None;
        let mut area:u128=0;
        let mut trace=Vec::new();
        for (step,op) in plan.ops.iter().enumerate() {
            deadline(d).unwrap();
            let output=1usize<<op.out.len();
            let dense=live+output+plan.extra;
            let compact=dense-saved+1; // shared unit charged even after last typed factor
            if dense>dense_peak {dense_peak=dense;dense_step=Some(step);saved_at_dense_peak=saved;}
            if compact>compact_peak {compact_peak=compact;compact_step=Some(step);}
            area+=saved as u128;
            trace.push((step,dense,compact,saved));
            for i in &op.ids {
                let (n,s)=slots.remove(i).expect("duplicate/nonexistent live owner");
                live-=n; saved-=s;
                if s>0 {last_typed=Some(step);}
            }
            assert!(slots.insert(op.dst,(output,0)).is_none());
            live+=output;
        }
        assert_eq!(dense_peak,plan.cost.peak);
        assert_eq!(saved,0);
        assert_eq!(dense_peak.max(local.peak),chosen.peak);
        assert_eq!(initial_saved,28917);
        let dense_combined=dense_peak.max(local.peak);
        let compact_combined=compact_peak.max(local.peak);
        println!("R80 typed_initial={} initial_saved={} extra={} local_peak={} plan_ops={} dense_peak={} dense_step={:?} ideal_compact_peak={} compact_step={:?} saved_at_dense_peak={} last_typed_step={:?} slot_step_area={} dense_combined={} ideal_compact_combined={} recycle_cap={}",typed,initial_saved,plan.extra,local.peak,plan.ops.len(),dense_peak,dense_step,compact_peak,compact_step,saved_at_dense_peak,last_typed,area,dense_combined,compact_combined,32_768.min(LIVE.saturating_sub(plan.cost.peak)));
        let path=std::env::var("RAWMOCS_R80_TRACE").unwrap();
        let mut rows=String::from("step,dense_slots,ideal_compact_slots,initial_typed_slots_saved\n");
        for (i,a,b,s) in trace {rows.push_str(&format!("{i},{a},{b},{s}\n"));}
        std::fs::write(path,rows).unwrap();
    }
}


#[cfg(all(test, feature = "isolated-and-research"))]
mod r81_local_peak_attribution {
    use super::*;
    #[test]
    #[ignore = "private exact fixture; explicitly opt in"]
    fn qwalk_local_peak_admission_seed_vs_table_lifetime() {
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let p=parse_emitted(&raw,333).unwrap();
        let d=Control::from(Instant::now()+Duration::from_secs(15));
        let mut diagnostic=SolveDiagnostics::legacy();
        let (fs,nodes,_,cost)=local_frontier_diagnostic::<false,true>(&p,&raw,d,LocalPolicy{incremental:true,widen:true,step_cap:None,stop_at_bit_cap:false},&mut diagnostic).unwrap();
        assert_eq!(nodes.len(),36);
        assert_eq!(cost.peak,104524);
        assert_eq!(fs.iter().map(|f|f.values.len()).sum::<usize>(),29826);
    }
}

#[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
mod r82_memory {
    use super::*;
    // Vec capacity measures inline element storage, not heap allocations
    // owned by Rational/GMP; Linux smaps reports process-wide resident bytes.
    pub(super) fn vec_bytes<'a>(fs: impl Iterator<Item = &'a Factor<R>>) -> usize {
        fs.map(|f| f.values.capacity() * std::mem::size_of::<Cell<R>>()
            + f.scope.capacity() * std::mem::size_of::<usize>()).sum()
    }
    fn kib(s: &str, field: &str) -> u64 {
        s.lines().find_map(|line| line.strip_prefix(field))
            .and_then(|v| v.split_whitespace().next()).unwrap().parse().unwrap()
    }
    pub(super) fn sample(phase: &str, step: usize, bytes: Option<usize>) {
        if std::env::var_os("RAWMOCS_R82_TRACE").is_none() { return; }
        let smaps = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        println!("R82MEM,{phase},{step},{},{},{},{},{}",
            kib(&smaps,"Rss:"),kib(&smaps,"Private_Dirty:"),
            kib(&status,"VmHWM:"),bytes.unwrap_or(0),std::mem::size_of::<Cell<R>>());
    }
    #[test]
    #[ignore = "private exact fixture; Linux read-only process memory sampling"]
    fn qwalk_actual_local_memory_phases() {
        sample("test_start",0,None);
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let p=parse_emitted(&raw,333).unwrap();
        sample("parsed",0,None);
        let mut diagnostic=SolveDiagnostics::legacy();
        let (fs,nodes,_,cost)=local_frontier_diagnostic::<false,true>(&p,&raw,
            Control::from(Instant::now()+Duration::from_secs(15)),
            LocalPolicy{incremental:true,widen:true,step_cap:None,stop_at_bit_cap:false},
            &mut diagnostic).unwrap();
        assert_eq!(nodes.len(),36);
        assert_eq!(cost.peak,104524);
        assert_eq!(fs.iter().map(|f|f.values.len()).sum::<usize>(),29826);
        sample("returned",55,Some(vec_bytes(fs.iter())));
        drop(fs);
        sample("dropped",55,None);
    }
}

#[cfg(all(test, feature = "isolated-and-research", target_os = "linux"))]
mod r83_compact_initializer {
    use super::*;
    struct Compact {
        scope: Vec<usize>,
        index: usize,
        lo: R,
        hi: R,
    }
    impl Compact {
        fn at(&self, i: usize) -> &R {
            if i == self.index { &self.hi } else { &self.lo }
        }
    }
    fn compact(scope: Vec<usize>, index: usize, lo: &R, hi: &R) -> Compact {
        Compact { scope, index, lo: lo.clone(), hi: hi.clone() }
    }
    #[test]
    #[ignore = "private source-authenticated fixtures; isolated lowering stage only"]
    fn paired_compact_initializer() {
        let mode=std::env::var("RAWMOCS_R83_MODE").unwrap();
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let p=parse_emitted(&raw,333).unwrap();
        // Use the same local exact weight and sorted-scope semantics;
        // the original recognizer is invoked rather than reconstructed.
        let mut weights=vec![[one(),one()];p.n];
        for line in raw.lines() {
            let a:Vec<_>=line.split_whitespace().collect();
            if a.len()==7 && a[..3]==["c","p","weight"] {
                let l:i32=a[3].parse().unwrap();
                weights[l.unsigned_abs() as usize-1][usize::from(l>0)]=
                    checked((decimal(a[4]).unwrap(),decimal(a[5]).unwrap())).unwrap();
            }
        }
        let scopes:Vec<Vec<usize>>=p.clauses.iter().map(|c|
            c.iter().map(|l|l.unsigned_abs() as usize).collect::<Scope>()
                .into_iter().collect()).collect();
        let initial=2*p.n+scopes.iter().map(|s|1usize<<s.len()).sum::<usize>();
        assert!(p.clauses.len()<=16000 && scopes.iter().all(|s|s.len()<=9) && initial<=LIVE);
        let d=Control::from(Instant::now()+Duration::from_secs(15));
        r82_memory::sample("r83_before",0,None);
        let started=Instant::now();
        if mode=="stock" {
            let result=isolated_and_factors(&p,&weights,&scopes,initial,d).unwrap();
            let elapsed=started.elapsed().as_nanos();
            let slots:usize=result.factors.iter().map(|f|f.values.len()).sum();
            assert_eq!(slots,result.work);
            println!("R83,{mode},{},{},{},{elapsed}",result.factors.len(),result.work,slots);
            r82_memory::sample("r83_after",0,Some(r82_memory::vec_bytes(result.factors.iter())));
            std::hint::black_box(&result);
        } else if mode=="compact" {
            let result=isolated_and_factors_with(&p,&weights,&scopes,initial,d,compact).unwrap();
            let elapsed=started.elapsed().as_nanos();
            let logical=result.factors.iter().map(|f|1usize<<f.scope.len()).sum::<usize>();
            assert_eq!(logical,result.work);
            let n=result.factors.len();
            println!("R83,{mode},{n},{},{},{elapsed}",result.work,2*n);
            let inline=result.factors.capacity()*std::mem::size_of::<Compact>()
                +result.factors.iter().map(|f|f.scope.capacity()*std::mem::size_of::<usize>()).sum::<usize>();
            r82_memory::sample("r83_after",0,Some(inline));
            std::hint::black_box(&result);
        } else if mode=="verify" {
            let stock=isolated_and_factors(&p,&weights,&scopes,initial,d).unwrap();
            let packed=isolated_and_factors_with(&p,&weights,&scopes,initial,d,compact).unwrap();
            assert_eq!(stock.used,packed.used);
            assert_eq!(stock.gone,packed.gone);
            assert_eq!(stock.work,packed.work);
            assert_eq!(stock.factors.len(),packed.factors.len());
            let mut checked=0;
            for (dense,c) in stock.factors.iter().zip(&packed.factors) {
                assert_eq!(dense.scope,c.scope);
                for (i,value) in dense.values.iter().enumerate() {
                    assert_eq!(value.as_ref(),Some(c.at(i)));
                    checked+=1;
                }
            }
            // Exact zeros are still supported cells, not absent support.
            let z=(Rational::from(0),Rational::from(0));
            let one=one();
            let c=compact(vec![1,2],2,&z,&one);
            assert_eq!(c.at(0),&z); assert_eq!(c.at(2),&one);
            println!("R83,verify,{},{},{}",stock.factors.len(),stock.work,checked);
        } else { panic!("unknown R83 mode"); }
    }
}

#[cfg(all(test, feature = "isolated-and-research"))]
mod r84_borrow {
    use super::*;
    struct Compact { scope: Vec<usize>, index: usize, lo: R, hi: R }
    impl Compact {
        fn from_accepted(f: &Factor<R>) -> Option<Self> {
            if f.scope.len() < 4 { return None; }
            let a = f.values.first()?.as_ref()?;
            // After reduction, exactly one exceptional value. A first-cell
            // exception is recognized from the second cell instead.
            let b = f.values.get(1)?.as_ref()?;
            let lo = if a == b { a } else if f.values.get(2)?.as_ref()? == a { a } else { b };
            let mut exceptional = f.values.iter().enumerate().filter(|(_,v)| v.as_ref()!=Some(lo));
            let (index, hi) = exceptional.next()?;
            let hi = hi.as_ref()?;
            if exceptional.next().is_some() { return None; }
            Some(Self {scope:f.scope.clone(),index,lo:lo.clone(),hi:hi.clone()})
        }
    }
    enum Read<'a> { Dense(&'a Factor<R>), Compact(&'a Compact) }
    impl LocalRead for Read<'_> {
        fn scope(&self)->&[usize] { match self {Self::Dense(f)=>&f.scope,Self::Compact(f)=>&f.scope} }
        fn at(&self,i:usize)->Option<&R> {match self {Self::Dense(f)=>f.values[i].as_ref(),Self::Compact(f)=>Some(if i==f.index{&f.hi}else{&f.lo})}}
    }
    pub(super) struct Audit {
        initial: usize, initial_slots: usize, active: BTreeMap<usize,Compact>,
        consumed: usize, consumed_slots: usize, touched: usize, output_slots: usize,
        max_bucket: usize,
    }
    impl Audit {
        pub(super) fn new(fs:&[Factor<R>])->Self {
            let active:BTreeMap<_,_>=fs.iter().enumerate().filter_map(|(i,f)|Compact::from_accepted(f).map(|c|(i,c))).collect();
            let initial_slots=active.keys().map(|i|fs[*i].values.len()).sum();
            Self{initial:active.len(),initial_slots,active,consumed:0,consumed_slots:0,touched:0,output_slots:0,max_bucket:0}
        }
        pub(super) fn check(&mut self, ids:&Scope, tables:&BTreeMap<usize,Factor<R>>,out:&[usize],v:usize,size:usize,step:usize)->Result<(),String>{
            let hits=ids.iter().filter(|id|self.active.contains_key(id)).count();
            if hits==0{return Ok(());}
            let mixed:Vec<_>=ids.iter().map(|id|self.active.get(id).map_or(Read::Dense(&tables[id]),Read::Compact)).collect();
            // One implementation, identical order, exact arithmetic and cap.
            let dense=local_contract(ids.iter().map(|id|&tables[id]),out,v,size);
            let borrowed=local_contract(mixed.iter(),out,v,size);
            assert_eq!(borrowed,dense,"local step {step}, pivot {v}");
            let result=borrowed?;
            self.touched+=1;
            self.output_slots+=result.values.len();
            self.max_bucket=self.max_bucket.max(hits);
            for id in ids {
                if self.active.remove(id).is_some(){self.consumed+=1;self.consumed_slots+=tables[id].values.len();}
            }
            Ok(())
        }
        pub(super) fn finish(self,tables:&BTreeMap<usize,Factor<R>>,steps:usize){
            let remaining_slots:usize=self.active.keys().map(|id|tables[id].values.len()).sum();
            assert_eq!(self.initial,self.consumed+self.active.len());
            assert_eq!(self.initial_slots,self.consumed_slots+remaining_slots);
            println!("R84 steps={steps} initial={} slots={} consumed={} consumed_slots={} remaining={} remaining_slots={} touched_buckets={} output_slots={} max_bucket={}",self.initial,self.initial_slots,self.consumed,self.consumed_slots,self.active.len(),remaining_slots,self.touched,self.output_slots,self.max_bucket);
        }
    }
    #[test]
    fn borrowed_support_and_bit_cap_match(){
        let mut values=vec![Some(one());16]; values[0]=Some((0.into(),0.into()));
        let f=Factor{scope:vec![1,2,3,4],values};
        let c=Compact::from_accepted(&f).unwrap();
        assert_eq!(c.index,0);
        let absent=Factor{scope:vec![1],values:vec![None,Some(one())]};
        let dense = local_contract([&f,&absent].into_iter(),&[2,3,4],1,8);
        let packed = local_contract([Read::Compact(&c),Read::Dense(&absent)].iter(),&[2,3,4],1,8);
        assert_eq!(dense,packed);
        let huge=Factor{scope:vec![1],values:vec![Some((Rational::from(Integer::from(1)<<EXACT_BITS),0.into()));2]};
        let dense=local_contract([&f,&huge].into_iter(),&[2,3,4],1,8);
        let packed=local_contract([Read::Compact(&c),Read::Dense(&huge)].iter(),&[2,3,4],1,8);
        assert_eq!(dense,packed);
        assert_eq!(dense.unwrap_err(),"exact local bit cap");
        let mut constant=f.clone();constant.values=vec![Some(one());16];
        assert!(Compact::from_accepted(&constant).is_none());
        let mut low=f.clone();low.scope=vec![1,2];low.values.truncate(4);
        assert!(Compact::from_accepted(&low).is_none());
    }
    #[test]
    #[ignore="private original fixture; exact paired local contractions, no full solve"]
    fn replay_actual_local_trajectory(){
        let raw=std::fs::read_to_string(std::env::var("RAWMOCS_R78_FIXTURE").unwrap()).unwrap();
        let p=parse_emitted(&raw,333).unwrap();
        let mut diagnostic=SolveDiagnostics::legacy();
        let (fs,nodes,scalar,cost)=local_frontier_diagnostic::<false,true>(&p,&raw,
            Control::from(Instant::now()+Duration::from_secs(15)),
            LocalPolicy{incremental:true,widen:true,step_cap:None,stop_at_bit_cap:false},
            &mut diagnostic).unwrap();
        assert_eq!(nodes.len(),36);
        assert_eq!(cost.peak,104524);
        assert_eq!(fs.iter().map(|f|f.values.len()).sum::<usize>(),29826);
        assert!(scalar.is_some());
    }
}
