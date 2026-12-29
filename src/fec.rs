//! Yedek parçalar (Reed-Solomon, Cauchy matrisi): `m` yedekle, hangileri olursa olsun
//! `m` kayıp parça yeniden istenmeden tamamlanır.

use std::sync::OnceLock;

/// Bir gruptaki en çok veri ve yedek parçası.
pub const BLOCK: usize = 64;

struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

fn gf() -> &'static Gf {
    static T: OnceLock<Gf> = OnceLock::new();
    T.get_or_init(|| {
        let mut g = Gf { exp: [0; 512], log: [0; 256] };
        let mut x = 1u16;
        for i in 0..255 {
            (g.exp[i], g.exp[i + 255]) = (x as u8, x as u8);
            g.log[x as usize] = i as u8;
            x = x << 1 ^ if x & 0x80 != 0 { 0x11d } else { 0 };
        }
        g
    })
}

fn mul(a: u8, b: u8) -> u8 {
    let g = gf();
    if a == 0 || b == 0 {
        0
    } else {
        g.exp[g.log[a as usize] as usize + g.log[b as usize] as usize]
    }
}

fn inv(a: u8) -> u8 {
    let g = gf();
    g.exp[255 - g.log[a as usize] as usize]
}

/// Yedek `i` içinde veri `j`nin katsayısı. İki küme kesişmediği için hiç sıfıra bölünmez.
fn coef(i: usize, j: usize) -> u8 {
    inv(i as u8 ^ (BLOCK + j) as u8)
}

/// `to` ^= `c` * `from`
fn add(to: &mut [u8], from: &[u8], c: u8) {
    let mut t = [0u8; 256];
    for (i, v) in t.iter_mut().enumerate() {
        *v = mul(c, i as u8);
    }
    to.iter_mut().zip(from).for_each(|(a, b)| *a ^= t[*b as usize]);
}

/// Bütün parçalar aynı boyda olmalı.
pub fn parity(data: &[&[u8]], m: usize) -> Vec<Vec<u8>> {
    debug_assert!(data.len() <= BLOCK && m <= BLOCK);
    (0..m)
        .map(|i| {
            let mut p = vec![0u8; data[0].len()];
            data.iter().enumerate().for_each(|(j, d)| add(&mut p, d, coef(i, j)));
            p
        })
        .collect()
}

/// Eksik verileri yedeklerden tamamlar. Yedek yetmezse `false`.
pub fn repair(data: &mut [Option<Vec<u8>>], spare: &[(usize, Vec<u8>)]) -> bool {
    let gone: Vec<usize> = (0..data.len()).filter(|j| data[*j].is_none()).collect();
    if gone.len() > spare.len() {
        return false;
    }
    let n = gone.len();
    let mut a: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut b: Vec<Vec<u8>> = Vec::with_capacity(n);
    for (i, p) in &spare[..n] {
        let mut s = p.clone();
        for (j, d) in data.iter().enumerate() {
            if let Some(d) = d {
                add(&mut s, d, coef(*i, j));
            }
        }
        a.push(gone.iter().map(|j| coef(*i, *j)).collect());
        b.push(s);
    }
    for c in 0..n {
        let Some(p) = (c..n).find(|r| a[*r][c] != 0) else { return false };
        a.swap(c, p);
        b.swap(c, p);
        let k = inv(a[c][c]);
        a[c].iter_mut().for_each(|v| *v = mul(*v, k));
        b[c].iter_mut().for_each(|v| *v = mul(*v, k));
        let (row, val) = (a[c].clone(), b[c].clone());
        for r in (0..n).filter(|r| *r != c) {
            let k = a[r][c];
            if k != 0 {
                add(&mut a[r], &row, k);
                add(&mut b[r], &val, k);
            }
        }
    }
    gone.into_iter().zip(b).for_each(|(j, v)| data[j] = Some(v));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_any_loss_up_to_the_spare_count() {
        let mut seed = 7u32;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) as usize % n
        };
        for round in 0..200 {
            let (k, m) = (1 + rnd(BLOCK), 1 + rnd(12));
            let all: Vec<Vec<u8>> = (0..k).map(|_| (0..50).map(|_| rnd(256) as u8).collect()).collect();
            let refs: Vec<&[u8]> = all.iter().map(|v| &v[..]).collect();
            let mut spare: Vec<_> = parity(&refs, m).into_iter().enumerate().collect();
            let mut got: Vec<_> = all.iter().cloned().map(Some).collect();
            let lose = (1 + rnd(m)).min(k);
            // Bazen yedeklerin kendisi de kaybolur.
            while spare.len() > lose {
                spare.remove(rnd(spare.len()));
            }
            while got.iter().filter(|g| g.is_none()).count() < lose {
                got[rnd(k)] = None;
            }
            assert!(repair(&mut got, &spare), "tur {round}");
            assert!(got.iter().zip(&all).all(|(a, b)| a.as_ref() == Some(b)), "tur {round}: k={k} m={m}");
        }
    }

    #[test]
    fn gives_up_when_too_much_is_lost() {
        let d = [1u8; 4];
        let p = parity(&[&d, &d, &d], 1);
        assert!(!repair(&mut [None, None, Some(d.to_vec())], &[(0, p[0].clone())]));
    }
}
