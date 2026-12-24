//! Gamepad input for overlay lists, read through XInput (pads 0 to 3 together): the D-pad moves,
//! like the left stick, held down it repeats, A toggles, the shoulder buttons jump a page.
//!
//! While a list uses the gamepad, the game must not act on the same presses: the game reads its
//! pads through `XInputGetState` of xinput9_1_0.dll, which is hooked to hand it an idle pad then.
//! The overlay reads through the hook's original function, so it keeps the real state.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use log::info;
use retour::static_detour;
use windows::core::s;
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::Win32::UI::Input::XboxController::{
    XInputGetState, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BUTTON_FLAGS,
    XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER,
    XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE,
};

static_detour! {
    pub(crate) static XInputGetStateHook: unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;
}

/// The game's pads read as idle until then (milliseconds since `EPOCH`); renewed every frame
/// the overlay list uses the gamepad, so it lapses on its own once the list is gone.
static BLOCK_UNTIL: AtomicU64 = AtomicU64::new(0);
const BLOCK_FOR: Duration = Duration::from_millis(200);
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Hides the pads from the game for the next moment; call every frame while needed.
pub fn block_game() {
    BLOCK_UNTIL.store(now_ms() + BLOCK_FOR.as_millis() as u64, Ordering::Relaxed);
}

fn game_blocked() -> bool {
    now_ms() < BLOCK_UNTIL.load(Ordering::Relaxed)
}

/// Experiment: the left stick the game is handed (x, y packed), until then (ms since `EPOCH`).
static STEER: AtomicU64 = AtomicU64::new(0);
static STEER_UNTIL: AtomicU64 = AtomicU64::new(0);
/// A real stick past this is the player's own input, which wins. Half tilt: a worn stick can
/// rest past a quarter (8609 seen) and the game ignores it, so a lower bound would leave the
/// steer out while nothing moves the character.
const OWN_STICK: i32 = 16000;

/// Holds the game's left stick at (x, y) for the next moment; call again to keep it.
pub fn steer(x: i16, y: i16, for_ms: u64) {
    STEER.store(((x as u16 as u64) << 16) | y as u16 as u64, Ordering::Relaxed);
    STEER_UNTIL.store(now_ms() + for_ms, Ordering::Relaxed);
}

/// Stops steering at once.
pub fn stop_steering() {
    STEER_UNTIL.store(0, Ordering::Relaxed);
}

/// When a pad last answered as connected (ms since `EPOCH`); 0 when never.
static PAD_SEEN: AtomicU64 = AtomicU64::new(0);
/// Without a pad answering this recently, steering goes to the keyboard instead.
const PAD_RECENT_MS: u64 = 1000;

/// Which device steering goes through now.
pub fn steer_via() -> &'static str {
    let seen = PAD_SEEN.load(Ordering::Relaxed);
    if seen != 0 && now_ms().saturating_sub(seen) < PAD_RECENT_MS {
        "pad"
    } else {
        "keyboard"
    }
}

/// Keyboard steering (no pad connected): which of W, A, S, D to hold, as bits 0..3, or `None`.
pub fn steer_keys() -> Option<u8> {
    let now = now_ms();
    if now >= STEER_UNTIL.load(Ordering::Relaxed) {
        return None;
    }
    let seen = PAD_SEEN.load(Ordering::Relaxed);
    if seen != 0 && now.saturating_sub(seen) < PAD_RECENT_MS {
        return None;
    }
    let packed = STEER.load(Ordering::Relaxed);
    let (x, y) = ((packed >> 16) as u16 as i16 as i32, packed as u16 as i16 as i32);
    // Eight directions: a component past sin 22.5° of full tilt holds its key.
    const ON: i32 = 12_000;
    let mut keys = 0;
    if y > ON {
        keys |= 1; // W
    }
    if x < -ON {
        keys |= 2; // A
    }
    if y < -ON {
        keys |= 4; // S
    }
    if x > ON {
        keys |= 8; // D
    }
    Some(keys)
}

/// DIAGNOSTIC: what became of the steering since the last [`take_steer_stats`]: the game's pad
/// reads while steering, the ones steered, the ones left to the player's own stick, the ones
/// blanked for the overlay menu, and how often the packet number changed.
static READS: AtomicU64 = AtomicU64::new(0);
static STEERED: AtomicU64 = AtomicU64::new(0);
static OWN: AtomicU64 = AtomicU64::new(0);
static BLANKED: AtomicU64 = AtomicU64::new(0);
static PACKETS: AtomicU64 = AtomicU64::new(0);
static LAST_PACKET: AtomicU64 = AtomicU64::new(u64::MAX);

/// DIAGNOSTIC: the counts above as text, starting them again.
pub fn take_steer_stats() -> String {
    format!(
        "pad reads {}, steered {}, own stick {}, blanked {}, new packets {}",
        READS.swap(0, Ordering::Relaxed),
        STEERED.swap(0, Ordering::Relaxed),
        OWN.swap(0, Ordering::Relaxed),
        BLANKED.swap(0, Ordering::Relaxed),
        PACKETS.swap(0, Ordering::Relaxed),
    )
}

fn apply_steer(state: &mut XINPUT_STATE) {
    if now_ms() >= STEER_UNTIL.load(Ordering::Relaxed) {
        return;
    }
    READS.fetch_add(1, Ordering::Relaxed);
    if LAST_PACKET.swap(state.dwPacketNumber as u64, Ordering::Relaxed) != state.dwPacketNumber as u64 {
        PACKETS.fetch_add(1, Ordering::Relaxed);
    }
    let pad = &mut state.Gamepad;
    let own = (pad.sThumbLX as i32).abs().max((pad.sThumbLY as i32).abs());
    if own > OWN_STICK {
        OWN.fetch_add(1, Ordering::Relaxed);
        return;
    }
    STEERED.fetch_add(1, Ordering::Relaxed);
    let packed = STEER.load(Ordering::Relaxed);
    pad.sThumbLX = (packed >> 16) as u16 as i16;
    pad.sThumbLY = packed as u16 as i16;
}

pub fn install() -> Result<()> {
    unsafe {
        let module = GetModuleHandleA(s!("xinput9_1_0.dll"))
            .map_err(|_| anyhow!("xinput9_1_0.dll not loaded"))?;
        let get_state = GetProcAddress(module, s!("XInputGetState"))
            .ok_or_else(|| anyhow!("XInputGetState not found"))?;
        XInputGetStateHook
            .initialize(std::mem::transmute(get_state), |pad, state| {
                let result = XInputGetStateHook.call(pad, state);
                if result == 0 && !state.is_null() && game_blocked() {
                    if now_ms() < STEER_UNTIL.load(Ordering::Relaxed) {
                        BLANKED.fetch_add(1, Ordering::Relaxed);
                    }
                    (*state).Gamepad = Default::default();
                } else if result == 0 && !state.is_null() {
                    PAD_SEEN.store(now_ms().max(1), Ordering::Relaxed);
                    apply_steer(&mut *state);
                }
                result
            })?
            .enable()?;
    }
    info!("Gamepad: game XInput hooked");
    Ok(())
}

/// One pad's state, bypassing the hook (the export may be the same function the game uses).
fn read_pad(pad: u32, state: &mut XINPUT_STATE) -> u32 {
    if XInputGetStateHook.is_enabled() {
        unsafe { XInputGetStateHook.call(pad, state) }
    } else {
        unsafe { XInputGetState(pad, state) }
    }
}

/// What a frame's gamepad input asks of a list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListInput {
    /// Rows to move the cursor by (negative is up).
    pub moved: i32,
    /// A (× on a PlayStation pad).
    pub toggle: bool,
    /// B (○).
    pub cancel: bool,
    /// X (□).
    pub west: bool,
    /// Y (△).
    pub north: bool,
}

const FIRST_REPEAT: Duration = Duration::from_millis(400);
const REPEAT: Duration = Duration::from_millis(80);
const PAGE: i32 = 10;
/// The left stick pushed past half way up or down counts as a press; above XInput's buttons.
const STICK_THRESHOLD: i32 = 16_384;
const STICK_UP: u32 = 1 << 16;
const STICK_DOWN: u32 = 1 << 17;

#[derive(Default)]
pub struct Gamepad {
    previous: u32,
    /// The held direction and when it next repeats.
    repeat: Option<(u32, Instant)>,
}

impl Gamepad {
    /// The pads' buttons, with the left stick pushed up or down as two more buttons.
    fn buttons() -> u32 {
        let mut buttons = 0;
        for pad in 0..4 {
            let mut state = XINPUT_STATE::default();
            if read_pad(pad, &mut state) == 0 {
                buttons |= state.Gamepad.wButtons.0 as u32;
                let stick = state.Gamepad.sThumbLY as i32;
                if stick > STICK_THRESHOLD {
                    buttons |= STICK_UP;
                } else if stick < -STICK_THRESHOLD {
                    buttons |= STICK_DOWN;
                }
            }
        }
        buttons
    }

    /// Reads the pads; call once a frame while the list has focus.
    pub fn list_input(&mut self) -> ListInput {
        let now = Instant::now();
        let buttons = Self::buttons();
        let pressed = buttons & !self.previous;
        self.previous = buttons;
        let flag = |flag: XINPUT_GAMEPAD_BUTTON_FLAGS| flag.0 as u32;

        let mut input = ListInput {
            toggle: pressed & flag(XINPUT_GAMEPAD_A) != 0,
            cancel: pressed & flag(XINPUT_GAMEPAD_B) != 0,
            west: pressed & flag(XINPUT_GAMEPAD_X) != 0,
            north: pressed & flag(XINPUT_GAMEPAD_Y) != 0,
            ..ListInput::default()
        };
        let directions = [
            (flag(XINPUT_GAMEPAD_DPAD_UP), -1),
            (flag(XINPUT_GAMEPAD_DPAD_DOWN), 1),
            (STICK_UP, -1),
            (STICK_DOWN, 1),
            (flag(XINPUT_GAMEPAD_LEFT_SHOULDER), -PAGE),
            (flag(XINPUT_GAMEPAD_RIGHT_SHOULDER), PAGE),
        ];
        let mut any_held = false;
        for (bit, step) in directions {
            if pressed & bit != 0 {
                input.moved += step;
                self.repeat = Some((bit, now + FIRST_REPEAT));
            }
            if buttons & bit != 0 {
                any_held = true;
                if let Some((repeating, at)) = self.repeat {
                    if repeating == bit && now >= at {
                        input.moved += step;
                        self.repeat = Some((bit, now + REPEAT));
                    }
                }
            }
        }
        if !any_held {
            self.repeat = None;
        }
        input
    }

    /// Forgets the buttons held, so a press made elsewhere does not act here.
    pub fn reset(&mut self) {
        self.previous = Self::buttons();
        self.repeat = None;
    }
}
