//! Unloading the hook from a running game, asked for by the app when it quits, so the game
//! loses the overlay with it and the next app can inject a fresh hook. When the app goes away
//! without asking (killed, crashed, a dev build stopped), [`watch_app`] notices its process end
//! and unloads the same way.
//!
//! Freeing the DLL while any of its code can still run crashes the game, so before it goes:
//! - every game and Windows function hook is put back, so no new call lands in this DLL;
//! - the overlay's Present hook is removed and its window procedure restored;
//! - every thread this DLL started finishes (the tokio runtime, the pollers, the short-lived
//!   save and report threads);
//! - calls already inside a hook get time to return.
//!
//! If a thread does not finish in time (a font "Open" dialog left open), the DLL stays loaded
//! with its hooks off rather than risk freeing code that is still running.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use log::{info, warn};

static REQUESTED: AtomicBool = AtomicBool::new(false);
static WORKERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// How long threads get to finish after the unload is asked for.
const WORKER_TIMEOUT: Duration = Duration::from_secs(5);
/// Time for calls already inside a hook (a frame, a damage event) to return.
const IN_FLIGHT_GRACE: Duration = Duration::from_millis(500);
const STEP: Duration = Duration::from_millis(100);

/// Whether the hook is being unloaded; long-running loops end when it is.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// Sleeps for `duration`, waking early for an unload. `false` once the unload is asked for.
pub fn sleep(duration: Duration) -> bool {
    let until = Instant::now() + duration;
    while !requested() {
        let now = Instant::now();
        if now >= until {
            return true;
        }
        std::thread::sleep((until - now).min(STEP));
    }
    false
}

/// Resolves once the unload is asked for, for tasks on the hook's tokio runtime.
pub async fn wait() {
    while !requested() {
        tokio::time::sleep(STEP).await;
    }
}

/// Starts a thread the unload waits for. Every thread running this DLL's code goes through here.
pub fn spawn(f: impl FnOnce() + Send + 'static) {
    let handle = std::thread::spawn(f);
    let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    workers.retain(|worker| !worker.is_finished());
    workers.push(handle);
}

/// Asks the hook to unload itself. Returns at once; the unload runs on a thread of its own.
pub fn request() {
    request_because("requested by the app");
}

fn request_because(reason: &str) {
    if REQUESTED.swap(true, Ordering::SeqCst) {
        return;
    }
    info!("Unload {reason}");
    std::thread::spawn(unload);
}

/// Waits for an app to set the unload event ([`protocol::unload_event_name`]).
pub fn watch_unload_event() {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    let name = protocol::unload_event_name(std::process::id());
    let event = match unsafe { CreateEventW(None, false, false, &HSTRING::from(name.as_str())) } {
        Ok(event) => event,
        Err(error) => {
            warn!("Could not create the unload event {name}: {error}");
            return;
        }
    };
    let event = event.0 as usize;
    spawn(move || {
        let handle = windows::Win32::Foundation::HANDLE(event as isize);
        while !requested() {
            if unsafe { WaitForSingleObject(handle, STEP.as_millis() as u32) } == WAIT_OBJECT_0 {
                request_because("requested by an app through the unload event");
                break;
            }
        }
        let _ = unsafe { CloseHandle(handle) };
    });
}

/// The process of the app last connected to the hook.
static APP: AtomicU32 = AtomicU32::new(0);

/// Unloads the hook once the app process `pid` ends, unless another app connected since.
pub fn watch_app(pid: u32) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

    if APP.swap(pid, Ordering::SeqCst) == pid {
        return;
    }
    let process = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(process) => process,
        Err(error) => {
            warn!("Cannot watch the app (pid {pid}): {error}; the next app unloads this hook instead");
            return;
        }
    };
    info!("Watching the app (pid {pid}); the hook unloads if it ends");
    let process = process.0 as usize;
    spawn(move || {
        let handle = windows::Win32::Foundation::HANDLE(process as isize);
        while !requested() && APP.load(Ordering::SeqCst) == pid {
            if unsafe { WaitForSingleObject(handle, STEP.as_millis() as u32) } == WAIT_OBJECT_0 {
                if APP.load(Ordering::SeqCst) == pid {
                    request_because(&format!("as the app (pid {pid}) exited without unloading it"));
                }
                break;
            }
        }
        let _ = unsafe { CloseHandle(handle) };
    });
}

fn unload() {
    crate::hooks::disable_detours();
    #[cfg(feature = "overlay")]
    crate::overlay::shutdown();

    let deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        let workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
        if workers.iter().all(|worker| worker.is_finished()) {
            break;
        }
        drop(workers);
        if Instant::now() >= deadline {
            warn!("Threads still running after {WORKER_TIMEOUT:?}; staying loaded with hooks off");
            log::logger().flush();
            return;
        }
        std::thread::sleep(STEP);
    }
    for worker in std::mem::take(&mut *WORKERS.lock().unwrap_or_else(|e| e.into_inner())) {
        let _ = worker.join();
    }
    // Again, now that no thread of ours runs: an unload asked for while the hooks were still
    // being set up found some not installed yet, and the setup thread installed them after the
    // first pass. Left in place, the game jumped into the freed DLL (game crash, 2026-12-24).
    crate::hooks::disable_detours();
    #[cfg(feature = "overlay")]
    crate::overlay::shutdown();

    std::thread::sleep(IN_FLIGHT_GRACE);
    info!("Hook unloaded");
    log::logger().flush();
    free_self();
}

/// Drops every reference injections hold, ending this thread; the loader then unmaps the DLL.
/// A hook injected twice holds two, and dropping only one would leave it mapped with nothing
/// running, where the next injection would only reuse it. Never returns.
fn free_self() {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        FreeLibraryAndExitThread, GetModuleHandleExW,
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };

    let mut module = HMODULE::default();
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(free_self as *const u16),
            &mut module,
        )
    };
    if found.is_err() {
        warn!("Could not find the hook module; staying loaded with hooks off");
        return;
    }
    let references = references(module.0 as usize);
    if references > 1 {
        info!("Dropping {} extra references to the hook", references - 1);
        log::logger().flush();
        for _ in 1..references {
            let _ = unsafe { windows::Win32::Foundation::FreeLibrary(module) };
        }
    }
    unsafe { FreeLibraryAndExitThread(module, 0) };
}

/// How many references this process holds on the module at `base`; 1 when that cannot be told.
/// Pinned modules report 0xFFFF; those are never freed and are left alone.
fn references(base: usize) -> u32 {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
    };

    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0) }) else {
        return 1;
    };
    let mut entry = MODULEENTRY32W {
        dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = 1;
    let mut more = unsafe { Module32FirstW(snapshot, &mut entry) }.is_ok();
    while more {
        if entry.modBaseAddr as usize == base {
            found = entry.ProccntUsage;
            break;
        }
        more = unsafe { Module32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    // At most a handful of injections; anything else (pinned, unknown) is left as one.
    if (1..=16).contains(&found) { found } else { 1 }
}
