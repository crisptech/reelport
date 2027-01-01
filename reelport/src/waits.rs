//! Mac and Linux: the events, timers and waits the player's threads use, as Windows has them (an auto-reset event lets one
//! waiter through; a wait can be for whichever of several comes first). One lock and one condition variable serve all of
//! them: a handful of threads wait here, some hundred times a second.
//!
//! On Windows only the tests use it, to hold it against the real thing.

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
enum State {
    Event { set: bool, stays: bool },
    /// Due at this time, once.
    Timer(Option<Instant>),
}

/// What a handle points at. Its state is read and changed under `LOCK` only.
struct Thing(std::cell::UnsafeCell<State>);

// SAFETY: see above
unsafe impl Send for Thing {}
unsafe impl Sync for Thing {}

static LOCK: Mutex<()> = Mutex::new(());
static CHANGED: Condvar = Condvar::new();

const TIMED_OUT: u32 = 258;
const FAILED: u32 = u32::MAX;
const FOREVER: u32 = u32::MAX;

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn handle(s: State) -> isize {
    Arc::into_raw(Arc::new(Thing(s.into()))) as isize
}

/// The thing behind a handle, kept alive while it is used here (it may be closed meanwhile).
unsafe fn held(h: isize) -> Option<Arc<Thing>> {
    let p = h as *const Thing;
    if p.is_null() {
        return None;
    }
    Arc::increment_strong_count(p);
    Some(Arc::from_raw(p))
}

/// # Safety
/// As Windows' function of the name (every handle passed here is one of this module's, or 0).
pub unsafe extern "system" fn CreateEventW(_: *const c_void, manual_reset: i32, initial: i32, _: *const u16) -> isize {
    handle(State::Event { set: initial != 0, stays: manual_reset != 0 })
}

/// # Safety
/// See CreateEventW.
pub unsafe extern "system" fn CreateWaitableTimerExW(_: *const c_void, _: *const u16, _: u32, _: u32) -> isize {
    handle(State::Timer(None))
}

/// # Safety
/// See CreateEventW.
pub unsafe extern "system" fn SetEvent(event: isize) -> i32 {
    let Some(t) = held(event) else { return 0 };
    let _held = lock();
    if let State::Event { set, .. } = &mut *t.0.get() {
        *set = true;
    }
    CHANGED.notify_all();
    1
}

/// Due after `-due` times 100 ns (the only kind of time used here).
///
/// # Safety
/// See CreateEventW; `due` points at the time.
pub unsafe extern "system" fn SetWaitableTimer(timer: isize, due: *const i64, _: i32, _: *const c_void, _: *const c_void, _: i32) -> i32 {
    let Some(t) = held(timer) else { return 0 };
    let after = Duration::from_nanos((*due).min(0).unsigned_abs().saturating_mul(100));
    let _held = lock();
    *t.0.get() = State::Timer(Instant::now().checked_add(after));
    CHANGED.notify_all();
    1
}

/// Waits for the first of them (`all` isn't read: nothing here waits for all).
///
/// # Safety
/// See CreateEventW; `handles` points at `count` of them.
pub unsafe extern "system" fn WaitForMultipleObjects(count: u32, handles: *const isize, _: i32, ms: u32) -> u32 {
    let mut things = Vec::with_capacity(count as usize);
    for &h in std::slice::from_raw_parts(handles, count as usize) {
        let Some(t) = held(h) else { return FAILED };
        things.push(t);
    }
    let end = if ms == FOREVER { None } else { Instant::now().checked_add(Duration::from_millis(ms as u64)) };
    let mut guard = lock();
    loop {
        let now = Instant::now();
        let mut next = end;
        for (i, t) in things.iter().enumerate() {
            match &mut *t.0.get() {
                State::Event { set, stays } => {
                    if *set {
                        *set = *stays;
                        return i as u32;
                    }
                }
                State::Timer(due) => {
                    if let Some(at) = *due {
                        if at <= now {
                            *due = None;
                            return i as u32;
                        }
                        next = Some(next.map_or(at, |n| n.min(at)));
                    }
                }
            }
        }
        if end.is_some_and(|e| e <= now) {
            return TIMED_OUT;
        }
        guard = match next {
            Some(n) => CHANGED.wait_timeout(guard, n - now).unwrap_or_else(|e| e.into_inner()).0,
            None => CHANGED.wait(guard).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

/// # Safety
/// See CreateEventW; the handle is not used after this.
pub unsafe extern "system" fn CloseHandle(h: isize) -> i32 {
    if h == 0 {
        return 0;
    }
    drop(Arc::from_raw(h as *const Thing));
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null;

    fn event() -> isize {
        unsafe { CreateEventW(null(), 0, 0, null()) }
    }

    fn wait(h: &[isize], ms: u32) -> u32 {
        unsafe { WaitForMultipleObjects(h.len() as u32, h.as_ptr(), 0, ms) }
    }

    #[test]
    fn an_event_lets_one_waiter_through_and_the_first_of_several_answers() {
        let (a, b) = (event(), event());
        assert_eq!(wait(&[a, b], 0), TIMED_OUT);
        unsafe { SetEvent(b) };
        assert_eq!((wait(&[a, b], 1000), wait(&[a, b], 0)), (1, TIMED_OUT));
        unsafe { (SetEvent(a), SetEvent(b)) };
        assert_eq!((wait(&[a, b], 0), wait(&[a, b], 0), wait(&[a, b], 0)), (0, 1, TIMED_OUT));
        assert_eq!(wait(&[a, 0], 0), FAILED);
        // each setting wakes exactly one of four threads, and none is lost
        let through = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while wait(&[b, a], 5000) == 1 {
                        through.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
            for i in 1..=200 {
                unsafe { SetEvent(a) };
                let t = Instant::now();
                while through.load(std::sync::atomic::Ordering::SeqCst) < i {
                    assert!(t.elapsed().as_secs() < 5, "setting {i} was lost");
                    std::thread::yield_now();
                }
            }
            for _ in 0..4 {
                unsafe { SetEvent(b) };
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        assert_eq!(through.into_inner(), 200);
        unsafe { (CloseHandle(a), CloseHandle(b)) };
    }

    #[test]
    fn a_timer_is_due_once_after_its_time_and_an_event_comes_first() {
        let (t, e) = unsafe { (CreateWaitableTimerExW(null(), null(), 0, 0), event()) };
        assert_eq!(wait(&[t], 5), TIMED_OUT);
        let start = Instant::now();
        unsafe { SetWaitableTimer(t, &-300_000, 0, null(), null(), 0) };
        assert_eq!(wait(&[t, e], 5000), 0);
        let took = start.elapsed().as_secs_f64();
        assert!((0.03..0.3).contains(&took), "{took}");
        assert_eq!(wait(&[t, e], 5), TIMED_OUT);
        std::thread::scope(|s| {
            unsafe { SetWaitableTimer(t, &-50_000_000, 0, null(), null(), 0) };
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                unsafe { SetEvent(e) };
            });
            let start = Instant::now();
            assert_eq!(wait(&[t, e], 5000), 1);
            assert!(start.elapsed().as_secs_f64() < 2.0);
        });
        unsafe { (CloseHandle(t), CloseHandle(e)) };
    }
}
