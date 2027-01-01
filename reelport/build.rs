//! Compiles the HLSL shaders to bytecode at build time with d3dcompiler_47.dll (part of Windows), so the
//! library loads ready-made bytecode and never compiles at run time. No SDK needed.

//! Built on a Mac or on Linux each shader is its own name: src/cpu3d draws what it says.

fn main() {
    #[cfg(windows)]
    shaders::compile();
    #[cfg(not(windows))]
    for name in ["nv12_vs", "nv12_ps", "visual_vs", "visual_ps", "overlay_vs", "overlay_ps", "compose_vs", "compose_ps", "planes_ps"] {
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
        std::fs::write(out.join(format!("{name}.cso")), name).unwrap();
    }
}

#[cfg(windows)]
mod shaders {
    use std::ffi::c_void;
    use std::path::PathBuf;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    type D3DCompile = unsafe extern "system" fn(
        src: *const c_void,
        len: usize,
        name: *const u8,
        defines: *const c_void,
        include: *const c_void,
        entry: *const u8,
        target: *const u8,
        flags1: u32,
        flags2: u32,
        code: *mut *mut c_void,
        errors: *mut *mut c_void,
    ) -> i32;

    const OPTIMIZATION_LEVEL3: u32 = 1 << 15;

    /// ID3DBlob: GetBufferPointer (3), GetBufferSize (4), Release (2).
    unsafe fn blob(p: *mut c_void) -> Vec<u8> {
        let vtbl = *(p as *const *const usize);
        let ptr: unsafe extern "system" fn(*mut c_void) -> *const u8 = std::mem::transmute(*vtbl.add(3));
        let size: unsafe extern "system" fn(*mut c_void) -> usize = std::mem::transmute(*vtbl.add(4));
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        let out = std::slice::from_raw_parts(ptr(p), size(p)).to_vec();
        release(p);
        out
    }

    pub fn compile() {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
        let name: Vec<u16> = "d3dcompiler_47.dll\0".encode_utf16().collect();
        // SAFETY: a system DLL loaded by name; D3DCompile is called with valid buffers and its blobs released
        unsafe {
            let module = LoadLibraryW(name.as_ptr());
            assert!(!module.is_null(), "d3dcompiler_47.dll not found (it ships with Windows 10 and 11)");
            let f = GetProcAddress(module, c"D3DCompile".as_ptr().cast());
            assert!(!f.is_null(), "D3DCompile not found in d3dcompiler_47.dll");
            let compile: D3DCompile = std::mem::transmute(f);
            // the video's NV12 conversion, the visualizer, subtitle overlays and the video editor's layers
            let light = manifest.join("shaders").join("light.hlsl");
            println!("cargo:rerun-if-changed={}", light.display());
            let light = std::fs::read(light).expect("a shader in shaders/");
            for (shader, stem) in [("nv12.hlsl\0", "nv12"), ("visual.hlsl\0", "visual"), ("overlay.hlsl\0", "overlay"), ("compose.hlsl\0", "compose"), ("planes.hlsl\0", "planes")] {
                let src_path = manifest.join("shaders").join(&shader[..shader.len() - 1]);
                println!("cargo:rerun-if-changed={}", src_path.display());
                let mut src = std::fs::read(&src_path).expect("a shader in shaders/");
                if matches!(stem, "nv12" | "compose") {
                    src.splice(0..0, light.iter().copied()); // what turns HDR into an ordinary screen's colours
                }
                for (entry, target, kind) in [("vs_main\0", "vs_4_0\0", "vs"), ("ps_main\0", "ps_4_0\0", "ps")] {
                    if stem == "planes" && kind == "vs" {
                        continue; // compose's
                    }
                    let (mut code, mut errors) = (std::ptr::null_mut(), std::ptr::null_mut());
                    let hr = compile(
                        src.as_ptr().cast(),
                        src.len(),
                        shader.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        entry.as_ptr(),
                        target.as_ptr(),
                        OPTIMIZATION_LEVEL3,
                        0,
                        &mut code,
                        &mut errors,
                    );
                    let message = if errors.is_null() { String::new() } else { String::from_utf8_lossy(&blob(errors)).into_owned() };
                    assert!(hr >= 0 && !code.is_null(), "{stem} {entry} failed to compile ({hr:#x}): {message}");
                    std::fs::write(out.join(format!("{stem}_{kind}.cso")), blob(code)).unwrap();
                }
            }
        }
    }
}
