//! Forward error correction for the video stream: a systematic Reed-Solomon erasure code over
//! GF(2^8) with a Cauchy matrix.
//!
//! A block of `d` data shards gets `p` parity shards; any `d` of the `d + p` rebuild the data.
//! Parity shard `i` is `sum_j C[i][j] * data_j` with `C[i][j] = 1 / (x_i + y_j)`, `y_j = j` and
//! `x_i = d + i` (so `d + p <= 256`). Every square submatrix of a Cauchy matrix is invertible,
//! which is what makes any `d` shards enough. Shards shorter than the block's shard length (a
//! frame's last one) count as padded with zeros.

use std::sync::OnceLock;

/// Most shards (data + parity) a block can have: GF(2^8) has 256 elements.
pub const MAX_SHARDS: usize = 256;

struct Tables {
    exp: [u8; 512],
    log: [u8; 256],
    /// `mul[a][b] = a * b`, for the inner loops.
    mul: Box<[[u8; 256]; 256]>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        // Generator 2 of GF(2^8) with the polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d).
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for (i, e) in exp.iter_mut().take(255).enumerate() {
            *e = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        let mut mul = Box::new([[0u8; 256]; 256]);
        for a in 1..256 {
            for b in 1..256 {
                mul[a][b] = exp[log[a] as usize + log[b] as usize];
            }
        }
        Tables { exp, log, mul }
    })
}

fn mul(a: u8, b: u8) -> u8 {
    tables().mul[a as usize][b as usize]
}

fn inv(a: u8) -> u8 {
    debug_assert!(a != 0);
    let t = tables();
    t.exp[255 - t.log[a as usize] as usize]
}

/// The Cauchy coefficient of data shard `j` in parity shard `i` of a block of `d` data shards.
fn coefficient(d: usize, i: usize, j: usize) -> u8 {
    inv(((d + i) as u8) ^ (j as u8))
}

/// `out ^= c * src` (src may be shorter than out: the rest counts as zeros).
fn mul_add(out: &mut [u8], c: u8, src: &[u8]) {
    if c == 0 {
        return;
    }
    let row = &tables().mul[c as usize];
    for (o, s) in out.iter_mut().zip(src) {
        *o ^= row[*s as usize];
    }
}

/// Parity shards for `data` (each at most `shard_len` bytes). `parity.len()` parity shards are
/// written, each `shard_len` bytes.
pub fn encode(data: &[&[u8]], shard_len: usize, parity: &mut [Vec<u8>]) {
    let d = data.len();
    assert!(d + parity.len() <= MAX_SHARDS, "{} + {} shards", d, parity.len());
    for (i, p) in parity.iter_mut().enumerate() {
        p.clear();
        p.resize(shard_len, 0);
        for (j, src) in data.iter().enumerate() {
            mul_add(p, coefficient(d, i, j), src);
        }
    }
}

/// Rebuilds the missing data shards of a block: `shards[..d]` are the data, the rest parity,
/// `None` where lost. Received data shards may be shorter than `shard_len` (padded with
/// zeros); rebuilt ones are `shard_len` long. Returns false if fewer than `d` shards arrived.
pub fn reconstruct(shards: &mut [Option<Vec<u8>>], d: usize, shard_len: usize) -> bool {
    let missing: Vec<usize> = (0..d).filter(|&j| shards[j].is_none()).collect();
    if missing.is_empty() {
        return true;
    }
    let parity: Vec<usize> = (d..shards.len()).filter(|&i| shards[i].is_some()).take(missing.len()).collect();
    if parity.len() < missing.len() {
        return false;
    }
    let m = missing.len();
    // Each received parity shard, minus what the received data shards contribute, is a
    // combination of the missing ones: solve A * missing = rhs, A[r][k] = C[parity r][missing k].
    let mut rhs: Vec<Vec<u8>> = parity
        .iter()
        .map(|&pi| {
            let i = pi - d;
            let mut v = shards[pi].clone().unwrap();
            v.resize(shard_len, 0);
            for (j, s) in shards[..d].iter().enumerate() {
                if let Some(s) = s {
                    mul_add(&mut v, coefficient(d, i, j), s);
                }
            }
            v
        })
        .collect();
    let mut a: Vec<Vec<u8>> =
        parity.iter().map(|&pi| missing.iter().map(|&j| coefficient(d, pi - d, j)).collect()).collect();
    // Gauss-Jordan elimination, the right-hand sides alongside.
    for col in 0..m {
        let Some(pivot) = (col..m).find(|&r| a[r][col] != 0) else { return false };
        a.swap(col, pivot);
        rhs.swap(col, pivot);
        let scale = inv(a[col][col]);
        for v in a[col].iter_mut() {
            *v = mul(*v, scale);
        }
        let row = &tables().mul[scale as usize];
        for v in rhs[col].iter_mut() {
            *v = row[*v as usize];
        }
        for r in 0..m {
            if r != col && a[r][col] != 0 {
                let f = a[r][col];
                let (src_a, src_rhs) = (a[col].clone(), rhs[col].clone());
                for (x, s) in a[r].iter_mut().zip(&src_a) {
                    *x ^= mul(f, *s);
                }
                mul_add(&mut rhs[r], f, &src_rhs);
            }
        }
    }
    for (k, j) in missing.into_iter().enumerate() {
        shards[j] = Some(std::mem::take(&mut rhs[k]));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(d: usize, p: usize, len: usize, seed: u32) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let mut x = seed;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        // The last data shard is short, as a frame's last datagram is.
        let data: Vec<Vec<u8>> =
            (0..d).map(|j| (0..if j == d - 1 { len / 3 } else { len }).map(|_| rnd() as u8).collect()).collect();
        let refs: Vec<&[u8]> = data.iter().map(|v| v.as_slice()).collect();
        let mut parity = vec![Vec::new(); p];
        encode(&refs, len, &mut parity);
        (data, parity)
    }

    #[test]
    fn field_inverse() {
        for a in 1..=255u8 {
            assert_eq!(mul(a, inv(a)), 1, "{a}");
        }
    }

    #[test]
    fn rebuilds_any_d_of_d_plus_p() {
        let (d, p, len) = (12, 4, 100);
        let (data, parity) = block(d, p, len, 7);
        // Every way of losing up to p shards from a sliding window, plus scattered ones.
        let mut patterns: Vec<Vec<usize>> = Vec::new();
        for start in 0..d + p {
            for n in 1..=p {
                patterns.push((start..start + n).map(|i| i % (d + p)).collect());
            }
        }
        patterns.push(vec![0, 5, 11, 13]);
        patterns.push(vec![1, 2, 3, 4]);
        for lost in patterns {
            let mut shards: Vec<Option<Vec<u8>>> = data.iter().chain(&parity).cloned().map(Some).collect();
            for &i in &lost {
                shards[i] = None;
            }
            assert!(reconstruct(&mut shards, d, len), "{lost:?}");
            for j in 0..d {
                let got = shards[j].as_ref().unwrap();
                assert_eq!(&got[..data[j].len()], &data[j][..], "shard {j}, lost {lost:?}");
                assert!(got[data[j].len()..].iter().all(|&b| b == 0));
            }
        }
    }

    #[test]
    fn too_many_losses_fail() {
        let (d, p, len) = (8, 2, 40);
        let (data, parity) = block(d, p, len, 3);
        let mut shards: Vec<Option<Vec<u8>>> = data.iter().chain(&parity).cloned().map(Some).collect();
        shards[0] = None;
        shards[1] = None;
        shards[8] = None;
        assert!(!reconstruct(&mut shards, d, len));
    }

    #[test]
    fn largest_block() {
        let (d, p, len) = (200, 56, 64);
        let (data, parity) = block(d, p, len, 11);
        let mut shards: Vec<Option<Vec<u8>>> = data.iter().chain(&parity).cloned().map(Some).collect();
        for j in (0..d).step_by(4).take(p) {
            shards[j] = None;
        }
        assert!(reconstruct(&mut shards, d, len));
        assert_eq!(shards[4].as_ref().unwrap(), &data[4]);
    }
}
