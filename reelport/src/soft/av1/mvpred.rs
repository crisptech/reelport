//! Motion vector prediction (7.10), the motion field estimation (7.9) and its storage (7.19).

use super::tables::*;
use super::tile::{Tile, MAX_MV_STACK};
use super::*;

const REF_CAT_LEVEL: i32 = 640;
const MV_BORDER: i32 = 128;
const REFMVS_LIMIT: i32 = (1 << 12) - 1;
const MAX_FRAME_DISTANCE: i32 = 31;
const INVALID_MV: i16 = i16::MIN;

fn get_mv_projection(mv: [i32; 2], numerator: i32, denominator: i32) -> [i32; 2] {
    let den = denominator.clamp(0, MAX_FRAME_DISTANCE) as usize;
    let num = numerator.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE);
    let mut out = [0; 2];
    for i in 0..2 {
        let scaled = round2_signed_64(mv[i] as i64 * num as i64 * DIV_MULT[den] as i64, 14);
        out[i] = scaled.clamp(-(1 << 14) + 1, (1 << 14) - 1) as i32;
    }
    out
}

fn project(v8: i32, delta: i32, dst_sign: i32, max8: i32, max_off8: i32) -> Option<i32> {
    let base8 = (v8 >> 3) << 3;
    let offset8 = if delta >= 0 { delta >> (3 + 1 + 2) } else { -((-delta) >> (3 + 1 + 2)) };
    let v = v8 + dst_sign * offset8;
    if v < 0 || v >= max8 || v < base8 - max_off8 || v >= base8 + 8 + max_off8 {
        None
    } else {
        Some(v)
    }
}

/// The motion field estimation process (7.9): MotionFieldMvs[ ref ][ y8 ][ x8 ] for ref 0..7 (0 unused).
pub fn motion_field(seq: &SequenceHeader, h: &FrameHeader, mi_rows: usize, mi_cols: usize, order_hints: &[u32; 8], slots: &[Option<Arc<Slot>>; 8]) -> Vec<[i16; 2]> {
    let (w8, h8) = (mi_cols >> 1, mi_rows >> 1);
    let n = w8 * h8;
    let mut mf = vec![[INVALID_MV; 2]; 8 * n];
    let dist = |a: u32, b: u32| crate::av1::get_relative_dist(seq, a, b);
    let mut projection = |src: usize, dst_sign: i32| -> bool {
        let Some(s) = &slots[src] else { return false };
        if s.mi_rows != mi_rows || s.mi_cols != mi_cols || s.frame_type == crate::av1::INTRA_ONLY_FRAME || s.frame_type == crate::av1::KEY_FRAME {
            return false;
        }
        if s.mvs.len() != n {
            return false;
        }
        for y8 in 0..h8 {
            for x8 in 0..w8 {
                let (mv, src_ref) = s.mvs[y8 * w8 + x8];
                if src_ref <= INTRA_FRAME {
                    continue;
                }
                let ref_to_cur = dist(order_hints[src], h.order_hint);
                let ref_offset = dist(order_hints[src], s.saved_order_hints[src_ref as usize]);
                let pos_valid = ref_to_cur.abs() <= MAX_FRAME_DISTANCE && ref_offset.abs() <= MAX_FRAME_DISTANCE && ref_offset > 0;
                if !pos_valid {
                    continue;
                }
                let mv = [mv[0] as i32, mv[1] as i32];
                let proj = get_mv_projection(mv, ref_to_cur * dst_sign, ref_offset);
                let Some(py) = project(y8 as i32, proj[0], dst_sign, h8 as i32, 0) else { continue };
                let Some(px) = project(x8 as i32, proj[1], dst_sign, w8 as i32, 8) else { continue };
                for dst in 1..8 {
                    let ref_to_dst = dist(h.order_hint, order_hints[dst]);
                    let p = get_mv_projection(mv, ref_to_dst, ref_offset);
                    mf[dst * n + py as usize * w8 + px as usize] = [p[0] as i16, p[1] as i16];
                }
            }
        }
        true
    };
    let last = slots[LAST_FRAME as usize].as_ref();
    let cur_gold = order_hints[GOLDEN_FRAME as usize];
    let last_alt = last.map_or(0, |s| s.saved_order_hints[ALTREF_FRAME as usize]);
    if last.is_some() && last_alt != cur_gold {
        projection(LAST_FRAME as usize, -1);
    }
    let mut ref_stamp = 3 - 2;
    if dist(order_hints[BWDREF_FRAME as usize], h.order_hint) > 0 && projection(BWDREF_FRAME as usize, 1) {
        ref_stamp -= 1;
    }
    if dist(order_hints[ALTREF2_FRAME as usize], h.order_hint) > 0 && projection(ALTREF2_FRAME as usize, 1) {
        ref_stamp -= 1;
    }
    if dist(order_hints[ALTREF_FRAME as usize], h.order_hint) > 0 && ref_stamp >= 0 && projection(ALTREF_FRAME as usize, 1) {
        ref_stamp -= 1;
    }
    if ref_stamp >= 0 {
        projection(LAST2_FRAME as usize, -1);
    }
    mf
}

/// The motion field motion vector storage process (7.19) at the odd rows and columns (all later frames read).
pub fn store_motion_field<P>(f: &FrameInfo<P>) -> Vec<([i16; 2], i8)> {
    let (w8, h8) = (f.mi_cols >> 1, f.mi_rows >> 1);
    let mut out = vec![([0i16; 2], NONE); w8 * h8];
    if f.intra {
        return out;
    }
    // the references before this frame in display order (the distance is the same for every block)
    let before: [bool; 8] = std::array::from_fn(|r| r > 0 && crate::av1::get_relative_dist(f.seq, f.order_hints[r], f.h.order_hint) < 0);
    for y8 in 0..h8 {
        for x8 in 0..w8 {
            let m = f.g.mi(2 * y8 + 1, 2 * x8 + 1);
            let o = &mut out[y8 * w8 + x8];
            for list in 0..2 {
                let r = m.ref_frame[list];
                if r > INTRA_FRAME && before[r as usize & 7] {
                    let (mr, mc) = (m.mv[list][0] as i32, m.mv[list][1] as i32);
                    if mr.abs() <= REFMVS_LIMIT && mc.abs() <= REFMVS_LIMIT {
                        *o = (m.mv[list], r);
                    }
                }
            }
        }
    }
    out
}

impl<P: Pixel> Tile<'_, P> {
    fn lower_precision(&self, mv: &mut [i32; 2]) {
        let h = self.f.h;
        if h.allow_high_precision_mv {
            return;
        }
        for i in 0..2 {
            if h.force_integer_mv {
                let a = mv[i].abs();
                let a_int = (a + 3) >> 3;
                mv[i] = if mv[i] > 0 { a_int << 3 } else { -(a_int << 3) };
            } else if mv[i] & 1 != 0 {
                mv[i] += if mv[i] > 0 { -1 } else { 1 };
            }
        }
    }

    fn setup_global_mv(&self, list: usize) -> [i32; 2] {
        let f = self.f;
        let b = &self.b;
        let r = b.ref_frame[list];
        let mut mv = [0i32; 2];
        if r > INTRA_FRAME {
            let typ = f.h.gm_type[r as usize];
            let gm = &f.h.gm_params[r as usize];
            if typ == TRANSLATION {
                mv = [gm[0] >> (WARPEDMODEL_PREC_BITS - 3), gm[1] >> (WARPEDMODEL_PREC_BITS - 3)];
            } else if typ != IDENTITY {
                let x = (b.mi_col * 4 + block_width(b.size) / 2) as i64 - 1;
                let y = (b.mi_row * 4 + block_height(b.size) / 2) as i64 - 1;
                let xc = (gm[2] as i64 - (1 << WARPEDMODEL_PREC_BITS)) * x + gm[3] as i64 * y + gm[0] as i64;
                let yc = gm[4] as i64 * x + (gm[5] as i64 - (1 << WARPEDMODEL_PREC_BITS)) * y + gm[1] as i64;
                if f.h.allow_high_precision_mv {
                    mv = [round2_signed_64(yc, WARPEDMODEL_PREC_BITS - 3) as i32, round2_signed_64(xc, WARPEDMODEL_PREC_BITS - 3) as i32];
                } else {
                    mv = [round2_signed_64(yc, WARPEDMODEL_PREC_BITS - 2) as i32 * 2, round2_signed_64(xc, WARPEDMODEL_PREC_BITS - 2) as i32 * 2];
                }
            }
        }
        self.lower_precision(&mut mv);
        mv
    }

    /// find_mv_stack( isCompound ) (7.10.2).
    pub fn find_mv_stack(&mut self, is_compound: bool) {
        let f = self.f;
        let (bw4, bh4) = (self.b.bw4, self.b.bh4);
        self.s.num_mv_found = 0;
        self.s.new_mv_count = 0;
        self.s.global_mvs[0] = self.setup_global_mv(0);
        if is_compound {
            self.s.global_mvs[1] = self.setup_global_mv(1);
        }
        self.s.found_match = false;
        self.scan_row(-1, is_compound);
        let mut found_above = self.s.found_match;
        self.s.found_match = false;
        self.scan_col(-1, is_compound);
        let mut found_left = self.s.found_match;
        self.s.found_match = false;
        if bw4.max(bh4) <= 16 {
            self.scan_point(-1, bw4 as isize, is_compound);
        }
        if self.s.found_match {
            found_above = true;
        }
        self.s.close_matches = found_above as usize + found_left as usize;
        let num_nearest = self.s.num_mv_found;
        let num_new = self.s.new_mv_count;
        for idx in 0..num_nearest {
            self.s.weight_stack[idx] += REF_CAT_LEVEL;
        }
        self.s.zero_mv_ctx = 0;
        if f.h.use_ref_frame_mvs {
            self.temporal_scan(is_compound);
        }
        self.scan_point(-1, -1, is_compound);
        if self.s.found_match {
            found_above = true;
        }
        self.s.found_match = false;
        self.scan_row(-3, is_compound);
        if self.s.found_match {
            found_above = true;
        }
        self.s.found_match = false;
        self.scan_col(-3, is_compound);
        if self.s.found_match {
            found_left = true;
        }
        self.s.found_match = false;
        if bh4 > 1 {
            self.scan_row(-5, is_compound);
        }
        if self.s.found_match {
            found_above = true;
        }
        self.s.found_match = false;
        if bw4 > 1 {
            self.scan_col(-5, is_compound);
        }
        if self.s.found_match {
            found_left = true;
        }
        self.s.total_matches = found_above as usize + found_left as usize;
        self.sort(0, num_nearest, is_compound);
        self.sort(num_nearest, self.s.num_mv_found, is_compound);
        if self.s.num_mv_found < 2 {
            self.extra_search(is_compound);
        }
        // the context and clamping process (7.10.2.14)
        for idx in 0..self.s.num_mv_found {
            let mut z = 0;
            if idx + 1 < self.s.num_mv_found {
                let (w0, w1) = (self.s.weight_stack[idx], self.s.weight_stack[idx + 1]);
                if w0 >= REF_CAT_LEVEL {
                    if w1 < REF_CAT_LEVEL {
                        z = 1;
                    }
                } else {
                    z = 2;
                }
            }
            self.s.drl_ctx_stack[idx] = z;
        }
        let bw = block_width(self.b.size) as i32;
        let bh = block_height(self.b.size) as i32;
        for list in 0..1 + is_compound as usize {
            for idx in 0..self.s.num_mv_found {
                let mv = self.s.ref_stack_mv[idx][list];
                self.s.ref_stack_mv[idx][list] = [self.clamp_mv_row(mv[0], MV_BORDER + bh * 8), self.clamp_mv_col(mv[1], MV_BORDER + bw * 8)];
            }
        }
        let (close, total) = (self.s.close_matches, self.s.total_matches);
        if close == 0 {
            self.s.new_mv_ctx = total.min(1);
            self.s.ref_mv_ctx = total;
        } else if close == 1 {
            self.s.new_mv_ctx = 3 - num_new.min(1);
            self.s.ref_mv_ctx = 2 + total;
        } else {
            self.s.new_mv_ctx = 5 - num_new.min(1);
            self.s.ref_mv_ctx = 5;
        }
    }

    pub fn clamp_mv_row(&self, mv: i32, border: i32) -> i32 {
        let b = &self.b;
        let to_top = -((b.mi_row as i32 * 4) * 8);
        let to_bottom = ((self.f.mi_rows as i32 - b.bh4 as i32 - b.mi_row as i32) * 4) * 8;
        mv.clamp(to_top - border, (to_bottom + border).max(to_top - border))
    }

    pub fn clamp_mv_col(&self, mv: i32, border: i32) -> i32 {
        let b = &self.b;
        let to_left = -((b.mi_col as i32 * 4) * 8);
        let to_right = ((self.f.mi_cols as i32 - b.bw4 as i32 - b.mi_col as i32) * 4) * 8;
        mv.clamp(to_left - border, (to_right + border).max(to_left - border))
    }

    fn scan_row(&mut self, delta_row: isize, is_compound: bool) {
        let f = self.f;
        let bw4 = self.b.bw4;
        let end4 = bw4.min(f.mi_cols - self.b.mi_col).min(16);
        let mut delta_col = 0isize;
        let use_step16 = bw4 >= 16;
        let mut delta_row = delta_row;
        if delta_row.abs() > 1 {
            delta_row += (self.b.mi_row & 1) as isize;
            delta_col = 1 - (self.b.mi_col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let mv_row = self.b.mi_row as isize + delta_row;
            let mv_col = self.b.mi_col as isize + delta_col + i as isize;
            if !self.is_inside(mv_row, mv_col) {
                break;
            }
            let mut len = bw4.min(NUM_4X4_BLOCKS_WIDE[self.mi(mv_row as usize, mv_col as usize).size as usize] as usize);
            if delta_row.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            let weight = len as i32 * 2;
            self.add_ref_mv_candidate(mv_row as usize, mv_col as usize, is_compound, weight);
            i += len;
        }
    }

    fn scan_col(&mut self, delta_col: isize, is_compound: bool) {
        let f = self.f;
        let bh4 = self.b.bh4;
        let end4 = bh4.min(f.mi_rows - self.b.mi_row).min(16);
        let mut delta_row = 0isize;
        let use_step16 = bh4 >= 16;
        let mut delta_col = delta_col;
        if delta_col.abs() > 1 {
            delta_row = 1 - (self.b.mi_row & 1) as isize;
            delta_col += (self.b.mi_col & 1) as isize;
        }
        let mut i = 0;
        while i < end4 {
            let mv_row = self.b.mi_row as isize + delta_row + i as isize;
            let mv_col = self.b.mi_col as isize + delta_col;
            if !self.is_inside(mv_row, mv_col) {
                break;
            }
            let mut len = bh4.min(NUM_4X4_BLOCKS_HIGH[self.mi(mv_row as usize, mv_col as usize).size as usize] as usize);
            if delta_col.abs() > 1 {
                len = len.max(2);
            }
            if use_step16 {
                len = len.max(4);
            }
            let weight = len as i32 * 2;
            self.add_ref_mv_candidate(mv_row as usize, mv_col as usize, is_compound, weight);
            i += len;
        }
    }

    fn scan_point(&mut self, delta_row: isize, delta_col: isize, is_compound: bool) {
        let mv_row = self.b.mi_row as isize + delta_row;
        let mv_col = self.b.mi_col as isize + delta_col;
        if self.is_inside(mv_row, mv_col) && self.mi(mv_row as usize, mv_col as usize).stamp == self.f.stamp {
            self.add_ref_mv_candidate(mv_row as usize, mv_col as usize, is_compound, 4);
        }
    }

    fn temporal_scan(&mut self, is_compound: bool) {
        let (bw4, bh4) = (self.b.bw4 as isize, self.b.bh4 as isize);
        let step_w4 = if bw4 >= 16 { 4 } else { 2 };
        let step_h4 = if bh4 >= 16 { 4 } else { 2 };
        let mut dr = 0;
        while dr < bh4.min(16) {
            let mut dc = 0;
            while dc < bw4.min(16) {
                self.add_tpl_ref_mv(dr, dc, is_compound);
                dc += step_w4;
            }
            dr += step_h4;
        }
        let allow_extension = (2..16).contains(&bh4) && (2..16).contains(&bw4);
        if allow_extension {
            let pos = [(bh4, -2), (bh4, bw4), (bh4 - 2, bw4)];
            for (dr, dc) in pos {
                let row = (self.b.mi_row & 15) as isize + dr;
                let col = (self.b.mi_col & 15) as isize + dc;
                if (0..16).contains(&row) && (0..16).contains(&col) {
                    self.add_tpl_ref_mv(dr, dc, is_compound);
                }
            }
        }
    }

    fn add_tpl_ref_mv(&mut self, delta_row: isize, delta_col: isize, is_compound: bool) {
        let f = self.f;
        let mv_row = (self.b.mi_row as isize + delta_row) | 1;
        let mv_col = (self.b.mi_col as isize + delta_col) | 1;
        if !self.is_inside(mv_row, mv_col) {
            return;
        }
        let x8 = (mv_col >> 1) as usize;
        let y8 = (mv_row >> 1) as usize;
        let (w8, h8) = (f.mi_cols >> 1, f.mi_rows >> 1);
        if x8 >= w8 || y8 >= h8 || f.mf.is_empty() {
            return;
        }
        let n = w8 * h8;
        let at = |r: i8| f.mf[r as usize * n + y8 * w8 + x8];
        if delta_row == 0 && delta_col == 0 {
            self.s.zero_mv_ctx = 1;
        }
        let gm = self.s.global_mvs;
        if !is_compound {
            let c = at(self.b.ref_frame[0]);
            if c[0] == INVALID_MV {
                return;
            }
            let mut cand = [c[0] as i32, c[1] as i32];
            self.lower_precision(&mut cand);
            if delta_row == 0 && delta_col == 0 {
                self.s.zero_mv_ctx = ((cand[0] - gm[0][0]).abs() >= 16 || (cand[1] - gm[0][1]).abs() >= 16) as usize;
            }
            let found = (0..self.s.num_mv_found).find(|&i| self.s.ref_stack_mv[i][0] == cand);
            if let Some(i) = found {
                self.s.weight_stack[i] += 2;
            } else if self.s.num_mv_found < MAX_MV_STACK {
                let n = self.s.num_mv_found;
                self.s.ref_stack_mv[n][0] = cand;
                self.s.weight_stack[n] = 2;
                self.s.num_mv_found += 1;
            }
        } else {
            let c0 = at(self.b.ref_frame[0]);
            if c0[0] == INVALID_MV {
                return;
            }
            let c1 = at(self.b.ref_frame[1]);
            if c1[0] == INVALID_MV {
                return;
            }
            let mut m0 = [c0[0] as i32, c0[1] as i32];
            let mut m1 = [c1[0] as i32, c1[1] as i32];
            self.lower_precision(&mut m0);
            self.lower_precision(&mut m1);
            if delta_row == 0 && delta_col == 0 {
                self.s.zero_mv_ctx = ((m0[0] - gm[0][0]).abs() >= 16 || (m0[1] - gm[0][1]).abs() >= 16 || (m1[0] - gm[1][0]).abs() >= 16 || (m1[1] - gm[1][1]).abs() >= 16) as usize;
            }
            let found = (0..self.s.num_mv_found).find(|&i| self.s.ref_stack_mv[i][0] == m0 && self.s.ref_stack_mv[i][1] == m1);
            if let Some(i) = found {
                self.s.weight_stack[i] += 2;
            } else if self.s.num_mv_found < MAX_MV_STACK {
                let n = self.s.num_mv_found;
                self.s.ref_stack_mv[n] = [m0, m1];
                self.s.weight_stack[n] = 2;
                self.s.num_mv_found += 1;
            }
        }
    }

    fn add_ref_mv_candidate(&mut self, mv_row: usize, mv_col: usize, is_compound: bool, weight: i32) {
        let m = *self.mi(mv_row, mv_col);
        if !m.is_inter {
            return;
        }
        let b_ref = self.b.ref_frame;
        if !is_compound {
            for cand_list in 0..2 {
                if m.ref_frame[cand_list] == b_ref[0] {
                    self.search_stack(&m, cand_list, weight);
                }
            }
        } else if m.ref_frame[0] == b_ref[0] && m.ref_frame[1] == b_ref[1] {
            self.compound_search_stack(&m, weight);
        }
    }

    fn search_stack(&mut self, m: &Mi, cand_list: usize, weight: i32) {
        let f = self.f;
        let cand_mode = m.y_mode;
        let cand_size = m.size as usize;
        let large = block_width(cand_size).min(block_height(cand_size)) >= 8;
        let mut cand = if (cand_mode == GLOBALMV || cand_mode == GLOBAL_GLOBALMV) && f.h.gm_type[self.b.ref_frame[0].max(0) as usize] > TRANSLATION && large {
            self.s.global_mvs[0]
        } else {
            [m.mv[cand_list][0] as i32, m.mv[cand_list][1] as i32]
        };
        self.lower_precision(&mut cand);
        if has_newmv(cand_mode) {
            self.s.new_mv_count += 1;
        }
        self.s.found_match = true;
        let found = (0..self.s.num_mv_found).find(|&i| self.s.ref_stack_mv[i][0] == cand);
        if let Some(i) = found {
            self.s.weight_stack[i] += weight;
        } else if self.s.num_mv_found < MAX_MV_STACK {
            let n = self.s.num_mv_found;
            self.s.ref_stack_mv[n][0] = cand;
            self.s.weight_stack[n] = weight;
            self.s.num_mv_found += 1;
        }
    }

    fn compound_search_stack(&mut self, m: &Mi, weight: i32) {
        let f = self.f;
        let mut cands = [[m.mv[0][0] as i32, m.mv[0][1] as i32], [m.mv[1][0] as i32, m.mv[1][1] as i32]];
        let cand_mode = m.y_mode;
        if cand_mode == GLOBAL_GLOBALMV {
            for list in 0..2 {
                if f.h.gm_type[self.b.ref_frame[list].max(0) as usize] > TRANSLATION {
                    cands[list] = self.s.global_mvs[list];
                }
            }
        }
        for c in cands.iter_mut() {
            self.lower_precision(c);
        }
        self.s.found_match = true;
        let found = (0..self.s.num_mv_found).find(|&i| self.s.ref_stack_mv[i][0] == cands[0] && self.s.ref_stack_mv[i][1] == cands[1]);
        if let Some(i) = found {
            self.s.weight_stack[i] += weight;
        } else if self.s.num_mv_found < MAX_MV_STACK {
            let n = self.s.num_mv_found;
            self.s.ref_stack_mv[n] = cands;
            self.s.weight_stack[n] = weight;
            self.s.num_mv_found += 1;
        }
        if has_newmv(cand_mode) {
            self.s.new_mv_count += 1;
        }
    }

    fn sort(&mut self, start: usize, end: usize, is_compound: bool) {
        let mut end = end;
        while end > start {
            let mut new_end = start;
            for idx in start + 1..end {
                if self.s.weight_stack[idx - 1] < self.s.weight_stack[idx] {
                    self.s.weight_stack.swap(idx - 1, idx);
                    for list in 0..1 + is_compound as usize {
                        let t = self.s.ref_stack_mv[idx - 1][list];
                        self.s.ref_stack_mv[idx - 1][list] = self.s.ref_stack_mv[idx][list];
                        self.s.ref_stack_mv[idx][list] = t;
                    }
                    new_end = idx;
                }
            }
            end = new_end;
        }
    }

    fn extra_search(&mut self, is_compound: bool) {
        let f = self.f;
        self.s.ref_id_count = [0; 2];
        self.s.ref_diff_count = [0; 2];
        let mut w4 = 16.min(self.b.bw4);
        let mut h4 = 16.min(self.b.bh4);
        w4 = w4.min(f.mi_cols - self.b.mi_col);
        h4 = h4.min(f.mi_rows - self.b.mi_row);
        let num4x4 = w4.min(h4);
        for pass in 0..2 {
            let mut idx = 0;
            while idx < num4x4 && self.s.num_mv_found < 2 {
                let (mv_row, mv_col) = if pass == 0 {
                    (self.b.mi_row as isize - 1, (self.b.mi_col + idx) as isize)
                } else {
                    ((self.b.mi_row + idx) as isize, self.b.mi_col as isize - 1)
                };
                if !self.is_inside(mv_row, mv_col) {
                    break;
                }
                self.add_extra_mv_candidate(mv_row as usize, mv_col as usize, is_compound);
                let sz = self.mi(mv_row as usize, mv_col as usize).size as usize;
                idx += if pass == 0 { NUM_4X4_BLOCKS_WIDE[sz] } else { NUM_4X4_BLOCKS_HIGH[sz] } as usize;
            }
        }
        if is_compound {
            let mut combined = [[[0i32; 2]; 2]; 2];
            for list in 0..2 {
                let mut comp_count = 0;
                for idx in 0..self.s.ref_id_count[list] {
                    combined[comp_count][list] = self.s.ref_id_mvs[list][idx];
                    comp_count += 1;
                }
                let mut idx = 0;
                while idx < self.s.ref_diff_count[list] && comp_count < 2 {
                    combined[comp_count][list] = self.s.ref_diff_mvs[list][idx];
                    comp_count += 1;
                    idx += 1;
                }
                while comp_count < 2 {
                    combined[comp_count][list] = self.s.global_mvs[list];
                    comp_count += 1;
                }
            }
            let n = self.s.num_mv_found;
            if n == 1 {
                if combined[0][0] == self.s.ref_stack_mv[0][0] && combined[0][1] == self.s.ref_stack_mv[0][1] {
                    self.s.ref_stack_mv[n] = combined[1];
                } else {
                    self.s.ref_stack_mv[n] = combined[0];
                }
                self.s.weight_stack[n] = 2;
                self.s.num_mv_found += 1;
            } else {
                for idx in 0..2 {
                    let n = self.s.num_mv_found;
                    self.s.ref_stack_mv[n] = combined[idx];
                    self.s.weight_stack[n] = 2;
                    self.s.num_mv_found += 1;
                }
            }
        } else {
            for idx in self.s.num_mv_found..2 {
                self.s.ref_stack_mv[idx][0] = self.s.global_mvs[0];
            }
        }
    }

    fn add_extra_mv_candidate(&mut self, mv_row: usize, mv_col: usize, is_compound: bool) {
        let f = self.f;
        let m = *self.mi(mv_row, mv_col);
        let bref = self.b.ref_frame;
        if is_compound {
            for cand_list in 0..2 {
                let cand_ref = m.ref_frame[cand_list];
                if cand_ref > INTRA_FRAME {
                    for list in 0..2 {
                        let mut cand = [m.mv[cand_list][0] as i32, m.mv[cand_list][1] as i32];
                        if cand_ref == bref[list] && self.s.ref_id_count[list] < 2 {
                            let c = self.s.ref_id_count[list];
                            self.s.ref_id_mvs[list][c] = cand;
                            self.s.ref_id_count[list] += 1;
                        } else if self.s.ref_diff_count[list] < 2 {
                            if f.sign_bias[cand_ref as usize] != f.sign_bias[bref[list].max(0) as usize] {
                                cand = [-cand[0], -cand[1]];
                            }
                            let c = self.s.ref_diff_count[list];
                            self.s.ref_diff_mvs[list][c] = cand;
                            self.s.ref_diff_count[list] += 1;
                        }
                    }
                }
            }
        } else {
            for cand_list in 0..2 {
                let cand_ref = m.ref_frame[cand_list];
                if cand_ref > INTRA_FRAME {
                    let mut cand = [m.mv[cand_list][0] as i32, m.mv[cand_list][1] as i32];
                    if f.sign_bias[cand_ref as usize] != f.sign_bias[bref[0].max(0) as usize] {
                        cand = [-cand[0], -cand[1]];
                    }
                    let n = self.s.num_mv_found;
                    let found = (0..n).any(|i| self.s.ref_stack_mv[i][0] == cand);
                    if !found && n < MAX_MV_STACK {
                        self.s.ref_stack_mv[n][0] = cand;
                        self.s.weight_stack[n] = 2;
                        self.s.num_mv_found += 1;
                    }
                }
            }
        }
    }

    /// has_overlappable_candidates( ) (7.10.3).
    pub fn has_overlappable_candidates(&self) -> bool {
        let f = self.f;
        let b = &self.b;
        if b.avail_u {
            let mut x4 = b.mi_col;
            while x4 < f.mi_cols.min(b.mi_col + b.bw4) {
                let c = (x4 | 1).min(f.mi_cols - 1);
                if self.mi(b.mi_row - 1, c).ref_frame[0] > INTRA_FRAME {
                    return true;
                }
                x4 += 2;
            }
        }
        if b.avail_l {
            let mut y4 = b.mi_row;
            while y4 < f.mi_rows.min(b.mi_row + b.bh4) {
                let r = (y4 | 1).min(f.mi_rows - 1);
                if self.mi(r, b.mi_col - 1).ref_frame[0] > INTRA_FRAME {
                    return true;
                }
                y4 += 2;
            }
        }
        false
    }

    /// find_warp_samples( ) (7.10.4).
    pub fn find_warp_samples(&mut self) {
        let f = self.f;
        self.s.num_samples = 0;
        self.s.num_samples_scanned = 0;
        let (mi_row, mi_col) = (self.b.mi_row, self.b.mi_col);
        let (w4, h4) = (self.b.bw4, self.b.bh4);
        let mut do_top_left = true;
        let mut do_top_right = true;
        if self.b.avail_u {
            let src_w = NUM_4X4_BLOCKS_WIDE[self.mi(mi_row - 1, mi_col).size as usize] as usize;
            if w4 <= src_w {
                let col_offset = -((mi_col & (src_w - 1)) as isize);
                if col_offset < 0 {
                    do_top_left = false;
                }
                if col_offset + src_w as isize > w4 as isize {
                    do_top_right = false;
                }
                self.add_sample(-1, 0);
            } else {
                let mut i = 0;
                while i < w4.min(f.mi_cols - mi_col) {
                    let src_w = NUM_4X4_BLOCKS_WIDE[self.mi(mi_row - 1, mi_col + i).size as usize] as usize;
                    let step = w4.min(src_w);
                    self.add_sample(-1, i as isize);
                    i += step.max(1);
                }
            }
        }
        if self.b.avail_l {
            let src_h = NUM_4X4_BLOCKS_HIGH[self.mi(mi_row, mi_col - 1).size as usize] as usize;
            if h4 <= src_h {
                let row_offset = -((mi_row & (src_h - 1)) as isize);
                if row_offset < 0 {
                    do_top_left = false;
                }
                self.add_sample(0, -1);
            } else {
                let mut i = 0;
                while i < h4.min(f.mi_rows - mi_row) {
                    let src_h = NUM_4X4_BLOCKS_HIGH[self.mi(mi_row + i, mi_col - 1).size as usize] as usize;
                    let step = h4.min(src_h);
                    self.add_sample(i as isize, -1);
                    i += step.max(1);
                }
            }
        }
        if do_top_left {
            self.add_sample(-1, -1);
        }
        if do_top_right && w4.max(h4) <= 16 {
            self.add_sample(-1, w4 as isize);
        }
        if self.s.num_samples == 0 && self.s.num_samples_scanned > 0 {
            self.s.num_samples = 1;
        }
    }

    fn add_sample(&mut self, delta_row: isize, delta_col: isize) {
        if self.s.num_samples_scanned >= 8 {
            return;
        }
        let mv_row = self.b.mi_row as isize + delta_row;
        let mv_col = self.b.mi_col as isize + delta_col;
        if !self.is_inside(mv_row, mv_col) {
            return;
        }
        let m = *self.mi(mv_row as usize, mv_col as usize);
        if m.stamp != self.f.stamp {
            return;
        }
        if m.ref_frame[0] != self.b.ref_frame[0] || m.ref_frame[1] != NONE {
            return;
        }
        let cand_sz = m.size as usize;
        let cw4 = NUM_4X4_BLOCKS_WIDE[cand_sz] as isize;
        let ch4 = NUM_4X4_BLOCKS_HIGH[cand_sz] as isize;
        let cand_row = mv_row & !(ch4 - 1);
        let cand_col = mv_col & !(cw4 - 1);
        let mid_y = (cand_row * 4 + ch4 * 2 - 1) as i32;
        let mid_x = (cand_col * 4 + cw4 * 2 - 1) as i32;
        let s = self.b.size;
        let threshold = (block_width(s).max(block_height(s)) as i32).clamp(16, 112);
        let cm = self.mi(cand_row.max(0) as usize, cand_col.max(0) as usize).mv[0];
        let (cmr, cmc) = (cm[0] as i32, cm[1] as i32);
        let diff_row = (cmr - self.b.mv[0][0]).abs();
        let diff_col = (cmc - self.b.mv[0][1]).abs();
        let valid = diff_row + diff_col <= threshold;
        let cand = [mid_y * 8, mid_x * 8, mid_y * 8 + cmr, mid_x * 8 + cmc];
        self.s.num_samples_scanned += 1;
        if !valid && self.s.num_samples_scanned > 1 {
            return;
        }
        let n = self.s.num_samples;
        self.s.cand_list[n.min(7)] = cand;
        if valid {
            self.s.num_samples += 1;
        }
    }
}

fn has_newmv(mode: u8) -> bool {
    matches!(mode, NEWMV | NEW_NEWMV | NEAR_NEWMV | NEW_NEARMV | NEAREST_NEWMV | NEW_NEARESTMV)
}
