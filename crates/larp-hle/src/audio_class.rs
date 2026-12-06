//! Windows' "Pro Audio" multimedia class (MMCSS) for our sound threads.
//!
//! On a PC whose cores are all busy, our XMA decoder thread competes with dozens
//! of ordinary threads and can deliver decoded sound late. Registering it in
//! Windows' "Pro Audio" MMCSS class (`avrt.dll`) keeps audio delivery smooth
//! under heavy CPU load.
//!
//! `LARP_AUDIO_MMCSS=0` opts out; a host without `avrt.dll` (e.g. Wine) or one
//! that refuses the class keeps the thread priority it had.

use std::sync::OnceLock;

/// Whether our sound threads join Windows' "Pro Audio" MMCSS class
/// (`LARP_AUDIO_MMCSS=0`: off). Default on outside unit tests.
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !cfg!(test) && asked(std::env::var("LARP_AUDIO_MMCSS").ok().as_deref());
        tracing::info!(
            on,
            "sound threads: Windows' Pro Audio class (LARP_AUDIO_MMCSS)"
        );
        on
    })
}

/// Switch parsing apart from the environment: on unless `0`.
fn asked(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

/// Guard for a thread placed in Windows' "Pro Audio" MMCSS class; dropping it
/// reverts the registration on the same thread.
#[must_use = "the thread leaves Windows' Pro Audio class when this drops"]
pub(crate) struct InClass {
    #[cfg(windows)]
    handle: isize,
}

impl Drop for InClass {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(avrt) = avrt::functions() {
            // SAFETY: the handle this thread got from
            // `AvSetMmThreadCharacteristicsW`, reverted on the same thread.
            unsafe { (avrt.revert)(self.handle as *mut _) };
        }
    }
}

/// Places the calling thread in Windows' "Pro Audio" MMCSS class.
/// Returns `None` when disabled, in unit tests, or if Windows refused.
pub(crate) fn join() -> Option<InClass> {
    if !enabled() {
        return None;
    }
    #[cfg(windows)]
    {
        let name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
        let mut task_index = 0u32;
        // SAFETY: a NUL-terminated task name and an output for its index.
        let handle = unsafe { (avrt::functions()?.set)(name.as_ptr(), &mut task_index) };
        if handle.is_null() {
            tracing::debug!(
                error = %std::io::Error::last_os_error(),
                "sound thread: Windows refused its Pro Audio class"
            );
            return None;
        }
        // SAFETY: the current thread's id.
        let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        tracing::info!(
            thread,
            task_index,
            "sound thread: in Windows' Pro Audio class (MMCSS)"
        );
        Some(InClass {
            handle: handle as isize,
        })
    }
    #[cfg(not(windows))]
    None
}

/// `avrt.dll`'s MMCSS entry points, loaded dynamically so hosts without it keep running.
#[cfg(windows)]
mod avrt {
    use std::ffi::CStr;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    pub(super) type Set = unsafe extern "system" fn(*const u16, *mut u32) -> HANDLE;
    pub(super) type Revert = unsafe extern "system" fn(HANDLE) -> i32;

    pub(super) struct Avrt {
        pub(super) set: Set,
        pub(super) revert: Revert,
    }

    pub(super) fn functions() -> Option<&'static Avrt> {
        static AVRT: OnceLock<Option<Avrt>> = OnceLock::new();
        AVRT.get_or_init(|| {
            let name: Vec<u16> = "avrt.dll\0".encode_utf16().collect();
            // SAFETY: a NUL-terminated DLL name; the host's search path.
            let module = unsafe { LoadLibraryW(name.as_ptr()) };
            if module.is_null() {
                tracing::debug!(
                    error = %std::io::Error::last_os_error(),
                    "sound threads: no avrt.dll"
                );
                return None;
            }
            let find = |name: &CStr| {
                // SAFETY: a loaded module and a NUL-terminated export name.
                unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            };
            let set = find(c"AvSetMmThreadCharacteristicsW")?;
            let revert = find(c"AvRevertMmThreadCharacteristics")?;
            // SAFETY: declared signatures from avrt.h; avrt.dll stays loaded for the process.
            let set: Set = unsafe { std::mem::transmute(set) };
            let revert: Revert = unsafe { std::mem::transmute(revert) };
            Some(Avrt { set, revert })
        })
        .as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::asked;

    #[test]
    fn switch_reads_on_unless_zero() {
        assert!(asked(None));
        assert!(asked(Some("1")));
        assert!(asked(Some("true")));
        assert!(asked(Some("")));
        assert!(!asked(Some("0")));
        assert!(!asked(Some(" 0 ")));
    }
}
