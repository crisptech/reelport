//! The HTTP client on a Mac and on Linux: libcurl, which comes with macOS and with nearly every Linux, loaded when the
//! first address is opened (a system without it gets an error that says so). One GET at a time through curl's multi
//! interface, so the head is given at once and the body as it is read, each read with its own time limit.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::{Answer, Refused, Target, CERTIFICATE, TIMEOUTS};

extern "C" {
    fn dlopen(name: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
}
const RTLD_NOW: i32 = 2;

type Handle = *mut c_void;
type Taker = unsafe extern "C" fn(*const u8, usize, usize, *mut c_void) -> usize;

/// The functions used, by name from the library (curl/easy.h, curl/multi.h).
struct Curl {
    global_init: unsafe extern "C" fn(i64) -> i32,
    easy_init: unsafe extern "C" fn() -> Handle,
    easy_setopt: unsafe extern "C" fn(Handle, i32, ...) -> i32,
    easy_cleanup: unsafe extern "C" fn(Handle),
    multi_init: unsafe extern "C" fn() -> Handle,
    multi_add: unsafe extern "C" fn(Handle, Handle) -> i32,
    multi_remove: unsafe extern "C" fn(Handle, Handle) -> i32,
    multi_perform: unsafe extern "C" fn(Handle, *mut i32) -> i32,
    multi_wait: unsafe extern "C" fn(Handle, *mut c_void, u32, i32, *mut i32) -> i32,
    multi_info: unsafe extern "C" fn(Handle, *mut i32) -> *const Message,
    multi_cleanup: unsafe extern "C" fn(Handle) -> i32,
    slist_append: unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
    slist_free: unsafe extern "C" fn(*mut c_void),
}

/// CURLMsg: what became of a transfer (`msg` 1: it is done, `result` its CURLcode).
#[repr(C)]
struct Message {
    msg: i32,
    easy: Handle,
    result: i32,
}

const OPT_NOSIGNAL: i32 = 99;
const OPT_HTTP_VERSION: i32 = 84;
const OPT_CONNECTTIMEOUT_MS: i32 = 156;
const OPT_PROTOCOLS: i32 = 181;
const OPT_PATH_AS_IS: i32 = 234;
const OPT_WRITEDATA: i32 = 10_001;
const OPT_URL: i32 = 10_002;
const OPT_USERAGENT: i32 = 10_018;
const OPT_HTTPHEADER: i32 = 10_023;
const OPT_HEADERDATA: i32 = 10_029;
const OPT_ACCEPT_ENCODING: i32 = 10_102;
const OPT_WRITEFUNCTION: i32 = 20_011;
const OPT_HEADERFUNCTION: i32 = 20_079;
const HTTP_1_1: i64 = 2;
const HTTP_AND_HTTPS: i64 = 3;

fn curl() -> Result<&'static Curl, String> {
    static CURL: OnceLock<Option<Curl>> = OnceLock::new();
    fn load() -> Option<Curl> {
        let names: &[&CStr] = if cfg!(target_os = "macos") { &[c"/usr/lib/libcurl.4.dylib", c"libcurl.4.dylib"] } else { &[c"libcurl.so.4", c"libcurl-gnutls.so.4", c"libcurl.so"] };
        // SAFETY: names that end with a zero; the library stays loaded for good
        let lib = names.iter().map(|n| unsafe { dlopen(n.as_ptr(), RTLD_NOW) }).find(|l| !l.is_null())?;
        /// A function of the library as the type it is declared with above.
        unsafe fn get<F: Copy>(lib: Handle, name: &CStr) -> Option<F> {
            const { assert!(std::mem::size_of::<F>() == std::mem::size_of::<Handle>()) };
            let p = dlsym(lib, name.as_ptr());
            (!p.is_null()).then(|| std::mem::transmute_copy(&p))
        }
        // SAFETY: each name with the type curl's headers give it
        let c = unsafe {
            Curl {
                global_init: get(lib, c"curl_global_init")?,
                easy_init: get(lib, c"curl_easy_init")?,
                easy_setopt: get(lib, c"curl_easy_setopt")?,
                easy_cleanup: get(lib, c"curl_easy_cleanup")?,
                multi_init: get(lib, c"curl_multi_init")?,
                multi_add: get(lib, c"curl_multi_add_handle")?,
                multi_remove: get(lib, c"curl_multi_remove_handle")?,
                multi_perform: get(lib, c"curl_multi_perform")?,
                multi_wait: get(lib, c"curl_multi_wait")?,
                multi_info: get(lib, c"curl_multi_info_read")?,
                multi_cleanup: get(lib, c"curl_multi_cleanup")?,
                slist_append: get(lib, c"curl_slist_append")?,
                slist_free: get(lib, c"curl_slist_free_all")?,
            }
        };
        // SAFETY: once, before any other call (OnceLock); 3: everything
        (unsafe { (c.global_init)(3) } == 0).then_some(c)
    }
    CURL.get_or_init(load).as_ref().ok_or_else(|| "can't reach the server: libcurl isn't installed (web addresses are read with it)".into())
}

/// Codes of a certificate refused, then of a server that can't be reached (refused, unknown, silent).
#[cfg(test)]
pub const EXAMPLES: [i32; 4] = [60, 7, 6, 28];

/// What a CURLcode means, in one sentence (the same words as for WinHTTP's errors).
pub fn reason(code: i32) -> String {
    match code {
        // PEER_FAILED_VERIFICATION, SSL_CACERT_BADFILE, SSL_CRL_BADFILE, SSL_ISSUER_ERROR, SSL_INVALIDCERTSTATUS
        60 | 51 | 77 | 82 | 83 | 91 => format!("refused: the site's certificate {CERTIFICATE} (curl error {code})"),
        // SSL_CONNECT_ERROR, SSL_ENGINE_*, SSL_CIPHER, USE_SSL_FAILED
        35 | 53 | 54 | 59 | 64 | 66 => format!("the secure connection failed (curl error {code})"),
        58 | 98 => format!("the server refused: it asks for a client certificate, which reelport doesn't send (curl error {code})"),
        5 | 6 => format!("can't reach the server: no network, or its name isn't known (curl error {code})"),
        7 => format!("can't reach the server: it refused the connection (curl error {code})"),
        28 => format!("can't reach the server: it didn't answer in time (curl error {code})"),
        3 => format!("not a web address reelport reads (curl error {code})"),
        _ => format!("the connection was lost (curl error {code})"),
    }
}

/// A multi handle: it keeps the connections of its past transfers.
struct Multi(Handle);
// SAFETY: curl's handles may move between threads (each is used by one at a time)
unsafe impl Send for Multi {}

impl Drop for Multi {
    fn drop(&mut self) {
        if let Ok(c) = curl() {
            // SAFETY: a handle curl gave, with no transfer in it
            unsafe { (c.multi_cleanup)(self.0) };
        }
    }
}

/// The most multi handles kept for the next request.
const KEPT: usize = 8;

/// A user agent and the connections kept for the next requests, by server.
pub struct Session {
    agent: CString,
    idle: Arc<Mutex<Vec<(String, Multi)>>>,
}

/// What the callbacks fill.
#[derive(Default)]
struct Came {
    /// The status line and headers of the last answer (one of status 1xx is followed by another).
    raw: Vec<u8>,
    head_done: bool,
    body: Vec<u8>,
}

/// The longest head kept (WinHTTP's own limit is 64 KB).
const MOST_HEAD: usize = 1 << 20;

unsafe extern "C" fn take_head(data: *const u8, size: usize, n: usize, to: *mut c_void) -> usize {
    let (line, came) = (std::slice::from_raw_parts(data, size * n), &mut *(to as *mut Came));
    if came.head_done {
        return line.len(); // a chunked body's trailers
    }
    if line.starts_with(b"HTTP/") {
        came.raw.clear();
    }
    if came.raw.len() + line.len() > MOST_HEAD {
        return 0; // ends the transfer
    }
    came.raw.extend_from_slice(line);
    if line == b"\r\n" || line == b"\n" {
        came.head_done = status(&came.raw) >= 200;
    }
    line.len()
}

unsafe extern "C" fn take_body(data: *const u8, size: usize, n: usize, to: *mut c_void) -> usize {
    let came = &mut *(to as *mut Came);
    came.body.extend_from_slice(std::slice::from_raw_parts(data, size * n));
    size * n
}

/// The status in a status line ("HTTP/1.1 206 Partial Content").
fn status(raw: &[u8]) -> u32 {
    let line = raw.split(|&b| b == b'\r' || b == b'\n').next().unwrap_or(&[]);
    String::from_utf8_lossy(line).split_ascii_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0)
}

impl Session {
    pub fn new(agent: &str) -> Result<Session, String> {
        curl()?;
        Ok(Session { agent: CString::new(agent).map_err(|_| "the user agent holds a zero")?, idle: Arc::default() })
    }

    /// Asks for `t` from octet `from` on, or up to octet `to` too (net::get).
    pub fn get(&self, t: &Target, from: u64, to: Option<u64>, icy: bool, whole: bool) -> Result<Answer, Refused> {
        let c = curl().map_err(Refused::Failed)?;
        let bad = |_| Refused::Failed("not a web address reelport reads (it holds a zero)".into());
        let url = CString::new(t.url()).map_err(bad)?;
        let key = format!("{}:{}:{}", t.secure, t.host, t.port);
        let kept = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.iter().rposition(|(k, _)| *k == key).map(|i| idle.remove(i).1)
        };
        let failed = || Refused::Failed("can't reach the server: libcurl didn't start".to_string());
        // SAFETY: the handles are checked; the strings and `came` outlive the transfer (curl copies strings, the list and
        // `came` are kept in Transfer until the handle is gone); each option has the type curl's documentation gives it
        // (c_long is i64 on the 64-bit systems reelport is built for)
        let mut transfer = unsafe {
            let multi = kept.unwrap_or_else(|| Multi((c.multi_init)()));
            let easy = (c.easy_init)();
            if multi.0.is_null() || easy.is_null() {
                return Err(failed());
            }
            let mut list = std::ptr::null_mut();
            let range = format!("Range: bytes={from}-{}", to.map_or(String::new(), |t| t.to_string()));
            for h in [Some(range), icy.then(|| "Icy-MetaData: 1".to_string())].into_iter().flatten() {
                list = (c.slist_append)(list, CString::new(h).map_err(bad)?.as_ptr());
            }
            let x = Transfer {
                c, easy, multi: Some(multi), list, came: Box::new(Came::default()), sent: 0, wait: TIMEOUTS.3 as u32,
                over: None, key, idle: self.idle.clone(),
            };
            let came: *const Came = &*x.came;
            let set = [
                (c.easy_setopt)(easy, OPT_URL, url.as_ptr()),
                (c.easy_setopt)(easy, OPT_USERAGENT, self.agent.as_ptr()),
                (c.easy_setopt)(easy, OPT_HTTPHEADER, list),
                (c.easy_setopt)(easy, OPT_NOSIGNAL, 1i64),
                (c.easy_setopt)(easy, OPT_HTTP_VERSION, HTTP_1_1),
                (c.easy_setopt)(easy, OPT_CONNECTTIMEOUT_MS, TIMEOUTS.1 as i64),
                (c.easy_setopt)(easy, OPT_PROTOCOLS, HTTP_AND_HTTPS),
                (c.easy_setopt)(easy, OPT_PATH_AS_IS, 1i64),
                (c.easy_setopt)(easy, OPT_HEADERFUNCTION, take_head as Taker),
                (c.easy_setopt)(easy, OPT_HEADERDATA, came),
                (c.easy_setopt)(easy, OPT_WRITEFUNCTION, take_body as Taker),
                (c.easy_setopt)(easy, OPT_WRITEDATA, came),
            ];
            if whole && from == 0 && to.is_none() {
                // a whole answer read into memory (a list, a playlist, a manifest) may come compressed, in any way this
                // libcurl undoes (the empty name)
                (c.easy_setopt)(easy, OPT_ACCEPT_ENCODING, c"".as_ptr());
            }
            if set.iter().any(|&r| r != 0) || (c.multi_add)(x.multi.as_ref().map_or(std::ptr::null_mut(), |m| m.0), easy) != 0 {
                return Err(failed());
            }
            x
        };
        // the head: name, connection and first line each have their own limit on Windows; here they share one
        transfer.run(Duration::from_millis((TIMEOUTS.1 + TIMEOUTS.3) as u64), |came| came.head_done);
        if !transfer.came.head_done {
            return Err(match transfer.over {
                // UNSUPPORTED_PROTOCOL ("HTTP/0.9"), WEIRD_SERVER_REPLY, or no head at all; an answer that began as HTTP
                // and then broke its rules (two lengths) is only a broken one
                Some(0 | 1 | 8) if transfer.came.raw.is_empty() => Refused::NotHttp(reason(56)),
                Some(0) => Refused::Failed(reason(56)),
                Some(code) => Refused::Failed(reason(code)),
                None => Refused::Failed(reason(28)),
            });
        }
        let mut raw = String::from_utf8_lossy(&transfer.came.raw).into_owned();
        let of = |name: &str, l: &str| l.split_once(':').is_some_and(|(n, _)| n.trim().eq_ignore_ascii_case(name));
        if whole && from == 0 && to.is_none() && raw.lines().any(|l| of("content-encoding", l)) {
            // undone as it comes: the length given is the compressed one's (WinHTTP leaves both out too)
            raw = raw.lines().filter(|l| !of("content-encoding", l) && !of("content-length", l)).map(|l| format!("{l}\r\n")).collect();
        }
        Ok(Answer { status: status(&transfer.came.raw), raw, body: transfer })
    }
}

/// An answer's body.
pub struct Transfer {
    c: &'static Curl,
    easy: Handle,
    /// (None only while it is dropped.)
    multi: Option<Multi>,
    list: *mut c_void,
    came: Box<Came>,
    /// Octets of `came.body` already given.
    sent: usize,
    wait: u32,
    /// curl's result once the transfer is over.
    over: Option<i32>,
    key: String,
    idle: Arc<Mutex<Vec<(String, Multi)>>>,
}
// SAFETY: curl's handles may move between threads (this one is used by one at a time)
unsafe impl Send for Transfer {}

impl Drop for Transfer {
    fn drop(&mut self) {
        let multi = self.multi.take();
        // SAFETY: handles curl gave and nothing else frees; the transfer leaves the multi handle first
        unsafe {
            if let Some(m) = &multi {
                (self.c.multi_remove)(m.0, self.easy);
            }
            (self.c.easy_cleanup)(self.easy);
            (self.c.slist_free)(self.list);
        }
        if let Some(m) = multi {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.push((std::mem::take(&mut self.key), m));
            if idle.len() > KEPT {
                idle.remove(0);
            }
        }
    }
}

impl Transfer {
    /// A read that waits longer than this for octets fails.
    pub fn wait_at_most(&mut self, ms: u32) {
        self.wait = ms;
    }

    /// Goes on with the transfer until `enough` came, it is over, or `most` has passed.
    fn run(&mut self, most: Duration, enough: impl Fn(&Came) -> bool) {
        let (t0, multi) = (Instant::now(), self.multi.as_ref().map_or(std::ptr::null_mut(), |m| m.0));
        loop {
            let (mut running, mut left, mut ready) = (0, 0, 0);
            // SAFETY: a live multi handle with this one transfer in it; the callbacks fill `came`, which nothing borrows now
            unsafe {
                (self.c.multi_perform)(multi, &mut running);
                while let Some(m) = (self.c.multi_info)(multi, &mut left).as_ref() {
                    if m.msg == 1 && m.easy == self.easy {
                        self.over = Some(m.result);
                    }
                }
            }
            let left = most.saturating_sub(t0.elapsed());
            if enough(&self.came) || self.over.is_some() || left.is_zero() {
                return;
            }
            let t = Instant::now();
            // SAFETY: no descriptors of our own
            unsafe { (self.c.multi_wait)(multi, std::ptr::null_mut(), 0, left.as_millis().clamp(1, 500) as i32, &mut ready) };
            if ready == 0 && t.elapsed() < Duration::from_millis(1) {
                // nothing to wait on yet (a name being looked up): curl returns at once
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// Up to `buf.len()` octets of the body: 0 at its end.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if self.sent == self.came.body.len() {
            self.came.body.clear();
            self.sent = 0;
            if self.over.is_none() {
                self.run(Duration::from_millis(self.wait as u64), |came| !came.body.is_empty());
            }
            if self.came.body.is_empty() {
                return match self.over {
                    Some(0) => Ok(0),
                    Some(code) => Err(reason(code)),
                    None => Err(reason(28)),
                };
            }
        }
        let n = buf.len().min(self.came.body.len() - self.sent);
        buf[..n].copy_from_slice(&self.came.body[self.sent..self.sent + n]);
        self.sent += n;
        Ok(n)
    }
}
