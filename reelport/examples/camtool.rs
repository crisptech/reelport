//! The test camera's tool (M15 15f).
//!
//!   camtool serve DLL [--seconds N] [--name NAME] [--no-register]
//!       registers testcam.dll (DLL) as a COM class for the current user only (HKCU\Software\Classes\CLSID\{...}),
//!       makes a Windows 11 virtual camera from it for this session only (MFCreateVirtualCamera: software camera,
//!       session lifetime, current user), starts it, prints one line of JSON ("ready"), and keeps it until N seconds
//!       pass or a line comes on standard input. Then it removes the camera and the
//!       registration and prints what it removed. Exit 0; 2 when the camera could not be made (the line says why);
//!       3 when the registration could not be removed. --no-register: the camera without the registration (the
//!       control: what Windows does when it finds no class for the camera).
//!   camtool unregister
//!       removes the registration (after a run that was stopped by force).
//!   camtool registered
//!       prints whether the registration is there (exit 0 yes, 1 no).
//!   camtool list [--formats]
//!       the cameras Media Foundation lists, one JSON line each (with --formats their formats).
//!
//! Nothing else in the registry is written: no machine-wide key, no administrator rights.

use reelport::capture::camera;
use std::ffi::c_void;
use std::io::BufRead;
use std::ptr::null_mut;

const CLSID: &str = "{F10E25F1-EDE0-48CE-8A12-CB9CAE966B07}";
const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
const KEY_ALL_ACCESS: u32 = 0xF003F;
const REG_SZ: u32 = 1;

#[link(name = "advapi32")]
extern "system" {
    fn RegCreateKeyExW(key: isize, sub: *const u16, reserved: u32, class: *const u16, options: u32, sam: u32, sa: *const c_void, out: *mut isize, disp: *mut u32) -> i32;
    fn RegSetValueExW(key: isize, name: *const u16, reserved: u32, kind: u32, data: *const u8, size: u32) -> i32;
    fn RegCloseKey(key: isize) -> i32;
    fn RegDeleteTreeW(key: isize, sub: *const u16) -> i32;
    fn RegOpenKeyExW(key: isize, sub: *const u16, options: u32, sam: u32, out: *mut isize) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn key_path() -> String {
    format!(r"Software\Classes\CLSID\{CLSID}")
}

fn registered() -> bool {
    let mut k = 0isize;
    // SAFETY: opening a key for reading with an out-parameter
    let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(&key_path()).as_ptr(), 0, 0x20019, &mut k) };
    if r == 0 {
        // SAFETY: a key just opened
        unsafe { RegCloseKey(k) };
    }
    r == 0
}

fn set_string(key: isize, name: Option<&str>, value: &str) -> i32 {
    let v = wide(value);
    let n = name.map(wide);
    // SAFETY: a REG_SZ value of the string's octets with its NUL
    unsafe { RegSetValueExW(key, n.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()), 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) }
}

/// HKCU\Software\Classes\CLSID\{...}: (default) "reelport test camera"; InprocServer32: (default) the DLL,
/// ThreadingModel "Both".
fn register(dll: &str) -> Result<(), String> {
    // SAFETY: registry calls with valid strings and out-parameters; each key closed
    unsafe {
        let mut k = 0isize;
        let r = RegCreateKeyExW(HKEY_CURRENT_USER, wide(&key_path()).as_ptr(), 0, std::ptr::null(), 0, KEY_ALL_ACCESS, std::ptr::null(), &mut k, null_mut());
        if r != 0 {
            return Err(format!("RegCreateKeyExW failed ({r})"));
        }
        set_string(k, None, "reelport test camera");
        RegCloseKey(k);
        let mut k = 0isize;
        let r = RegCreateKeyExW(HKEY_CURRENT_USER, wide(&format!(r"{}\InprocServer32", key_path())).as_ptr(), 0, std::ptr::null(), 0, KEY_ALL_ACCESS, std::ptr::null(), &mut k, null_mut());
        if r != 0 {
            return Err(format!("RegCreateKeyExW (InprocServer32) failed ({r})"));
        }
        let a = set_string(k, None, dll);
        let b = set_string(k, Some("ThreadingModel"), "Both");
        RegCloseKey(k);
        if a != 0 || b != 0 {
            return Err(format!("RegSetValueExW failed ({a}, {b})"));
        }
    }
    Ok(())
}

fn unregister() -> i32 {
    // SAFETY: deleting this tool's own key and everything under it
    unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&key_path()).as_ptr()) }
}

type CreateVirtualCamera = unsafe extern "system" fn(u32, u32, u32, *const u16, *const u16, *const c_void, u32, *mut *mut c_void) -> i32;

unsafe fn method<F: Copy>(p: *mut c_void, i: usize) -> F {
    let vtbl = *(p as *const *const *const c_void);
    std::mem::transmute_copy(&*vtbl.add(i))
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(name: *const u16) -> isize;
    fn GetProcAddress(module: isize, name: *const u8) -> *mut c_void;
}

fn hex(hr: i32) -> String {
    format!("{:#010x}", hr as u32)
}

fn serve(dll: &str, seconds: f64, name: &str, no_register: bool) -> i32 {
    let dll = match std::fs::canonicalize(dll) {
        Ok(p) => p.to_string_lossy().trim_start_matches(r"\\?\").to_string(),
        Err(e) => {
            println!("{{\"ready\":false,\"error\":\"no DLL there ({e})\"}}");
            return 2;
        }
    };
    let before = registered();
    if let Err(e) = if no_register { Ok(()) } else { register(&dll) } {
        println!("{{\"ready\":false,\"error\":\"{e}\"}}");
        return 2;
    }
    let mut code = 0;
    // SAFETY: Media Foundation's virtual camera calls on the object it returns; released at the end
    unsafe {
        CoInitializeEx(null_mut(), 0);
        let m = LoadLibraryW(wide("mfsensorgroup.dll").as_ptr());
        let p = if m == 0 { null_mut() } else { GetProcAddress(m, c"MFCreateVirtualCamera".as_ptr().cast()) };
        if p.is_null() {
            println!("{{\"ready\":false,\"error\":\"MFCreateVirtualCamera is not on this Windows (it needs Windows 11)\"}}");
            code = 2;
        } else {
            let create: CreateVirtualCamera = std::mem::transmute(p);
            let mut vcam = null_mut();
            // software camera source, session lifetime, current user
            let hr = create(0, 0, 0, wide(name).as_ptr(), wide(CLSID).as_ptr(), std::ptr::null(), 0, &mut vcam);
            if hr < 0 || vcam.is_null() {
                println!("{{\"ready\":false,\"error\":\"MFCreateVirtualCamera failed ({})\"}}", hex(hr));
                code = 2;
            } else {
                let start: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = method(vcam, 36);
                let hr = start(vcam, null_mut());
                if hr < 0 {
                    println!("{{\"ready\":false,\"error\":\"IMFVirtualCamera::Start failed ({})\"}}", hex(hr));
                    code = 2;
                } else {
                    // the camera's id as Media Foundation lists it
                    let mut id = String::new();
                    for _ in 0..50 {
                        if let Ok(list) = camera::list() {
                            if let Some(c) = list.iter().find(|c| c.name == name) {
                                id = c.id.clone();
                                break;
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    println!("{{\"ready\":true,\"id\":{},\"registered_before\":{before}}}", reelport::capture::ffi::json_str(&id));
                    let end = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds);
                    let (tx, rx) = std::sync::mpsc::channel();
                    std::thread::spawn(move || {
                        let mut line = String::new();
                        if std::io::stdin().lock().read_line(&mut line).is_ok_and(|n| n > 0) {
                            let _ = tx.send(line);
                        }
                    });
                    while std::time::Instant::now() < end {
                        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                            Ok(_) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(std::time::Duration::from_millis(100)),
                            Err(_) => {}
                        }
                    }
                }
                let remove: unsafe extern "system" fn(*mut c_void) -> i32 = method(vcam, 38);
                let shutdown: unsafe extern "system" fn(*mut c_void) -> i32 = method(vcam, 43);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 = method(vcam, 2);
                let r1 = remove(vcam);
                let r2 = shutdown(vcam);
                release(vcam);
                eprintln!("removed the camera ({}, shutdown {})", hex(r1), hex(r2));
            }
        }
    }
    let r = unregister();
    let after = registered();
    println!("{{\"removed\":true,\"unregister\":{r},\"registered_after\":{after}}}");
    if after {
        return 3;
    }
    code
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let get = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let code = match args.first().map(String::as_str) {
        Some("serve") => {
            let Some(dll) = args.get(1) else {
                eprintln!("camtool serve DLL [--seconds N]");
                std::process::exit(1);
            };
            let seconds = get("--seconds").and_then(|s| s.parse().ok()).unwrap_or(600.0);
            let name = get("--name").unwrap_or_else(|| "reelport test camera".into());
            serve(dll, seconds, &name, args.iter().any(|a| a == "--no-register"))
        }
        Some("unregister") => {
            let r = unregister();
            println!("{{\"unregister\":{r},\"registered_after\":{}}}", registered());
            0
        }
        Some("registered") => {
            let r = registered();
            println!("{{\"registered\":{r}}}");
            if r { 0 } else { 1 }
        }
        Some("list") => match camera::list() {
            Ok(list) => {
                for c in list {
                    let formats = if args.iter().any(|a| a == "--formats") {
                        match camera::formats(&c.id) {
                            Ok(f) => f.iter().map(|f| format!("{}x{}@{:.2} {}", f.width, f.height, f.fps(), f.subtype)).collect::<Vec<_>>().join(", "),
                            Err(e) => format!("error: {e}"),
                        }
                    } else {
                        String::new()
                    };
                    println!("{{\"id\":{},\"name\":{},\"formats\":{}}}", reelport::capture::ffi::json_str(&c.id), reelport::capture::ffi::json_str(&c.name), reelport::capture::ffi::json_str(&formats));
                }
                0
            }
            Err(e) => {
                eprintln!("{e}");
                2
            }
        },
        _ => {
            eprintln!("camtool serve DLL [--seconds N] | unregister | registered | list [--formats]");
            1
        }
    };
    std::process::exit(code);
}
