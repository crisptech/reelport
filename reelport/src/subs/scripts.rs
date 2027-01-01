//! What typeport's left-to-right shaper does not do for subtitle text, done simply: right-to-left order (a small
//! part of the Unicode bidi algorithm, UAX #9: the paragraph's direction from its first strong letter, runs
//! reversed by level), Arabic letters joined (each takes its isolated, final, initial or medial form from Arabic
//! Presentation Forms-B, which common fonts carry; lam-alef ligatures), and combining marks recognised so layout
//! can set them over their letter.

/// Hebrew, Arabic, Syriac, Thaana, NKo and their presentation forms: written right to left.
pub fn is_rtl(cp: u32) -> bool {
    matches!(cp, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF)
        && !is_mark(cp)
        && !(0x0660..=0x0669).contains(&cp) // Arabic-Indic digits run left to right
}

/// A letter of a left-to-right script (Latin, Greek, Cyrillic, CJK and the rest): anything alphabetic that is not
/// right to left.
pub fn is_ltr(cp: u32) -> bool {
    char::from_u32(cp).is_some_and(|c| c.is_alphabetic()) && !is_rtl(cp) && !is_mark(cp)
}

/// A combining mark drawn over or under the letter before it (accents, Hebrew points, Arabic vowel signs).
/// Indic and Thai vowel signs are left to the font's own advances.
pub fn is_mark(cp: u32) -> bool {
    matches!(cp, 0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5
        | 0x05C7 | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8
        | 0x06EA..=0x06ED | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// Whether text written in this order reads right to left as a paragraph: its first strong letter is RTL.
pub fn paragraph_rtl(text: &str) -> bool {
    text.chars().map(|c| c as u32).find(|&c| is_rtl(c) || is_ltr(c)).is_some_and(is_rtl)
}

/// Arabic letters U+0621-U+064A: (the first of its forms in U+FE80-FEFC, how many forms: 1 isolated only,
/// 2 isolated and final (joins only to the letter before it), 4 isolated, final, initial, medial).
fn arabic(cp: u32) -> Option<(u32, u8)> {
    const T: [(u32, u8); 42] = [
        (0xFE80, 1), (0xFE81, 2), (0xFE83, 2), (0xFE85, 2), (0xFE87, 2), (0xFE89, 4), (0xFE8D, 2), (0xFE8F, 4),
        (0xFE93, 2), (0xFE95, 4), (0xFE99, 4), (0xFE9D, 4), (0xFEA1, 4), (0xFEA5, 4), (0xFEA9, 2), (0xFEAB, 2),
        (0xFEAD, 2), (0xFEAF, 2), (0xFEB1, 4), (0xFEB5, 4), (0xFEB9, 4), (0xFEBD, 4), (0xFEC1, 4), (0xFEC5, 4),
        (0xFEC9, 4), (0xFECD, 4), (0, 0), (0, 0), (0, 0), (0, 0), (0, 0), (0, 0), // U+063B-0640: none here
        (0xFED1, 4), (0xFED5, 4), (0xFED9, 4), (0xFEDD, 4), (0xFEE1, 4), (0xFEE5, 4), (0xFEE9, 4), (0xFEED, 2),
        (0xFEEF, 2), (0xFEF1, 4),
    ];
    match cp {
        0x0621..=0x063A | 0x0641..=0x064A => Some(T[(cp - 0x0621) as usize]),
        _ => None,
    }
}

/// Arabic text (logical order) with each letter in its joined form, and lam + alef as one ligature. Other
/// characters pass through; marks are transparent to joining. Tatweel (U+0640) joins on both sides.
pub fn arabic_forms(cps: &[u32]) -> Vec<u32> {
    let dual = |c: u32| c == 0x0640 || arabic(c).is_some_and(|(_, n)| n == 4);
    let joins = |c: u32| c == 0x0640 || arabic(c).is_some_and(|(_, n)| n >= 2);
    let neighbour = |i: usize, step: isize| {
        let mut j = i as isize + step;
        while j >= 0 && (j as usize) < cps.len() && is_mark(cps[j as usize]) {
            j += step;
        }
        (j >= 0 && (j as usize) < cps.len()).then(|| cps[j as usize])
    };
    let mut out = Vec::with_capacity(cps.len());
    let mut i = 0;
    while i < cps.len() {
        let c = cps[i];
        let from_before = joins(c) && neighbour(i, -1).is_some_and(dual);
        // lam followed by an alef: one ligature, isolated or final
        if c == 0x0644 {
            if let Some(next) = neighbour(i, 1) {
                let lig = match next { 0x0622 => Some(0xFEF5), 0x0623 => Some(0xFEF7), 0x0625 => Some(0xFEF9), 0x0627 => Some(0xFEFB), _ => None };
                if let Some(l) = lig {
                    out.push(l + from_before as u32);
                    // marks between lam and alef stay; skip to past the alef
                    let mut j = i + 1;
                    while cps[j] != next {
                        out.push(cps[j]);
                        j += 1;
                    }
                    i = j + 1;
                    continue;
                }
            }
        }
        let Some((first, n)) = arabic(c) else {
            out.push(c);
            i += 1;
            continue;
        };
        let to_after = n == 4 && neighbour(i, 1).is_some_and(joins);
        let form = match (from_before && n >= 2, to_after) {
            (false, false) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (true, true) => 3,
        };
        out.push(first + form);
        i += 1;
    }
    out
}

/// The visual order of a line's pieces, from each piece's direction (Some(true) RTL, Some(false) LTR, None
/// neutral: spaces, punctuation, digits). Neutrals between two pieces of one direction take it, others the
/// paragraph's; then runs are reversed level by level (UAX #9 rule L2).
pub fn visual_order(dirs: &[Option<bool>], rtl_paragraph: bool) -> Vec<usize> {
    let n = dirs.len();
    let mut resolved: Vec<bool> = vec![rtl_paragraph; n];
    for i in 0..n {
        resolved[i] = match dirs[i] {
            Some(d) => d,
            None => {
                let before = dirs[..i].iter().rev().find_map(|d| *d);
                let after = dirs[i + 1..].iter().find_map(|d| *d);
                match (before, after) {
                    (Some(a), Some(b)) if a == b => a,
                    _ => rtl_paragraph,
                }
            }
        };
    }
    // levels: LTR paragraph: LTR 0, RTL 1; RTL paragraph: RTL 1, LTR 2
    let levels: Vec<u8> = resolved.iter().map(|&r| match (rtl_paragraph, r) {
        (false, false) => 0,
        (false, true) | (true, true) => 1,
        (true, false) => 2,
    }).collect();
    let mut order: Vec<usize> = (0..n).collect();
    let top = levels.iter().copied().max().unwrap_or(0);
    for level in (1..=top).rev() {
        let mut i = 0;
        while i < n {
            if levels[order[i]] >= level {
                let mut j = i;
                while j < n && levels[order[j]] >= level {
                    j += 1;
                }
                order[i..j].reverse();
                i = j;
            } else {
                i += 1;
            }
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cps(s: &str) -> Vec<u32> {
        s.chars().map(|c| c as u32).collect()
    }

    #[test]
    fn arabic_letters_join() {
        // مرحبا: meem initial, reh final, hah initial, beh medial, alef final
        assert_eq!(arabic_forms(&cps("مرحبا")), vec![0xFEE3, 0xFEAE, 0xFEA3, 0xFE92, 0xFE8E]);
        // a lone letter is isolated; lam + alef is one ligature
        assert_eq!(arabic_forms(&cps("ب")), vec![0xFE8F]);
        assert_eq!(arabic_forms(&cps("لا")), vec![0xFEFB]);
        assert_eq!(arabic_forms(&cps("بلا")), vec![0xFE91, 0xFEFC]);
        // a vowel mark between two letters does not break the joining
        assert_eq!(arabic_forms(&cps("بَب")), vec![0xFE91, 0x064E, 0xFE90]);
        assert_eq!(arabic_forms(&cps("abc")), cps("abc"));
    }

    #[test]
    fn lines_reorder_by_direction() {
        let (r, l, n) = (Some(true), Some(false), None);
        // Hebrew paragraph with English inside: "A, B" RTL words around an LTR one
        assert_eq!(visual_order(&[r, n, l, n, r], true), vec![4, 3, 2, 1, 0]);
        // LTR paragraph with two Hebrew words: they swap, the rest stays
        assert_eq!(visual_order(&[l, n, r, n, r], false), vec![0, 1, 4, 3, 2]);
        // an RTL paragraph keeps an English pair in its own order
        assert_eq!(visual_order(&[r, n, l, n, l], true), vec![2, 3, 4, 1, 0]);
        assert!(paragraph_rtl("123 مرحبا") && !paragraph_rtl("Hi مرحبا") && !paragraph_rtl("123"));
        assert!(is_mark(0x0301) && !is_rtl(0x064E) && is_rtl(0x05D0) && !is_rtl(0x0661));
    }
}
