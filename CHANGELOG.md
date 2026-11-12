# Changelog

## Unreleased

- New library: reelport.dll with a plain C interface (`rp_quickstart`, `rp_window`, `rp_is_open`, `rp_wait`, `rp_mark`, `rp_trace`, `rp_close`), usable from C, Rust and Python's ctypes.
- Start-up spike: `rp_quickstart` opens its own window, creates a Direct3D 11 device and a flip-model swap chain on its own threads and shows a video's first frame (from a raw NV12 file for now: no demuxing or decoding yet), scaled to fit.
- The window answers moves, resizes (it redraws), Space and Esc (closes) whatever the calling program is doing.
- Start-up trace: named moments in ms since process creation, from `rp_trace` or written to the file named by `REELPORT_TRACE`.
- `reelport-host.exe`: a small native program that starts the library first thing.
