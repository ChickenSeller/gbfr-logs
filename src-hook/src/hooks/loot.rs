//! The items each quest's result gives, for the combat log window.
//!
//! The result screen's reward controller (`ControllerResultReward`, game 2.1.1 0x14317AD80)
//! builds the reward list and grants each entry through the function that adds items to the
//! player's items (0x140350FB0, `add(items, id, count, flag)`). Items added while the reward
//! function runs are the quest's rewards, and so are those added during the quest itself (from
//! its load to the end of the battle: some quests give items on the way). Anything added in
//! town (shops, trades) is not.
//!
//! Totals live in an environment variable of the game process, like auto repeat's switch: they
//! outlive a reload of the hook and start over when the game restarts.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use log::info;
use retour::static_detour;

use crate::process::Process;

static_detour! {
    pub(crate) static AddItem: unsafe extern "system" fn(usize, u32, i32, u8);
    pub(crate) static GrantRewards: unsafe extern "system" fn(usize, usize, i32, usize, u8, u32) -> usize;
}

const ADD_ITEM_SIG: &str = "55 41 57 41 56 41 55 41 54 56 57 53 48 81 ec 98 03 00 00 48 8d ac 24 80 00 00 00 48 c7 85 10 03 00 00 fe ff ff ff 45 85 c0";
const GRANT_REWARDS_SIG: &str = "55 41 57 41 56 41 55 41 54 56 57 53 48 81 ec ? ? ? ? 48 8d ac 24 ? ? ? ? c5 f8 29 b5 ? ? ? ? 48 c7 85 ? ? ? ? ? ? ? ? 4c 89 cf 45 89 c7";

const REMEMBERED: &str = "GBFR_LOGS_LOOT";

/// How deep the game is in the reward function (it does not call itself, but be safe).
static GRANTING: AtomicU32 = AtomicU32::new(0);
/// Between a quest's load (or its first damage) and the end of its battle.
static IN_QUEST: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Loot {
    /// The latest quest's rewards, in the order they came.
    last: Vec<(u32, i64)>,
    totals: Vec<(u32, i64)>,
    quests: u32,
    /// A quest was loaded since the last rewards: the next ones start a new quest.
    new_quest: bool,
    /// The battle ended since: the next item gained in a quest (not a result reward, which the
    /// game grants around the end) starts a new quest. "Retry" loads no quest state, so this
    /// is what tells quests apart while auto repeat runs.
    ended: bool,
}

static LOOT: Mutex<Option<Loot>> = Mutex::new(None);

/// What the combat log shows.
pub struct Summary {
    pub quests: u32,
    /// The latest quest is still being played (its items so far).
    pub in_progress: bool,
    pub last: Vec<(String, i64)>,
    pub totals: Vec<(String, i64)>,
}

/// Where gained items go as events, for the app's combat log.
static TX: OnceLock<crate::event::Tx> = OnceLock::new();

pub fn setup(process: &Process, tx: crate::event::Tx) -> Result<()> {
    let _ = TX.set(tx);
    restore();
    let add = process.search_match_address(ADD_ITEM_SIG)?;
    let grant = process.search_match_address(GRANT_REWARDS_SIG)?;
    unsafe {
        AddItem.initialize(std::mem::transmute(add), |items, id, count, flag| {
            let granting = GRANTING.load(Ordering::Relaxed) > 0;
            if count > 0 && (granting || IN_QUEST.load(Ordering::Relaxed)) {
                record(id, i64::from(count), granting);
            } else if count != 0 {
                // DIAGNOSTIC: to check nothing a quest gives is missed.
                info!("Item added outside a quest: {} x{count} (flag {flag})", name(id));
            }
            AddItem.call(items, id, count, flag)
        })?;
        GrantRewards.initialize(std::mem::transmute(grant), |a, b, c, d, e, f| {
            GRANTING.fetch_add(1, Ordering::Relaxed);
            let result = GrantRewards.call(a, b, c, d, e, f);
            GRANTING.fetch_sub(1, Ordering::Relaxed);
            result
        })?;
        AddItem.enable()?;
        GrantRewards.enable()?;
    }
    info!("Quest rewards are recorded");
    Ok(())
}

/// A quest is loading: its rewards, when they come, replace the previous quest's.
pub fn quest_loaded() {
    IN_QUEST.store(true, Ordering::Relaxed);
    if let Ok(mut loot) = LOOT.lock() {
        loot.get_or_insert_with(Loot::default).new_quest = true;
    }
    info!("Quest rewards: a quest is loading");
}

/// Damage was dealt: a quest is on, even if its load came before the hook.
pub fn in_battle() {
    IN_QUEST.store(true, Ordering::Relaxed);
}

/// The battle ended: what comes next is the result's rewards, then town.
pub fn battle_ended() {
    IN_QUEST.store(false, Ordering::Relaxed);
    if let Ok(mut loot) = LOOT.lock() {
        loot.get_or_insert_with(Loot::default).ended = true;
    }
}

fn record(id: u32, count: i64, granting: bool) {
    let Ok(mut guard) = LOOT.lock() else {
        return;
    };
    let loot = guard.get_or_insert_with(Loot::default);
    if loot.new_quest || loot.quests == 0 || (loot.ended && !granting) {
        loot.new_quest = false;
        loot.ended = false;
        loot.last.clear();
        loot.quests += 1;
    }
    add_to(&mut loot.last, id, count);
    add_to(&mut loot.totals, id, count);
    if let Some(tx) = TX.get() {
        let _ = tx.send(protocol::Message::ItemGained(protocol::ItemGainedEvent {
            item_id: id,
            count: count as i32,
            reward: granting,
        }));
    }
    info!(
        "Quest {}: {} x{count}",
        if granting { "reward" } else { "item on the way" },
        name(id)
    );
    remember(loot);
}

fn add_to(list: &mut Vec<(u32, i64)>, id: u32, count: i64) {
    match list.iter_mut().find(|(item, _)| *item == id) {
        Some((_, total)) => *total += count,
        None => list.push((id, count)),
    }
}

/// The rewards so far, or `None` before the first.
pub fn summary() -> Option<Summary> {
    let guard = LOOT.lock().ok()?;
    let loot = guard.as_ref().filter(|loot| loot.quests > 0)?;
    let named = |list: &[(u32, i64)]| {
        list.iter()
            .map(|(id, count)| (name(*id), *count))
            .collect::<Vec<_>>()
    };
    let mut totals = named(&loot.totals);
    totals.sort_by(|a, b| b.1.cmp(&a.1));
    Some(Summary {
        quests: loot.quests,
        in_progress: IN_QUEST.load(Ordering::Relaxed) && !loot.new_quest && !loot.ended,
        last: named(&loot.last),
        totals,
    })
}

/// Starts the totals over (the window's button).
pub fn clear() {
    if let Ok(mut guard) = LOOT.lock() {
        let loot = guard.insert(Loot::default());
        remember(loot);
    }
    info!("Quest rewards cleared");
}

fn name(id: u32) -> String {
    static NAMES: OnceLock<HashMap<u32, String>> = OnceLock::new();
    NAMES
        .get_or_init(|| parse_names(include_str!("../../../src-tauri/lang/zh-CN/items.json")))
        .get(&id)
        .cloned()
        .unwrap_or_else(|| format!("物品 {id:08X}"))
}

fn parse_names(json: &str) -> HashMap<u32, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        text: String,
    }
    serde_json::from_str::<HashMap<String, Entry>>(json)
        .map(|entries| {
            entries
                .into_iter()
                .filter_map(|(key, entry)| u32::from_str_radix(&key, 16).ok().map(|id| (id, entry.text)))
                .collect()
        })
        .unwrap_or_default()
}

/// `quests|id:count,..|id:count,..`: the latest quest's rewards, then the totals.
fn remember(loot: &Loot) {
    let list = |items: &[(u32, i64)]| {
        items
            .iter()
            .map(|(id, count)| format!("{id:x}:{count}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    std::env::set_var(
        REMEMBERED,
        format!("{}|{}|{}", loot.quests, list(&loot.last), list(&loot.totals)),
    );
}

fn restore() {
    let Ok(value) = std::env::var(REMEMBERED) else {
        return;
    };
    let mut parts = value.split('|');
    let quests = parts.next().and_then(|q| q.parse().ok()).unwrap_or(0);
    let list = |part: Option<&str>| {
        part.unwrap_or("")
            .split(',')
            .filter_map(|entry| {
                let (id, count) = entry.split_once(':')?;
                Some((u32::from_str_radix(id, 16).ok()?, count.parse().ok()?))
            })
            .collect::<Vec<(u32, i64)>>()
    };
    let last = list(parts.next());
    let totals = list(parts.next());
    if let Ok(mut guard) = LOOT.lock() {
        *guard = Some(Loot {
            last,
            totals,
            quests,
            new_quest: true,
            ended: false,
        });
    }
    info!("Quest rewards: kept {quests} quests from before the hook was reloaded");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_names_load() {
        assert_eq!(name(0x0937_0A3A), "万事屋抽奖券");
        assert_eq!(name(0x1234_5678), "物品 12345678");
    }
}
