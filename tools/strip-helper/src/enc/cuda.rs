//! Minimal CUDA driver API, loaded at run time (`nvcuda.dll` /
//! `libcuda.so.1`). Only what NVENC / NVDEC need: a context, pitched
//! device memory and 2D copies / fills. Struct layouts follow
//! `dynlink_cuda.h` (offsets verified against the header).

use libloading::Library;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub type CUresult = c_int;
pub type CUdevice = c_int;
pub type CUcontext = *mut c_void;
pub type CUdeviceptr = u64;

pub const CU_MEMORYTYPE_HOST: c_uint = 1;
pub const CU_MEMORYTYPE_DEVICE: c_uint = 2;

/// `CUDA_MEMCPY2D` (128 bytes).
#[repr(C)]
#[derive(Default)]
pub struct Memcpy2D {
    pub src_x_in_bytes: usize,
    pub src_y: usize,
    pub src_memory_type: c_uint,
    pub src_host: usize,
    pub src_device: CUdeviceptr,
    pub src_array: usize,
    pub src_pitch: usize,
    pub dst_x_in_bytes: usize,
    pub dst_y: usize,
    pub dst_memory_type: c_uint,
    pub dst_host: usize,
    pub dst_device: CUdeviceptr,
    pub dst_array: usize,
    pub dst_pitch: usize,
    pub width_in_bytes: usize,
    pub height: usize,
}

const _: () = assert!(std::mem::size_of::<Memcpy2D>() == 128);

#[allow(non_snake_case)]
pub struct Api {
    _lib: Library,
    pub cuInit: unsafe extern "system" fn(c_uint) -> CUresult,
    pub cuDeviceGetCount: unsafe extern "system" fn(*mut c_int) -> CUresult,
    pub cuDeviceGet: unsafe extern "system" fn(*mut CUdevice, c_int) -> CUresult,
    pub cuDeviceGetName: unsafe extern "system" fn(*mut c_char, c_int, CUdevice) -> CUresult,
    pub cuCtxCreate: unsafe extern "system" fn(*mut CUcontext, c_uint, CUdevice) -> CUresult,
    pub cuCtxDestroy: unsafe extern "system" fn(CUcontext) -> CUresult,
    pub cuCtxPushCurrent: unsafe extern "system" fn(CUcontext) -> CUresult,
    pub cuCtxPopCurrent: unsafe extern "system" fn(*mut CUcontext) -> CUresult,
    pub cuMemAllocPitch: unsafe extern "system" fn(*mut CUdeviceptr, *mut usize, usize, usize, c_uint) -> CUresult,
    pub cuMemFree: unsafe extern "system" fn(CUdeviceptr) -> CUresult,
    pub cuMemcpy2D: unsafe extern "system" fn(*const Memcpy2D) -> CUresult,
    pub cuMemsetD2D8: unsafe extern "system" fn(CUdeviceptr, usize, u8, usize, usize) -> CUresult,
    pub cuMemsetD2D16: unsafe extern "system" fn(CUdeviceptr, usize, u16, usize, usize) -> CUresult,
}

#[cfg(windows)]
const LIB: &str = "nvcuda.dll";
#[cfg(not(windows))]
const LIB: &str = "libcuda.so.1";

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        *$lib.get($name).map_err(|e| format!("{}: {e}", String::from_utf8_lossy(&$name[..$name.len() - 1])))?
    };
}

impl Api {
    fn load() -> Result<Api, String> {
        // SAFETY: loading the system CUDA driver; symbols are checked by name
        // and their signatures follow the CUDA driver API.
        unsafe {
            let lib = Library::new(LIB).map_err(|e| format!("CUDA driver not found ({LIB}): {e}"))?;
            let api = Api {
                cuInit: sym!(lib, b"cuInit\0"),
                cuDeviceGetCount: sym!(lib, b"cuDeviceGetCount\0"),
                cuDeviceGet: sym!(lib, b"cuDeviceGet\0"),
                cuDeviceGetName: sym!(lib, b"cuDeviceGetName\0"),
                cuCtxCreate: sym!(lib, b"cuCtxCreate_v2\0"),
                cuCtxDestroy: sym!(lib, b"cuCtxDestroy_v2\0"),
                cuCtxPushCurrent: sym!(lib, b"cuCtxPushCurrent_v2\0"),
                cuCtxPopCurrent: sym!(lib, b"cuCtxPopCurrent_v2\0"),
                cuMemAllocPitch: sym!(lib, b"cuMemAllocPitch_v2\0"),
                cuMemFree: sym!(lib, b"cuMemFree_v2\0"),
                cuMemcpy2D: sym!(lib, b"cuMemcpy2D_v2\0"),
                cuMemsetD2D8: sym!(lib, b"cuMemsetD2D8_v2\0"),
                cuMemsetD2D16: sym!(lib, b"cuMemsetD2D16_v2\0"),
                _lib: lib,
            };
            check((api.cuInit)(0), "cuInit")?;
            Ok(api)
        }
    }
}

/// The process-wide driver, loaded on first use.
pub fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref().map_err(|e| e.clone())
}

pub fn check(r: CUresult, what: &str) -> Result<(), String> {
    if r == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed (CUDA error {r})"))
    }
}

/// A CUDA context on device 0. All work on it goes through [`Context::with`],
/// which makes it current on the calling thread.
pub struct Context {
    pub api: &'static Api,
    ctx: CUcontext,
    pub device_name: String,
    lock: Mutex<()>,
    /// [`thread_tag`] of the thread inside [`Context::with`] (0: none).
    owner: AtomicU64,
}

/// A small unique number per thread (never 0).
fn thread_tag() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local!(static TAG: u64 = NEXT.fetch_add(1, Ordering::Relaxed));
    TAG.with(|t| *t)
}

// SAFETY: a CUcontext may be made current on any thread; `with` serialises use.
unsafe impl Send for Context {}
unsafe impl Sync for Context {}

impl Context {
    pub fn new() -> Result<Context, String> {
        let api = api()?;
        // SAFETY: plain driver calls with valid out-pointers.
        unsafe {
            let mut n = 0;
            check((api.cuDeviceGetCount)(&mut n), "cuDeviceGetCount")?;
            if n < 1 {
                return Err("no CUDA device".into());
            }
            let mut dev = 0;
            check((api.cuDeviceGet)(&mut dev, 0), "cuDeviceGet")?;
            let mut name = [0 as c_char; 128];
            let _ = (api.cuDeviceGetName)(name.as_mut_ptr(), name.len() as c_int, dev);
            let device_name = std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned();
            let mut ctx = std::ptr::null_mut();
            check((api.cuCtxCreate)(&mut ctx, 0, dev), "cuCtxCreate")?;
            let mut prev = std::ptr::null_mut();
            let _ = (api.cuCtxPopCurrent)(&mut prev);
            Ok(Context { api, ctx, device_name, lock: Mutex::new(()), owner: AtomicU64::new(0) })
        }
    }

    pub fn raw(&self) -> CUcontext {
        self.ctx
    }

    /// Run `f` with this context current. Re-entrant on the same thread
    /// (an encoder call inside a mapped decoder frame).
    pub fn with<T>(&self, f: impl FnOnce(&'static Api) -> T) -> Result<T, String> {
        let me = thread_tag();
        let nested = self.owner.load(Ordering::SeqCst) == me;
        let _g = if nested { None } else { Some(self.lock.lock().map_err(|_| "CUDA context lock poisoned".to_string())?) };
        if !nested {
            self.owner.store(me, Ordering::SeqCst);
        }
        // SAFETY: push/pop pair around `f` on this thread.
        let r = unsafe {
            match check((self.api.cuCtxPushCurrent)(self.ctx), "cuCtxPushCurrent") {
                Err(e) => Err(e),
                Ok(()) => {
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self.api)));
                    let mut prev = std::ptr::null_mut();
                    let _ = (self.api.cuCtxPopCurrent)(&mut prev);
                    r.map_err(|_| "panic inside CUDA call".to_string())
                }
            }
        };
        if !nested {
            self.owner.store(0, Ordering::SeqCst);
        }
        r
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the context was created by us and is no longer used.
        unsafe {
            let _ = (self.api.cuCtxDestroy)(self.ctx);
        }
    }
}

/// Pitched device memory holding one 4:2:0 picture (NV12 or P010), allocated
/// as `rows` = luma rows + chroma rows of `width_bytes`.
pub struct DeviceBuffer {
    pub ctx: Arc<Context>,
    pub ptr: CUdeviceptr,
    pub pitch: usize,
}

impl DeviceBuffer {
    pub fn new(ctx: Arc<Context>, width_bytes: usize, rows: usize) -> Result<Self, String> {
        let (mut ptr, mut pitch) = (0u64, 0usize);
        ctx.with(|api| unsafe { check((api.cuMemAllocPitch)(&mut ptr, &mut pitch, width_bytes, rows, 16), "cuMemAllocPitch") })??;
        Ok(DeviceBuffer { ctx, ptr, pitch })
    }
}

impl Drop for DeviceBuffer {
    fn drop(&mut self) {
        let ptr = self.ptr;
        let _ = self.ctx.with(|api| unsafe { (api.cuMemFree)(ptr) });
    }
}

/// Copy a 2D block between host and/or device memory (context must be current).
#[allow(clippy::too_many_arguments)]
pub fn copy_2d(api: &Api, src: (bool, u64, usize), dst: (bool, u64, usize), width_bytes: usize, height: usize) -> Result<(), String> {
    let mut c = Memcpy2D { width_in_bytes: width_bytes, height, ..Default::default() };
    let (src_dev, src_ptr, src_pitch) = src;
    let (dst_dev, dst_ptr, dst_pitch) = dst;
    c.src_pitch = src_pitch;
    c.dst_pitch = dst_pitch;
    if src_dev {
        c.src_memory_type = CU_MEMORYTYPE_DEVICE;
        c.src_device = src_ptr;
    } else {
        c.src_memory_type = CU_MEMORYTYPE_HOST;
        c.src_host = src_ptr as usize;
    }
    if dst_dev {
        c.dst_memory_type = CU_MEMORYTYPE_DEVICE;
        c.dst_device = dst_ptr;
    } else {
        c.dst_memory_type = CU_MEMORYTYPE_HOST;
        c.dst_host = dst_ptr as usize;
    }
    // SAFETY: caller guarantees both regions are valid for the copy.
    unsafe { check((api.cuMemcpy2D)(&c), "cuMemcpy2D") }
}
