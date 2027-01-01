//! The probability tables a frame decodes with (10.5's defaults), the counts of what it decoded (8.3), the
//! compressed header that updates them (6.3), and the backward adaptation at the end of a frame (8.4).

use super::tables::*;
use super::{ALLOW_32X32, COMPOUND_REFERENCE, REFERENCE_MODE_SELECT, SINGLE_REFERENCE, TX_MODE_SELECT};
use crate::soft::vp8::coder::BoolDecoder;

/// Every probability table that is saved in and loaded from a frame context.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Probs {
    /// tx_probs[maxTxSize][ctx][node] (index 0 unused).
    pub tx: [[[u8; 3]; 2]; 4],
    pub coef: [[[[[[u8; 3]; 6]; 6]; 2]; 2]; 4],
    pub skip: [u8; 3],
    pub inter_mode: [[u8; 3]; 7],
    pub interp_filter: [[u8; 2]; 4],
    pub is_inter: [u8; 4],
    pub comp_mode: [u8; 5],
    pub single_ref: [[u8; 2]; 5],
    pub comp_ref: [u8; 5],
    pub y_mode: [[u8; 9]; 4],
    pub uv_mode: [[u8; 9]; 10],
    pub partition: [[u8; 3]; 16],
    pub mv_joint: [u8; 3],
    pub mv_sign: [u8; 2],
    pub mv_class: [[u8; 10]; 2],
    pub mv_class0_bit: [u8; 2],
    pub mv_bits: [[u8; 10]; 2],
    pub mv_class0_fr: [[[u8; 3]; 2]; 2],
    pub mv_fr: [[u8; 3]; 2],
    pub mv_class0_hp: [u8; 2],
    pub mv_hp: [u8; 2],
}

impl Default for Probs {
    fn default() -> Probs {
        Probs {
            tx: DEFAULT_TX_PROBS,
            coef: DEFAULT_COEF_PROBS,
            skip: DEFAULT_SKIP_PROB,
            inter_mode: DEFAULT_INTER_MODE_PROBS,
            interp_filter: DEFAULT_INTERP_FILTER_PROBS,
            is_inter: DEFAULT_IS_INTER_PROB,
            comp_mode: DEFAULT_COMP_MODE_PROB,
            single_ref: DEFAULT_SINGLE_REF_PROB,
            comp_ref: DEFAULT_COMP_REF_PROB,
            y_mode: DEFAULT_Y_MODE_PROBS,
            uv_mode: DEFAULT_UV_MODE_PROBS,
            partition: DEFAULT_PARTITION_PROBS,
            mv_joint: DEFAULT_MV_JOINT_PROBS,
            mv_sign: DEFAULT_MV_SIGN_PROB,
            mv_class: DEFAULT_MV_CLASS_PROBS,
            mv_class0_bit: DEFAULT_MV_CLASS0_BIT_PROB,
            mv_bits: DEFAULT_MV_BITS_PROB,
            mv_class0_fr: DEFAULT_MV_CLASS0_FR_PROBS,
            mv_fr: DEFAULT_MV_FR_PROBS,
            mv_class0_hp: DEFAULT_MV_CLASS0_HP_PROB,
            mv_hp: DEFAULT_MV_HP_PROB,
        }
    }
}

impl Probs {
    /// load_probs( ) (7.1.2): every table but tx_probs and skip_prob from `ctx`.
    pub fn load(&mut self, ctx: &Probs) {
        let (tx, skip) = (self.tx, self.skip);
        *self = ctx.clone();
        self.tx = tx;
        self.skip = skip;
    }

    /// load_probs2( ): tx_probs and skip_prob from `ctx`.
    pub fn load2(&mut self, ctx: &Probs) {
        self.tx = ctx.tx;
        self.skip = ctx.skip;
    }
}

/// The counts of 8.3, indexed as the specification names them.
#[derive(Clone)]
#[derive(Default)]
pub struct Counts {
    pub intra_mode: [[u32; 10]; 4],
    pub uv_mode: [[u32; 10]; 10],
    pub partition: [[u32; 4]; 16],
    pub interp_filter: [[u32; 3]; 4],
    pub inter_mode: [[u32; 4]; 7],
    pub tx: [[[u32; 4]; 2]; 4],
    pub is_inter: [[u32; 2]; 4],
    pub comp_mode: [[u32; 2]; 5],
    pub single_ref: [[[u32; 2]; 2]; 5],
    pub comp_ref: [[u32; 2]; 5],
    pub skip: [[u32; 2]; 3],
    pub mv_joint: [u32; 4],
    pub mv_sign: [[u32; 2]; 2],
    pub mv_class: [[u32; 11]; 2],
    pub mv_class0_bit: [[u32; 2]; 2],
    pub mv_class0_fr: [[[u32; 4]; 2]; 2],
    pub mv_class0_hp: [[u32; 2]; 2],
    pub mv_bits: [[[u32; 2]; 10]; 2],
    pub mv_fr: [[u32; 4]; 2],
    pub mv_hp: [[u32; 2]; 2],
    pub token: [[[[[[u32; 3]; 6]; 6]; 2]; 2]; 4],
    pub more_coefs: [[[[[[u32; 2]; 6]; 6]; 2]; 2]; 4],
}


fn add<const N: usize>(a: &mut [u32; N], b: &[u32; N]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x += y;
    }
}

impl Counts {
    /// Adds another tile's counts.
    pub fn merge(&mut self, o: &Counts) {
        for i in 0..4 {
            add(&mut self.intra_mode[i], &o.intra_mode[i]);
            add(&mut self.interp_filter[i], &o.interp_filter[i]);
            add(&mut self.is_inter[i], &o.is_inter[i]);
            for j in 0..2 {
                add(&mut self.tx[i][j], &o.tx[i][j]);
            }
        }
        for i in 0..10 {
            add(&mut self.uv_mode[i], &o.uv_mode[i]);
        }
        for i in 0..16 {
            add(&mut self.partition[i], &o.partition[i]);
        }
        for i in 0..7 {
            add(&mut self.inter_mode[i], &o.inter_mode[i]);
        }
        for i in 0..5 {
            add(&mut self.comp_mode[i], &o.comp_mode[i]);
            add(&mut self.comp_ref[i], &o.comp_ref[i]);
            add(&mut self.single_ref[i][0], &o.single_ref[i][0]);
            add(&mut self.single_ref[i][1], &o.single_ref[i][1]);
        }
        for i in 0..3 {
            add(&mut self.skip[i], &o.skip[i]);
        }
        add(&mut self.mv_joint, &o.mv_joint);
        for c in 0..2 {
            add(&mut self.mv_sign[c], &o.mv_sign[c]);
            add(&mut self.mv_class[c], &o.mv_class[c]);
            add(&mut self.mv_class0_bit[c], &o.mv_class0_bit[c]);
            add(&mut self.mv_class0_fr[c][0], &o.mv_class0_fr[c][0]);
            add(&mut self.mv_class0_fr[c][1], &o.mv_class0_fr[c][1]);
            add(&mut self.mv_class0_hp[c], &o.mv_class0_hp[c]);
            for j in 0..10 {
                add(&mut self.mv_bits[c][j], &o.mv_bits[c][j]);
            }
            add(&mut self.mv_fr[c], &o.mv_fr[c]);
            add(&mut self.mv_hp[c], &o.mv_hp[c]);
        }
        for t in 0..4 {
            for i in 0..2 {
                for j in 0..2 {
                    for k in 0..6 {
                        for l in 0..6 {
                            add(&mut self.token[t][i][j][k][l], &o.token[t][i][j][k][l]);
                            add(&mut self.more_coefs[t][i][j][k][l], &o.more_coefs[t][i][j][k][l]);
                        }
                    }
                }
            }
        }
    }
}

// ---- the compressed header (6.3) ----

/// What the compressed header sets besides the probabilities.
#[derive(Clone, Copy, Debug, Default)]
pub struct Compressed {
    pub tx_mode: u8,
    pub reference_mode: u8,
    pub comp_fixed_ref: i8,
    pub comp_var_ref: [i8; 2],
}

/// inv_recenter_nonneg( v, m ) (6.3.6).
fn inv_recenter_nonneg(v: i32, m: i32) -> i32 {
    if v > 2 * m {
        v
    } else if v & 1 != 0 {
        m - ((v + 1) >> 1)
    } else {
        m + (v >> 1)
    }
}

/// inv_remap_prob( deltaProb, prob ) (6.3.5).
fn inv_remap_prob(delta: u32, prob: u8) -> u8 {
    let v = INV_MAP_TABLE[(delta as usize).min(INV_MAP_TABLE.len() - 1)] as i32;
    let m = prob as i32 - 1;
    let r = if (m << 1) <= 255 { 1 + inv_recenter_nonneg(v, m) } else { 255 - inv_recenter_nonneg(v, 255 - 1 - m) };
    r.clamp(0, 255) as u8
}

/// decode_term_subexp( ) (6.3.4).
fn decode_term_subexp(bd: &mut BoolDecoder) -> u32 {
    if !bd.bit() {
        return bd.literal(4);
    }
    if !bd.bit() {
        return bd.literal(4) + 16;
    }
    if !bd.bit() {
        return bd.literal(5) + 32;
    }
    let v = bd.literal(7);
    if v < 65 {
        return v + 64;
    }
    let bit = bd.bit() as u32;
    (v << 1) - 1 + bit
}

/// diff_update_prob( prob ) (6.3.3).
fn diff_update(bd: &mut BoolDecoder, p: &mut u8) {
    if bd.read(252) {
        let d = decode_term_subexp(bd);
        *p = inv_remap_prob(d, *p);
    }
}

/// update_mv_prob( prob ) (6.3.17).
fn mv_update(bd: &mut BoolDecoder, p: &mut u8) {
    if bd.read(252) {
        *p = ((bd.literal(7) << 1) | 1) as u8;
    }
}

/// The frame-level values compressed_header( ) needs from the uncompressed header.
pub struct HeaderView {
    pub lossless: bool,
    pub frame_is_intra: bool,
    pub switchable: bool,
    pub allow_hp: bool,
    pub sign_bias: [bool; 4],
}

/// compressed_header( ) (6.3): updates `p` and returns the modes it sets.
#[allow(clippy::field_reassign_with_default)]
pub fn compressed_header(bd: &mut BoolDecoder, p: &mut Probs, h: &HeaderView) -> Compressed {
    let mut c = Compressed::default();
    // read_tx_mode( )
    c.tx_mode = if h.lossless {
        0
    } else {
        let mut m = bd.literal(2) as u8;
        if m == ALLOW_32X32 {
            m += bd.literal(1) as u8;
        }
        m
    };
    if c.tx_mode == TX_MODE_SELECT {
        for i in 0..2 {
            diff_update(bd, &mut p.tx[1][i][0]);
        }
        for i in 0..2 {
            for j in 0..2 {
                diff_update(bd, &mut p.tx[2][i][j]);
            }
        }
        for i in 0..2 {
            for j in 0..3 {
                diff_update(bd, &mut p.tx[3][i][j]);
            }
        }
    }
    // read_coef_probs( )
    let max_tx = [0usize, 1, 2, 3, 3][c.tx_mode.min(4) as usize];
    for tx in 0..=max_tx {
        if bd.literal(1) == 1 {
            for i in 0..2 {
                for j in 0..2 {
                    for k in 0..6 {
                        let max_l = if k == 0 { 3 } else { 6 };
                        for l in 0..max_l {
                            for m in 0..3 {
                                diff_update(bd, &mut p.coef[tx][i][j][k][l][m]);
                            }
                        }
                    }
                }
            }
        }
    }
    for i in 0..3 {
        diff_update(bd, &mut p.skip[i]);
    }
    if !h.frame_is_intra {
        for i in 0..7 {
            for j in 0..3 {
                diff_update(bd, &mut p.inter_mode[i][j]);
            }
        }
        if h.switchable {
            for j in 0..4 {
                for i in 0..2 {
                    diff_update(bd, &mut p.interp_filter[j][i]);
                }
            }
        }
        for i in 0..4 {
            diff_update(bd, &mut p.is_inter[i]);
        }
        // frame_reference_mode( )
        let sb = h.sign_bias;
        let compound_allowed = sb[2] != sb[1] || sb[3] != sb[1];
        c.reference_mode = SINGLE_REFERENCE;
        if compound_allowed
            && bd.literal(1) == 1 {
                c.reference_mode = if bd.literal(1) == 0 { COMPOUND_REFERENCE } else { REFERENCE_MODE_SELECT };
                // setup_compound_reference_mode( ) (6.3.18)
                if sb[1] == sb[2] {
                    c.comp_fixed_ref = 3;
                    c.comp_var_ref = [1, 2];
                } else if sb[1] == sb[3] {
                    c.comp_fixed_ref = 2;
                    c.comp_var_ref = [1, 3];
                } else {
                    c.comp_fixed_ref = 1;
                    c.comp_var_ref = [2, 3];
                }
            }
        // frame_reference_mode_probs( )
        if c.reference_mode == REFERENCE_MODE_SELECT {
            for i in 0..5 {
                diff_update(bd, &mut p.comp_mode[i]);
            }
        }
        if c.reference_mode != COMPOUND_REFERENCE {
            for i in 0..5 {
                diff_update(bd, &mut p.single_ref[i][0]);
                diff_update(bd, &mut p.single_ref[i][1]);
            }
        }
        if c.reference_mode != SINGLE_REFERENCE {
            for i in 0..5 {
                diff_update(bd, &mut p.comp_ref[i]);
            }
        }
        for i in 0..4 {
            for j in 0..9 {
                diff_update(bd, &mut p.y_mode[i][j]);
            }
        }
        for i in 0..16 {
            for j in 0..3 {
                diff_update(bd, &mut p.partition[i][j]);
            }
        }
        // mv_probs( )
        for j in 0..3 {
            mv_update(bd, &mut p.mv_joint[j]);
        }
        for i in 0..2 {
            mv_update(bd, &mut p.mv_sign[i]);
            for j in 0..10 {
                mv_update(bd, &mut p.mv_class[i][j]);
            }
            mv_update(bd, &mut p.mv_class0_bit[i]);
            for j in 0..10 {
                mv_update(bd, &mut p.mv_bits[i][j]);
            }
        }
        for i in 0..2 {
            for j in 0..2 {
                for k in 0..3 {
                    mv_update(bd, &mut p.mv_class0_fr[i][j][k]);
                }
            }
            for k in 0..3 {
                mv_update(bd, &mut p.mv_fr[i][k]);
            }
        }
        if h.allow_hp {
            for i in 0..2 {
                mv_update(bd, &mut p.mv_class0_hp[i]);
                mv_update(bd, &mut p.mv_hp[i]);
            }
        }
    }
    c
}

// ---- adaptation (8.4) ----

const COUNT_SAT: u32 = 20;
const MAX_UPDATE_FACTOR: u32 = 128;

/// merge_prob( ) (8.4.1).
fn merge_prob(pre: u8, ct0: u32, ct1: u32, count_sat: u32, max_update: u32) -> u8 {
    let den = ct0 as u64 + ct1 as u64;
    let prob = (ct0 as u64 * 256 + (den >> 1)).checked_div(den).map_or(128, |v| v.clamp(1, 255));
    let count = den.min(count_sat as u64);
    let factor = max_update as u64 * count / count_sat as u64;
    ((pre as u64 * (256 - factor) + prob * factor + 128) >> 8) as u8
}

/// merge_probs( ) (8.4.2) over a tree: returns the count at node `i`.
fn merge_probs(tree: &[i8], i: usize, probs: &mut [u8], counts: &[u32], count_sat: u32, max_update: u32) -> u32 {
    let s = tree[i];
    let left = if s <= 0 { counts[(-s) as usize] } else { merge_probs(tree, s as usize, probs, counts, count_sat, max_update) };
    let r = tree[i + 1];
    let right = if r <= 0 { counts[(-r) as usize] } else { merge_probs(tree, r as usize, probs, counts, count_sat, max_update) };
    probs[i >> 1] = merge_prob(probs[i >> 1], left, right, count_sat, max_update);
    left + right
}

fn adapt_probs(tree: &[i8], probs: &mut [u8], counts: &[u32]) {
    merge_probs(tree, 0, probs, counts, COUNT_SAT, MAX_UPDATE_FACTOR);
}

fn adapt_prob(p: &mut u8, counts: &[u32; 2]) {
    *p = merge_prob(*p, counts[0], counts[1], COUNT_SAT, MAX_UPDATE_FACTOR);
}

pub const SMALL_TOKEN_TREE: [i8; 6] = [0, 0, 0, 4, -1, -2];
pub const BINARY_TREE: [i8; 2] = [0, -1];
pub const PARTITION_TREE: [i8; 6] = [0, 2, -1, 4, -2, -3];
pub const INTRA_MODE_TREE: [i8; 18] = [0, 2, -9, 4, -1, 6, 8, 12, -2, 10, -4, -5, -3, 14, -8, 16, -6, -7];
pub const SEGMENT_TREE: [i8; 14] = [2, 4, 6, 8, 10, 12, 0, -1, -2, -3, -4, -5, -6, -7];
pub const TX_SIZE_32_TREE: [i8; 6] = [0, 2, -1, 4, -2, -3];
pub const TX_SIZE_16_TREE: [i8; 4] = [0, 2, -1, -2];
pub const TX_SIZE_8_TREE: [i8; 2] = [0, -1];
/// Leaves are inter_mode (y_mode - NEARESTMV): ZEROMV 2, NEARESTMV 0, NEARMV 1, NEWMV 3.
pub const INTER_MODE_TREE: [i8; 6] = [-2, 2, 0, 4, -1, -3];
pub const INTERP_FILTER_TREE: [i8; 4] = [0, 2, -1, -2];
pub const MV_JOINT_TREE: [i8; 6] = [0, 2, -1, 4, -2, -3];
pub const MV_CLASS_TREE: [i8; 20] = [0, 2, -1, 4, 6, 8, -2, -3, 10, 12, -4, -5, -6, 14, 16, 18, -7, -8, -9, -10];
pub const MV_FR_TREE: [i8; 6] = [0, 2, -1, 4, -2, -3];

/// adapt_coef_probs( ) (8.4.3).
pub fn adapt_coef(p: &mut Probs, c: &Counts, frame_is_intra: bool, last_was_key: bool) {
    let update = if frame_is_intra { 112 } else if last_was_key { 128 } else { 112 };
    for t in 0..4 {
        for i in 0..2 {
            for j in 0..2 {
                for k in 0..6 {
                    let max_l = if k == 0 { 3 } else { 6 };
                    for l in 0..max_l {
                        let probs = &mut p.coef[t][i][j][k][l];
                        merge_probs(&SMALL_TOKEN_TREE, 2, probs, &c.token[t][i][j][k][l], 24, update);
                        merge_probs(&BINARY_TREE, 0, probs, &c.more_coefs[t][i][j][k][l], 24, update);
                    }
                }
            }
        }
    }
}

/// adapt_noncoef_probs( ) (8.4.4).
pub fn adapt_noncoef(p: &mut Probs, c: &Counts, switchable: bool, tx_select: bool, allow_hp: bool) {
    for i in 0..4 {
        adapt_prob(&mut p.is_inter[i], &c.is_inter[i]);
    }
    for i in 0..5 {
        adapt_prob(&mut p.comp_mode[i], &c.comp_mode[i]);
        adapt_prob(&mut p.comp_ref[i], &c.comp_ref[i]);
        for j in 0..2 {
            adapt_prob(&mut p.single_ref[i][j], &c.single_ref[i][j]);
        }
    }
    for i in 0..7 {
        adapt_probs(&INTER_MODE_TREE, &mut p.inter_mode[i], &c.inter_mode[i]);
    }
    for i in 0..4 {
        adapt_probs(&INTRA_MODE_TREE, &mut p.y_mode[i], &c.intra_mode[i]);
    }
    for i in 0..10 {
        adapt_probs(&INTRA_MODE_TREE, &mut p.uv_mode[i], &c.uv_mode[i]);
    }
    for i in 0..16 {
        adapt_probs(&PARTITION_TREE, &mut p.partition[i], &c.partition[i]);
    }
    for i in 0..3 {
        adapt_prob(&mut p.skip[i], &c.skip[i]);
    }
    if switchable {
        for i in 0..4 {
            adapt_probs(&INTERP_FILTER_TREE, &mut p.interp_filter[i], &c.interp_filter[i]);
        }
    }
    if tx_select {
        for i in 0..2 {
            adapt_probs(&TX_SIZE_8_TREE, &mut p.tx[1][i], &c.tx[1][i]);
            adapt_probs(&TX_SIZE_16_TREE, &mut p.tx[2][i], &c.tx[2][i]);
            adapt_probs(&TX_SIZE_32_TREE, &mut p.tx[3][i], &c.tx[3][i]);
        }
    }
    adapt_probs(&MV_JOINT_TREE, &mut p.mv_joint, &c.mv_joint);
    for i in 0..2 {
        adapt_prob(&mut p.mv_sign[i], &c.mv_sign[i]);
        adapt_probs(&MV_CLASS_TREE, &mut p.mv_class[i], &c.mv_class[i]);
        adapt_prob(&mut p.mv_class0_bit[i], &c.mv_class0_bit[i]);
        for j in 0..10 {
            adapt_prob(&mut p.mv_bits[i][j], &c.mv_bits[i][j]);
        }
        for j in 0..2 {
            adapt_probs(&MV_FR_TREE, &mut p.mv_class0_fr[i][j], &c.mv_class0_fr[i][j]);
        }
        adapt_probs(&MV_FR_TREE, &mut p.mv_fr[i], &c.mv_fr[i]);
        if allow_hp {
            adapt_prob(&mut p.mv_class0_hp[i], &c.mv_class0_hp[i]);
            adapt_prob(&mut p.mv_hp[i], &c.mv_hp[i]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remapped_probabilities_stay_in_range_and_merging_follows_the_counts() {
        for prob in 1..=255u8 {
            for d in 0..255 {
                let r = inv_remap_prob(d, prob);
                assert!(r >= 1, "{prob} {d}");
            }
        }
        // no counts: unchanged; saturated counts all zero: moves halfway to the observed (prob 255 for ct0 only)
        assert_eq!(merge_prob(100, 0, 0, 20, 128), 100);
        assert_eq!(merge_prob(100, 40, 0, 20, 128), ((100 * 128 + 255 * 128 + 128) >> 8) as u8);
        // the intra mode tree's leaves are every mode once
        let mut leaves: Vec<i8> = INTRA_MODE_TREE.iter().filter(|&&v| v <= 0).map(|v| -v).collect();
        leaves.sort();
        assert_eq!(leaves, (0..10).collect::<Vec<i8>>());
        let mut leaves: Vec<i8> = MV_CLASS_TREE.iter().filter(|&&v| v <= 0).map(|v| -v).collect();
        leaves.sort();
        assert_eq!(leaves, (0..11).collect::<Vec<i8>>());
    }
}
