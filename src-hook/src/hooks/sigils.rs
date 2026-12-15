//! Sigil inventory, for the sigil sale plugin.
//!
//! The sigil manager (game 2.1.1 global 0x147D24178) keeps the inventory from +9680: 5100
//! entries of 36 bytes, the same layout as a character's equipped sigils:
//!
//! | offset | field |
//! |---|---|
//! | +0, +4 | main trait id and level |
//! | +8, +12 | second trait id and level |
//! | +16 | sigil id (0x887AE0B0 for an empty slot) |
//! | +20 | character it is equipped on (0x887AE0B0 when none) |
//! | +24 | sigil level |
//! | +28 | instance id, which selling and removing go by |
//! | +32 | flags: bit 0 locked, bit 2 hidden |
//!
//! Selling goes through the shop's selection (the shop state global +1880, or +1904 in "sell
//! all" mode; 24-byte entries with the sigil's instance id at +4, count at +16 and unit price at
//! +20, at most 30). The blacksmith (shop state +1872 = 0) pays rupies for it
//! (0x143F6D450, case 14); the Knickknack Shack (+1872 = 1) trades for vouchers (`Decompose`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

use anyhow::Result;
use log::info;
use windows::Win32::{Foundation::HANDLE, System::Diagnostics::Debug::ReadProcessMemory};

use crate::process::Process;

/// The sigil manager global: `mov rcx, [manager]; mov edx, [rdi+59B0h]; call`.
const MANAGER_SIG: &str = "48 8b 0d ${'} 8b 97 b0 59 00 00 e8";
const INVENTORY: usize = 9680;
const INVENTORY_LEN: usize = 5100;
const ENTRY_SIZE: usize = 36;
pub const EMPTY: u32 = 0x887A_E0B0;
const FLAG_LOCKED: u32 = 1;
const FLAG_HIDDEN: u32 = 4;

static MANAGER: AtomicUsize = AtomicUsize::new(0);

/// The trait table global (game 2.1.1 0x147D28580), from where the game creates it. A map from
/// trait id (sentinel +32, buckets +48, mask +72) to a record that starts with the trait's icon
/// name, shown as `cmn_icskill_{name}` (0x1442DF7D0); the icon carries the category colour.
const TRAITS_SIG: &str = "48 89 35 ${'} c4 41 11 ef ed c5 7a 7f 2e 48 c7 46 10 00 00 00 00";
static TRAITS: AtomicUsize = AtomicUsize::new(0);

pub fn setup(process: &Process) -> Result<()> {
    let manager = process.search_address(MANAGER_SIG)?;
    info!("Sigils: manager global {manager:#x}");
    MANAGER.store(manager, Ordering::Relaxed);
    match process.search_address(TRAITS_SIG) {
        Ok(traits) => TRAITS.store(traits, Ordering::Relaxed),
        Err(error) => log::warn!("Sigils: trait table not found: {error}"),
    }
    Ok(())
}

/// The icon name of a trait (the `{0}` in `cmn_icskill_{0}`).
pub fn trait_icon(id: u32) -> Option<String> {
    let read = |address: usize| super::read_process_value::<usize>(address as *const usize);
    let table = read(TRAITS.load(Ordering::Relaxed)).filter(|table| *table != 0)?;
    let sentinel = read(table + 32)?;
    let buckets = read(table + 48)?;
    let mask = super::read_process_value::<u32>((table + 72) as *const u32)?;
    let bucket = buckets + 16 * (id & mask) as usize;
    let first = read(bucket)?;
    let mut node = read(bucket + 8)?;
    if node == sentinel {
        return None;
    }
    for _ in 0..4096 {
        if super::read_process_value::<u32>((node + 16) as *const u32)? == id {
            let record = read(node + 24).filter(|record| *record != 0)?;
            let bytes = read_bytes(record, 16)?;
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            let name = String::from_utf8_lossy(&bytes[..end]).into_owned();
            return (!name.is_empty()).then_some(name);
        }
        if node == first {
            return None;
        }
        node = read(node + 8)?;
    }
    None
}

pub fn installed() -> bool {
    MANAGER.load(Ordering::Relaxed) != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sigil {
    pub main: u32,
    pub main_level: u32,
    /// `None` when the sigil has a single trait.
    pub sub: Option<u32>,
    pub sub_level: u32,
    pub id: u32,
    pub level: u32,
    pub instance: u32,
    pub equipped: bool,
    pub locked: bool,
}

impl Sigil {
    fn from_entry(words: &[u32; 9]) -> Option<Self> {
        let [main, main_level, sub, sub_level, id, equipped, level, instance, flags] = *words;
        if id == EMPTY || id == 0 || instance == 0 || flags & FLAG_HIDDEN != 0 {
            return None;
        }
        Some(Self {
            main,
            main_level,
            sub: (sub != EMPTY && sub != 0).then_some(sub),
            sub_level,
            id,
            level,
            instance,
            equipped: equipped != EMPTY && equipped != 0,
            locked: flags & FLAG_LOCKED != 0,
        })
    }

    /// Whether the player may sell it at all: not locked, not equipped.
    pub fn sellable(&self) -> bool {
        !self.locked && !self.equipped
    }
}

/// The sigil manager object.
pub(crate) fn manager() -> Option<usize> {
    let global = MANAGER.load(Ordering::Relaxed);
    super::read_process_value::<usize>(global as *const usize).filter(|manager| *manager != 0)
}

/// The sigils in the inventory, in inventory order.
pub fn inventory() -> Option<Vec<Sigil>> {
    let manager = manager()?;
    let bytes = read_bytes(manager + INVENTORY, INVENTORY_LEN * ENTRY_SIZE)?;
    Some(
        bytes
            .chunks_exact(ENTRY_SIZE)
            .filter_map(|entry| {
                let mut words = [0u32; 9];
                for (word, chunk) in words.iter_mut().zip(entry.chunks_exact(4)) {
                    *word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                }
                Sigil::from_entry(&words)
            })
            .collect(),
    )
}

fn read_bytes(address: usize, len: usize) -> Option<Vec<u8>> {
    let mut buffer = vec![0u8; len];
    let mut read = 0usize;
    unsafe {
        ReadProcessMemory(
            HANDLE(-1),
            address as *const c_void,
            buffer.as_mut_ptr().cast::<c_void>(),
            len,
            Some(&mut read),
        )
    }
    .ok()?;
    (read == len).then_some(buffer)
}

/// Which sigils to sell, by trait id. A sigil is picked when any rule matches.
#[derive(Clone, Copy, Debug)]
pub struct Rules<'a> {
    /// Its main trait is one of these.
    pub main: &'a [u32],
    /// Its second trait is one of these.
    pub sub: &'a [u32],
    /// Its main trait and its second trait (when it has one) are both among these.
    pub pair: &'a [u32],
    /// It has a single trait, one of these.
    pub single: &'a [u32],
    /// A second trait equal to the main one counts as a single trait.
    pub single_include_same: bool,
    /// Never picks a sigil at the highest level.
    pub keep_max_level: bool,
}

impl Sigil {
    /// Its one trait, when it has a single trait (or, with `include_same`, the same trait
    /// twice).
    pub fn single_trait(&self, include_same: bool) -> Option<u32> {
        match self.sub {
            None => Some(self.main),
            Some(sub) if include_same && sub == self.main => Some(self.main),
            Some(_) => None,
        }
    }
}

/// The highest sigil level.
pub const MAX_LEVEL: u32 = 15;

impl Rules<'_> {
    pub fn picks(&self, sigil: &Sigil) -> bool {
        if !sigil.sellable() || (self.keep_max_level && sigil.level >= MAX_LEVEL) {
            return false;
        }
        self.main.contains(&sigil.main)
            || sigil.sub.is_some_and(|sub| self.sub.contains(&sub))
            || (self.pair.contains(&sigil.main)
                && sigil.sub.map_or(true, |sub| self.pair.contains(&sub)))
            || sigil
                .single_trait(self.single_include_same)
                .is_some_and(|single| self.single.contains(&single))
    }
}

/// Trait and sigil names in Simplified Chinese, the plugins window's language.
pub struct Names {
    traits: HashMap<u32, String>,
    sigils: HashMap<u32, String>,
}

impl Names {
    pub fn get() -> &'static Names {
        static NAMES: OnceLock<Names> = OnceLock::new();
        NAMES.get_or_init(|| Names {
            traits: parse_names(include_str!("../../../src-tauri/lang/zh-CN/traits.json")),
            sigils: parse_names(include_str!("../../../src-tauri/lang/zh-CN/sigils.json")),
        })
    }

    /// Whether a trait name matches what the player typed: part of the name, or of its pinyin
    /// initials ("gjl" for 攻击力) or full pinyin, ignoring case.
    pub fn name_matches(name: &str, search: &str) -> bool {
        let search = search.trim().to_lowercase();
        if search.is_empty() || name.to_lowercase().contains(&search) {
            return true;
        }
        let (initials, full) = pinyin_keys(name);
        initials.contains(&search) || full.contains(&search)
    }

    pub fn trait_name(&self, id: u32) -> String {
        self.traits
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("{id:08x}"))
    }

    pub fn sigil_name(&self, id: u32) -> String {
        self.sigils
            .get(&id)
            .cloned()
            .unwrap_or_else(|| format!("{id:08x}"))
    }
}

/// A name's pinyin initials and full pinyin, lower case; other characters (Latin letters,
/// digits) are kept as they are and symbols dropped.
fn pinyin_keys(name: &str) -> (String, String) {
    use pinyin::ToPinyin;
    let mut initials = String::new();
    let mut full = String::new();
    for c in name.chars() {
        if let Some(pinyin) = c.to_pinyin() {
            initials.push_str(pinyin.first_letter());
            full.push_str(pinyin.plain());
        } else if c.is_ascii_alphanumeric() {
            let c = c.to_ascii_lowercase();
            initials.push(c);
            full.push(c);
        }
    }
    (initials, full)
}

/// `{"0053599e": {"key": ..., "text": ...}}` → id → text.
fn parse_names(json: &str) -> HashMap<u32, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        text: String,
    }
    serde_json::from_str::<HashMap<String, Entry>>(json)
        .map(|entries| {
            entries
                .into_iter()
                .filter_map(|(key, entry)| {
                    u32::from_str_radix(&key, 16)
                        .ok()
                        .map(|id| (id, entry.text))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sigil(main: u32, sub: Option<u32>) -> Sigil {
        Sigil {
            main,
            main_level: 15,
            sub,
            sub_level: 15,
            id: 7,
            level: 15,
            instance: 1,
            equipped: false,
            locked: false,
        }
    }

    #[test]
    fn an_entry_is_read_with_its_flags() {
        let words = [1, 15, EMPTY, 0, 7, EMPTY, 15, 0x267e, FLAG_LOCKED];
        let read = Sigil::from_entry(&words).unwrap();
        assert_eq!(read.sub, None);
        assert!(read.locked && !read.equipped && !read.sellable());
        assert_eq!(Sigil::from_entry(&[0, 0, 0, 0, EMPTY, 0, 0, 1, 0]), None);
        assert_eq!(
            Sigil::from_entry(&[1, 1, 2, 1, 7, EMPTY, 1, 1, FLAG_HIDDEN]),
            None
        );
    }

    #[test]
    fn rules_pick_by_main_sub_or_both() {
        let rules = Rules {
            main: &[1],
            sub: &[2],
            pair: &[3, 4],
            single: &[],
            single_include_same: false,
            keep_max_level: false,
        };
        assert!(rules.picks(&sigil(1, Some(9))));
        assert!(rules.picks(&sigil(9, Some(2))));
        assert!(rules.picks(&sigil(3, Some(4))));
        assert!(rules.picks(&sigil(3, None)));
        assert!(!rules.picks(&sigil(3, Some(9))));
        assert!(!rules.picks(&sigil(9, Some(3))));
        assert!(!rules.picks(&sigil(9, None)));
    }

    #[test]
    fn locked_or_equipped_sigils_are_never_picked() {
        let rules = Rules {
            main: &[1],
            sub: &[],
            pair: &[],
            single: &[],
            single_include_same: false,
            keep_max_level: false,
        };
        let mut locked = sigil(1, None);
        locked.locked = true;
        let mut equipped = sigil(1, None);
        equipped.equipped = true;
        assert!(!rules.picks(&locked));
        assert!(!rules.picks(&equipped));
    }

    #[test]
    fn single_trait_sigils_optionally_include_repeated_traits() {
        let mut rules = Rules {
            main: &[],
            sub: &[],
            pair: &[],
            single: &[5],
            single_include_same: false,
            keep_max_level: false,
        };
        assert!(rules.picks(&sigil(5, None)));
        assert!(!rules.picks(&sigil(5, Some(5))));
        assert!(!rules.picks(&sigil(5, Some(6))));
        assert!(!rules.picks(&sigil(6, None)));
        rules.single_include_same = true;
        assert!(rules.picks(&sigil(5, Some(5))));
        assert!(!rules.picks(&sigil(5, Some(6))));
    }

    #[test]
    fn max_level_sigils_can_be_kept() {
        let mut rules = Rules {
            main: &[1],
            sub: &[],
            pair: &[],
            single: &[],
            single_include_same: false,
            keep_max_level: true,
        };
        let mut max = sigil(1, None);
        max.level = MAX_LEVEL;
        let mut lower = sigil(1, None);
        lower.level = 11;
        assert!(!rules.picks(&max));
        assert!(rules.picks(&lower));
        rules.keep_max_level = false;
        assert!(rules.picks(&max));
    }

    #[test]
    fn names_match_by_pinyin_initials() {
        assert!(Names::name_matches("攻击力", "gjl"));
        assert!(Names::name_matches("攻击力", "GJ"));
        assert!(Names::name_matches("攻击力", "gongji"));
        assert!(Names::name_matches("攻击力", "击"));
        assert!(Names::name_matches("攻击DOWN抗性", "gjdown"));
        assert!(Names::name_matches("γ秘纹", "mw"));
        assert!(!Names::name_matches("攻击力", "fy"));
        assert!(Names::name_matches("攻击力", ""));
    }

    #[test]
    fn names_load() {
        let names = Names::get();
        assert_eq!(names.trait_name(0x0053_599e), "蓄力强化");
        assert_eq!(names.trait_name(0x1234_5678), "12345678");
    }
}
