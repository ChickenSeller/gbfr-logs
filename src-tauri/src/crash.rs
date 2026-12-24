//! Writes a crash the process cannot survive (an access violation, an illegal instruction from
//! an abort, ...) to the app log: the exception, the module it happened in and the stack.
//! Such a crash otherwise ends the app without a word.

use log::error;
use windows::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, HMODULE};
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, SetUnhandledExceptionFilter, EXCEPTION_POINTERS,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

/// Exceptions that end the process however they are caught: an abort's illegal instruction, a
/// stack overflow. Seen first by a vectored handler, which no other component can replace (the
/// unhandled-exception filter can be, and was: a crash went by without a word).
const FATAL: [u32; 3] = [0xC000_001D, 0xC000_00FD, 0xC000_0096];
/// Access violations are logged too, as "first chance": some are caught and survived.
const ACCESS_VIOLATION: u32 = 0xC000_0005;
/// At most this many first-chance access violations are logged.
static VIOLATIONS_LOGGED: AtomicU32 = AtomicU32::new(0);

pub fn install() {
    unsafe {
        SetUnhandledExceptionFilter(Some(on_crash));
        AddVectoredExceptionHandler(1, Some(on_exception));
    }
}

unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
    let code = info
        .as_ref()
        .and_then(|info| info.ExceptionRecord.as_ref())
        .map_or(0, |record| record.ExceptionCode.0 as u32);
    let log = FATAL.contains(&code)
        || (code == ACCESS_VIOLATION && VIOLATIONS_LOGGED.fetch_add(1, Ordering::Relaxed) < 5);
    if log {
        on_crash(info);
    }
    EXCEPTION_CONTINUE_SEARCH
}

unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
    let record = info.as_ref().and_then(|info| info.ExceptionRecord.as_ref());
    if let Some(record) = record {
        let address = record.ExceptionAddress as usize;
        let mut detail = String::new();
        if record.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && record.NumberParameters >= 2 {
            let kind = match record.ExceptionInformation[0] {
                0 => "reading",
                1 => "writing",
                8 => "executing",
                _ => "accessing",
            };
            detail = format!(" ({kind} {:#x})", record.ExceptionInformation[1]);
        }
        // Walked from the faulting instruction: a backtrace from here stops at the exception
        // dispatcher when the fault is in code without unwind data for the way back.
        let stack = info
            .as_ref()
            .and_then(|info| info.ContextRecord.as_ref())
            .map_or_else(String::new, |context| walk(*context));
        error!(
            "Crash (or first-chance exception): {:#010x}{detail} at {}\n{stack}",
            record.ExceptionCode.0 as u32,
            module_offset(address),
        );
    } else {
        error!("Crash: unhandled exception without a record");
    }
    log::logger().flush();
    EXCEPTION_CONTINUE_SEARCH
}

/// `module.dll+0x1234` for an address, or the bare address outside any module.
fn module_offset(address: usize) -> String {
    let mut module = HMODULE::default();
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            windows::core::PCWSTR(address as *const u16),
            &mut module,
        )
    };
    if found.is_err() {
        return format!("{address:#x}");
    }
    let mut name = [0u16; 260];
    let length = unsafe { GetModuleFileNameW(module, &mut name) } as usize;
    let path = String::from_utf16_lossy(&name[..length]);
    let file = path.rsplit('\\').next().unwrap_or(&path);
    format!("{file}+{:#x}", address - module.0 as usize)
}

/// The faulting thread's stack, from the context the exception was raised in, with symbols.
fn walk(mut context: windows::Win32::System::Diagnostics::Debug::CONTEXT) -> String {
    use windows::Win32::System::Diagnostics::Debug::{
        RtlLookupFunctionEntry, RtlVirtualUnwind, SymFromAddrW, SymGetLineFromAddrW64,
        SymInitializeW, IMAGEHLP_LINEW64, SYMBOL_INFOW, UNW_FLAG_NHANDLER,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let process = unsafe { GetCurrentProcess() };
    let _ = unsafe { SymInitializeW(process, None, true) };
    let mut out = String::new();
    for frame in 0..64 {
        let pc = context.Rip;
        if pc == 0 {
            break;
        }
        let mut line = format!("  {frame:2}: {}", module_offset(pc as usize));
        // Symbol name.
        let mut buffer = [0u64; (std::mem::size_of::<SYMBOL_INFOW>() + 1024) / 8];
        let symbol = buffer.as_mut_ptr() as *mut SYMBOL_INFOW;
        unsafe {
            (*symbol).SizeOfStruct = std::mem::size_of::<SYMBOL_INFOW>() as u32;
            (*symbol).MaxNameLen = 500;
        }
        let mut displacement = 0u64;
        if unsafe { SymFromAddrW(process, pc, Some(&mut displacement), symbol) }.is_ok() {
            let name = unsafe {
                let length = (*symbol).NameLen.min(500) as usize;
                String::from_utf16_lossy(std::slice::from_raw_parts((*symbol).Name.as_ptr(), length))
            };
            line += &format!(" {name}+{displacement:#x}");
        }
        let mut source = IMAGEHLP_LINEW64 {
            SizeOfStruct: std::mem::size_of::<IMAGEHLP_LINEW64>() as u32,
            ..Default::default()
        };
        let mut column = 0u32;
        if unsafe { SymGetLineFromAddrW64(process, pc, &mut column, &mut source) }.is_ok() {
            let file = unsafe { source.FileName.to_string() }.unwrap_or_default();
            line += &format!(" ({file}:{})", source.LineNumber);
        }
        out += &line;
        out.push('\n');

        // One frame up.
        let mut image_base = 0u64;
        let entry = unsafe { RtlLookupFunctionEntry(pc, &mut image_base, None) };
        if entry.is_null() {
            // A leaf function: the return address is on top of the stack.
            let Some(ret) = (unsafe { (context.Rsp as *const u64).as_ref() }) else {
                break;
            };
            context.Rip = *ret;
            context.Rsp += 8;
        } else {
            let mut handler_data = std::ptr::null_mut();
            let mut establisher = 0u64;
            unsafe {
                RtlVirtualUnwind(
                    UNW_FLAG_NHANDLER,
                    image_base,
                    pc,
                    entry,
                    &mut context,
                    &mut handler_data,
                    &mut establisher,
                    None,
                )
            };
        }
    }
    out
}
