//! Exact-local elimination and bounded prejoin contraction.
//! Source-pinned kernel: 379b47242cbd9b4a1e597afc6377cbaf0ac13bce, factor_prejoin.rs.
//! Diagnostic command surface removed; numerical/planner kernel unchanged.
#[cfg(test)]
use crate::parse_emitted;
use crate::{CancellationToken, Control, FrontierStop, Outcome, PrejoinStats, Problem, SolveDiagnostics, C};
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
/// Research opt-in: independent of isolated weighted-AND contraction. Match
/// bounded scope subsets, multiply exact rationals transactionally, and keep
/// the same residual, local-work, live-table, and exact-bit admission limits.
fn ingress_subset(
    mut fs: Vec<Factor<R>>, work: &mut usize, d: Control<'_>,
) -> Result<Vec<Factor<R>>, String> {
    let before = fs.len();
    fs.sort_by_key(|f| std::cmp::Reverse(f.scope.len()));
    let mut groups: Vec<Factor<R>> = Vec::with_capacity(fs.len());
    let mut comparisons = 0usize;
    let mut merges = 0usize;
    let mut spills = 0usize;
    for f in fs {
        deadline(d)?;
        if f.scope.is_empty() || f.scope.len()>8 {
            groups.push(f);
            continue;
        }
        let same = groups.iter_mut().rev().find(|g| {
            if comparisons >= 250_000 { return false; }
            comparisons += 1;
            g.scope.len() <= 8 && g.scope.len() >= f.scope.len()
                && f.scope.iter().all(|v|g.scope.binary_search(v).is_ok())
        });
        if let Some(g) = same {
            let n = g.values.len();
            if work.saturating_add(n) <= LOCAL_WORK {
                *work += n;
                let inds: Vec<_> = f.scope.iter().map(|v|g.scope.binary_search(v).unwrap()).collect();
                let pending = g.values.iter().enumerate().map(|(i,a)| {
                    let j = inds.iter().enumerate().fold(0,|b,(k,l)|b | (((i >> l) & 1) << k));
                    match (a,&f.values[j]) {
                        (Some(a),Some(b)) => rmul(a,b).map(Some),
                        _ => Ok(None),
                    }
                }).collect::<Result<Vec<_>,_>>();
                match pending {
                    Ok(v) => {g.values=v; merges+=1; continue;}
                    Err(e) if e=="exact local bit cap" => {spills+=1;}
                    Err(e) => return Err(e),
                }
            }
        }
        groups.push(f);
    }
    eprintln!("INGRESS_SUBSET before={before} after={} merges={merges} spills={spills} probes={comparisons}",groups.len());
    Ok(groups)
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

// Private research pilot: keep proven parity clauses as GF(2) rows through
// preprocessing, and project general complex factors only by index selection.
type Affine = (Scope, bool);
fn affine_rows(p: &Problem, used: &mut [bool]) -> Vec<Affine> {
    let mut groups=BTreeMap::<[usize;3],[Option<usize>;8]>::new();
    for (i,c) in p.clauses.iter().enumerate() {
        if used[i] || c.len()!=3 {continue;}
        let mut t=[c[0],c[1],c[2]];
        t.sort_by_key(|x|x.unsigned_abs());
        let v=t.map(|x|x.unsigned_abs() as usize);
        if v[0]==v[1] || v[1]==v[2] {continue;}
        let mask=t.iter().enumerate().fold(0,|k,(j,&x)|k|(usize::from(x<0)<<j));
        groups.entry(v).or_insert([None;8])[mask].get_or_insert(i);
    }
    let mut rows=Vec::new();
    for (v, entries) in groups {
        for rhs in [false,true] {
            let blocked:Vec<_>=(0usize..8).filter(|m|(m.count_ones()%2!=0)!=rhs).collect();
            if blocked.iter().all(|&k|entries[k].is_some()) {
                for k in blocked {used[entries[k].unwrap()]=true;}
                rows.push((v.into_iter().collect(),rhs));
            }
        }
    }
    rows
}
fn affine_reduce(
    fs:&mut Vec<Factor<R>>, rows:&mut Vec<Affine>, nodes:&mut Scope, scalar:&mut Cell<R>,
    cost:&mut Cost, d:Control<'_>,
) -> Result<(),String> {
    let before=rows.len();
    let mut projected=0usize; let mut free=0usize;
    let mut skipped=false;
    // Fixed pilot limit. A candidate must not grow the simulated input table
    // count, and both transition and WMC work guards remain in force.
    for _ in 0..128 {
        rows.retain(|(s,b)|!s.is_empty() || *b);
        if rows.iter().any(|(s,b)|s.is_empty() && *b) {
            *scalar=None;
            rows.clear();
            break;
        }
        if rows.is_empty() { break; }
        deadline(d)?;
        let mut inc=BTreeMap::<usize,Vec<usize>>::new();
        for (i,f) in fs.iter().enumerate() {
            for &u in &f.scope {inc.entry(u).or_default().push(i);}
        }
        let all=fs.iter().map(|f|f.values.len()).sum::<usize>()+
            rows.iter().map(|(s,_)|1usize<<s.len()).sum::<usize>();
        let mut best=None;
        for (i,(s,_)) in rows.iter().enumerate() {
            for &v in s {
                let parents:Scope=s.iter().copied().filter(|&u|u!=v).collect();
                let delta_row=rows.iter().enumerate().filter(|&(k,(s,_))|k!=i && s.contains(&v))
                    .map(|(_, (row,_))| {
                        let n=row.symmetric_difference(s).count();
                        (n, row.len())
                    }).collect::<Vec<_>>();
                if delta_row.iter().any(|&(n,_)|n>8) {continue;}
                let mut old=1usize<<s.len();
                let mut projected_cells=0;
                let mut max_scope=0;
                for &j in inc.get(&v).into_iter().flatten() {
                    let f=&fs[j];
                    let n=f.scope.iter().copied().collect::<Scope>().union(&parents).count()-1;
                    max_scope=max_scope.max(n);
                    old+=f.values.len();
                    projected_cells+=1usize<<n;
                }
                if max_scope>8 {continue;}
                let new=projected_cells+delta_row.iter().map(|&(n,_)|1usize<<n).sum::<usize>();
                old+=delta_row.iter().map(|&(_,old)|1usize<<old).sum::<usize>();
                if new>old || cost.work.saturating_add(projected_cells)>LOCAL_WORK
                    || all.saturating_add(projected_cells)>LIVE { continue; }
                let cand=(projected_cells,max_scope,new as isize-old as isize,i,v);
                if best.is_none_or(|x|cand<x) {best=Some(cand);}
            }
        }
        let Some((work,_,_,idx,v))=best else {break;};
        let (s,rhs)=&rows[idx];
        let parents:Scope=s.iter().copied().filter(|&u|u!=v).collect();
        let mut pending=BTreeMap::new();
        let mut new_scalar=scalar.clone();
        for &j in inc.get(&v).into_iter().flatten() {
            deadline(d)?;
            let f=&fs[j];
            let scope:Vec<_>=f.scope.iter().copied().filter(|&u|u!=v)
                .chain(parents.iter().copied()).collect::<Scope>().into_iter().collect();
            let pos=|u:&usize|scope.binary_search(u).unwrap();
            let mask=parents.iter().fold(0usize,|m,u|m|(1usize<<pos(u)));
            let mut values=Vec::with_capacity(1<<scope.len());
            for a in 0usize..1<<scope.len() {
                let parity=((a&mask).count_ones()&1!=0)^*rhs;
                let m=f.scope.iter().enumerate().fold(0,|m,(k,u)| {
                    let bit=if *u==v {parity} else {(a>>pos(u))&1!=0};
                    m|(usize::from(bit)<<k)
                });
                values.push(f.values[m].clone());
            }
            let f=reduce_axes(Factor{scope,values});
            if f.scope.is_empty() {
                match rscalar(new_scalar.clone(),f.values[0].clone()) {
                    Ok(u)=>new_scalar=u,
                    Err(e) if e=="exact local bit cap"=>{skipped=true;break;}
                    Err(e)=>return Err(e),
                }
                pending.insert(j,None);
            } else {pending.insert(j,Some(f));}
        }
        cost.work+=work;
        cost.peak=cost.peak.max(all+work);
        if skipped {break;}
        let (s,rhs)=rows.remove(idx);
        for (t,b) in rows.iter_mut() {
            if t.contains(&v) { *t=t.symmetric_difference(&s).copied().collect(); *b^=rhs; }
        }
        if work==0 {free+=1;} else {projected+=1;}
        *fs=std::mem::take(fs).into_iter().enumerate().filter_map(|(j,f)|pending.remove(&j).unwrap_or(Some(f))).collect();
        *scalar=new_scalar;
        if !nodes.remove(&v) {return Err("affine duplicate pivot".into());}
    }
    let dense=rows.len();
    let fallback_cells:usize=rows.iter().map(|(s,_)|1usize<<s.len()).sum();
    // Constant contradiction after the last permitted pivot must not be lost.
    for (scope,b) in rows.drain(..) {
        if scope.is_empty() {if b {*scalar=None;}continue;}
        let values=(0usize..1<<scope.len()).map(|m|((m.count_ones()&1!=0)==b).then(one)).collect();
        fs.push(Factor{scope:scope.into_iter().collect(),values});
    }
    eprintln!("PILOT_AFFINE rows={before} pure_pivots={free} projected_pivots={projected} fallback_rows={dense} fallback_cells={fallback_cells} nodes={}",nodes.len());
    Ok(())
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
    // Contract isolated AND definitions into dense phase factors. Verify every
    // occurrence before removing a variable. Unmatched clauses stay untouched.
    let mut gone = vec![false; p.n+1];
    let mut used = vec![false; p.clauses.len()];
    let mut fold_work=0;
    let mut blocks:Vec<(Vec<usize>,usize,usize)>=Vec::new();
    if let Ok(setting) = std::env::var("FUSE_AND") {
        let max_arity = setting.parse::<usize>().unwrap().min(8);
        let mut degree=vec![0usize;p.n+1];
        for c in &p.clauses {
            for x in c { degree[x.unsigned_abs() as usize]+=1; }
        }
        for (i,c) in p.clauses.iter().enumerate() {
            deadline(d)?;
            if c.len()<2 || c.len()>max_arity+1 || c[0]<=0 || scopes[i].len()!=c.len() { continue; }
            let z=c[0] as usize;
            let k=c.len()-1;
            if i<k || degree[z]!=k+1 || used[i-k..=i].iter().any(|x|*x) { continue; }
            if !c[1..].iter().enumerate().all(|(j,&x)| p.clauses[i-k+j].as_slice()==[-c[0],-x]) { continue; }
            let scope:Vec<_>=scopes[i].iter().copied().filter(|&x|x!=z).collect();
            let mut index=0usize;
            for &lit in &c[1..] {
                if lit<0 { index |= 1<<scope.binary_search(&((-lit) as usize)).unwrap(); }
            }
            let cells=1usize<<k;
            if fold_work+cells>LOCAL_WORK { break; }
            blocks.push((scope,index,z));
            used[i-k..=i].fill(true);
            gone[z]=true;
            fold_work+=cells;
        }
        let pack=std::env::var_os("PACK").is_some();
        let mut groups:Vec<Factor<R>>=Vec::new();
        if pack { blocks.sort_by_key(|b|usize::MAX-b.0.len()); }
        let mut spills=0usize;
        let safe=std::env::var_os("SPILL").is_some();
        for (scope,index,z) in blocks {
            deadline(d)?;
            let [lo,hi]=&weights[z-1];
            if pack && *lo==one() {
                if let Some(g)=groups.iter_mut().rev().find(|g| scope.iter().all(|v|g.scope.contains(v))) {
                    let mut mask=0usize;
                    let mut bits=0usize;
                    for (i,v) in scope.iter().enumerate() {
                        let bit=1<<g.scope.binary_search(v).unwrap();
                        mask |= bit;
                        if index&(1<<i)!=0 {bits|=bit;}
                    }
                    let free=(g.values.len()-1)^mask;
                    let work=1usize<<free.count_ones();
                    if fold_work+work<=LOCAL_WORK {
                        let mut pending=Vec::with_capacity(work);
                        let mut u=free;
                        loop {
                            match rmul(g.values[u|bits].as_ref().unwrap(),hi) {
                                Ok(x)=>pending.push((u|bits,x)),
                                Err(e) if safe && e=="exact local bit cap"=>{spills+=1;break;},
                                Err(e)=>return Err(e),
                            }
                            if u==0 {break;}
                            u=(u-1)&free;
                        }
                        fold_work+=work;
                        if pending.len()==work {
                            for (j,x) in pending {g.values[j]=Some(x);}
                            continue;
                        }
                    }
                }
            }
            let mut values=vec![Some(lo.clone());1<<scope.len()];
            values[index]=Some(hi.clone());
            groups.push(Factor{scope,values});
        }
        eprintln!("GROUPS {} spills={}",groups.len(),spills);
        for g in groups {insert(&mut fs,&mut scalar,g)?;}
        eprintln!("FUSED {} cells={}",gone.iter().filter(|v|**v).count(),fold_work);
    }
    let affine_enabled=std::env::var_os("PILOT_AFFINE_WMC").is_some();
    let mut rows=if affine_enabled {affine_rows(p,&mut used)}else{Vec::new()};
    for (j,(c, scope)) in p.clauses.iter().zip(scopes).enumerate() {
        if used[j] {continue;}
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
        if gone[i+1] {continue;}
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
    let mut nodes: Scope = (1..=p.n).filter(|&v|!gone[v]).collect();
    let mut cost = Cost {
        work:fold_work,
        peak: initial,
        ..Cost::default()
    };
    if affine_enabled {affine_reduce(&mut fs,&mut rows,&mut nodes,&mut scalar,&mut cost,d)?;}
    // Stable factor IDs preserve the old vector's survivor/insertion order.
    if std::env::var_os("INGRESS_SUBSET").is_some() {
        fs = ingress_subset(fs, &mut cost.work, d)?;
    }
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
    if std::env::var_os("PILOT_SCOPES").is_some() {
        let mut c = BTreeMap::new();
        for t in tables.values(){ *c.entry(t.scope.len()).or_insert(0usize) += 1; }
        eprintln!("PILOT_SCOPES residual={} factors={} arity={:?} local_work={}", nodes.len(), tables.len(), c, cost.work);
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
    let mut incumbent:Option<Selected>=None;
    let mut refined=Vec::new();
    for n in 0..=2 {
        let candidates: Vec<Vec<usize>> = match n {
            0 => vec![vec![]],
            1 => nodes.iter().map(|&v| vec![v]).collect(),
            _ if incumbent.is_some()=>std::mem::take(&mut refined),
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
            if let Some(old)=&incumbent {
                if plans.len()==1<<cuts.len() {
                    eprintln!("TRIAL {:?} {:?}",cuts,cost);
                }
                if cost.work*4>old.2.work*5 || cost.peak*5>old.2.peak*4 {continue;}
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
            if n==1 && std::env::var_os("SLICE").is_some() {
                let mut scores=BTreeMap::<usize,usize>::new();
                for op in b.1.iter().flat_map(|p|p.ops.iter()) {
                    for &v in &op.out {
                        *scores.entry(v).or_default()+=(1usize<<op.out.len())*op.ids.len();
                    }
                }
                let mut rank:Vec<_>=scores.into_iter().collect();
                rank.sort_by_key(|&(v,w)|(usize::MAX-w,v));
                refined=rank.iter().take(4).map(|&(v,_)|vec![b.0[0],v]).collect();
                eprintln!("INITIAL {:?} {:?}",b.0,b.2);
                incumbent=Some(b);
                continue;
            }
            return Ok(b);
        }
    }
    incumbent.ok_or_else(||"no bounded prejoin plan".into())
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
    for op in &p.ops {
        deadline(d)?;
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
        let donor = bucket.iter().position(|f| {
            f.scope
                .iter()
                .copied()
                .filter(|&v| Some(v) != op.pivot)
                .eq(op.out.iter().copied())
        });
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

fn sparse_mode(f:&Factor<R>)->(&Cell<R>,Vec<usize>){
    let mut score=0usize;let mut mid=&f.values[0];
    for x in &f.values {
        if score==0{mid=x;}
        if x==mid{score+=1;}else{score-=1;}
    }
    (mid,f.values.iter().enumerate().filter_map(|(i,x)|(x!=mid).then_some(i)).collect())
}
fn sparse_probe(fs:&[Factor<R>],d:Control<'_>)->Result<(),String>{
    let mul=|a:&Cell<R>,b:&Cell<R>| match (a,b) {
        (Some(a),Some(b))=>rmul(a,b).map(Some),_=>Ok(None)
    };
    let mut audits=0;
    for (i,f) in fs.iter().enumerate(){
        if f.scope.len()!=8{continue;}
        for (j,g) in fs.iter().enumerate().skip(i+1){
            if g.scope.len()!=8{continue;}
            let union:Vec<_>=f.scope.iter().chain(&g.scope).copied().collect::<Scope>().into_iter().collect();
            if union.len()>10{continue;}
            deadline(d)?;
            let (df,ef)=sparse_mode(f);let (dg,eg)=sparse_mode(g);
            if ef.len()>8 || eg.len()>8 {continue;}
            let base=match mul(df,dg){Ok(x)=>x,Err(e) if e=="exact local bit cap"=>continue,Err(e)=>return Err(e)};
            let src=|f:&Factor<R>|f.scope.iter().map(|u|union.binary_search(u).unwrap()).collect::<Vec<_>>();
            let p=src(f);let q=src(g);
            let idx=|a:usize,ps:&[usize]|ps.iter().enumerate().fold(0,|w,(k,z)|w|(((a>>z)&1)<<k));
            let mut affected=BTreeSet::new();
            for (ex,ps) in [(&ef,&p),(&eg,&q)] {
                let mask=ps.iter().fold(0,|w,z|w|(1usize<<z));
                let free=((1usize<<union.len())-1)^mask;
                for &e in ex {
                    let fixed=ps.iter().enumerate().fold(0,|w,(k,z)|w|(((e>>k)&1)<<z));
                    let mut a=free;
                    loop {
                        affected.insert(a|fixed);
                        if a==0{break;}
                        a=(a-1)&free;
                    }
                }
            }
            let mut sparse=BTreeMap::new();
            let row=(||->Result<(),String>{
                for a in affected {
                    let y=mul(&f.values[idx(a,&p)],&g.values[idx(a,&q)])?;
                    if y!=base{sparse.insert(a,y);}
                }
                for a in 0..1usize<<union.len() {
                    let want=mul(&f.values[idx(a,&p)],&g.values[idx(a,&q)])?;
                    if sparse.get(&a).unwrap_or(&base)!=&want {return Err("sparse product mismatch".into());}
                }
                // In this isolated two-factor product, eliminate one shared
                // variable. An output can differ from the doubled default
                // only when either of the input projections was exceptional.
                let pivot=p.iter().copied().find(|b|q.contains(b)).ok_or("sparse common")?;
                let bit=1usize<<pivot;
                let range=(1usize<<union.len())>>1;
                let base2=radd(base.clone(),base.clone())?;
                let compact=|a:usize|(a&(bit-1))|((a>>1)&!(bit-1));
                let expand=|a:usize|(a&(bit-1))|((a&!(bit-1))<<1);
                let affected:BTreeSet<_>=sparse.keys().copied().map(compact).collect();
                let mut output=BTreeMap::new();
                for u in affected {
                    let a=expand(u);
                    let x=radd(sparse.get(&a).unwrap_or(&base).clone(),sparse.get(&(a|bit)).unwrap_or(&base).clone())?;
                    if x!=base2{output.insert(u,x);}
                }
                for u in 0..range {
                    let a=expand(u); let b=a|bit;
                    let x=radd(mul(&f.values[idx(a,&p)],&g.values[idx(a,&q)])?,
                               mul(&f.values[idx(b,&p)],&g.values[idx(b,&q)])?)?;
                    if output.get(&u).unwrap_or(&base2)!=&x{return Err("sparse sum mismatch".into());}
                }
                eprintln!("PILOT_SPARSE_SUM input_indices={i},{j} pivot={} dense={range} stored={}",union[pivot],1+output.len());
                Ok(())
            })();
            match row {
                Ok(())=>{},
                Err(e) if e=="exact local bit cap"=>continue,
                Err(e)=>return Err(e),
            }
            eprintln!("PILOT_SPARSE_JOIN i={i} j={j} arity={} left={} right={} dense={} stored={}",union.len(),1+ef.len(),1+eg.len(),1usize<<union.len(),1+sparse.len());
            audits+=1;
            if audits==12{return Ok(());}
        }
    }
    Ok(())
}

// Reduced ordered algebraic decision diagram, with exact terminal interning.
// This is a representation/persistence check, not a new elimination planner.
fn exact_bucket_add(data:&[Cell<R>])->Result<(usize,usize,usize,usize,usize),String>{
    let mut leaves=BTreeMap::<&Cell<R>,usize>::new();
    let mut values=Vec::new();
    let mut counts=Vec::new();
    let mut ids=Vec::new();
    for cell in data {
        let k=if let Some(&i)=leaves.get(cell){i}else{
            let i=values.len();leaves.insert(cell,i);values.push(cell);counts.push(0usize);i
        };
        counts[k]+=1;ids.push(k);
    }
    let term=values.len();
    let zero=data.iter().filter(|a| !a.as_ref().is_some_and(|(x,y)|x!=&0||y!=&0)).count();
    let modal=1+data.len()-counts.into_iter().max().unwrap_or(0);
    let mut intern=BTreeMap::<(usize,usize,usize),usize>::new();
    let mut nodes=Vec::new();
    let mut level=0;
    while ids.len()>1 {
        ids=ids.chunks_exact(2).map(|pair|{
            if pair[0]==pair[1]{return pair[0];}
            let key=(level,pair[0],pair[1]);
            *intern.entry(key).or_insert_with(||{
                let a=term+nodes.len();nodes.push(key);a
            })
        }).collect();
        level+=1;
    }
    for (i,expect) in data.iter().enumerate(){
        let mut node=ids[0];
        while node>=term{
            let (v,low,high)=nodes[node-term];
            node=if i&(1<<v)==0{low}else{high};
        }
        if values[node]!=expect{return Err("bucket ADD decoding mismatch".into());}
    }
    let bits=(usize::BITS-(term+nodes.len()).saturating_sub(1).leading_zeros()) as usize;
    Ok((term,nodes.len(),modal,zero,bits))
}
fn full_bucket_probe(fs:&[Factor<R>], d:Control<'_>)->Result<(),String>{
    let limit=(Instant::now()+Duration::from_millis(1100)).min(d.deadline);
    let mul=|a:&Cell<R>,b:&Cell<R>| match (a,b){
        (Some(a),Some(b))=>rmul(a,b).map(Some),_=>Ok(None)
    };
    let mut owners=BTreeMap::<usize,Vec<usize>>::new();
    for (i,f) in fs.iter().enumerate(){for &v in &f.scope{owners.entry(v).or_default().push(i);}}
    let mut roster=Vec::new();
    for (v,ids) in owners{
        let peers:Vec<_>=ids.iter().flat_map(|&i|fs[i].scope.iter().copied()).collect::<Scope>().into_iter().collect();
        let wide=ids.iter().filter(|&&i|fs[i].scope.len()>=8).count();
        let width=peers.len()-1;
        let wide_max=ids.iter().map(|&i|fs[i].scope.len()).max().unwrap_or(0);
        let ne=ids.iter().map(|&i|sparse_mode(&fs[i]).1.len()<<(peers.len()-fs[i].scope.len()).min(20)).sum::<usize>();
        eprintln!("PILOT_BUCKET_ROSTER v={v} factors={} width={width} wide={wide} max_scope={wide_max} lifted_incidence_upper={ne}",ids.len());
        if ids.len()>=3 {roster.push((wide==0,width, v, peers, ids));}
    }
    roster.sort_by_key(|x|(x.0,x.1,x.2));
    let mut audits=0;
    for (_narrow,width,v,peers,ids) in roster{
        if audits>=8 || Instant::now()>=limit {break;}
        // Full dense cross-check only on bounded buckets; never relax the planner width.
        if width>12 {continue;}
        let pivot=peers.binary_search(&v).unwrap();
        let bit=1usize<<pivot;
        let range=1usize<<width;
        let lift=|a:usize|(a&(bit-1))|((a&!(bit-1))<<1);
        let drop_pivot=|a:usize|(a&(bit-1))|((a>>1)&!(bit-1));
        let positions:Vec<Vec<usize>>=ids.iter().map(|&i|fs[i].scope.iter().map(|u|peers.binary_search(u).unwrap()).collect()).collect();
        let index=|a:usize,ps:&[usize]|ps.iter().enumerate().fold(0,|w,(k,p)|w|(((a>>p)&1)<<k));
        let mut affected=BTreeSet::new();
        let mut default=Some(one());
        let mut bitcap=false;
        for (&i,pos) in ids.iter().zip(&positions) {
            let (base,exceptions)=sparse_mode(&fs[i]);
            match mul(&default,base){Ok(w)=>default=w,Err(e) if e=="exact local bit cap"=>{bitcap=true;break;},Err(e)=>return Err(e)}
            let mask=pos.iter().fold(0,|w,&z|w|(1usize<<z));
            let free=((range<<1)-1)^mask;
            for e in exceptions{
                let fixed=pos.iter().enumerate().fold(0,|w,(k,&p)|w|(((e>>k)&1)<<p));
                let mut a=free;
                loop{
                    affected.insert(drop_pivot(fixed|a));
                    if a==0{break;}
                    a=(a-1)&free;
                }
            }
            if Instant::now()>=limit {break;}
        }
        if Instant::now()>=limit {eprintln!("PILOT_BUCKET_LIMIT v={v} precompute");break;}
        if bitcap {eprintln!("PILOT_BUCKET_SKIP v={v} reason=default_bitcap");continue;}
        let value=|a:usize|->Result<Cell<R>,String>{
            let mut y=Some(one());
            for (&i,pos) in ids.iter().zip(&positions) {
                y=mul(&y,&fs[i].values[index(a,pos)])?;
                if y.is_none(){break;}
            }
            Ok(y)
        };
        let fun=|a:usize|radd(value(lift(a))?,value(lift(a)|bit)?);
        let trial=(||->Result<(usize,usize),String>{
            let default=radd(default.clone(),default.clone())?;
            let mut table=BTreeMap::new();
            for &a in &affected {
                if Instant::now()>=limit{return Err("probe deadline".into());}
                let v=fun(a)?;
                if v!=default{table.insert(a,v);}
            }
            // Certified only against the full numeric product-and-sum at this exact
            // bucket boundary with all incident factors, in original factor order.
            let mut dense=Vec::with_capacity(range);
            for a in 0..range {
                if Instant::now()>=limit{return Err("probe deadline".into());}
                let want=fun(a)?;
                if table.get(&a).unwrap_or(&default)!=&want {
                    return Err("bucket projection numerical mismatch".into());
                }
                if std::env::var_os("PILOT_BUCKET_ADD").is_some(){dense.push(want);}
            }
            if !dense.is_empty(){
                let (term,nodes,modal,zeros,bits)=exact_bucket_add(&dense)?;
                eprintln!("PILOT_BUCKET_ADD v={v} dense={range} terminals={term} nodes={nodes} modal={modal} zero={zeros} id_bits={bits}");
            }
            Ok((table.len()+1,affected.len()))
        })();
        match trial{
            Ok((stored,touched))=>{
                eprintln!("PILOT_BUCKET_RESULT v={v} factors={} width={width} dense={range} affected={touched} stored={stored}",ids.len());
                audits+=1;
            }
            Err(e) if e=="probe deadline"=>{eprintln!("PILOT_BUCKET_LIMIT v={v} exact");break;},
            Err(e) if e=="exact local bit cap"=>{eprintln!("PILOT_BUCKET_SKIP v={v} reason=row_bitcap");},
            Err(e)=>return Err(e),
        }
    }
    eprintln!("PILOT_BUCKET_END exact={audits}");
    Ok(())
}

// Scoped research scratch; no admission, public solver or planner changes.
enum ACell {
    Leaf(Cell<R>),
    Branch(usize,usize,usize), // variable ID, 0 edge, 1 edge; descending variables
}
struct ACircuit<'a> {
    token: Option<&'a CancellationToken>,
    t:Vec<ACell>,
    leaf:BTreeMap<Cell<R>,usize>,
    branch:BTreeMap<(usize,usize,usize),usize>,
    apply:BTreeMap<(bool,usize,usize),usize>,
    addends:BTreeMap<(usize,usize),usize>,
    products:usize,
    sums:usize,
    until:Instant,
}
#[cfg(test)]
thread_local! {
    static ADD_FAULT: std::cell::Cell<Option<(usize, &'static str)>> = const { std::cell::Cell::new(None) };
}
impl ACircuit<'_>{
    fn guard(&self)->Result<(),String>{
        #[cfg(test)]
        ADD_FAULT.with(|f| match f.get() {
            Some((0, error)) => { f.set(None); Err(error.to_string()) }
            Some((n, error)) => { f.set(Some((n-1,error))); Ok(()) }
            None => Ok(())
        })?;
        self.check_time()?;
        if self.t.len()>=24000 || self.apply.len()>=48000 || self.addends.len()>=48000 {
            Err("ADD resource cap".into())
        }else{Ok(())}
    }
    fn check_time(&self)->Result<(),String>{
        Control{deadline:self.until,token:self.token}.check("ADD deadline")
    }
    fn transaction<T>(&mut self, op:impl FnOnce(&mut Self)->Result<T,String>)->Result<T,String>{
        self.check_time()?;
        let start=self.t.len();
        let result=op(self).and_then(|value|{self.check_time()?;Ok(value)});
        if result.is_err() {
            // Cache entries may reference discarded IDs. They are optional;
            // clearing them on failure releases temporary and stale entries.
            self.apply.clear();
            self.addends.clear();
            while self.t.len()>start {
                match self.t.pop().expect("append-only ADD rollback") {
                    ACell::Leaf(x)=>{self.leaf.remove(&x);}
                    ACell::Branch(v,a,b)=>{self.branch.remove(&(v,a,b));}
                }
            }
        }
        result
    }
    fn leaf(&mut self,value:Cell<R>)->Result<usize,String>{
        if let Some(&i)=self.leaf.get(&value){return Ok(i);}
        self.guard()?;
        let i=self.t.len();self.leaf.insert(value.clone(),i);self.t.push(ACell::Leaf(value));Ok(i)
    }
    fn branch(&mut self,v:usize,a:usize,b:usize)->Result<usize,String>{
        if a==b{return Ok(a);}
        let key=(v,a,b);
        if let Some(&i)=self.branch.get(&key){return Ok(i);}
        self.guard()?;
        let i=self.t.len();self.branch.insert(key,i);self.t.push(ACell::Branch(v,a,b));Ok(i)
    }
    fn lift(&mut self,f:&Factor<R>)->Result<usize,String>{
        let mut row=f.values.iter().cloned().map(|x|self.leaf(x)).collect::<Result<Vec<_>,_>>()?;
        for &v in &f.scope{
            row=row.chunks_exact(2).map(|x|self.branch(v,x[0],x[1])).collect::<Result<Vec<_>,_>>()?;
        }
        row.first().copied().ok_or("empty factor".into())
    }
    fn top(&self,i:usize)->usize {match self.t[i]{ACell::Leaf(_)=>0,ACell::Branch(v,_,_)=>v}}
    fn split(&self,i:usize,k:usize)->(usize,usize){
        match self.t[i]{ACell::Branch(v,a,b) if v==k=>(a,b),_=>(i,i)}
    }
    fn binary(&mut self,sum:bool,a:usize,b:usize)->Result<usize,String>{
        let key=(sum,a,b);
        if let Some(&i)=self.apply.get(&key){return Ok(i);}
        self.guard()?;
        let k=self.top(a).max(self.top(b));
        let i=if k==0 {
            let (ACell::Leaf(x),ACell::Leaf(y))=(&self.t[a],&self.t[b]) else {return Err("leaf expected".into());};
            let v=if sum{self.sums+=1;radd(x.clone(),y.clone())?}
                else {self.products+=1;match (x,y){(Some(x),Some(y))=>Some(rmul(x,y)?),_=>None}};
            self.leaf(v)?
        } else {
            let (lo,hi)=self.split(a,k);let (l,r)=self.split(b,k);
            let x=self.binary(sum,lo,l)?;let y=self.binary(sum,hi,r)?;
            self.branch(k,x,y)?
        };
        // Recursive children can fill the cache after the entry guard.
        if self.apply.len() >= 48000 { return Err("ADD resource cap".into()); }
        self.apply.insert(key,i);
        Ok(i)
    }
    fn sumout(&mut self,i:usize,v:usize)->Result<usize,String>{
        if let Some(&n)=self.addends.get(&(i,v)){return Ok(n);}
        self.guard()?;
        let k=self.top(i);
        let n=if k<v{self.binary(true,i,i)?}
            else if k==v{let(a,b)=self.split(i,v);self.binary(true,a,b)?}
            else {let(a,b)=self.split(i,k);let x=self.sumout(a,v)?;let y=self.sumout(b,v)?;self.branch(k,x,y)?};
        if self.addends.len() >= 48000 { return Err("ADD resource cap".into()); }
        self.addends.insert((i,v),n);
        Ok(n)
    }
    fn value(&self,mut node:usize,a:usize,scope:&[usize])->Result<&Cell<R>,String>{
        loop{match &self.t[node]{
            ACell::Leaf(x)=>return Ok(x),
            ACell::Branch(v,l,r)=>{
                let j=scope.binary_search(v).map_err(|_|"ADD pivot not eliminated")?;
                node=if a&(1<<j)==0{*l}else{*r};
            }
        }}
    }
    fn size(&self,i:usize)->(usize,usize){
        let mut seen=BTreeSet::new();let mut todo=vec![i];let mut term=0;
        while let Some(j)=todo.pop(){if !seen.insert(j){continue;}
            match self.t[j]{ACell::Leaf(_)=>term+=1,ACell::Branch(_,l,r)=>{todo.push(l);todo.push(r);}}
        }
        (term,seen.len()-term)
    }
}
fn apply_bucket_add(fs:&[Factor<R>],d:Control<'_>)->Result<(),String>{
    let until=(Instant::now()+Duration::from_millis(1200)).min(d.deadline);
    let mut owners=BTreeMap::<usize,Vec<usize>>::new();
    for (i,f) in fs.iter().enumerate(){for &v in &f.scope{owners.entry(v).or_default().push(i);}}
    let mut candidates=Vec::new();
    for (v,ids) in owners {
        let mut scope:Scope=ids.iter().flat_map(|&i|fs[i].scope.iter().copied()).collect();
        scope.remove(&v);
        if scope.len()<=11 && ids.len()>=3 && ids.iter().any(|&i|fs[i].scope.len()>=8){
            candidates.push((std::cmp::Reverse(scope.len()),v,scope.into_iter().collect::<Vec<_>>(),ids));
        }
    }
    candidates.sort_unstable();
    for (_,v,scope,ids) in candidates.into_iter().take(2){
        let input=ids.iter().map(|&i|&fs[i]).collect::<Vec<_>>();
        let owned=input.iter().map(|f|(*f).clone()).collect::<Vec<_>>();
        let mut a=ACircuit{t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),apply:BTreeMap::new(),
            addends:BTreeMap::new(),products:0,sums:0,until,token:d.token};
        let try_add=(||->Result<(),String>{
            let mut root=a.leaf(Some(one()))?;
            for f in input{
                let node=a.lift(f)?;
                root=a.binary(false,root,node)?;
            }
            let out=a.sumout(root,v)?;
            let (t,n)=a.size(out);
            let addwork=a.products+a.sums;let total=a.t.len();let memo=a.apply.len()+a.addends.len();
            // Compare all entries with existing native dense contraction.
            let want=local_contract(owned.iter(),&scope,v,1usize<<scope.len())?;
            // contract can remove numerically redundant axes. Project the full
            // nominal witness onto its actual returned scope independently.
            for k in 0usize..1<<scope.len(){
                if Instant::now()>=until{return Err("add probe budget".into());}
                let m=want.scope.iter().enumerate().fold(0,|x,(j,u)|x|(((k>>scope.binary_search(u).unwrap())&1)<<j));
                if a.value(out,k,&scope)?!=&want.values[m]{return Err("ADD native dense mismatch".into());}
            }
            eprintln!("PILOT_ADD_APPLY v={v} fanin={} width={} dense={} leaves={t} nodes={n} allocated={total} memo={memo} exact_leaf_ops={addwork}",owned.len(),scope.len(),1usize<<scope.len());
            if std::env::var_os("PILOT_ADD_CHAIN").is_some() {
                let mut eligible=Vec::new();
                let mut min_width=usize::MAX;
                for &u in &want.scope {
                    let others:Vec<_>=fs.iter().enumerate().filter(|(i,g)|!ids.contains(i)&&g.scope.contains(&u)).map(|(_,g)|g).collect();
                    if others.is_empty(){continue;}
                    let mut scope2:Scope=others.iter().flat_map(|g|g.scope.iter().copied()).chain(want.scope.iter().copied()).collect();
                    scope2.remove(&u);
                    min_width=min_width.min(scope2.len());
                    if scope2.len()<=WIDTH{eligible.push((scope2.len(),u,scope2.into_iter().collect::<Vec<_>>(),others));}
                }
                eligible.sort_by_key(|x|(x.0,x.1));
                if let Some((w,u,scope2,others))=eligible.into_iter().next(){
                    let mut root=a.leaf(Some(one()))?;
                    for f in &others{let node=a.lift(f)?;root=a.binary(false,root,node)?;}
                    root=a.binary(false,root,out)?;
                    let out2=a.sumout(root,u)?;
                    let range=1usize<<w;
                    let checks:Vec<usize>=if w<=11 {(0..range).collect()}else{
                        let mut x=20261212u64;
                        let mut s:BTreeSet<usize>=[0,range-1].into_iter().collect();
                        while s.len()<257 {
                            x^=x<<13;x^=x>>7;x^=x<<17;
                            s.insert(x as usize&(range-1));
                        }
                        s.into_iter().collect()
                    };
                    let eval=|k:usize,bit:bool|->Result<Cell<R>,String>{
                        let mut acc=Some(one());
                        for g in others.iter().copied().chain(std::iter::once(&want)) {
                            let m=mask(&g.scope,&scope2,k,u,bit);
                            acc=match (acc,&g.values[m]){(Some(a),Some(b))=>Some(rmul(&a,b)?),_=>None};
                            if acc.is_none(){break;}
                        }
                        Ok(acc)
                    };
                    for &k in &checks {
                        if Instant::now()>=until{return Err("add probe budget".into());}
                        let x=radd(eval(k,false)?,eval(k,true)?)?;
                        if a.value(out2,k,&scope2)?!=&x{return Err("ADD carry dense mismatch".into());}
                    }
                    let (t,n)=a.size(out2);
                    eprintln!("PILOT_ADD_CHAIN v={v} next={u} new_factors={} width={w} dense={} checked={} leaves={t} nodes={n} extra_leaf_ops={}",others.len(),range,checks.len(),a.products+a.sums-addwork);
                } else {
                    eprintln!("PILOT_ADD_CHAIN_SKIP v={v} min_adjacent_width={min_width} reason=width_cap");
                }
            }
            Ok(())
        })();
        match try_add{
            Ok(())=>{},
            Err(e) if e=="ADD resource cap" || e=="exact local bit cap"=>{eprintln!("PILOT_ADD_APPLY_REJECT v={v} reason={e}");},
            Err(e)=>return Err(e),
        }
    }
    Ok(())
}

impl ACircuit<'_> {
    fn restrict_bit(&mut self,i:usize,v:usize,b:bool,m:&mut BTreeMap<(usize,usize,bool),usize>)->Result<usize,String>{
        if let Some(&r)=m.get(&(i,v,b)){return Ok(r);}
        self.guard()?;
        let k=self.top(i);
        let r=if k<v{i}else{
            let(a,c)=self.split(i,k);
            if k==v {if b{c}else{a}} else {
                let l=self.restrict_bit(a,v,b,m)?;
                let h=self.restrict_bit(c,v,b,m)?;
                self.branch(k,l,h)?
            }
        };
        m.insert((i,v,b),r);
        Ok(r)
    }
    fn sum_value(&self,i:usize)->Result<Cell<R>,String>{
        match &self.t[i]{ACell::Leaf(x)=>Ok(x.clone()),_=>Err("ADD uneliminated live variable".into())}
    }
    fn reachable(&self, roots:impl IntoIterator<Item=usize>)->(usize,usize){
        let mut seen=BTreeSet::new();let mut todo:Vec<_>=roots.into_iter().collect();let mut term=0;
        while let Some(i)=todo.pop(){if !seen.insert(i){continue;}
            match self.t[i]{ACell::Leaf(_)=>term+=1,ACell::Branch(_,lo,hi)=>{todo.push(lo);todo.push(hi);}}
        }
        (term,seen.len()-term)
    }
}
fn total_add_leaf(a:&mut ACircuit, inputs:&[usize], s:usize, cuts:&[usize], m:usize, plan:&Plan, d:Control<'_>,
                  trace:bool,bits:u32)->Result<(Cell<R>,u128,u128),String>{
    let start=Instant::now();
    let mut active=BTreeMap::<usize,usize>::new();
    let mut scalar=s;
    let mut out_id=0;
    a.transaction(|a| {
    let mut rcache=BTreeMap::new();
    for &src in inputs {
        deadline(d)?;
        let mut node=src;
        for (j,&v) in cuts.iter().enumerate(){
            node=a.restrict_bit(node,v,m&(1<<j)!=0,&mut rcache)?;
        }
        if a.top(node)==0 {scalar=a.binary(false,scalar,node)?;}
        else {active.insert(out_id,node);out_id+=1;}
    }
    Ok(()) })?;
    let restrict_ns=start.elapsed().as_nanos();
    let exec=Instant::now();
    let mut identity=a.leaf(Some(one()))?;
    let can_gc=std::env::var_os("PILOT_FULL_ADD_GC").is_some();
    let hybrid=std::env::var_os("PILOT_FULL_ADD_HYBRID").is_some();
    let mut max_live=0;
    let mut max_live_leaves=0;
    let mut max_apply=0;
    let add_op_before=a.products+a.sums;
    let retry_dense=std::env::var_os("PILOT_ADD_ATOMIC_RETRY").is_some();
    let mut factor_scope_max=0;
    let mut pivots=0;
    for (step,op) in plan.ops.iter().enumerate(){
        if Instant::now()>=d.deadline{return Err("prejoin deadline".into());}
        if op.out.len()>WIDTH{return Err("execution cap".into());}
        // Predeclared hybrid pilot policy: use exact ADD at narrow scopes,
        // then make one bounded conversion before the first larger join.
        if hybrid && op.out.len()>12 {
            let (v,convert_ns,dense_ns,cells)=dense_suffix(a,&active,scalar,plan,step,bits,d)?;
            let execute_ns=exec.elapsed().as_nanos();
            eprintln!("PILOT_ADD_HYBRID leaf={m} add_steps={step} add_pivots={pivots} switch_width={} dense_steps={} converted_cells={cells} convert_ns={convert_ns} dense_ns={dense_ns} total_ns={execute_ns} max_live_after_op={max_live} apply_cache_peak={max_apply}",op.out.len(),plan.ops.len()-step);
            return Ok((v,restrict_ns,execute_ns));
        }
        if can_gc && (a.t.len()>14500 || a.apply.len()>29000 || a.addends.len()>29000){
            let mut roots:Vec<_>=active.values().copied().chain([scalar,identity]).collect();
            let before=a.t.len();
            let (l,n)=a.reachable(roots.iter().copied());
            if before.saturating_add(l+n)>24000 {
                if !retry_dense { return Err("ADD GC allocation cap".into()); }
                eprintln!("PILOT_ADD_RETRY leaf={m} step={step} width={} reason=gc_alloc allocated={} live={}",op.out.len(),before,l+n);
                let (v,c,e,cells)=dense_suffix(a,&active,scalar,plan,step,bits,d)?;
                eprintln!("PILOT_ADD_RETRY_DONE reason=gc_alloc cells={cells} convert_ns={c} dense_ns={e}");
                return Ok((v,restrict_ns,exec.elapsed().as_nanos()));
            }
            let gc=Instant::now();
            a.compact_roots(&mut roots)?;
            for (n,r) in active.values_mut().zip(roots.iter()){*n=*r;}
            scalar=roots[roots.len()-2];identity=roots[roots.len()-1];
            eprintln!("PILOT_ADD_GC leaf={m} step={step} before={before} after={} ns={}",a.t.len(),gc.elapsed().as_nanos());
        }
        let mut root=identity;
        // Recursive Apply stays bounded by the existing research guards.
        let branch_before=a.products;
        let sum_before=a.sums;
        // A certified op commits its active-factor IDs only after all ADD
        // Apply/Sum-out calls succeed. An aborted op can be restarted in dense
        // form using exactly the pre-op inputs, not stale partial products.
        let result=a.transaction(|a| {
            for id in &op.ids {
                let i=*active.get(id).ok_or("ADD execution factor owner")?;
                root=a.binary(false,root,i)?;
            }
            if let Some(v)=op.pivot {root=a.sumout(root,v)?;}
            Ok(())
        });
        if let Err(err)=result {
            if retry_dense && err=="ADD resource cap" {
                deadline(d)?;
                eprintln!("PILOT_ADD_RETRY leaf={m} step={step} width={} reason=op_cap allocated={} apply={} sum={} failed_leaf_ops={}",
                          op.out.len(),a.t.len(),a.apply.len(),a.addends.len(),a.products+a.sums-branch_before-sum_before);
                let (v,c,e,cells)=dense_suffix(a,&active,scalar,plan,step,bits,d)?;
                eprintln!("PILOT_ADD_RETRY_DONE reason=op_cap cells={cells} convert_ns={c} dense_ns={e}");
                return Ok((v,restrict_ns,exec.elapsed().as_nanos()));
            }
            return Err(err);
        }
        for id in &op.ids {active.remove(id).ok_or("ADD execution factor owner")?;}
        if op.pivot.is_some(){pivots+=1;}
        active.insert(op.dst,root);
        factor_scope_max=factor_scope_max.max(op.out.len());
        let (live_l,live_d)=a.reachable(active.values().copied().chain(std::iter::once(scalar)));
        max_live=max_live.max(live_d+live_l);max_live_leaves=max_live_leaves.max(live_l);
        max_apply=max_apply.max(a.apply.len());
        if trace {
            let (out_l,out_d)=a.reachable([root]);
            eprintln!("PILOT_FULL_ADD_OP leaf={m} step={step} pivot={:?} width={} out_decisions={out_d} out_terminals={out_l} live_decisions={live_d} live_terminals={live_l} allocated={} apply_cache={} sum_cache={} exact_mul={} exact_add={}",op.pivot,op.out.len(),a.t.len(),a.apply.len(),a.addends.len(),a.products-branch_before,a.sums-sum_before);
        }
    }
    for (_,node) in active {
        if a.top(node)!=0{return Err("ADD non-scalar final factor".into());}
        scalar=a.binary(false,scalar,node)?;
    }
    let execute_ns=exec.elapsed().as_nanos();
    eprintln!("PILOT_FULL_ADD_LEAF leaf={m} ops={} pivots={pivots} width={factor_scope_max} max_live_after_op={max_live} max_live_terminals_after_op={max_live_leaves} allocated={} apply_cache_peak={max_apply} final_sum_cache={} exact_leaf_ops={} restrict_ns={restrict_ns} execute_ns={execute_ns}",plan.ops.len(),a.t.len(),a.addends.len(),a.products+a.sums-add_op_before);
    Ok((a.sum_value(scalar)?,restrict_ns,execute_ns))
}

impl ACircuit<'_> {
    // Rebuild only graph nodes reachable from the exact current factors/scalar.
    // Apply/Sum caches are dispensable; eviction does not affect semantics.
    fn compact_roots(&mut self, roots:&mut [usize])->Result<(),String>{
        fn copy(old:&ACircuit,new:&mut ACircuit,i:usize,map:&mut BTreeMap<usize,usize>)->Result<usize,String>{
            if let Some(&z)=map.get(&i){return Ok(z);}
            let z=match old.t.get(i).ok_or("ADD invalid compaction root or child")?{
                ACell::Leaf(c)=>new.leaf(c.clone())?,
                ACell::Branch(v,l,r)=>{let a=copy(old,new,*l,map)?;let b=copy(old,new,*r,map)?;new.branch(*v,a,b)?},
            };
            map.insert(i,z);Ok(z)
        }
        let mut new=ACircuit{t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),apply:BTreeMap::new(),
            addends:BTreeMap::new(),products:self.products,sums:self.sums,until:self.until,token:self.token};
        let mut map=BTreeMap::new();
        // Keep the caller's IDs in the old arena until every copy succeeds.
        // In particular, a deadline or invalid edge may fail after a prior
        // root was copied. The remap is complete before publishing anything.
        for &r in roots.iter() {copy(self,&mut new,r,&mut map)?;}
        self.check_time()?;
        for r in roots.iter_mut() {*r=map[r];}
        *self=new;Ok(())
    }
    fn dense_factor(&self,i:usize,budget:usize,d:Control<'_>)->Result<Factor<R>,String>{
        deadline(d)?;
        let mut scopes=Scope::new();
        let mut seen=BTreeSet::new();let mut todo=vec![i];
        while let Some(q)=todo.pop() {if !seen.insert(q){continue;}
            if seen.len()%256==0{
                #[cfg(test)]
                if let Some(token)=d.token {token.pause_at_checkpoint("ADD fallback scope");}
                deadline(d)?;
            }
            if let ACell::Branch(v,a,b)=self.t[q]{scopes.insert(v);todo.push(a);todo.push(b);}
        }
        deadline(d)?;
        let scope:Vec<_>=scopes.into_iter().collect();
        if scope.len()>WIDTH || (1usize<<scope.len())>budget{return Err("ADD dense conversion cap".into());}
        let mut values=Vec::with_capacity(1usize<<scope.len());
        for a in 0usize..1usize<<scope.len(){
            if a%4096==0{deadline(d)?;}
            values.push(self.value(i,a,&scope)?.clone());
        }
        deadline(d)?;
        Ok(Factor{scope,values})
    }
}
fn dense_suffix(a:&ACircuit, active:&BTreeMap<usize,usize>, scalar:usize, plan:&Plan,
                start:usize, _bits:u32,d:Control<'_>)
                ->Result<(Cell<R>,u128,u128,usize),String>{
    let start_t=Instant::now();
    let mut fs=Vec::new();let mut cells=0;let mut remap=BTreeMap::new();
    for (&old,&root) in active{
        let f=a.dense_factor(root,LIVE.saturating_sub(plan.extra+cells+a.t.len()),d)?;
        cells+=f.values.len();
        remap.insert(old,fs.len());fs.push(f);
    }
    let s=a.sum_value(scalar)?;
    let mut next=fs.len();let mut ops=Vec::new();
    for op in &plan.ops[start..] {
        let ids=op.ids.iter().map(|id|remap.remove(id).ok_or("ADD suffix scope owner")).collect::<Result<Vec<_>,_>>()?;
        remap.insert(op.dst,next);ops.push(Op{ids,dst:next,out:op.out.clone(),pivot:op.pivot});
        next+=1;
    }
    let convert_ns=start_t.elapsed().as_nanos();
    let solve=Instant::now();
    // The shipped executor validates replay against its plan. Recompute
    // the suffix's expected shapes/cost from the newly converted inputs,
    // instead of passing the whole dense plan's accounting.
    let mut sizes:BTreeMap<_,_>=fs.iter().enumerate().map(|(i,f)|(i,f.values.len())).collect();
    let mut live=cells;
    let mut cost=Cost{peak:live+plan.extra,..Cost::default()};
    for op in &ops {
        let size=1usize<<op.out.len();
        cost.peak=cost.peak.max(live+size+plan.extra);
        if op.pivot.is_some(){cost.width=cost.width.max(op.out.len());cost.work+=2*size*op.ids.len();}
        else {cost.joins+=1;cost.work+=2*size;}
        let consumed=op.ids.iter().try_fold(0,|a,i|sizes.remove(i).map(|n|a+n).ok_or("ADD suffix cost owner"))?;
        live=live+size-consumed;
        sizes.insert(op.dst,size);
    }
    if cost.work>WORK || cost.peak>LIVE || cost.width>WIDTH{return Err("ADD dense suffix cap".into());}
    let suffix=Plan{ops,cost,extra:plan.extra};
    // The stock Dense executor rounds intermediate MPFR values. Do not
    // convert those back into rationals and mix them with exact branch counts.
    let out=exact_dense_suffix(fs,s,&suffix,a.t.len(),d)?;
    Ok((out,convert_ns,solve.elapsed().as_nanos(),cells))
}

// Dense fallback bounded by existing plan limits, retained ADD arena cells,
// operation deadlines and the existing exact rational bit cap.
fn exact_dense_suffix(fs:Vec<Factor<R>>, mut scalar:Cell<R>, plan:&Plan, arena:usize,
                      d:Control<'_>)->Result<Cell<R>,String> {
    let mut tables:BTreeMap<_,_>=fs.into_iter().enumerate().collect();
    if plan.cost.peak.saturating_add(arena)>LIVE{return Err("ADD exact Dense live cap".into());}
    for op in &plan.ops {
        deadline(d)?;
        let bucket=op.ids.iter().map(|i|tables.remove(i).ok_or("ADD exact Dense owner"))
            .collect::<Result<Vec<_>,_>>()?;
        if op.out.len()>WIDTH || !op.out.windows(2).all(|w| w[0]<w[1])
            || op.out.iter().any(|u| Some(*u)==op.pivot) {
            return Err("ADD exact Dense invalid scope".into());
        }
        let projections=bucket.iter().map(|f|f.scope.iter().map(|&u|
            if Some(u)==op.pivot {Ok(None)} else {
                op.out.binary_search(&u).map(Some).map_err(|_|"ADD exact Dense missing variable")
            }).collect::<Result<Vec<_>,_>>()).collect::<Result<Vec<_>,_>>()?;
        let mut values=Vec::with_capacity(1<<op.out.len());
        for m in 0..(1usize<<op.out.len()) {
            deadline(d)?;
            let mut value=None;
            for b in 0..if op.pivot.is_some(){2}else{1} {
                let mut product=Some(one());
                for (f,axes) in bucket.iter().zip(&projections) {
                    deadline(d)?;
                    let index=axes.iter().enumerate().fold(0,|i,(j,bit)|
                        i|((bit.map_or(b,|k|(m>>k)&1))<<j));
                    product=rscalar(product,f.values[index].clone())?;
                    if product.is_none(){break;}
                }
                value=radd(value,product)?;
            }
            values.push(value);
        }
        if tables.insert(op.dst,Factor{scope:op.out.clone(),values}).is_some(){
            return Err("ADD exact Dense duplicate owner".into());
        }
    }
    for f in tables.into_values() {
        deadline(d)?;
        if !f.scope.is_empty() || f.values.len()!=1{return Err("ADD exact Dense residual scope".into());}
        scalar=rscalar(scalar,f.values.into_iter().next().unwrap())?;
    }
    #[cfg(test)]
    if let Some(token)=d.token {token.pause_at_checkpoint("ADD fallback prepublication");}
    deadline(d)?;
    Ok(scalar)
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
    if std::env::var_os("PILOT_SPARSE").is_some() {
        let mut by_scope=BTreeMap::<usize,(usize,usize,usize,usize)>::new();
        for f in &fs {
            // Only a majority matters for a cheap constant-plus-exceptions
            // representation. Otherwise count all cells conservatively.
            let mut count=0usize;let mut candidate=&f.values[0];
            for x in &f.values {
                 if count==0 {candidate=x;}
                 if x==candidate {count+=1;} else {count-=1;}
            }
            let common=f.values.iter().filter(|&x|x==candidate).count();
            let e=by_scope.entry(f.scope.len()).or_default();
            e.0+=1;e.1+=f.values.len();
            if common*2>f.values.len() {
               e.2+=1;e.3+=1+f.values.len()-common;
            } else {e.3+=f.values.len();}
        }
        eprintln!("PILOT_SPARSE {:?}",by_scope);
    }
    if std::env::var_os("PILOT_SPARSE_JOIN").is_some() {sparse_probe(&fs,pd).map_err(planning_error)?;}
    if std::env::var_os("PILOT_FULL_BUCKET").is_some() {full_bucket_probe(&fs,pd).map_err(planning_error)?;}
    if std::env::var_os("PILOT_APPLY_BUCKET_ADD").is_some() {apply_bucket_add(&fs,pd).map_err(planning_error)?;}
    let phase = Instant::now();
    let choice=choose(&fs,&nodes,&scalar,&local,pd).map_err(planning_error);
    let choose_ns=phase.elapsed().as_nanos();
    if let Err(e)=&choice {
       if std::env::var_os("PILOT_FAIL_PHASE").is_some() { eprintln!("PILOT_FAIL_PHASE local_ns={local_ns} choose_ns={choose_ns} reason={e}"); }
    }
    let (cuts, plans, cost)=choice?;
    let plan_ns = start.elapsed().as_nanos();
    let mut out = None;
    let mut restrict_ns = 0;
    let mut execute_ns = 0;
    if std::env::var_os("PILOT_FULL_ADD_EXEC").is_some(){
        let phase=Instant::now();
        let mut exact=None;
        // Exhausted ADD execution is an explicit resource failure, not a
        // pre-ADD admission rejection eligible for an implicit Auto retry.
        let add_execution_error = |why: String| {
            if why == "exact local bit cap" { "ADD exact bit cap".into() } else { why }
        };
        for (m,plan) in plans.iter().enumerate(){
            let mut a=ACircuit{t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),apply:BTreeMap::new(),
                addends:BTreeMap::new(),products:0,sums:0,until:d.deadline,token:d.token};
            let lift=Instant::now();
            let inputs=fs.iter().map(|f|a.lift(f)).collect::<Result<Vec<_>,_>>()?;
            let s=a.leaf(scalar.clone())?;
            let lift_ns=lift.elapsed().as_nanos();
            eprintln!("PILOT_FULL_ADD_LIFT leaf={m} ns={lift_ns} init_allocated={} init_leaves={} init_decisions={}",a.t.len(),a.leaf.len(),a.branch.len());
            let do_trace=std::env::var_os("PILOT_FULL_ADD_TRACE").is_some();
            let (count,r,e)=total_add_leaf(&mut a,&inputs,s,&cuts,m,plan,d,do_trace,bits)
                .map_err(add_execution_error)?;
            restrict_ns+=r;
            execute_ns+=e+lift_ns;
            exact=radd(exact,count).map_err(add_execution_error)?;
        }
        out=mpfr(exact,bits);
        eprintln!("PILOT_FULL_ADD_DONE phase_ns={}",phase.elapsed().as_nanos());
    } else {
        for (m, plan) in plans.iter().enumerate() {
            let phase = Instant::now();
            let (f, s) = restrict(&fs, &scalar, &cuts, m)?;
            restrict_ns += phase.elapsed().as_nanos();
            let phase = Instant::now();
            out = cadd(out, execute_diagnostic(f, s, plan, bits, d, diagnostics)?);
            execute_ns += phase.elapsed().as_nanos();
        }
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

#[cfg(test)]
mod research_compaction_atomic {
    use super::*;
    fn fixture() -> (ACircuit<'static>, usize) {
        let mut a=ACircuit{
            t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),apply:BTreeMap::new(),
            addends:BTreeMap::new(),products:0,sums:0,
            until:Instant::now()+Duration::from_secs(6),token:None,
        };
        a.leaf(None).unwrap(); // Unreachable and before the active roots.
        let x=a.leaf(Some((decimal("0.5").unwrap(),decimal("-0.25").unwrap()))).unwrap();
        let y=a.leaf(Some((decimal("0.125").unwrap(),decimal("0.375").unwrap()))).unwrap();
        let node=a.branch(2,x,y).unwrap();
        (a,node)
    }
    #[test]
    fn invalid_later_root_returns_without_mutating_earlier_roots() {
        let (mut a,node)=fixture();
        let mut roots=[node,usize::MAX];
        let failure=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a.compact_roots(&mut roots)));
        assert_eq!(roots,[node,usize::MAX],"failed compaction must leave old-arena IDs untouched");
        assert_eq!(a.t.len(),4);
        assert!(matches!(failure, Ok(Err(_))),"invalid root must be a typed failure, not a panic");
        let z=a.sumout(node,2).unwrap();
        assert_eq!(a.sum_value(z).unwrap(),Some((decimal("0.625").unwrap(),decimal("0.125").unwrap())));
    }
    #[test]
    fn success_preserves_skipped_variable_multiplicity_and_root_aliases() {
        let (mut a,node)=fixture();
        let mut roots=[node,node];
        a.compact_roots(&mut roots).unwrap();
        assert_eq!(roots[0],roots[1]); assert_ne!(roots[0],node); assert_eq!(a.t.len(),3);
        let z=a.sumout(roots[0],1).unwrap(); // Absent from both paths but still being summed.
        let z=a.sumout(z,2).unwrap();
        assert_eq!(a.sum_value(z).unwrap(),Some((decimal("1.25").unwrap(),decimal("0.25").unwrap())));
    }
}

#[cfg(test)]
mod research_add_interrupt {
    use super::*;
    fn c(a:&str,b:&str)->Cell<R> { Some((decimal(a).unwrap(),decimal(b).unwrap())) }
    fn fixture()->(ACircuit<'static>, usize,usize,usize) {
        let mut a=ACircuit{
            t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),apply:BTreeMap::new(),
            addends:BTreeMap::new(),products:0,sums:0,until:Instant::now()+Duration::from_secs(6),token:None,
        };
        let one=a.leaf(c("1","0")).unwrap();
        let f=a.lift(&Factor{scope:vec![1,2],values:vec![c("0.5","0.25"),c("0.25","0.5"),c("0.25","-0.125"),c("0.25","-0.125")]}).unwrap();
        let g=a.lift(&Factor{scope:vec![2],values:vec![c("1","0"),c("2","0")]}).unwrap();
        (a,f,g,one)
    }
    fn measure(a:&ACircuit)->(usize,usize,usize) { (a.t.len(),a.leaf.len(),a.branch.len()) }
    fn solve(a:&mut ACircuit,f:usize,g:usize)->Result<usize,String> {
        a.transaction(|a|{
            let p=a.binary(false,f,g)?;
            let p=a.sumout(p,1)?;
            a.sumout(p,2)
        })
    }
    #[test]
    fn capacity_or_timeout_during_apply_and_elimination_leaves_no_partial_nodes() {
        for error in ["ADD resource cap","ADD deadline"] {
            let mut saw_first_apply=false;
            let mut saw_elimination=false;
            for n in 1..80 {
                let (mut a,f,g,_)=fixture(); let before=measure(&a);
                ADD_FAULT.with(|x|x.set(Some((n,error))));
                let result=solve(&mut a,f,g);
                ADD_FAULT.with(|x|x.set(None));
                if let Err(e)=result {
                    assert_eq!(&e,error);
                    saw_first_apply|=a.products>0&&a.sums==0;
                    saw_elimination|=a.sums>0;
                    assert_eq!(measure(&a),before,"failed step left partial graph, n={n}, kind={error}");
                    assert!(a.apply.is_empty()&&a.addends.is_empty());
                    let z=solve(&mut a,f,g).unwrap();
                    // enumerate 00 10 01 11 directly:
                    assert_eq!(a.sum_value(z).unwrap(),c("1.75","0.25"));
                }
            }
            assert!(saw_first_apply&&saw_elimination);
        }
    }
    #[test]
    fn mid_copy_capacity_and_timeout_keep_every_old_root_and_weight() {
        for error in ["ADD resource cap","ADD deadline"] {
            let (mut a,f,g,_)=fixture();
            let before=measure(&a);let mut roots=[f,g,f];
            ADD_FAULT.with(|x|x.set(Some((a.reachable([f]).0+a.reachable([f]).1,error))));
            let result=a.compact_roots(&mut roots);
            ADD_FAULT.with(|x|x.set(None));
            assert_eq!(result.unwrap_err(),error);
            assert_eq!(roots,[f,g,f]);assert_eq!(measure(&a),before);
            let z=solve(&mut a,f,g).unwrap();assert_eq!(a.sum_value(z).unwrap(),c("1.75","0.25"));
        }
    }
    #[test]
    fn repeated_restriction_aborts_clear_temporary_state_and_keep_old_roots() {
        let (mut a,f,g,_)=fixture();
        let before=measure(&a);
        for _ in 0..512 {
            let error=a.transaction(|a|{
                let mut memo=BTreeMap::new();
                let q=a.restrict_bit(f,1,true,&mut memo)?;
                assert_ne!(q,f);
                assert!(measure(a).0>before.0);
                // The second input has not yet been restricted. Model a
                // capacity failure only after the successful first copy.
                ADD_FAULT.with(|x|x.set(Some((0,"ADD resource cap"))));
                a.restrict_bit(g,1,false,&mut memo)
            }).unwrap_err();
            assert_eq!(error,"ADD resource cap");
            assert_eq!(measure(&a),before);
            assert!(a.apply.is_empty()&&a.addends.is_empty());
        }
        let z=solve(&mut a,f,g).unwrap();
        assert_eq!(a.sum_value(z).unwrap(), c("1.75","0.25"));
    }

    #[test]
    fn fallback_preserves_nondyadic_terms_and_respects_shared_control() {
        let (mut a,_,_,one)=fixture();
        let f=a.lift(&Factor{scope:vec![1],values:vec![c("0.1","0.2"),c("0.2","-0.1")]}).unwrap();
        let mut active=BTreeMap::from([(0,f)]);
        let plan=Plan{ops:vec![Op{ids:vec![0],dst:1,out:vec![],pivot:Some(1)}],
            cost:Cost::default(),extra:0};
        let d=Control::from(Instant::now()+Duration::from_secs(6));
        let (got,_,_,_)=dense_suffix(&a,&active,one,&plan,0,100,d).unwrap();
        assert_eq!(got,c("0.3","0.1"),"rounded Dense value cannot be published as exact rational for later cross-branch accumulation");
        assert_eq!(radd(got,c("-0.3","-0.1")).unwrap(),c("0","0"));
        // Expired shared budget or cancellation must not publish a scalar.
        let expired=Control::from(Instant::now());
        assert_eq!(dense_suffix(&a,&active,one,&plan,0,100,expired).unwrap_err(),"prejoin deadline");
        let token=CancellationToken::new();token.cancel();
        let cancelled=Control{token:Some(&token),..d};
        assert_eq!(dense_suffix(&a,&active,one,&plan,0,100,cancelled).unwrap_err(),"solver cancelled");
        active.clear();
    }
}

#[cfg(test)]
mod cache_unwind_boundary {
    use super::*;
    fn init() -> (ACircuit<'static>, usize, usize, usize, usize){
        let mut a=ACircuit{token:None,t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),
            apply:BTreeMap::new(),addends:BTreeMap::new(),products:0,sums:0,
            until:Instant::now()+Duration::from_secs(6)};
        let one=a.leaf(Some((decimal("1").unwrap(),decimal("0").unwrap()))).unwrap();
        let two=a.leaf(Some((decimal("2").unwrap(),decimal("0").unwrap()))).unwrap();
        let four=a.leaf(Some((decimal("4").unwrap(),decimal("0").unwrap()))).unwrap();
        let root=a.branch(2,one,two).unwrap();
        (a,one,two,four,root)
    }
    #[test]
    fn dense_fallback_cancels_at_inflight_scope_checkpoint() {
        let (mut a,one,two,_,_)=init();
        let mut root=two;
        for v in 3..603 {root=a.branch(v,one,root).unwrap();}
        let token=CancellationToken::new();
        let (reached_tx,reached_rx)=std::sync::mpsc::channel();
        let (resume_tx,resume_rx)=std::sync::mpsc::sync_channel(0);
        *token.checkpoint_probe.lock().unwrap()=Some(crate::CheckpointProbe{
            reason:"ADD fallback scope",reached:reached_tx,resume:resume_rx
        });
        let d=Control{deadline:a.until,token:Some(&token)};
        let size=a.t.len();
        std::thread::scope(|s|{
            let solver=s.spawn(||a.dense_factor(root,1,d).err());
            if reached_rx.recv_timeout(Duration::from_millis(300)).is_err() {
                assert_eq!(solver.join().unwrap().as_deref(),Some("solver cancelled"),
                           "scope scan did not expose an in-flight checkpoint");
                return;
            }
            token.cancel();
            resume_tx.send(()).unwrap();
            assert_eq!(solver.join().unwrap().as_deref(),Some("solver cancelled"));
        });
        assert_eq!(a.t.len(),size);
        assert_eq!(a.sum_value(one).unwrap(),Some((decimal("1").unwrap(),decimal("0").unwrap())));
    }
    #[test]
    fn exhausted_fallback_control_precedes_scope_and_budget_diagnostics() {
        let (a,one,two,_,root)=init();
        let expired=Control::from(Instant::now());
        assert_eq!(a.dense_factor(root,0,expired).err().as_deref(),Some("prejoin deadline"));
        let token=CancellationToken::new(); token.cancel();
        let cancelled=Control{deadline:a.until,token:Some(&token)};
        assert_eq!(a.dense_factor(root,0,cancelled).err().as_deref(),Some("solver cancelled"));
        let dense=a.dense_factor(root,2,Control::from(a.until)).unwrap();
        assert_eq!(dense.scope,vec![2]);
        assert_eq!(dense.values,vec![a.sum_value(one).unwrap(),a.sum_value(two).unwrap()]);
    }
    #[test]
    fn binary_unwind_respects_cache_cap() {
        let (mut a,one,two,_,root)=init();
        // Fill with unrelated keys as boundary instrumentation; queries only hit valid seeded entries.
        for i in 1..47999 { a.apply.insert((true,i,usize::MAX),one); }
        a.apply.insert((false,two,one),two);
        assert_eq!(a.apply.len(),47999);
        let original=a.t.len();
        let err=a.transaction(|a|a.binary(false,root,one));
        assert_eq!(err,Err("ADD resource cap".into()),"parent insertion crossed Apply cap: {}",a.apply.len());
        assert_eq!(a.t.len(),original);
        assert!(a.apply.is_empty());
        assert_eq!(a.binary(false,root,one).unwrap(),root);
    }
    #[test]
    fn sumout_unwind_respects_cache_cap() {
        let (mut a,one,two,four,root)=init();
        let doubled=a.branch(2,two,four).unwrap();
        for i in 10..48008 { a.addends.insert((i,1),one); }
        a.addends.insert((two,1),four);
        assert_eq!(a.addends.len(),47999);
        let original=a.t.len();
        let err=a.transaction(|a|a.sumout(root,1));
        assert_eq!(err,Err("ADD resource cap".into()),"parent insertion crossed sum-out cap: {}",a.addends.len());
        assert_eq!(a.t.len(),original);
        assert!(a.addends.is_empty());
        assert_eq!(a.sumout(root,1).unwrap(),doubled);
    }
}

#[cfg(test)]
mod late_real_fallback {
    use super::*;
    fn c(re:&str,im:&str)->Cell<R> {
        Some((decimal(re).unwrap(),decimal(im).unwrap()))
    }
    fn both(d:Control<'_>) -> (Result<(Cell<R>,u128,u128),String>,bool) {
        let mut a=ACircuit{token:d.token,t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),
            apply:BTreeMap::new(),addends:BTreeMap::new(),products:0,sums:0,until:d.deadline};
        let one=a.leaf(c("1","0")).unwrap();
        let f=a.lift(&Factor{scope:vec![1,2],values:vec![c("0.5","0.25"),c("0.25","0.5"),c("0.25","-0.125"),c("0.25","-0.125")]}).unwrap();
        let g=a.lift(&Factor{scope:vec![2],values:vec![c("1","0"),c("2","0")]}).unwrap();
        let plan=Plan{ops:vec![
            Op{ids:vec![0,1],dst:2,out:vec![2],pivot:Some(1)},
            Op{ids:vec![2],dst:3,out:vec![],pivot:Some(2)},
        ],cost:Cost::default(),extra:0};
        // Scope conversion uses these exact original roots after the failed Apply.
        let n=a.t.len();
        ADD_FAULT.with(|x|x.set(Some((4,"ADD resource cap"))));
        let out=total_add_leaf(&mut a,&[f,g],one,&[],0,&plan,d,false,100);
        assert!(ADD_FAULT.with(|x|x.get().is_none()),"did not reach injected cap");
        let intact=a.t.len()==n && a.apply.is_empty() && a.addends.is_empty()
            && a.value(f,0,&[1,2]).unwrap()==&c("0.5","0.25");
        (out,intact)
    }
    #[test]
    #[ignore="research isolated process: run under PILOT_ADD_ATOMIC_RETRY=1"]
    fn declines_at_publication_on_original_deadline() {
        assert!(std::env::var_os("PILOT_ADD_ATOMIC_RETRY").is_some());
        let (control,intact)=both(Control::from(Instant::now()+Duration::from_secs(6)));
        assert!(intact);
        // Independent exact table dot product:
        // 0.5+0.25i + 0.25+0.5i + 2*(0.25-0.125i + 0.25-0.125i)
        assert_eq!(control.unwrap().0,c("1.75","0.25"));
        let token=CancellationToken::new();
        let (reached_tx,reached_rx)=std::sync::mpsc::channel();
        let (resume_tx,resume_rx)=std::sync::mpsc::sync_channel(0);
        *token.checkpoint_probe.lock().unwrap()=Some(crate::CheckpointProbe{
            reason:"ADD fallback prepublication",reached:reached_tx,resume:resume_rx
        });
        let expires=Instant::now()+Duration::from_millis(700);
        let d=Control{deadline:expires,token:Some(&token)};
        std::thread::scope(|s|{
            let worker=s.spawn(||both(d));
            if reached_rx.recv_timeout(Duration::from_millis(500)).is_err() {
                let (out,_)=worker.join().unwrap();
                panic!("missing prepublication hook; uncontrolled result: {out:?}");
            }
            while let Some(remaining)=expires.checked_duration_since(Instant::now()) {
                std::thread::sleep(remaining+Duration::from_millis(1));
            }
            resume_tx.send(()).unwrap();
            let (out,intact)=worker.join().unwrap();
            assert_eq!(out.unwrap_err(),"prejoin deadline");
            assert!(intact);
        });
    }
}

#[cfg(test)]
mod rollback_full_witness {
    use super::*;

    fn c(re:&str,im:&str)->Cell<R> {
        Some((decimal(re).unwrap(),decimal(im).unwrap()))
    }

    #[derive(Debug,PartialEq,Eq)]
    struct Snapshot {
        nodes: Vec<(Option<(usize,usize,usize)>,Cell<R>)>,
        leaves: BTreeMap<Cell<R>,usize>,
        branches: BTreeMap<(usize,usize,usize),usize>,
        roots: [usize;2],
        truth: Vec<Vec<Cell<R>>>,
    }

    fn snapshot(a:&ACircuit<'_>, roots:[usize;2])->Snapshot {
        Snapshot{
            nodes:a.t.iter().map(|x|match x {
                ACell::Leaf(v)=>(None,v.clone()),
                ACell::Branch(v,l,r)=>(Some((*v,*l,*r)),None),
            }).collect(),
            leaves:a.leaf.clone(),
            branches:a.branch.clone(),
            roots,
            // Includes nonconsecutive actual variable IDs and absent var 4.
            truth:roots.iter().map(|&z|(0..8)
                .map(|i|a.value(z,i,&[1,4,7]).unwrap().clone()).collect()).collect(),
        }
    }

    #[test]
    fn failed_apply_and_multi_root_copy_keep_full_mapping_and_signed_weights() {
        let original_deadline=Instant::now()+Duration::from_secs(6);
        let token=CancellationToken::new();
        let mut a=ACircuit{token:Some(&token),t:vec![],leaf:BTreeMap::new(),branch:BTreeMap::new(),
            apply:BTreeMap::new(),addends:BTreeMap::new(),products:0,sums:0,until:original_deadline};
        let irrelevant=a.leaf(c("99","-99")).unwrap();
        assert_eq!(irrelevant,0);
        let f=a.lift(&Factor{scope:vec![1,7],values:vec![c("0.5","0.25"),c("0.25","0.5"),c("0.25","-0.125"),c("0.25","-0.125")]}).unwrap();
        let g=a.lift(&Factor{scope:vec![7],values:vec![c("1","0"),c("2","0")]}).unwrap();
        let mut roots=[g,f]; // Reversing copy order guarantees g receives a new ID.
        let expected=snapshot(&a,roots);
        for error in ["ADD resource cap","ADD deadline"] {
            ADD_FAULT.with(|x|x.set(Some((4,error))));
            let aborted=a.transaction(|a|a.binary(false,f,g));
            assert_eq!(aborted,Err(error.into()));
            assert!(a.products>0&&a.apply.is_empty()&&a.addends.is_empty());
            assert_eq!(snapshot(&a,roots),expected);
            assert_eq!(a.until,original_deadline);
            assert!(std::ptr::eq(a.token.unwrap(),&token));

            let (leaf,branches)=a.reachable([g]);
            ADD_FAULT.with(|x|x.set(Some((leaf+branches,error))));
            assert_eq!(a.compact_roots(&mut roots),Err(error.into()));
            assert_eq!(snapshot(&a,roots),expected);
            assert_eq!(a.until,original_deadline);
            assert!(std::ptr::eq(a.token.unwrap(),&token));
        }

        a.compact_roots(&mut roots).unwrap();
        assert_ne!(roots,expected.roots);
        assert_eq!(snapshot(&a,roots).truth,expected.truth);
        assert!(!a.leaf.contains_key(&c("99","-99")));
        let z=a.binary(false,roots[1],roots[0]).unwrap();
        let z=a.sumout(z,1).unwrap();
        let z=a.sumout(z,7).unwrap();
        // Enumerating 00,01,10,11 gives 7/4+i/4; absent variable 4 doubles it.
        assert_eq!(a.sum_value(z).unwrap(),c("1.75","0.25"));
        let z=a.sumout(z,4).unwrap();
        assert_eq!(a.sum_value(z).unwrap(),c("3.5","0.5"));
    }
}
