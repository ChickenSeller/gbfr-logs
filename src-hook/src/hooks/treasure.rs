//! Plugin: open the quest's treasure boxes without walking up to them.
//!
//! A treasure box (`BaTreasureBox`) keeps its state at +0x40; 1 is closed and ready to open. Its
//! vtable has the function the game calls when someone interacts with it (slot 44, game 2.1.1
//! 0x1432979C0): given the interacting player's handle, it opens the box if that is the local
//! player, exactly as pressing the interact button next to it does. The box's per-frame update
//! (slot 115) runs on the game thread; while this plugin is on, a closed box calls its interact
//! function there with the local player's handle, once.
//!
//! Solo and online: the interact function only opens the box for the local player, as pressing
//! the button does.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use log::info;
use retour::static_detour;

use crate::process::Process;

static_detour! {
    pub(crate) static TreasureBoxUpdate: unsafe extern "system" fn(usize, f32) -> usize;
}

const TREASURE_BOX: &str = ".?AVBaTreasureBox@@";
const UPDATE_SLOT: usize = 115;
const INTERACT_SLOT: usize = 44;
/// The player manager global, from the interact function: `mov rcx, [manager]; test rcx, rcx;
/// jz; mov rax, [rcx]; call [rax+4C0h]` (the local player), then `[[player+28h]+18h]`.
const PLAYER_MANAGER_SIG: &str =
    "48 8b 0d ${'} 48 85 c9 74 ? 48 8b 01 ff 90 c0 04 00 00 48 85 c0 74 ? 48 8b 40 28 4c 8b 78 18";
const LOCAL_PLAYER_SLOT: usize = 0x4C0;

const STATE: usize = 0x40;
const STATE_CLOSED: u32 = 1;
/// A box that stays closed after being opened (e.g. it needs a key) is tried again this late.
const RETRY_AFTER: Duration = Duration::from_secs(5);

static INSTALLED: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static INTERACT: AtomicUsize = AtomicUsize::new(0);
static PLAYER_MANAGER: AtomicUsize = AtomicUsize::new(0);
static TRIED: Mutex<Option<HashMap<usize, Instant>>> = Mutex::new(None);

/// The interacting player, as the interact function compares it with the local player.
#[repr(C)]
#[derive(Clone, Copy)]
struct PlayerHandle {
    id: u32,
    _pad: u32,
    a: u64,
    b: u64,
}

pub fn setup(process: &Process) -> Result<()> {
    let manager = process.search_address(PLAYER_MANAGER_SIG)?;
    let vtable = process
        .find_vtables(TREASURE_BOX)?
        .into_iter()
        .find(|(offset, _)| *offset == 0)
        .map(|(_, vtable)| vtable)
        .ok_or_else(|| anyhow!("BaTreasureBox has no primary vtable"))?;
    let slot = |index: usize| unsafe { *((vtable + index * 8) as *const usize) };
    let (update, interact) = (slot(UPDATE_SLOT), slot(INTERACT_SLOT));
    info!(
        "Treasure boxes: update {update:#x}, interact {interact:#x}, player manager {manager:#x}"
    );
    PLAYER_MANAGER.store(manager, Ordering::Relaxed);
    INTERACT.store(interact, Ordering::Relaxed);
    unsafe {
        TreasureBoxUpdate.initialize(std::mem::transmute(update), |this, delta| {
            open_if_closed(this);
            TreasureBoxUpdate.call(this, delta)
        })?;
        TreasureBoxUpdate.enable()?;
    }
    INSTALLED.store(true, Ordering::Relaxed);
    Ok(())
}

fn open_if_closed(this: usize) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let state = super::read_process_value::<u32>((this + STATE) as *const u32);
    if state != Some(STATE_CLOSED) {
        return;
    }
    {
        let Ok(mut tried) = TRIED.lock() else {
            return;
        };
        let tried = tried.get_or_insert_with(HashMap::new);
        if tried
            .get(&this)
            .is_some_and(|at| at.elapsed() < RETRY_AFTER)
        {
            return;
        }
        tried.retain(|_, at| at.elapsed() < RETRY_AFTER);
        tried.insert(this, Instant::now());
    }
    let Some(handle) = local_player_handle() else {
        return;
    };
    let interact: unsafe extern "system" fn(usize, *const PlayerHandle) -> usize =
        unsafe { std::mem::transmute(INTERACT.load(Ordering::Relaxed)) };
    unsafe { interact(this, &handle) };
    info!("Treasure boxes: opened {this:#x}");
}

/// The local player's handle, the way the interact function finds it.
fn local_player_handle() -> Option<PlayerHandle> {
    let manager =
        super::read_process_value::<usize>(PLAYER_MANAGER.load(Ordering::Relaxed) as *const usize)
            .filter(|manager| *manager != 0)?;
    let vtable = super::read_process_value::<usize>(manager as *const usize)?;
    let local_player =
        super::read_process_value::<usize>((vtable + LOCAL_PLAYER_SLOT) as *const usize)?;
    let local_player: unsafe extern "system" fn(usize) -> usize =
        unsafe { std::mem::transmute(local_player) };
    let player = unsafe { local_player(manager) };
    if player == 0 {
        return None;
    }
    let entity = super::read_process_value::<usize>((player + 0x28) as *const usize)?;
    let owner = super::read_process_value::<usize>((entity + 0x18) as *const usize)
        .filter(|owner| *owner != 0)?;
    super::read_process_value::<PlayerHandle>((owner + 56) as *const PlayerHandle)
}

pub fn installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

pub fn set_enabled(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        info!(
            "Treasure boxes auto open {}",
            if enabled { "on" } else { "off" }
        );
    }
}
