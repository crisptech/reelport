"""Writes reelport/src/soft/av1/tables.rs from the tables printed in the AV1 Bitstream & Decoding Process Specification
(work/specs/aom-av1). The numbers are copied as printed; only page headers, comments and the names of the spec's
constants (TX_4X4, BLOCK_8X8, DC_PRED, ...: replaced by their values from the spec's own lists) are taken out. Each
table's count is checked against the shape its declaration gives.

The tables are read from av1.clean.txt (work/specs/aom-av1/clean_text.py: the PDF's text with the doubled characters
of its code listings dropped) and every table is read a second time from av1.c.txt (the plain text of the same PDF,
where each highlighted number of a listing is printed twice: the copy that starts a line after the same number ended
the line before is dropped). The two readings must give the same numbers.

    python tools/av1_tables.py
"""

import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
SPEC = HERE / "work" / "specs" / "aom-av1"
OUT = HERE / "reelport" / "src" / "soft" / "av1" / "tables.rs"

BLOCKS = ["4X4", "4X8", "8X4", "8X8", "8X16", "16X8", "16X16", "16X32", "32X16", "32X32", "32X64", "64X32", "64X64",
          "64X128", "128X64", "128X128", "4X16", "16X4", "8X32", "32X8", "16X64", "64X16"]
TXS = ["4X4", "8X8", "16X16", "32X32", "64X64", "4X8", "8X4", "8X16", "16X8", "16X32", "32X16", "32X64", "64X32",
       "4X16", "16X4", "8X32", "32X8", "16X64", "64X16"]
TX_TYPES = ["DCT_DCT", "ADST_DCT", "DCT_ADST", "ADST_ADST", "FLIPADST_DCT", "DCT_FLIPADST", "FLIPADST_FLIPADST",
            "ADST_FLIPADST", "FLIPADST_ADST", "IDTX", "V_DCT", "H_DCT", "V_ADST", "H_ADST", "V_FLIPADST", "H_FLIPADST"]
MODES = ["DC_PRED", "V_PRED", "H_PRED", "D45_PRED", "D135_PRED", "D113_PRED", "D157_PRED", "D203_PRED", "D67_PRED",
         "SMOOTH_PRED", "SMOOTH_V_PRED", "SMOOTH_H_PRED", "PAETH_PRED", "UV_CFL_PRED"]
WEDGES = ["WEDGE_HORIZONTAL", "WEDGE_VERTICAL", "WEDGE_OBLIQUE27", "WEDGE_OBLIQUE63", "WEDGE_OBLIQUE117",
          "WEDGE_OBLIQUE153"]
REFS = ["INTRA_FRAME", "LAST_FRAME", "LAST2_FRAME", "LAST3_FRAME", "GOLDEN_FRAME", "BWDREF_FRAME", "ALTREF2_FRAME",
        "ALTREF_FRAME"]

SYMBOLS: dict[str, int] = {}
SYMBOLS.update({f"BLOCK_{b}": i for i, b in enumerate(BLOCKS)})
SYMBOLS["BLOCK_INVALID"] = 22
SYMBOLS.update({f"TX_{t}": i for i, t in enumerate(TXS)})
SYMBOLS.update({t: i for i, t in enumerate(TX_TYPES)})
SYMBOLS.update({m: i for i, m in enumerate(MODES)})
SYMBOLS.update({w: i for i, w in enumerate(WEDGES)})
SYMBOLS.update({r: i for i, r in enumerate(REFS)})
SYMBOLS.update({"MAX_FRAME_DISTANCE": 31, "SIG_COEF_CONTEXTS_2D": 26})

# name in the specification: (Rust name, element type, shape)
TABLES = [
    # 7.x processes
    ("Div_Mult", "DIV_MULT", "i32", [32]),
    ("Intra_Edge_Kernel", "INTRA_EDGE_KERNEL", "i32", [3, 5]),
    ("Subpel_Filters", "SUBPEL_FILTERS", "i16", [6, 16, 8]),
    ("Warped_Filters", "WARPED_FILTERS", "i16", [193, 8]),
    ("Div_Lut", "DIV_LUT", "i32", [257]),
    ("Obmc_Mask_2", "OBMC_MASK_2", "u8", [2]),
    ("Obmc_Mask_4", "OBMC_MASK_4", "u8", [4]),
    ("Obmc_Mask_8", "OBMC_MASK_8", "u8", [8]),
    ("Obmc_Mask_16", "OBMC_MASK_16", "u8", [16]),
    ("Obmc_Mask_32", "OBMC_MASK_32", "u8", [32]),
    ("Wedge_Master_Oblique_Odd", "WEDGE_MASTER_OBLIQUE_ODD", "u8", [64]),
    ("Wedge_Master_Oblique_Even", "WEDGE_MASTER_OBLIQUE_EVEN", "u8", [64]),
    ("Wedge_Master_Vertical", "WEDGE_MASTER_VERTICAL", "u8", [64]),
    ("Wedge_Codebook", "WEDGE_CODEBOOK", "u8", [3, 16, 3]),
    ("Ii_Weights_1d", "II_WEIGHTS_1D", "u8", [128]),
    ("Quant_Dist_Weight", "QUANT_DIST_WEIGHT", "i32", [4, 2]),
    ("Quant_Dist_Lookup", "QUANT_DIST_LOOKUP", "i32", [4, 2]),
    ("Dc_Qlookup", "DC_QLOOKUP", "i32", [3, 256]),
    ("Ac_Qlookup", "AC_QLOOKUP", "i32", [3, 256]),
    ("Cos128_Lookup", "COS128_LOOKUP", "i32", [65]),
    ("Transform_Row_Shift", "TRANSFORM_ROW_SHIFT", "u8", [19]),
    ("Cdef_Uv_Dir", "CDEF_UV_DIR", "u8", [2, 2, 8]),
    ("Div_Table", "DIV_TABLE", "i32", [9]),
    ("Cdef_Pri_Taps", "CDEF_PRI_TAPS", "i32", [2, 2]),
    ("Cdef_Sec_Taps", "CDEF_SEC_TAPS", "i32", [2, 2]),
    ("Cdef_Directions", "CDEF_DIRECTIONS", "i32", [8, 2, 2]),
    ("Upscale_Filter", "UPSCALE_FILTER", "i16", [64, 8]),
    ("Sgr_Params", "SGR_PARAMS", "i32", [16, 4]),
    ("Intra_Mode_Context", "INTRA_MODE_CONTEXT", "u8", [13]),
    ("Compound_Mode_Ctx_Map", "COMPOUND_MODE_CTX_MAP", "u8", [3, 5]),
    ("Coeff_Base_Ctx_Offset", "COEFF_BASE_CTX_OFFSET", "u8", [19, 5, 5]),
    ("Coeff_Base_Pos_Ctx_Offset", "COEFF_BASE_POS_CTX_OFFSET", "u8", [3]),
    ("Mag_Ref_Offset_With_Tx_Class", "MAG_REF_OFFSET_WITH_TX_CLASS", "u8", [3, 3, 2]),
    ("Filter_Intra_Mode_To_Intra_Dir", "FILTER_INTRA_MODE_TO_INTRA_DIR", "u8", [5]),
    ("Max_Tx_Depth", "MAX_TX_DEPTH", "u8", [22]),
    ("Subsampled_Size", "SUBSAMPLED_SIZE", "u8", [22, 2, 2]),
    ("Tx_Type_In_Set_Intra", "TX_TYPE_IN_SET_INTRA", "u8", [3, 16]),
    ("Tx_Type_In_Set_Inter", "TX_TYPE_IN_SET_INTER", "u8", [4, 16]),
    ("Tx_Type_Intra_Inv_Set1", "TX_TYPE_INTRA_INV_SET1", "u8", [7]),
    ("Tx_Type_Intra_Inv_Set2", "TX_TYPE_INTRA_INV_SET2", "u8", [5]),
    ("Tx_Type_Inter_Inv_Set1", "TX_TYPE_INTER_INV_SET1", "u8", [16]),
    ("Tx_Type_Inter_Inv_Set2", "TX_TYPE_INTER_INV_SET2", "u8", [12]),
    ("Tx_Type_Inter_Inv_Set3", "TX_TYPE_INTER_INV_SET3", "u8", [2]),
    ("Wiener_Taps_Mid", "WIENER_TAPS_MID", "i32", [3]),
    ("Sgrproj_Xqd_Mid", "SGRPROJ_XQD_MID", "i32", [2]),
    ("Wiener_Taps_Min", "WIENER_TAPS_MIN", "i32", [3]),
    ("Wiener_Taps_Max", "WIENER_TAPS_MAX", "i32", [3]),
    ("Wiener_Taps_K", "WIENER_TAPS_K", "i32", [3]),
    ("Sgrproj_Xqd_Min", "SGRPROJ_XQD_MIN", "i32", [2]),
    ("Sgrproj_Xqd_Max", "SGRPROJ_XQD_MAX", "i32", [2]),
    # 9.2 scans
    ("Default_Scan_4x4", "DEFAULT_SCAN_4X4", "u16", [16]),
    ("Mcol_Scan_4x4", "MCOL_SCAN_4X4", "u16", [16]),
    ("Mrow_Scan_4x4", "MROW_SCAN_4X4", "u16", [16]),
    ("Default_Scan_4x8", "DEFAULT_SCAN_4X8", "u16", [32]),
    ("Mcol_Scan_4x8", "MCOL_SCAN_4X8", "u16", [32]),
    ("Mrow_Scan_4x8", "MROW_SCAN_4X8", "u16", [32]),
    ("Default_Scan_8x4", "DEFAULT_SCAN_8X4", "u16", [32]),
    ("Mcol_Scan_8x4", "MCOL_SCAN_8X4", "u16", [32]),
    ("Mrow_Scan_8x4", "MROW_SCAN_8X4", "u16", [32]),
    ("Default_Scan_8x8", "DEFAULT_SCAN_8X8", "u16", [64]),
    ("Mcol_Scan_8x8", "MCOL_SCAN_8X8", "u16", [64]),
    ("Mrow_Scan_8x8", "MROW_SCAN_8X8", "u16", [64]),
    ("Default_Scan_8x16", "DEFAULT_SCAN_8X16", "u16", [128]),
    ("Mcol_Scan_8x16", "MCOL_SCAN_8X16", "u16", [128]),
    ("Mrow_Scan_8x16", "MROW_SCAN_8X16", "u16", [128]),
    ("Default_Scan_16x8", "DEFAULT_SCAN_16X8", "u16", [128]),
    ("Mcol_Scan_16x8", "MCOL_SCAN_16X8", "u16", [128]),
    ("Mrow_Scan_16x8", "MROW_SCAN_16X8", "u16", [128]),
    ("Default_Scan_16x16", "DEFAULT_SCAN_16X16", "u16", [256]),
    ("Mcol_Scan_16x16", "MCOL_SCAN_16X16", "u16", [256]),
    ("Mrow_Scan_16x16", "MROW_SCAN_16X16", "u16", [256]),
    ("Default_Scan_16x32", "DEFAULT_SCAN_16X32", "u16", [512]),
    ("Default_Scan_32x16", "DEFAULT_SCAN_32X16", "u16", [512]),
    ("Default_Scan_32x32", "DEFAULT_SCAN_32X32", "u16", [1024]),
    ("Default_Scan_4x16", "DEFAULT_SCAN_4X16", "u16", [64]),
    ("Mcol_Scan_4x16", "MCOL_SCAN_4X16", "u16", [64]),
    ("Mrow_Scan_4x16", "MROW_SCAN_4X16", "u16", [64]),
    ("Default_Scan_16x4", "DEFAULT_SCAN_16X4", "u16", [64]),
    ("Mcol_Scan_16x4", "MCOL_SCAN_16X4", "u16", [64]),
    ("Mrow_Scan_16x4", "MROW_SCAN_16X4", "u16", [64]),
    ("Default_Scan_8x32", "DEFAULT_SCAN_8X32", "u16", [256]),
    ("Default_Scan_32x8", "DEFAULT_SCAN_32X8", "u16", [256]),
    # 9.3 conversion tables
    ("Mi_Width_Log2", "MI_WIDTH_LOG2", "u8", [22]),
    ("Mi_Height_Log2", "MI_HEIGHT_LOG2", "u8", [22]),
    ("Num_4x4_Blocks_Wide", "NUM_4X4_BLOCKS_WIDE", "u8", [22]),
    ("Num_4x4_Blocks_High", "NUM_4X4_BLOCKS_HIGH", "u8", [22]),
    ("Size_Group", "SIZE_GROUP", "u8", [22]),
    ("Max_Tx_Size_Rect", "MAX_TX_SIZE_RECT", "u8", [22]),
    ("Partition_Subsize", "PARTITION_SUBSIZE", "u8", [10, 22]),
    ("Split_Tx_Size", "SPLIT_TX_SIZE", "u8", [19]),
    ("Mode_To_Txfm", "MODE_TO_TXFM", "u8", [14]),
    ("Palette_Color_Context", "PALETTE_COLOR_CONTEXT", "i8", [9]),
    ("Palette_Color_Hash_Multipliers", "PALETTE_COLOR_HASH_MULTIPLIERS", "u8", [3]),
    ("Sm_Weights_Tx_4x4", "SM_WEIGHTS_TX_4X4", "u8", [4]),
    ("Sm_Weights_Tx_8x8", "SM_WEIGHTS_TX_8X8", "u8", [8]),
    ("Sm_Weights_Tx_16x16", "SM_WEIGHTS_TX_16X16", "u8", [16]),
    ("Sm_Weights_Tx_32x32", "SM_WEIGHTS_TX_32X32", "u8", [32]),
    ("Sm_Weights_Tx_64x64", "SM_WEIGHTS_TX_64X64", "u8", [64]),
    ("Mode_To_Angle", "MODE_TO_ANGLE", "i32", [13]),
    ("Dr_Intra_Derivative", "DR_INTRA_DERIVATIVE", "i32", [90]),
    ("Intra_Filter_Taps", "INTRA_FILTER_TAPS", "i32", [5, 8, 7]),
    ("Tx_Size_Sqr", "TX_SIZE_SQR", "u8", [19]),
    ("Tx_Size_Sqr_Up", "TX_SIZE_SQR_UP", "u8", [19]),
    ("Tx_Width", "TX_WIDTH", "u8", [19]),
    ("Tx_Height", "TX_HEIGHT", "u8", [19]),
    ("Tx_Width_Log2", "TX_WIDTH_LOG2", "u8", [19]),
    ("Tx_Height_Log2", "TX_HEIGHT_LOG2", "u8", [19]),
    ("Wedge_Bits", "WEDGE_BITS", "u8", [22]),
    ("Sig_Ref_Diff_Offset", "SIG_REF_DIFF_OFFSET", "u8", [3, 5, 2]),
    ("Adjusted_Tx_Size", "ADJUSTED_TX_SIZE", "u8", [19]),
    ("Gaussian_Sequence", "GAUSSIAN_SEQUENCE", "i16", [2048]),
    # 9.4 default CDFs (each with its count slot)
    ("Default_Intra_Frame_Y_Mode_Cdf", "DEFAULT_INTRA_FRAME_Y_MODE_CDF", "u16", [5, 5, 14]),
    ("Default_Y_Mode_Cdf", "DEFAULT_Y_MODE_CDF", "u16", [4, 14]),
    ("Default_Uv_Mode_Cfl_Not_Allowed_Cdf", "DEFAULT_UV_MODE_CFL_NOT_ALLOWED_CDF", "u16", [13, 14]),
    ("Default_Uv_Mode_Cfl_Allowed_Cdf", "DEFAULT_UV_MODE_CFL_ALLOWED_CDF", "u16", [13, 15]),
    ("Default_Angle_Delta_Cdf", "DEFAULT_ANGLE_DELTA_CDF", "u16", [8, 8]),
    ("Default_Intrabc_Cdf", "DEFAULT_INTRABC_CDF", "u16", [3]),
    ("Default_Partition_W8_Cdf", "DEFAULT_PARTITION_W8_CDF", "u16", [4, 5]),
    ("Default_Partition_W16_Cdf", "DEFAULT_PARTITION_W16_CDF", "u16", [4, 11]),
    ("Default_Partition_W32_Cdf", "DEFAULT_PARTITION_W32_CDF", "u16", [4, 11]),
    ("Default_Partition_W64_Cdf", "DEFAULT_PARTITION_W64_CDF", "u16", [4, 11]),
    ("Default_Partition_W128_Cdf", "DEFAULT_PARTITION_W128_CDF", "u16", [4, 9]),
    ("Default_Tx_8x8_Cdf", "DEFAULT_TX_8X8_CDF", "u16", [3, 3]),
    ("Default_Tx_16x16_Cdf", "DEFAULT_TX_16X16_CDF", "u16", [3, 4]),
    ("Default_Tx_32x32_Cdf", "DEFAULT_TX_32X32_CDF", "u16", [3, 4]),
    ("Default_Tx_64x64_Cdf", "DEFAULT_TX_64X64_CDF", "u16", [3, 4]),
    ("Default_Txfm_Split_Cdf", "DEFAULT_TXFM_SPLIT_CDF", "u16", [21, 3]),
    ("Default_Filter_Intra_Mode_Cdf", "DEFAULT_FILTER_INTRA_MODE_CDF", "u16", [6]),
    ("Default_Filter_Intra_Cdf", "DEFAULT_FILTER_INTRA_CDF", "u16", [22, 3]),
    ("Default_Segment_Id_Cdf", "DEFAULT_SEGMENT_ID_CDF", "u16", [3, 9]),
    ("Default_Segment_Id_Predicted_Cdf", "DEFAULT_SEGMENT_ID_PREDICTED_CDF", "u16", [3, 3]),
    ("Default_Mv_Class0_Hp_Cdf", "DEFAULT_MV_CLASS0_HP_CDF", "u16", [3]),
    ("Default_Mv_Hp_Cdf", "DEFAULT_MV_HP_CDF", "u16", [3]),
    ("Default_Mv_Sign_Cdf", "DEFAULT_MV_SIGN_CDF", "u16", [3]),
    ("Default_Mv_Bit_Cdf", "DEFAULT_MV_BIT_CDF", "u16", [10, 3]),
    ("Default_Mv_Class0_Bit_Cdf", "DEFAULT_MV_CLASS0_BIT_CDF", "u16", [3]),
    ("Default_New_Mv_Cdf", "DEFAULT_NEW_MV_CDF", "u16", [6, 3]),
    ("Default_Zero_Mv_Cdf", "DEFAULT_ZERO_MV_CDF", "u16", [2, 3]),
    ("Default_Ref_Mv_Cdf", "DEFAULT_REF_MV_CDF", "u16", [6, 3]),
    ("Default_Drl_Mode_Cdf", "DEFAULT_DRL_MODE_CDF", "u16", [3, 3]),
    ("Default_Is_Inter_Cdf", "DEFAULT_IS_INTER_CDF", "u16", [4, 3]),
    ("Default_Comp_Mode_Cdf", "DEFAULT_COMP_MODE_CDF", "u16", [5, 3]),
    ("Default_Skip_Mode_Cdf", "DEFAULT_SKIP_MODE_CDF", "u16", [3, 3]),
    ("Default_Skip_Cdf", "DEFAULT_SKIP_CDF", "u16", [3, 3]),
    ("Default_Comp_Ref_Cdf", "DEFAULT_COMP_REF_CDF", "u16", [3, 3, 3]),
    ("Default_Comp_Bwd_Ref_Cdf", "DEFAULT_COMP_BWD_REF_CDF", "u16", [3, 2, 3]),
    ("Default_Single_Ref_Cdf", "DEFAULT_SINGLE_REF_CDF", "u16", [3, 6, 3]),
    ("Default_Compound_Mode_Cdf", "DEFAULT_COMPOUND_MODE_CDF", "u16", [8, 9]),
    ("Default_Interp_Filter_Cdf", "DEFAULT_INTERP_FILTER_CDF", "u16", [16, 4]),
    ("Default_Motion_Mode_Cdf", "DEFAULT_MOTION_MODE_CDF", "u16", [22, 4]),
    ("Default_Mv_Joint_Cdf", "DEFAULT_MV_JOINT_CDF", "u16", [5]),
    ("Default_Mv_Class_Cdf", "DEFAULT_MV_CLASS_CDF", "u16", [2, 12]),
    ("Default_Mv_Class0_Fr_Cdf", "DEFAULT_MV_CLASS0_FR_CDF", "u16", [2, 2, 5]),
    ("Default_Mv_Fr_Cdf", "DEFAULT_MV_FR_CDF", "u16", [2, 5]),
    ("Default_Palette_Y_Size_Cdf", "DEFAULT_PALETTE_Y_SIZE_CDF", "u16", [7, 8]),
    ("Default_Palette_Uv_Size_Cdf", "DEFAULT_PALETTE_UV_SIZE_CDF", "u16", [7, 8]),
    ("Default_Palette_Size_2_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_2_Y_COLOR_CDF", "u16", [5, 3]),
    ("Default_Palette_Size_3_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_3_Y_COLOR_CDF", "u16", [5, 4]),
    ("Default_Palette_Size_4_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_4_Y_COLOR_CDF", "u16", [5, 5]),
    ("Default_Palette_Size_5_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_5_Y_COLOR_CDF", "u16", [5, 6]),
    ("Default_Palette_Size_6_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_6_Y_COLOR_CDF", "u16", [5, 7]),
    ("Default_Palette_Size_7_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_7_Y_COLOR_CDF", "u16", [5, 8]),
    ("Default_Palette_Size_8_Y_Color_Cdf", "DEFAULT_PALETTE_SIZE_8_Y_COLOR_CDF", "u16", [5, 9]),
    ("Default_Palette_Size_2_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_2_UV_COLOR_CDF", "u16", [5, 3]),
    ("Default_Palette_Size_3_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_3_UV_COLOR_CDF", "u16", [5, 4]),
    ("Default_Palette_Size_4_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_4_UV_COLOR_CDF", "u16", [5, 5]),
    ("Default_Palette_Size_5_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_5_UV_COLOR_CDF", "u16", [5, 6]),
    ("Default_Palette_Size_6_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_6_UV_COLOR_CDF", "u16", [5, 7]),
    ("Default_Palette_Size_7_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_7_UV_COLOR_CDF", "u16", [5, 8]),
    ("Default_Palette_Size_8_Uv_Color_Cdf", "DEFAULT_PALETTE_SIZE_8_UV_COLOR_CDF", "u16", [5, 9]),
    ("Default_Palette_Y_Mode_Cdf", "DEFAULT_PALETTE_Y_MODE_CDF", "u16", [7, 3, 3]),
    ("Default_Palette_Uv_Mode_Cdf", "DEFAULT_PALETTE_UV_MODE_CDF", "u16", [2, 3]),
    ("Default_Delta_Q_Cdf", "DEFAULT_DELTA_Q_CDF", "u16", [5]),
    ("Default_Delta_Lf_Cdf", "DEFAULT_DELTA_LF_CDF", "u16", [5]),
    ("Default_Intra_Tx_Type_Set1_Cdf", "DEFAULT_INTRA_TX_TYPE_SET1_CDF", "u16", [2, 13, 8]),
    ("Default_Intra_Tx_Type_Set2_Cdf", "DEFAULT_INTRA_TX_TYPE_SET2_CDF", "u16", [3, 13, 6]),
    ("Default_Inter_Tx_Type_Set1_Cdf", "DEFAULT_INTER_TX_TYPE_SET1_CDF", "u16", [2, 17]),
    ("Default_Inter_Tx_Type_Set2_Cdf", "DEFAULT_INTER_TX_TYPE_SET2_CDF", "u16", [13]),
    ("Default_Inter_Tx_Type_Set3_Cdf", "DEFAULT_INTER_TX_TYPE_SET3_CDF", "u16", [4, 3]),
    ("Default_Compound_Idx_Cdf", "DEFAULT_COMPOUND_IDX_CDF", "u16", [6, 3]),
    ("Default_Comp_Group_Idx_Cdf", "DEFAULT_COMP_GROUP_IDX_CDF", "u16", [6, 3]),
    ("Default_Compound_Type_Cdf", "DEFAULT_COMPOUND_TYPE_CDF", "u16", [22, 3]),
    ("Default_Inter_Intra_Cdf", "DEFAULT_INTER_INTRA_CDF", "u16", [3, 3]),
    ("Default_Inter_Intra_Mode_Cdf", "DEFAULT_INTER_INTRA_MODE_CDF", "u16", [3, 5]),
    ("Default_Wedge_Index_Cdf", "DEFAULT_WEDGE_INDEX_CDF", "u16", [22, 17]),
    ("Default_Wedge_Inter_Intra_Cdf", "DEFAULT_WEDGE_INTER_INTRA_CDF", "u16", [22, 3]),
    ("Default_Use_Obmc_Cdf", "DEFAULT_USE_OBMC_CDF", "u16", [22, 3]),
    ("Default_Comp_Ref_Type_Cdf", "DEFAULT_COMP_REF_TYPE_CDF", "u16", [5, 3]),
    ("Default_Uni_Comp_Ref_Cdf", "DEFAULT_UNI_COMP_REF_CDF", "u16", [3, 3, 3]),
    ("Default_Cfl_Sign_Cdf", "DEFAULT_CFL_SIGN_CDF", "u16", [9]),
    ("Default_Cfl_Alpha_Cdf", "DEFAULT_CFL_ALPHA_CDF", "u16", [6, 17]),
    ("Default_Use_Wiener_Cdf", "DEFAULT_USE_WIENER_CDF", "u16", [3]),
    ("Default_Use_Sgrproj_Cdf", "DEFAULT_USE_SGRPROJ_CDF", "u16", [3]),
    ("Default_Restoration_Type_Cdf", "DEFAULT_RESTORATION_TYPE_CDF", "u16", [4]),
    ("Default_Txb_Skip_Cdf", "DEFAULT_TXB_SKIP_CDF", "u16", [4, 5, 13, 3]),
    ("Default_Eob_Pt_16_Cdf", "DEFAULT_EOB_PT_16_CDF", "u16", [4, 2, 2, 6]),
    ("Default_Eob_Pt_32_Cdf", "DEFAULT_EOB_PT_32_CDF", "u16", [4, 2, 2, 7]),
    ("Default_Eob_Pt_64_Cdf", "DEFAULT_EOB_PT_64_CDF", "u16", [4, 2, 2, 8]),
    ("Default_Eob_Pt_128_Cdf", "DEFAULT_EOB_PT_128_CDF", "u16", [4, 2, 2, 9]),
    ("Default_Eob_Pt_256_Cdf", "DEFAULT_EOB_PT_256_CDF", "u16", [4, 2, 2, 10]),
    ("Default_Eob_Pt_512_Cdf", "DEFAULT_EOB_PT_512_CDF", "u16", [4, 2, 11]),
    ("Default_Eob_Pt_1024_Cdf", "DEFAULT_EOB_PT_1024_CDF", "u16", [4, 2, 12]),
    ("Default_Eob_Extra_Cdf", "DEFAULT_EOB_EXTRA_CDF", "u16", [4, 5, 2, 9, 3]),
    ("Default_Dc_Sign_Cdf", "DEFAULT_DC_SIGN_CDF", "u16", [4, 2, 3, 3]),
    ("Default_Coeff_Base_Eob_Cdf", "DEFAULT_COEFF_BASE_EOB_CDF", "u16", [4, 5, 2, 4, 4]),
    ("Default_Coeff_Base_Cdf", "DEFAULT_COEFF_BASE_CDF", "u16", [4, 5, 2, 42, 5]),
    ("Default_Coeff_Br_Cdf", "DEFAULT_COEFF_BR_CDF", "u16", [4, 5, 2, 21, 5]),
    # 9.5 quantizer matrices
    ("Qm_Offset", "QM_OFFSET", "u16", [19]),
    ("Quantizer_Matrix", "QUANTIZER_MATRIX", "u8", [15, 2, 3344]),
]

NOISE = re.compile(r"^(=== page \d+ ===|AV1 Bitstream & Decoding Process Specification|Section: .*|Page \d+ of \d+)$")


def strip_noise(lines: list[str]) -> list[str]:
    return [ln for ln in lines if not NOISE.match(ln.strip())]


def body_after(text: str, start: int) -> str:
    """The brace-balanced initialiser that starts at the first '{' at or after `start`."""
    i = text.index("{", start)
    depth = 0
    for j in range(i, len(text)):
        if text[j] == "{":
            depth += 1
        elif text[j] == "}":
            depth -= 1
            if depth == 0:
                return text[i:j + 1]
    sys.exit("unbalanced braces")


def values(body: str) -> list[int]:
    body = re.sub(r"//[^\n]*", " ", body)
    body = re.sub(r"/\*.*?\*/", " ", body, flags=re.DOTALL)
    out = []
    for item in re.split(r"[{},\n]", body):
        item = item.strip()
        if not item:
            continue
        expr = re.sub(r"[A-Za-z_][A-Za-z0-9_]*", lambda m: str(SYMBOLS[m.group(0)]), item)
        if not re.fullmatch(r"[-+*()\s\d<>]+", expr):
            sys.exit(f"unexpected item {item!r}")
        out.append(int(eval(expr)))
    return out


def find_decl(text: str, name: str) -> int:
    m = re.search(r"(?m)^" + re.escape(name) + r"\s*\[", text)
    if not m:
        sys.exit(f"table {name} not found")
    # the table itself, not a use of it: '=' before the next newline after the brackets
    for m in re.finditer(r"(?m)^" + re.escape(name) + r"\s*\[[^=]{0,200}?\]\s*=", text):
        return m.start()
    sys.exit(f"declaration of {name} not found")


def clean_reading(text: str, name: str) -> list[int]:
    at = find_decl(text, name)
    return values(body_after(text, at))


# the constants the declarations' sizes are written with (section 3)
CONSTANTS = {
    "INTRA_MODE_CONTEXTS": 5, "INTRA_MODES": 13, "BLOCK_SIZE_GROUPS": 4, "UV_INTRA_MODES_CFL_NOT_ALLOWED": 13,
    "UV_INTRA_MODES_CFL_ALLOWED": 14, "DIRECTIONAL_MODES": 8, "MAX_ANGLE_DELTA": 3, "PARTITION_CONTEXTS": 4,
    "TX_SIZE_CONTEXTS": 3, "MAX_TX_DEPTH": 2, "TXFM_PARTITION_CONTEXTS": 21, "BLOCK_SIZES": 22,
    "SEGMENT_ID_CONTEXTS": 3, "MAX_SEGMENTS": 8, "SEGMENT_ID_PREDICTED_CONTEXTS": 3, "MV_OFFSET_BITS": 10,
    "NEW_MV_CONTEXTS": 6, "ZERO_MV_CONTEXTS": 2, "REF_MV_CONTEXTS": 6, "DRL_MODE_CONTEXTS": 3,
    "IS_INTER_CONTEXTS": 4, "COMP_INTER_CONTEXTS": 5, "SKIP_MODE_CONTEXTS": 3, "SKIP_CONTEXTS": 3, "REF_CONTEXTS": 3,
    "FWD_REFS": 4, "BWD_REFS": 3, "SINGLE_REFS": 7, "COMPOUND_MODE_CONTEXTS": 8, "COMPOUND_MODES": 8,
    "INTERP_FILTER_CONTEXTS": 16, "INTERP_FILTERS": 3, "MOTION_MODES": 3, "MV_JOINTS": 4, "MV_CLASSES": 11,
    "CLASS0_SIZE": 2, "PALETTE_BLOCK_SIZE_CONTEXTS": 7, "PALETTE_SIZES": 7, "PALETTE_COLOR_CONTEXTS": 5,
    "PALETTE_Y_MODE_CONTEXTS": 3, "PALETTE_UV_MODE_CONTEXTS": 2, "DELTA_Q_SMALL": 3, "DELTA_LF_SMALL": 3,
    "COMPOUND_IDX_CONTEXTS": 6, "COMP_GROUP_IDX_CONTEXTS": 6, "COMPOUND_TYPES": 2, "INTERINTRA_MODES": 4,
    "COMP_REF_TYPE_CONTEXTS": 5, "UNIDIR_COMP_REFS": 4, "CFL_JOINT_SIGNS": 8, "CFL_ALPHA_CONTEXTS": 6,
    "CFL_ALPHABET_SIZE": 16, "RESTORE_SWITCHABLE": 3, "COEFF_CDF_Q_CTXS": 4, "TX_SIZES": 5, "TXB_SKIP_CONTEXTS": 13,
    "PLANE_TYPES": 2, "EOB_COEF_CONTEXTS": 9, "DC_SIGN_CONTEXTS": 3, "SIG_COEF_CONTEXTS_EOB": 4,
    "SIG_COEF_CONTEXTS": 42, "LEVEL_CONTEXTS": 21, "BR_CDF_SIZE": 4, "TX_SIZES_ALL": 19, "QM_TOTAL_SIZE": 3344,
    "INTRA_EDGE_KERNELS": 3, "INTRA_EDGE_TAPS": 5, "WARPEDPIXEL_PREC_SHIFTS": 64, "DIV_LUT_NUM": 257,
    "MASK_MASTER_SIZE": 64, "MAX_SB_SIZE": 128, "SUPERRES_FILTER_SHIFTS": 64, "SUPERRES_FILTER_TAPS": 8,
    "SGRPROJ_PARAMS_BITS": 4, "COMP_NEWMV_CTXS": 5, "INTRA_FILTER_MODES": 5, "TX_SET_TYPES_INTRA": 3,
    "TX_SET_TYPES_INTER": 4, "TX_TYPES": 16, "SEG_LVL_MAX": 8, "PALETTE_MAX_COLOR_CONTEXT_HASH": 8,
    "PALETTE_NUM_NEIGHBORS": 3, "SIG_REF_DIFF_OFFSET_NUM": 5, "REFS_PER_FRAME": 7,
}


def declared_shape(text: str, name: str) -> list[int] | None:
    """The sizes in a table's declaration, or None where one is not a number or a constant expression."""
    at = find_decl(text, name)
    head = " ".join(text[at:text.index("=", at)].split())
    dims = []
    found = [d.strip() for d in re.findall(r"\[([^\]]*)\]", head)]
    # a size split by the PDF's line break comes as "[ X + ][ 1 ]" or with an empty pair between
    joined: list[str] = []
    for d in found:
        if joined and re.search(r"[-+*]$", joined[-1]):
            joined[-1] += " " + d
        else:
            joined.append(d)
    for d in joined:
        if not d:
            continue
        expr = re.sub(r"[A-Za-z_][A-Za-z0-9_]*", lambda m: str(CONSTANTS.get(m.group(0), "X")), d)
        if not re.fullmatch(r"[-+*()\s\d<>]+", expr):
            return None
        dims.append(int(eval(expr)))
    return dims


def plain_reading(lines: list[str], name: str, count: int) -> list[int]:
    """The same table from av1.c.txt: a line that starts with the digits a number on the line before ended with
    starts with that number's second copy, which is dropped."""
    head = re.compile(r"^" + re.escape(name) + r"\s*(\[|$)")
    decl = re.compile(r"^" + re.escape(name) + r"\s*\[[^=]*\]\s*=\s*\{")
    for i, line in enumerate(lines):
        if not head.match(line) or not decl.match(" ".join(lines[i:i + 6])):
            continue
        prev = ""
        seen_eq = False
        started = False
        pending = ""
        vals: list[int] = []
        for ln in lines[i:]:
            m = re.search(r"(-?)([0-9A-Z_][0-9A-Za-z_]*|[*+<>]+)\s*$", prev)
            cur = ln
            if m and re.match(re.escape(m.group(2)) + r"(?![0-9A-Za-z_])", cur):
                cur = cur[len(m.group(2)):]
            prev = ln
            if not started:
                if "=" in cur:
                    seen_eq = True
                    cur = cur[cur.index("=") + 1:]
                if not seen_eq or "{" not in cur:
                    continue
                started = True
                cur = cur[cur.index("{"):]
            cur = re.sub(r"//.*", " ", cur)
            cur = re.sub(r"/\*.*?\*/", " ", cur)
            # a value at the end of one line and another at the start of the next are two items (some of the
            # specification's lines end with no comma); an operator between them joins them into one
            if re.search(r"[0-9A-Za-z_]\s*$", pending) and re.match(r"\s*[-0-9A-Za-z_]", cur):
                pending += ","
            pending += " " + cur
            pieces = re.split(r"[{},]", pending)
            # the last piece may continue on the next line
            pending = pieces[-1]
            for item in pieces[:-1]:
                item = item.strip()
                if not item:
                    continue
                expr = re.sub(r"[A-Za-z_][A-Za-z0-9_]*", lambda mm: str(SYMBOLS.get(mm.group(0), "X")), item)
                if not re.fullmatch(r"[-+*()\s\d<>]+", expr):
                    return vals
                vals.append(int(eval(expr)))
                if len(vals) >= count:
                    return vals
        return vals
    return []


def nest(vals: list[int], shape: list[int]) -> str:
    if len(shape) == 1:
        return "[" + ", ".join(str(v) for v in vals) + "]"
    step = len(vals) // shape[0]
    return "[" + ", ".join(nest(vals[i * step:(i + 1) * step], shape[1:]) for i in range(shape[0])) + "]"


RANGES = {"u8": (0, 255), "i8": (-128, 127), "u16": (0, 65535), "i16": (-32768, 32767), "i32": (-(2**31), 2**31 - 1)}


def main() -> None:
    clean = "\n".join(strip_noise((SPEC / "av1.clean.txt").read_text(encoding="utf-8").splitlines()))
    plain = strip_noise((SPEC / "av1.c.txt").read_text(encoding="utf-8-sig").splitlines())
    parts = [
        "//! AV1 tables, generated by tools/av1_tables.py from the tables printed in the AV1 Bitstream & Decoding Process",
        "//! Specification (work/specs/aom-av1). Do not edit by hand.",
        "",
        "#![allow(clippy::unreadable_literal)]",
        "",
    ]
    differ = 0
    for spec_name, rust_name, ty, shape in TABLES:
        vals = clean_reading(clean, spec_name)
        declared = declared_shape(clean, spec_name)
        if declared is not None and declared != shape:
            sys.exit(f"{spec_name}: declared {declared}, listed here as {shape}")
        want = 1
        for s in shape:
            want *= s
        if len(vals) != want:
            sys.exit(f"{spec_name}: {len(vals)} numbers, the shape {shape} needs {want}")
        lo, hi = RANGES[ty]
        if any(v < lo or v > hi for v in vals):
            sys.exit(f"{spec_name}: a value outside {ty}")
        second = plain_reading(plain, spec_name, want)
        same = second == vals
        if not same:
            differ += 1
        t = ty
        for s in reversed(shape):
            t = f"[{t}; {s}]"
        parts.append(f"pub static {rust_name}: {t} = {nest(vals, shape)};")
        parts.append("")
        print(f"{spec_name}: {len(vals)} {'(second reading agrees)' if same else '(SECOND READING DIFFERS)'}")
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text("\n".join(parts), encoding="utf-8", newline="\n")
    print("wrote", OUT, f"{len(TABLES)} tables, {differ} where the second reading differs")
    if differ:
        sys.exit(1)


if __name__ == "__main__":
    main()
