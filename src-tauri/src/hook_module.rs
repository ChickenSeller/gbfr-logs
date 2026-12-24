//! Finding the hook in the game and taking out one that can no longer take itself out.
//!
//! A hook unloads itself when asked (or when its app goes away), but older builds only dropped
//! one reference: a hook that had been injected twice stayed mapped after unloading, with its
//! threads ended and its game hooks put back. Such an empty shell answers nobody, and loading
//! the same file again only reuses it. With no thread of the hook left running, freeing it from
//! outside is safe, so the app does that before injecting.

use std::os::windows::io::AsRawHandle;

use log::{info, warn};
use windows::core::{s, w};
use windows::Wdk::System::Threading::{NtQueryInformationThread, ThreadQuerySetWin32StartAddress};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, Thread32First, Thread32Next,
    MODULEENTRY32W, TH32CS_SNAPMODULE, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, OpenThread, WaitForSingleObject,
    LPTHREAD_START_ROUTINE, THREAD_QUERY_INFORMATION,
};

/// File names a hook can be loaded under (release and debug builds).
const HOOK_MODULES: [&str; 2] = ["hook.dll", "hook-dbg.dll"];
/// More references than any injection history leaves; stops a loop on a module that never goes.
const MAX_FREES: usize = 16;

#[derive(Debug, Clone, Copy)]
pub struct HookModule {
    pub base: usize,
    pub size: usize,
    /// References held on it (`LoadLibrary` calls not yet matched by `FreeLibrary`).
    pub references: u32,
}

/// The hooks loaded in process `pid`.
pub fn find(pid: u32) -> Vec<HookModule> {
    let mut found = Vec::new();
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid) }) else {
        return found;
    };
    let mut entry = MODULEENTRY32W {
        dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Module32FirstW(snapshot, &mut entry) }.is_ok();
    while more {
        let name = String::from_utf16_lossy(&entry.szModule);
        let name = name.trim_end_matches('\0');
        if HOOK_MODULES.iter().any(|hook| hook.eq_ignore_ascii_case(name)) {
            found.push(HookModule {
                base: entry.modBaseAddr as usize,
                size: entry.modBaseSize as usize,
                references: entry.ProccntUsage,
            });
        }
        more = unsafe { Module32NextW(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    found
}

/// How many threads of process `pid` started in `module`'s code. None when that cannot be told.
pub fn running_threads(pid: u32, module: &HookModule) -> Option<usize> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }.ok()?;
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut count = Some(0);
    let mut more = unsafe { Thread32First(snapshot, &mut entry) }.is_ok();
    while more {
        if entry.th32OwnerProcessID == pid {
            match thread_start(entry.th32ThreadID) {
                Some(start) if (module.base..module.base + module.size).contains(&start) => {
                    count = count.map(|n| n + 1)
                }
                Some(_) => {}
                None => count = None,
            }
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) }.is_ok();
    }
    let _ = unsafe { CloseHandle(snapshot) };
    count
}

fn thread_start(thread_id: u32) -> Option<usize> {
    let thread = unsafe { OpenThread(THREAD_QUERY_INFORMATION, false, thread_id) }.ok()?;
    let mut start = 0usize;
    let status = unsafe {
        NtQueryInformationThread(
            thread,
            ThreadQuerySetWin32StartAddress,
            &mut start as *mut usize as *mut _,
            std::mem::size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    let _ = unsafe { CloseHandle(thread) };
    status.is_ok().then_some(start)
}

/// Sets the event a hook (one with this support) waits on to unload itself. Reaches it even
/// when its overlay pipe is not open. False when no hook in that game listens for it.
pub fn signal_unload(pid: u32) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

    let name = HSTRING::from(protocol::unload_event_name(pid).as_str());
    let Ok(event) = (unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &name) }) else {
        return false;
    };
    let set = unsafe { SetEvent(event) }.is_ok();
    let _ = unsafe { CloseHandle(event) };
    set
}

/// Frees a hook that no longer runs any thread, one reference at a time until it is gone.
/// Refuses (false) while any of its threads runs: freeing code that still runs crashes the game.
pub fn free_empty(game: &impl AsRawHandle, pid: u32) -> bool {
    for _ in 0..MAX_FREES {
        let Some(module) = find(pid).into_iter().next() else {
            return true;
        };
        match running_threads(pid, &module) {
            Some(0) => {}
            Some(threads) => {
                warn!("The old hook still runs {threads} threads; leaving it loaded");
                return false;
            }
            None => {
                warn!("Could not check the old hook's threads; leaving it loaded");
                return false;
            }
        }
        info!(
            "Freeing the old hook at {:#x} ({} references), which no longer runs",
            module.base, module.references
        );
        if !free_library_remote(game, module.base) {
            return false;
        }
    }
    find(pid).is_empty()
}

/// Calls `FreeLibrary(module)` on a thread in the game. kernel32 sits at the same address in
/// every process of a session, so its address here is its address there.
fn free_library_remote(game: &impl AsRawHandle, module: usize) -> bool {
    let routine: LPTHREAD_START_ROUTINE = unsafe {
        let Ok(kernel32) = GetModuleHandleW(w!("kernel32.dll")) else {
            return false;
        };
        let Some(free_library) = GetProcAddress(kernel32, s!("FreeLibrary")) else {
            return false;
        };
        Some(std::mem::transmute(free_library))
    };
    let process = HANDLE(game.as_raw_handle() as isize);
    let thread = match unsafe {
        CreateRemoteThread(process, None, 0, routine, Some(module as *const _), 0, None)
    } {
        Ok(thread) => thread,
        Err(error) => {
            warn!("Could not start FreeLibrary in the game: {error}");
            return false;
        }
    };
    let finished = unsafe { WaitForSingleObject(thread, 5000) } == WAIT_OBJECT_0;
    let mut freed = 0u32;
    let _ = unsafe { GetExitCodeThread(thread, &mut freed) };
    let _ = unsafe { CloseHandle(thread) };
    if !finished || freed == 0 {
        warn!("FreeLibrary in the game did not succeed (finished {finished}, result {freed})");
        return false;
    }
    true
}
