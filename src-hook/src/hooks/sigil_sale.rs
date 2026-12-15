//! Plugin: sell the sigils the player's rules pick for rupies, or trade them for Knickknack
//! vouchers, straight from the plugins window, without the shop's screens.
//!
//! It does what the shops' own confirmations do (game 2.1.1), on the game thread (from the input
//! check the game runs every frame, hooked by auto repeat), a batch of up to 30 at a time like
//! the shops:
//! - Rupies (the blacksmith, 0x143F6D450 case 14): add the batch's total to the rupies
//!   (0x140384250, capped at 999,999,999 by the game), remove each sigil (0x140339850), and add
//!   the count to the "sold" statistic (+0x15A0 of the global at 0x147D27D60, saved via
//!   0x1407AB730).
//! - Vouchers (`Decompose`, 0x141BCF720): remove each sigil, add total / 10 Knickknack vouchers
//!   (item 0x09370A3A, 0x140350FB0), and count the trade (+2916 of 0x147D16F70).
//!
//! A sigil's value is what the shops ask for it (0x14033F770). Locked and equipped sigils and
//! those in an equipment preset (0x1402E9120) are never sold. Batches stop before rupies or
//! vouchers would go over what the game lets the player hold.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use log::{info, warn};

use crate::process::Process;

/// Batches are at least this far apart (the input check runs many times a frame).
const BATCH_INTERVAL: Duration = Duration::from_millis(50);
static LAST_BATCH: Mutex<Option<Instant>> = Mutex::new(None);

const REMOVE_SIG: &str = "41 57 41 56 41 55 41 54 56 57 55 53 48 83 ec 28 85 d2 0f 84 ? ? ? ? 89 d7 48 89 ce 41 89 d4 41 c1 ec 08 89 d5 c1 ed 10";
const PRICE_SIG: &str = "41 57 41 56 41 55 41 54 56 57 53 48 83 ec 30 89 d3 48 89 ce 4c 8d b1 c8 25 00 00 48 8b 81 c8 25 00 00 4c 89 f1 ff 50 18";
const IN_PRESET_SIG: &str = "41 57 41 56 41 55 41 54 56 57 55 53 48 81 ec 88 00 00 00 c5 f9 7f 74 24 70 4c 8b 79 08 48 8b 41 10 48 89 44 24 28 49 39 c7";
const ADD_RUPIES_SIG: &str = "55 41 56 56 57 53 48 81 ec d0 01 00 00 48 8d ac 24 80 00 00 00 48 c7 85 48 01 00 00 fe ff ff ff 49 89 ce 89 d1 44 89 c2";
const ADD_ITEM_SIG: &str = "55 41 57 41 56 41 55 41 54 56 57 53 48 81 ec 98 03 00 00 48 8d ac 24 80 00 00 00 48 c7 85 10 03 00 00 fe ff ff ff 45 85 c0";
const ITEM_CAP_SIG: &str = "56 44 8b 89 90 00 00 00 41 21 d1 48 8b 41 68 4c 8b 51 78 4d 89 c8 49 c1 e0 04 4f 8b 44 02 08 49 39 c0 0f 84 ? ? ? ? 41 39 50 10 74 ? 4d 01 c9 4f 8b 0c ca 66 66 2e 0f 1f 84 00 00 00 00 00 4d 39 c8 0f 84 ? ? ? ? 4d 8b 40 08 41 39 50 10 75 ? 49 39 c0 0f 84 ? ? ? ? 4d 8b 40 18 4d 85 c0 0f 84 ? ? ? ? b8 e7 03 00 00 81 fa 99 9b fc 58";
const MARK_SAVED_SIG: &str = "55 48 83 ec 60 48 8d 6c 24 60 48 c7 45 f8 fe ff ff ff 48 8b 05 ? ? ? ? 48 85 c0 0f 84 ? ? ? ? 4c 8b 58 18 48 89 4d e8";

/// Globals, from where the game creates them.
const RUPIES_SIG: &str =
    "48 89 1d ${'} c5 f9 ef c0 c5 fa 7f 03 c5 fa 7f 43 10 48 c7 43 20 00 00 00 00";
const ITEMS_SIG: &str = "48 89 05 ${'} c4 41 11 ef ed c5 7a 7f 68 28 c5 7a 7f 68 38";
const STATS_SIG: &str = "48 89 35 ${'} c6 06 00 c5 f8 57 c0 c5 f8 11 46 08 48 c7 46 18 00 00 00 00";
const TRADE_STATS_SIG: &str =
    "48 89 35 ${'} c5 78 29 66 10 48 c7 46 20 00 00 00 00 c7 46 08 00 00 00 00";
const PRESETS_SIG: &str = "48 89 05 ${'} c7 00 b0 e0 7a 88 c6 40 04 00 48 8d 78 38";

const RUPIES: usize = 48;
const RUPIES_CAP: u64 = 999_999_999;
const VOUCHER: u32 = 0x0937_0A3A;
/// The item manager's map of held items: sentinel, buckets and mask; a node keeps the id at +16
/// and the item at +24, which keeps its count at +4.
const ITEMS_SENTINEL: usize = 17448;
const ITEMS_BUCKETS: usize = 17464;
const ITEMS_MASK: usize = 17488;
const STATS_SOLD: usize = 0x15A0;
const STATS_SOLD_SAVE: usize = 0x7D8;
const TRADE_STATS_COUNT: usize = 2916;
const TRADE_STATS_SAVE: usize = 2912;
const BATCH: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaleKind {
    Rupies,
    Vouchers,
}

#[derive(Default)]
struct Game {
    remove: usize,
    price: usize,
    in_preset: usize,
    add_rupies: usize,
    add_item: usize,
    item_cap: usize,
    mark_saved: usize,
    rupies: usize,
    items: usize,
    stats: usize,
    trade_stats: usize,
    presets: usize,
}

struct Job {
    kind: SaleKind,
    queue: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Outcome {
    pub kind: Option<SaleKind>,
    pub sold: u32,
    pub gained: u64,
    /// Sigils left because rupies or vouchers would have gone over the cap.
    pub capped: bool,
    pub running: bool,
}

static GAME: Mutex<Option<Game>> = Mutex::new(None);
static JOB: Mutex<Option<Job>> = Mutex::new(None);
static OUTCOME: Mutex<Outcome> = Mutex::new(Outcome {
    kind: None,
    sold: 0,
    gained: 0,
    capped: false,
    running: false,
});
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Batches run from auto repeat's input hook, so that must be in place too.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed) && super::auto_repeat::status().installed
}

pub fn outcome() -> Outcome {
    OUTCOME.lock().map(|outcome| *outcome).unwrap_or_default()
}

/// Sells these sigils (by instance id) over the next frames. Ignored while a sale runs.
pub fn sell(kind: SaleKind, instances: Vec<u32>) {
    let Ok(mut job) = JOB.lock() else {
        return;
    };
    if job.is_some() {
        return;
    }
    info!("Sigil sale: {kind:?} for {} sigils", instances.len());
    if let Ok(mut outcome) = OUTCOME.lock() {
        *outcome = Outcome {
            kind: Some(kind),
            running: true,
            ..Outcome::default()
        };
    }
    *job = Some(Job {
        kind,
        queue: instances,
    });
}

pub fn setup(process: &Process) -> Result<()> {
    let game = Game {
        remove: process.search_match_address(REMOVE_SIG)?,
        price: process.search_match_address(PRICE_SIG)?,
        in_preset: process.search_match_address(IN_PRESET_SIG)?,
        add_rupies: process.search_match_address(ADD_RUPIES_SIG)?,
        add_item: process.search_match_address(ADD_ITEM_SIG)?,
        item_cap: process.search_match_address(ITEM_CAP_SIG)?,
        mark_saved: process.search_match_address(MARK_SAVED_SIG)?,
        rupies: process.search_address(RUPIES_SIG)?,
        items: process.search_address(ITEMS_SIG)?,
        stats: process.search_address(STATS_SIG)?,
        trade_stats: process.search_address(TRADE_STATS_SIG)?,
        presets: process.search_address(PRESETS_SIG)?,
    };
    *GAME.lock().map_err(|_| anyhow!("poisoned"))? = Some(game);
    INSTALLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Runs the next batch of a sale, if one is waiting; called on the game thread.
pub(crate) fn tick() {
    let Ok(job) = JOB.try_lock() else {
        return;
    };
    if job.is_none() {
        return;
    }
    drop(job);
    {
        let Ok(mut last) = LAST_BATCH.try_lock() else {
            return;
        };
        if last.is_some_and(|at| at.elapsed() < BATCH_INTERVAL) {
            return;
        }
        *last = Some(Instant::now());
    }
    run_batch();
}

fn read<T: Copy>(address: usize) -> Option<T> {
    super::read_process_value::<T>(address as *const T)
}

/// The object a global points at.
fn object(global: usize) -> Option<usize> {
    read::<usize>(global).filter(|object| *object != 0)
}

impl Game {
    fn sigil_value(&self, manager: usize, instance: u32) -> u64 {
        let price: unsafe extern "system" fn(usize, u32) -> i32 =
            unsafe { std::mem::transmute(self.price) };
        unsafe { price(manager, instance) }.max(0) as u64
    }

    fn in_preset(&self, instance: u32) -> bool {
        let Some(presets) = object(self.presets) else {
            return true;
        };
        let in_preset: unsafe extern "system" fn(usize, u32) -> u8 =
            unsafe { std::mem::transmute(self.in_preset) };
        unsafe { in_preset(presets, instance) & 1 != 0 }
    }

    /// How many vouchers the player may still receive.
    fn voucher_room(&self) -> Option<u64> {
        let items = object(self.items)?;
        let cap: unsafe extern "system" fn(usize, u32) -> u32 =
            unsafe { std::mem::transmute(self.item_cap) };
        let cap = unsafe { cap(items, VOUCHER) } as u64;
        Some(cap.saturating_sub(held_items(items, VOUCHER) as u64))
    }

    fn rupies_room(&self) -> Option<u64> {
        let rupies = object(self.rupies)?;
        Some(RUPIES_CAP.saturating_sub(read::<u32>(rupies + RUPIES)? as u64))
    }

    fn mark_saved(&self, field: usize) {
        let mark: unsafe extern "system" fn(usize) =
            unsafe { std::mem::transmute(self.mark_saved) };
        unsafe { mark(field) };
    }
}

/// How many of an item the player holds, from the item manager's map.
fn held_items(items: usize, id: u32) -> u32 {
    let find = || -> Option<u32> {
        let sentinel = read::<usize>(items + ITEMS_SENTINEL)?;
        let buckets = read::<usize>(items + ITEMS_BUCKETS)?;
        let mask = read::<u64>(items + ITEMS_MASK)?;
        let bucket = buckets + 16 * (id as u64 & mask) as usize;
        let first = read::<usize>(bucket)?;
        let mut node = read::<usize>(bucket + 8)?;
        if node == sentinel {
            return None;
        }
        for _ in 0..4096 {
            if read::<u32>(node + 16)? == id {
                let item = read::<usize>(node + 24).filter(|item| *item != 0)?;
                return read::<u32>(item + 4);
            }
            if node == first {
                return None;
            }
            node = read::<usize>(node + 8)?;
        }
        None
    };
    find().unwrap_or(0)
}

/// Sells the next batch of the running sale, on the game thread.
fn run_batch() {
    let Ok(mut job_slot) = JOB.try_lock() else {
        return;
    };
    let Some(job) = job_slot.as_mut() else {
        return;
    };
    let Ok(game) = GAME.lock() else {
        return;
    };
    let Some(game) = game.as_ref() else {
        return;
    };
    let finish = |capped: bool| {
        if let Ok(mut outcome) = OUTCOME.lock() {
            outcome.running = false;
            outcome.capped |= capped;
            info!(
                "Sigil sale: done, {} sold for {} ({:?}){}",
                outcome.sold,
                outcome.gained,
                outcome.kind,
                if outcome.capped {
                    ", stopped at the cap"
                } else {
                    ""
                }
            );
        }
    };
    let Some(manager) = super::sigils::manager() else {
        *job_slot = None;
        finish(false);
        return;
    };
    // Only what is still there and still may be sold, read now.
    let Some(inventory) = super::sigils::inventory() else {
        return;
    };
    let sellable: HashSet<u32> = inventory
        .iter()
        .filter(|sigil| sigil.sellable())
        .map(|sigil| sigil.instance)
        .collect();

    let room = match job.kind {
        SaleKind::Rupies => game.rupies_room(),
        SaleKind::Vouchers => game.voucher_room(),
    };
    let Some(room) = room else {
        warn!("Sigil sale: could not read the rupies or vouchers held");
        *job_slot = None;
        finish(false);
        return;
    };

    let mut batch = Vec::new();
    let mut total = 0u64;
    let mut capped = false;
    while batch.len() < BATCH {
        let Some(&instance) = job.queue.last() else {
            break;
        };
        if !sellable.contains(&instance) || game.in_preset(instance) {
            job.queue.pop();
            continue;
        }
        let value = game.sigil_value(manager, instance);
        let gained = match job.kind {
            SaleKind::Rupies => total + value,
            SaleKind::Vouchers => (total + value) / 10,
        };
        if gained > room {
            capped = true;
            break;
        }
        job.queue.pop();
        total += value;
        batch.push(instance);
    }

    if !batch.is_empty() {
        let remove: unsafe extern "system" fn(usize, u32) =
            unsafe { std::mem::transmute(game.remove) };
        let gained = match job.kind {
            SaleKind::Rupies => {
                if let Some(rupies) = object(game.rupies) {
                    let add: unsafe extern "system" fn(usize, u32, u32) -> u32 =
                        unsafe { std::mem::transmute(game.add_rupies) };
                    unsafe { add(rupies, total as u32, 0xFF) };
                }
                for instance in &batch {
                    unsafe { remove(manager, *instance) };
                }
                if let Some(stats) = object(game.stats) {
                    if let Some(sold) = read::<i64>(stats + STATS_SOLD) {
                        unsafe { *((stats + STATS_SOLD) as *mut i64) = sold + batch.len() as i64 };
                        game.mark_saved(stats + STATS_SOLD_SAVE);
                    }
                }
                total
            }
            SaleKind::Vouchers => {
                for instance in &batch {
                    unsafe { remove(manager, *instance) };
                }
                let vouchers = total / 10;
                if let Some(items) = object(game.items) {
                    let add: unsafe extern "system" fn(usize, u32, i32, u8) =
                        unsafe { std::mem::transmute(game.add_item) };
                    unsafe { add(items, VOUCHER, vouchers as i32, 1) };
                }
                if let Some(stats) = object(game.trade_stats) {
                    if let Some(count) = read::<u32>(stats + TRADE_STATS_COUNT) {
                        unsafe { *((stats + TRADE_STATS_COUNT) as *mut u32) = count + 1 };
                        game.mark_saved(stats + TRADE_STATS_SAVE);
                    }
                }
                vouchers
            }
        };
        if let Ok(mut outcome) = OUTCOME.lock() {
            outcome.sold += batch.len() as u32;
            outcome.gained += gained;
        }
        info!("Sigil sale: sold {} for {gained}", batch.len());
    }

    if capped || job.queue.is_empty() {
        *job_slot = None;
        finish(capped);
    }
}
