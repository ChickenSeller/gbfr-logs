//! Plugin 增强AI: in full auto, walks the player's character back to its target when it is far.
//!
//! In full auto (the game's "super assist" mode, blackboard bool `IsSuperAssistMode`) the
//! player's character runs the assist state machines, which imitate a player's attack inputs but
//! never walk: once the target is beyond an attack's own lunge, the character stands idle. Party
//! members run other state machines, which do walk (`BT::AIMoveAction`); the player's never do.
//!
//! While this plugin is on and the character is in full auto and farther than `WALK_FROM` from
//! its target enemy, the left stick (pad connected) or the move keys (no pad) are held toward the
//! enemy (measured on the ground), relative to the game camera. Within `WALK_UNTIL` the walk
//! goes on as a close-in, down to `CLOSE_UNTIL` or until full auto does something itself.
//! The target enemy is the one nearest the AI move point (blackboard vector 0xDE2BB15E, the point
//! `AIMoveAction` type 4 walks to), or the nearest enemy when it is not set; the point itself
//! trails the enemy and is not walked to. A walk that does not move the character for `STALL` is
//! given up for `REST`. The player's own stick or keys win.
//!
//! Game 2.1.1: an actor's blackboard is its `ExBlackBoard` base. The behaviour-tree conditions
//! read values by the CRC-32 of their name, from `std::unordered_map`s whose list sentinel is at
//! `+0xD8` (bools, value at `+0x14` of a node) and `+0x18` (vectors, value at `+0x20`); a node
//! keeps its key at `+0x10`. Actors keep their position at `+0x30`.
//!
//! In the background the game clears what it read from the pads: right after reading them it
//! tests its window state for "background" or "minimized" (`test [state], 6`, game 2.1.1
//! 0x1406701D0) and zeroes every pad. While a walk is held the test asks for "minimized" only
//! (4), so the stick gets through with the game in the background; nothing else the game does
//! in the background (muting, letting the mouse go) changes.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use log::{info, warn};
use hudhook::windows::Win32::System::Memory::{
    VirtualProtect, PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS,
};

use crate::process::Process;

use super::entities::{self, Kind};
use super::read_process_value;

/// `test [window state], 6; jz` right after the pads are read; the mask byte is at +6.
const PAD_CLEAR_SIG: &str = "f7 05 ? ? ? ? 06 00 00 00 0f 84 ? ? ? ? c5 f8 57 c0";
const PAD_CLEAR_MASK: usize = 6;
/// Background (2) or minimized (4): the game's own mask.
const CLEAR_IN_BACKGROUND: u8 = 6;
/// Minimized only.
const CLEAR_WHEN_MINIMIZED: u8 = 4;
static PAD_MASK: AtomicUsize = AtomicUsize::new(0);

pub fn setup(process: &Process) -> Result<()> {
    let mask = process.search_match_address(PAD_CLEAR_SIG)? + PAD_CLEAR_MASK;
    if read_process_value::<u8>(mask as *const u8) != Some(CLEAR_IN_BACKGROUND) {
        return Err(anyhow!("the pad clear test is not what game 2.1.1 has"));
    }
    PAD_MASK.store(mask, Ordering::Relaxed);
    Ok(())
}

/// Lets the pads through in the background (a walk is held) or not.
fn pads_in_background(on: bool) {
    let mask = PAD_MASK.load(Ordering::Relaxed);
    if mask == 0 {
        return;
    }
    let value = if on { CLEAR_WHEN_MINIMIZED } else { CLEAR_IN_BACKGROUND };
    if read_process_value::<u8>(mask as *const u8) == Some(value) {
        return;
    }
    unsafe {
        let mut old = PAGE_PROTECTION_FLAGS(0);
        if let Err(error) = VirtualProtect(mask as *const c_void, 1, PAGE_EXECUTE_READWRITE, &mut old) {
            warn!("Enhanced AI: could not change the pad clear test: {error}");
            return;
        }
        (mask as *mut u8).write_volatile(value);
        let mut ignored = PAGE_PROTECTION_FLAGS(0);
        let _ = VirtualProtect(mask as *const c_void, 1, old, &mut ignored);
    }
}

/// DIAGNOSTIC: whether a window of the game has the focus.
fn game_in_foreground() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    pid == std::process::id()
}

/// Puts the game's own test back, for unloading.
pub fn restore() {
    pads_in_background(false);
}

const BOOLS: usize = 0xD8;
const BOOL_VALUE: usize = 0x14;
const VECTORS: usize = 0x18;
const VECTOR_VALUE: usize = 0x20;
const NODE_KEY: usize = 0x10;
const MAX_NODES: usize = 4096;
const ACTOR_POSITION: usize = 0x30;
/// `crc32("IsSuperAssistMode")`.
const SUPER_ASSIST: u32 = 0x4D2D_CA90;
/// The point `AIMoveAction` type 4 walks to (name not in the game).
const MOVE_POINT: u32 = 0xDE2B_B15E;

/// Farther than this from the move point, the character is walked to it.
const WALK_FROM: f32 = 20.0;
/// Within this a walk from afar turns into a close-in (on to `CLOSE_UNTIL`). Stopping here left
/// full auto idle at 12 m: 1017 of 1845 idle walks in a night came right after such a stop.
const WALK_UNTIL: f32 = 12.0;
/// The action a character idles in. Full auto stops attacking well inside `WALK_FROM` (seen:
/// idle at 14-17 m), so idling this long beyond `CLOSE_FROM` starts a walk too.
const IDLE_ACTION: &str = "ExActWait";
const IDLE_FOR: Duration = Duration::from_millis(500);
/// An idle character is walked in from this close, and on until `CLOSE_UNTIL`: full auto also
/// idles inside `WALK_UNTIL` (seen: 19 s at 8.8 m and at 10.6 m), attacking from about 5 m; it
/// also idled 10-17 s at 5-6 m.
const CLOSE_FROM: f32 = 4.5;
const CLOSE_UNTIL: f32 = 3.0;
/// The action of a character running; anything else ends a walk to close in (it attacks).
const RUN_ACTION: &str = "ExActRun";
/// Enemies this far above or below are out of reach (seen: one 211 m under the arena).
const REACH_HEIGHT: f32 = 30.0;
/// A target this far above is in the air (seen: a dragon flying 11.8 m up): walking under it
/// gets nothing, as full auto only idles there and dodges back out until it lands.
const AIRBORNE: f32 = 6.0;
/// How often the steering is worked out again.
const EVERY: Duration = Duration::from_millis(250);
/// How long one steer holds; renewed every `EVERY`, so it lapses on its own if ticks stop.
const STEER_MS: u64 = 400;
/// Full stick tilt.
const FULL_TILT: f32 = 32000.0;
/// A walk is getting somewhere while the character comes this much closer to its target, or the
/// target itself moves this far (a walk that keeps up with a running target still works). Not
/// "the character moved": sliding along a wall under a boss on a ledge moves it without end.
const MOVED_BY: f32 = 2.0;
/// A walk that has not moved the character for this long is given up.
const STALL: Duration = Duration::from_secs(3);
/// How long walking stays off after giving up.
const REST: Duration = Duration::from_secs(8);
/// A walk that stalls while running (or idle) ran into something: 790 of 900 stalls in a night
/// were the character running straight at its target and stopping dead under an enemy on a ledge,
/// with full auto idling there too. It first runs off at this angle, one side and then the other.
const DETOUR_ANGLE: f32 = 75.0;
const DETOUR_FOR: Duration = Duration::from_millis(1500);
/// Detours one walk tries before it is given up.
const DETOURS: u8 = 2;

static ENABLED: AtomicBool = AtomicBool::new(false);

struct State {
    at: Option<Instant>,
    /// The character being walked.
    walking: Option<usize>,
    /// How far the target was, where it was, and when, the last time the walk got somewhere.
    moving: Option<(f32, [f32; 3], Instant)>,
    /// Walking stays off until then after a walk that stopped getting closer.
    resting: Option<Instant>,
    /// Since when the character has been idle.
    idle_since: Option<Instant>,
    /// The walk closes in on an idle character, down to `CLOSE_UNTIL`.
    closing: bool,
    /// Full auto has no move point: the game holds the character (a phase change, the start of
    /// a quest). Walks then stalled 249 times in 257; they wait for the point to come back.
    held: bool,
    /// The rest began while full auto was doing something (attacking, casting): it ends as soon
    /// as the character stands idle, not 8 s later (90 s of idling far off in 12 quests).
    rest_until_idle: bool,
    /// Running off to one side (+1 left of the target, -1 right) until then.
    detour: Option<(Instant, f32)>,
    /// Detours this walk has tried.
    detours: u8,
    /// The side the next detour takes; alternates, so a wall is tried from both ends.
    detour_side: f32,
    /// The target is in the air: no walks until it comes down.
    airborne: bool,
    /// DIAGNOSTIC: when the last status line was written.
    reported: Option<Instant>,
    /// DIAGNOSTIC: where the character was at the last status line.
    reported_at: Option<[f32; 3]>,
}

static STATE: Mutex<State> = Mutex::new(State {
    at: None,
    walking: None,
    moving: None,
    resting: None,
    idle_since: None,
    closing: false,
    held: false,
    rest_until_idle: false,
    detour: None,
    detours: 0,
    detour_side: 1.0,
    airborne: false,
    reported: None,
    reported_at: None,
});

pub fn set_enabled(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        info!("Enhanced AI {}", if enabled { "on" } else { "off" });
        if !enabled {
            stop(&mut STATE.lock().unwrap_or_else(|e| e.into_inner()));
        }
    }
}

fn stop(state: &mut State) {
    state.closing = false;
    state.detour = None;
    state.detours = 0;
    if state.walking.take().is_some() {
        crate::overlay::gamepad::stop_steering();
        pads_in_background(false);
    }
}

/// The blackboard key of a name (the keys above were made with it).
#[cfg(test)]
fn crc32(name: &str) -> u32 {
    let mut crc = !0u32;
    for byte in name.bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// DIAGNOSTIC: the keys of a blackboard bool map whose value is set.
fn board_true_keys(map: usize) -> Vec<u32> {
    let mut keys = Vec::new();
    let Some(sentinel) = read_process_value::<usize>(map as *const usize) else {
        return keys;
    };
    let mut node = read_process_value::<usize>(sentinel as *const usize).unwrap_or(0);
    for _ in 0..MAX_NODES {
        if node == sentinel || node == 0 {
            break;
        }
        if read_process_value::<u8>((node + BOOL_VALUE) as *const u8).is_some_and(|v| v != 0) {
            if let Some(key) = read_process_value::<u32>((node + NODE_KEY) as *const u32) {
                keys.push(key);
            }
        }
        node = read_process_value::<usize>(node as *const usize).unwrap_or(0);
    }
    keys.sort_unstable();
    keys
}

/// The value under `key` in a blackboard map whose list sentinel is at `map`.
fn board_value<T: Copy>(map: usize, key: u32, value_at: usize) -> Option<T> {
    let sentinel = read_process_value::<usize>(map as *const usize)?;
    let mut node = read_process_value::<usize>(sentinel as *const usize)?;
    for _ in 0..MAX_NODES {
        if node == sentinel || node == 0 {
            return None;
        }
        if read_process_value::<u32>((node + NODE_KEY) as *const u32)? == key {
            return read_process_value::<T>((node + value_at) as *const T);
        }
        node = read_process_value::<usize>(node as *const usize)?;
    }
    None
}

fn position(actor: usize) -> Option<[f32; 3]> {
    let v = read_process_value::<[f32; 3]>((actor + ACTOR_POSITION) as *const [f32; 3])?;
    v.iter()
        .all(|x| x.is_finite() && x.abs() < 1.0e6)
        .then_some(v)
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// The distance seen from above (y is up).
fn ground_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// A point off to one side of the way from `from` to `to`, `DETOUR_ANGLE` from it on the ground
/// (`side` +1 turns left, -1 right, seen from above with y up).
fn detour_point(from: [f32; 3], to: [f32; 3], side: f32) -> [f32; 3] {
    let (dx, dz) = (to[0] - from[0], to[2] - from[2]);
    let (sin, cos) = (side * DETOUR_ANGLE).to_radians().sin_cos();
    [from[0] + dx * cos - dz * sin, to[1], from[2] + dx * sin + dz * cos]
}

/// The stick (x, y) pointing from `from` to `to` on the ground, relative to the camera looking
/// from `eye` at `target` (y is up; stick up is the camera's forward, stick right its right).
fn stick_toward(from: [f32; 3], to: [f32; 3], eye: [f32; 3], target: [f32; 3]) -> Option<(i16, i16)> {
    let (fx, fz) = (target[0] - eye[0], target[2] - eye[2]);
    let (dx, dz) = (to[0] - from[0], to[2] - from[2]);
    let (flen, dlen) = ((fx * fx + fz * fz).sqrt(), (dx * dx + dz * dz).sqrt());
    if flen < 1e-3 || dlen < 1e-3 {
        return None;
    }
    let (fx, fz, dx, dz) = (fx / flen, fz / flen, dx / dlen, dz / dlen);
    let forward = fx * dx + fz * dz;
    // The game's world is right-handed seen from above: facing +z, the camera's right is -x.
    // Taken the other way the stick was mirrored, which only looked right for targets ahead and
    // sent the character away from anything off to a side (34 of 39 logged runs fit the mirror).
    let right = fx * dz - fz * dx;
    Some(((right * FULL_TILT) as i16, (forward * FULL_TILT) as i16))
}

/// DIAGNOSTIC: the actor whose hits are counted (the full-auto character) and its hit count.
static HIT_ACTOR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static HITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// DIAGNOSTIC: called for every damage event with the hitting member's own actor.
pub fn count_hit(actor: usize) {
    if actor != 0 && actor == HIT_ACTOR.load(Ordering::Relaxed) {
        HITS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Runs every frame the overlay draws; does its work a few times a second while on.
pub fn tick() {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut state) = STATE.lock() else {
        return;
    };
    let now = Instant::now();
    if state.at.is_some_and(|at| now.duration_since(at) < EVERY) {
        return;
    }
    state.at = Some(now);
    let (_, characters) = entities::characters();
    // The full-auto character: the player's, the only one the game puts in full auto.
    let full_auto = characters.iter().filter(|c| c.kind == Kind::Player).find_map(|c| {
        let board = c.instance + super::rtti::base_offset(c.instance, "ExBlackBoard")?;
        (board_value::<u8>(board + BOOLS, SUPER_ASSIST, BOOL_VALUE)? != 0).then_some((c, board))
    });
    let Some((character, board)) = full_auto else {
        stop(&mut state);
        return;
    };
    let Some(me) = position(character.instance) else {
        return;
    };
    HIT_ACTOR.store(character.instance, Ordering::Relaxed);
    let move_point = board_value::<[f32; 4]>(board + VECTORS, MOVE_POINT, VECTOR_VALUE)
        .map(|v| [v[0], v[1], v[2]])
        .filter(|p| p.iter().any(|x| *x != 0.0));
    let enemies: Vec<[f32; 3]> = characters
        .iter()
        .filter(|c| c.kind == Kind::Enemy)
        .filter_map(|c| position(c.instance))
        .filter(|e| (e[1] - me[1]).abs() <= REACH_HEIGHT)
        .collect();
    let nearest = |to: [f32; 3]| {
        enemies
            .iter()
            .copied()
            .min_by(|a, b| ground_distance(to, *a).total_cmp(&ground_distance(to, *b)))
    };
    let nearest_enemy = nearest(me);
    // The move point only says which enemy the AI is after (the one nearest it): it trails that
    // enemy, so the character walks to and stops by the enemy itself. Stopping by the move point
    // left it attacking the air 20 m short of an enemy that had moved on.
    let Some(point) = move_point.and_then(nearest).or(nearest_enemy) else {
        stop(&mut state);
        return;
    };
    // On the ground: a flying boss is out of reach above, however close the character comes.
    let far = ground_distance(me, point);
    let walking = state.walking == Some(character.instance);
    let current_action = super::actions::current(character.instance);
    if current_action.as_ref().is_some_and(|(_, name)| name == IDLE_ACTION) {
        state.idle_since.get_or_insert(now);
    } else {
        state.idle_since = None;
    }
    let idle = state.idle_since.is_some_and(|since| now.duration_since(since) >= IDLE_FOR);
    // DIAGNOSTIC: what the character does and how far everything is, once a second.
    if state.reported.map_or(true, |at| now.duration_since(at) >= Duration::from_secs(1)) {
        state.reported = Some(now);
        // Which way the character went since the last line, against the way to its target, and
        // the stick a walk would push with the camera now.
        let heading = state.reported_at.and_then(|was| {
            let (mx, mz) = (me[0] - was[0], me[2] - was[2]);
            let (tx, tz) = (point[0] - was[0], point[2] - was[2]);
            let (ml, tl) = ((mx * mx + mz * mz).sqrt(), (tx * tx + tz * tz).sqrt());
            (ml >= 0.5 && tl >= 0.5).then(|| {
                let cos = ((mx * tx + mz * tz) / (ml * tl)).clamp(-1.0, 1.0);
                format!(
                    "moved {ml:.1} m toward yaw {:.0}° ({:.0}° off the target)",
                    mx.atan2(mz).to_degrees(),
                    cos.acos().to_degrees()
                )
            })
        });
        state.reported_at = Some(me);
        let steer = crate::overlay::debug_view::camera_eye_target().map_or_else(
            || "no camera".to_string(),
            |(eye, look)| {
                let yaw = (look[0] - eye[0]).atan2(look[2] - eye[2]).to_degrees();
                let to = (point[0] - me[0]).atan2(point[2] - me[2]).to_degrees();
                let ai = move_point.map_or("none".to_string(), |p| {
                    format!("{:.0}°", (p[0] - me[0]).atan2(p[2] - me[2]).to_degrees())
                });
                format!(
                    "camera yaw {yaw:.0}°, target yaw {to:.0}°, move point yaw {ai}, stick {:?}",
                    stick_toward(me, point, eye, look)
                )
            },
        );
        info!(
            "Enhanced AI heading: {}; {steer}",
            heading.as_deref().unwrap_or("still"),
        );
        let enemy = nearest_enemy.map(|e| format!("{:.1} m (height {:+.1})", ground_distance(me, e), e[1] - me[1]));
        let action = current_action
            .as_ref()
            .map_or_else(|| "?".to_string(), |(id, name)| format!("{name}#{id}"));
        info!(
            "Enhanced AI status: target {:.1} m (height {:+.1}), enemy {}, move point {}, enemies {}, walking {walking}, resting {}, action {action}, hits {}, bools {}",
            far,
            point[1] - me[1],
            enemy.as_deref().unwrap_or("none"),
            move_point.map_or("none".to_string(), |p| format!("{:.1} m", ground_distance(me, p))),
            characters.iter().filter(|c| c.kind == Kind::Enemy).count(),
            state.resting.is_some_and(|until| now < until),
            HITS.swap(0, Ordering::Relaxed),
            board_true_keys(board + BOOLS)
                .iter()
                .map(|k| format!("{k:08x}"))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if move_point.is_none() {
        if !state.held {
            state.held = true;
            info!(
                "Enhanced AI: {} has no move point; waiting for the game to let it go",
                character.class
            );
        }
        stop(&mut state);
        return;
    }
    if state.held {
        // Whatever a walk ran into while held is over: walk again at once.
        state.held = false;
        state.resting = None;
    }
    if !walking && state.resting.is_some_and(|until| now < until) {
        if !(state.rest_until_idle && idle) {
            return;
        }
        state.resting = None;
    }
    let airborne = point[1] - me[1] > AIRBORNE;
    if airborne != state.airborne {
        state.airborne = airborne;
        info!(
            "Enhanced AI: {}'s target is {} ({:+.1} m)",
            character.class,
            if airborne { "in the air; not walking to it until it lands" } else { "back on the ground" },
            point[1] - me[1],
        );
    }
    if airborne {
        stop(&mut state);
        return;
    }
    let start_from = if idle { CLOSE_FROM } else { WALK_FROM };
    if walking && !state.closing && far < WALK_UNTIL {
        state.closing = true;
    }
    let until = if state.closing { CLOSE_UNTIL } else { WALK_UNTIL };
    // Closing in ends once full auto does something itself (attacks, dodges).
    let acting = current_action
        .as_ref()
        .is_some_and(|(_, name)| name != IDLE_ACTION && name != RUN_ACTION);
    if walking && state.closing && acting {
        stop(&mut state);
        return;
    }
    if (!walking && far <= start_from) || (walking && far < until) {
        if walking {
            info!(
                "Enhanced AI: {} reached its target ({far:.1} m) [{}; {}]",
                character.class,
                crate::overlay::gamepad::take_steer_stats(),
                if game_in_foreground() { "foreground" } else { "background" },
            );
        }
        stop(&mut state);
        return;
    }
    if walking {
        if let Some((until, side)) = state.detour {
            if now < until {
                let Some((eye, target)) = crate::overlay::debug_view::camera_eye_target() else {
                    return;
                };
                let aim = detour_point(me, point, side);
                if let Some((x, y)) = stick_toward(me, aim, eye, target) {
                    crate::overlay::gamepad::steer(x, y, STEER_MS);
                }
                return;
            }
            // Back toward the target, with a fresh stall timer.
            state.detour = None;
            state.moving = Some((far, point, now));
        }
        match state.moving {
            Some((was, target_at, _))
                if was - far >= MOVED_BY || distance(target_at, point) >= MOVED_BY =>
            {
                state.moving = Some((far, point, now))
            }
            Some((_, _, since))
                if now.duration_since(since) >= STALL
                    && state.detours < DETOURS
                    && current_action
                        .as_ref()
                        .is_some_and(|(_, name)| name == RUN_ACTION || name == IDLE_ACTION) =>
            {
                let side = state.detour_side;
                state.detour_side = -side;
                state.detours += 1;
                state.detour = Some((now + DETOUR_FOR, side));
                info!(
                    "Enhanced AI: {} is blocked {far:.1} m from its target (height {:+.1}); going round to the {} ({}/{DETOURS})",
                    character.class,
                    point[1] - me[1],
                    if side > 0.0 { "left" } else { "right" },
                    state.detours,
                );
                return;
            }
            Some((_, _, since)) if now.duration_since(since) >= STALL => {
                // Something holds it (an attack it is in, the start of a quest, a wall): leave it
                // to full auto for a while rather than hold the stick for good.
                info!(
                    "Enhanced AI: {} has not moved in {} s ({far:.1} m from its target); leaving it to full auto for {} s [{}; {}; action {}]",
                    character.class,
                    STALL.as_secs(),
                    REST.as_secs(),
                    crate::overlay::gamepad::take_steer_stats(),
                    if game_in_foreground() { "foreground" } else { "background" },
                    current_action.as_ref().map_or("?", |(_, name)| name.as_str()),
                );
                stop(&mut state);
                state.resting = Some(now + REST);
                state.rest_until_idle = current_action
                    .as_ref()
                    .is_some_and(|(_, name)| name != IDLE_ACTION && name != RUN_ACTION);
                return;
            }
            Some(_) => {}
            None => state.moving = Some((far, point, now)),
        }
    }
    let Some((eye, target)) = crate::overlay::debug_view::camera_eye_target() else {
        return;
    };
    let Some((x, y)) = stick_toward(me, point, eye, target) else {
        return;
    };
    crate::overlay::gamepad::steer(x, y, STEER_MS);
    if !walking {
        state.closing = idle && far <= WALK_FROM;
        info!(
            "Enhanced AI: {} is {far:.1} m from its target{}: walking to it by {}",
            character.class,
            if idle { " and idle" } else { "" },
            crate::overlay::gamepad::steer_via()
        );
        state.walking = Some(character.instance);
        let _ = crate::overlay::gamepad::take_steer_stats();
        pads_in_background(true);
        state.moving = Some((far, point, now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_game_keys() {
        assert_eq!(crc32("123456789"), 0xCBF4_3926);
        assert_eq!(crc32("IsSuperAssistMode"), SUPER_ASSIST);
    }

    #[test]
    fn detours_turn_off_the_way_both_ways() {
        let (from, to) = ([0.0; 3], [0.0, 0.0, 10.0]);
        for side in [1.0, -1.0] {
            let p = detour_point(from, to, side);
            let angle = (p[0].atan2(p[2]).to_degrees()).abs();
            assert!((angle - DETOUR_ANGLE).abs() < 0.01, "{angle}");
            assert!((ground_distance(from, p) - 10.0).abs() < 0.01);
        }
        assert!(detour_point(from, to, 1.0)[0] * detour_point(from, to, -1.0)[0] < 0.0);
    }

    #[test]
    fn stick_points_along_the_camera() {
        let eye = [0.0, 2.0, -5.0];
        let target = [0.0, 2.0, 0.0];
        // Straight ahead of the camera: stick up.
        assert_eq!(stick_toward([0.0; 3], [0.0, 0.0, 10.0], eye, target), Some((0, 32000)));
        // Behind: stick down.
        assert_eq!(stick_toward([0.0; 3], [0.0, 0.0, -10.0], eye, target), Some((0, -32000)));
        // To the side (+x): the camera's left, as the game's runs showed.
        assert_eq!(stick_toward([0.0; 3], [10.0, 0.0, 0.0], eye, target), Some((-32000, 0)));
    }
}
