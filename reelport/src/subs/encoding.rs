//! Working out a subtitle file's text encoding and decoding it.
//!
//! Order: a byte order mark (UTF-8, UTF-16 LE/BE); UTF-16 without a mark (one byte of every pair
//! is mostly zero); strict UTF-8; then a legacy Windows code page: the one asked for, or a guess.
//! The guess decodes with each common page and scores the result: letters of one script count
//! for, letters the page's own languages use count again, and what wrong pages produce counts
//! against (symbols and controls, mixed scripts, runs of accented letters, capitals inside words,
//! caseless Cyrillic or Greek, half-width katakana). Pages are decoded by Windows
//! (MultiByteToWideChar), which has every page's table, or by `pages` elsewhere; bytes a page does not define rule it out.

#[cfg(not(windows))]
pub use super::pages::decode as decode_page;

windows_api! {
    #[link(name = "kernel32")]
    extern "system" {
        #[cfg_attr(not(windows), allow(dead_code))]
        fn MultiByteToWideChar(cp: u32, flags: u32, src: *const u8, n: i32, dst: *mut u16, cap: i32) -> i32;
    }
}

#[cfg(windows)]
const MB_ERR_INVALID_CHARS: u32 = 8;
/// Pages tried when guessing; on equal scores the earlier one wins (the more common, and 1257
/// before 1250 because Central European text nearly always has a letter 1257 lacks; the double-
/// byte pages before 874, whose letters any pair of high bytes can spell).
const GUESS: &[u32] = &[1252, 1251, 1257, 1250, 1253, 1254, 1255, 1256, 1258, 20866, 932, 949, 936, 950, 874];

/// Decodes with a Windows code page; None when the bytes are not valid in it.
#[cfg(windows)]
pub fn decode_page(bytes: &[u8], cp: u32) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let n = i32::try_from(bytes.len()).ok()?;
    // SAFETY: the pointers and lengths describe `bytes` and `out`, which live across the calls.
    unsafe {
        let need = MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes.as_ptr(), n, std::ptr::null_mut(), 0);
        if need <= 0 {
            return None;
        }
        let mut out = vec![0u16; need as usize];
        let got = MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes.as_ptr(), n, out.as_mut_ptr(), need);
        (got > 0).then(|| String::from_utf16_lossy(&out[..got as usize]))
    }
}

fn utf16(bytes: &[u8], little: bool) -> String {
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter()
        .map(|p| if little { u16::from_le_bytes([p[0], p[1]]) } else { u16::from_be_bytes([p[0], p[1]]) })
        .collect();
    String::from_utf16_lossy(&units)
}

/// UTF-16 without a byte order mark: which byte of each pair is mostly zero (text in Latin,
/// Greek, Cyrillic... has its high byte 0 or small; CJK text has few zero bytes at all, and is
/// then left to the other tests).
fn bomless_utf16(bytes: &[u8]) -> Option<bool> {
    let pairs = bytes.len() / 2;
    if pairs < 8 {
        return None;
    }
    let (mut even, mut odd) = (0usize, 0usize);
    for p in bytes.as_chunks::<2>().0 {
        even += (p[0] == 0) as usize;
        odd += (p[1] == 0) as usize;
    }
    if odd * 10 > pairs * 3 && even * 20 < pairs {
        Some(true) // little-endian: the high bytes (odd positions) are zero
    } else if even * 10 > pairs * 3 && odd * 20 < pairs {
        Some(false)
    } else {
        None
    }
}

const LATIN: u8 = 1;
const GREEK: u8 = 2;
const CYRILLIC: u8 = 3;
const HEBREW: u8 = 4;
const ARABIC: u8 = 5;
const THAI: u8 = 6;
const CJK: u8 = 7; // Han and kana: Japanese mixes them
const HANGUL: u8 = 8;

/// Which script a non-ASCII letter belongs to (0: a letter of none of these; None: not a letter).
/// Hebrew, Arabic and Thai count their vowel points and tone marks as letters too.
fn script(c: char) -> Option<u8> {
    match c as u32 {
        0x05B0..=0x05C7 | 0x05D0..=0x05EA => return Some(HEBREW),
        0x0610..=0x061A | 0x0620..=0x065F | 0x066E..=0x06D3 => return Some(ARABIC),
        0x0E01..=0x0E3A | 0x0E40..=0x0E4E => return Some(THAI),
        _ => {}
    }
    if !c.is_alphabetic() {
        return None;
    }
    Some(match c as u32 {
        0x00C0..=0x024F | 0x1E00..=0x1EFF => LATIN,
        0x0370..=0x03FF => GREEK,
        0x0400..=0x04FF => CYRILLIC,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF => CJK,
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => HANGUL,
        _ => 0,
    })
}

/// A Thai vowel sign or tone mark, which only follows a consonant (or another such mark).
fn thai_mark(c: char) -> bool {
    matches!(c as u32, 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E)
}

/// The accented letters of each language written in the Latin code pages. A text is judged by the one language that
/// has most of its letters, not by the page as a whole: with the page's letters taken together, Turkish ğ, ş and ı read
/// as đ, ţ and ý of page 1250 were all "its own", though no language has đ and ţ.
const LANGUAGES: &[(u32, &str)] = &[
    (1252, "àâæçéèêëîïôœùûüÿ"),    // French
    (1252, "äöüßé"),               // German
    (1252, "áéíñóúü"),             // Spanish
    (1252, "àáâãçéêíóôõúü"),       // Portuguese
    (1252, "àèéìíòóùú"),           // Italian
    (1252, "àçèéíïòóúü"),          // Catalan
    (1252, "åäöæøéèêóòôü"),        // Swedish, Danish, Norwegian, Finnish
    (1252, "ëïéèöüáóíê"),          // Dutch
    (1252, "áðéíóúýþæöø"),         // Icelandic, Faroese (see language)
    (1250, "áčďéěíňóřšťúůýž"),     // Czech
    (1250, "áäčďéíĺľňóôŕšťúýž"),   // Slovak
    (1250, "ąćęłńóśźż"),           // Polish
    (1250, "áéíóöőúüű"),           // Hungarian
    (1250, "čćđšž"),               // Croatian, Bosnian, Serbian, Slovene
    (1250, "ăâîşţ"),               // Romanian
    (1254, "çğıöşüâîûİ"),          // Turkish
    (1257, "ąčęėįšųūž"),           // Lithuanian
    (1257, "āčēģīķļņōŗšūž"),       // Latvian
    (1257, "äõöüšž"),              // Estonian
    (1258, "àáâãèéêìíòóôõùúýăđơư"), // Vietnamese
];

/// Whether a letter is one the page's own languages use, for the pages of one script (their script; 932 and the like:
/// ideographs and kana; 949: Hangul).
fn home(cp: u32, c: char) -> bool {
    match cp {
        1251 | 20866 => script(c) == Some(CYRILLIC),
        1253 => script(c) == Some(GREEK),
        1255 => script(c) == Some(HEBREW),
        1256 => script(c) == Some(ARABIC),
        874 => script(c) == Some(THAI),
        932 | 936 | 950 => script(c) == Some(CJK),
        949 => matches!(c as u32, 0xAC00..=0xD7AF), // syllables; lone jamo are rare
        _ => false,
    }
}

/// How many of the accented letters of `text` belong to the one language of page `cp` that has most of them.
fn language(cp: u32, text: &str) -> i64 {
    let letters: Vec<(char, char)> = text.chars().filter(|&c| !c.is_ascii() && script(c).is_some_and(|s| s > 0))
        .map(|c| (c, c.to_lowercase().next().unwrap_or(c))).collect();
    // Icelandic and Faroese have two different vowels with an acute at least: ð, þ and æ with one (or none) are
    // Lithuanian š, ž and ę, Croatian đ and ć, or Turkish ğ and ş read with page 1252
    let icelandic = "áéíóú".chars().filter(|v| letters.iter().any(|(_, l)| l == v)).count() > 1;
    LANGUAGES.iter().filter(|(page, own)| *page == cp && (icelandic || !own.contains('þ')))
        .map(|(_, own)| letters.iter().filter(|(c, l)| own.contains(*c) || own.contains(*l)).count() as i64)
        .max().unwrap_or(0)
}

/// How plausible `text` is as a decoding with page `cp` (higher is better).
fn score(text: &str, cp: u32) -> i64 {
    let mut counts = [0i64; 9];
    let (mut other, mut bonus, mut upper) = (0i64, language(cp, text), [0i64; 9]);
    for c in text.chars().filter(|c| !c.is_ascii()) {
        // weighed by the bytes each character took, so double-byte pages compete fairly
        let w = if c as u32 >= 0x1100 && !matches!(c as u32, 0x1E00..=0x1EFF | 0x2000..=0x206F | 0x20AC) { 2 } else { 1 };
        match script(c) {
            Some(s) if s > 0 => {
                counts[s as usize] += w;
                upper[s as usize] += c.is_uppercase() as i64;
                // kana count twice: Japanese is full of them, and Chinese or Korean read with page 932 gives none
                bonus += w * (home(cp, c) as i64 + (cp == 932 && matches!(c as u32, 0x3040..=0x30FF)) as i64);
            }
            // punctuation every page has a use for (quotes, dashes, «», ¿¡, €£°) is neutral, and so are the marks for
            // the writing direction that Hebrew and Arabic lines carry
            _ if matches!(c as u32, 0x200C..=0x203A | 0x00A1..=0x00BF | 0x20AC | 0x3000..=0x303F | 0xFF01..=0xFF20)
                && !matches!(c as u32, 0x00A6 | 0x00A8 | 0x00AA | 0x00AF | 0x00B2..=0x00B4 | 0x00B8..=0x00BA | 0x00BC..=0x00BE) => {}
            _ => other += w, // symbols, controls, private use, half-width katakana
        }
    }
    let (main_script, main) = counts.iter().enumerate().max_by_key(|x| x.1).map_or((0, 0), |(i, &n)| (i as u8, n));
    let rest: i64 = counts.iter().sum::<i64>() - main;
    // Words of three or more accented Latin letters in a row are what Cyrillic, Greek and other
    // scripts look like when read with a Western page ("Ïðèâåò"); real Latin text has plain
    // letters between its accents.
    let odd_latin: i64 = text.split(|c: char| !c.is_alphabetic())
        .filter(|w| w.chars().count() >= 3 && w.chars().all(|c| script(c) == Some(LATIN)))
        .map(|w| w.chars().count() as i64)
        .sum();
    // A letter of another script inside a word of ASCII letters ("Cafй": Western text read as
    // Cyrillic) is what a wrong page gives.
    let mixed: i64 = text.split(|c: char| !c.is_alphabetic())
        .filter(|w| w.bytes().any(|b| b.is_ascii_alphabetic()))
        .map(|w| w.chars().filter(|&c| !c.is_ascii() && script(c) != Some(LATIN)).map(|c| if c as u32 >= 0x1100 { 2 } else { 1 }).sum::<i64>())
        .sum();
    // Thai marks that follow no consonant, and leading vowels with no consonant after them.
    let chars: Vec<char> = text.chars().collect();
    let thai_order = (0..chars.len()).filter(|&i| {
        let c = chars[i];
        (thai_mark(c) && (i == 0 || !(matches!(chars[i - 1] as u32, 0x0E01..=0x0E2E) || thai_mark(chars[i - 1]))))
            || (matches!(c as u32, 0x0E40..=0x0E44) && !chars.get(i + 1).is_some_and(|&n| matches!(n as u32, 0x0E01..=0x0E2E)))
    }).count() as i64;
    // A capital right after a small letter inside a word ("КблзмЭсб": Greek read as Cyrillic)
    // is rare in real text in any script.
    let mut odd_case = 0i64;
    let mut prev: Option<char> = None;
    for c in text.chars() {
        if let Some(p) = prev {
            if !(c.is_ascii() && p.is_ascii()) && p.is_lowercase() && c.is_uppercase() {
                odd_case += 1;
            }
        }
        prev = Some(c);
    }
    // Cyrillic or Greek nearly all in one case is what caseless Hebrew or Arabic gives when read with those pages
    // (small letters in 1251, capitals in KOI8-R); real subtitles start their lines with capitals.
    let capitals = upper[main_script as usize];
    let one_case = (matches!(main_script, CYRILLIC | GREEK) && main >= 4
                    && (capitals * 100 < main || capitals * 10 > main * 9)) as i64;
    main + bonus - 2 * rest - 3 * other - 2 * odd_latin - 3 * odd_case - one_case * bonus - 3 * mixed - 3 * thai_order
}

/// The text and the code page it was decoded from (65001 UTF-8, 1200 UTF-16 LE, 1201 UTF-16 BE).
pub fn decode(bytes: &[u8], hint: Option<u32>) -> Option<(String, u32)> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Some((String::from_utf8_lossy(rest).into_owned(), 65001));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return Some((utf16(rest, true), 1200));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return Some((utf16(rest, false), 1201));
    }
    if let Some(little) = bomless_utf16(bytes) {
        return Some((utf16(bytes, little), if little { 1200 } else { 1201 }));
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Some((s.to_owned(), 65001));
    }
    if let Some(cp) = hint {
        return decode_page(bytes, cp).map(|s| (s, cp));
    }
    // Score only the lines with non-ASCII bytes: the rest decodes the same in every page.
    let sample: Vec<u8> = bytes.split(|&b| b == b'\n').filter(|l| !l.is_ascii()).take(400)
        .flat_map(|l| l.iter().copied().chain(*b"\n")).collect();
    // reversed, because max_by_key keeps the last of equal scores: ties go to the earlier page
    let best = GUESS.iter().rev()
        .filter_map(|&cp| decode_page(&sample, cp).map(|s| (score(&s, cp), cp)))
        .max_by_key(|x| x.0)?.1;
    decode_page(bytes, best).map(|s| (s, best))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    windows_api! {
        #[link(name = "kernel32")]
        extern "system" {
            fn WideCharToMultiByte(cp: u32, flags: u32, src: *const u16, n: i32, dst: *mut u8, cap: i32,
                                   default: *const u8, used: *mut i32) -> i32;
        }
    }

    #[cfg(not(windows))]
    fn encode(text: &str, cp: u32) -> Vec<u8> {
        super::super::pages::encode(text, cp).unwrap_or_else(|| panic!("{text} has characters code page {cp} lacks"))
    }

    /// `text` in code page `cp`, for the tests (panics if a character has no byte there).
    #[cfg(windows)]
    fn encode(text: &str, cp: u32) -> Vec<u8> {
        let w: Vec<u16> = text.encode_utf16().collect();
        let mut used = 0i32;
        // 20866 (KOI8-R) refuses the used-default flag pointer; every character there is checked
        // by the round trip in the test instead.
        let used_ptr: *mut i32 = if cp == 20866 { std::ptr::null_mut() } else { &mut used };
        // SAFETY: the pointers and lengths describe `w`, `out` and `used`.
        unsafe {
            let need = WideCharToMultiByte(cp, 0, w.as_ptr(), w.len() as i32, std::ptr::null_mut(), 0,
                                           std::ptr::null(), std::ptr::null_mut());
            let mut out = vec![0u8; need as usize];
            WideCharToMultiByte(cp, 0, w.as_ptr(), w.len() as i32, out.as_mut_ptr(), need, std::ptr::null(), used_ptr);
            assert_eq!(used, 0, "{text} has characters code page {cp} lacks");
            out
        }
    }

    #[test]
    fn marks_and_utf8_and_bomless_utf16() {
        assert_eq!(decode(b"\xEF\xBB\xBFcaf\xC3\xA9", None), Some(("café".into(), 65001)));
        assert_eq!(decode(b"\xFF\xFEh\0i\0", None), Some(("hi".into(), 1200)));
        assert_eq!(decode(b"\xFE\xFF\0h\0i", None), Some(("hi".into(), 1201)));
        let le: Vec<u8> = "1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(decode(&le, None).map(|x| x.1), Some(1200));
        assert_eq!(decode("naïve".as_bytes(), None), Some(("naïve".into(), 65001)));
    }

    #[test]
    fn legacy_pages_by_hint_and_by_guess() {
        // "Привет, мир" in cp1251
        let ru = [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2, 0x2C, 0x20, 0xEC, 0xE8, 0xF0];
        assert_eq!(decode(&ru, Some(1251)).map(|x| x.0), Some("Привет, мир".into()));
        let cases = [
            (1252, "Café, naïve, Ærøskøbing, 12 €"),
            (1252, "Où est la bibliothèque? Très bien, garçon."),
            (1252, "Grüße aus Köln, schöne Mädchen"),
            (1252, "¿Dónde está el niño? Mañana."),
            (1252, "Kæmi ný öxi hér, ykist þjófum nú bæði víl og ádrepa."),
            (1252, "Þetta er ekki það sem ég átti við."),
            (1252, "Dýrini í garðinum eru svöng, sagði hún."),
            (1254, "Bu akşam eve gelmeyeceğim, yarın görüşürüz."),
            (1254, "Şimdi değil, ağabey! Kapıyı aç."),
            (1254, "Doğru söylüyorsun, çok ağır."),
            (1250, "Příliš žluťoučký kůň úpěl ďábelské ódy"),
            (1250, "Zażółć gęślą jaźń"),
            (1250, "Mladý muž přišel domů pozdě."),
            (1250, "Dobrý deň, ako sa máte?"),
            (1250, "Doći će i mlađi brat. Što kažeš?"),
            (1250, "Čađa, šuma, žaba i ćevapi"),
            (1250, "Árvíztűrő tükörfúrógép"),
            (1251, "Привет, мир! Как дела?"),
            (20866, "Съешь же ещё этих мягких французских булок"),
            (1253, "Καλημέρα κόσμε"),
            (1254, "Pijamalı hasta yağız şoföre çabucak güvendi"),
            (1255, "שלום עולם"),
            (1256, "مرحبا بالعالم"),
            (1257, "Įlinkdama fechtuotojo špaga sublykčiojusi"),
            (1257, "Glāžšķūņu rūķīši"),
            (1257, "Aš pažįstu šį žmogų."),
            (1255, "אני לא יודע מה קורה כאן, בוא הנה מהר! נתראה מחר בבוקר ליד הים"),
            (1255, "\u{200f}תו לא מזוהה \u{200f}אחרי \u{200e})?>"),
            (1255, "לאן אתה הולך? ₪50 זה יותר מדי, תן לי ₪20."),
            // short lines where the marks for the writing direction outweigh the letters unless they are neutral
            (1255, "\u{200f}מה?\n\u{200f}לא!\n\u{200f}כן."),
            (1255, "\u{200f}- מי זה?\u{200f}\n\u{200f}- זה אני.\u{200f}"),
            (874, "สวัสดีชาวโลก"),
            (932, "字幕のテストです"),
            (932, "すみません、遅れました。待った？"),
            (1255, "מה שלומך? הכל בסדר, תודה רבה. זה ג'ורג'"),
            (1251, "СТОЙ! Не двигайся. Куда ты идёшь?"),
            (936, "中文字幕测试，我们是朋友"),
            (950, "中文字幕測試，我們是朋友"),
            (949, "자막 시험입니다"),
        ];
        let mut wrong = Vec::new();
        for (cp, text) in cases {
            let srt = format!("1\r\n00:00:00,500 --> 00:00:03,000\r\n{text}\r\n");
            match decode(&encode(&srt, cp), None) {
                Some((s, got)) if got == cp && s == srt => {}
                other => wrong.push((cp, text, other.map(|x| x.1))),
            }
        }
        assert!(wrong.is_empty(), "guessed wrong: {wrong:?}");
    }
}
