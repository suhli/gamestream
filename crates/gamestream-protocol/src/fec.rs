//! Pure-Rust Reed-Solomon Forward Error Correction over GF(2^8) (primitive polynomial `0x11D`).
//!
//! Uses a systematic Vandermonde generator matrix (`I_k` top block, `P` parity block)
//! matching the GF(2^8) field and systematic matrix structure used by `moonlight-common-c` (`rs.c`)
//! and Sunshine (`nanors` / `reedsolomon`).

use crate::ProtocolError;

/// Primitive polynomial for GF(2^8): x^8 + x^4 + x^3 + x^2 + 1 = 0x11D.
const GF_POLY: u16 = 0x11D;

/// Precomputed GF(2^8) lookup tables.
struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
}

impl GfTables {
    const fn build() -> Self {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        let mut i = 0usize;
        while i < 255 {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= GF_POLY;
            }
            i += 1;
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        Self { exp, log }
    }

    #[inline]
    fn mul(&self, a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            0
        } else {
            self.exp[self.log[a as usize] as usize + self.log[b as usize] as usize]
        }
    }

    #[inline]
    fn inv(&self, a: u8) -> u8 {
        debug_assert!(a != 0);
        self.exp[255 - self.log[a as usize] as usize]
    }

    #[inline]
    fn pow(&self, a: u8, p: usize) -> u8 {
        if p == 0 {
            return 1;
        }
        if a == 0 {
            return 0;
        }
        let idx = (self.log[a as usize] as usize * p) % 255;
        self.exp[idx]
    }
}

static GF: GfTables = GfTables::build();

/// Systematic Reed-Solomon(k = `data_shards`, m = `parity_shards`) codec over GF(2^8).
#[derive(Debug, Clone)]
pub struct ReedSolomonCodec {
    data_shards: usize,
    parity_shards: usize,
    /// Full `(data_shards + parity_shards) * data_shards` systematic generator matrix (row-major).
    /// Top `data_shards` rows form `I_k`; bottom `parity_shards` rows compute parity shards.
    matrix: Vec<u8>,
}

impl ReedSolomonCodec {
    /// Construct a systematic RS(`data_shards`, `parity_shards`) codec.
    /// Requires `data_shards >= 1`, `parity_shards >= 1`, `data_shards + parity_shards <= 255`.
    pub fn new(data_shards: usize, parity_shards: usize) -> Result<Self, ProtocolError> {
        let total = data_shards + parity_shards;
        if data_shards == 0 || parity_shards == 0 || total > 255 {
            return Err(ProtocolError::Fec(format!(
                "invalid RS shard counts: data={data_shards}, parity={parity_shards}"
            )));
        }

        // Build Vandermonde matrix V (total x data_shards): V[r][c] = r^c (with 0^0 = 1).
        // Matches Luigi Rizzo / moonlight-common-c rs.c Vandermonde matrix construction.
        let mut v = vec![0u8; total * data_shards];
        for r in 0..total {
            for c in 0..data_shards {
                v[r * data_shards + c] = if r == 0 && c == 0 {
                    1
                } else {
                    GF.pow(r as u8, c)
                };
            }
        }

        // Invert top k x k submatrix of V and multiply V * V_top^{-1} to make top k rows = I_k.
        let top = v[..data_shards * data_shards].to_vec();
        let top_inv = invert_matrix(&top, data_shards)?;
        let matrix = mat_mul(&v, total, data_shards, &top_inv, data_shards);

        Ok(Self {
            data_shards,
            parity_shards,
            matrix,
        })
    }

    pub fn data_shards(&self) -> usize {
        self.data_shards
    }

    pub fn parity_shards(&self) -> usize {
        self.parity_shards
    }

    pub fn total_shards(&self) -> usize {
        self.data_shards + self.parity_shards
    }

    /// Encode `data_shards` equal-length slices into `parity_shards` output buffers.
    pub fn encode(&self, data: &[&[u8]], parity_out: &mut [Vec<u8>]) -> Result<(), ProtocolError> {
        if data.len() != self.data_shards || parity_out.len() != self.parity_shards {
            return Err(ProtocolError::Fec(format!(
                "shard slice count mismatch: got ({}, {}), expected ({}, {})",
                data.len(),
                parity_out.len(),
                self.data_shards,
                self.parity_shards
            )));
        }
        let shard_len = data[0].len();
        if data.iter().any(|s| s.len() != shard_len) {
            return Err(ProtocolError::Fec("unequal data shard lengths".into()));
        }

        for (p_idx, p_buf) in parity_out.iter_mut().enumerate() {
            p_buf.clear();
            p_buf.resize(shard_len, 0);
            let row = (self.data_shards + p_idx) * self.data_shards;
            for (d_idx, d_shard) in data.iter().enumerate() {
                let coeff = self.matrix[row + d_idx];
                if coeff == 0 {
                    continue;
                }
                gf_addmul_slice(p_buf, d_shard, coeff);
            }
        }
        Ok(())
    }

    /// Reconstruct missing shards in-place when at least `data_shards` shards are present.
    pub fn reconstruct(&self, shards: &mut [Option<Vec<u8>>]) -> Result<(), ProtocolError> {
        if shards.len() != self.total_shards() {
            return Err(ProtocolError::Fec(
                "invalid total shard array length".into(),
            ));
        }

        let shard_len = shards
            .iter()
            .flatten()
            .next()
            .map(|s| s.len())
            .ok_or_else(|| ProtocolError::Fec("no shards present".into()))?;

        // Fast path: all data shards already present
        if shards[..self.data_shards].iter().all(|s| s.is_some()) {
            return Ok(());
        }

        // Pick the first `data_shards` available shards
        let mut present_indices = Vec::with_capacity(self.data_shards);
        for (idx, shard) in shards.iter().enumerate() {
            if let Some(s) = shard {
                if s.len() != shard_len {
                    return Err(ProtocolError::Fec(
                        "mismatched shard length during decode".into(),
                    ));
                }
                present_indices.push(idx);
                if present_indices.len() == self.data_shards {
                    break;
                }
            }
        }

        if present_indices.len() < self.data_shards {
            return Err(ProtocolError::Fec(format!(
                "insufficient shards to recover: have {}, need {}",
                present_indices.len(),
                self.data_shards
            )));
        }

        // Build k x k submatrix from present shard rows and invert it
        let mut sub = vec![0u8; self.data_shards * self.data_shards];
        for (row_out, &shard_idx) in present_indices.iter().enumerate() {
            let src = shard_idx * self.data_shards;
            let dst = row_out * self.data_shards;
            sub[dst..dst + self.data_shards]
                .copy_from_slice(&self.matrix[src..src + self.data_shards]);
        }
        let inv = invert_matrix(&sub, self.data_shards)?;

        // Reconstruct any missing data shards
        let mut recovered: Vec<(usize, Vec<u8>)> = Vec::new();
        for missing_idx in 0..self.data_shards {
            if shards[missing_idx].is_some() {
                continue;
            }
            let mut buf = vec![0u8; shard_len];
            let inv_row = missing_idx * self.data_shards;
            for (col, &present_idx) in present_indices.iter().enumerate() {
                let coeff = inv[inv_row + col];
                if coeff == 0 {
                    continue;
                }
                let src = shards[present_idx].as_ref().unwrap();
                gf_addmul_slice(&mut buf, src, coeff);
            }
            recovered.push((missing_idx, buf));
        }

        for (idx, buf) in recovered {
            shards[idx] = Some(buf);
        }
        Ok(())
    }
}

#[inline]
fn gf_addmul_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d ^= s;
        }
        return;
    }
    let log_c = GF.log[coeff as usize] as usize;
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        if s != 0 {
            *d ^= GF.exp[GF.log[s as usize] as usize + log_c];
        }
    }
}

fn mat_mul(a: &[u8], a_rows: usize, a_cols: usize, b: &[u8], b_cols: usize) -> Vec<u8> {
    let mut out = vec![0u8; a_rows * b_cols];
    for r in 0..a_rows {
        for c in 0..b_cols {
            let mut acc = 0u8;
            for k in 0..a_cols {
                acc ^= GF.mul(a[r * a_cols + k], b[k * b_cols + c]);
            }
            out[r * b_cols + c] = acc;
        }
    }
    out
}

fn invert_matrix(mat: &[u8], n: usize) -> Result<Vec<u8>, ProtocolError> {
    let mut aug = vec![0u8; n * 2 * n];
    for r in 0..n {
        aug[r * 2 * n..r * 2 * n + n].copy_from_slice(&mat[r * n..(r + 1) * n]);
        aug[r * 2 * n + n + r] = 1;
    }

    for col in 0..n {
        let mut pivot_row = col;
        while pivot_row < n && aug[pivot_row * 2 * n + col] == 0 {
            pivot_row += 1;
        }
        if pivot_row == n {
            return Err(ProtocolError::Fec("singular matrix in RS inversion".into()));
        }
        if pivot_row != col {
            for c in 0..2 * n {
                aug.swap(col * 2 * n + c, pivot_row * 2 * n + c);
            }
        }

        let inv_pivot = GF.inv(aug[col * 2 * n + col]);
        for c in 0..2 * n {
            aug[col * 2 * n + c] = GF.mul(aug[col * 2 * n + c], inv_pivot);
        }

        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = aug[r * 2 * n + col];
            if factor == 0 {
                continue;
            }
            for c in 0..2 * n {
                let sub = GF.mul(factor, aug[col * 2 * n + c]);
                aug[r * 2 * n + c] ^= sub;
            }
        }
    }

    let mut inv = vec![0u8; n * n];
    for r in 0..n {
        inv[r * n..(r + 1) * n].copy_from_slice(&aug[r * 2 * n + n..r * 2 * n + 2 * n]);
    }
    Ok(inv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rs_recovers_arbitrary_erased_shards() {
        // Test RS(8, 3) video block and RS(4, 2) audio block
        for &(k, m) in &[(4usize, 2usize), (8, 3), (20, 4)] {
            let rs = ReedSolomonCodec::new(k, m).unwrap();
            let orig: Vec<Vec<u8>> = (0..k)
                .map(|i| {
                    (0..128)
                        .map(|j| ((i * 37 + j * 13 + 7) & 0xFF) as u8)
                        .collect()
                })
                .collect();
            let refs: Vec<&[u8]> = orig.iter().map(|v| v.as_slice()).collect();
            let mut parity = vec![Vec::new(); m];
            rs.encode(&refs, &mut parity).unwrap();

            let mut shards: Vec<Option<Vec<u8>>> = orig.iter().cloned().map(Some).collect();
            shards.extend(parity.into_iter().map(Some));

            // Drop `m` data shards (maximum recoverable loss)
            for slot in shards.iter_mut().take(m) {
                *slot = None;
            }
            rs.reconstruct(&mut shards).unwrap();
            for i in 0..k {
                assert_eq!(shards[i].as_deref(), Some(orig[i].as_slice()));
            }
        }
    }

    #[test]
    fn rs_fails_cleanly_when_loss_exceeds_parity() {
        let rs = ReedSolomonCodec::new(4, 2).unwrap();
        let orig: Vec<Vec<u8>> = (0..4).map(|i| vec![i as u8 + 1; 32]).collect();
        let refs: Vec<&[u8]> = orig.iter().map(|v| v.as_slice()).collect();
        let mut parity = vec![Vec::new(); 2];
        rs.encode(&refs, &mut parity).unwrap();

        let mut shards: Vec<Option<Vec<u8>>> = orig.into_iter().map(Some).collect();
        shards.extend(parity.into_iter().map(Some));
        // Drop 3 shards (> 2 parity) -> unrecoverable
        shards[0] = None;
        shards[1] = None;
        shards[2] = None;
        assert!(rs.reconstruct(&mut shards).is_err());
    }
}
