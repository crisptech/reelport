//! Windows' HTTP client, WinHTTP (winhttp.h, Windows SDK 10.0.26100), declared by hand: one GET at a time, its answer's
//! head at once and its body as it is read.

use std::ffi::c_void;
use std::io;

use super::{Answer, Refused, Target, CERTIFICATE, TIMEOUTS};

type HINTERNET = *mut c_void;
const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_OPTION_DISABLE_FEATURE: u32 = 63;
const WINHTTP_OPTION_DECOMPRESSION: u32 = 118;
const WINHTTP_DECOMPRESSION_FLAG_ALL: u32 = 0x3;
const WINHTTP_DISABLE_COOKIES: u32 = 0x1;
const WINHTTP_DISABLE_REDIRECTS: u32 = 0x2;
const WINHTTP_DISABLE_AUTHENTICATION: u32 = 0x4;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

windows_api! {
    #[link(name = "winhttp")]
    extern "system" {
        fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> HINTERNET;
        fn WinHttpConnect(session: HINTERNET, server: *const u16, port: u16, reserved: u32) -> HINTERNET;
        fn WinHttpOpenRequest(connect: HINTERNET, verb: *const u16, object: *const u16, version: *const u16, referrer: *const u16, accept: *const *const u16, flags: u32) -> HINTERNET;
        fn WinHttpSetOption(h: HINTERNET, option: u32, buffer: *const c_void, len: u32) -> i32;
        fn WinHttpSetTimeouts(h: HINTERNET, resolve: i32, connect: i32, send: i32, receive: i32) -> i32;
        fn WinHttpAddRequestHeaders(req: HINTERNET, headers: *const u16, len: u32, modifiers: u32) -> i32;
        fn WinHttpSendRequest(req: HINTERNET, headers: *const u16, headers_len: u32, optional: *const c_void, optional_len: u32, total: u32, context: usize) -> i32;
        fn WinHttpReceiveResponse(req: HINTERNET, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(req: HINTERNET, level: u32, name: *const u16, buffer: *mut c_void, len: *mut u32, index: *mut u32) -> i32;
        fn WinHttpQueryDataAvailable(req: HINTERNET, available: *mut u32) -> i32;
        fn WinHttpReadData(req: HINTERNET, buffer: *mut c_void, to_read: u32, read: *mut u32) -> i32;
        fn WinHttpCloseHandle(h: HINTERNET) -> i32;
    }
}

/// A WinHTTP handle, closed when dropped.
struct H(HINTERNET);
// SAFETY: WinHTTP handles may be used from any thread (each is used by one thread at a time here)
unsafe impl Send for H {}
// SAFETY: the session handle is shared read-only (WinHTTP's session handles are thread-safe)
unsafe impl Sync for H {}

impl Drop for H {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle WinHTTP gave and nothing else closes
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_error() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Codes of a certificate refused, then of a server that can't be reached (refused, unknown, silent).
#[cfg(test)]
pub const EXAMPLES: [i32; 4] = [12175, 12029, 12007, 12002];

/// What a WinHTTP error code means, in one sentence.
pub fn reason(code: i32) -> String {
    match code {
        // ERROR_WINHTTP_SECURE_FAILURE, _CERT_DATE_INVALID, _CERT_CN_INVALID, _INVALID_CA, _CERT_REV_FAILED,
        // _INVALID_CERT, _CERT_REVOKED, _CERT_WRONG_USAGE
        12175 | 12037 | 12038 | 12045 | 12057 | 12169 | 12170 | 12179 => format!("refused: the site's certificate {CERTIFICATE} (WinHTTP error {code})"),
        12157 => format!("the secure connection failed (WinHTTP error {code})"),
        12044 => format!("the server refused: it asks for a client certificate, which reelport doesn't send (WinHTTP error {code})"),
        12007 => format!("can't reach the server: no network, or its name isn't known (WinHTTP error {code})"),
        12029 => format!("can't reach the server: it refused the connection (WinHTTP error {code})"),
        12002 => format!("can't reach the server: it didn't answer in time (WinHTTP error {code})"),
        12005 | 12006 => format!("not a web address reelport reads (WinHTTP error {code})"),
        12017 => "the request was cancelled".into(),
        _ => format!("the connection was lost (WinHTTP error {code})"),
    }
}

/// ERROR_WINHTTP_INVALID_SERVER_RESPONSE: what WinHTTP says to SHOUTcast v1's "ICY 200 OK".
const INVALID_RESPONSE: i32 = 12152;

fn lost() -> Refused {
    Refused::Failed(reason(last_error()))
}

/// A WinHTTP session: its user agent and the connections it keeps.
pub struct Session(H);

impl Session {
    pub fn new(agent: &str) -> Result<Session, String> {
        let w = wide(agent);
        // SAFETY: a NUL-terminated agent; no proxy names (the system's settings)
        let mut h = unsafe { WinHttpOpen(w.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, std::ptr::null(), std::ptr::null(), 0) };
        if h.is_null() {
            // before Windows 8.1: the proxy set with netsh, else none
            // SAFETY: as above
            h = unsafe { WinHttpOpen(w.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, std::ptr::null(), std::ptr::null(), 0) };
        }
        if h.is_null() {
            return Err(format!("can't reach the server: Windows' HTTP client didn't start (error {})", last_error()));
        }
        Ok(Session(H(h)))
    }

    /// Asks for `t` from octet `from` on, or up to octet `to` too (net::get).
    pub fn get(&self, t: &Target, from: u64, to: Option<u64>, icy: bool, whole: bool) -> Result<Answer, Refused> {
        let host = wide(&t.host);
        // SAFETY: a live session handle and a NUL-terminated host
        let conn = H(unsafe { WinHttpConnect(self.0 .0, host.as_ptr(), t.port, 0) });
        if conn.0.is_null() {
            return Err(lost());
        }
        let verb = wide("GET");
        let object = wide(&t.path);
        // SAFETY: NUL-terminated strings; no version (HTTP/1.1), no referrer, no accept types
        let req = H(unsafe { WinHttpOpenRequest(conn.0, verb.as_ptr(), object.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), if t.secure { WINHTTP_FLAG_SECURE } else { 0 }) });
        if req.0.is_null() {
            return Err(lost());
        }
        let off: u32 = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
        let range = wide(&format!("Range: bytes={from}-{}\r\n{}", to.map_or(String::new(), |t| t.to_string()), if icy { "Icy-MetaData: 1\r\n" } else { "" }));
        // SAFETY: a live request handle; the option is a u32; the header is NUL-terminated (length -1)
        let ok = unsafe {
            WinHttpSetOption(req.0, WINHTTP_OPTION_DISABLE_FEATURE, (&off as *const u32).cast(), 4) != 0
                && WinHttpSetTimeouts(req.0, TIMEOUTS.0, TIMEOUTS.1, TIMEOUTS.2, TIMEOUTS.3) != 0
                && WinHttpAddRequestHeaders(req.0, range.as_ptr(), u32::MAX, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE) != 0
        };
        if !ok {
            return Err(lost());
        }
        if whole && from == 0 && to.is_none() {
            // a whole answer read into memory (a list, a playlist, a manifest) may come compressed: WinHTTP asks for gzip
            // and deflate and undoes them (Windows 8.1 on; before, the option fails and the answer comes plain)
            let all: u32 = WINHTTP_DECOMPRESSION_FLAG_ALL;
            // SAFETY: a live request handle; the option is a u32
            unsafe { WinHttpSetOption(req.0, WINHTTP_OPTION_DECOMPRESSION, (&all as *const u32).cast(), 4) };
        }
        // SAFETY: a live request handle with no extra headers or body
        if unsafe { WinHttpSendRequest(req.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) } == 0 || unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) } == 0 {
            let code = last_error();
            let why = reason(code);
            return Err(if code == INVALID_RESPONSE { Refused::NotHttp(why) } else { Refused::Failed(why) });
        }
        let mut status = 0u32;
        let mut len = 4u32;
        // SAFETY: the status as a number into a u32
        if unsafe { WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, std::ptr::null(), (&mut status as *mut u32).cast(), &mut len, std::ptr::null_mut()) } == 0 {
            return Err(lost());
        }
        let mut size = 0u32;
        // SAFETY: asking for the size first (no buffer)
        unsafe { WinHttpQueryHeaders(req.0, WINHTTP_QUERY_RAW_HEADERS_CRLF, std::ptr::null(), std::ptr::null_mut(), &mut size, std::ptr::null_mut()) };
        let raw = if last_error() == ERROR_INSUFFICIENT_BUFFER && size > 0 && size < 1 << 20 {
            let mut buf = vec![0u16; size as usize / 2 + 1];
            let mut n = (buf.len() * 2) as u32;
            // SAFETY: `buf` has room for n octets
            if unsafe { WinHttpQueryHeaders(req.0, WINHTTP_QUERY_RAW_HEADERS_CRLF, std::ptr::null(), buf.as_mut_ptr().cast(), &mut n, std::ptr::null_mut()) } == 0 {
                return Err(lost());
            }
            String::from_utf16_lossy(&buf[..(n as usize / 2).min(buf.len())])
        } else {
            String::new()
        };
        Ok(Answer { status, raw, body: Transfer { req, _conn: conn } })
    }
}

/// An answer's body.
pub struct Transfer {
    req: H,
    _conn: H,
}

impl Transfer {
    /// A read that waits longer than this for octets fails.
    pub fn wait_at_most(&mut self, ms: u32) {
        // SAFETY: a live request handle (WinHTTP takes new timeouts on it for the reads to come; setting
        // WINHTTP_OPTION_RECEIVE_TIMEOUT alone, once the answer is in, does not change them)
        unsafe { WinHttpSetTimeouts(self.req.0, TIMEOUTS.0, TIMEOUTS.1, TIMEOUTS.2, ms as i32) };
    }

    /// Up to `buf.len()` octets of the body: 0 at its end.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let mut avail = 0u32;
        // SAFETY: a live request handle; WinHTTP writes one u32
        if unsafe { WinHttpQueryDataAvailable(self.req.0, &mut avail) } == 0 {
            return Err(reason(last_error()));
        }
        if avail == 0 {
            return Ok(0);
        }
        let n = (avail as usize).min(buf.len()) as u32;
        let mut got = 0u32;
        // SAFETY: `buf` has room for n octets
        if unsafe { WinHttpReadData(self.req.0, buf.as_mut_ptr().cast(), n, &mut got) } == 0 {
            return Err(reason(last_error()));
        }
        Ok(got as usize)
    }
}
