//! The CDF arrays of a frame or a tile (the arrays named in the semantics of init_non_coeff_cdfs and init_coeff_cdfs,
//! 6.8.2), all in one buffer: each array of the spec is `n` CDFs of `k` entries (k - 1 values, 32768, then the count
//! of 8.2.6), at a fixed offset. Saving, loading and copying a tile's arrays are then single copies.

use super::tables::*;

macro_rules! layout {
    ($($name:ident = $n:expr, $k:expr;)*) => {
        const SPECS: &[(usize, usize)] = &[$(($n, $k)),*];
        #[allow(non_camel_case_types, clippy::upper_case_acronyms, dead_code)]
        enum Idx { $($name),* }
        $( pub const $name: usize = offset(Idx::$name as usize); )*
    };
}

const fn offset(i: usize) -> usize {
    let mut s = 0;
    let mut j = 0;
    while j < i {
        s += SPECS[j].0 * SPECS[j].1;
        j += 1;
    }
    s
}

layout! {
    Y_MODE = 4, 14;
    UV_MODE_CFL_NOT_ALLOWED = 13, 14;
    UV_MODE_CFL_ALLOWED = 13, 15;
    ANGLE_DELTA = 8, 8;
    INTRABC = 1, 3;
    PARTITION_W8 = 4, 5;
    PARTITION_W16 = 4, 11;
    PARTITION_W32 = 4, 11;
    PARTITION_W64 = 4, 11;
    PARTITION_W128 = 4, 9;
    SEGMENT_ID = 3, 9;
    SEGMENT_ID_PREDICTED = 3, 3;
    TX_8X8 = 3, 3;
    TX_16X16 = 3, 4;
    TX_32X32 = 3, 4;
    TX_64X64 = 3, 4;
    TXFM_SPLIT = 21, 3;
    FILTER_INTRA_MODE = 1, 6;
    FILTER_INTRA = 22, 3;
    INTERP_FILTER = 16, 4;
    MOTION_MODE = 22, 4;
    NEW_MV = 6, 3;
    ZERO_MV = 2, 3;
    REF_MV = 6, 3;
    COMPOUND_MODE = 8, 9;
    DRL_MODE = 3, 3;
    IS_INTER = 4, 3;
    COMP_MODE = 5, 3;
    SKIP_MODE = 3, 3;
    SKIP = 3, 3;
    COMP_REF = 9, 3;
    COMP_BWD_REF = 6, 3;
    SINGLE_REF = 18, 3;
    MV_JOINT = 2, 5;
    MV_CLASS = 4, 12;
    MV_CLASS0_BIT = 4, 3;
    MV_FR = 4, 5;
    MV_CLASS0_FR = 8, 5;
    MV_CLASS0_HP = 4, 3;
    MV_SIGN = 4, 3;
    MV_BIT = 40, 3;
    MV_HP = 4, 3;
    PALETTE_Y_MODE = 21, 3;
    PALETTE_UV_MODE = 2, 3;
    PALETTE_Y_SIZE = 7, 8;
    PALETTE_UV_SIZE = 7, 8;
    PALETTE_2_Y = 5, 3;
    PALETTE_3_Y = 5, 4;
    PALETTE_4_Y = 5, 5;
    PALETTE_5_Y = 5, 6;
    PALETTE_6_Y = 5, 7;
    PALETTE_7_Y = 5, 8;
    PALETTE_8_Y = 5, 9;
    PALETTE_2_UV = 5, 3;
    PALETTE_3_UV = 5, 4;
    PALETTE_4_UV = 5, 5;
    PALETTE_5_UV = 5, 6;
    PALETTE_6_UV = 5, 7;
    PALETTE_7_UV = 5, 8;
    PALETTE_8_UV = 5, 9;
    DELTA_Q = 1, 5;
    DELTA_LF = 1, 5;
    DELTA_LF_MULTI = 4, 5;
    INTRA_TX_SET1 = 26, 8;
    INTRA_TX_SET2 = 39, 6;
    INTER_TX_SET1 = 2, 17;
    INTER_TX_SET2 = 1, 13;
    INTER_TX_SET3 = 4, 3;
    USE_OBMC = 22, 3;
    INTER_INTRA = 3, 3;
    COMP_REF_TYPE = 5, 3;
    CFL_SIGN = 1, 9;
    UNI_COMP_REF = 9, 3;
    WEDGE_INTER_INTRA = 22, 3;
    COMP_GROUP_IDX = 6, 3;
    COMPOUND_IDX = 6, 3;
    COMPOUND_TYPE = 22, 3;
    INTER_INTRA_MODE = 3, 5;
    WEDGE_INDEX = 22, 17;
    CFL_ALPHA = 6, 17;
    USE_WIENER = 1, 3;
    USE_SGRPROJ = 1, 3;
    RESTORATION_TYPE = 1, 4;
    // the coefficient CDFs (init_coeff_cdfs)
    TXB_SKIP = 65, 3;
    EOB_PT_16 = 4, 6;
    EOB_PT_32 = 4, 7;
    EOB_PT_64 = 4, 8;
    EOB_PT_128 = 4, 9;
    EOB_PT_256 = 4, 10;
    EOB_PT_512 = 2, 11;
    EOB_PT_1024 = 2, 12;
    EOB_EXTRA = 90, 3;
    DC_SIGN = 6, 3;
    COEFF_BASE_EOB = 40, 4;
    COEFF_BASE = 420, 5;
    COEFF_BR = 210, 5;
    END = 0, 0;
}

pub const COEFF_START: usize = TXB_SKIP;
pub const LEN: usize = END;

/// The palette color CDFs for each palette size (2..8): offset and entries per CDF.
pub const PALETTE_Y: [(usize, usize); 7] =
    [(PALETTE_2_Y, 3), (PALETTE_3_Y, 4), (PALETTE_4_Y, 5), (PALETTE_5_Y, 6), (PALETTE_6_Y, 7), (PALETTE_7_Y, 8), (PALETTE_8_Y, 9)];
pub const PALETTE_UV: [(usize, usize); 7] =
    [(PALETTE_2_UV, 3), (PALETTE_3_UV, 4), (PALETTE_4_UV, 5), (PALETTE_5_UV, 6), (PALETTE_6_UV, 7), (PALETTE_7_UV, 8), (PALETTE_8_UV, 9)];

#[derive(Clone)]
pub struct Cdfs {
    pub d: Box<[u16]>,
}

impl Default for Cdfs {
    fn default() -> Self {
        let mut c = Cdfs { d: vec![0u16; LEN].into_boxed_slice() };
        c.init_non_coeff();
        c.init_coeff(0);
        c
    }
}

fn put(d: &mut [u16], at: usize, src: &[u16]) {
    d[at..at + src.len()].copy_from_slice(src);
}

/// The same CDFs `times` times in a row (a default without the MV context or component dimension).
fn put_n(d: &mut [u16], at: usize, src: &[u16], times: usize) {
    for i in 0..times {
        put(d, at + i * src.len(), src);
    }
}

impl Cdfs {
    /// The CDF at `at` (entries up to and including its count).
    #[inline(always)]
    pub fn at(&mut self, at: usize, n: usize) -> &mut [u16] {
        &mut self.d[at..at + n + 1]
    }

    /// init_non_coeff_cdfs( ).
    pub fn init_non_coeff(&mut self) {
        let d = &mut self.d[..];
        put(d, Y_MODE, DEFAULT_Y_MODE_CDF.as_flattened());
        put(d, UV_MODE_CFL_NOT_ALLOWED, DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF.as_flattened());
        put(d, UV_MODE_CFL_ALLOWED, DEFAULT_UV_MODE_CFL_ALLOWED_CDF.as_flattened());
        put(d, ANGLE_DELTA, DEFAULT_ANGLE_DELTA_CDF.as_flattened());
        put(d, INTRABC, &DEFAULT_INTRABC_CDF);
        put(d, PARTITION_W8, DEFAULT_PARTITION_W8_CDF.as_flattened());
        put(d, PARTITION_W16, DEFAULT_PARTITION_W16_CDF.as_flattened());
        put(d, PARTITION_W32, DEFAULT_PARTITION_W32_CDF.as_flattened());
        put(d, PARTITION_W64, DEFAULT_PARTITION_W64_CDF.as_flattened());
        put(d, PARTITION_W128, DEFAULT_PARTITION_W128_CDF.as_flattened());
        put(d, SEGMENT_ID, DEFAULT_SEGMENT_ID_CDF.as_flattened());
        put(d, SEGMENT_ID_PREDICTED, DEFAULT_SEGMENT_ID_PREDICTED_CDF.as_flattened());
        put(d, TX_8X8, DEFAULT_TX_8X8_CDF.as_flattened());
        put(d, TX_16X16, DEFAULT_TX_16X16_CDF.as_flattened());
        put(d, TX_32X32, DEFAULT_TX_32X32_CDF.as_flattened());
        put(d, TX_64X64, DEFAULT_TX_64X64_CDF.as_flattened());
        put(d, TXFM_SPLIT, DEFAULT_TXFM_SPLIT_CDF.as_flattened());
        put(d, FILTER_INTRA_MODE, &DEFAULT_FILTER_INTRA_MODE_CDF);
        put(d, FILTER_INTRA, DEFAULT_FILTER_INTRA_CDF.as_flattened());
        put(d, INTERP_FILTER, DEFAULT_INTERP_FILTER_CDF.as_flattened());
        put(d, MOTION_MODE, DEFAULT_MOTION_MODE_CDF.as_flattened());
        put(d, NEW_MV, DEFAULT_NEW_MV_CDF.as_flattened());
        put(d, ZERO_MV, DEFAULT_ZERO_MV_CDF.as_flattened());
        put(d, REF_MV, DEFAULT_REF_MV_CDF.as_flattened());
        put(d, COMPOUND_MODE, DEFAULT_COMPOUND_MODE_CDF.as_flattened());
        put(d, DRL_MODE, DEFAULT_DRL_MODE_CDF.as_flattened());
        put(d, IS_INTER, DEFAULT_IS_INTER_CDF.as_flattened());
        put(d, COMP_MODE, DEFAULT_COMP_MODE_CDF.as_flattened());
        put(d, SKIP_MODE, DEFAULT_SKIP_MODE_CDF.as_flattened());
        put(d, SKIP, DEFAULT_SKIP_CDF.as_flattened());
        put(d, COMP_REF, DEFAULT_COMP_REF_CDF.as_flattened().as_flattened());
        put(d, COMP_BWD_REF, DEFAULT_COMP_BWD_REF_CDF.as_flattened().as_flattened());
        put(d, SINGLE_REF, DEFAULT_SINGLE_REF_CDF.as_flattened().as_flattened());
        // MV_CONTEXTS copies; the arrays without a component dimension in the defaults get one copy per component
        put_n(d, MV_JOINT, &DEFAULT_MV_JOINT_CDF, 2);
        put_n(d, MV_CLASS, DEFAULT_MV_CLASS_CDF.as_flattened(), 2);
        put_n(d, MV_CLASS0_BIT, &DEFAULT_MV_CLASS0_BIT_CDF, 4);
        put_n(d, MV_FR, DEFAULT_MV_FR_CDF.as_flattened(), 2);
        put_n(d, MV_CLASS0_FR, DEFAULT_MV_CLASS0_FR_CDF.as_flattened().as_flattened(), 2);
        put_n(d, MV_CLASS0_HP, &DEFAULT_MV_CLASS0_HP_CDF, 4);
        put_n(d, MV_SIGN, &DEFAULT_MV_SIGN_CDF, 4);
        put_n(d, MV_BIT, DEFAULT_MV_BIT_CDF.as_flattened(), 4);
        put_n(d, MV_HP, &DEFAULT_MV_HP_CDF, 4);
        put(d, PALETTE_Y_MODE, DEFAULT_PALETTE_Y_MODE_CDF.as_flattened().as_flattened());
        put(d, PALETTE_UV_MODE, DEFAULT_PALETTE_UV_MODE_CDF.as_flattened());
        put(d, PALETTE_Y_SIZE, DEFAULT_PALETTE_Y_SIZE_CDF.as_flattened());
        put(d, PALETTE_UV_SIZE, DEFAULT_PALETTE_UV_SIZE_CDF.as_flattened());
        put(d, PALETTE_2_Y, DEFAULT_PALETTE_SIZE_2_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_3_Y, DEFAULT_PALETTE_SIZE_3_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_4_Y, DEFAULT_PALETTE_SIZE_4_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_5_Y, DEFAULT_PALETTE_SIZE_5_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_6_Y, DEFAULT_PALETTE_SIZE_6_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_7_Y, DEFAULT_PALETTE_SIZE_7_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_8_Y, DEFAULT_PALETTE_SIZE_8_Y_COLOR_CDF.as_flattened());
        put(d, PALETTE_2_UV, DEFAULT_PALETTE_SIZE_2_UV_COLOR_CDF.as_flattened());
        put(d, PALETTE_3_UV, DEFAULT_PALETTE_SIZE_3_UV_COLOR_CDF.as_flattened());
        put(d, PALETTE_4_UV, DEFAULT_PALETTE_SIZE_4_UV_COLOR_CDF.as_flattened());
        put(d, PALETTE_5_UV, DEFAULT_PALETTE_SIZE_5_UV_COLOR_CDF.as_flattened());
        put(d, PALETTE_6_UV, DEFAULT_PALETTE_SIZE_6_UV_COLOR_CDF.as_flattened());
        put(d, PALETTE_7_UV, DEFAULT_PALETTE_SIZE_7_UV_COLOR_CDF.as_flattened());
        put(d, PALETTE_8_UV, DEFAULT_PALETTE_SIZE_8_UV_COLOR_CDF.as_flattened());
        put(d, DELTA_Q, &DEFAULT_DELTA_Q_CDF);
        put(d, DELTA_LF, &DEFAULT_DELTA_LF_CDF);
        put_n(d, DELTA_LF_MULTI, &DEFAULT_DELTA_LF_CDF, 4);
        put(d, INTRA_TX_SET1, DEFAULT_INTRA_TX_TYPE_SET1_CDF.as_flattened().as_flattened());
        put(d, INTRA_TX_SET2, DEFAULT_INTRA_TX_TYPE_SET2_CDF.as_flattened().as_flattened());
        put(d, INTER_TX_SET1, DEFAULT_INTER_TX_TYPE_SET1_CDF.as_flattened());
        put(d, INTER_TX_SET2, &DEFAULT_INTER_TX_TYPE_SET2_CDF);
        put(d, INTER_TX_SET3, DEFAULT_INTER_TX_TYPE_SET3_CDF.as_flattened());
        put(d, USE_OBMC, DEFAULT_USE_OBMC_CDF.as_flattened());
        put(d, INTER_INTRA, DEFAULT_INTER_INTRA_CDF.as_flattened());
        put(d, COMP_REF_TYPE, DEFAULT_COMP_REF_TYPE_CDF.as_flattened());
        put(d, CFL_SIGN, &DEFAULT_CFL_SIGN_CDF);
        put(d, UNI_COMP_REF, DEFAULT_UNI_COMP_REF_CDF.as_flattened().as_flattened());
        put(d, WEDGE_INTER_INTRA, DEFAULT_WEDGE_INTER_INTRA_CDF.as_flattened());
        put(d, COMP_GROUP_IDX, DEFAULT_COMP_GROUP_IDX_CDF.as_flattened());
        put(d, COMPOUND_IDX, DEFAULT_COMPOUND_IDX_CDF.as_flattened());
        put(d, COMPOUND_TYPE, DEFAULT_COMPOUND_TYPE_CDF.as_flattened());
        put(d, INTER_INTRA_MODE, DEFAULT_INTER_INTRA_MODE_CDF.as_flattened());
        put(d, WEDGE_INDEX, DEFAULT_WEDGE_INDEX_CDF.as_flattened());
        put(d, CFL_ALPHA, DEFAULT_CFL_ALPHA_CDF.as_flattened());
        put(d, USE_WIENER, &DEFAULT_USE_WIENER_CDF);
        put(d, USE_SGRPROJ, &DEFAULT_USE_SGRPROJ_CDF);
        put(d, RESTORATION_TYPE, &DEFAULT_RESTORATION_TYPE_CDF);
    }

    /// init_coeff_cdfs( ) for base_q_idx.
    pub fn init_coeff(&mut self, base_q_idx: u32) {
        let idx = match base_q_idx {
            0..=20 => 0,
            21..=60 => 1,
            61..=120 => 2,
            _ => 3,
        };
        let d = &mut self.d[..];
        put(d, TXB_SKIP, DEFAULT_TXB_SKIP_CDF[idx].as_flattened().as_flattened());
        put(d, EOB_PT_16, DEFAULT_EOB_PT_16_CDF[idx].as_flattened().as_flattened());
        put(d, EOB_PT_32, DEFAULT_EOB_PT_32_CDF[idx].as_flattened().as_flattened());
        put(d, EOB_PT_64, DEFAULT_EOB_PT_64_CDF[idx].as_flattened().as_flattened());
        put(d, EOB_PT_128, DEFAULT_EOB_PT_128_CDF[idx].as_flattened().as_flattened());
        put(d, EOB_PT_256, DEFAULT_EOB_PT_256_CDF[idx].as_flattened().as_flattened());
        put(d, EOB_PT_512, DEFAULT_EOB_PT_512_CDF[idx].as_flattened());
        put(d, EOB_PT_1024, DEFAULT_EOB_PT_1024_CDF[idx].as_flattened());
        put(d, EOB_EXTRA, DEFAULT_EOB_EXTRA_CDF[idx].as_flattened().as_flattened().as_flattened());
        put(d, DC_SIGN, DEFAULT_DC_SIGN_CDF[idx].as_flattened().as_flattened());
        put(d, COEFF_BASE_EOB, DEFAULT_COEFF_BASE_EOB_CDF[idx].as_flattened().as_flattened().as_flattened());
        put(d, COEFF_BASE, DEFAULT_COEFF_BASE_CDF[idx].as_flattened().as_flattened().as_flattened());
        put(d, COEFF_BR, DEFAULT_COEFF_BR_CDF[idx].as_flattened().as_flattened().as_flattened());
    }

    /// load_cdfs( ): the arrays of a saved context with every count set to 0.
    pub fn load(&mut self, saved: &Cdfs) {
        self.d.copy_from_slice(&saved.d);
        let mut at = 0;
        for &(n, k) in SPECS {
            for i in 0..n {
                self.d[at + i * k + k - 1] = 0;
            }
            at += n * k;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_cdf_ends_with_32768_and_a_zero_count() {
        let c = Cdfs::default();
        let mut at = 0;
        let mut checked = 0;
        for &(n, k) in SPECS {
            for i in 0..n {
                let cdf = &c.d[at + i * k..at + (i + 1) * k];
                assert_eq!((cdf[k - 2], cdf[k - 1]), (32768, 0), "array at {at}, cdf {i}");
                assert!(cdf[..k - 1].windows(2).all(|w| w[0] <= w[1]), "array at {at}, cdf {i} not increasing");
                checked += 1;
            }
            at += n * k;
        }
        assert_eq!(at, LEN);
        assert!(checked > 1000);
        for q in [0, 30, 100, 200] {
            let mut c = Cdfs::default();
            c.init_coeff(q);
            assert_eq!(c.d[COEFF_BR + 3], 32768);
        }
    }
}
