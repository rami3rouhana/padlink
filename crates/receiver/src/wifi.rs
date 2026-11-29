//! Keeps the PC's Wi-Fi card on its channel while controllers are connected.
//!
//! A Wi-Fi card regularly leaves its channel to look for other networks, and
//! nothing gets through while it is away. On the laptop this was measured on
//! (Intel BE200) every packet was held for about 110 ms, twice a minute.
//! Windows has two switches per adapter for programs that stream: background
//! scanning off and "media streaming mode" on. With both set, those hold-ups
//! shrank to about 45 ms.
//!
//! The switches need no administrator rights and belong to the program that set
//! them: Windows undoes them by itself when that program lets go or ends. An
//! adapter also forgets them when it reconnects, so they are looked at again
//! every few seconds for as long as a controller is connected.
//!
//! Only on Windows; elsewhere this does nothing.

use crate::status::Status;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};

/// Where the engine says whether controllers are connected right now.
pub struct Streaming(Arc<AtomicBool>);

impl Streaming {
    /// Starts looking after the Wi-Fi adapters, in the background so that the
    /// packet loop never waits for Windows. Nothing is touched before `want(true)`.
    pub fn start(status: &Status) -> Streaming {
        let wanted = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        {
            let (wanted, status) = (wanted.clone(), status.clone());
            std::thread::spawn(move || wlan::run(&wanted, &status));
        }
        #[cfg(not(windows))]
        let _ = status;
        Streaming(wanted)
    }

    pub fn want(&self, on: bool) {
        self.0.store(on, Ordering::Relaxed);
    }
}

/// How often the switches are looked at while controllers are connected.
#[cfg(any(windows, test))]
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// How long the switches stay after the last controller left, so that one
/// dropping out for a moment does not bring the scans back.
#[cfg(any(windows, test))]
const LINGER: Duration = Duration::from_secs(30);

#[cfg(any(windows, test))]
#[derive(PartialEq, Debug)]
enum Step {
    /// Set the switches where they are not set.
    Apply,
    /// Leave everything as it is.
    Hold,
    /// Let go, which makes Windows undo the switches.
    Release,
}

/// Decides what to do each time the background thread wakes up.
#[cfg(any(windows, test))]
#[derive(Default)]
struct Plan {
    wanted_at: Option<Instant>,
    applied_at: Option<Instant>,
}

#[cfg(any(windows, test))]
impl Plan {
    fn step(&mut self, wanted: bool, now: Instant) -> Step {
        if wanted {
            self.wanted_at = Some(now);
            if self.applied_at.is_some_and(|t| now.duration_since(t) < LOOK_EVERY) {
                return Step::Hold;
            }
            self.applied_at = Some(now);
            return Step::Apply;
        }
        if self.wanted_at.is_some_and(|t| now.duration_since(t) < LINGER) {
            return Step::Hold;
        }
        (self.wanted_at, self.applied_at) = (None, None);
        Step::Release
    }
}

#[cfg(windows)]
mod wlan {
    use super::{Plan, Step};
    use crate::status::Status;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

    // From wlanapi.h.
    const CLIENT_VERSION: u32 = 2;
    const OP_BACKGROUND_SCAN: u32 = 2;
    const OP_STREAMING_MODE: u32 = 3;
    const STATE_CONNECTED: u32 = 1;

    #[repr(C)]
    struct InterfaceInfo {
        guid: GUID,
        description: [u16; 256],
        state: u32,
    }

    #[repr(C)]
    struct InterfaceList {
        count: u32,
        index: u32,
        /// `count` of them.
        items: [InterfaceInfo; 1],
    }

    const _: () = assert!(std::mem::size_of::<InterfaceInfo>() == 532);
    const _: () = assert!(std::mem::offset_of!(InterfaceList, items) == 8);

    /// The Wi-Fi functions of Windows. They are looked up at run time: a Windows
    /// without the Wi-Fi feature has no such library, and a program that names
    /// it outright would not start there at all.
    struct Api {
        open: unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32,
        close: unsafe extern "system" fn(HANDLE, *const c_void) -> u32,
        enumerate: unsafe extern "system" fn(HANDLE, *const c_void, *mut *mut InterfaceList) -> u32,
        query: unsafe extern "system" fn(HANDLE, *const GUID, u32, *const c_void, *mut u32, *mut *mut c_void, *mut u32) -> u32,
        set: unsafe extern "system" fn(HANDLE, *const GUID, u32, u32, *const c_void, *const c_void) -> u32,
        free: unsafe extern "system" fn(*mut c_void),
    }

    impl Api {
        fn load() -> Option<Api> {
            let name: Vec<u16> = "wlanapi.dll\0".encode_utf16().collect();
            unsafe {
                let dll = LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
                if dll.is_null() {
                    return None;
                }
                macro_rules! function {
                    ($name:literal) => {
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(GetProcAddress(
                            dll,
                            concat!($name, "\0").as_ptr(),
                        )?)
                    };
                }
                Some(Api {
                    open: function!("WlanOpenHandle"),
                    close: function!("WlanCloseHandle"),
                    enumerate: function!("WlanEnumInterfaces"),
                    query: function!("WlanQueryInterface"),
                    set: function!("WlanSetInterface"),
                    free: function!("WlanFreeMemory"),
                })
            }
        }
    }

    /// An open line to the Wi-Fi service. What was set through it lasts until
    /// it is dropped.
    struct Session<'a> {
        api: &'a Api,
        handle: HANDLE,
    }

    impl<'a> Session<'a> {
        /// `None` when the Wi-Fi service is not running: a PC without Wi-Fi.
        fn open(api: &'a Api) -> Option<Session<'a>> {
            let (mut version, mut handle) = (0u32, null_mut());
            if unsafe { (api.open)(CLIENT_VERSION, null(), &mut version, &mut handle) } != 0 {
                return None;
            }
            Some(Session { api, handle })
        }

        /// Sets both switches on every connected adapter. Returns how many
        /// adapters needed it, or `None` when the Wi-Fi service stopped answering.
        fn apply(&self) -> Option<usize> {
            unsafe {
                let mut list: *mut InterfaceList = null_mut();
                if (self.api.enumerate)(self.handle, null(), &mut list) != 0 || list.is_null() {
                    return None;
                }
                let first = std::ptr::addr_of!((*list).items) as *const InterfaceInfo;
                let adapters = std::slice::from_raw_parts(first, (*list).count as usize);
                let changed = adapters
                    .iter()
                    .filter(|a| a.state == STATE_CONNECTED)
                    // `|`, not `||`: the second switch is set whatever became of the first.
                    .filter(|a| self.ensure(&a.guid, OP_BACKGROUND_SCAN, false) | self.ensure(&a.guid, OP_STREAMING_MODE, true))
                    .count();
                (self.api.free)(list as *mut c_void);
                Some(changed)
            }
        }

        /// True when the switch stood the other way and the adapter took the change.
        unsafe fn ensure(&self, adapter: &GUID, switch: u32, on: bool) -> bool {
            if self.read(adapter, switch) == Some(on) {
                return false;
            }
            let value = on as i32;
            (self.api.set)(self.handle, adapter, switch, 4, &value as *const i32 as *const c_void, null()) == 0
        }

        unsafe fn read(&self, adapter: &GUID, switch: u32) -> Option<bool> {
            let (mut size, mut data, mut kind) = (0u32, null_mut::<c_void>(), 0u32);
            if (self.api.query)(self.handle, adapter, switch, null(), &mut size, &mut data, &mut kind) != 0 || data.is_null() {
                return None;
            }
            let value = (size >= 4).then(|| *(data as *const i32) != 0);
            (self.api.free)(data);
            value
        }
    }

    impl Drop for Session<'_> {
        fn drop(&mut self) {
            unsafe { (self.api.close)(self.handle, null()) };
        }
    }

    pub fn run(wanted: &AtomicBool, status: &Status) {
        let Some(api) = Api::load() else { return };
        let mut plan = Plan::default();
        let mut session: Option<Session> = None;
        let mut told = false;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            match plan.step(wanted.load(Ordering::Relaxed), Instant::now()) {
                Step::Hold => {}
                Step::Release => session = None,
                Step::Apply => {
                    if session.is_none() {
                        session = Session::open(&api);
                    }
                    match session.as_ref().map(Session::apply) {
                        Some(Some(changed)) => {
                            if changed > 0 && !std::mem::replace(&mut told, true) {
                                status.event("Wi-Fi: asked Windows not to scan for networks while controllers are connected".into());
                            }
                        }
                        // The Wi-Fi service was restarted. Start over next time.
                        Some(None) => session = None,
                        None => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn nothing_is_touched_without_controllers() {
        let (mut plan, t) = (Plan::default(), Instant::now());
        assert_eq!(plan.step(false, t), Step::Release);
        assert_eq!(plan.step(false, t + 100 * S), Step::Release);
    }

    #[test]
    fn applies_at_once_then_looks_again_every_few_seconds() {
        let (mut plan, t) = (Plan::default(), Instant::now());
        let steps: Vec<Step> = (0..11).map(|i| plan.step(true, t + i * S)).collect();
        let applied: Vec<usize> = steps.iter().enumerate().filter(|(_, s)| **s == Step::Apply).map(|(i, _)| i).collect();
        assert_eq!(applied, [0, 5, 10]);
        assert!(!steps.contains(&Step::Release));
    }

    #[test]
    fn stays_for_a_while_after_the_last_controller_left() {
        let (mut plan, t) = (Plan::default(), Instant::now());
        assert_eq!(plan.step(true, t), Step::Apply);
        assert_eq!(plan.step(false, t + S), Step::Hold);
        assert_eq!(plan.step(false, t + 29 * S), Step::Hold);

        // Back in time: nothing was let go of, the regular look is simply due.
        assert_eq!(plan.step(true, t + 29 * S), Step::Apply);
        assert_eq!(plan.step(false, t + 58 * S), Step::Hold);
        assert_eq!(plan.step(false, t + 59 * S), Step::Release);

        // After letting go, the next controller sets the switches at once.
        assert_eq!(plan.step(true, t + 60 * S), Step::Apply);
    }
}
