//! Finding game globals again after a game update moved them.
//!
//! A few things are read from fixed addresses (RVAs) or fixed offsets that every game update can
//! move (2.1.1 moved them all). When the known one no longer checks out, the hook looks for the
//! value by what it is: a global is searched for in the game's writable sections, checked with
//! the same test that proves the known address right, and the RVA found is logged so the
//! constant can be updated.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{read_process_bytes, read_process_value};

const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
const CHUNK: usize = 1 << 20;
const PAGE: usize = 0x1000;

/// The game's writable sections (`.data`, `.bss`, ...), as (start address, size).
pub fn writable_sections(base: usize) -> Vec<(usize, usize)> {
    let Some(nt) = read_process_value::<u32>((base + 0x3C) as *const u32) else {
        return Vec::new();
    };
    let nt = base + nt as usize;
    let (Some(count), Some(optional_size)) = (
        read_process_value::<u16>((nt + 6) as *const u16),
        read_process_value::<u16>((nt + 0x14) as *const u16),
    ) else {
        return Vec::new();
    };
    let table = nt + 0x18 + optional_size as usize;
    (0..count as usize)
        .filter_map(|index| {
            let header = table + index * 40;
            let size = read_process_value::<u32>((header + 8) as *const u32)? as usize;
            let rva = read_process_value::<u32>((header + 12) as *const u32)? as usize;
            let flags = read_process_value::<u32>((header + 36) as *const u32)?;
            (flags & IMAGE_SCN_MEM_WRITE != 0 && size > 0).then_some((base + rva, size))
        })
        .collect()
}

/// Every 8-byte aligned address in the game's writable sections whose two pointer-sized values
/// pass `quick` (cheap, on the values alone) and then `check` (on the address, may read more).
pub fn find_pairs(
    base: usize,
    quick: impl Fn(usize, usize) -> bool,
    mut check: impl FnMut(usize) -> bool,
) -> Vec<usize> {
    let mut found = Vec::new();
    for (start, size) in writable_sections(base) {
        let mut offset = 0;
        while offset < size {
            let length = CHUNK.min(size - offset);
            // A chunk that cannot be read whole (an uncommitted page) is read page by page.
            let pieces = match read_process_bytes((start + offset) as *const u8, length) {
                Some(bytes) => vec![(start + offset, bytes)],
                None => (0..length)
                    .step_by(PAGE)
                    .filter_map(|page| {
                        let address = start + offset + page;
                        let bytes =
                            read_process_bytes(address as *const u8, PAGE.min(length - page))?;
                        Some((address, bytes))
                    })
                    .collect(),
            };
            for (address, bytes) in pieces {
                let words: Vec<usize> = bytes
                    .chunks_exact(8)
                    .map(|word| usize::from_le_bytes(word.try_into().expect("8 bytes")))
                    .collect();
                for (index, pair) in words.windows(2).enumerate() {
                    if quick(pair[0], pair[1]) && check(address + index * 8) {
                        found.push(address + index * 8);
                    }
                }
            }
            offset += length;
        }
    }
    found
}

/// Every `stride`-aligned address in the game's writable sections at which `check` accepts the
/// `window` bytes found there (read in chunks; a window is never split between two).
pub fn find_windows(
    base: usize,
    stride: usize,
    window: usize,
    mut check: impl FnMut(usize, &[u8]) -> bool,
) -> Vec<usize> {
    let mut found = Vec::new();
    for (start, size) in writable_sections(base) {
        let mut offset = 0;
        while offset < size {
            let length = (CHUNK + window).min(size - offset);
            // (address, bytes, how many of the first bytes windows may start in)
            let pieces: Vec<(usize, Vec<u8>, usize)> =
                match read_process_bytes((start + offset) as *const u8, length) {
                    Some(bytes) => vec![(start + offset, bytes, CHUNK)],
                    None => (0..length.min(CHUNK))
                        .step_by(PAGE)
                        .filter_map(|page| {
                            let address = start + offset + page;
                            let bytes = read_process_bytes(
                                address as *const u8,
                                (PAGE + window).min(length - page),
                            )
                            .or_else(|| {
                                read_process_bytes(address as *const u8, PAGE.min(length - page))
                            })?;
                            Some((address, bytes, PAGE))
                        })
                        .collect(),
                };
            for (address, bytes, starts) in pieces {
                let mut at = (stride - address % stride) % stride;
                while at < starts && at + window <= bytes.len() {
                    if check(address + at, &bytes[at..at + window]) {
                        found.push(address + at);
                    }
                    at += stride;
                }
            }
            offset += CHUNK;
        }
    }
    found
}

/// A value found once and kept, and not searched for more than once per `retry` while missing.
pub struct Found {
    value: Mutex<(Option<usize>, Option<Instant>)>,
    retry: Duration,
}

impl Found {
    pub const fn new(retry: Duration) -> Self {
        Self {
            value: Mutex::new((None, None)),
            retry,
        }
    }

    /// The value, searching with `search` if there is none and the last search is long enough
    /// ago.
    pub fn get_or_search(&self, search: impl FnOnce() -> Option<usize>) -> Option<usize> {
        let mut value = self.value.lock().unwrap_or_else(|e| e.into_inner());
        if value.0.is_some() {
            return value.0;
        }
        if value.1.is_some_and(|last| last.elapsed() < self.retry) {
            return None;
        }
        value.1 = Some(Instant::now());
        value.0 = search();
        value.0
    }

    pub fn get(&self) -> Option<usize> {
        self.value.lock().unwrap_or_else(|e| e.into_inner()).0
    }

    pub fn set(&self, found: usize) {
        self.value.lock().unwrap_or_else(|e| e.into_inner()).0 = Some(found);
    }
}

/// Whether `value` looks like a user-mode heap pointer.
pub fn is_pointer(value: usize) -> bool {
    (0x1_0000..0x7FFF_FFFF_0000).contains(&value) && value % 8 == 0
}
