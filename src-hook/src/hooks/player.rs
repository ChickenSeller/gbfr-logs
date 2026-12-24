use std::{
    collections::HashMap,
    ffi::CString,
    sync::{Mutex, OnceLock},
};

use anyhow::{anyhow, Result};
use log::info;
use protocol::PlayerIdentityEvent;
use retour::static_detour;

use crate::{event, process::Process};

type RefreshPlayerIdentityFunc = unsafe extern "system" fn(*const usize);

static_detour! {
    pub(crate) static RefreshPlayerIdentity: unsafe extern "system" fn(*const usize);
}

/// Offset of the 0x250-byte player identity snapshot in a game 2.0.2 player
/// record. This record is not an actor and must never be passed to actor vfuncs.
const PLAYER_IDENTITY_OFFSET: usize = 0x5E60;
const PLAYER_KEY_OFFSET: usize = 0x5EA8;
const IS_ONLINE_OFFSET: usize = 0x1C8;
const CHARACTER_NAME_OFFSET: usize = 0x1E8;
const DISPLAY_NAME_OFFSET: usize = 0x208;
const PARTY_INDEX_OFFSET: usize = 0x22C;
const VBUFFER_INLINE_CAPACITY: usize = 0x0F;
const MAX_PLAYER_NAME_BYTES: usize = 0x100;
const INVALID_PLAYER_KEY: u32 = 0x887A_E0B0;
/// Concrete game 2.0.2 player actors retain the exact identity snapshot used
/// by the party UI. Its party index is therefore authoritative even when two,
/// three, or four players use the same character and attack in any order.
const ACTOR_IDENTITY_SNAPSHOT_OFFSET: usize = 0x1AE90;
/// The owning player's key inside a concrete game 2.0.2 player actor.
/// This is only a compatibility fallback: same-character players deliberately
/// share this key, so it must never be used to guess between multiple names.
const ACTOR_PLAYER_KEY_OFFSET: usize = 0x1AB40;

/// Where the identity snapshot pointer is in a player actor of the running game: game updates
/// grow the player actor (2.1.1 did), moving it and everything after it. Searched for in the
/// actor when the known offset holds no identity; the other actor offsets are taken to move by
/// as much (checked by what they read).
static SNAPSHOT_OFFSET: super::discover::Found =
    super::discover::Found::new(std::time::Duration::from_secs(10));
/// Where in a player actor the snapshot pointer is looked for.
const SNAPSHOT_SEARCH: std::ops::Range<usize> = 0x8000..0x40000;

/// The identity snapshot offset in `actor` (a player actor), once known.
fn snapshot_offset(actor: *const u8) -> Option<usize> {
    if let Some(offset) = SNAPSHOT_OFFSET.get() {
        return Some(offset);
    }
    let identity_at = |offset: usize| {
        let snapshot =
            super::read_process_value::<*const u8>(actor.wrapping_add(offset).cast::<*const u8>())?;
        read_player_identity(snapshot)
    };
    if identity_at(ACTOR_IDENTITY_SNAPSHOT_OFFSET).is_some() {
        SNAPSHOT_OFFSET.set(ACTOR_IDENTITY_SNAPSHOT_OFFSET);
        return Some(ACTOR_IDENTITY_SNAPSHOT_OFFSET);
    }
    SNAPSHOT_OFFSET.get_or_search(|| {
        let mut candidates = Vec::new();
        for page in SNAPSHOT_SEARCH.step_by(0x1000) {
            let Some(bytes) = super::read_process_bytes(actor.wrapping_add(page), 0x1000) else {
                break;
            };
            for (index, word) in bytes.chunks_exact(8).enumerate() {
                let value = usize::from_le_bytes(word.try_into().expect("8 bytes"));
                if !super::discover::is_pointer(value) {
                    continue;
                }
                let offset = page + index * 8;
                if let Some(identity) = read_player_identity(value as *const u8) {
                    candidates.push((offset, identity));
                }
            }
        }
        info!(
            "Identity snapshot search in player actor {:#x}: {}",
            actor as usize,
            if candidates.is_empty() {
                "nothing found".to_string()
            } else {
                candidates
                    .iter()
                    .take(12)
                    .map(|(offset, identity)| {
                        format!(
                            "{offset:#x} (party {}, {}, {})",
                            identity.party_index,
                            identity.display_name.to_string_lossy(),
                            identity.character_name.to_string_lossy()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
        // Several fields may point at the snapshot; the layout moves little, so the nearest.
        candidates
            .into_iter()
            .map(|(offset, _)| offset)
            .min_by_key(|offset| offset.abs_diff(ACTOR_IDENTITY_SNAPSHOT_OFFSET))
    })
}

/// A 2.0.2 player actor offset at or past the identity data (from 0x15000), moved as the
/// snapshot pointer moved in the running game.
fn shifted(offset: usize, snapshot_offset: usize) -> usize {
    (offset as isize + snapshot_offset as isize - ACTOR_IDENTITY_SNAPSHOT_OFFSET as isize) as usize
}

/// How far a 2.0.2 loadout offset moved in the running game, found by what is there: the fields
/// before the snapshot did not all move as far as it (2.1.1: stats +0x380, snapshot +0x3C0).
/// Tries every shift from none to the snapshot's (and a little past), nearest the snapshot's
/// first, keeping the first that `looks_right` accepts. Cached per field once accepted.
fn loadout_shift(
    cache: &super::discover::Found,
    actor: *const u8,
    snapshot_offset: usize,
    looks_right: impl Fn(*const u8, isize) -> bool,
) -> Option<isize> {
    let snapshot_shift = snapshot_offset as isize - ACTOR_IDENTITY_SNAPSHOT_OFFSET as isize;
    if snapshot_shift == 0 {
        return Some(0);
    }
    // Stored as the shift plus a bias, as `Found` keeps unsigned values.
    const BIAS: isize = 0x10_0000;
    cache
        .get_or_search(|| {
            let limit = snapshot_shift.abs() + 0x40;
            let mut shifts: Vec<isize> = (-limit..=limit).step_by(8).collect();
            shifts.sort_by_key(|shift| (shift - snapshot_shift).abs());
            shifts
                .into_iter()
                .find(|shift| looks_right(actor, *shift))
                .map(|shift| (shift + BIAS) as usize)
        })
        .map(|stored| stored as isize - BIAS)
}

static STATS_SHIFT: super::discover::Found =
    super::discover::Found::new(std::time::Duration::from_secs(10));
static OVERMASTERY_SHIFT: super::discover::Found =
    super::discover::Found::new(std::time::Duration::from_secs(10));

/// The shifts in use, once each time they change, so the constants can be updated from a log.
fn log_loadout_shifts(snapshot_offset: usize, stats: isize, overmasteries: Option<isize>) {
    if snapshot_offset == ACTOR_IDENTITY_SNAPSHOT_OFFSET {
        return;
    }
    static LAST: std::sync::Mutex<Option<(usize, isize, Option<isize>)>> =
        std::sync::Mutex::new(None);
    let now = Some((snapshot_offset, stats, overmasteries));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != now {
        info!(
            "Player actor layout: snapshot {snapshot_offset:#x}, stats {:#x}, weapon {:#x}, overmasteries {}",
            (ACTOR_STATS_OFFSET as isize + stats) as usize,
            (ACTOR_WEAPON_OFFSET as isize + stats) as usize,
            overmasteries.map_or("not found yet".to_string(), |shift| format!(
                "{:#x}",
                (ACTOR_OVERMASTERY_OFFSET as isize + shift) as usize
            ))
        );
        *last = now;
    }
}

fn at(actor: *const u8, offset: usize, shift: isize) -> *const u8 {
    actor.wrapping_offset(offset as isize + shift)
}

/// Stats begin with the level, then HP and attack.
fn stats_look_right(actor: *const u8, shift: isize) -> bool {
    let stats = at(actor, ACTOR_STATS_OFFSET, shift);
    matches!(
        (read_u32(stats, 0), read_u32(stats, 4), read_u32(stats, 8)),
        (Some(level), Some(hp), Some(attack))
            if (1..=200).contains(&level)
                && (100..100_000_000).contains(&hp)
                && (100..100_000_000).contains(&attack)
    )
}

/// Four `{id, flags, unknown, value}` entries, each empty or with one flag bit and a sane value,
/// at least one of them set.
fn overmasteries_look_right(actor: *const u8, shift: isize) -> bool {
    let mut set = 0;
    for index in 0..OVERMASTERY_COUNT {
        let entry = at(
            actor,
            ACTOR_OVERMASTERY_OFFSET + index * OVERMASTERY_SIZE,
            shift,
        );
        let (Some(id), Some(flags), Some(value)) = (
            read_u32(entry, 0),
            read_u32(entry, 4),
            read_f32(entry, 0x0C),
        ) else {
            return false;
        };
        if id == 0 && flags == 0 {
            continue;
        }
        if !flags.is_power_of_two() || flags > 0x1_0000 || !(0.0..100_000.0).contains(&value) {
            return false;
        }
        set += 1;
    }
    set > 0
}

/// Unique game 2.0.2 prologue for the function that rebuilds the player
/// identity snapshot. The hook only copies metadata from the record.
const REFRESH_PLAYER_IDENTITY_SIG: &str =
    "55 41 57 41 56 41 54 56 57 53 48 83 ec 70 48 8d 6c 24 70 48 c7 45 f8 fe ff ff ff 80 b9 bc 5e 00 00 00";

/// The player record last refreshed for each party slot, for diagnostics: the 2.0.2 loadout
/// (weapon, stats) may live there rather than in the actor.
static RECORDS: std::sync::Mutex<Vec<(u8, usize)>> = std::sync::Mutex::new(Vec::new());

fn remember_record(party_index: u8, record: usize) {
    let mut records = RECORDS.lock().unwrap_or_else(|e| e.into_inner());
    records.retain(|(index, _)| *index != party_index);
    records.push((party_index, record));
}

/// Player records by party slot, as last refreshed.
pub fn records() -> Vec<(u8, usize)> {
    RECORDS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredPlayerIdentity {
    character_name: CString,
    display_name: CString,
    party_index: u8,
    is_online: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredPartyIdentity {
    player_key: u32,
    identity: StoredPlayerIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EmittedActorIdentity {
    identity: StoredPlayerIdentity,
    character_type: u32,
    actor_index: u32,
}

#[derive(Default)]
struct IdentityStore {
    by_party: HashMap<u8, StoredPartyIdentity>,
}

impl IdentityStore {
    fn insert(&mut self, player_key: u32, identity: StoredPlayerIdentity) -> bool {
        let party_index = identity.party_index;
        let value = StoredPartyIdentity {
            player_key,
            identity,
        };

        if self.by_party.get(&party_index) == Some(&value) {
            return false;
        }

        self.by_party.insert(party_index, value);
        true
    }

    fn identities_for_key(&self, player_key: u32) -> Vec<StoredPlayerIdentity> {
        let mut identities = self
            .by_party
            .values()
            .filter(|value| value.player_key == player_key)
            .map(|value| value.identity.clone())
            .collect::<Vec<_>>();
        identities.sort_by_key(|identity| identity.party_index);
        identities
    }

    fn clear(&mut self) {
        self.by_party.clear();
    }
}

static IDENTITIES: OnceLock<Mutex<IdentityStore>> = OnceLock::new();
/// Player keys read from actors, keyed like `ACTOR_IDENTITIES` for the same reason.
static ACTOR_KEYS: OnceLock<Mutex<HashMap<ActorIdentityKey, u32>>> = OnceLock::new();
/// Identities read from actors, by (actor address, character type, actor index): the game
/// reuses an actor object for another character when the party is recreated (in a new area one
/// briefly held the player's Rackam and then Rosetta again), so an identity cached by address
/// alone named Rosetta as the player and took the player's party slot.
type ActorIdentityKey = (usize, u32, u32);
static ACTOR_IDENTITIES: OnceLock<Mutex<HashMap<ActorIdentityKey, StoredPlayerIdentity>>> =
    OnceLock::new();
static EMITTED_ACTOR_IDENTITIES: OnceLock<Mutex<HashMap<usize, EmittedActorIdentity>>> =
    OnceLock::new();

#[cfg(feature = "identity-debug")]
pub(super) fn known_player_actor_addresses() -> Vec<usize> {
    ACTOR_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("actor identity cache lock poisoned")
        .keys()
        .map(|(address, _, _)| *address)
        .collect()
}

pub(super) fn reset_battle_identity_state() {
    if let Some(identities) = IDENTITIES.get() {
        identities
            .lock()
            .expect("player identity map lock poisoned")
            .clear();
    }
    if let Some(actor_keys) = ACTOR_KEYS.get() {
        actor_keys
            .lock()
            .expect("actor identity map lock poisoned")
            .clear();
    }
    if let Some(actor_identities) = ACTOR_IDENTITIES.get() {
        actor_identities
            .lock()
            .expect("actor identity cache lock poisoned")
            .clear();
    }
    reset_emitted_identity_state();
}

/// A newly connected meter has no party snapshot even if the injected hook
/// already resolved every actor. Re-emit each actor once for the new client,
/// while keeping the game-memory resolution caches warm.
pub(super) fn reset_emitted_identity_state() {
    if let Some(emitted_identities) = EMITTED_ACTOR_IDENTITIES.get() {
        emitted_identities
            .lock()
            .expect("emitted actor identity map lock poisoned")
            .clear();
    }
    LOADS_SENT.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Actors whose loadout was sent, as (actor, character type, actor index, party slot).
static LOADS_SENT: Mutex<Vec<(usize, u32, u32, u8)>> = Mutex::new(Vec::new());
/// Id's dragon form: its own actor, with a placeholder loadout (level 1, no weapon).
const ID_DRAGON_TYPE: u32 = 0xF575_5C0E;

/// The loadout of a party member who dealt damage, until one has been sent for them.
///
/// It is tried on every hit rather than only with a new identity: a member first seen while
/// their loadout was not readable yet (an AI supporter first acting in another form, a loadout
/// still loading) would otherwise never get one.
pub fn pending_load_event(
    actor: *const usize,
    character_type: u32,
    actor_index: u32,
) -> Option<protocol::PlayerLoadEvent> {
    if actor.is_null() || character_type == ID_DRAGON_TYPE {
        return None;
    }
    // With the member's party slot: an actor object reused with the same character and index for
    // another member gets that member's loadout too.
    let stored = read_actor_identity(actor)?;
    let key = (
        actor as usize,
        character_type,
        actor_index,
        stored.party_index,
    );
    if LOADS_SENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key)
    {
        return None;
    }
    let identity = identity_event(stored, character_type, actor_index);
    let load = load_event_for_actor(actor, &identity)?;
    LOADS_SENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(key);
    info!(
        "Loadout sent: actor_index={actor_index}, type={character_type:#010x}, party={}",
        identity.party_index
    );
    Some(load)
}

#[derive(Clone)]
pub struct OnLoadPlayerIdentityHook {
    #[allow(dead_code)]
    tx: event::Tx,
}

impl OnLoadPlayerIdentityHook {
    pub fn new(tx: event::Tx) -> Self {
        Self { tx }
    }

    pub fn setup(&self, process: &Process) -> Result<()> {
        let refresh_player_identity = process
            .search_match_address(REFRESH_PLAYER_IDENTITY_SIG)
            .map_err(|_| anyhow!("Could not find refresh_player_identity"))?;
        let cloned_self = self.clone();

        unsafe {
            let func: RefreshPlayerIdentityFunc = std::mem::transmute(refresh_player_identity);
            RefreshPlayerIdentity.initialize(func, move |record| cloned_self.run(record))?;
            RefreshPlayerIdentity.enable()?;
        }

        Ok(())
    }

    fn run(&self, record: *const usize) {
        unsafe { RefreshPlayerIdentity.call(record) };

        if record.is_null() {
            return;
        }

        let Some(snapshot) = super::read_process_value::<*const u8>(
            record
                .wrapping_byte_add(PLAYER_IDENTITY_OFFSET)
                .cast::<*const u8>(),
        ) else {
            return;
        };
        let Some(player_key) = super::read_process_value::<u32>(
            record.wrapping_byte_add(PLAYER_KEY_OFFSET).cast::<u32>(),
        ) else {
            return;
        };

        if player_key == 0 || player_key == INVALID_PLAYER_KEY {
            return;
        }

        let Some(identity) = read_player_identity(snapshot) else {
            return;
        };
        remember_record(identity.party_index, record as usize);

        #[cfg(feature = "identity-debug")]
        {
            let owner = super::read_process_value::<usize>(
                record.wrapping_byte_add(0x5DC8).cast::<usize>(),
            )
            .unwrap_or_default();
            info!(
                "Identity probe: record={:#x}, snapshot={:#x}, owner={owner:#x}, key={player_key:#010x}, party={}, online={}, name={}",
                record as usize,
                snapshot as usize,
                identity.party_index,
                identity.is_online,
                identity.display_name.to_string_lossy()
            );
        }

        // Before an online party is fully populated, the game creates
        // placeholder records for slots 1-3 using the local profile name.
        // They are AI/offline slots, not real remote player identities.
        if !should_cache_identity(&identity) {
            return;
        }

        let (party_index, is_online, name) = (
            identity.party_index,
            identity.is_online,
            identity.display_name.to_string_lossy().into_owned(),
        );
        let mapping_changed = {
            let mut identities = IDENTITIES
                .get_or_init(|| Mutex::new(IdentityStore::default()))
                .lock()
                .expect("player identity map lock poisoned");
            identities.insert(player_key, identity)
        };
        // The game refreshes identities all the time; only changes are worth a line.
        if mapping_changed {
            info!(
                "Player identity cached: key={player_key:#010x}, party={party_index}, online={is_online}, name={name}"
            );
        }

        // Actor allocations can be reused while a lobby is changing from its
        // offline placeholders to the real online party. Force the next hit to
        // read the actor's current key after any slot mapping change.
        if mapping_changed {
            ACTOR_KEYS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .expect("actor identity map lock poisoned")
                .clear();
            ACTOR_IDENTITIES
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .expect("actor identity cache lock poisoned")
                .clear();
            reset_emitted_identity_state();
        }
    }
}

fn should_cache_identity(identity: &StoredPlayerIdentity) -> bool {
    identity.party_index == 0 || identity.is_online
}

/// Identities and loadouts of every player character the game lists as damageable, for members
/// who have not dealt damage yet (they were only reported with their first hit, so an AI
/// supporter that had not attacked showed no loadout). Id's dragon form reports as Id. Also
/// starts watching each member's statuses, SBA gauge and actions from the start of the fight.
pub fn party_messages() -> Vec<protocol::Message> {
    let mut messages = Vec::new();
    for actor in super::hurtboxes::actors()
        .into_iter()
        .filter(|actor| actor.player)
    {
        let pointer = actor.instance as *const usize;
        // Runs on the status thread, not the game's: calling the actor's own type function
        // crashed the game when a quest ended and the actor was torn down under it (vtable
        // already cleared). Read the id without calling game code; a dead actor is skipped.
        let Some(type_id) = super::static_type_id(actor.instance) else {
            continue;
        };
        let (parent_type, parent_index, identity_actor) =
            match super::get_source_parent_instance(type_id, pointer) {
                Some((parent_type, parent)) => (parent_type, super::actor_idx(parent), parent),
                None => (type_id, super::actor_idx(pointer), pointer),
            };
        if !super::enemy_hp::is_player_type(parent_type) {
            continue;
        }
        super::statuses::track(actor.instance, parent_index, type_id);
        for identity in identity_events_for_actor(identity_actor, parent_type, parent_index) {
            messages.push(protocol::Message::PlayerIdentityEvent(identity));
        }
        if let Some(load) = pending_load_event(identity_actor, parent_type, parent_index) {
            messages.push(protocol::Message::PlayerLoadEvent(load));
        }
    }
    messages
}

/// Resolves an identity from the concrete player actor itself, matching the
/// original meter's actor-to-party mapping. Character keys are used only when
/// exactly one cached identity owns the key; ambiguous same-character keys are
/// intentionally rejected instead of assigning the wrong nickname.
pub fn identity_events_for_actor(
    actor: *const usize,
    character_type: u32,
    actor_index: u32,
) -> Vec<PlayerIdentityEvent> {
    if actor.is_null() {
        return Vec::new();
    }

    let actor_address = actor as usize;

    // Read from the actor every time: the game reuses an actor object, with the same character
    // and index, for another member when it recreates the party in a new area (a supporter's
    // Siegfried took over the AI Siegfried's), so an identity cached for the object would name
    // the wrong member. Only repeats of what was sent are left out (`changed_identity_event`).
    if let Some(identity) = read_actor_identity(actor) {
        let previous =
            cache_actor_identity(actor_address, character_type, actor_index, identity.clone());
        if previous.as_ref() != Some(&identity) {
            info!(
                "Player actor matched directly: actor={actor_address:#x}, actor_index={actor_index}, type={character_type:#010x}, party={}, snapshot_offset={:#x}, name={}",
                identity.party_index,
                SNAPSHOT_OFFSET.get().unwrap_or(ACTOR_IDENTITY_SNAPSHOT_OFFSET),
                identity.display_name.to_string_lossy()
            );
        }

        return changed_identity_event(actor_address, identity, character_type, actor_index);
    }

    // Not readable (still loading): what was last known for this object as this character and
    // index, sent once.
    if EMITTED_ACTOR_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("emitted actor identity map lock poisoned")
        .get(&actor_address)
        .is_some_and(|emitted| {
            emitted.character_type == character_type && emitted.actor_index == actor_index
        })
    {
        return Vec::new();
    }

    if let Some(identity) = ACTOR_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("actor identity cache lock poisoned")
        .get(&(actor_address, character_type, actor_index))
        .cloned()
    {
        return changed_identity_event(actor_address, identity, character_type, actor_index);
    }

    let cached_key = ACTOR_KEYS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("actor identity map lock poisoned")
        .get(&(actor_address, character_type, actor_index))
        .copied();

    let player_key = if let Some(player_key) = cached_key {
        player_key
    } else {
        let Some(player_key) = read_actor_player_key(actor) else {
            return Vec::new();
        };

        ACTOR_KEYS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .expect("actor identity map lock poisoned")
            .insert((actor_address, character_type, actor_index), player_key);

        player_key
    };

    #[cfg(feature = "identity-debug")]
    {
        let secondary_key = super::read_process_value::<u32>(
            actor
                .wrapping_byte_add(ACTOR_PLAYER_KEY_OFFSET + 4)
                .cast::<u32>(),
        )
        .unwrap_or_default();
        let player_flags =
            super::read_process_value::<u32>(actor.wrapping_byte_add(0x1AB64).cast::<u32>())
                .unwrap_or_default();
        info!(
            "Actor identity probe: actor={actor_address:#x}, actor_index={actor_index}, type={character_type:#010x}, key={player_key:#010x}, secondary={secondary_key:#010x}, flags={player_flags:#010x}"
        );
    }

    let mut identities = IDENTITIES
        .get_or_init(|| Mutex::new(IdentityStore::default()))
        .lock()
        .expect("player identity map lock poisoned")
        .identities_for_key(player_key);
    if identities.len() != 1 {
        if identities.len() > 1 {
            info!(
                "Ambiguous player key ignored: actor={actor_address:#x}, actor_index={actor_index}, type={character_type:#010x}, key={player_key:#010x}, candidates={}",
                identities.len()
            );
        }
        return Vec::new();
    }

    let identity = identities.pop().expect("identity count checked above");
    info!(
        "Player actor matched by unique key fallback: actor={actor_address:#x}, actor_index={actor_index}, type={character_type:#010x}, key={player_key:#010x}, party={}, key_offset={ACTOR_PLAYER_KEY_OFFSET:#x}, name={}",
        identity.party_index,
        identity.display_name.to_string_lossy()
    );

    cache_actor_identity(actor_address, character_type, actor_index, identity.clone());

    changed_identity_event(actor_address, identity, character_type, actor_index)
}

/// Caches an actor's identity under what the actor is now, dropping what it was before. Returns
/// the identity cached for it as that same character and index, if any.
fn cache_actor_identity(
    actor_address: usize,
    character_type: u32,
    actor_index: u32,
    identity: StoredPlayerIdentity,
) -> Option<StoredPlayerIdentity> {
    let key = (actor_address, character_type, actor_index);
    let mut cache = ACTOR_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("actor identity cache lock poisoned");
    let previous = cache.remove(&key);
    cache.retain(|(address, _, _), _| *address != actor_address);
    cache.insert(key, identity);
    previous
}

fn changed_identity_event(
    actor_address: usize,
    identity: StoredPlayerIdentity,
    character_type: u32,
    actor_index: u32,
) -> Vec<PlayerIdentityEvent> {
    let emitted = EmittedActorIdentity {
        identity: identity.clone(),
        character_type,
        actor_index,
    };
    let mut emitted_identities = EMITTED_ACTOR_IDENTITIES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("emitted actor identity map lock poisoned");

    if emitted_identities.get(&actor_address) == Some(&emitted) {
        return Vec::new();
    }

    emitted_identities.insert(actor_address, emitted);
    vec![identity_event(identity, character_type, actor_index)]
}

fn identity_event(
    identity: StoredPlayerIdentity,
    character_type: u32,
    actor_index: u32,
) -> PlayerIdentityEvent {
    PlayerIdentityEvent {
        character_name: identity.character_name,
        display_name: identity.display_name,
        character_type,
        party_index: identity.party_index,
        actor_index,
        is_online: identity.is_online,
    }
}

fn read_actor_player_key(actor: *const usize) -> Option<u32> {
    let offset = shifted(
        ACTOR_PLAYER_KEY_OFFSET,
        SNAPSHOT_OFFSET
            .get()
            .unwrap_or(ACTOR_IDENTITY_SNAPSHOT_OFFSET),
    );
    super::read_process_value::<u32>(actor.wrapping_byte_add(offset).cast::<u32>())
        .filter(|player_key| *player_key != 0 && *player_key != INVALID_PLAYER_KEY)
}

/// Where a game 2.0.2 player actor keeps its loadout, found by searching dumps of four party
/// members for their known weapon and sigil hashes. The player record refreshed by the identity
/// hook holds the same data from +0x00 (stats) and +0x50 (weapon).
const ACTOR_STATS_OFFSET: usize = 0x15030;
const ACTOR_WEAPON_OFFSET: usize = 0x15080;
/// Overmasteries: 4 entries of `{id, flags, unknown, value f32}`, as before 2.0 (the player
/// record has them at +0x58B8).
const ACTOR_OVERMASTERY_OFFSET: usize = 0x1A8E8;
const OVERMASTERY_COUNT: usize = 4;
const OVERMASTERY_SIZE: usize = 0x10;
const SIGIL_COUNT: usize = 12;
const SIGIL_SIZE: usize = 0x24;

fn read_u32(address: *const u8, offset: usize) -> Option<u32> {
    super::read_process_value::<u32>(address.wrapping_add(offset).cast::<u32>())
}

fn read_f32(address: *const u8, offset: usize) -> Option<f32> {
    super::read_process_value::<f32>(address.wrapping_add(offset).cast::<f32>())
}

/// The sigils at the start of the identity snapshot: unchanged since before 2.0, 12 entries of
/// 9 u32s (two traits with levels, sigil id, equipped character, level, acquisition count,
/// notification).
fn read_sigils(snapshot: *const u8) -> Option<Vec<protocol::Sigil>> {
    (0..SIGIL_COUNT)
        .map(|index| {
            let entry = snapshot.wrapping_add(index * SIGIL_SIZE);
            Some(protocol::Sigil {
                first_trait_id: read_u32(entry, 0x00)?,
                first_trait_level: read_u32(entry, 0x04)?,
                second_trait_id: read_u32(entry, 0x08)?,
                second_trait_level: read_u32(entry, 0x0C)?,
                sigil_id: read_u32(entry, 0x10)?,
                equipped_character: read_u32(entry, 0x14)?,
                sigil_level: read_u32(entry, 0x18)?,
                acquisition_count: read_u32(entry, 0x1C)?,
                notification_enum: read_u32(entry, 0x20)?,
            })
        })
        .collect()
}

/// The actor's full loadout as the pre-2.0 player load event carried it, for the identity just
/// resolved from this actor. Stats and the weapon's first half keep their old layout; the
/// weapon's level and base HP/attack moved in 2.0 and are left at 0 until verified.
pub fn load_event_for_actor(
    actor: *const usize,
    identity: &PlayerIdentityEvent,
) -> Option<protocol::PlayerLoadEvent> {
    let actor = actor as *const u8;
    let snapshot_offset = snapshot_offset(actor)?;
    let snapshot = super::read_process_value::<*const u8>(
        actor.wrapping_add(snapshot_offset).cast::<*const u8>(),
    )?;
    if snapshot.is_null() {
        return None;
    }
    // The weapon follows the stats (0x50 on), so it moves with them.
    let Some(stats_shift) = loadout_shift(&STATS_SHIFT, actor, snapshot_offset, stats_look_right)
    else {
        log_unreadable_loadout(actor, snapshot_offset, 0, 0);
        return None;
    };
    let stats = at(actor, ACTOR_STATS_OFFSET, stats_shift);
    let weapon = at(actor, ACTOR_WEAPON_OFFSET, stats_shift);
    let weapon_id = read_u32(weapon, 0x04)?;
    let level = read_u32(stats, 0x00)?;
    // A loadout that is not there yet (loading) reads as zeros or the invalid hash.
    if weapon_id == 0 || weapon_id == INVALID_PLAYER_KEY || level == 0 || level > 200 {
        if snapshot_offset != ACTOR_IDENTITY_SNAPSHOT_OFFSET {
            log_unreadable_loadout(actor, snapshot_offset, level, weapon_id);
        }
        return None;
    }
    // Members without overmasteries leave nothing to recognise; then as far as the stats moved.
    let overmastery_shift = loadout_shift(
        &OVERMASTERY_SHIFT,
        actor,
        snapshot_offset,
        overmasteries_look_right,
    )
    .unwrap_or(stats_shift);
    let overmastery_offset = (ACTOR_OVERMASTERY_OFFSET as isize + overmastery_shift) as usize;
    log_loadout_shifts(
        snapshot_offset,
        stats_shift,
        OVERMASTERY_SHIFT
            .get()
            .is_some()
            .then_some(overmastery_shift),
    );
    Some(protocol::PlayerLoadEvent {
        sigils: read_sigils(snapshot)?,
        character_name: identity.character_name.clone(),
        display_name: identity.display_name.clone(),
        character_type: identity.character_type,
        party_index: identity.party_index,
        actor_index: identity.actor_index,
        is_online: identity.is_online,
        weapon_info: protocol::WeaponInfo {
            weapon_id,
            star_level: read_u32(weapon, 0x14)?,
            plus_marks: read_u32(weapon, 0x18)?,
            awakening_level: read_u32(weapon, 0x1C)?,
            trait_1_id: read_u32(weapon, 0x20)?,
            trait_1_level: read_u32(weapon, 0x24)?,
            trait_2_id: read_u32(weapon, 0x28)?,
            trait_2_level: read_u32(weapon, 0x2C)?,
            trait_3_id: read_u32(weapon, 0x30)?,
            trait_3_level: read_u32(weapon, 0x34)?,
            wrightstone_id: read_u32(weapon, 0x38)?,
            weapon_level: 0,
            weapon_hp: 0,
            weapon_attack: 0,
        },
        overmastery_info: protocol::OvermasteryInfo {
            overmasteries: (0..OVERMASTERY_COUNT)
                .map(|index| {
                    let entry = actor.wrapping_add(overmastery_offset + index * OVERMASTERY_SIZE);
                    Some(protocol::Overmastery {
                        id: read_u32(entry, 0x00)?,
                        flags: read_u32(entry, 0x04)?,
                        value: read_f32(entry, 0x0C)?,
                    })
                })
                .collect::<Option<Vec<_>>>()?,
        },
        player_stats: protocol::PlayerStats {
            level,
            total_hp: read_u32(stats, 0x04)?,
            total_attack: read_u32(stats, 0x08)?,
            stun_power: read_f32(stats, 0x10)?,
            critical_rate: read_f32(stats, 0x14)?,
            total_power: read_u32(stats, 0x18)?,
        },
    })
}

/// Once per game run: the shifted loadout offsets read nothing like a loadout, so where it is
/// now needs finding (the level and weapon id read, and where a level-like value sits).
fn log_unreadable_loadout(actor: *const u8, snapshot_offset: usize, level: u32, weapon_id: u32) {
    static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // Stats begin with the level (1-100) and then HP and attack, both far larger.
    let mut levels = Vec::new();
    for page in (0x10000..snapshot_offset).step_by(0x1000) {
        let Some(bytes) = super::read_process_bytes(actor.wrapping_add(page), 0x1000) else {
            break;
        };
        for (index, row) in bytes
            .chunks_exact(4)
            .collect::<Vec<_>>()
            .windows(3)
            .enumerate()
        {
            let value = |i: usize| u32::from_le_bytes(row[i].try_into().expect("4 bytes"));
            if (1..=100).contains(&value(0))
                && (1_000..10_000_000).contains(&value(1))
                && (1_000..10_000_000).contains(&value(2))
            {
                levels.push(format!(
                    "{:#x}: {} {} {}",
                    page + index * 4,
                    value(0),
                    value(1),
                    value(2)
                ));
            }
        }
    }
    info!(
        "Loadout not readable at the shifted offsets (snapshot at {snapshot_offset:#x}, level {level}, weapon {weapon_id:#010x}); stats-like rows: {}",
        levels.into_iter().take(16).collect::<Vec<_>>().join("; ")
    );
}

fn read_actor_identity(actor: *const usize) -> Option<StoredPlayerIdentity> {
    let offset = snapshot_offset(actor.cast())?;
    let snapshot = super::read_process_value::<*const u8>(
        actor.wrapping_byte_add(offset).cast::<*const u8>(),
    )?;
    let mut identity = read_player_identity(snapshot)?;
    if !should_cache_identity(&identity) {
        // AI supporters (offline, slots 2-4) carry a placeholder name (the local profile's or
        // "Party n"); they are still party members with their own slot and loadout, so they are
        // reported, named by their character only.
        identity.display_name = CString::default();
    }
    Some(identity)
}

fn read_player_identity(snapshot: *const u8) -> Option<StoredPlayerIdentity> {
    if snapshot.is_null() {
        return None;
    }

    let is_online = super::read_process_value::<u32>(
        snapshot.wrapping_byte_add(IS_ONLINE_OFFSET).cast::<u32>(),
    )?;
    let party_index = super::read_process_value::<u32>(
        snapshot.wrapping_byte_add(PARTY_INDEX_OFFSET).cast::<u32>(),
    )?;

    if is_online > 1 || party_index > 3 {
        return None;
    }

    let display_name = read_vbuffer(snapshot.wrapping_byte_add(DISPLAY_NAME_OFFSET))?;

    if display_name.as_bytes().is_empty() {
        return None;
    }

    let character_name = read_vbuffer(snapshot.wrapping_byte_add(CHARACTER_NAME_OFFSET))
        .unwrap_or_else(|| CString::new("").expect("empty CString is valid"));

    Some(StoredPlayerIdentity {
        character_name,
        display_name,
        party_index: party_index as u8,
        is_online: is_online != 0,
    })
}

fn read_vbuffer(buffer: *const u8) -> Option<CString> {
    let used_size =
        super::read_process_value::<usize>(buffer.wrapping_byte_add(0x10).cast::<usize>())?;
    let max_size =
        super::read_process_value::<usize>(buffer.wrapping_byte_add(0x18).cast::<usize>())?;

    if used_size > MAX_PLAYER_NAME_BYTES || max_size < used_size || max_size > 0x1000 {
        return None;
    }

    let bytes_ptr = if max_size > VBUFFER_INLINE_CAPACITY {
        super::read_process_value::<*const u8>(buffer.cast::<*const u8>())?
    } else {
        buffer
    };

    if bytes_ptr.is_null() {
        return None;
    }

    let bytes = super::read_process_bytes(bytes_ptr, used_size)?;
    std::str::from_utf8(&bytes).ok()?;
    CString::new(bytes).ok()
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;

    use super::{
        identity_events_for_actor, read_vbuffer, reset_battle_identity_state,
        reset_emitted_identity_state, should_cache_identity, IdentityStore, StoredPlayerIdentity,
        ACTOR_IDENTITY_SNAPSHOT_OFFSET, ACTOR_PLAYER_KEY_OFFSET, DISPLAY_NAME_OFFSET,
        IS_ONLINE_OFFSET, PARTY_INDEX_OFFSET,
    };

    fn identity(name: &str, party_index: u8, is_online: bool) -> StoredPlayerIdentity {
        StoredPlayerIdentity {
            character_name: CString::new("").unwrap(),
            display_name: CString::new(name).unwrap(),
            party_index,
            is_online,
        }
    }

    #[test]
    fn an_actor_reused_for_another_character_is_not_its_old_identity() {
        const ADDRESS: usize = 0x4374_02E0_0000;
        const RACKAM: u32 = 0xF8D7_3D33;
        const ROSETTA: u32 = 0xA9D6_569E;
        // In a new area the actor briefly held the player's Rackam...
        super::cache_actor_identity(ADDRESS, RACKAM, 2, identity("LLK", 0, false));
        let cached = |character_type, index| {
            super::ACTOR_IDENTITIES
                .get()
                .unwrap()
                .lock()
                .unwrap()
                .get(&(ADDRESS, character_type, index))
                .cloned()
        };
        assert!(cached(RACKAM, 2).is_some());
        // ...then Rosetta again: the player's identity is not hers, and Rackam's entry is gone.
        assert_eq!(cached(ROSETTA, 2), None);
        super::cache_actor_identity(ADDRESS, ROSETTA, 2, identity("", 2, false));
        assert_eq!(cached(RACKAM, 2), None);
        assert_eq!(cached(ROSETTA, 2).unwrap().party_index, 2);
    }

    fn write_inline_vbuffer(buffer: &mut [u8], offset: usize, value: &str) {
        let bytes = value.as_bytes();
        assert!(bytes.len() <= 0x0F);
        buffer[offset..offset + bytes.len()].copy_from_slice(bytes);
        buffer[offset + 0x10..offset + 0x18].copy_from_slice(&bytes.len().to_ne_bytes());
        buffer[offset + 0x18..offset + 0x20].copy_from_slice(&0x0Fusize.to_ne_bytes());
    }

    fn actor_with_identity(name: &str, party_index: u8) -> (Vec<u8>, Vec<u8>) {
        let mut snapshot = vec![0u8; 0x250];
        snapshot[IS_ONLINE_OFFSET..IS_ONLINE_OFFSET + 4].copy_from_slice(&1u32.to_ne_bytes());
        snapshot[PARTY_INDEX_OFFSET..PARTY_INDEX_OFFSET + 4]
            .copy_from_slice(&u32::from(party_index).to_ne_bytes());
        write_inline_vbuffer(&mut snapshot, DISPLAY_NAME_OFFSET, name);

        let mut actor = vec![0u8; ACTOR_IDENTITY_SNAPSHOT_OFFSET + std::mem::size_of::<usize>()];
        actor[ACTOR_IDENTITY_SNAPSHOT_OFFSET
            ..ACTOR_IDENTITY_SNAPSHOT_OFFSET + std::mem::size_of::<usize>()]
            .copy_from_slice(&(snapshot.as_ptr() as usize).to_ne_bytes());

        (actor, snapshot)
    }

    #[test]
    fn reads_inline_utf8_player_name() {
        let mut buffer = [0u8; 0x20];
        let name = "芙劳玩家".as_bytes();
        buffer[..name.len()].copy_from_slice(name);
        buffer[0x10..0x18].copy_from_slice(&name.len().to_ne_bytes());
        buffer[0x18..0x20].copy_from_slice(&0x0Fusize.to_ne_bytes());

        let value = read_vbuffer(buffer.as_ptr()).expect("valid VBuffer");
        assert_eq!(value.to_str().unwrap(), "芙劳玩家");
    }

    #[test]
    fn reads_heap_utf8_player_name() {
        let name = "世界第一公主殿下".as_bytes().to_vec();
        assert!(name.len() > 0x0F);
        let mut buffer = [0u8; 0x20];
        buffer[..std::mem::size_of::<usize>()]
            .copy_from_slice(&(name.as_ptr() as usize).to_ne_bytes());
        buffer[0x10..0x18].copy_from_slice(&name.len().to_ne_bytes());
        buffer[0x18..0x20].copy_from_slice(&name.len().to_ne_bytes());

        let value = read_vbuffer(buffer.as_ptr()).expect("valid heap VBuffer");
        assert_eq!(value.to_str().unwrap(), "世界第一公主殿下");
    }

    #[test]
    fn rejects_unreasonably_large_player_name() {
        let mut buffer = [0u8; 0x20];
        buffer[0x10..0x18].copy_from_slice(&0x101usize.to_ne_bytes());
        buffer[0x18..0x20].copy_from_slice(&0x101usize.to_ne_bytes());

        assert!(read_vbuffer(buffer.as_ptr()).is_none());
    }

    #[test]
    fn uses_verified_actor_player_key_offset() {
        assert_eq!(ACTOR_PLAYER_KEY_OFFSET, 0x1AB40);
        assert_eq!(ACTOR_IDENTITY_SNAPSHOT_OFFSET, 0x1AE90);
    }

    #[test]
    fn rejects_remote_offline_placeholder_identity() {
        assert!(!should_cache_identity(&identity("Local Player", 1, false)));
        assert!(should_cache_identity(&identity("Local Player", 0, false)));
        assert!(should_cache_identity(&identity("Remote Player", 1, true)));
    }

    #[test]
    fn replacing_party_slot_removes_stale_player_key() {
        let mut identities = IdentityStore::default();
        assert!(identities.insert(0x1111, identity("Placeholder", 2, true)));
        assert!(identities.insert(0x2222, identity("Remote Player", 2, true)));

        assert!(identities.identities_for_key(0x1111).is_empty());
        assert_eq!(
            identities.identities_for_key(0x2222)[0]
                .display_name
                .to_str()
                .unwrap(),
            "Remote Player"
        );
    }

    #[test]
    fn clearing_identities_removes_every_previous_party_slot() {
        let mut identities = IdentityStore::default();
        assert!(identities.insert(0x1111, identity("Player A", 1, true)));
        assert!(identities.insert(0x2222, identity("Player B", 2, true)));

        identities.clear();

        assert!(identities.identities_for_key(0x1111).is_empty());
        assert!(identities.identities_for_key(0x2222).is_empty());
    }

    #[test]
    fn three_same_character_players_keep_direct_party_identity() {
        reset_battle_identity_state();
        let character_type = 0x48ADDA36;
        let cases = [("Party 3", 3, 0), ("Party 1", 1, 1), ("Party 2", 2, 2)];
        let actors = cases
            .iter()
            .map(|(name, party_index, _)| actor_with_identity(name, *party_index))
            .collect::<Vec<_>>();

        for ((expected_name, expected_party, actor_index), (actor, _snapshot)) in
            cases.iter().zip(actors.iter())
        {
            let events = identity_events_for_actor(
                actor.as_ptr().cast::<usize>(),
                character_type,
                *actor_index,
            );

            assert_eq!(events.len(), 1);
            assert_eq!(events[0].actor_index, *actor_index);
            assert_eq!(events[0].party_index, *expected_party);
            assert_eq!(events[0].display_name.to_str().unwrap(), *expected_name);
        }

        reset_battle_identity_state();
    }

    #[test]
    fn identity_is_emitted_once_per_actor_until_a_client_reconnects() {
        reset_battle_identity_state();
        let character_type = 0x48ADDA36;
        let (actor, _snapshot) = actor_with_identity("Remote Player", 1);
        let actor_ptr = actor.as_ptr().cast::<usize>();

        assert_eq!(
            identity_events_for_actor(actor_ptr, character_type, 7).len(),
            1
        );
        assert!(identity_events_for_actor(actor_ptr, character_type, 7).is_empty());

        reset_emitted_identity_state();
        assert_eq!(
            identity_events_for_actor(actor_ptr, character_type, 7).len(),
            1
        );

        reset_battle_identity_state();
    }

    #[test]
    fn an_actor_reused_for_another_member_as_the_same_character_is_that_member() {
        reset_battle_identity_state();
        let siegfried = 0x94E2514E;
        // The AI supporter's Siegfried in slot 1, as actor 1.
        let (mut actor, _ai) = actor_with_identity("Party 2", 1);
        let actor_ptr = actor.as_ptr().cast::<usize>();
        assert_eq!(identity_events_for_actor(actor_ptr, siegfried, 1).len(), 1);
        // Next area: the same object, character and index now hold the supporter in slot 3.
        let (other, _supporter) = actor_with_identity("Supporter", 3);
        let pointer = ACTOR_IDENTITY_SNAPSHOT_OFFSET..ACTOR_IDENTITY_SNAPSHOT_OFFSET + 8;
        actor[pointer.clone()].copy_from_slice(&other[pointer]);

        let events = identity_events_for_actor(actor_ptr, siegfried, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].party_index, 3);
        assert_eq!(events[0].display_name.to_str().unwrap(), "Supporter");

        reset_battle_identity_state();
    }
}
