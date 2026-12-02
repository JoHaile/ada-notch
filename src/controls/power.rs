//! Power scheme (energy saver) and keep-awake toggles.

use std::sync::Mutex;

use windows::Win32::System::Power::{PowerGetActiveScheme, PowerSetActiveScheme, SetThreadExecutionState};
use windows::Win32::System::SystemServices::{GUID_MAX_POWER_SAVINGS, GUID_TYPICAL_POWER_SAVINGS};
use windows::Win32::Foundation::LocalFree;
use windows::core::GUID;

/// The scheme that was active before Energy saver was switched on, so turning
/// it off restores the user's own plan instead of always jumping to Balanced.
static PREVIOUS: Mutex<Option<GUID>> = Mutex::new(None);

fn active_scheme() -> Option<GUID> {
    let mut ptr: *mut GUID = std::ptr::null_mut();
    unsafe {
        if PowerGetActiveScheme(None, &mut ptr).is_ok() && !ptr.is_null() {
            let g = *ptr;
            let _ = LocalFree(windows::Win32::Foundation::HLOCAL(ptr as _));
            return Some(g);
        }
    }
    None
}

fn apply(scheme: GUID) {
    unsafe {
        let _ = PowerSetActiveScheme(None, Some(&scheme as *const GUID));
    }
}

pub fn energy_saver_on() -> bool {
    active_scheme().is_some_and(|g| g == GUID_MAX_POWER_SAVINGS)
}

pub fn set_energy_saver(on: bool) {
    if on {
        // Remember the current plan (unless it already is Power saver).
        if let Some(current) = active_scheme().filter(|g| *g != GUID_MAX_POWER_SAVINGS) {
            if let Ok(mut previous) = PREVIOUS.lock() {
                *previous = Some(current);
            }
        }
        apply(GUID_MAX_POWER_SAVINGS);
    } else {
        let previous = PREVIOUS.lock().ok().and_then(|mut p| p.take());
        apply(previous.unwrap_or(GUID_TYPICAL_POWER_SAVINGS));
    }
}

pub fn keep_awake(on: bool) {
    use windows::Win32::System::Power::EXECUTION_STATE;
    const ES_CONTINUOUS: EXECUTION_STATE = EXECUTION_STATE(0x80000000);
    const ES_SYSTEM_REQUIRED: EXECUTION_STATE = EXECUTION_STATE(0x00000001);
    const ES_DISPLAY_REQUIRED: EXECUTION_STATE = EXECUTION_STATE(0x00000002);
    unsafe {
        if on {
            let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        } else {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}
