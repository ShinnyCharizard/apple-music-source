//! What running Apple's Android code needs from Windows that Linux gives for free.

use std::cell::Cell;
use std::ffi::{CString, c_char, c_int, c_void};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn IsProcessorFeaturePresent(feature: u32) -> i32;
    fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    fn SetThreadStackGuarantee(bytes: *mut u32) -> i32;
}

unsafe extern "C" {
    fn _putenv_s(name: *const c_char, value: *const c_char) -> c_int;
}

/// rdfsbase/wrfsbase fault on a CPU without FSGSBASE and on a Windows that has not enabled it
/// (before 10 version 1709).
pub fn supported() -> Result<(), String> {
    const PF_RDWRFSGSBASE_AVAILABLE: u32 = 22;
    // SAFETY: takes a number, returns a flag.
    if unsafe { IsProcessorFeaturePresent(PF_RDWRFSGSBASE_AVAILABLE) } == 0 {
        return Err(
            "lossless needs Windows 10 version 1709 or later and a CPU with FSGSBASE".into(),
        );
    }
    Ok(())
}

pub(super) fn put_env(name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (CString::new(name), CString::new(value)) {
        // SAFETY: two NUL-terminated strings, copied by the runtime; called before Apple's
        // libraries exist.
        unsafe { _putenv_s(name.as_ptr(), value.as_ptr()) };
    }
}

/// Commits this thread's whole stack, once.
///
/// Windows commits a stack one page at a time through a guard page that must be touched in
/// order, and code built for Windows calls `__chkstk` before any large frame. Android code
/// does not: FairPlay opens frames of 100 KB and more and writes to the far end first, which
/// faults with no stack left for any handler.
pub fn commit_thread_stack() {
    thread_local!(static DONE: Cell<bool> = const { Cell::new(false) });
    if DONE.replace(true) {
        return;
    }
    let (mut low, mut high, mut guarantee) = (0usize, 0usize, 0u32);
    // SAFETY: out pointers to locals; a zero request only reads the current guarantee.
    unsafe {
        GetCurrentThreadStackLimits(&mut low, &mut high);
        SetThreadStackGuarantee(&mut guarantee);
    }
    // The guaranteed bytes and the lowest pages stay untouched, as the overflow guard.
    let stop = low + guarantee as usize + 4 * 0x1000;
    let here = 0u8;
    let mut page = (&raw const here) as usize & !0xfff;
    while page > stop + 0x1000 {
        page -= 0x1000;
        // SAFETY: a page of this thread's reserved stack, reached in order from the top.
        unsafe { std::ptr::read_volatile(page as *const u8) };
    }
}

/// A minimal Bionic TLS block under `fs` for the libraries' constructors. The thread's own
/// `fs` base comes back when this drops: the linker rewrites later TLS accesses itself.
pub(super) struct GuestTls {
    previous: u64,
}

#[repr(C, align(64))]
struct Slots([u64; 64]);

impl GuestTls {
    pub(super) fn enter() -> GuestTls {
        // Never freed: a constructor may keep the address. [0] is the block itself and [1]
        // the thread's pthread_t.
        let slots = Box::leak(Box::new(Slots([0; 64])));
        let thread = Box::leak(Box::new(Slots([0; 64])));
        slots.0[0] = slots.0.as_ptr() as u64;
        slots.0[1] = thread.0.as_ptr() as u64;
        let previous: u64;
        // SAFETY: `supported` was checked; Windows user code does not use fs.
        unsafe {
            std::arch::asm!("rdfsbase {}", out(reg) previous);
            std::arch::asm!("wrfsbase {}", in(reg) slots.0.as_ptr() as u64);
        }
        GuestTls { previous }
    }
}

impl Drop for GuestTls {
    fn drop(&mut self) {
        // SAFETY: restores the base read in `enter`.
        unsafe { std::arch::asm!("wrfsbase {}", in(reg) self.previous) };
    }
}

// ── Recovery from an abort inside Apple's code ──────────────────────────────────────────────
//
// guard.c does this on Linux with sigsetjmp. Windows has no equivalent that survives Android
// frames, which carry no unwind data, so the few registers a Windows function must preserve are
// saved here and restored by hand.

// am_guarded_call(body, ctx, slot): calls body(ctx). Returns 0 when it returned; 1 when
// am_abort_resume was given the value this call stored in `slot`.
std::arch::global_asm!(
    ".text",
    ".p2align 4",
    ".globl am_guarded_call",
    ".def am_guarded_call; .scl 2; .type 32; .endef",
    ".seh_proc am_guarded_call",
    "am_guarded_call:",
    "push rbp",
    ".seh_pushreg rbp",
    "push rbx",
    ".seh_pushreg rbx",
    "push rdi",
    ".seh_pushreg rdi",
    "push rsi",
    ".seh_pushreg rsi",
    "push r12",
    ".seh_pushreg r12",
    "push r13",
    ".seh_pushreg r13",
    "push r14",
    ".seh_pushreg r14",
    "push r15",
    ".seh_pushreg r15",
    "sub rsp, 168",
    ".seh_stackalloc 168",
    "movaps [rsp], xmm6",
    ".seh_savexmm xmm6, 0",
    "movaps [rsp + 16], xmm7",
    ".seh_savexmm xmm7, 16",
    "movaps [rsp + 32], xmm8",
    ".seh_savexmm xmm8, 32",
    "movaps [rsp + 48], xmm9",
    ".seh_savexmm xmm9, 48",
    "movaps [rsp + 64], xmm10",
    ".seh_savexmm xmm10, 64",
    "movaps [rsp + 80], xmm11",
    ".seh_savexmm xmm11, 80",
    "movaps [rsp + 96], xmm12",
    ".seh_savexmm xmm12, 96",
    "movaps [rsp + 112], xmm13",
    ".seh_savexmm xmm13, 112",
    "movaps [rsp + 128], xmm14",
    ".seh_savexmm xmm14, 128",
    "movaps [rsp + 144], xmm15",
    ".seh_savexmm xmm15, 144",
    ".seh_endprologue",
    "mov [r8], rsp",
    "mov rax, rcx",
    "mov rcx, rdx",
    "sub rsp, 32",
    "call rax",
    "add rsp, 32",
    "xor eax, eax",
    "2:",
    "movaps xmm6, [rsp]",
    "movaps xmm7, [rsp + 16]",
    "movaps xmm8, [rsp + 32]",
    "movaps xmm9, [rsp + 48]",
    "movaps xmm10, [rsp + 64]",
    "movaps xmm11, [rsp + 80]",
    "movaps xmm12, [rsp + 96]",
    "movaps xmm13, [rsp + 112]",
    "movaps xmm14, [rsp + 128]",
    "movaps xmm15, [rsp + 144]",
    "add rsp, 168",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rsi",
    "pop rdi",
    "pop rbx",
    "pop rbp",
    "ret",
    ".seh_endproc",
    ".globl am_abort_resume",
    "am_abort_resume:",
    "mov rsp, rcx",
    "mov eax, 1",
    "jmp 2b",
);

unsafe extern "C" {
    fn am_guarded_call(
        body: unsafe extern "C" fn(*mut c_void),
        ctx: *mut c_void,
        slot: *mut usize,
    ) -> c_int;
    fn am_abort_resume(saved: usize) -> !;
}

const SIGABRT: c_int = 22;

// The same C runtime (ucrtbase) that libhybris-win's `abort` runs in.
unsafe extern "C" {
    fn signal(signum: c_int, handler: usize) -> usize;
}

thread_local! {
    /// The innermost guarded call on this thread; 0 outside one.
    static INNERMOST: Cell<usize> = const { Cell::new(0) };
}

extern "C" fn on_abort(_signal: c_int) {
    let saved = INNERMOST.replace(0);
    if saved == 0 {
        // Outside any guard: returning lets abort() end the process.
        return;
    }
    // The runtime resets the handler before each call.
    // SAFETY: registers a handler with the right signature.
    unsafe {
        signal(SIGABRT, on_abort as extern "C" fn(c_int) as usize);
        am_abort_resume(saved)
    }
}

/// Calls `body(ctx)`; false when Apple's code aborted in it.
///
/// # Safety
/// `body` must take `ctx`, and hold nothing that needs dropping across its calls into Apple's
/// code.
pub(super) unsafe fn call_guarded(
    body: unsafe extern "C" fn(*mut c_void),
    ctx: *mut c_void,
) -> bool {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // SAFETY: as above.
        unsafe { signal(SIGABRT, on_abort as extern "C" fn(c_int) as usize) };
    });
    let outer = INNERMOST.get();
    // SAFETY: the slot lives as long as the thread, and per the caller for body and ctx.
    let aborted = INNERMOST.with(|slot| unsafe { am_guarded_call(body, ctx, slot.as_ptr()) }) != 0;
    INNERMOST.set(outer);
    !aborted
}

#[cfg(test)]
mod tests {
    use crate::android::guarded;

    unsafe extern "C" {
        fn abort() -> !;
    }

    #[test]
    fn an_abort_returns_to_the_innermost_guard_and_the_thread_goes_on() {
        let kept: Vec<u64> = (0..64).collect();
        let floats = [1.5f64, 2.5, 3.5].map(std::hint::black_box);
        for _ in 0..3 {
            // SAFETY: abort inside a guard, with nothing to drop in the closure.
            assert!(guarded(|| unsafe { abort() }).is_err());
        }
        let outer = guarded(|| {
            // SAFETY: as above.
            let inner = guarded(|| unsafe { abort() });
            inner.is_err()
        });
        assert!(matches!(outer, Ok(true)));
        assert_eq!(kept.iter().sum::<u64>(), 2016);
        assert_eq!(floats.iter().sum::<f64>(), 7.5);
        std::thread::spawn(|| {
            // SAFETY: as above.
            assert!(guarded(|| unsafe { abort() }).is_err());
        })
        .join()
        .unwrap();
    }
}
