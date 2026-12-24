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
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use log::{debug, info, warn};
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
    pub(crate) static RetryCountCheckUpdate: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static ItemOverPopupUpdate: unsafe extern "system" fn(usize) -> usize;
    pub(crate) static ListUpdate: unsafe extern "system" fn(usize) -> usize;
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
/// The reward page keeps each player's retry state in an `unordered_map<u32 player, state>`
/// (game 2.1.1: the retry dialog writes it through 0x143177C60, the retry button's press reads
/// it). Offline the player key is 0. Map fields: end node +0x808, buckets +0x818, bucket mask
/// +0x830; a node holds its key at +0x10 and "retry reserved" at +0x15.
const RETRY_MAP_END: usize = 0x808;
const RETRY_MAP_BUCKETS: usize = 0x818;
const RETRY_MAP_MASK: usize = 0x830;
const RETRY_NODE_PREVIOUS: usize = 0x8;
const RETRY_NODE_KEY: usize = 0x10;
const RETRY_NODE_RESERVED: usize = 0x15;
/// The reward page last seen on its last page.
static REWARD_PAGE: AtomicUsize = AtomicUsize::new(0);
static RETRY_STATE_LOGGED: AtomicBool = AtomicBool::new(false);
const LAST_PAGE: u32 = 6;
/// How recently the last page must have updated for a retry button to be pressed.
const LAST_PAGE_FRESH: Duration = Duration::from_millis(500);
/// The network session global, from `mov rax, [session]; mov eax, [rax+4]; cmp eax, 3`.
const SESSION_SIG: &str =
    "48 8b 05 ${'} 8b 40 04 83 f8 03 75 ? 48 8b 0d ? ? ? ? e8 ? ? ? ? 83 f8 ff";
/// The global holding "the player already accepted retrying with the inventory nearly full"
/// (+0x5DD); the retry confirm dialog sets it (game 2.1.1 0x141BF0F47).
const CAP_WARNING_SIG: &str = "48 8b 05 ${'} c6 80 dd 05 00 00 01";
const CAP_WARNING_ACCEPTED: usize = 0x5DD;
static CAP_WARNING: AtomicUsize = AtomicUsize::new(0);
/// Session mode while in an online lobby or quest.
const SESSION_ONLINE: u32 = 3;

const VALUATE_INPUT: &str = ".?AVResultValuateInput@action@fsm@ui@@";
const RETRY_DIALOG: &str = ".?AVResultRetryDialog@action@fsm@ui@@";
/// Passes when the retries in a row reach a multiple of 10 (game 2.1.1 0x141D9E3A0, slot 5).
const RETRY_COUNT_CHECK: &str = ".?AVResultRetryCountCheck@condition@fsm@ui@@";
/// "Some rewards went over the cap" popup shown on some result screens with the inventory nearly
/// full; its update (slot 5, game 2.1.1 0x141BE9210) waits for confirm (action 4).
const ITEM_OVER_POPUP: &str = ".?AVResultItemOverPopup@action@fsm@ui@@";
const ACTION_CONFIRM: u32 = 4;
/// A UI list's per-frame update (vtable method, game 2.1.1 0x142A47370). Dialog choices are such
/// a list. Its cursor moves only while a direction is physically held (the game checks the raw
/// device state before asking), so the plugin selects with the list's own select function
/// (0x142A49970, `(list, index)`, sets the cursor at +0x2E4 and highlights it). Its update first
/// asks for confirm (action 16, vtable slot 28) and, when pressed, runs the item under the cursor.
const LIST_UPDATE_SIG: &str = "41 56 56 57 55 53 48 81 ec a0 00 00 00 c5 78 29 84 24 90 00 00 00 c5 f8 29 bc 24 80 00 00 00 c5 f8 29 74 24 70 48 89 ce 48 8b 01 ff 90 e0 00 00";
const LIST_SELECT_SIG: &str =
    "56 57 53 48 83 ec 40 89 d7 48 89 ce 89 91 e4 02 00 00 83 b9 94 00 00 00 02 75";
static LIST_SELECT: AtomicUsize = AtomicUsize::new(0);
const LIST_CURSOR: usize = 0x2E4;
const LIST_SHOWN: usize = 0x2E8;
const LIST_COUNT: usize = 0x2F8;
const ACTION_DECIDE: u32 = 6;
/// The message hash UI window 0 shows for 「结算确认 / 是否完成结算确认？」 (DLG_RES_CONFIRM),
/// read from the screen (game 2.1.1). Its choices: 0 = yes, 1 = no.
const LEAVE_DIALOG_MESSAGE: u32 = 0xFBEF_49D5;
const CHOICE_YES: u32 = 0;
const CHOICE_NO: u32 = 1;
/// The choice the plugin answers the open leave dialog with: "no" before retry is reserved (back
/// to the result screen, to press retry), "yes" after (the quest starts again).
static LEAVE_ANSWER: AtomicU32 = AtomicU32::new(CHOICE_NO);

fn choice_name(choice: u32) -> &'static str {
    if choice == CHOICE_YES {
        "yes"
    } else {
        "no"
    }
}

/// When the over-the-cap popup's step last updated: while it shows, the retry button takes no
/// press.
static POPUP_AT: Mutex<Option<Instant>> = Mutex::new(None);
const POPUP_FRESH: Duration = Duration::from_millis(300);

fn popup_showing() -> bool {
    POPUP_AT
        .lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() < POPUP_FRESH)
}
/// Declining the leave dialog, one step at a time; each step checks the screen first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum Decline {
    Idle = 0,
    /// Waiting to see the dialog's list on screen.
    FindList = 1,
    /// "No" selected; waiting to read it back.
    Selected = 2,
    /// The cursor reads "no": deciding when the list asks.
    Decide = 3,
    /// Decided: waiting for the dialog to close.
    Closing = 4,
}
static DECLINE: AtomicU8 = AtomicU8::new(Decline::Idle as u8);
static DECLINE_LIST: AtomicUsize = AtomicUsize::new(0);
static DECLINE_AT: Mutex<Option<Instant>> = Mutex::new(None);
const DECLINE_TIMEOUT: Duration = Duration::from_secs(10);

fn decline_step() -> Decline {
    match DECLINE.load(Ordering::Relaxed) {
        1 => Decline::FindList,
        2 => Decline::Selected,
        3 => Decline::Decide,
        4 => Decline::Closing,
        _ => Decline::Idle,
    }
}

fn set_decline_step(step: Decline) {
    DECLINE.store(step as u8, Ordering::Relaxed);
    if let Ok(mut at) = DECLINE_AT.lock() {
        *at = (step != Decline::Idle).then(Instant::now);
    }
}
/// `UiWindow* GetUiWindow(UiWindow** out, id)` (game 2.1.1 0x140C23D00): the UI window with that
/// id, 0..=45. A window keeps its id at +8 and the hash of the message it shows at +152.
const UI_WINDOW_SIG: &str = "41 57 41 56 56 57 53 48 83 ec 30 48 89 ce 31 c0 83 fa 2d 0f 87 ? ? ? ? 89 d1 48 8d 15 ? ? ? ? 48 63 0c 8a 48 01 d1 ff e1";
static UI_WINDOW: AtomicUsize = AtomicUsize::new(0);
const UI_WINDOWS: u32 = 46;
const UI_WINDOW_ID: usize = 8;
const UI_WINDOW_MESSAGE: usize = 152;
/// Declined once this result screen; a second leave dialog is left to the player.
static DECLINED: AtomicBool = AtomicBool::new(false);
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

    match process.search_address(CAP_WARNING_SIG) {
        Ok(address) => CAP_WARNING.store(address, Ordering::Relaxed),
        Err(_) => warn!(
            "Auto repeat: near-cap warning flag not found; retry stops at the \"inventory nearly full\" dialog"
        ),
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
            CountdownSetup.call(owner, a, b)
        })?;
        CountdownSetup.enable()?;
        if let Some(confirm) = confirm {
            DoneConfirmStart.initialize(std::mem::transmute(confirm), |this| {
                let result = DoneConfirmStart.call(this);
                on_done_confirm();
                result
            })?;
            DoneConfirmStart.enable()?;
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
                    return NODE_FAILED;
                }
                result
            })?;
            RetryCountCheckUpdate.enable()?;
        },
        Err(e) => warn!("Auto repeat: retry count check not found, stops every 10 retries: {e}"),
    }
    match vtable_function(process, ITEM_OVER_POPUP, false, 5) {
        Ok(popup) => unsafe {
            ItemOverPopupUpdate.initialize(std::mem::transmute(popup), |this| {
                if let Ok(mut at) = POPUP_AT.lock() {
                    *at = Some(Instant::now());
                }
                if !active() {
                    return ItemOverPopupUpdate.call(this);
                }
                step(this, ACTION_CONFIRM, |this| ItemOverPopupUpdate.call(this))
            })?;
            ItemOverPopupUpdate.enable()?;
        },
        Err(e) => warn!("Auto repeat: over-the-cap popup not found, stops when it shows: {e}"),
    }
    match process.search_match_address(UI_WINDOW_SIG) {
        Ok(address) => UI_WINDOW.store(address, Ordering::Relaxed),
        Err(e) => warn!("Auto repeat: UI window lookup not found; screen state is not read: {e}"),
    }
    match (
        process.search_match_address(LIST_UPDATE_SIG),
        process.search_match_address(LIST_SELECT_SIG),
    ) {
        (Ok(update), Ok(select)) if UI_WINDOW.load(Ordering::Relaxed) != 0 => unsafe {
            LIST_SELECT.store(select, Ordering::Relaxed);
            ListUpdate.initialize(std::mem::transmute(update), list_update)?;
            ListUpdate.enable()?;
        },
        _ => warn!("Auto repeat: UI list not found; the leave dialog is left to the player"),
    }
    if let Ok(controller) =
        vtable_function(process, REWARD_CONTROLLER, false, REWARD_CONTROLLER_SLOT)
    {
        unsafe {
            RewardControllerUpdate.initialize(
                std::mem::transmute(controller),
                |this, a, b, delta| {
                    // The result page updates every frame, also while no step asks for input.
                    observe_screen();
                    RewardControllerUpdate.call(this, a, b, delta)
                },
            )?;
            RewardControllerUpdate.enable()?;
        }
    }
    INSTALLED.store(true, Ordering::Relaxed);
    restore();
    Ok(())
}

/// Where the switch and the count of retries outlive a reload of the hook: an environment
/// variable of the game process. A new game process starts without it, so the plugin is off
/// after the game restarts, and only then.
const REMEMBERED: &str = "GBFR_LOGS_AUTO_REPEAT";

/// Notes the switch and the count in the game process.
fn remember() {
    let value = format!(
        "{}:{}",
        u8::from(ENABLED.load(Ordering::Relaxed)),
        DONE.load(Ordering::Relaxed)
    );
    std::env::set_var(REMEMBERED, value);
}

/// Takes back what an earlier hook in this game process noted.
fn restore() {
    let Ok(value) = std::env::var(REMEMBERED) else {
        return;
    };
    let Some((enabled, done)) = value.split_once(':') else {
        return;
    };
    if enabled == "1" {
        set_enabled(true);
        if let Ok(done) = done.parse::<i64>() {
            DONE.store(done, Ordering::Relaxed);
        }
        info!("Auto repeat: kept on from before the hook was reloaded ({done} retried)");
        remember();
    }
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
    observe_screen();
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
    if deciding_no(action) {
        return 1;
    }
    pressed
}

/// One open UI window: the hash of the message it shows.
struct OpenWindow {
    message: Option<u32>,
}

/// The UI windows open now. Called on the game's thread only.
fn open_windows() -> Vec<OpenWindow> {
    let lookup = UI_WINDOW.load(Ordering::Relaxed);
    if lookup == 0 {
        return Vec::new();
    }
    let lookup: unsafe extern "system" fn(*mut [usize; 4], u32) -> usize =
        unsafe { std::mem::transmute(lookup) };
    let mut windows = Vec::new();
    for id in 0..UI_WINDOWS {
        let mut out = [0usize; 4];
        unsafe { lookup(&mut out, id) };
        let object = out[0];
        if object == 0
            || super::read_process_value::<u32>((object + UI_WINDOW_ID) as *const u32) != Some(id)
        {
            continue;
        }
        windows.push(OpenWindow {
            message: super::read_process_value::<u32>((object + UI_WINDOW_MESSAGE) as *const u32),
        });
    }
    windows
}

static SCREEN: Mutex<Option<(Instant, Vec<OpenWindow>)>> = Mutex::new(None);
const SCREEN_EVERY: Duration = Duration::from_millis(100);

/// Reads which UI windows are open, a few times a second.
fn observe_screen() {
    if !ENABLED.load(Ordering::Relaxed) || UI_WINDOW.load(Ordering::Relaxed) == 0 {
        return;
    }
    let Ok(mut screen) = SCREEN.lock() else {
        return;
    };
    if screen
        .as_ref()
        .is_some_and(|(at, _)| at.elapsed() < SCREEN_EVERY)
    {
        return;
    }
    let windows = open_windows();
    decline_after_screen(&windows);
    *screen = Some((Instant::now(), windows));
}

thread_local! {
    /// The UI list being updated on this thread, while its update asks for input.
    static CURRENT_LIST: Cell<usize> = const { Cell::new(0) };
}

/// Whether the screen, as last read, shows the leave dialog.
fn leave_dialog_on_screen() -> bool {
    SCREEN.lock().ok().is_some_and(|screen| {
        screen.as_ref().is_some_and(|(_, windows)| {
            windows
                .iter()
                .any(|window| window.message == Some(LEAVE_DIALOG_MESSAGE))
        })
    })
}

/// A list's cursor, the index shown highlighted and how many items it has (+0x2F8, the bound its
/// cursor moves within).
fn list_state(list: usize) -> (Option<u32>, Option<u32>, Option<usize>) {
    let read = |offset: usize| super::read_process_value::<u32>((list + offset) as *const u32);
    (
        read(LIST_CURSOR),
        read(LIST_SHOWN),
        read(LIST_COUNT).map(|count| count as usize),
    )
}

fn list_update(list: usize) -> usize {
    if decline_step() != Decline::Idle && list == DECLINE_LIST.load(Ordering::Relaxed) {
        decline_on_list(list);
    }
    let outer = CURRENT_LIST.with(|current| current.replace(list));
    let result = unsafe { ListUpdate.call(list) };
    CURRENT_LIST.with(|current| current.set(outer));
    result
}

/// Answering the leave dialog, on its list's own update: select the answer if the cursor is
/// elsewhere, then read it back.
fn decline_on_list(list: usize) {
    let (cursor, shown, items) = list_state(list);
    let answer = LEAVE_ANSWER.load(Ordering::Relaxed);
    let name = choice_name(answer);
    match decline_step() {
        Decline::FindList if items == Some(2) && cursor == Some(answer) => {
            info!("Auto repeat: leave dialog list {list:#x} already on {name} (shown {shown:?})");
            set_decline_step(Decline::Selected);
        }
        Decline::FindList if items == Some(2) && cursor.is_some_and(|cursor| cursor < 2) => {
            let select = LIST_SELECT.load(Ordering::Relaxed);
            let select: unsafe extern "system" fn(usize, u32) -> usize =
                unsafe { std::mem::transmute(select) };
            unsafe {
                select(list, answer);
                *((list + LIST_SHOWN) as *mut u32) = answer;
            }
            info!("Auto repeat: leave dialog list {list:#x}: selected {name} (cursor was {cursor:?}, shown {shown:?})");
            set_decline_step(Decline::Selected);
        }
        Decline::FindList => {
            warn!(
                "Auto repeat: leave dialog list is not the expected yes/no (cursor {cursor:?}, shown {shown:?}, {items:?} items); left to the player"
            );
            set_decline_step(Decline::Idle);
        }
        Decline::Selected if cursor == Some(answer) => {
            info!(
                "Auto repeat: leave dialog list {list:#x} reads {name} (shown {shown:?}); deciding"
            );
            set_decline_step(Decline::Decide);
        }
        Decline::Selected => {
            warn!("Auto repeat: leave dialog list {list:#x} did not take the selection (cursor {cursor:?}); left to the player");
            set_decline_step(Decline::Idle);
        }
        _ => {}
    }
}

/// The leave dialog's list asks for input. While looking for the list, the one asking for action 6
/// (with two items, while the screen shows the dialog) is it. Once its cursor reads "no", answer
/// confirm (action 16): its update asks that first (vtable slot 28, game 2.1.1 0x142A47040) and,
/// when pressed, runs the item under the cursor. Its action-6 decide callback is empty.
fn deciding_no(action: u32) -> bool {
    let list = CURRENT_LIST.with(Cell::get);
    if list == 0 || !active() {
        return false;
    }
    match decline_step() {
        Decline::FindList
            if action == ACTION_DECIDE && DECLINE_LIST.load(Ordering::Relaxed) == 0 =>
        {
            let (cursor, shown, items) = list_state(list);
            if leave_dialog_on_screen() && items == Some(2) {
                info!("Auto repeat: the leave dialog's list is {list:#x} (cursor {cursor:?}, shown {shown:?})");
                DECLINE_LIST.store(list, Ordering::Relaxed);
            }
            false
        }
        Decline::Decide
            if action == ACTION_NEXT && list == DECLINE_LIST.load(Ordering::Relaxed) =>
        {
            info!(
                "Auto repeat: confirmed {} on the leave dialog",
                choice_name(LEAVE_ANSWER.load(Ordering::Relaxed))
            );
            set_decline_step(Decline::Closing);
            true
        }
        _ => false,
    }
}

/// After each screen read: give up a step that takes too long, and once the decided dialog has
/// closed, press retry again.
fn decline_after_screen(windows: &[OpenWindow]) {
    let step = decline_step();
    if step == Decline::Idle {
        return;
    }
    let dialog = windows
        .iter()
        .any(|window| window.message == Some(LEAVE_DIALOG_MESSAGE));
    if step == Decline::Closing && !dialog {
        set_decline_step(Decline::Idle);
        if LEAVE_ANSWER.load(Ordering::Relaxed) == CHOICE_YES {
            info!("Auto repeat: the leave dialog closed; the quest starts again");
            return;
        }
        info!("Auto repeat: the leave dialog closed; pressing retry again");
        // Pressed while the dialog was open, retry did nothing: press it again.
        RETRY_PRESSED.store(false, Ordering::Relaxed);
        if let Ok(mut click) = CLICK.lock() {
            *click = None;
        }
        return;
    }
    let late = DECLINE_AT
        .lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() > DECLINE_TIMEOUT);
    if late || !active() {
        warn!(
            "Auto repeat: gave up answering {} on the leave dialog at {step:?} (dialog on screen: {dialog}); left to the player",
            choice_name(LEAVE_ANSWER.load(Ordering::Relaxed))
        );
        set_decline_step(Decline::Idle);
    }
}

/// When the plugin last continued with retry reserved, and when the leave dialog opened after it.
static CONTINUED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// When the plugin last reserved retry on the retry node.
static TOGGLED_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn recent(at: &Mutex<Option<Instant>>) -> bool {
    at.lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() < CONFIRM_WINDOW)
}

fn on_done_confirm() {
    let mut continued = recent(&CONTINUED_AT);
    // With the sigils full, reserving retry leads straight to the leave dialog (the "retry with
    // the inventory full" condition passes) without the continue step: that counts as
    // continuing.
    let reserved =
        !continued && recent(&TOGGLED_AT) && active() && !FINISHING.load(Ordering::Relaxed);
    if reserved {
        RESERVED.store(true, Ordering::Relaxed);
        count_retry();
        continued = true;
    }
    if continued && active() {
        // Retry is reserved: answer yes and the quest starts again.
        info!("Auto repeat: leave dialog came with retry reserved; answering yes");
        start_answering(CHOICE_YES);
    } else if active()
        && !online()
        && !FINISHING.load(Ordering::Relaxed)
        && RESULT_PENDING.load(Ordering::Relaxed)
        && !DECLINED.swap(true, Ordering::Relaxed)
    {
        // The over-the-cap popup, once closed, leads here before retry could be reserved (its
        // popup blocks the retry button). Say no and press retry again.
        info!("Auto repeat: leave dialog came before retry was reserved; declining it");
        start_answering(CHOICE_NO);
    }
}

/// Starts answering the leave dialog that just opened: find its list on screen, select the
/// answer, read it back, confirm, and see the dialog close.
fn start_answering(answer: u32) {
    LEAVE_ANSWER.store(answer, Ordering::Relaxed);
    DECLINE_LIST.store(0, Ordering::Relaxed);
    set_decline_step(Decline::FindList);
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

/// What the retry button's press (game 2.1.1 0x14317EBD0) checks first, read from its own code:
/// the UI component registry, the hash of each UI id's component group, and the group lookup.
/// It ignores the press while any group has an active component (vtable slot 18) whose UI window
/// is not one of the dialog windows (ids 1, 2, 4, 11).
struct RetryBusyCheck {
    registry: usize,
    hashes: usize,
    lookup: usize,
}

static RETRY_BUSY_CHECK: Mutex<Option<Option<RetryBusyCheck>>> = Mutex::new(None);

/// Reads the press function's opening: `lea rbx, [hashes]` at +0x29, `mov rcx, [registry]` at
/// +0x59 and `call lookup` at +0x67. None when the code is not what game 2.1.1 has.
fn read_retry_busy_check(press: usize) -> Option<RetryBusyCheck> {
    let bytes = |offset: usize, len: usize| -> Option<Vec<u8>> {
        (0..len)
            .map(|i| super::read_process_value::<u8>((press + offset + i) as *const u8))
            .collect()
    };
    let target = |offset: usize, opcode: usize| -> Option<usize> {
        let disp = super::read_process_value::<i32>((press + offset + opcode) as *const i32)?;
        Some((press + offset + opcode + 4).wrapping_add_signed(disp as isize))
    };
    if bytes(0x29, 3)? != [0x48, 0x8D, 0x1D]
        || bytes(0x59, 3)? != [0x48, 0x8B, 0x0D]
        || bytes(0x67, 1)? != [0xE8]
    {
        return None;
    }
    let registry_global = target(0x59, 3)?;
    Some(RetryBusyCheck {
        registry: registry_global,
        hashes: target(0x29, 3)?,
        lookup: target(0x67, 1)?,
    })
}

/// The UI id that makes the retry button ignore a press now, if any.
fn retry_blocked_by(press: usize) -> Option<u32> {
    let window_lookup = UI_WINDOW.load(Ordering::Relaxed);
    if window_lookup == 0 {
        return None;
    }
    let Ok(mut check) = RETRY_BUSY_CHECK.lock() else {
        return None;
    };
    let check = check.get_or_insert_with(|| {
        let found = read_retry_busy_check(press);
        if found.is_none() {
            warn!("Auto repeat: the retry button's busy check is not as expected; pressing without it");
        }
        found
    });
    let check = check.as_ref()?;
    let registry = super::read_process_value::<usize>(check.registry as *const usize)?;
    let lookup: unsafe extern "system" fn(usize, *mut [usize; 4], u32) -> usize =
        unsafe { std::mem::transmute(check.lookup) };
    let window: unsafe extern "system" fn(*mut [usize; 4], u32) -> usize =
        unsafe { std::mem::transmute(window_lookup) };
    for id in 0..UI_WINDOWS {
        let hash =
            super::read_process_value::<u32>((check.hashes + id as usize * 4) as *const u32)?;
        let mut group = [0usize; 4];
        unsafe { lookup(registry, &mut group, hash) };
        let group = group[0];
        if group == 0 {
            continue;
        }
        let start = super::read_process_value::<usize>((group + 0x18) as *const usize)?;
        let end = super::read_process_value::<usize>((group + 0x20) as *const usize)?;
        let active = (start..end).step_by(16).any(|entry| {
            let component = super::read_process_value::<usize>(entry as *const usize).unwrap_or(0);
            let method = super::read_process_value::<usize>(component as *const usize)
                .filter(|vtable| *vtable != 0)
                .and_then(|vtable| {
                    super::read_process_value::<usize>((vtable + 144) as *const usize)
                });
            method.is_some_and(|method| {
                let method: unsafe extern "system" fn(usize) -> u8 =
                    unsafe { std::mem::transmute(method) };
                unsafe { method(component) != 0 }
            })
        });
        if !active {
            continue;
        }
        let mut out = [0usize; 4];
        unsafe { window(&mut out, id) };
        let Some(window_id) = (out[0] != 0)
            .then(|| super::read_process_value::<u32>((out[0] + UI_WINDOW_ID) as *const u32))
            .flatten()
        else {
            continue;
        };
        // Dialog windows (ids 1, 2, 4 and 11: bit mask 0x816) do not block it.
        if window_id > 11 || 0x816 & (1 << window_id) == 0 {
            return Some(id);
        }
    }
    None
}

/// Presses the last page's retry button once per result screen.
fn ui_button_update(this: usize, a: usize, b: usize) -> usize {
    let call = |this| unsafe { UiButtonUpdate.call(this, a, b) };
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
        || (!FINISHING.load(Ordering::Relaxed) && retry_reserved() == Some(true))
    {
        return call(this);
    }
    // Press only when the button would take it: the game ignores the press while another UI is
    // busy (the over-the-cap popup, a dialog still closing).
    let starting = CLICK.lock().ok().is_some_and(|click| click.is_none());
    if starting && popup_showing() {
        // The popup counts as a dialog for the button's own check, yet a press while it shows
        // is lost: wait for it to close.
        return call(this);
    }
    if starting {
        if button_callback(this, BUTTON_PRESS)
            .and_then(retry_blocked_by)
            .is_some()
        {
            return call(this);
        }
    }
    accept_cap_warning();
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
            let carried = retry_reserved().unwrap_or(CARRIED.load(Ordering::Relaxed));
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
            info!(
                "Auto repeat: pressed the retry button {this:#x} ({queries} questions, reserved before: {:?})",
                retry_reserved()
            );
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

/// With summon stones, items or sigils nearly at their cap, pressing retry asks "retry? what goes
/// over the cap is lost" (yes / no) and waits. Answering yes sets a flag that skips that question
/// for the rest of the session; set it before pressing, as answering yes would.
fn accept_cap_warning() {
    let global = CAP_WARNING.load(Ordering::Relaxed);
    if global == 0 {
        return;
    }
    let Some(state) =
        super::read_process_value::<usize>(global as *const usize).filter(|state| *state != 0)
    else {
        return;
    };
    let flag = state + CAP_WARNING_ACCEPTED;
    if super::read_process_value::<u8>(flag as *const u8) == Some(0) {
        unsafe { *(flag as *mut u8) = 1 };
        info!("Auto repeat: accepted the inventory near-cap warning in advance");
    }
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

/// The last page's own input: tracks when the last page is showing.
fn reward_page_input(this: usize) -> usize {
    let state = super::read_process_value::<u32>((this + REWARD_PAGE_STATE) as *const u32);
    if state == Some(LAST_PAGE) {
        REWARD_PAGE.store(this, Ordering::Relaxed);
        if let Ok(mut at) = LAST_PAGE_AT.lock() {
            *at = Some(Instant::now());
        }
        if active() && !RETRY_STATE_LOGGED.swap(true, Ordering::Relaxed) {
            debug!("Auto repeat: last page, retry reserved: {:?}", retry_state(this, 0));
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
        && RESULT_PENDING.load(Ordering::Relaxed)
        && !RETRY_PRESSED.load(Ordering::Relaxed)
        && CLICK.lock().ok().is_some_and(|click| click.is_none())
        && retry_reserved() == Some(true)
    {
        // The previous quest's reservation still holds: the countdown running out starts the
        // quest again, so end it now. Pressing retry would cancel it.
        if end_countdown() {
            info!("Auto repeat: retry already reserved; ended the countdown");
            count_retry();
            RETRY_PRESSED.store(true, Ordering::Relaxed);
        }
    }
    unsafe { RewardPageInput.call(this) }
}

/// Whether retry is reserved for the player on the reward page now on its last page.
fn retry_reserved() -> Option<bool> {
    if !on_last_page() {
        return None;
    }
    let page = REWARD_PAGE.load(Ordering::Relaxed);
    if page == 0 {
        return None;
    }
    retry_state(page, 0)
}

fn retry_state(page: usize, player: u32) -> Option<bool> {
    let read = |address: usize| super::read_process_value::<usize>(address as *const usize);
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for byte in player.to_le_bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
    }
    let index = (hash & read(page + RETRY_MAP_MASK)? as u64) as usize;
    let bucket = read(page + RETRY_MAP_BUCKETS)? + 16 * index;
    let first = read(bucket)?;
    let end = read(page + RETRY_MAP_END)?;
    let mut node = read(bucket + 8)?;
    if node == end || node == 0 {
        return None;
    }
    for _ in 0..64 {
        if super::read_process_value::<u32>((node + RETRY_NODE_KEY) as *const u32) == Some(player) {
            return super::read_process_value::<u8>((node + RETRY_NODE_RESERVED) as *const u8)
                .map(|reserved| reserved != 0);
        }
        if node == first {
            return None;
        }
        node = read(node + RETRY_NODE_PREVIOUS)?;
    }
    None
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
    RETRY_STATE_LOGGED.store(false, Ordering::Relaxed);
    RETRY_PRESSED.store(false, Ordering::Relaxed);
    RESERVED.store(false, Ordering::Relaxed);
    CANCELLED.store(false, Ordering::Relaxed);
    CLICKS.store(0, Ordering::Relaxed);
    DECLINED.store(false, Ordering::Relaxed);
    set_decline_step(Decline::Idle);
    DECLINE_LIST.store(0, Ordering::Relaxed);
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
    remember();
}

fn stop(reason: StopReason) {
    if ENABLED.swap(false, Ordering::Relaxed) {
        info!("Auto repeat stopped: {reason:?}");
    }
    STOP_REASON.store(reason as u8, Ordering::Relaxed);
    remember();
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
    if enabled != ENABLED.load(Ordering::Relaxed) {
        // Quests played while off were not the plugin's retries: nothing carries over.
        CARRIED.store(false, Ordering::Relaxed);
        CANCELLED.store(false, Ordering::Relaxed);
        if let Ok(mut at) = CONTINUED_AT.lock() {
            *at = None;
        }
        if let Ok(mut at) = TOGGLED_AT.lock() {
            *at = None;
        }
    }
    if enabled {
        DONE.store(0, Ordering::Relaxed);
        STOP_REASON.store(StopReason::None as u8, Ordering::Relaxed);
    }
    ENABLED.store(enabled, Ordering::Relaxed);
    info!("Auto repeat {}", if enabled { "on" } else { "off" });
    remember();
}

/// Applies the window's options; called every frame, so edits take effect at once. `runs` counts
/// every quest including the one being played, so it allows one retry fewer.
pub fn set_options(runs: Option<u32>) {
    LIMIT.store(
        runs.map_or(-1, |runs| i64::from(runs.saturating_sub(1))),
        Ordering::Relaxed,
    );
}
