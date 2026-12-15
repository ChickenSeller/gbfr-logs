//! Plugin: allow the game's own auto and assist battle where a quest forbids them (the Endless
//! challenge quests, for instance).
//!
//! The game asks one function whether the quest in progress allows them (game 2.1.1
//! 0x14020C8F0); its callers then copy the player's setting (+0x10 of the global at 0x147D2AD10)
//! into the flags in use (+17 / +18 of 0x14712BEA0), or clear them when it says no. By quest id
//! class ((id >> 20) & 0xF): story quests (1) follow the story difficulty and the quest script's
//! "disable assist" term, class 3 the script term (+3662 of 0x147D596D0), and the rest are refused
//! in game mode 5 (+4 of 0x147D29198) and for quests 0x40Bxxx.
//!
//! While this plugin is on and the session is solo, a refusal outside the story becomes an
//! allowance, so the player's own setting applies.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use anyhow::Result;
use log::info;
use retour::static_detour;

use crate::process::Process;

static_detour! {
    pub(crate) static AssistAllowed: unsafe extern "system" fn() -> u8;
}

/// `bool AssistAllowed()`: `sub rsp, 28h; mov rcx, [quest manager]; lea rdx, [rsp+24h]; call
/// (current quest id)`, then the id class tests.
const ASSIST_ALLOWED_SIG: &str = "48 83 ec 28 48 8b 0d ? ? ? ? 48 8d 54 24 24 e8 ? ? ? ? 8b 4c 24 24 89 c8 c1 e8 14 89 c2 80 e2 0f 80 fa 06 74 ? 83 e0 0f 83 f8 03 74 ?";
/// The quest manager global the function reads (`mov rcx, [rip+X]` at +4).
const QUEST_MANAGER_SIG: &str =
    "48 83 ec 28 48 8b 0d ${'} 48 8d 54 24 24 e8 ? ? ? ? 8b 4c 24 24 89 c8 c1 e8 14";
/// The current quest id function it calls (`call rel32` at +16).
const CURRENT_QUEST_SIG: &str =
    "48 83 ec 28 48 8b 0d ? ? ? ? 48 8d 54 24 24 e8 ${'} 8b 4c 24 24 89 c8 c1 e8 14";
const STORY_CLASS: u32 = 1;

static INSTALLED: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static QUEST_MANAGER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static CURRENT_QUEST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The last quest a refusal was lifted for, to log each quest once.
static LIFTED_FOR: AtomicU32 = AtomicU32::new(0);

pub fn setup(process: &Process) -> Result<()> {
    let function = process.search_match_address(ASSIST_ALLOWED_SIG)?;
    QUEST_MANAGER.store(
        process.search_address(QUEST_MANAGER_SIG)?,
        Ordering::Relaxed,
    );
    CURRENT_QUEST.store(
        process.search_address(CURRENT_QUEST_SIG)?,
        Ordering::Relaxed,
    );
    info!("Assist unlock: check {function:#x}");
    unsafe {
        AssistAllowed.initialize(std::mem::transmute(function), || {
            let allowed = AssistAllowed.call();
            if allowed & 1 != 0 || !ENABLED.load(Ordering::Relaxed) || super::auto_repeat::online()
            {
                return allowed;
            }
            let quest = current_quest().unwrap_or(0);
            if (quest >> 20) & 0xF == STORY_CLASS {
                return allowed;
            }
            if LIFTED_FOR.swap(quest, Ordering::Relaxed) != quest {
                info!("Assist unlock: allowed auto/assist battle in quest {quest:#x}");
            }
            1
        })?;
        AssistAllowed.enable()?;
    }
    INSTALLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// The quest in progress, the way the check itself reads it.
fn current_quest() -> Option<u32> {
    let manager =
        super::read_process_value::<usize>(QUEST_MANAGER.load(Ordering::Relaxed) as *const usize)
            .filter(|manager| *manager != 0)?;
    let function = CURRENT_QUEST.load(Ordering::Relaxed);
    if function == 0 {
        return None;
    }
    let function: unsafe extern "system" fn(usize, *mut u32) -> usize =
        unsafe { std::mem::transmute(function) };
    let mut quest = 0u32;
    unsafe { function(manager, &mut quest) };
    Some(quest)
}

pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

pub fn set_enabled(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        info!("Assist unlock {}", if enabled { "on" } else { "off" });
    }
}
