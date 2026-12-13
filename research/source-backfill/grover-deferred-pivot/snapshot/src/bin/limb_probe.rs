use rug::{Float,Integer,Rational};
use std::{env,fs,hint::black_box};
fn rss_kib()->u64{
    let status=fs::read_to_string("/proc/self/status").unwrap();
    status.lines().find(|s|s.starts_with("VmRSS:")).unwrap().split_ascii_whitespace().nth(1).unwrap().parse().unwrap()
}
fn main(){
    let args:Vec<_>=env::args().collect();
    let bits:u32=args[2].parse().unwrap();
    let cells=16384;
    let before=rss_kib();
    let after;
    if args[1]=="mpfr" {
        let values:Vec<_>=(0..cells).map(|i|(Float::with_val(bits,i+1),Float::with_val(bits,-(i+1)))).collect();
        black_box(&values);
        after=rss_kib();
    } else {
        let den:Integer=Integer::from(1)<<bits;
        let base:Integer=Integer::from(1)<<(bits-1);
        let values:Vec<_>=(0..cells).map(|i|{
            let n=Integer::from(&base+Integer::from(2*i+1));
            (Rational::from((n.clone(),den.clone())),Rational::from((-n,den.clone())))
        }).collect();
        assert_eq!(values[cells as usize-1].0.numer().significant_bits(),bits);
        assert_eq!(values[cells as usize-1].0.denom().significant_bits(),bits+1);
        black_box(&values);
        after=rss_kib();
    }
    println!("{} bits={} cells={} before_kib={} after_kib={} delta_kib={}",args[1],bits,cells,before,after,after.saturating_sub(before));
}
