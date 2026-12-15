//! Plugin: repeat the quest automatically and skip through its result screen.
//!
//! The result screen is a UI behaviour tree (`ui::action::fsm::Result*`). Each of its steps asks,
//! every frame it runs, whether an input action was just pressed, through one function
//! (`InputPressed` here; game 2.1.1 0x140AA65E0). While this plugin is on, that function answers
//! "pressed" for the one action the running step is waiting for, and only while that step runs:
//!
//! - `ResultValuateInput` (the rating pages): action 16, which first skips the page's animation
//!   and then goes on to the next page.
//! - The last page (`ControllerResultReward`, page state 6 at +0x560, tracked through its own
//!   input function `RewardPageInput`, 0x143175E20) has a footer button for "retry": a generic
//!   UI button (`UiButtonUpdate`, game 2.1.1 0x1433BAD90) bound to action 6 at +0x60, whose press
//!   callback (0x14317EBD0) reserves the retry. Hidden buttons share action 6 with do-nothing
//!   callbacks. A gamepad press reaches the button through a bit mask rather than
//!   `InputPressed`, but the button asks `InputPressed` too, so answering it presses it.
//! - Reserving enters `ResultRetryDialog` nodes: +0x54 set and +0x55 = 1 means retry is reserved
//!   (0: cancelled again). On the reserved node, action 16 continues, which starts the quest
//!   again.
//! - `ResultDoneConfirmDialog` (asks to confirm leaving the result screen): for a few seconds
//!   after the plugin continued with retry reserved, action 16 confirms it.
//!
//! No key or button is simulated, so nothing else in the game sees a press. The step only polls
//! once the game accepts input on it, so the game's own fades and waits still apply.
//!
//! Solo only: in an online session (network mode 3) the plugin does nothing.

use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;

use anyhow::{anyhow, Result};
use log::{info, warn};
use retour::static_detour;

use crate::process::Process;

static_detour! {
    pub(crate) static InputPressed: unsafe extern "system" fn(u32, u32, u32, usize) -> usize;
    pub(crate) static ValuateInputUpdate: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static RetryDialogUpdate: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static UiButtonUpdate: unsafe extern "system" fn(usize, usize, usize) -> usize;
    pub(crate) static RewardPageInput: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static CountdownSetup: unsafe extern "system" fn(usize, usize, usize);
    pub(crate) static DoneConfirmStart: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static CheckConditionUpdate: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static RetryCountCheckUpdate: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static RewardControllerUpdate: unsafe extern "system" fn(usize, usize, usize, f32) -> usize;
}

/// `bool InputPressed(device, action, edge, std::function* filter)`; it frees `filter`, so it
/// is always called through.
const INPUT_PRESSED_SIG: &str = "55 41 57 41 56 56 57 53 48 81 ec 98 01 00 00 48 8d ac 24 80 00 00 00 48 c7 85 10 01 00 00 fe ff ff ff 4d 89 ce 44 89 c6 89 d7 b8 bf 00 00 00 85 c9 75 2e";
/// A generic UI button's per-frame input check (footer buttons such as "retry").
const UI_BUTTON_UPDATE_SIG: &str = "41 57 41 56 41 55 41 54 56 57 55 53 48 81 ec 88 00 00 00 c5 f8 29 74 24 70 48 89 ce 48 8b 81 10 01 00 00 48 85 c0 74 ? 8b 78 18 83 ff 0b";
/// The result page's own input: continue (action 16) on the last page.
const REWARD_PAGE_INPUT_SIG: &str = "41 57 41 56 41 55 41 54 56 57 55 53 48 83 ec 68 80 79 24 00 0f 85 ? ? ? ? 48 89 ce 8b 41 20 83 e0 01 0f 84 ? ? ? ? 41 b7 01 31 c0 4c 8d";
/// Starts the last page's countdown (game 2.1.1 0x140C31D80); its argument is the result screen
/// object the countdown's end acts on.
const COUNTDOWN_SETUP_SIG: &str = "55 41 57 41 56 41 55 41 54 56 57 53 48 83 ec 78 48 8d 6c 24 70 48 c7 45 00 fe ff ff ff 49 89 cc 48 8b b9 b0 01 00 00 48 85 ff";
/// What the countdown does when it runs out (0x140C32490): leaves the result screen, keeping
/// retry as reserved. Called with a pointer to the result screen object.
const COUNTDOWN_END_SIG: &str = "56 57 53 48 83 ec 30 48 8b 31 48 8b 0d ? ? ? ? 48 8d 54 24 20 41 b8 ab 4e f1 51 e8 ? ? ? ? 48 8b 44 24 20 48 85 c0 0f 84 ? ? ? ? 80 78 38 00 74";
/// A UI button's bound action.
const BUTTON_ACTION: usize = 0x60;
/// `ControllerResultReward` page state; 6 is the last page, waiting to continue.
const REWARD_PAGE_STATE: usize = 0x560;
/// Reward page byte that is 0 when its retry button does nothing (95 otherwise, game 2.1.1);
/// seen with the sigil inventory full.
const REWARD_RETRY_USABLE: usize = 0x7F5;
const LAST_PAGE: u32 = 6;
/// How recently the last page must have updated for a retry button to be pressed.
const LAST_PAGE_FRESH: Duration = Duration::from_millis(500);
/// The network session global, from `mov rax, [session]; mov eax, [rax+4]; cmp eax, 3`.
const SESSION_SIG: &str =
    "48 8b 05 ${'} 8b 40 04 83 f8 03 75 ? 48 8b 0d ? ? ? ? e8 ? ? ? ? 83 f8 ff";
/// Session mode while in an online lobby or quest.
const SESSION_ONLINE: u32 = 3;

const VALUATE_INPUT: &str = ".?AVResultValuateInput@action@fsm@ui@@";
const RETRY_DIALOG: &str = ".?AVResultRetryDialog@action@fsm@ui@@";
const CHECK_CONDITION: &str = ".?AVResultCheckCondition@condition@fsm@ui@@";
/// Passes when the retries in a row reach a multiple of 10 (game 2.1.1 0x141D9E3A0, slot 5).
const RETRY_COUNT_CHECK: &str = ".?AVResultRetryCountCheck@condition@fsm@ui@@";
/// Behaviour-tree node result for "failed".
const NODE_FAILED: usize = 3;
const REWARD_CONTROLLER: &str = ".?AVControllerResultReward@component@ui@@";
/// `ControllerResultReward` per-frame function that moves the reward list cursor (slot 31).
const REWARD_CONTROLLER_SLOT: usize = 31;
const DONE_CONFIRM_DIALOG: &str = ".?AVResultDoneConfirmDialog@action@fsm@ui@@";
/// `ResultRetryDialog` fields: whether the node shows the reservation, and whether retry is
/// reserved (1) or was cancelled (0).
const RETRY_SETS_LABEL: usize = 0x54;
const RETRY_LABEL_IS_RETRY: usize = 0x55;
/// How long after continuing with retry reserved the leave dialog is confirmed.
const CONFIRM_WINDOW: Duration = Duration::from_secs(5);

const ACTION_NEXT: u32 = 16;
const ACTION_RETRY: u32 = 6;

/// Why the plugin last turned itself off, for the plugins window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StopReason {
    None = 0,
    CountReached = 1,
}

impl StopReason {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::CountReached,
            _ => Self::None,
        }
    }
}

static INSTALLED: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Retries allowed since turned on; negative means no limit. Follows the window's options live.
static LIMIT: AtomicI64 = AtomicI64::new(-1);
/// Retries made since turned on.
static DONE: AtomicI64 = AtomicI64::new(0);
static STOP_REASON: AtomicU8 = AtomicU8::new(StopReason::None as u8);
/// Set when a result screen starts; the first retry of that screen counts, later frames of the
/// same screen do not.
static RESULT_PENDING: AtomicBool = AtomicBool::new(false);
static ONLINE: AtomicBool = AtomicBool::new(false);
/// This result screen: the retry button was pressed, and retry is reserved.
static RETRY_PRESSED: AtomicBool = AtomicBool::new(false);
/// A click on the retry button in progress: the questions it asked on the frame it was pressed.
static CLICK: Mutex<Option<usize>> = Mutex::new(None);
/// Clicks on the retry button this result screen; it toggles, so a few are allowed.
static CLICKS: AtomicU8 = AtomicU8::new(0);
const MAX_CLICKS: u8 = 3;
/// Finishing: the count is reached so the last page cancels the
/// retry that carried over from the previous quest and leaves the result screen.
static FINISHING: AtomicBool = AtomicBool::new(false);
static FINISH_REASON: AtomicU8 = AtomicU8::new(StopReason::None as u8);
/// Whether this result screen came from a retry the plugin made, so retry is reserved again.
static CARRIED: AtomicBool = AtomicBool::new(false);
/// This result screen showed retry cancelled (or never had it reserved).
static CANCELLED: AtomicBool = AtomicBool::new(false);
/// The result screen object of the running countdown, and the countdown's end.
static COUNTDOWN_OWNER: AtomicUsize = AtomicUsize::new(0);
static COUNTDOWN_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// A countdown older than this is not this result screen's.
const COUNTDOWN_FRESH: Duration = Duration::from_secs(180);
static COUNTDOWN_END: AtomicUsize = AtomicUsize::new(0);
/// The last cancelled retry node the plugin reserved retry on again.
static TOGGLED_NODE: AtomicUsize = AtomicUsize::new(0);
static RESERVED: AtomicBool = AtomicBool::new(false);
static LAST_PAGE_AT: Mutex<Option<Instant>> = Mutex::new(None);
static SESSION: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The action the result step running on this thread waits for; 0 outside those steps.
    static WANTED: Cell<u32> = const { Cell::new(0) };
    /// While the retry button updates: which of its questions about action 6 to answer "yes"
    /// (they come in order: pressed, held, released), and how many it asked so far.
    static BUTTON_ANSWER: Cell<Option<usize>> = const { Cell::new(None) };
    static BUTTON_QUERIES: Cell<usize> = const { Cell::new(0) };
    /// The retry node being updated, while the plugin reserves retry on it again.
    static NODE: Cell<usize> = const { Cell::new(0) };
}

pub fn setup(process: &Process) -> Result<()> {
    let input = process.search_match_address(INPUT_PRESSED_SIG)?;
    match process.search_address(SESSION_SIG) {
        Ok(session) => SESSION.store(session, Ordering::Relaxed),
        Err(_) => warn!("Auto repeat: session global not found; online play is not detected"),
    }

    info!("Auto repeat: input check and session found, looking up the result steps");
    let valuate = vtable_function(process, VALUATE_INPUT, true, 2)?;
    let retry = vtable_function(process, RETRY_DIALOG, false, 5)?;
    let confirm = vtable_function(process, DONE_CONFIRM_DIALOG, false, 9).ok();
    let button = process.search_match_address(UI_BUTTON_UPDATE_SIG)?;
    let page_input = process.search_match_address(REWARD_PAGE_INPUT_SIG)?;
    let countdown_setup = process.search_match_address(COUNTDOWN_SETUP_SIG)?;
    COUNTDOWN_END.store(
        process.search_match_address(COUNTDOWN_END_SIG)?,
        Ordering::Relaxed,
    );
    info!(
        "Auto repeat: input {input:#x}, valuate {valuate:#x}, retry {retry:#x}, confirm {confirm:x?}, button {button:#x}, page input {page_input:#x}, session {:#x}",
        SESSION.load(Ordering::Relaxed)
    );

    unsafe {
        InputPressed.initialize(std::mem::transmute(input), input_pressed)?;
        ValuateInputUpdate.initialize(std::mem::transmute(valuate), |this| {
            // The rating pages come before the retry page on every result screen.
            new_result_screen();
            step(this, ACTION_NEXT, |this| ValuateInputUpdate.call(this))
        })?;
        RetryDialogUpdate.initialize(std::mem::transmute(retry), retry_dialog_update)?;
        UiButtonUpdate.initialize(std::mem::transmute(button), ui_button_update)?;
        RewardPageInput.initialize(std::mem::transmute(page_input), reward_page_input)?;
        InputPressed.enable()?;
        ValuateInputUpdate.enable()?;
        RetryDialogUpdate.enable()?;
        UiButtonUpdate.enable()?;
        RewardPageInput.enable()?;
        CountdownSetup.initialize(std::mem::transmute(countdown_setup), |owner, a, b| {
            COUNTDOWN_OWNER.store(owner, Ordering::Relaxed);
            if let Ok(mut at) = COUNTDOWN_AT.lock() {
                *at = Some(Instant::now());
            }
            info!("Auto repeat: countdown started for {owner:#x}");
            CountdownSetup.call(owner, a, b)
        })?;
        CountdownSetup.enable()?;
        if let Some(confirm) = confirm {
            DoneConfirmStart.initialize(std::mem::transmute(confirm), |this| {
                let result = DoneConfirmStart.call(this);
                on_done_confirm(this);
                result
            })?;
            DoneConfirmStart.enable()?;
        }
    }
    // Probes only: which conditions the result tree checks, and the result page's state.
    if let Ok(check) = vtable_function(process, CHECK_CONDITION, false, 5) {
        unsafe {
            CheckConditionUpdate.initialize(std::mem::transmute(check), |this| {
                let result = CheckConditionUpdate.call(this);
                let kind = super::read_process_value::<u32>((this + 56) as *const u32);
                probe_once(this ^ (result << 60), || {
                    format!("check condition {this:#x} kind {kind:?} -> {result}")
                });
                result
            })?;
            CheckConditionUpdate.enable()?;
        }
    }
    // Every 10th retry in a row (game 2.1.1) this check passes: the game cancels the reservation
    // and asks "continue this quest?" with "no" selected. While the plugin is on it fails, as on
    // any other retry.
    match vtable_function(process, RETRY_COUNT_CHECK, false, 5) {
        Ok(count_check) => unsafe {
            RetryCountCheckUpdate.initialize(std::mem::transmute(count_check), |this| {
                let result = RetryCountCheckUpdate.call(this);
                if active() && result != NODE_FAILED {
                    probe_once(this, || {
                        format!("skipped the game's retry count check {this:#x} ({result})")
                    });
                    return NODE_FAILED;
                }
                result
            })?;
            RetryCountCheckUpdate.enable()?;
        },
        Err(e) => warn!("Auto repeat: retry count check not found, stops every 10 retries: {e}"),
    }
    if let Ok(controller) =
        vtable_function(process, REWARD_CONTROLLER, false, REWARD_CONTROLLER_SLOT)
    {
        unsafe {
            RewardControllerUpdate.initialize(
                std::mem::transmute(controller),
                |this, a, b, delta| {
                    let state = super::read_process_value::<u32>((this + 0x560) as *const u32);
                    let flags =
                        super::read_process_value::<[u8; 6]>((this + 0x7F0) as *const [u8; 6]);
                    let key = this
                        ^ ((state.unwrap_or(0) as usize) << 40)
                        ^ flags.map_or(0, |f| {
                            u64::from_le_bytes([f[0], f[1], f[2], f[3], f[4], f[5], 0, 0]) as usize
                        }) << 8;
                    probe_once(key, || {
                        format!("reward page {this:#x} state {state:?} flags 7F0..7F5 {flags:?}")
                    });
                    RewardControllerUpdate.call(this, a, b, delta)
                },
            )?;
            RewardControllerUpdate.enable()?;
        }
    }
    INSTALLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// A function of a result step's vtable. Most steps update in slot 5 and start in slot 9; the
/// rating page forwards its update to its component sub-object (the vtable at a non-zero
/// offset), slot 2.
fn vtable_function(process: &Process, class: &str, component: bool, slot: usize) -> Result<usize> {
    let vtables = process.find_vtables(class)?;
    let (_, vtable) = vtables
        .iter()
        .find(|(offset, _)| (*offset != 0) == component)
        .ok_or_else(|| anyhow!("{class} has no such vtable"))?;
    let vtable = *vtable;
    let function = unsafe { *((vtable + slot * 8) as *const usize) };
    // Shared do-nothing stubs would hook every step; a real update is in its own function.
    if function == 0 {
        return Err(anyhow!("{class} update is null"));
    }
    Ok(function)
}

fn input_pressed(device: u32, action: u32, edge: u32, filter: usize) -> usize {
    // The game asks this on its own thread every frame: a sigil sale runs its batches here.
    super::sigil_sale::tick();
    let pressed = unsafe { InputPressed.call(device, action, edge, filter) };
    probe_input(action, edge, pressed & 0xFF != 0);
    if action == ACTION_RETRY && WANTED.with(Cell::get) == ACTION_RETRY {
        WANTED.with(|wanted| wanted.set(0));
        let node = NODE.with(Cell::get);
        TOGGLED_NODE.store(node, Ordering::Relaxed);
        CLICKS.fetch_add(1, Ordering::Relaxed);
        info!("Auto repeat: toggling retry on node {node:#x}");
        if let Ok(mut at) = TOGGLED_AT.lock() {
            *at = Some(Instant::now());
        }
        return 1;
    }
    if action == ACTION_RETRY {
        if let Some(answer) = BUTTON_ANSWER.with(Cell::get) {
            let index = BUTTON_QUERIES.with(|queries| {
                let index = queries.get();
                queries.set(index + 1);
                index
            });
            if index == answer {
                return 1;
            }
        }
    }
    let wanted = WANTED.with(Cell::get);
    if wanted != 0 && wanted == action {
        match action {
            // Continuing with retry reserved is what starts the quest again.
            ACTION_NEXT if RESERVED.load(Ordering::Relaxed) => count_retry(),
            _ => {}
        }
        return 1;
    }
    if action == ACTION_NEXT && confirming() {
        return 1;
    }
    pressed
}

/// When the plugin last continued with retry reserved, and when the leave dialog opened after it.
static CONTINUED_AT: Mutex<Option<Instant>> = Mutex::new(None);
static CONFIRM_FROM: Mutex<Option<Instant>> = Mutex::new(None);

/// The dialog's message name, a `std::string` at +48.
fn dialog_message(this: usize) -> Option<String> {
    let len = super::read_process_value::<usize>((this + 64) as *const usize)?;
    let cap = super::read_process_value::<usize>((this + 72) as *const usize)?;
    if len > 128 {
        return None;
    }
    let text = if cap < 16 {
        this + 48
    } else {
        super::read_process_value::<usize>((this + 48) as *const usize)?
    };
    let bytes = (0..len)
        .map(|i| super::read_process_value::<u8>((text + i) as *const u8))
        .collect::<Option<Vec<u8>>>()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// When the plugin last reserved retry on the retry node.
static TOGGLED_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn recent(at: &Mutex<Option<Instant>>) -> bool {
    at.lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() < CONFIRM_WINDOW)
}

fn on_done_confirm(this: usize) {
    let mut continued = recent(&CONTINUED_AT);
    // With the sigils full, reserving retry leads straight to the leave dialog (the "retry with
    // the inventory full" condition passes) without the continue step: that counts as
    // continuing.
    let reserved =
        !continued && recent(&TOGGLED_AT) && active() && !FINISHING.load(Ordering::Relaxed);
    info!(
        "Auto repeat: leave dialog {:?} opened (after our continue: {continued}, right after our retry reservation: {reserved})",
        dialog_message(this)
    );
    if reserved {
        RESERVED.store(true, Ordering::Relaxed);
        count_retry();
        continued = true;
    }
    if continued && !online() {
        if let Ok(mut from) = CONFIRM_FROM.lock() {
            *from = Some(Instant::now());
        }
    }
}

/// Whether the leave dialog the plugin caused is open and should be confirmed.
fn confirming() -> bool {
    let Ok(mut from) = CONFIRM_FROM.lock() else {
        return false;
    };
    match *from {
        Some(at) if at.elapsed() < CONFIRM_WINDOW && !online() => true,
        Some(_) => {
            *from = None;
            false
        }
        None => false,
    }
}

/// While probing (the first minutes of a result screen with the plugin on), logs each place
/// that asks for an input action once, with whether the player pressed it: shows which steps of
/// the result screen wait for which action.
static PROBE: Mutex<Option<(Instant, HashSet<(usize, u32, bool)>)>> = Mutex::new(None);
const PROBE_TIME: Duration = Duration::from_secs(240);

fn start_probe() {
    if let Ok(mut probe) = PROBE.lock() {
        info!("Auto repeat: probing input");
        let seen = probe.take().map(|(_, seen)| seen).unwrap_or_default();
        *probe = Some((Instant::now(), seen));
    }
}

fn probe_input(action: u32, edge: u32, pressed: bool) {
    let Ok(mut probe) = PROBE.lock() else {
        return;
    };
    let Some((since, seen)) = probe.as_mut() else {
        return;
    };
    if since.elapsed() > PROBE_TIME {
        *probe = None;
        return;
    }
    let Some(base) = super::rtti::game_base() else {
        return;
    };
    let mut frames = [std::ptr::null_mut(); 12];
    let count = unsafe { RtlCaptureStackBackTrace(0, &mut frames, None) } as usize;
    // The first return address inside the game is the code asking.
    let caller = frames[..count]
        .iter()
        .map(|frame| *frame as usize)
        .find(|address| (base..base + 0x0900_0000).contains(address))
        .map_or(0, |address| address - base);
    let wanted = WANTED.with(Cell::get);
    if seen.insert((caller, action, pressed)) {
        info!(
            "Auto repeat probe: caller rva {caller:#x} asks action {action} (edge {edge}), pressed {pressed}, step wants {wanted}"
        );
    }
}

/// Logs `message` once per `key` while probing.
fn probe_once(key: usize, message: impl FnOnce() -> String) {
    let Ok(mut probe) = PROBE.lock() else {
        return;
    };
    if let Some((_, seen)) = probe.as_mut() {
        if seen.insert((key, u32::MAX - 2, false)) {
            info!("Auto repeat probe: {}", message());
        }
    }
}

/// Return addresses inside the game, innermost first, as RVAs.
fn game_callers() -> Vec<usize> {
    let Some(base) = super::rtti::game_base() else {
        return Vec::new();
    };
    let mut frames = [std::ptr::null_mut(); 16];
    let count = unsafe { RtlCaptureStackBackTrace(0, &mut frames, None) } as usize;
    frames[..count]
        .iter()
        .map(|frame| *frame as usize)
        .filter(|address| (base..base + 0x0900_0000).contains(address))
        .map(|address| address - base)
        .take(6)
        .collect()
}

fn note_node(this: usize, labels: Option<u8>, label_is_retry: Option<u8>, retry_on: bool) {
    let Ok(mut probe) = PROBE.lock() else {
        return;
    };
    if let Some((_, seen)) = probe.as_mut() {
        if seen.insert((this, u32::MAX - 1, retry_on)) {
            info!(
                "Auto repeat probe: retry page node {this:#x} (+0x54 {labels:?}, +0x55 {label_is_retry:?}): retry reserved {retry_on}, active {}, called from {:x?}",
                active(),
                game_callers()
            );
        }
    }
}

/// Runs a result step's update with its awaited action pressed, when the plugin is active.
fn step(this: usize, action: u32, update: impl FnOnce(usize) -> usize) -> usize {
    if !active() {
        return update(this);
    }
    WANTED.with(|wanted| wanted.set(action));
    let result = update(this);
    WANTED.with(|wanted| wanted.set(0));
    result
}

/// Watches the reservation; the plugin does not press anything here.
fn retry_dialog_update(this: usize) -> usize {
    let byte = |offset| super::read_process_value::<u8>((this + offset) as *const u8);
    let (shows, reserved) = (byte(RETRY_SETS_LABEL), byte(RETRY_LABEL_IS_RETRY));
    if shows.is_some_and(|set| set != 0) {
        let reserved = reserved.is_some_and(|on| on != 0);
        if RESERVED.swap(reserved, Ordering::Relaxed) != reserved {
            info!(
                "Auto repeat: retry {}",
                if reserved { "reserved" } else { "cancelled" }
            );
        }
        note_node(this, shows, Some(reserved as u8), reserved);
        if FINISHING.load(Ordering::Relaxed) && active() {
            if !reserved {
                CANCELLED.store(true, Ordering::Relaxed);
            } else if TOGGLED_NODE.load(Ordering::Relaxed) != this
                && CLICKS.load(Ordering::Relaxed) < MAX_CLICKS
            {
                // Finishing, but retry is reserved: the node's own action 6 cancels it, once.
                NODE.with(|node| node.set(this));
                let result = step(this, ACTION_RETRY, |this| unsafe {
                    RetryDialogUpdate.call(this)
                });
                NODE.with(|node| node.set(0));
                return result;
            }
            return unsafe { RetryDialogUpdate.call(this) };
        }
        if !reserved
            && active()
            && RETRY_PRESSED.load(Ordering::Relaxed)
            && CLICKS.load(Ordering::Relaxed) < MAX_CLICKS
            && TOGGLED_NODE.load(Ordering::Relaxed) != this
        {
            // The previous quest's retry carries over, so the click cancelled it. On this node the
            // footer button no longer works; the node's own action 6 reserves it again. Pressed
            // once per node, so it does not flip back and forth.
            NODE.with(|node| node.set(this));
            let result = step(this, ACTION_RETRY, |this| unsafe {
                RetryDialogUpdate.call(this)
            });
            NODE.with(|node| node.set(0));
            return result;
        }
        if reserved {
            // Continuing with retry reserved starts the quest again.
            return step(this, ACTION_NEXT, |this| unsafe {
                RetryDialogUpdate.call(this)
            });
        }
    }
    unsafe { RetryDialogUpdate.call(this) }
}

fn on_last_page() -> bool {
    LAST_PAGE_AT
        .lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() < LAST_PAGE_FRESH)
}

/// Presses the last page's retry button once per result screen.
fn ui_button_update(this: usize, a: usize, b: usize) -> usize {
    let call = |this| unsafe { UiButtonUpdate.call(this, a, b) };
    if active() && on_last_page() {
        probe_once(this, || describe_button(this));
    }
    // Several hidden buttons share action 6 with do-nothing callbacks; the retry button's press
    // callback is its own function (game 2.1.1 0x14317EBD0), unlike its release callback.
    let is_retry = || {
        super::read_process_value::<u32>((this + BUTTON_ACTION) as *const u32) == Some(ACTION_RETRY)
            && button_callback(this, BUTTON_PRESS)
                .is_some_and(|press| Some(press) != button_callback(this, BUTTON_RELEASE))
    };
    if !active()
        || RETRY_PRESSED.load(Ordering::Relaxed)
        || CLICKS.load(Ordering::Relaxed) >= MAX_CLICKS
        || RESERVED.load(Ordering::Relaxed)
        || !on_last_page()
        || !is_retry()
    {
        return call(this);
    }
    if !FINISHING.load(Ordering::Relaxed) {
        let limit = LIMIT.load(Ordering::Relaxed);
        let reason = if limit >= 0 && DONE.load(Ordering::Relaxed) >= limit {
            Some(StopReason::CountReached)
        } else {
            None
        };
        if let Some(reason) = reason {
            FINISHING.store(true, Ordering::Relaxed);
            FINISH_REASON.store(reason as u8, Ordering::Relaxed);
            let carried = CARRIED.load(Ordering::Relaxed);
            info!("Auto repeat: finishing ({reason:?}), retry carried over: {carried}");
            if !carried {
                // Nothing to cancel; just leave.
                CANCELLED.store(true, Ordering::Relaxed);
                return call(this);
            }
        }
    } else if CANCELLED.load(Ordering::Relaxed) {
        return call(this);
    }
    // A footer button acts when released: press it on one frame (answer its first question),
    // release it on the next (answer its last one).
    let pressed_queries = CLICK.lock().ok().and_then(|click| *click);
    let answer = match pressed_queries {
        None => 0,
        Some(queries) => queries.saturating_sub(1),
    };
    BUTTON_ANSWER.with(|cell| cell.set(Some(answer)));
    BUTTON_QUERIES.with(|cell| cell.set(0));
    let result = call(this);
    BUTTON_ANSWER.with(|cell| cell.set(None));
    let queries = BUTTON_QUERIES.with(Cell::get);
    match pressed_queries {
        None if queries > 0 => {
            if let Ok(mut click) = CLICK.lock() {
                *click = Some(queries);
            }
            info!("Auto repeat: pressed the retry button {this:#x} ({queries} questions)");
        }
        Some(_) => {
            RETRY_PRESSED.store(true, Ordering::Relaxed);
            CLICKS.fetch_add(1, Ordering::Relaxed);
            info!("Auto repeat: released the retry button ({queries} questions)");
        }
        None => {}
    }
    result
}

const BUTTON_PRESS: usize = 0x78;
const BUTTON_RELEASE: usize = 0xA0;

/// The function a UI button's callback (a `std::function` at `offset`) calls.
fn button_callback(this: usize, offset: usize) -> Option<usize> {
    let read = |address: usize| super::read_process_value::<usize>(address as *const usize);
    read(this + offset)
        .filter(|table| *table != 0)
        .and_then(read)
}

/// A UI button's bound action and the functions its press (+0x78), hold (+0xC8) and release
/// (+0xA0) callbacks call, as RVAs.
fn describe_button(this: usize) -> String {
    let base = super::rtti::game_base().unwrap_or(0);
    let read = |address: usize| super::read_process_value::<usize>(address as *const usize);
    let callback = |offset: usize| {
        read(this + offset)
            .filter(|table| *table != 0)
            .and_then(read)
            .map(|function| function.wrapping_sub(base))
    };
    format!(
        "button {this:#x} action {:?} press {:x?} release {:x?} hold {:x?} flags +0x60..0x70 {:x?}",
        super::read_process_value::<u32>((this + BUTTON_ACTION) as *const u32),
        callback(0x78),
        callback(0xA0),
        callback(0xC8),
        super::read_process_value::<[u32; 4]>((this + 0x60) as *const [u32; 4]),
    )
}

/// The last page's own input: tracks when the last page is showing.
fn reward_page_input(this: usize) -> usize {
    let state = super::read_process_value::<u32>((this + REWARD_PAGE_STATE) as *const u32);
    if state == Some(LAST_PAGE) {
        if let Ok(mut at) = LAST_PAGE_AT.lock() {
            *at = Some(Instant::now());
        }
    }
    if state == Some(LAST_PAGE)
        && active()
        && FINISHING.load(Ordering::Relaxed)
        && CANCELLED.load(Ordering::Relaxed)
    {
        finish();
    }
    if state == Some(LAST_PAGE)
        && active()
        && !FINISHING.load(Ordering::Relaxed)
        && CARRIED.load(Ordering::Relaxed)
        && RESULT_PENDING.load(Ordering::Relaxed)
        && super::read_process_value::<u8>((this + REWARD_RETRY_USABLE) as *const u8) == Some(0)
    {
        // Some result screens leave the retry button unusable (0 here, 95 otherwise) while the
        // previous quest's reservation still holds: the countdown running out starts the quest
        // again, so end it now.
        if end_countdown() {
            info!("Auto repeat: retry button unusable, retry carried over; ended the countdown");
            count_retry();
        }
    }
    unsafe { RewardPageInput.call(this) }
}

/// Ends this result screen's countdown, the way it running out does. False when the countdown
/// is not this result screen's: started after the plugin left the previous one, and recently.
fn end_countdown() -> bool {
    let owner = COUNTDOWN_OWNER.load(Ordering::Relaxed);
    let end = COUNTDOWN_END.load(Ordering::Relaxed);
    let started = COUNTDOWN_AT.lock().ok().and_then(|at| *at);
    let left_previous = CONTINUED_AT.lock().ok().and_then(|at| *at);
    let current = started.is_some_and(|started| {
        started.elapsed() < COUNTDOWN_FRESH && left_previous.map_or(true, |left| started > left)
    });
    if owner == 0 || end == 0 || !current {
        return false;
    }
    let end: unsafe extern "system" fn(*const usize) -> usize = unsafe { std::mem::transmute(end) };
    unsafe { end(&owner) };
    true
}

/// Retry is off on the last page: end the countdown now, which leaves the result screen the way
/// it running out does, and stop.
fn finish() {
    if !FINISHING.load(Ordering::Relaxed) || !end_countdown() {
        return;
    }
    FINISHING.store(false, Ordering::Relaxed);
    info!("Auto repeat: ended the countdown to leave the result screen");
    CARRIED.store(false, Ordering::Relaxed);
    stop(StopReason::from_u8(FINISH_REASON.load(Ordering::Relaxed)));
}

/// Forgets the previous result screen's retry.
fn new_result_screen() {
    RESULT_PENDING.store(true, Ordering::Relaxed);
    RETRY_PRESSED.store(false, Ordering::Relaxed);
    RESERVED.store(false, Ordering::Relaxed);
    CANCELLED.store(false, Ordering::Relaxed);
    CLICKS.store(0, Ordering::Relaxed);
    if let Ok(mut click) = CLICK.lock() {
        *click = None;
    }
}

fn count_retry() {
    if !RESULT_PENDING.swap(false, Ordering::Relaxed) {
        return;
    }
    if let Ok(mut at) = CONTINUED_AT.lock() {
        *at = Some(Instant::now());
    }
    CARRIED.store(true, Ordering::Relaxed);
    let done = DONE.fetch_add(1, Ordering::Relaxed) + 1;
    info!("Auto repeat: retrying the quest ({done} so far)");
}

fn stop(reason: StopReason) {
    if ENABLED.swap(false, Ordering::Relaxed) {
        info!("Auto repeat stopped: {reason:?}");
    }
    STOP_REASON.store(reason as u8, Ordering::Relaxed);
}

pub(crate) fn online() -> bool {
    let session = SESSION.load(Ordering::Relaxed);
    if session == 0 {
        return false;
    }
    let online = super::read_process_value::<usize>(session as *const usize)
        .filter(|manager| *manager != 0)
        .and_then(|manager| super::read_process_value::<u32>((manager + 4) as *const u32))
        .is_some_and(|mode| mode == SESSION_ONLINE);
    ONLINE.store(online, Ordering::Relaxed);
    online
}

fn active() -> bool {
    ENABLED.load(Ordering::Relaxed) && !online()
}

/// Called when the quest's result screen starts.
pub fn on_result_screen() {
    new_result_screen();
    if ENABLED.load(Ordering::Relaxed) {
        start_probe();
        info!(
            "Auto repeat: result screen (online: {}, {} retried, limit {})",
            online(),
            DONE.load(Ordering::Relaxed),
            LIMIT.load(Ordering::Relaxed)
        );
    }
}

/// What the plugins window shows and sets.
pub struct Status {
    pub installed: bool,
    pub enabled: bool,
    /// Which quest since turned on is being played, from 1.
    pub run: i64,
    pub online: bool,
    pub stop_reason: StopReason,
}

pub fn status() -> Status {
    Status {
        installed: INSTALLED.load(Ordering::Relaxed),
        enabled: ENABLED.load(Ordering::Relaxed),
        run: DONE.load(Ordering::Relaxed) + 1,
        online: online(),
        stop_reason: StopReason::from_u8(STOP_REASON.load(Ordering::Relaxed)),
    }
}

/// Turns the plugin on, counting retries from zero, or off.
pub fn set_enabled(enabled: bool) {
    FINISHING.store(false, Ordering::Relaxed);
    if enabled {
        DONE.store(0, Ordering::Relaxed);
        STOP_REASON.store(StopReason::None as u8, Ordering::Relaxed);
    }
    ENABLED.store(enabled, Ordering::Relaxed);
    info!("Auto repeat {}", if enabled { "on" } else { "off" });
    if enabled {
        start_probe();
    }
}

/// Applies the window's options; called every frame, so edits take effect at once. `runs` counts
/// every quest including the one being played, so it allows one retry fewer.
pub fn set_options(runs: Option<u32>) {
    LIMIT.store(
        runs.map_or(-1, |runs| i64::from(runs.saturating_sub(1))),
        Ordering::Relaxed,
    );
}
