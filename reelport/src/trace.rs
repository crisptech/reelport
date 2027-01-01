//! Start-up trace: named moments in ms since the process was created (GetProcessTimes), so a trace
//! from a native host and one from a Python host line up from the same zero.
//!
//! Text form, one event per line: `<ms with 3 decimals> <name>`, after a `# reelport trace 1` line.

use std::sync::Mutex;

windows_api! {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(process: isize, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        fn GetSystemTimePreciseAsFileTime(time: *mut u64);
    }
}

pub const FIRST_LINE: &str = "# reelport trace 1 (ms since process creation)";

/// The first moment asked about (on Windows, when the process was created), in 100 ns units.
#[cfg(not(windows))]
pub fn process_created() -> u64 {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(now)
}

#[cfg(not(windows))]
pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| (d.as_nanos() / 100) as u64)
}

/// FILETIME (100 ns units) the process was created.
#[cfg(windows)]
pub fn process_created() -> u64 {
    let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
    // SAFETY: the pseudo handle of this process and four out-parameters
    unsafe {
        GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    c
}

#[cfg(windows)]
pub fn now() -> u64 {
    let mut t = 0u64;
    // SAFETY: one out-parameter
    unsafe { GetSystemTimePreciseAsFileTime(&mut t) };
    t
}

pub fn ms_between(from: u64, to: u64) -> f64 {
    (to as f64 - from as f64) / 10_000.0
}

pub struct Trace {
    zero: u64,
    events: Mutex<Vec<(f64, String)>>,
}

impl Trace {
    pub fn new(zero: u64) -> Self {
        Trace { zero, events: Mutex::new(Vec::new()) }
    }

    pub fn mark(&self, name: &str) -> f64 {
        self.mark_at(now(), name)
    }

    pub fn mark_at(&self, filetime: u64, name: &str) -> f64 {
        let ms = ms_between(self.zero, filetime);
        if let Ok(mut events) = self.events.lock() {
            events.push((ms, clean(name)));
        }
        ms
    }

    pub fn text(&self) -> String {
        let events = self.events.lock().map(|e| e.clone()).unwrap_or_default();
        format(&events)
    }
}

/// One line per name: no line breaks, at most 80 characters.
fn clean(name: &str) -> String {
    name.chars().map(|c| if c.is_control() { ' ' } else { c }).take(80).collect::<String>().trim().to_string()
}

pub fn format(events: &[(f64, String)]) -> String {
    let mut out = String::from(FIRST_LINE);
    out.push('\n');
    for (ms, name) in events {
        out.push_str(&format!("{ms:.3} {name}\n"));
    }
    out
}

#[cfg(test)]
pub fn parse(text: &str) -> Vec<(f64, String)> {
    text.lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let (ms, name) = l.split_once(' ')?;
            Some((ms.parse().ok()?, name.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_and_parse_round_trip() {
        let events = vec![(1.5, "dll entered".to_string()), (210.25, "first present returned".to_string())];
        let text = format(&events);
        assert_eq!(text, format!("{FIRST_LINE}\n1.500 dll entered\n210.250 first present returned\n"));
        assert_eq!(parse(&text), events);
    }

    #[test]
    fn marks_are_relative_to_the_zero() {
        let t = Trace::new(1_000_000);
        assert_eq!(t.mark_at(1_000_000 + 123_4567, "x"), 123.4567);
        assert!(t.text().ends_with("123.457 x\n"));
    }

    #[test]
    fn names_stay_on_one_line() {
        let t = Trace::new(0);
        t.mark_at(10_000, "two\nlines");
        let long = "a".repeat(200);
        t.mark_at(20_000, &long);
        let parsed = parse(&t.text());
        assert_eq!(parsed[0].1, "two lines");
        assert_eq!(parsed[1].1.len(), 80);
    }

    #[test]
    fn process_creation_is_in_the_past() {
        let (zero, now) = (process_created(), now());
        let age = ms_between(zero, now);
        // (off Windows the time counts from this first call: the clock may not have moved on)
        assert!(age >= 0.0 && (age > 0.0 || cfg!(not(windows))) && age < 3_600_000.0, "process age {age} ms");
    }
}
