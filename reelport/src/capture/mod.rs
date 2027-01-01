//! Capture (M15 15f): cameras and capture cards through Media Foundation (`camera`), microphones through WASAPI
//! capture (`mic`), the C interface for both (`ffi`), and the test camera's picture (`pattern`, drawn by
//! examples/testcam.rs and by the test pattern camera inside reelport). 15g: recording to MP4 (`record`) and
//! snapshots to PNG (`png`). Camera frames and microphone sound carry times on the performance counter (the clock
//! rp_clock and Python's time.perf_counter read), so the two can be put side by side.

pub mod camera;
pub mod ffi;
pub mod mic;
pub mod pattern;
pub mod png;
pub mod record;

use crate::session::{RP_E_DEVICE, RP_E_NOT_FOUND, RP_E_UNSUPPORTED};
use crate::sys::*;

/// The codes capture adds (reelport.h, interface version 16).
pub const RP_E_BUSY: i32 = -17;
pub const RP_E_DENIED: i32 = -18;
pub const RP_E_GONE: i32 = -19;

/// What went wrong, in the kinds a host tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// No such device (or none at all).
    NotFound,
    /// Another app holds it.
    Busy,
    /// Windows refused access (the privacy settings, or another refusal).
    Denied,
    /// It went away while open (unplugged, or a virtual camera removed).
    Gone,
    /// The format asked for is not one it takes.
    Format,
    /// Anything else the device or the system reported.
    Device,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: Kind,
    pub text: String,
}

impl Error {
    pub fn new(kind: Kind, text: impl Into<String>) -> Error {
        Error { kind, text: text.into() }
    }

    pub fn code(&self) -> i32 {
        match self.kind {
            Kind::NotFound => RP_E_NOT_FOUND,
            Kind::Busy => RP_E_BUSY,
            Kind::Denied => RP_E_DENIED,
            Kind::Gone => RP_E_GONE,
            Kind::Format => RP_E_UNSUPPORTED,
            Kind::Device => RP_E_DEVICE,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// The device kinds Windows' privacy settings cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Camera,
    Microphone,
}

impl What {
    fn noun(self) -> &'static str {
        match self {
            What::Camera => "camera",
            What::Microphone => "microphone",
        }
    }

    fn store(self) -> &'static str {
        match self {
            What::Camera => "webcam",
            What::Microphone => "microphone",
        }
    }
}

/// Where Windows keeps the privacy switches (read only: reelport never changes them).
const CONSENT: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\";
const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
const RRF_RT_REG_SZ: u32 = 0x0000_0002;

fn reg_string(root: isize, key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = [0u16; 64];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: a string read into a buffer of `size` octets
    let r = unsafe { RegGetValueW(root, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    if r != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// The privacy switches as Windows holds them: (the device for this account, desktop apps for this account, the
/// device for the whole PC), each "Allow", "Deny" or absent.
pub fn switches(what: What) -> [Option<String>; 3] {
    let key = format!("{CONSENT}{}", what.store());
    [
        reg_string(HKEY_CURRENT_USER, &key, "Value"),
        reg_string(HKEY_CURRENT_USER, &format!(r"{key}\NonPackaged"), "Value"),
        reg_string(HKEY_LOCAL_MACHINE, &key, "Value"),
    ]
}

/// Which privacy switch keeps desktop apps from the device, in words, or None when none does.
pub fn access_off(what: What, switches: &[Option<String>; 3]) -> Option<String> {
    let deny = |s: &Option<String>| s.as_deref().is_some_and(|v| v.eq_ignore_ascii_case("Deny"));
    let page = match what {
        What::Camera => "Settings > Privacy & security > Camera",
        What::Microphone => "Settings > Privacy & security > Microphone",
    };
    let noun = what.noun();
    if deny(&switches[2]) {
        Some(format!("{} access is turned off for this PC in Windows' privacy settings ({page}). Turn it on there to use the {noun}; reelport never changes it.", cap(noun)))
    } else if deny(&switches[0]) {
        Some(format!("{} access is turned off in Windows' privacy settings ({page}). Turn it on there to use the {noun}; reelport never changes it.", cap(noun)))
    } else if deny(&switches[1]) {
        Some(format!("Desktop apps may not use the {noun}: \"Let desktop apps access your {noun}\" is off in Windows' privacy settings ({page}). Turn it on there; reelport never changes it."))
    } else {
        None
    }
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

pub const E_ACCESSDENIED: i32 = 0x8007_0005u32 as i32;

/// Says what an HRESULT from opening or reading a device means, in plain words. `opening`: before any frame came
/// (a missing device is "not found" then, "gone" afterwards). `switches`: the privacy switches (`switches`), read
/// only when access was refused.
pub fn plain(what: What, hr: i32, doing: &str, opening: bool, switches: impl FnOnce() -> [Option<String>; 3]) -> Error {
    let noun = what.noun();
    let code = format!("{:#010x}", hr as u32);
    match hr as u32 {
        0x8007_0005 => match access_off(what, &switches()) {
            Some(t) => Error::new(Kind::Denied, t),
            None => Error::new(Kind::Denied, format!("Windows refused access to the {noun} ({doing}: {code}).")),
        },
        // MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, MF_E_HW_MFT_FAILED_START_STREAMING, ERROR_SHARING_VIOLATION, ERROR_BUSY,
        // AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED
        0xC00D_3EA3 | 0xC00D_3704 | 0x8007_0020 | 0x8007_00AA | 0x8889_000A | 0x8889_000E => {
            Error::new(Kind::Busy, format!("The {noun} is in use by another app. Close that app (or stop it using the {noun}) and try again ({code})."))
        }
        // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_INVALID_NAME (an id that is no device), ERROR_NOT_FOUND, MF_E_NO_CAPTURE_DEVICES_AVAILABLE,
        // ERROR_DEVICE_NOT_CONNECTED, ERROR_DEV_NOT_EXIST, ERROR_GEN_FAILURE, MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED,
        // AUDCLNT_E_DEVICE_INVALIDATED, MF_E_SHUTDOWN (the device's source shut down under us)
        0x8007_0002 | 0x8007_0003 | 0x8007_007B | 0x8007_0490 | 0xC00D_ABE0 | 0x8007_048F | 0x8007_0037 | 0x8007_001F | 0xC00D_3EA2 | 0x8889_0004
        | 0xC00D_3E85 => {
            if opening {
                Error::new(Kind::NotFound, format!("The {noun} isn't connected (or was just unplugged) ({code})."))
            } else {
                Error::new(Kind::Gone, format!("The {noun} was unplugged or switched off while in use ({code})."))
            }
        }
        // MF_E_INVALIDMEDIATYPE, MF_E_TOPO_CODEC_NOT_FOUND, MF_E_INVALIDREQUEST, MF_E_NO_MORE_TYPES, AUDCLNT_E_UNSUPPORTED_FORMAT
        0xC00D_36B4 | 0xC00D_5212 | 0xC00D_36B2 | 0xC00D_36B9 | 0x8889_0008 => {
            Error::new(Kind::Format, format!("The {noun} refused that format ({doing}: {code})."))
        }
        _ => Error::new(Kind::Device, format!("The {noun} failed ({doing}: {code}).")),
    }
}

/// Seconds on the performance counter: the clock camera frames and microphone sound are timed on.
pub fn clock() -> f64 {
    qpc_seconds()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn a_refusal_names_the_privacy_switch_that_is_off() {
        // the control: every switch on, so a refusal is Windows' own, not the privacy settings
        let on = [s("Allow"), s("Allow"), s("Allow")];
        let e = plain(What::Camera, E_ACCESSDENIED, "opening", true, || on.clone());
        assert_eq!(e.kind, Kind::Denied);
        assert!(!e.text.contains("privacy"), "{}", e.text);
        // each switch off in turn
        for (i, words) in [(0, "turned off in Windows' privacy"), (1, "Let desktop apps access your camera"), (2, "for this PC")] {
            let mut sw = on.clone();
            sw[i] = s("Deny");
            let e = plain(What::Camera, E_ACCESSDENIED, "opening", true, || sw.clone());
            assert_eq!((e.kind, e.code()), (Kind::Denied, RP_E_DENIED));
            assert!(e.text.contains(words) && e.text.contains("never changes it"), "{}", e.text);
        }
        let mic = plain(What::Microphone, E_ACCESSDENIED, "opening", true, || [s("Deny"), None, None]);
        assert!(mic.text.contains("Privacy & security > Microphone"), "{}", mic.text);
        // switches absent count as on
        assert_eq!(access_off(What::Camera, &[None, None, None]), None);
    }

    #[test]
    fn device_errors_read_as_busy_gone_not_found_and_format() {
        let none = || [None, None, None];
        assert_eq!(plain(What::Camera, 0xC00D_3EA3u32 as i32, "reading", false, none).kind, Kind::Busy);
        assert_eq!(plain(What::Camera, 0xC00D_3704u32 as i32, "starting", true, none).kind, Kind::Busy);
        assert_eq!(plain(What::Microphone, 0x8889_000Au32 as i32, "opening", true, none).kind, Kind::Busy);
        // the same "invalidated" is a missing device when opening and an unplugged one while running
        let invalid = 0xC00D_3EA2u32 as i32;
        assert_eq!(plain(What::Camera, invalid, "opening", true, none).kind, Kind::NotFound);
        assert_eq!(plain(What::Camera, 0x8007_007Bu32 as i32, "opening", true, none).kind, Kind::NotFound);
        let gone = plain(What::Camera, invalid, "reading", false, none);
        assert_eq!((gone.kind, gone.code()), (Kind::Gone, RP_E_GONE));
        assert!(gone.text.contains("unplugged"));
        assert_eq!(plain(What::Camera, 0xC00D_36B4u32 as i32, "setting the format", true, none).kind, Kind::Format);
        let other = plain(What::Camera, 0x8000_4005u32 as i32, "reading", false, none);
        assert_eq!((other.kind, other.code()), (Kind::Device, RP_E_DEVICE));
        assert!(other.text.contains("0x80004005"));
    }
}
