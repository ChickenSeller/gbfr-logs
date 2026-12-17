//! Plugin 增强AI: in full auto, walks the player's character back to its target when it is far.
//!
//! In full auto (the game's "super assist" mode, blackboard bool `IsSuperAssistMode`) the
//! player's character runs the assist state machines, which imitate a player's attack inputs but
//! never walk: once the target is beyond an attack's own lunge, the character stands idle. Party
//! members run other state machines, which do walk (`BT::AIMoveAction`); the player's never do.
//!
//! While this plugin is on and the character is in full auto and farther than `WALK_FROM` from
//! its AI move point, the left stick (pad connected) or the move keys (no pad) are held toward
//! the point, relative to the game camera, until it is within `WALK_UNTIL`. The move point
//! (blackboard vector 0xDE2BB15E, the point `AIMoveAction` type 4 walks to) follows the AI's
//! target; the nearest enemy is used when it is not set. The player's own stick or keys win.
//!
//! Game 2.1.1: an actor's blackboard is its `ExBlackBoard` base. The behaviour-tree conditions
//! read values by the CRC-32 of their name, from `std::unordered_map`s whose list sentinel is at
//! `+0xD8` (bools, value at `+0x14` of a node) and `+0x18` (vectors, value at `+0x20`); a node
//! keeps its key at `+0x10`. Actors keep their position at `+0x30`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use log::info;

use super::entities::{self, Kind};
use super::read_process_value;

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
/// Walking stops within this.
const WALK_UNTIL: f32 = 12.0;
/// How often the steering is worked out again.
const EVERY: Duration = Duration::from_millis(250);
/// How long one steer holds; renewed every `EVERY`, so it lapses on its own if ticks stop.
const STEER_MS: u64 = 400;
/// Full stick tilt.
const FULL_TILT: f32 = 32000.0;

static ENABLED: AtomicBool = AtomicBool::new(false);

struct State {
    at: Option<Instant>,
    /// The character being walked.
    walking: Option<usize>,
}

static STATE: Mutex<State> = Mutex::new(State {
    at: None,
    walking: None,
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
    if state.walking.take().is_some() {
        crate::overlay::gamepad::stop_steering();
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
    let right = fz * dx - fx * dz;
    Some(((right * FULL_TILT) as i16, (forward * FULL_TILT) as i16))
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
    let point = board_value::<[f32; 4]>(board + VECTORS, MOVE_POINT, VECTOR_VALUE)
        .map(|v| [v[0], v[1], v[2]])
        .filter(|p| p.iter().any(|x| *x != 0.0))
        .or_else(|| {
            characters
                .iter()
                .filter(|c| c.kind == Kind::Enemy)
                .filter_map(|c| position(c.instance))
                .min_by(|a, b| distance(me, *a).total_cmp(&distance(me, *b)))
        });
    let Some(point) = point else {
        stop(&mut state);
        return;
    };
    let far = distance(me, point);
    let walking = state.walking == Some(character.instance);
    if (!walking && far <= WALK_FROM) || (walking && far < WALK_UNTIL) {
        if walking {
            info!("Enhanced AI: {} reached its target ({far:.1} m)", character.class);
        }
        stop(&mut state);
        return;
    }
    let Some((eye, target)) = crate::overlay::debug_view::camera_eye_target() else {
        return;
    };
    let Some((x, y)) = stick_toward(me, point, eye, target) else {
        return;
    };
    crate::overlay::gamepad::steer(x, y, STEER_MS);
    if !walking {
        info!(
            "Enhanced AI: {} is {far:.1} m from its target: walking to it by {}",
            character.class,
            crate::overlay::gamepad::steer_via()
        );
        state.walking = Some(character.instance);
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
    fn stick_points_along_the_camera() {
        let eye = [0.0, 2.0, -5.0];
        let target = [0.0, 2.0, 0.0];
        // Straight ahead of the camera: stick up.
        assert_eq!(stick_toward([0.0; 3], [0.0, 0.0, 10.0], eye, target), Some((0, 32000)));
        // Behind: stick down.
        assert_eq!(stick_toward([0.0; 3], [0.0, 0.0, -10.0], eye, target), Some((0, -32000)));
        // To the side (+x): the sign the in-game test confirmed walks the right way.
        assert_eq!(stick_toward([0.0; 3], [10.0, 0.0, 0.0], eye, target), Some((32000, 0)));
    }
}
