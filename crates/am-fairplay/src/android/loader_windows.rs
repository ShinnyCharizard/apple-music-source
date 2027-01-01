//! Loads Apple's Android libraries into this process with libhybris-win
//! (<https://github.com/silentone12725/libhybris-win>), the Windows port of libhybris.

use super::windows::{self, GuestTls, commit_thread_stack};
use libloading::os::windows::{LOAD_WITH_ALTERED_SEARCH_PATH, Library};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;

/// Bionic's values on LP64.
const RTLD_NOW: c_int = 2;
const RTLD_GLOBAL: c_int = 0x100;

// The linker's own exports are host functions; what android_dlsym returns is guest code.
type DlOpen = unsafe extern "C" fn(*const c_char, c_int) -> *mut c_void;
type DlSym = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type DlError = unsafe extern "C" fn() -> *const c_char;
type UpdatePath = unsafe extern "C" fn(*const c_char);
type Hook = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void;
type SetHook = unsafe extern "C" fn(Hook);

/// Apple's libraries, loaded, and the Android linker's lookup into them.
pub struct Android {
    dlsym: DlSym,
    /// libstoreservicescore.so, libandroidappmusic.so and libCoreFP.so, searched in order.
    handles: [*mut c_void; 3],
}

// SAFETY: library handles are process-wide tokens; android_dlsym may be called from any thread.
unsafe impl Send for Android {}
// SAFETY: as above; nothing in Android is mutated after load.
unsafe impl Sync for Android {}

impl Android {
    /// Loads libhybris-core.dll from `core`, then Apple's libraries from `lib64`. Process-wide
    /// and permanent: libhybris cannot be unloaded. Call once.
    pub fn load(core: &Path, linker_dir: &Path, lib64: &Path) -> Result<Android, String> {
        windows::supported()?;
        commit_thread_stack();
        let lib64 = utf8(lib64)?;
        set_environment(utf8(linker_dir)?, lib64);

        // The flag finds the runtime DLLs that ship beside it.
        // SAFETY: libhybris-core.dll's initialisers only set up its own state; it stays loaded.
        let core_lib = unsafe { Library::load_with_flags(core, LOAD_WITH_ALTERED_SEARCH_PATH) }
            .map_err(|e| format!("cannot load {}: {e}", core.display()))?;
        // SAFETY: the types match libhybris's exports.
        let (dlopen, dlsym, dlerror, update_path, set_override) = unsafe {
            (
                export::<DlOpen>(&core_lib, b"android_dlopen\0")?,
                export::<DlSym>(&core_lib, b"android_dlsym\0")?,
                export::<DlError>(&core_lib, b"android_dlerror\0")?,
                export::<UpdatePath>(&core_lib, b"android_update_LD_LIBRARY_PATH\0")?,
                export::<SetHook>(&core_lib, b"hybris_set_hook_override\0")?,
            )
        };
        std::mem::forget(core_lib);
        // SAFETY: `hook` is a valid callback for the life of the process.
        unsafe { set_override(hook) };

        // Bionic's constructors read fs:[0] while they load, and Windows leaves fs at 0.
        let _tls = GuestTls::enter();

        // Android's search path is ':'-separated, so the drive letter has to go. The rest then
        // resolves against the current drive, which has to be the libraries' one.
        let here = std::env::current_dir().ok();
        if here.as_deref().and_then(|d| d.components().next())
            != Path::new(lib64).components().next()
        {
            std::env::set_current_dir(lib64)
                .map_err(|e| format!("cannot change to {lib64}: {e}"))?;
        }
        let search = match lib64.as_bytes() {
            [_, b':', ..] => &lib64[2..],
            _ => lib64,
        };
        let search = cstring(search)?;
        // SAFETY: a NUL-terminated path, copied by the linker.
        unsafe { update_path(search.as_ptr()) };

        let why = || {
            // SAFETY: android_dlerror returns NULL or a NUL-terminated message.
            let e = unsafe { dlerror() };
            if e.is_null() {
                "unknown error".to_owned()
            } else {
                // SAFETY: non-NULL and NUL-terminated.
                unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
            }
        };
        let open = |name: &str, flags: c_int| -> Result<*mut c_void, String> {
            let path = cstring(&format!("{lib64}\\{name}"))?;
            // SAFETY: a NUL-terminated path; android_dlopen returns NULL on failure.
            Ok(unsafe { dlopen(path.as_ptr(), flags) })
        };

        // Bionic's libc, libm and libdl are resolved by the linker itself: opening them by
        // name here crashes.
        let corefp = open("libCoreFP.so", RTLD_NOW | RTLD_GLOBAL)?;
        if corefp.is_null() {
            log::warn!("libCoreFP.so did not load: {}", why());
        }
        let ssc = open("libstoreservicescore.so", RTLD_NOW | RTLD_GLOBAL)?;
        if ssc.is_null() {
            return Err(format!("cannot load libstoreservicescore.so: {}", why()));
        }
        let apm = open("libandroidappmusic.so", RTLD_NOW | RTLD_GLOBAL)?;
        if apm.is_null() {
            return Err(format!("cannot load libandroidappmusic.so: {}", why()));
        }
        Ok(Android {
            dlsym,
            handles: [ssc, apm, corefp],
        })
    }

    /// The address of `name` in Apple's libraries, or an error naming it.
    pub fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        self.handles
            .iter()
            .filter(|h| !h.is_null())
            // SAFETY: a loaded library handle and a NUL-terminated name.
            .map(|&h| unsafe { (self.dlsym)(h, name.as_ptr()) })
            .find(|p| !p.is_null())
            .ok_or_else(|| {
                format!(
                    "Apple's libraries have no {}; reinstall the FairPlay libraries",
                    name.to_string_lossy()
                )
            })
    }
}

/// What libhybris-core and Bionic read from the environment. The C runtime keeps its own copy
/// of it, which `std::env::set_var` does not update, so this goes through the runtime.
fn set_environment(linker_dir: &str, lib64: &str) {
    windows::put_env("HYBRIS_LINKER_DIR", linker_dir);
    windows::put_env("HYBRIS_LD_LIBRARY_PATH", lib64);
    windows::put_env("HYBRIS_ANDROID_LIB64", lib64);
    // Resolve names through the system resolver, not Android's netd (as on Linux).
    windows::put_env("ANDROID_DNS_MODE", "local");
    // Bionic warns on every time-zone lookup without these. Neither holds tzdata.
    if std::env::var_os("ANDROID_ROOT").is_none() {
        windows::put_env("ANDROID_ROOT", &format!("{lib64}\\.."));
    }
    if std::env::var_os("ANDROID_DATA").is_none() {
        windows::put_env("ANDROID_DATA", &format!("{lib64}\\..\\..\\data"));
    }
}

fn utf8(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("{} is not valid Unicode", path.display()))
}

fn cstring(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| format!("{s} contains a NUL byte"))
}

/// # Safety
/// `T` is the export's real function pointer type.
unsafe fn export<T: Copy>(lib: &Library, name: &[u8]) -> Result<T, String> {
    // SAFETY: per the caller.
    unsafe { lib.get::<T>(name) }
        .map(|s| *s)
        .map_err(|e| format!("libhybris-core.dll: {e}"))
}

/// libhybris-win asks this before its own hooks. Name lookups are replaced, as on Linux, so
/// that unreachable CDN addresses are skipped.
unsafe extern "C" fn hook(symbol: *const c_char, _requester: *const c_char) -> *mut c_void {
    if symbol.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: libhybris passes a NUL-terminated symbol name.
    match unsafe { CStr::from_ptr(symbol) }.to_bytes() {
        b"getaddrinfo" => super::dns::getaddrinfo as *mut c_void,
        b"freeaddrinfo" => super::dns::freeaddrinfo as *mut c_void,
        _ => std::ptr::null_mut(),
    }
}
