//! Block sources: where a disc's sectors come from. A source gives whole sectors of 2,048 octets by number and says
//! how many there are; nothing else is ever asked of it. reelport has three (an image file, a drive or volume read as
//! raw sectors, and a host's callbacks through the C interface); a folder laid out as files needs none.

use std::ffi::{c_char, c_void, CStr};
use std::fs::File;
use std::path::Path;

use crate::elsewhere::ReadAt;

/// Octets in a sector.
pub const SECTOR: usize = 2048;
/// The most sectors asked of a source in one call (512 KiB).
pub const MOST: usize = 256;

/// Sectors by number. `read` fills all of `buf` (a whole number of sectors, at most MOST) or fails; a failure's text
/// names the sector. Calls for one source never overlap.
pub trait BlockSource: Send {
    /// How many sectors the medium has.
    fn sectors(&self) -> u64;
    /// Fills `buf` with the sectors from `sector` on.
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String>;
    /// "image", "drive" or "host".
    fn kind(&self) -> &'static str;
    /// What it reads (a path, a device), for errors.
    fn name(&self) -> &str;
}

/// Reads `buf.len() / SECTOR` sectors from `sector` on, in calls of at most MOST, after checking they are on the
/// medium. Every read in reelport goes through here.
pub fn fetch(src: &mut dyn BlockSource, sector: u64, buf: &mut [u8]) -> Result<(), String> {
    if !buf.len().is_multiple_of(SECTOR) {
        return Err(format!("a read of {} octets is not a whole number of sectors", buf.len()));
    }
    let count = (buf.len() / SECTOR) as u64;
    let total = src.sectors();
    match sector.checked_add(count) {
        Some(end) if end <= total => {}
        _ => return Err(format!("sector {} is past the end of the disc ({total} sectors)", sector.max(total))),
    }
    for (k, chunk) in buf.chunks_mut(MOST * SECTOR).enumerate() {
        src.read(sector + (k * MOST) as u64, chunk)?;
    }
    Ok(())
}

// ---- an image file ----------------------------------------------------------------------------------------------
/// A disc image file (.iso): sector n at octet n * 2048. Octets past the last whole sector are not read.
pub struct ImageFile {
    file: File,
    sectors: u64,
    name: String,
}

impl ImageFile {
    pub fn open(path: &Path) -> Result<ImageFile, String> {
        let file = File::open(path).map_err(|e| format!("can't open {}: {e}", path.display()))?;
        let len = file.metadata().map_err(|e| format!("can't read {}: {e}", path.display()))?.len();
        Ok(ImageFile { file, sectors: len / SECTOR as u64, name: path.display().to_string() })
    }
}

impl BlockSource for ImageFile {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let at = sector * SECTOR as u64;
        let mut done = 0;
        while done < buf.len() {
            match self.file.read_there(&mut buf[done..], at + done as u64) {
                Ok(0) => return Err(format!("short read at sector {} of {}", sector + (done / SECTOR) as u64, self.name)),
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("can't read sector {} of {}: {e}", sector + (done / SECTOR) as u64, self.name)),
            }
        }
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "image"
    }

    fn name(&self) -> &str {
        &self.name
    }
}

// ---- a drive -------------------------------------------------------------------------------------------------------
windows_api! {
    #[link(name = "kernel32")]
    extern "system" {
        fn DeviceIoControl(device: isize, code: u32, inp: *const c_void, inp_len: u32, out: *mut c_void, out_len: u32, returned: *mut u32, overlapped: *mut c_void) -> i32;
    }
}

const IOCTL_DISK_GET_LENGTH_INFO: u32 = 0x0007_405C;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const FSCTL_ALLOW_EXTENDED_DASD_IO: u32 = 0x0009_0083;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;

/// A drive or volume (`\\.\X:`, `\\?\Volume{...}`, `\\.\CdRom0`; `/dev/sr0` on Linux, `/dev/rdisk4` on a Mac) read as raw sectors with Windows' own file calls,
/// unbuffered: every read starts and ends on the device's sector size, into a buffer aligned to the page.
pub struct Drive {
    file: File,
    sectors: u64,
    /// The device's own sector size (2,048 for optical drives).
    unit: usize,
    /// An aligned window into `bounce` for reads.
    bounce: Vec<u8>,
    name: String,
}

/// Whether `path` names a device rather than a file or folder: `\\.\` or `\\?\` with no backslash after it
/// (`\\?\Volume{...}\` with its trailing backslash is the volume's root folder, read through its file system).
pub fn is_device(path: &str) -> bool {
    if cfg!(not(windows)) {
        return path.starts_with("/dev/");
    }
    let rest = path.strip_prefix(r"\\.\").or_else(|| path.strip_prefix(r"\\?\"));
    rest.is_some_and(|r| !r.is_empty() && !r.contains(['\\', '/']))
}

impl Drive {
    #[cfg(not(windows))]
    pub fn open(path: &str) -> Result<Drive, String> {
        use std::io::{Seek, SeekFrom};
        let mut file = File::open(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => format!("this user may not read {path} as raw sectors (access denied)"),
            _ => format!("can't open the drive {path}: {e}"),
        })?;
        let len = file.seek(SeekFrom::End(0)).map_err(|e| format!("can't learn the size of {path}: {e}"))?;
        if len == 0 {
            return Err(format!("can't learn the size of {path} (no disc in it?)"));
        }
        Ok(Drive { file, sectors: len / SECTOR as u64, unit: SECTOR, bounce: vec![0; MOST * SECTOR + 3 * 4096], name: path.to_string() })
    }

    #[cfg(windows)]
    pub fn open(path: &str) -> Result<Drive, String> {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
            .map_err(|e| {
                if e.raw_os_error() == Some(5) {
                    format!("Windows refused to read {path} as raw sectors (access denied)")
                } else {
                    format!("can't open the drive {path}: {e}")
                }
            })?;
        let h = file.as_raw_handle() as isize;
        let mut ret = 0u32;
        // reads up to the device's end, not only as far as a mounted file system says it reaches
        unsafe { DeviceIoControl(h, FSCTL_ALLOW_EXTENDED_DASD_IO, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut ret, std::ptr::null_mut()) };
        let mut geo = [0u8; 256];
        let unit = if unsafe { DeviceIoControl(h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, std::ptr::null(), 0, geo.as_mut_ptr() as *mut c_void, geo.len() as u32, &mut ret, std::ptr::null_mut()) } != 0 && ret >= 32 {
            // DISK_GEOMETRY_EX: Geometry (Cylinders i64, MediaType u32, TracksPerCylinder, SectorsPerTrack,
            // BytesPerSector) then DiskSize i64
            u32::from_le_bytes(geo[20..24].try_into().unwrap()) as usize
        } else {
            SECTOR
        };
        let unit = if unit == 0 || unit > 65536 || !unit.is_power_of_two() { SECTOR } else { unit };
        let mut len = 0i64;
        let ok = unsafe { DeviceIoControl(h, IOCTL_DISK_GET_LENGTH_INFO, std::ptr::null(), 0, &mut len as *mut i64 as *mut c_void, 8, &mut ret, std::ptr::null_mut()) } != 0;
        if !ok {
            if ret >= 32 && u32::from_le_bytes(geo[20..24].try_into().unwrap()) != 0 {
                len = i64::from_le_bytes(geo[24..32].try_into().unwrap());
            } else {
                return Err(format!("can't learn the size of {path}: {}", std::io::Error::last_os_error()));
            }
        }
        let span = MOST * SECTOR + 2 * unit.max(4096);
        Ok(Drive { file, sectors: len.max(0) as u64 / SECTOR as u64, unit, bounce: vec![0; span + 4096], name: path.to_string() })
    }
}

impl BlockSource for Drive {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let at = sector * SECTOR as u64;
        let unit = self.unit as u64;
        let start = at / unit * unit;
        let end = (at + buf.len() as u64).div_ceil(unit) * unit;
        let span = (end - start) as usize;
        let align = self.bounce.as_ptr().align_offset(4096.max(self.unit));
        if align + span > self.bounce.len() {
            return Err(format!("a read of {} sectors is too long for the drive's buffer", buf.len() / SECTOR));
        }
        let window = &mut self.bounce[align..align + span];
        let mut done = 0;
        while done < span {
            match self.file.read_there(&mut window[done..], start + done as u64) {
                Ok(0) => return Err(format!("short read at sector {} of {}", (start + done as u64) / SECTOR as u64, self.name)),
                Ok(n) if n % self.unit != 0 => return Err(format!("short read at sector {} of {}", (start + (done + n) as u64) / SECTOR as u64, self.name)),
                Ok(n) => done += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("can't read sector {} of {}: {e}", (start + done as u64) / SECTOR as u64, self.name)),
            }
        }
        let skip = (at - start) as usize;
        buf.copy_from_slice(&window[skip..skip + buf.len()]);
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "drive"
    }

    fn name(&self) -> &str {
        &self.name
    }
}

// ---- the host's callbacks --------------------------------------------------------------------------------------
/// `rp_block_source` in reelport.h.
#[repr(C)]
pub struct RpBlockSource {
    /// sizeof(rp_block_source).
    pub size: u32,
    pub reserved: u32,
    pub ctx: *mut c_void,
    pub sectors: u64,
    /// Fills count * 2,048 octets from `sector` on; returns the sectors read (count when all were), negative on an
    /// error.
    pub read: Option<unsafe extern "C" fn(ctx: *mut c_void, sector: u64, count: u32, buf: *mut u8) -> i32>,
    /// Called once, when reelport is done with the source (may be null).
    pub close: Option<unsafe extern "C" fn(ctx: *mut c_void)>,
    /// UTF-8, for errors (may be null).
    pub name: *const c_char,
}

/// A block source the host supplies. Its close is called exactly once, when this is dropped.
pub struct Host {
    ctx: usize,
    sectors: u64,
    read: unsafe extern "C" fn(*mut c_void, u64, u32, *mut u8) -> i32,
    close: Option<unsafe extern "C" fn(*mut c_void)>,
    name: String,
}

// The host promises its callbacks may be called from any thread, one call at a time (reelport.h).
unsafe impl Send for Host {}

impl Host {
    /// Takes the host's source; Err when it lacks a read callback or a size (close is still called then).
    ///
    /// # Safety
    /// `src` is null or points at an rp_block_source whose fields are as reelport.h says.
    pub unsafe fn take(src: *const RpBlockSource) -> Result<Host, String> {
        if src.is_null() {
            return Err("no block source".into());
        }
        let s = &*src;
        let n = (s.size as usize).min(std::mem::size_of::<RpBlockSource>());
        let field = |off: usize, len: usize| off + len <= n;
        let close = if field(std::mem::offset_of!(RpBlockSource, close), 8) { s.close } else { None };
        let name = if field(std::mem::offset_of!(RpBlockSource, name), 8) && !s.name.is_null() {
            CStr::from_ptr(s.name).to_string_lossy().chars().take(260).collect()
        } else {
            "the host's source".to_string()
        };
        let read = if field(std::mem::offset_of!(RpBlockSource, read), 8) { s.read } else { None };
        let Some(read) = read else {
            if let Some(c) = close {
                c(s.ctx);
            }
            return Err("the block source has no read callback (or its size field is too small)".into());
        };
        Ok(Host { ctx: s.ctx as usize, sectors: s.sectors, read, close, name })
    }
}

impl BlockSource for Host {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let count = buf.len() / SECTOR;
        let got = unsafe { (self.read)(self.ctx as *mut c_void, sector, count as u32, buf.as_mut_ptr()) };
        if got == count as i32 {
            Ok(())
        } else if got < 0 {
            Err(format!("{} failed to read sector {sector} (it returned {got})", self.name))
        } else {
            Err(format!("short read at sector {}: {} gave {got} of {count} sectors", sector + got.max(0) as u64, self.name))
        }
    }

    fn kind(&self) -> &'static str {
        "host"
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(c) = self.close.take() {
            unsafe { c(self.ctx as *mut c_void) };
        }
    }
}

/// Sectors kept in memory (tests, and sources made in code).
pub struct Memory {
    pub data: Vec<u8>,
    pub name: String,
}

impl BlockSource for Memory {
    fn sectors(&self) -> u64 {
        (self.data.len() / SECTOR) as u64
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let at = sector as usize * SECTOR;
        let src = self.data.get(at..at + buf.len()).ok_or_else(|| format!("short read at sector {sector} of {}", self.name))?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "memory"
    }

    fn name(&self) -> &str {
        &self.name
    }
}
