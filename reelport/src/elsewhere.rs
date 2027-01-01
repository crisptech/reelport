//! Mac and Linux: what needs Windows (the graphics device, sound output, windows, WinHTTP) isn't there yet, and says so
//! by name; everything that is plain Rust (reading files and streams, the software decoders, subtitles, lists, the FLAC
//! writer, the effects, the time stretch) works.
//!
//! Every Windows function is declared inside `windows_api!`. On Windows that is the declaration itself. Elsewhere each
//! becomes a function that fails as that function fails: null or 0, or an error code where 0 would mean success.

/// The functions whose 0 means success (HRESULT, NTSTATUS, a wait that ended): they answer with an error instead.
#[cfg(not(windows))]
const ZERO_IS_SUCCESS: &[&str] = &["Ole", "RegisterDragDrop", "CoInitializeEx", "CoCreateInstance", "BCrypt", "RegGetValueW", "setsockopt"];

#[cfg(not(windows))]
fn fails_with_zero(name: &str) -> bool {
    !ZERO_IS_SUCCESS.iter().any(|p| name.starts_with(p))
}

/// What a missing Windows function answers.
#[cfg(not(windows))]
pub trait Missing {
    fn missing(name: &str) -> Self;
}

#[cfg(not(windows))]
macro_rules! missing {
    ($($t:ty => $bad:expr),*) => {
        $(impl Missing for $t {
            fn missing(name: &str) -> $t {
                if fails_with_zero(name) { 0 } else { $bad }
            }
        })*
    };
}

#[cfg(not(windows))]
missing!(i32 => 0x8000_4001u32 as i32, u32 => u32::MAX, isize => 0, usize => 0, i16 => 0, u16 => 0);

#[cfg(not(windows))]
impl Missing for () {
    fn missing(_: &str) {}
}

#[cfg(not(windows))]
impl<T> Missing for *mut T {
    fn missing(_: &str) -> *mut T {
        std::ptr::null_mut()
    }
}

/// Reads at a place in a file without moving anything shared.
pub trait ReadAt {
    fn read_there(&self, buf: &mut [u8], at: u64) -> std::io::Result<usize>;
}

impl ReadAt for std::fs::File {
    #[cfg(windows)]
    fn read_there(&self, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, at)
    }

    #[cfg(not(windows))]
    fn read_there(&self, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(self, buf, at)
    }
}

/// A file's path as this system writes it: with \\ between folders on Windows, with / elsewhere (a list made on another
/// system is read too).
pub fn slashes(path: &str) -> String {
    if cfg!(windows) {
        path.replace('/', "\\")
    } else {
        path.replace('\\', "/")
    }
}

/// A path handed over as UTF-16. (Off Windows a file's name is any octets; Python hands over the ones that aren't
/// UTF-8 as lone surrogates, DC80 to DCFF.)
pub fn os_string(text: &[u16]) -> std::ffi::OsString {
    #[cfg(windows)]
    return std::os::windows::ffi::OsStringExt::from_wide(text);
    #[cfg(not(windows))]
    {
        let mut octets = Vec::with_capacity(text.len());
        for c in char::decode_utf16(text.iter().copied()) {
            match c {
                Ok(c) => octets.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                Err(e) => match e.unpaired_surrogate() {
                    u @ 0xDC80..=0xDCFF => octets.push(u as u8),
                    _ => octets.extend_from_slice("\u{FFFD}".as_bytes()),
                },
            }
        }
        std::os::unix::ffi::OsStringExt::from_vec(octets)
    }
}

macro_rules! windows_api {
    (#[link(name = $lib:literal)] extern "system" { $($(#[$m:meta])* $v:vis fn $f:ident($($a:ident: $t:ty),* $(,)?) $(-> $r:ty)?;)* }) => {
        #[cfg(windows)]
        #[link(name = $lib)]
        extern "system" {
            $($(#[$m])* $v fn $f($($a: $t),*) $(-> $r)?;)*
        }
        $(
            #[cfg(not(windows))]
            #[allow(non_snake_case, clippy::missing_safety_doc, clippy::too_many_arguments)]
            $v unsafe extern "system" fn $f($($a: $t),*) $(-> $r)? {
                $(let _ = $a;)*
                crate::elsewhere::Missing::missing(stringify!($f))
            }
        )*
    };
}
