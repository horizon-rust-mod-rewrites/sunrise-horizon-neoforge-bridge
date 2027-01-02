//! Container and inventory packet translation (`767 <-> 777`) plus a per-connection
//! shadow cache of authoritative `767` item slots for resolving `777` `HashedSlot`s.
//!
//! Wire formats verified directly against MC `1.21.1` (`server-1.21.1.jar` `javap` and
//! `packets.json`) and Sunrise `26.3` (`sunrise-protocol/src/packets/play.rs`):
//! - `CONTAINER_SET_CONTENT` (`0x13` / `acp` -> `18`): `window_id` is `u8` in `767`,
//!   widened to `VarInt` in `777`.
//! - `CONTAINER_SET_SLOT` (`0x15` / `acr` -> `20`): `window_id` is signed `i8` in `767`
//!   (`-1` = carried cursor item, `-2` = player inventory), widened to `VarInt` in `777`.
//!   (Note: `protocol.json` erroneously lists `ContainerID`/`u8` here.)
//! - `CONTAINER_CLICK` (`18` -> `0x0E` / `agx`): `container` narrowed `VarInt -> u8`;
//!   `ClickType` (`cqe`) ordinals `0..=6` match Sunrise `ContainerInput` 1:1; `changed_slots`
//!   is capped at `128` entries in both versions.
//! - `OPEN_SCREEN` (`0x33` / `adr` -> `60`): `menu` remapped via `vanilla_registries` and
//!   `title` rewritten via [`crate::translate::text`].

use std::collections::{HashMap, HashSet, VecDeque};

use crate::api::{BridgeRegistry, MappedMenu, MenuMapContext, SessionInfo};
use crate::diag;
use crate::remap::RemapTable;
use crate::translate::{item, item_hash, text};
use crate::wire::{write_nbt_text, Reader, WireResult, Writer};

/// Sunrise `26.3` (`777`) Play packet IDs emitted by `translate_container_set_slot_767_to_777`.
pub const S2C_777_CONTAINER_SET_SLOT: i32 = 20;
pub const S2C_777_SET_CURSOR_ITEM: i32 = 98;
pub const S2C_777_SET_PLAYER_INVENTORY: i32 = 110;

/// Maximum slot index stored per container in the shadow cache.
const MAX_CACHED_SLOT_INDEX: usize = 1024;

/// Maximum `changed_slots` entries allowed in `CONTAINER_CLICK` (MC 1.21.1 `agx` and Sunrise `ChangedSlots`).
const MAX_CHANGED_SLOTS: usize = 128;

/// Maximum rejected container IDs tracked simultaneously.
const MAX_REJECTED_CONTAINERS: usize = 64;

/// Maximum recently evicted slots retained for Creative mode / rapid move matching.
const MAX_RECENT_REMOVED_SLOTS: usize = 64;

/// Outcome of translating `OPEN_SCREEN` (`767` `0x33` -> `777` `60`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenScreenOutcome {
    Forward { container_id: i32, payload: Vec<u8> },
    HandledLocally { container_id: i32 },
    Unsupported { container_id: i32 },
}

/// Convert a MC `1.21.1` `Inventory` slot index (`window_id == -2`) into the corresponding
/// `InventoryMenu` (container `0`) slot index.
///
/// Mapping:
/// - `0..=8` (hotbar) -> `36..=44`
/// - `9..=35` (main inventory) -> `9..=35`
/// - `36..=39` (armor feet..head) -> `8..=5`
/// - `40` (offhand) -> `45`
pub fn player_inv_slot_to_menu_slot(slot: i16) -> Option<usize> {
    match slot {
        0..=8 => Some(36 + slot as usize),
        9..=35 => Some(slot as usize),
        36..=39 => Some((44 - slot) as usize),
        40 => Some(45),
        _ => None,
    }
}

/// Cached authoritative `767` wire bytes paired with the translated `777` identity and patch hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedSlot {
    /// Exact bytes representing the optional slot in MC `1.21.1` (`767`) wire format.
    pub raw_767: Vec<u8>,
    /// Exact bytes representing the optional slot in Sunrise `777` / Horizon `779` wire format.
    pub raw_777: Vec<u8>,
    /// `(item_id_777, count)` for non-empty items, or `None` for empty/desynced slots.
    pub item_777: Option<(i32, i32)>,
    /// Persistent `777` component patch fingerprint for `HashedSlot` disambiguation.
    pub fingerprint: item_hash::ComponentFingerprint,
}

impl Default for CachedSlot {
    fn default() -> Self {
        Self::empty()
    }
}

impl CachedSlot {
    pub fn empty() -> Self {
        Self {
            raw_767: vec![0],
            raw_777: vec![0],
            item_777: None,
            fingerprint: item_hash::ComponentFingerprint::empty(),
        }
    }

    fn from_translated(meta: item::TranslatedSlot) -> Self {
        if meta.synced {
            Self {
                raw_767: meta.raw_767,
                raw_777: meta.raw_777,
                item_777: meta.item_777,
                fingerprint: meta.fingerprint,
            }
        } else {
            Self::empty()
        }
    }

    fn with_count(&self, new_count: i32) -> Option<Self> {
        let (item_id_777, _) = self.item_777?;
        let raw_767 = rewrite_slot_count(&self.raw_767, new_count)?;
        let raw_777 = rewrite_slot_count(&self.raw_777, new_count).unwrap_or_else(|| self.raw_777.clone());
        Some(Self {
            raw_767,
            raw_777,
            item_777: Some((item_id_777, new_count)),
            fingerprint: self.fingerprint.clone(),
        })
    }
}

/// Per-connection shadow cache of authoritative `767` item slots sent by the server.
#[derive(Debug, Default, Clone)]
pub struct ContainerShadowCache {
    containers: HashMap<i32, Vec<CachedSlot>>,
    carried_item: CachedSlot,
    open_container_id: Option<i32>,
    rejected_containers: HashSet<i32>,
    local_containers: HashSet<i32>,
    recent_removed_slots: VecDeque<CachedSlot>,
}

impl ContainerShadowCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear all cached container contents and the carried cursor item (e.g. on `Respawn`).
    pub fn clear(&mut self) {
        self.containers.clear();
        self.carried_item = CachedSlot::empty();
        self.open_container_id = None;
        self.rejected_containers.clear();
        self.local_containers.clear();
        self.recent_removed_slots.clear();
    }

    fn remember_evicted(&mut self, prev: CachedSlot) {
        if prev.item_777.is_some() && prev.raw_767.len() > 1 {
            self.recent_removed_slots
                .retain(|existing| existing.raw_767 != prev.raw_767);
            self.recent_removed_slots.push_front(prev);
            self.recent_removed_slots.truncate(MAX_RECENT_REMOVED_SLOTS);
        }
    }

    fn forget_evicted(&mut self, prev: &CachedSlot) {
        if prev.raw_767.len() > 1 {
            self.recent_removed_slots
                .retain(|existing| existing.raw_767 != prev.raw_767);
        }
    }

    fn set_creative_slot_0(&mut self, slot: i16, entry: CachedSlot) -> CachedSlot {
        if slot < 0 || (slot as usize) >= MAX_CACHED_SLOT_INDEX {
            return CachedSlot::empty();
        }
        let idx = slot as usize;
        let slots = self.containers.entry(0).or_default();
        if idx >= slots.len() {
            slots.resize_with(idx + 1, CachedSlot::empty);
        }
        std::mem::replace(&mut slots[idx], entry)
    }

    /// Record that `container_id` is now open, evicting any previously open non-zero container.
    pub fn open_container(&mut self, container_id: i32) {
        self.rejected_containers.remove(&container_id);
        self.local_containers.remove(&container_id);
        if let Some(prev) = self.open_container_id {
            if prev != container_id && prev != 0 {
                self.close_container(prev);
            }
        }
        self.open_container_id = (container_id > 0).then_some(container_id);
    }

    /// Record that `container_id` is claimed locally by a mod-owned custom screen.
    pub fn open_local_container(&mut self, container_id: i32) {
        self.open_container(container_id);
        if container_id > 0 {
            self.local_containers.insert(container_id);
        }
    }

    /// Return `true` if `container_id` is currently owned locally by a mod custom screen.
    pub fn is_local_container(&self, container_id: i32) -> bool {
        container_id > 0 && self.local_containers.contains(&container_id)
    }

    /// Evict both the previously open container and `container_id`, and ignore subsequent
    /// in-flight slot/content updates for `container_id` until it is closed or reopened.
    pub fn reject_container(&mut self, container_id: i32) {
        if let Some(prev) = self.open_container_id {
            if prev != container_id && prev != 0 {
                self.close_container(prev);
            }
        }
        self.close_container(container_id);
        if container_id > 0 {
            if self.rejected_containers.len() >= MAX_REJECTED_CONTAINERS {
                self.rejected_containers.clear();
            }
            self.rejected_containers.insert(container_id);
        }
    }

    /// Drop cached state for a closed non-player container and clear the carried cursor item.
    pub fn close_container(&mut self, container_id: i32) {
        if container_id != 0 {
            self.containers.remove(&container_id);
        }
        if self.open_container_id == Some(container_id) {
            self.open_container_id = None;
        }
        self.rejected_containers.remove(&container_id);
        self.local_containers.remove(&container_id);
        self.carried_item = CachedSlot::empty();
    }

    /// Replace all cached slots and the carried cursor item for `container_id`.
    pub fn set_content(
        &mut self,
        container_id: i32,
        slots: Vec<CachedSlot>,
        carried: CachedSlot,
    ) {
        if container_id > 0 && self.rejected_containers.contains(&container_id) {
            return;
        }
        let mirror_player = (container_id > 0 && slots.len() >= 36)
            .then(|| slots[slots.len() - 36..].to_vec());
        let _ = self.containers.insert(container_id, slots);
        if container_id == 0 {
            self.recent_removed_slots.clear();
        }
        if let Some(player_tail) = mirror_player {
            let mut superseded = Vec::new();
            let c0 = self.containers.entry(0).or_default();
            if c0.len() < 45 {
                c0.resize_with(45, CachedSlot::empty);
            }
            for (i, entry) in player_tail.into_iter().enumerate() {
                let is_diff = c0[9 + i].raw_767 != entry.raw_767;
                let prev = std::mem::replace(&mut c0[9 + i], entry);
                if prev.item_777.is_some() && is_diff {
                    superseded.push(prev);
                }
            }
            for prev in superseded {
                self.forget_evicted(&prev);
            }
        }
        self.carried_item = carried;
    }

    /// Update a single cached slot (`-1` = carried cursor, `-2` = player inventory mapped into container `0`).
    pub fn set_slot(&mut self, container_id: i32, slot: i16, entry: CachedSlot) {
        if container_id < -2
            || (container_id > 0 && self.rejected_containers.contains(&container_id))
        {
            return;
        }
        if container_id == -1 {
            self.carried_item = entry;
            return;
        }
        let (target_container, idx) = if container_id == -2 {
            let Some(mapped) = player_inv_slot_to_menu_slot(slot) else {
                return;
            };
            (0, mapped)
        } else {
            if slot < 0 || (slot as usize) >= MAX_CACHED_SLOT_INDEX {
                return;
            }
            (container_id, slot as usize)
        };
        if idx >= MAX_CACHED_SLOT_INDEX {
            return;
        }
        let (prev, mirrored_c0_idx, mirror_entry, new_raw_767) = {
            let slots = self.containers.entry(target_container).or_default();
            let old_len = slots.len();
            let c0_idx = if target_container > 0
                && old_len >= 36
                && idx >= old_len - 36
                && idx < old_len
            {
                Some(9 + (idx - (old_len - 36)))
            } else {
                None
            };
            let mirror = c0_idx.map(|_| entry.clone());
            let new_raw = entry.raw_767.clone();
            if idx >= slots.len() {
                slots.resize_with(idx + 1, CachedSlot::empty);
            }
            let prev = std::mem::replace(&mut slots[idx], entry);
            (prev, c0_idx, mirror, new_raw)
        };
        let mut prev_c0 = None;
        if let (Some(c0_idx), Some(entry)) = (mirrored_c0_idx, mirror_entry) {
            let c0 = self.containers.entry(0).or_default();
            if c0.len() <= c0_idx {
                c0.resize_with(c0_idx + 1, CachedSlot::empty);
            }
            let old = std::mem::replace(&mut c0[c0_idx], entry);
            if old.item_777.is_some() && old.raw_767 != new_raw_767 {
                prev_c0 = Some(old);
            }
        }
        if (target_container == 0 || mirrored_c0_idx.is_some())
            && prev.item_777.is_some()
            && prev.raw_767 != new_raw_767
        {
            self.forget_evicted(&prev);
        }
        if let Some(old) = prev_c0 {
            self.forget_evicted(&old);
        }
    }

    /// Search player inventory (`container 0`) for a slot holding `item_767`, returning the
    /// MC `1.21.1` `Inventory` slot index (`0..=8` hotbar checked first, then `9..=35`).
    pub fn find_player_inv_slot_for_item_767(&self, item_767: i32) -> Option<i32> {
        let slots = self.containers.get(&0)?;
        for menu_idx in 36..=44 {
            if slot_has_item_767(slots.get(menu_idx), item_767) {
                return Some((menu_idx - 36) as i32);
            }
        }
        for menu_idx in 9..=35 {
            if slot_has_item_767(slots.get(menu_idx), item_767) {
                return Some(menu_idx as i32);
            }
        }
        None
    }

    /// Resolve a `SET_CREATIVE_MODE_SLOT` `DelimitedSlot` against cached `767` slots using strict
    /// fingerprint matching (never matching `item_id_777` alone or empty fingerprints) so moved/split
    /// modded items keep their real server IDs and components while newly spawned vanilla items and
    /// ambiguous legacy-mapped items use direct fallback translation.
    pub fn resolve_and_apply_creative_slot(
        &mut self,
        slot: i16,
        parsed: Option<item::ParsedDelimitedSlot777>,
    ) -> Vec<u8> {
        let Some(p) = parsed else {
            if slot >= 0 {
                let prev = self.set_creative_slot_0(slot, CachedSlot::empty());
                self.remember_evicted(prev);
            }
            return vec![0];
        };

        // Empty fingerprints cannot distinguish vanilla items from ambiguous legacy-mapped items.
        if p.fingerprint.is_empty() {
            if slot >= 0 {
                let entry = if p.fallback_767.len() > 1 {
                    CachedSlot {
                        raw_767: p.fallback_767.clone(),
                        raw_777: p.raw_777,
                        item_777: Some((p.item_id_777, p.count)),
                        fingerprint: p.fingerprint,
                    }
                } else {
                    CachedSlot::empty()
                };
                let prev = self.set_creative_slot_0(slot, entry);
                if prev.item_777.is_some()
                    && raw_767_identity(&prev.raw_767) != raw_767_identity(&p.fallback_767)
                {
                    self.remember_evicted(prev);
                }
            }
            return p.fallback_767;
        }

        let target = (p.item_id_777, p.count);
        let slot_hint = (slot >= 0).then_some(slot);
        let matched_entry = if let Some(idx) = self.recent_removed_slots.iter().position(|entry| {
            entry.item_777 == Some(target) && entry.fingerprint.matches_fingerprint(&p.fingerprint)
        }) {
            self.recent_removed_slots.remove(idx)
        } else if let Some(entry) = self
            .find_slot(0, slot_hint, |entry| {
                entry.item_777 == Some(target)
                    && entry.fingerprint.matches_fingerprint(&p.fingerprint)
            })
            .cloned()
        {
            Some(entry)
        } else if let Some(idx) = self.recent_removed_slots.iter().position(|entry| {
            entry.item_777.is_some_and(|(id, _)| id == p.item_id_777)
                && entry.raw_767.len() > 1
                && entry.fingerprint.matches_fingerprint(&p.fingerprint)
        }) {
            let entry = self.recent_removed_slots[idx].clone();
            let updated = entry.with_count(p.count);
            if updated.is_some() {
                let old_count = entry.item_777.map_or(0, |(_, c)| c);
                if old_count > p.count {
                    if let Some(rem) = entry.with_count(old_count - p.count) {
                        self.recent_removed_slots[idx] = rem;
                    } else {
                        self.recent_removed_slots.remove(idx);
                    }
                } else {
                    self.recent_removed_slots.remove(idx);
                }
            }
            updated
        } else {
            self.find_slot(0, slot_hint, |entry| {
                entry.item_777.is_some_and(|(id, _)| id == p.item_id_777)
                    && entry.raw_767.len() > 1
                    && entry.fingerprint.matches_fingerprint(&p.fingerprint)
            })
            .and_then(|entry| entry.with_count(p.count))
        };

        if let Some(updated) = matched_entry {
            let out = updated.raw_767.clone();
            if slot >= 0 {
                let prev = self.set_creative_slot_0(slot, updated);
                if prev.item_777.is_some()
                    && raw_767_identity(&prev.raw_767) != raw_767_identity(&out)
                {
                    self.remember_evicted(prev);
                }
            }
            return out;
        }

        if slot >= 0 {
            let entry = if p.fallback_767.len() > 1 {
                CachedSlot {
                    raw_767: p.fallback_767.clone(),
                    raw_777: p.raw_777,
                    item_777: Some((p.item_id_777, p.count)),
                    fingerprint: p.fingerprint,
                }
            } else {
                CachedSlot::empty()
            };
            let prev = self.set_creative_slot_0(slot, entry);
            if prev.item_777.is_some()
                && raw_767_identity(&prev.raw_767) != raw_767_identity(&p.fallback_767)
            {
                self.remember_evicted(prev);
            }
        }
        p.fallback_767
    }

    /// Reconstruct a `767` optional `Slot` wire payload from a `777` `HashedSlot`.
    ///
    /// Lookup priority:
    /// 1. Exact `(item_id_777, count)` AND `fingerprint.matches_hashed(h)`.
    /// 2. Same `item_id_777` AND `fingerprint.matches_hashed(h)` with count rewritten.
    /// 3. Exact `(item_id_777, count)` fallback.
    /// 4. Same `item_id_777` fallback with count rewritten.
    /// 5. `remap.remap_item_777_to_767(item_id_777)` with empty patch, or `[0]` (air).
    #[allow(dead_code)]
    pub fn resolve_hashed_slot(
        &self,
        container_id: i32,
        slot_idx: Option<i16>,
        hashed: &Option<item::HashedSlot777>,
        remap: &RemapTable,
    ) -> Vec<u8> {
        self.resolve_hashed_slot_entry(container_id, slot_idx, hashed, remap)
            .0
    }

    fn resolve_hashed_slot_entry(
        &self,
        container_id: i32,
        slot_idx: Option<i16>,
        hashed: &Option<item::HashedSlot777>,
        remap: &RemapTable,
    ) -> (Vec<u8>, Option<CachedSlot>) {
        let Some(h) = hashed else {
            return (vec![0], Some(CachedSlot::empty()));
        };
        if h.count <= 0 {
            return (vec![0], Some(CachedSlot::empty()));
        }

        let target = (h.item_id_777, h.count);
        if let Some(slot) = self.find_slot(container_id, slot_idx, |entry| {
            entry.item_777 == Some(target) && entry.fingerprint.matches_hashed(h)
        }) {
            return (slot.raw_767.clone(), Some(slot.clone()));
        }

        if let Some(slot) = self.find_slot(container_id, slot_idx, |entry| {
            entry.item_777.is_some_and(|(id, _)| id == h.item_id_777)
                && entry.raw_767.len() > 1
                && entry.fingerprint.matches_hashed(h)
        }) {
            if let Some(updated) = slot.with_count(h.count) {
                return (updated.raw_767.clone(), Some(updated));
            }
        }

        if let Some(slot) =
            self.find_slot(container_id, slot_idx, |entry| entry.item_777 == Some(target))
        {
            return (slot.raw_767.clone(), Some(slot.clone()));
        }

        if let Some(slot) = self.find_slot(container_id, slot_idx, |entry| {
            entry.item_777.is_some_and(|(id, _)| id == h.item_id_777) && entry.raw_767.len() > 1
        }) {
            if let Some(updated) = slot.with_count(h.count) {
                return (updated.raw_767.clone(), Some(updated));
            }
        }

        let Some(item_767) = remap.remap_item_777_to_767(h.item_id_777) else {
            return (vec![0], Some(CachedSlot::empty()));
        };
        if item_767 <= 0 {
            return (vec![0], Some(CachedSlot::empty()));
        }
        let mut w = Writer::with_capacity(12);
        w.varint(h.count);
        w.varint(item_767);
        w.varint(0); // added components
        w.varint(0); // removed components
        (w.data, None)
    }

    fn find_slot<F>(&self, container_id: i32, slot_idx: Option<i16>, predicate: F) -> Option<&CachedSlot>
    where
        F: Fn(&CachedSlot) -> bool,
    {
        if let Some(idx) = slot_idx {
            if idx >= 0 {
                if let Some(entry) = self
                    .containers
                    .get(&container_id)
                    .and_then(|slots| slots.get(idx as usize))
                {
                    if predicate(entry) {
                        return Some(entry);
                    }
                }
            }
        }
        if predicate(&self.carried_item) {
            return Some(&self.carried_item);
        }
        if let Some(slots) = self.containers.get(&container_id) {
            if let Some(entry) = slots.iter().find(|entry| predicate(entry)) {
                return Some(entry);
            }
        }
        if container_id != 0 {
            if let Some(slots) = self.containers.get(&0) {
                if let Some(entry) = slots.iter().find(|entry| predicate(entry)) {
                    return Some(entry);
                }
            }
        }
        for (&cid, slots) in &self.containers {
            if cid == container_id || cid == 0 {
                continue;
            }
            if let Some(entry) = slots.iter().find(|entry| predicate(entry)) {
                return Some(entry);
            }
        }
        None
    }
}

fn slot_has_item_767(slot: Option<&CachedSlot>, item_767: i32) -> bool {
    let Some(slot) = slot else {
        return false;
    };
    let mut r = Reader::new(&slot.raw_767);
    let Ok(count) = r.varint() else {
        return false;
    };
    if count <= 0 {
        return false;
    }
    r.varint().ok() == Some(item_767)
}

fn raw_767_identity(raw_767: &[u8]) -> Option<&[u8]> {
    let mut r = Reader::new(raw_767);
    let _count = r.varint().ok()?;
    let rest = r.rest();
    (!rest.is_empty()).then_some(rest)
}

fn rewrite_slot_count(raw_767: &[u8], new_count: i32) -> Option<Vec<u8>> {
    let mut r = Reader::new(raw_767);
    let _old_count = r.varint().ok()?;
    let mut w = Writer::with_capacity(raw_767.len() + 2);
    w.varint(new_count);
    w.bytes(r.rest());
    Some(w.data)
}

/// Translate `ContainerSetContent` (`767` `0x13` -> `777` `18`), updating `cache` with
/// synced `767` raw slot bytes.
///
/// If an unknown/modded component forces draining the remaining buffer, trailing slots
/// preserve previously cached `777` entries where available (including mapping `container 0`
/// player inventory slots `9..45` into the trailing 36 slots of non-zero windows) and only
/// pad unknown slots with empty `0` slots, logging a deduplicated warning.
pub fn translate_container_set_content_767_to_777(
    payload: &[u8],
    cache: &mut ContainerShadowCache,
    remap: &RemapTable,
    registry: &BridgeRegistry,
) -> WireResult<Vec<u8>> {
    let mut r = Reader::new(payload);
    let window_id = i32::from(r.u8()?); // readUnsignedByte in MC 1.21.1 `acp`
    let state_id = r.varint()?;
    let slot_count = r.count(1024)?;

    let mut w = Writer::with_capacity(payload.len());
    w.varint(window_id); // 777 uses VarInt container_id
    w.varint(state_id);
    w.varint(slot_count as i32);

    let mut cached_slots = Vec::with_capacity(slot_count.min(128));
    let mut synced = true;
    for slot_idx in 0..slot_count {
        if synced {
            let meta = item::translate_slot_767_to_777_with_meta(&mut r, &mut w, remap, registry)?;
            if !meta.synced {
                diag::warn_once(
                    "container_set_content_truncated",
                    &format!("window_{window_id}"),
                    &format!(
                        "CONTAINER_SET_CONTENT for window {window_id} truncated at slot {slot_idx}/{slot_count} due to unknown component; preserving cached slots and padding remaining unknown slots as empty"
                    ),
                );
            }
            synced = meta.synced;
            cached_slots.push(CachedSlot::from_translated(meta));
        } else {
            let prev = if window_id == 0 {
                cache.containers.get(&0).and_then(|s| s.get(slot_idx))
            } else if window_id > 0 && slot_count >= 36 && slot_idx >= slot_count - 36 {
                cache
                    .containers
                    .get(&0)
                    .and_then(|s| s.get(9 + (slot_idx - (slot_count - 36))))
            } else {
                cache
                    .containers
                    .get(&window_id)
                    .and_then(|s| s.get(slot_idx))
            };
            if let Some(prev) = prev.filter(|entry| entry.raw_777.len() > 1) {
                w.bytes(&prev.raw_777);
                cached_slots.push(prev.clone());
            } else {
                w.varint(0);
                cached_slots.push(CachedSlot::empty());
            }
        }
    }

    let cached_carried = if synced {
        let meta = item::translate_slot_767_to_777_with_meta(&mut r, &mut w, remap, registry)?;
        CachedSlot::from_translated(meta)
    } else {
        w.varint(0);
        CachedSlot::empty()
    };

    cache.set_content(window_id, cached_slots, cached_carried);
    Ok(w.data)
}

/// Translate `ContainerSetSlot` (`767` `0x15`) into Sunrise `777`:
/// - `window_id < -2` -> dropped with deduplicated warning (`Ok(None)`)
/// - `window_id == -1` -> `SET_CURSOR_ITEM` (`98`, just the `Slot`)
/// - `window_id == -2` -> `SET_PLAYER_INVENTORY` (`110`, `VarInt(slot) + Slot`)
/// - `window_id >= 0` -> `CONTAINER_SET_SLOT` (`20`, `VarInt(window_id) + VarInt(state_id) + i16(slot) + Slot`)
pub fn translate_container_set_slot_767_to_777(
    payload: &[u8],
    cache: &mut ContainerShadowCache,
    remap: &RemapTable,
    registry: &BridgeRegistry,
) -> WireResult<Option<(i32, Vec<u8>)>> {
    let mut r = Reader::new(payload);
    let window_id = i32::from(r.i8()?); // readByte in MC 1.21.1 `acr` (-1 cursor, -2 inventory)
    if window_id < -2 {
        diag::warn_once(
            "invalid_container_set_slot",
            &format!("window_{window_id}"),
            &format!("dropping CONTAINER_SET_SLOT with invalid window_id {window_id}"),
        );
        return Ok(None);
    }
    let state_id = r.varint()?;
    let slot = r.i16()?;

    let mut slot_w = Writer::with_capacity(payload.len() + 4);
    let meta = item::translate_slot_767_to_777_with_meta(&mut r, &mut slot_w, remap, registry)?;
    cache.set_slot(window_id, slot, CachedSlot::from_translated(meta));

    if window_id == -1 {
        Ok(Some((S2C_777_SET_CURSOR_ITEM, slot_w.data)))
    } else if window_id == -2 {
        let mut w = Writer::with_capacity(slot_w.data.len() + 5);
        w.varint(i32::from(slot));
        w.bytes(&slot_w.data);
        Ok(Some((S2C_777_SET_PLAYER_INVENTORY, w.data)))
    } else {
        let mut w = Writer::with_capacity(slot_w.data.len() + 12);
        w.varint(window_id);
        w.varint(state_id);
        w.i16(slot);
        w.bytes(&slot_w.data);
        Ok(Some((S2C_777_CONTAINER_SET_SLOT, w.data)))
    }
}

/// Translate `ContainerClick` (`777` `18` -> `767` `0x0E`), narrowing `container` to `u8`,
/// reconstructing full `767` `Slot` payloads from `777` `HashedSlot`s via `cache`, and
/// optimistically updating `cache` after resolving all changed slots and cursor item.
pub fn translate_container_click_777_to_767(
    payload: &[u8],
    cache: &mut ContainerShadowCache,
    remap: &RemapTable,
) -> WireResult<Vec<u8>> {
    let mut r = Reader::new(payload);
    let container_id = r.varint()?;
    let state_id = r.varint()?;
    let slot = r.i16()?;
    let button = r.i8()?;
    let click_type = r.varint()?;
    let changed_len = r.count(MAX_CHANGED_SLOTS)?;

    let mut w = Writer::with_capacity(payload.len() + 32);
    w.u8(container_id as u8);
    w.varint(state_id);
    w.i16(slot);
    w.i8(button);
    // OutOfBoundsStrategy.ZERO matches Sunrise's ContainerInput codec and avoids MC 1.21.1 readEnum errors.
    w.varint(if (0..=6).contains(&click_type) {
        click_type
    } else {
        0
    });
    w.varint(changed_len as i32);

    // Resolve all entries against the pre-click cache before mutating so 2-slot swaps see both items.
    let mut pending_slots: Vec<(i16, CachedSlot)> = Vec::with_capacity(changed_len);
    for _ in 0..changed_len {
        let changed_slot = r.i16()?;
        let hashed = item::read_hashed_slot_777(&mut r)?;
        let (resolved, entry) =
            cache.resolve_hashed_slot_entry(container_id, Some(changed_slot), &hashed, remap);
        if let Some(entry) = entry {
            pending_slots.push((changed_slot, entry));
        }
        w.i16(changed_slot);
        w.bytes(&resolved);
    }

    let carried_hashed = item::read_hashed_slot_777(&mut r)?;
    let (resolved_carried, pending_carried) =
        cache.resolve_hashed_slot_entry(container_id, None, &carried_hashed, remap);
    w.bytes(&resolved_carried);

    for (changed_slot, entry) in pending_slots {
        cache.set_slot(container_id, changed_slot, entry);
    }
    if let Some(carried_entry) = pending_carried {
        cache.set_slot(-1, 0, carried_entry);
    }

    Ok(w.data)
}

/// Resolve a `767` menu ID through namespace [`crate::api::MenuMapper`], [`RemapTable`] vanilla
/// mapping, and fallback [`crate::api::MenuMapper`] (in that order).
pub(crate) fn resolve_menu_767_to_777(
    menu_767: i32,
    container_id: i32,
    extra_data: Option<&[u8]>,
    title_nbt: Option<&[u8]>,
    session: Option<&SessionInfo>,
    remap: &RemapTable,
    registry: &BridgeRegistry,
) -> Option<MappedMenu> {
    let resource_id = remap
        .menu_resource_name(menu_767)
        .unwrap_or_else(|| format!("unknown:menu_{menu_767}"));
    let ctx = MenuMapContext {
        resource_id: &resource_id,
        menu_id_767: menu_767,
        container_id,
        extra_data,
        title_nbt,
        session,
    };
    if let Some(mapped) = registry
        .map_menu_namespace(&ctx)
        .filter(|m| m.handle_locally || m.menu_id_777 >= 0)
    {
        return Some(mapped);
    }
    if let Some(menu_777) = remap.remap_menu(menu_767).filter(|&m| m >= 0) {
        return Some(MappedMenu::new(menu_777));
    }
    registry
        .map_menu_fallback(&ctx)
        .filter(|m| m.handle_locally || m.menu_id_777 >= 0)
}

/// Translate `OpenScreen` (`767` `0x33` -> `777` `60`) with session context and
/// [`crate::api::MenuMapper`] hooks.
pub fn translate_open_screen_767_to_777_with_context(
    payload: &[u8],
    session: Option<&SessionInfo>,
    remap: &RemapTable,
    registry: &BridgeRegistry,
) -> WireResult<OpenScreenOutcome> {
    let mut r = Reader::new(payload);
    let container_id = r.varint()?;
    let menu_767 = r.varint()?;
    let mut title_out = Writer::new();
    text::translate_text_component_767_to_777(&mut r, &mut title_out)?;
    let Some(mapped) = resolve_menu_767_to_777(
        menu_767,
        container_id,
        None,
        Some(&title_out.data),
        session,
        remap,
        registry,
    ) else {
        diag::warn_once(
            "unsupported_menu",
            &format!("menu_{menu_767}"),
            &format!(
                "dropping OPEN_SCREEN for unsupported/modded menu id {menu_767} (container {container_id})"
            ),
        );
        return Ok(OpenScreenOutcome::Unsupported { container_id });
    };

    if mapped.handle_locally {
        return Ok(OpenScreenOutcome::HandledLocally { container_id });
    }

    let mut w = Writer::with_capacity(title_out.data.len() + 10);
    w.varint(container_id);
    w.varint(mapped.menu_id_777);
    if let Some(title_override) = mapped.title_override {
        write_nbt_text(&mut w, &title_override);
    } else {
        w.bytes(&title_out.data);
    }
    Ok(OpenScreenOutcome::Forward {
        container_id,
        payload: w.data,
    })
}

/// Translate `OpenScreen` (`767` `0x33` -> `777` `60`), remapping `menu` via [`RemapTable`]
/// and rewriting `title`. Returns [`OpenScreenOutcome::Unsupported`] for non-vanilla/unknown menus.
#[cfg(test)]
pub fn translate_open_screen_767_to_777(
    payload: &[u8],
    remap: &RemapTable,
) -> WireResult<OpenScreenOutcome> {
    translate_open_screen_767_to_777_with_context(payload, None, remap, &BridgeRegistry::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vanilla_registries::{map_vanilla_item_777_to_767, vanilla_item_name_to_777};
    use crate::wire::{read_nbt_value, write_nbt_value, NbtValue};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn write_hashed_slot(
        w: &mut Writer,
        item_777: Option<(i32, i32)>,
        added_hashes: &[(i32, i32)],
        removed: &[i32],
    ) {
        match item_777 {
            None => w.bool(false),
            Some((id, count)) => {
                w.bool(true);
                w.varint(id);
                w.varint(count);
                w.varint(added_hashes.len() as i32);
                for &(k, v) in added_hashes {
                    w.varint(k);
                    w.i32(v);
                }
                w.varint(removed.len() as i32);
                for &k in removed {
                    w.varint(k);
                }
            }
        }
    }

    fn build_rich_767_slot(item_767: i32, count: i32, custom_name: &str, damage: i32) -> Vec<u8> {
        let mut w = Writer::new();
        w.varint(count);
        w.varint(item_767);
        w.varint(4); // added: damage, enchantments, custom_name, potion_contents
        w.varint(1); // removed: repair_cost

        // 3: damage
        w.varint(3);
        w.varint(damage);
        // 9: enchantments (sharpness=10 lvl 5, show_in_tooltip=true)
        w.varint(9);
        w.varint(1);
        w.varint(10);
        w.varint(5);
        w.bool(true);
        // 5: custom_name
        w.varint(5);
        let mut name_tag = BTreeMap::new();
        name_tag.insert("text".to_owned(), NbtValue::String(custom_name.to_owned()));
        let mut click = BTreeMap::new();
        click.insert("action".to_owned(), NbtValue::String("run_command".to_owned()));
        click.insert("value".to_owned(), NbtValue::String("/say hi".to_owned()));
        name_tag.insert("clickEvent".to_owned(), NbtValue::Compound(click));
        write_nbt_value(&mut w, &NbtValue::Compound(name_tag));
        // 31: potion_contents (potion id 1, no custom_color, 0 custom_effects)
        w.varint(31);
        w.bool(true);
        w.varint(1);
        w.bool(false);
        w.varint(0);
        // removed: repair_cost (16)
        w.varint(16);
        w.data
    }

    #[test]
    fn caches_set_content_and_set_slot_and_resolves_exact_and_count_adjusted_clicks() {
        let mut reg = BridgeRegistry::new();
        reg.register_item_mapper("modx".into(), Arc::new(|_| Some(900)));
        let mut remap = RemapTable::new();
        remap.record_item(2_500, "modx:relic".into());
        let mut cache = ContainerShadowCache::new();

        // Populate container 5 with 2 slots + carried cursor item.
        // Slot 0: vanilla item 42 (-> 69 in 777) with enchantments, custom_name, damage, potion_contents.
        let rich_slot_767 = build_rich_767_slot(42, 4, "Blade", 7);
        // Slot 1: modded item 2_500 (-> 900 in 777).
        let mut modded_slot_767 = Writer::new();
        modded_slot_767.varint(2);
        modded_slot_767.varint(2_500);
        modded_slot_767.varint(0);
        modded_slot_767.varint(0);
        // Carried: vanilla item 10 (maps identically to 10 in 777).
        let mut carried_767 = Writer::new();
        carried_767.varint(8);
        carried_767.varint(10);
        carried_767.varint(0);
        carried_767.varint(0);

        let mut content_in = Writer::new();
        content_in.u8(5); // window_id
        content_in.varint(11); // state_id
        content_in.varint(2); // slot_count
        content_in.bytes(&rich_slot_767);
        content_in.bytes(&modded_slot_767.data);
        content_in.bytes(&carried_767.data);

        let content_out =
            translate_container_set_content_767_to_777(&content_in.data, &mut cache, &remap, &reg)
                .unwrap();
        let mut cr = Reader::new(&content_out);
        assert_eq!(cr.varint().unwrap(), 5);
        assert_eq!(cr.varint().unwrap(), 11);
        assert_eq!(cr.varint().unwrap(), 2);
        assert_eq!(cr.varint().unwrap(), 4); // count
        assert_eq!(cr.varint().unwrap(), 69); // vanilla 42 -> 69
        assert_eq!(cr.varint().unwrap(), 4); // 4 added components preserved
        assert_eq!(cr.varint().unwrap(), 1); // 1 removed component preserved

        // Set slot with window_id = -1 (carried cursor) and window_id = -2 (player inventory 0).
        let mut cursor_pkt = Writer::new();
        cursor_pkt.i8(-1);
        cursor_pkt.varint(12);
        cursor_pkt.i16(-1);
        let new_cursor_767 = build_rich_767_slot(10, 3, "CursorGem", 2);
        cursor_pkt.bytes(&new_cursor_767);
        let (cursor_id, cursor_out) =
            translate_container_set_slot_767_to_777(&cursor_pkt.data, &mut cache, &remap, &reg)
                .unwrap()
                .expect("window -1 forwards");
        assert_eq!(cursor_id, S2C_777_SET_CURSOR_ITEM);
        let mut sr = Reader::new(&cursor_out);
        assert_eq!(sr.varint().unwrap(), 3); // count
        assert_eq!(sr.varint().unwrap(), 10); // item_id

        let mut inv_pkt = Writer::new();
        inv_pkt.i8(-2);
        inv_pkt.varint(13);
        inv_pkt.i16(9);
        inv_pkt.varint(64);
        inv_pkt.varint(10);
        inv_pkt.varint(0);
        inv_pkt.varint(0);
        let (inv_id, inv_out) =
            translate_container_set_slot_767_to_777(&inv_pkt.data, &mut cache, &remap, &reg)
                .unwrap()
                .expect("window -2 forwards");
        assert_eq!(inv_id, S2C_777_SET_PLAYER_INVENTORY);
        let mut ir = Reader::new(&inv_out);
        assert_eq!(ir.varint().unwrap(), 9); // slot
        assert_eq!(ir.varint().unwrap(), 64); // count
        assert_eq!(ir.varint().unwrap(), 10); // item_id

        // ContainerClick on container 200? Here test container 5 with:
        // - changed slot 0: exact match for rich_slot_767 (69, count 4) -> byte-identical 767 slot!
        // - changed slot 1: count-adjusted match for rich_slot_767 (69, count 2) -> count rewritten to 2, components preserved!
        // - changed slot 2: empty (None) -> [0]
        // - changed slot 3: uncached vanilla item (777 id -> reverse-remapped 767 id, empty patch)
        // - changed slot 4: unknown 26.3-only item (id 999_999) -> [0]
        // - carried: exact match for carried cursor (10, count 3) -> byte-identical new_cursor_767!
        let uncached_777 = vanilla_item_name_to_777("diamond").expect("diamond exists in 777 map");
        let uncached_767 = map_vanilla_item_777_to_767(uncached_777).expect("diamond exists in 767 map");

        let mut click = Writer::new();
        click.varint(5); // container_id
        click.varint(14); // state_id
        click.i16(0); // slot
        click.i8(1); // right button
        click.varint(5); // QUICK_CRAFT
        click.varint(5); // changed_slots len
        click.i16(0);
        write_hashed_slot(&mut click, Some((69, 4)), &[(3, 123)], &[19]);
        click.i16(1);
        write_hashed_slot(&mut click, Some((69, 2)), &[], &[]);
        click.i16(2);
        write_hashed_slot(&mut click, None, &[], &[]);
        click.i16(3);
        write_hashed_slot(&mut click, Some((uncached_777, 16)), &[], &[]);
        click.i16(4);
        write_hashed_slot(&mut click, Some((999_999, 1)), &[], &[]);
        let carried_added: Vec<(i32, i32)> = cache
            .carried_item
            .fingerprint
            .added
            .iter()
            .filter_map(|&(id, h)| h.map(|hash| (id, hash)))
            .collect();
        write_hashed_slot(
            &mut click,
            Some((10, 3)),
            &carried_added,
            &cache.carried_item.fingerprint.removed,
        );

        let out = translate_container_click_777_to_767(&click.data, &mut cache, &remap).unwrap();
        let mut r = Reader::new(&out);
        assert_eq!(r.u8().unwrap(), 5);
        assert_eq!(r.varint().unwrap(), 14);
        assert_eq!(r.i16().unwrap(), 0);
        assert_eq!(r.i8().unwrap(), 1);
        assert_eq!(r.varint().unwrap(), 5);
        assert_eq!(r.varint().unwrap(), 5);

        // slot 0: exact rich bytes
        assert_eq!(r.i16().unwrap(), 0);
        let start = r.position();
        assert_eq!(&out[start..start + rich_slot_767.len()], rich_slot_767.as_slice());
        r.bytes(rich_slot_767.len()).unwrap();

        // slot 1: count rewritten to 2, rest of rich bytes preserved identically
        assert_eq!(r.i16().unwrap(), 1);
        assert_eq!(r.varint().unwrap(), 2);
        let rest_start = r.position();
        let expected_tail = &rich_slot_767[1..]; // old count 4 was 1 byte
        assert_eq!(&out[rest_start..rest_start + expected_tail.len()], expected_tail);
        r.bytes(expected_tail.len()).unwrap();

        // slot 2: empty
        assert_eq!(r.i16().unwrap(), 2);
        assert_eq!(r.varint().unwrap(), 0);

        // slot 3: uncached vanilla diamond reverse-mapped with empty patch
        assert_eq!(r.i16().unwrap(), 3);
        assert_eq!(r.varint().unwrap(), 16);
        assert_eq!(r.varint().unwrap(), uncached_767);
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.varint().unwrap(), 0);

        // slot 4: unknown 26.3-only item emitted as empty
        assert_eq!(r.i16().unwrap(), 4);
        assert_eq!(r.varint().unwrap(), 0);

        // carried item: exact new_cursor_767 bytes
        assert_eq!(&out[r.position()..], new_cursor_767.as_slice());

        // Closing non-zero container removes container 5 and clears carried cursor, while keeping container 0.
        cache.close_container(5);
        assert!(cache.containers.get(&5).is_none());
        assert!(cache.containers.get(&0).is_some());
        assert_eq!(cache.carried_item, CachedSlot::empty());
    }

    #[test]
    fn container_click_narrows_high_window_id_and_clamps_invalid_click_type() {
        let mut cache = ContainerShadowCache::new();
        let mut click = Writer::new();
        click.varint(200);
        click.varint(3);
        click.i16(-999);
        click.i8(0);
        click.varint(99); // invalid click_type -> 0 (PICKUP)
        click.varint(0);
        write_hashed_slot(&mut click, None, &[], &[]);

        let out = translate_container_click_777_to_767(&click.data, &mut cache, &RemapTable::new()).unwrap();
        let mut r = Reader::new(&out);
        assert_eq!(r.u8().unwrap(), 200);
        assert_eq!(r.varint().unwrap(), 3);
        assert_eq!(r.i16().unwrap(), -999);
        assert_eq!(r.i8().unwrap(), 0);
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn open_screen_remaps_menu_and_rewrites_text_component() {
        let mut w = Writer::new();
        w.varint(7); // container_id
        w.varint(2); // generic_9x3
        let mut click = BTreeMap::new();
        click.insert("action".to_owned(), NbtValue::String("open_url".to_owned()));
        click.insert("value".to_owned(), NbtValue::String("https://example.com".to_owned()));
        let mut title = BTreeMap::new();
        title.insert("text".to_owned(), NbtValue::String("Chest".to_owned()));
        title.insert("clickEvent".to_owned(), NbtValue::Compound(click));
        write_nbt_value(&mut w, &NbtValue::Compound(title));

        let OpenScreenOutcome::Forward { payload: out, .. } =
            translate_open_screen_767_to_777(&w.data, &RemapTable::new()).unwrap()
        else {
            panic!("expected forward")
        };
        let mut r = Reader::new(&out);
        assert_eq!(r.varint().unwrap(), 7);
        assert_eq!(r.varint().unwrap(), 2);
        let NbtValue::Compound(m) = read_nbt_value(&mut r).unwrap() else {
            panic!("expected compound title");
        };
        assert_eq!(m.get("text"), Some(&NbtValue::String("Chest".to_owned())));
        assert!(!m.contains_key("clickEvent"));
        let Some(NbtValue::Compound(ev)) = m.get("click_event") else {
            panic!("expected rewritten click_event");
        };
        assert_eq!(ev.get("url"), Some(&NbtValue::String("https://example.com".to_owned())));
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn desynced_slot_is_not_cached_as_valid_match() {
        let reg = BridgeRegistry::new();
        let remap = RemapTable::new();
        let mut cache = ContainerShadowCache::new();

        let mut pkt = Writer::new();
        pkt.i8(0);
        pkt.varint(1);
        pkt.i16(3);
        pkt.varint(1);
        pkt.varint(10);
        pkt.varint(1);
        pkt.varint(0);
        pkt.bytes(&[99, 0xDE, 0xAD]); // unknown component 99 -> synced = false

        let _ = translate_container_set_slot_767_to_777(&pkt.data, &mut cache, &remap, &reg).unwrap();
        assert_eq!(cache.containers[&0][3], CachedSlot::empty());
    }

    #[test]
    fn maps_player_inventory_slots_into_menu_zero_and_matches_click() {
        assert_eq!(player_inv_slot_to_menu_slot(0), Some(36));
        assert_eq!(player_inv_slot_to_menu_slot(8), Some(44));
        assert_eq!(player_inv_slot_to_menu_slot(9), Some(9));
        assert_eq!(player_inv_slot_to_menu_slot(35), Some(35));
        assert_eq!(player_inv_slot_to_menu_slot(36), Some(8)); // boots
        assert_eq!(player_inv_slot_to_menu_slot(39), Some(5)); // helmet
        assert_eq!(player_inv_slot_to_menu_slot(40), Some(45)); // offhand
        assert_eq!(player_inv_slot_to_menu_slot(41), None);
        assert_eq!(player_inv_slot_to_menu_slot(-1), None);

        let reg = BridgeRegistry::new();
        let remap = RemapTable::new();
        let mut cache = ContainerShadowCache::new();
        let mut pkt = Writer::new();
        pkt.i8(-2);
        pkt.varint(1);
        pkt.i16(0); // hotbar 0 -> menu slot 36
        let rich = build_rich_767_slot(42, 1, "HotbarBlade", 3);
        pkt.bytes(&rich);
        let (pkt_id, out) =
            translate_container_set_slot_767_to_777(&pkt.data, &mut cache, &remap, &reg)
                .unwrap()
                .expect("window -2 forwards");
        assert_eq!(pkt_id, S2C_777_SET_PLAYER_INVENTORY);
        let mut r = Reader::new(&out);
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.varint().unwrap(), 1);
        assert_eq!(r.varint().unwrap(), 69);
        assert_eq!(cache.containers[&0][36].raw_767, rich);

        // Normal window_id >= 0 stays on CONTAINER_SET_SLOT (20).
        let mut win = Writer::new();
        win.i8(2);
        win.varint(9);
        win.i16(1);
        win.varint(0);
        let (wid, _) =
            translate_container_set_slot_767_to_777(&win.data, &mut cache, &remap, &reg)
                .unwrap()
                .expect("window 2 forwards");
        assert_eq!(wid, S2C_777_CONTAINER_SET_SLOT);
    }

    #[test]
    fn guards_invalid_negative_window_id_in_set_slot() {
        diag::reset_key("invalid_container_set_slot", "window_-3");
        let reg = BridgeRegistry::new();
        let remap = RemapTable::new();
        let mut cache = ContainerShadowCache::new();

        let mut pkt = Writer::new();
        pkt.i8(-3);
        pkt.varint(1);
        pkt.i16(0);
        pkt.varint(1);
        pkt.varint(42);
        pkt.varint(0);
        pkt.varint(0);

        let res = translate_container_set_slot_767_to_777(&pkt.data, &mut cache, &remap, &reg)
            .unwrap();
        assert_eq!(res, None);
        assert!(!cache.containers.contains_key(&-3));
        assert!(diag::count("invalid_container_set_slot", "window_-3") >= 1);
    }

    #[test]
    fn container_set_content_accepts_300_slots() {
        let reg = BridgeRegistry::new();
        let remap = RemapTable::new();
        let mut cache = ContainerShadowCache::new();
        let mut content = Writer::new();
        content.u8(4);
        content.varint(2);
        content.varint(300);
        for _ in 0..300 {
            content.varint(0); // empty
        }
        content.varint(0); // empty carried
        let out = translate_container_set_content_767_to_777(&content.data, &mut cache, &remap, &reg)
            .unwrap();
        let mut r = Reader::new(&out);
        assert_eq!(r.varint().unwrap(), 4);
        assert_eq!(r.varint().unwrap(), 2);
        assert_eq!(r.varint().unwrap(), 300);
        assert_eq!(cache.containers[&4].len(), 300);
    }

    #[test]
    fn resolve_hashed_slot_disambiguates_same_777_id_by_component_hashes() {
        let reg = BridgeRegistry::new();
        let remap = RemapTable::new();
        let mut cache = ContainerShadowCache::new();

        // Two distinct items in container 0 sharing vanilla 777 ID 69 (item 42):
        // slot 0: plain stack
        // slot 1: damaged & named stack
        let mut plain = Writer::new();
        plain.varint(1);
        plain.varint(42);
        plain.varint(0);
        plain.varint(0);
        let rich_a = build_rich_767_slot(42, 1, "RelicA", 5);
        let rich_b = build_rich_767_slot(42, 1, "RelicB", 9);

        let mut content = Writer::new();
        content.u8(0);
        content.varint(1);
        content.varint(3);
        content.bytes(&plain.data);
        content.bytes(&rich_a);
        content.bytes(&rich_b);
        content.varint(0);
        let _ = translate_container_set_content_767_to_777(&content.data, &mut cache, &remap, &reg)
            .unwrap();

        let hashes_for = |slot: &CachedSlot| {
            let added: Vec<(i32, i32)> = slot
                .fingerprint
                .added
                .iter()
                .map(|&(id, h)| (id, h.unwrap_or(0)))
                .collect();
            (added, slot.fingerprint.removed.clone())
        };
        let (a_added, a_removed) = hashes_for(&cache.containers[&0][1]);
        let (b_added, b_removed) = hashes_for(&cache.containers[&0][2]);
        assert_ne!(a_added, b_added);

        // Asking for RelicB at mismatched slot index 0 still picks RelicB via hash match.
        let hashed_b = item::HashedSlot777 {
            item_id_777: 69,
            count: 1,
            added_hashes: b_added.into_iter().collect(),
            removed: b_removed,
        };
        assert_eq!(
            cache.resolve_hashed_slot(0, Some(0), &Some(hashed_b), &remap),
            rich_b
        );
        // Asking for RelicA picks RelicA.
        let hashed_a = item::HashedSlot777 {
            item_id_777: 69,
            count: 1,
            added_hashes: a_added.into_iter().collect(),
            removed: a_removed,
        };
        assert_eq!(
            cache.resolve_hashed_slot(0, Some(2), &Some(hashed_a), &remap),
            rich_a
        );
        // Asking for empty hashes picks plain stack.
        let hashed_plain = item::HashedSlot777 {
            item_id_777: 69,
            count: 1,
            added_hashes: Vec::new(),
            removed: Vec::new(),
        };
        assert_eq!(
            cache.resolve_hashed_slot(0, Some(1), &Some(hashed_plain), &remap),
            plain.data
        );
    }

    #[test]
    fn open_screen_accepts_runtime_overridden_menu_id_above_24() {
        let _guard = crate::vanilla_registries::RuntimeRegistriesTestGuard::new();
        let json = r#"{
            "minecraft:menu": {
                "entries": {
                    "minecraft:furnace": { "protocol_id": 9104 }
                }
            }
        }"#;
        crate::api::load_sunrise_registries_json_str(json).expect("valid registries json");

        let mut remap = RemapTable::new();
        remap.record_menu(30, "minecraft:furnace".into());
        remap.record_menu(31, "mymod:custom_gui".into());

        let mut p = Writer::new();
        p.varint(7); // container_id
        p.varint(30); // shifted furnace
        p.u8(8); // NBT TAG_String ""
        p.u16(0);
        match translate_open_screen_767_to_777(&p.data, &remap).unwrap() {
            OpenScreenOutcome::Forward { payload: out, .. } => {
                let mut r = Reader::new(&out);
                assert_eq!(r.varint().unwrap(), 7);
                assert_eq!(r.varint().unwrap(), 9104);
            }
            OpenScreenOutcome::Unsupported { .. }
            | OpenScreenOutcome::HandledLocally { .. } => {
                panic!("expected runtime-overridden vanilla menu 9104 to forward")
            }
        }

        let mut unknown = Writer::new();
        unknown.varint(8);
        unknown.varint(31);
        unknown.u8(8);
        unknown.u16(0);
        assert_eq!(
            translate_open_screen_767_to_777(&unknown.data, &remap).unwrap(),
            OpenScreenOutcome::Unsupported { container_id: 8 }
        );
    }

    #[test]
    fn menu_mapper_hook_translates_modded_menu_and_overrides_title() {
        let mut remap = RemapTable::new();
        remap.record_menu(31, "mymod:crusher".into());
        let mut reg = BridgeRegistry::new();
        reg.register_menu_mapper(
            "mymod".into(),
            Arc::new(|ctx| {
                (ctx.resource_id == "mymod:crusher")
                    .then(|| MappedMenu::new(2).with_title_override("Crusher"))
            }),
        );
        let mut p = Writer::new();
        p.varint(9);
        p.varint(31);
        write_nbt_text(&mut p, "Server Title");
        let OpenScreenOutcome::Forward {
            container_id,
            payload: out,
        } = translate_open_screen_767_to_777_with_context(&p.data, None, &remap, &reg).unwrap()
        else {
            panic!("expected menu mapper to forward")
        };
        assert_eq!(container_id, 9);
        let mut r = Reader::new(&out);
        assert_eq!(r.varint().unwrap(), 9);
        assert_eq!(r.varint().unwrap(), 2);
        assert_eq!(
            read_nbt_value(&mut r).unwrap(),
            NbtValue::String("Crusher".to_owned())
        );
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn container_set_content_truncation_preserves_cached_player_inventory_and_window_zero() {
        let mut remap = RemapTable::new();
        remap.record_data_component_type(199, "othermod:truly_unknown".to_string());
        let reg = BridgeRegistry::new();
        let mut cache = ContainerShadowCache::new();
        let diamond_767 = remap.item_id_767_by_name("minecraft:diamond").unwrap();

        // Populate window 0 (46 slots) with diamond x7 in slot 9 (first main-inv slot) and x3 in slot 36 (hotbar 0).
        let mut inv0 = Writer::new();
        inv0.u8(0); // window 0
        inv0.varint(1); // state
        inv0.varint(46); // slot count
        for idx in 0..46 {
            if idx == 9 {
                inv0.varint(7);
                inv0.varint(diamond_767);
                inv0.varint(0);
                inv0.varint(0);
            } else if idx == 36 {
                inv0.varint(3);
                inv0.varint(diamond_767);
                inv0.varint(0);
                inv0.varint(0);
            } else {
                inv0.varint(0);
            }
        }
        inv0.varint(0); // carried empty
        translate_container_set_content_767_to_777(&inv0.data, &mut cache, &remap, &reg).unwrap();

        // Window 1 (27 chest + 36 player = 63 slots) with unknown component at chest slot 0.
        let mut chest = Writer::new();
        chest.u8(1);
        chest.varint(2);
        chest.varint(63);
        chest.varint(1);
        chest.varint(diamond_767);
        chest.varint(1);
        chest.varint(0);
        chest.varint(199); // unknown component -> truncates
        chest.bytes(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let out = translate_container_set_content_767_to_777(&chest.data, &mut cache, &remap, &reg)
            .unwrap();
        let mut r = Reader::new(&out);
        assert_eq!(r.varint().unwrap(), 1); // window 1
        assert_eq!(r.varint().unwrap(), 2); // state
        assert_eq!(r.varint().unwrap(), 63);
        for idx in 0..63 {
            let count = r.varint().unwrap();
            if idx == 0 {
                // Chest slot 0 emitted with count 1 before truncation.
                assert_eq!(count, 1);
                let _ = r.varint().unwrap();
                assert_eq!(r.varint().unwrap(), 0);
                assert_eq!(r.varint().unwrap(), 0);
            } else if idx == 27 {
                // Mapped to container 0 slot 9 (diamond x7).
                assert_eq!(count, 7);
                let _ = r.varint().unwrap();
                assert_eq!(r.varint().unwrap(), 0);
                assert_eq!(r.varint().unwrap(), 0);
            } else if idx == 54 {
                // Mapped to container 0 slot 36 (diamond x3).
                assert_eq!(count, 3);
                let _ = r.varint().unwrap();
                assert_eq!(r.varint().unwrap(), 0);
                assert_eq!(r.varint().unwrap(), 0);
            } else {
                assert_eq!(count, 0, "unexpected non-empty slot at index {idx}");
            }
        }
        assert_eq!(r.varint().unwrap(), 0); // carried empty
        assert_eq!(r.remaining(), 0);

        // Truncated window 0 at slot 0 must also preserve previously cached slots 9 and 36.
        let mut inv0_trunc = Writer::new();
        inv0_trunc.u8(0);
        inv0_trunc.varint(3);
        inv0_trunc.varint(46);
        inv0_trunc.varint(1);
        inv0_trunc.varint(diamond_767);
        inv0_trunc.varint(1);
        inv0_trunc.varint(0);
        inv0_trunc.varint(199);
        inv0_trunc.bytes(&[0x01, 0x02]);
        let out0 =
            translate_container_set_content_767_to_777(&inv0_trunc.data, &mut cache, &remap, &reg)
                .unwrap();
        let mut r0 = Reader::new(&out0);
        assert_eq!(r0.varint().unwrap(), 0);
        assert_eq!(r0.varint().unwrap(), 3);
        assert_eq!(r0.varint().unwrap(), 46);
        for idx in 0..46 {
            let count = r0.varint().unwrap();
            if idx == 0 {
                assert_eq!(count, 1);
                let _ = r0.varint().unwrap();
                assert_eq!(r0.varint().unwrap(), 0);
                assert_eq!(r0.varint().unwrap(), 0);
            } else if idx == 9 {
                assert_eq!(count, 7);
                let _ = r0.varint().unwrap();
                assert_eq!(r0.varint().unwrap(), 0);
                assert_eq!(r0.varint().unwrap(), 0);
            } else if idx == 36 {
                assert_eq!(count, 3);
                let _ = r0.varint().unwrap();
                assert_eq!(r0.varint().unwrap(), 0);
                assert_eq!(r0.varint().unwrap(), 0);
            } else {
                assert_eq!(count, 0);
            }
        }
        assert_eq!(r0.varint().unwrap(), 0);
        assert_eq!(r0.remaining(), 0);
    }

    #[test]
    fn container_click_optimistically_updates_cache_for_modded_swap() {
        let mut remap = RemapTable::new();
        remap.record_item(2001, "create:wrench".into());
        remap.record_item(2002, "create:cogwheel".into());
        let magenta_777 = vanilla_item_name_to_777("minecraft:magenta_concrete").unwrap();
        let mut reg = BridgeRegistry::new();
        reg.register_extended_item_mapper(
            "create".into(),
            Arc::new(move |id| {
                Some(crate::api::MappedItem::new(magenta_777).with_lore(vec![id.to_owned()]))
            }),
        );

        let mut cache = ContainerShadowCache::new();
        let make_slot = |slot: i16, count: i32, item_767: i32| {
            let mut w = Writer::new();
            w.i8(0);
            w.varint(1);
            w.i16(slot);
            w.varint(count);
            w.varint(item_767);
            w.varint(0);
            w.varint(0);
            w.data
        };
        translate_container_set_slot_767_to_777(&make_slot(36, 1, 2001), &mut cache, &remap, &reg)
            .unwrap();
        translate_container_set_slot_767_to_777(&make_slot(37, 4, 2002), &mut cache, &remap, &reg)
            .unwrap();
        let fp_wrench: Vec<(i32, i32)> = cache.containers[&0][36]
            .fingerprint
            .added
            .iter()
            .filter_map(|&(id, h)| h.map(|hash| (id, hash)))
            .collect();
        let fp_cog: Vec<(i32, i32)> = cache.containers[&0][37]
            .fingerprint
            .added
            .iter()
            .filter_map(|&(id, h)| h.map(|hash| (id, hash)))
            .collect();

        // Click 1: swap slot 36 (wrench x1) <-> slot 37 (cogwheel x4) in a single click packet.
        let mut click1 = Writer::new();
        click1.varint(0);
        click1.varint(1);
        click1.i16(36);
        click1.i8(0);
        click1.varint(2); // SWAP
        click1.varint(2);
        click1.i16(36);
        write_hashed_slot(&mut click1, Some((magenta_777, 4)), &fp_cog, &[]);
        click1.i16(37);
        write_hashed_slot(&mut click1, Some((magenta_777, 1)), &fp_wrench, &[]);
        write_hashed_slot(&mut click1, None, &[], &[]);

        let out1 = translate_container_click_777_to_767(&click1.data, &mut cache, &remap).unwrap();
        let mut r1 = Reader::new(&out1);
        let _ = r1.u8().unwrap();
        let _ = r1.varint().unwrap();
        let _ = r1.i16().unwrap();
        let _ = r1.i8().unwrap();
        let _ = r1.varint().unwrap();
        assert_eq!(r1.varint().unwrap(), 2);
        assert_eq!(r1.i16().unwrap(), 36);
        assert_eq!(r1.varint().unwrap(), 4);
        assert_eq!(r1.varint().unwrap(), 2002); // cogwheel moved to 36
        let _ = r1.varint().unwrap();
        let _ = r1.varint().unwrap();
        assert_eq!(r1.i16().unwrap(), 37);
        assert_eq!(r1.varint().unwrap(), 1);
        assert_eq!(r1.varint().unwrap(), 2001); // wrench moved to 37

        // Verify cache was optimistically updated with NO server SET_SLOT reply.
        assert_eq!(cache.containers[&0][36].item_777, Some((magenta_777, 4)));
        assert_eq!(cache.containers[&0][37].item_777, Some((magenta_777, 1)));
        let mut check36 = Reader::new(&cache.containers[&0][36].raw_767);
        assert_eq!(check36.varint().unwrap(), 4);
        assert_eq!(check36.varint().unwrap(), 2002);
        let mut check37 = Reader::new(&cache.containers[&0][37].raw_767);
        assert_eq!(check37.varint().unwrap(), 1);
        assert_eq!(check37.varint().unwrap(), 2001);
    }

    #[test]
    fn creative_slot_preserves_components_across_chest_sync_and_prefers_recent_eviction() {
        let mut remap = RemapTable::new();
        remap.record_item(2001, "create:clipboard".to_string());
        remap.record_item(2002, "create:filter".to_string());
        remap.record_data_component_type(162, "create:clipboard_content".to_string());
        remap.record_data_component_type(163, "create:filter_items".to_string());
        let magenta_777 = vanilla_item_name_to_777("minecraft:magenta_concrete").unwrap();
        let magenta_767 = map_vanilla_item_777_to_767(magenta_777).unwrap();
        let mut reg = BridgeRegistry::new();
        reg.register_extended_item_mapper(
            "create".into(),
            Arc::new(move |id| {
                Some(crate::api::MappedItem::new(magenta_777).with_lore(vec![id.to_owned()]))
            }),
        );

        let make_plain = |item_767: i32| {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(item_767);
            w.varint(0);
            w.varint(0);
            w.data
        };
        let plain_clipboard = make_plain(2001);
        let plain_filter = make_plain(2002);

        let mut rich_clipboard = Writer::new();
        rich_clipboard.varint(1);
        rich_clipboard.varint(2001);
        rich_clipboard.varint(1); // added
        rich_clipboard.varint(0); // removed
        rich_clipboard.varint(162); // create:clipboard_content
        rich_clipboard.varint(1); // WRITTEN
        rich_clipboard.varint(1); // 1 page
        rich_clipboard.varint(1); // 1 entry
        rich_clipboard.bool(true);
        rich_clipboard.u8(8); // TAG_String "Hi"
        rich_clipboard.u16(2);
        rich_clipboard.bytes(b"Hi");
        rich_clipboard.varint(1); // icon stone
        rich_clipboard.varint(1);
        rich_clipboard.varint(0);
        rich_clipboard.varint(0);
        rich_clipboard.i32(1);
        rich_clipboard.bool(false);
        rich_clipboard.varint(0);
        rich_clipboard.bool(false); // no copiedValues

        let mut rich_filter = Writer::new();
        rich_filter.varint(1);
        rich_filter.varint(2002);
        rich_filter.varint(1);
        rich_filter.varint(0);
        rich_filter.varint(163); // create:filter_items
        rich_filter.varint(2);
        rich_filter.varint(0);
        rich_filter.varint(1);
        rich_filter.varint(1);
        rich_filter.varint(0);
        rich_filter.varint(0);

        let mut cache = ContainerShadowCache::new();
        let make_set_slot = |window_id: i8, slot: i16, raw: &[u8]| {
            let mut w = Writer::new();
            w.i8(window_id);
            w.varint(1);
            w.i16(slot);
            w.bytes(raw);
            w.data
        };
        // Seed container 0 with stale plain clipboard (slot 37) and plain filters (slots 40, 43).
        translate_container_set_slot_767_to_777(&make_set_slot(0, 37, &plain_clipboard), &mut cache, &remap, &reg).unwrap();
        translate_container_set_slot_767_to_777(&make_set_slot(0, 40, &plain_filter), &mut cache, &remap, &reg).unwrap();
        translate_container_set_slot_767_to_777(&make_set_slot(0, 43, &plain_filter), &mut cache, &remap, &reg).unwrap();

        // Open a 27-slot chest (63 slots total); trailing 36 map to container 0 slots 9..45.
        let mut chest = Writer::new();
        chest.u8(1);
        chest.varint(2);
        chest.varint(63);
        for idx in 0..63 {
            if idx == 55 {
                // 27 + (37 - 9) = 55 -> hotbar slot 1 (menu 37)
                chest.bytes(&rich_clipboard.data);
            } else if idx == 58 || idx == 61 {
                chest.bytes(&plain_filter);
            } else {
                chest.varint(0);
            }
        }
        chest.varint(0); // carried empty
        translate_container_set_content_767_to_777(&chest.data, &mut cache, &remap, &reg).unwrap();

        // Update hotbar slot 7 (chest slot 61) with component-bearing filter via SET_SLOT, then close chest.
        translate_container_set_slot_767_to_777(&make_set_slot(1, 61, &rich_filter.data), &mut cache, &remap, &reg).unwrap();
        cache.close_container(1);

        assert_eq!(cache.containers[&0][37].raw_767, rich_clipboard.data);
        assert_eq!(cache.containers[&0][43].raw_767, rich_filter.data);

        // Creative move of written clipboard (37 -> 27) retains create:clipboard_content.
        let clip_req = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: cache.containers[&0][37].fingerprint.clone(),
            fallback_767: make_plain(magenta_767),
            raw_777: cache.containers[&0][37].raw_777.clone(),
        };
        assert_eq!(cache.resolve_and_apply_creative_slot(37, None), vec![0]);
        assert_eq!(cache.resolve_and_apply_creative_slot(27, Some(clip_req)), rich_clipboard.data);

        // Creative move of rich filter (43 -> 26) prefers evicted slot 43 over plain filter still in slot 40.
        let filter_req = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: cache.containers[&0][43].fingerprint.clone(),
            fallback_767: make_plain(magenta_767),
            raw_777: cache.containers[&0][43].raw_777.clone(),
        };
        assert_eq!(cache.resolve_and_apply_creative_slot(43, None), vec![0]);
        assert_eq!(cache.resolve_and_apply_creative_slot(26, Some(filter_req)), rich_filter.data);

        // Genuine vanilla magenta_concrete (empty fingerprint) stays vanilla.
        let vanilla_raw = make_plain(magenta_767);
        let mut vanilla_777 = Writer::new();
        vanilla_777.varint(1);
        vanilla_777.varint(magenta_777);
        vanilla_777.varint(0);
        vanilla_777.varint(0);
        let vanilla_req = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: CachedSlot::empty().fingerprint,
            fallback_767: vanilla_raw.clone(),
            raw_777: vanilla_777.data,
        };
        assert_eq!(cache.resolve_and_apply_creative_slot(25, Some(vanilla_req)), vanilla_raw);
    }

    #[test]
    fn server_replacement_does_not_restore_superseded_snapshot_in_creative() {
        let mut remap = RemapTable::new();
        remap.record_item(2010, "sophisticatedbackpacks:backpack".to_string());
        remap.record_data_component_type(85, "sophisticatedcore:storage_uuid".to_string());
        let magenta_777 = vanilla_item_name_to_777("minecraft:magenta_concrete").unwrap();
        let magenta_767 = map_vanilla_item_777_to_767(magenta_777).unwrap();
        let mut reg = BridgeRegistry::new();
        reg.register_extended_item_mapper(
            "sophisticatedbackpacks".into(),
            Arc::new(move |id| {
                Some(crate::api::MappedItem::new(magenta_777).with_lore(vec![id.to_owned()]))
            }),
        );

        let make_backpack = |uuid: u128| {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(2010);
            w.varint(1);
            w.varint(0);
            w.varint(85);
            w.uuid(uuid);
            w.data
        };
        let make_set_slot = |slot: i16, raw: &[u8]| {
            let mut w = Writer::new();
            w.i8(0);
            w.varint(1);
            w.i16(slot);
            w.bytes(raw);
            w.data
        };
        let make_plain_magenta = || {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(magenta_767);
            w.varint(0);
            w.varint(0);
            w.data
        };

        let bp_a = make_backpack(0xAAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA);
        let bp_b = make_backpack(0xBBBB_BBBB_BBBB_BBBB_BBBB_BBBB_BBBB_BBBB);

        let mut cache = ContainerShadowCache::new();
        translate_container_set_slot_767_to_777(&make_set_slot(36, &bp_a), &mut cache, &remap, &reg).unwrap();
        // Authoritative S2C replacement A -> B must NOT leave A in recent_removed_slots.
        translate_container_set_slot_767_to_777(&make_set_slot(36, &bp_b), &mut cache, &remap, &reg).unwrap();
        assert!(cache.recent_removed_slots.is_empty());

        let req_b = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: cache.containers[&0][36].fingerprint.clone(),
            fallback_767: make_plain_magenta(),
            raw_777: cache.containers[&0][36].raw_777.clone(),
        };
        assert_eq!(cache.resolve_and_apply_creative_slot(36, Some(req_b)), bp_b);

        // Even with synthetic identical fingerprints, S2C replacement A -> B must invalidate A.
        let mut synthetic_cache = ContainerShadowCache::new();
        let fp = cache.containers[&0][36].fingerprint.clone();
        let dummy_777 = cache.containers[&0][36].raw_777.clone();
        let entry_a = CachedSlot {
            raw_767: bp_a.clone(),
            raw_777: dummy_777.clone(),
            item_777: Some((magenta_777, 1)),
            fingerprint: fp.clone(),
        };
        let entry_b = CachedSlot {
            raw_767: bp_b.clone(),
            raw_777: dummy_777.clone(),
            item_777: Some((magenta_777, 1)),
            fingerprint: fp.clone(),
        };
        synthetic_cache.set_slot(0, 36, entry_a);
        synthetic_cache.set_slot(0, 36, entry_b);
        let req_syn_b = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: fp,
            fallback_767: make_plain_magenta(),
            raw_777: dummy_777,
        };
        assert_eq!(
            synthetic_cache.resolve_and_apply_creative_slot(36, Some(req_syn_b)),
            bp_b
        );
    }

    #[test]
    fn creative_swap_of_two_backpacks_with_different_storage_uuids_preserves_both() {
        let mut remap = RemapTable::new();
        remap.record_item(2010, "sophisticatedbackpacks:backpack".to_string());
        remap.record_data_component_type(85, "sophisticatedcore:storage_uuid".to_string());
        let magenta_777 = vanilla_item_name_to_777("minecraft:magenta_concrete").unwrap();
        let magenta_767 = map_vanilla_item_777_to_767(magenta_777).unwrap();
        let mut reg = BridgeRegistry::new();
        reg.register_extended_item_mapper(
            "sophisticatedbackpacks".into(),
            Arc::new(move |id| {
                Some(crate::api::MappedItem::new(magenta_777).with_lore(vec![id.to_owned()]))
            }),
        );

        let make_backpack = |uuid: u128| {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(2010);
            w.varint(1);
            w.varint(0);
            w.varint(85);
            w.uuid(uuid);
            w.data
        };
        let make_set_slot = |slot: i16, raw: &[u8]| {
            let mut w = Writer::new();
            w.i8(0);
            w.varint(1);
            w.i16(slot);
            w.bytes(raw);
            w.data
        };
        let make_plain_magenta = || {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(magenta_767);
            w.varint(0);
            w.varint(0);
            w.data
        };

        let bp_a = make_backpack(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let bp_b = make_backpack(0x2222_2222_2222_2222_2222_2222_2222_2222);

        let mut cache = ContainerShadowCache::new();
        translate_container_set_slot_767_to_777(&make_set_slot(10, &bp_a), &mut cache, &remap, &reg).unwrap();
        translate_container_set_slot_767_to_777(&make_set_slot(36, &bp_b), &mut cache, &remap, &reg).unwrap();

        let fp_a = cache.containers[&0][10].fingerprint.clone();
        let fp_b = cache.containers[&0][36].fingerprint.clone();
        assert_ne!(fp_a, fp_b);

        let req_b = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: fp_b.clone(),
            fallback_767: make_plain_magenta(),
            raw_777: cache.containers[&0][36].raw_777.clone(),
        };
        let req_a = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: magenta_777,
            fingerprint: fp_a.clone(),
            fallback_767: make_plain_magenta(),
            raw_777: cache.containers[&0][10].raw_777.clone(),
        };

        // Direct non-empty Creative swap: 10 := B, then 36 := A.
        assert_eq!(cache.resolve_and_apply_creative_slot(10, Some(req_b)), bp_b);
        assert_eq!(cache.resolve_and_apply_creative_slot(36, Some(req_a)), bp_a);
        assert_eq!(cache.containers[&0][10].raw_767, bp_b);
        assert_eq!(cache.containers[&0][36].raw_767, bp_a);

        // Also verify Survival CONTAINER_CLICK swap of A and B preserves both distinct UUIDs.
        let hashes_of = |fp: &item_hash::ComponentFingerprint| -> Vec<(i32, i32)> {
            fp.added.iter().filter_map(|&(id, h)| h.map(|hash| (id, hash))).collect()
        };
        let mut click = Writer::new();
        click.varint(0);
        click.varint(1);
        click.i16(10);
        click.i8(0);
        click.varint(2); // SWAP
        click.varint(2);
        click.i16(10);
        write_hashed_slot(&mut click, Some((magenta_777, 1)), &hashes_of(&fp_a), &[]);
        click.i16(36);
        write_hashed_slot(&mut click, Some((magenta_777, 1)), &hashes_of(&fp_b), &[]);
        write_hashed_slot(&mut click, None, &[], &[]);
        let _ = translate_container_click_777_to_767(&click.data, &mut cache, &remap).unwrap();
        assert_eq!(cache.containers[&0][10].raw_767, bp_a);
        assert_eq!(cache.containers[&0][36].raw_767, bp_b);
    }

    #[test]
    fn legacy_item_mapper_empty_fingerprint_does_not_hijack_vanilla_creative_slot() {
        let mut remap = RemapTable::new();
        remap.record_item(2001, "modx:relic".to_string());
        let stone_777 = vanilla_item_name_to_777("minecraft:stone").unwrap();
        let stone_767 = map_vanilla_item_777_to_767(stone_777).unwrap();
        let mut reg = BridgeRegistry::new();
        reg.register_item_mapper("modx".into(), Arc::new(move |_| Some(stone_777)));

        let mut cache = ContainerShadowCache::new();
        let mut modded_slot = Writer::new();
        modded_slot.i8(0);
        modded_slot.varint(1);
        modded_slot.i16(36);
        modded_slot.varint(1);
        modded_slot.varint(2001);
        modded_slot.varint(0);
        modded_slot.varint(0);
        translate_container_set_slot_767_to_777(&modded_slot.data, &mut cache, &remap, &reg)
            .unwrap();
        assert!(cache.containers[&0][36].fingerprint.is_empty());

        let make_stone = |count: i32, id: i32| {
            let mut w = Writer::new();
            w.varint(count);
            w.varint(id);
            w.varint(0);
            w.varint(0);
            w.data
        };
        // Exact-count match must stay vanilla stone (not modded item 2001).
        let req_1 = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: stone_777,
            fingerprint: CachedSlot::empty().fingerprint,
            fallback_767: make_stone(1, stone_767),
            raw_777: make_stone(1, stone_777),
        };
        assert_eq!(
            cache.resolve_and_apply_creative_slot(37, Some(req_1)),
            make_stone(1, stone_767)
        );
        // Count-rewrite match must also stay vanilla stone.
        let req_4 = item::ParsedDelimitedSlot777 {
            count: 4,
            item_id_777: stone_777,
            fingerprint: CachedSlot::empty().fingerprint,
            fallback_767: make_stone(4, stone_767),
            raw_777: make_stone(4, stone_777),
        };
        assert_eq!(
            cache.resolve_and_apply_creative_slot(38, Some(req_4)),
            make_stone(4, stone_767)
        );
    }

    #[test]
    fn creative_slot_mismatched_unhashed_recipes_uses_requested_fallback() {
        let remap = RemapTable::new();
        let reg = BridgeRegistry::new();
        let book_777 = vanilla_item_name_to_777("minecraft:knowledge_book").unwrap();
        let book_767 = map_vanilla_item_777_to_767(book_777).unwrap();

        let make_recipes_bytes = |recipe: &str| {
            let mut w = Writer::new();
            write_nbt_value(&mut w, &NbtValue::List(vec![NbtValue::String(recipe.to_owned())]));
            w.data
        };
        let make_book_767 = |recipe: &str| {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(book_767);
            w.varint(1);
            w.varint(0);
            w.varint(43); // 767 recipes
            w.bytes(&make_recipes_bytes(recipe));
            w.data
        };
        let make_book_delim_777 = |recipe: &str| {
            let payload = make_recipes_bytes(recipe);
            let mut w = Writer::new();
            w.varint(1);
            w.varint(book_777);
            w.varint(1);
            w.varint(0);
            w.varint(item::id_777::RECIPES);
            w.varint(payload.len() as i32);
            w.bytes(&payload);
            w.data
        };

        let mut cache = ContainerShadowCache::new();
        let mut set_slot = Writer::new();
        set_slot.i8(0);
        set_slot.varint(1);
        set_slot.i16(36);
        set_slot.bytes(&make_book_767("minecraft:torch"));
        translate_container_set_slot_767_to_777(&set_slot.data, &mut cache, &remap, &reg).unwrap();

        let torch_raw = make_book_767("minecraft:torch");
        let lever_raw = make_book_767("minecraft:lever");

        let lever_req = item::parse_delimited_slot_777_to_767(
            &mut Reader::new(&make_book_delim_777("minecraft:lever")),
            &remap,
            &reg,
        )
        .unwrap();
        assert_eq!(cache.resolve_and_apply_creative_slot(37, lever_req), lever_raw);

        let torch_req = item::parse_delimited_slot_777_to_767(
            &mut Reader::new(&make_book_delim_777("minecraft:torch")),
            &remap,
            &reg,
        )
        .unwrap();
        assert_eq!(cache.resolve_and_apply_creative_slot(38, torch_req), torch_raw);
    }

    #[test]
    fn creative_swap_preserves_nested_container_and_lossy_decoder_identities() {
        // Subtest A (Finding #7): nested CONTAINER (52) items differing only in stripped storage_uuid.
        let mut remap = RemapTable::new();
        remap.record_item(2010, "sophisticatedbackpacks:backpack".to_string());
        remap.record_data_component_type(85, "sophisticatedcore:storage_uuid".to_string());
        let magenta_777 = vanilla_item_name_to_777("minecraft:magenta_concrete").unwrap();
        let shulker_777 = vanilla_item_name_to_777("minecraft:shulker_box").unwrap();
        let shulker_767 = map_vanilla_item_777_to_767(shulker_777).unwrap();
        let mut reg = BridgeRegistry::new();
        reg.register_extended_item_mapper(
            "sophisticatedbackpacks".into(),
            Arc::new(move |id| {
                Some(crate::api::MappedItem::new(magenta_777).with_lore(vec![id.to_owned()]))
            }),
        );

        let make_shulker = |uuid: u128| {
            let mut inner = Writer::new();
            inner.varint(1);
            inner.varint(2010);
            inner.varint(1);
            inner.varint(0);
            inner.varint(85);
            inner.uuid(uuid);

            let mut container = Writer::new();
            container.varint(1);
            container.bytes(&inner.data);

            let mut outer = Writer::new();
            outer.varint(1);
            outer.varint(shulker_767);
            outer.varint(1);
            outer.varint(0);
            outer.varint(52); // CONTAINER
            outer.bytes(&container.data);
            outer.data
        };
        let make_set_slot = |slot: i16, raw: &[u8]| {
            let mut w = Writer::new();
            w.i8(0);
            w.varint(1);
            w.i16(slot);
            w.bytes(raw);
            w.data
        };
        let make_plain = |item_767: i32| {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(item_767);
            w.varint(0);
            w.varint(0);
            w.data
        };

        let shulker_a = make_shulker(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let shulker_b = make_shulker(0x2222_2222_2222_2222_2222_2222_2222_2222);

        let mut cache = ContainerShadowCache::new();
        translate_container_set_slot_767_to_777(&make_set_slot(10, &shulker_a), &mut cache, &remap, &reg).unwrap();
        translate_container_set_slot_767_to_777(&make_set_slot(36, &shulker_b), &mut cache, &remap, &reg).unwrap();

        let fp_a = cache.containers[&0][10].fingerprint.clone();
        let fp_b = cache.containers[&0][36].fingerprint.clone();
        assert_ne!(fp_a, fp_b);

        let req_b = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: shulker_777,
            fingerprint: fp_b,
            fallback_767: make_plain(shulker_767),
            raw_777: cache.containers[&0][36].raw_777.clone(),
        };
        let req_a = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: shulker_777,
            fingerprint: fp_a,
            fallback_767: make_plain(shulker_767),
            raw_777: cache.containers[&0][10].raw_777.clone(),
        };
        assert_eq!(cache.resolve_and_apply_creative_slot(10, Some(req_b)), shulker_b);
        assert_eq!(cache.resolve_and_apply_creative_slot(36, Some(req_a)), shulker_a);
        assert_eq!(cache.containers[&0][10].raw_767, shulker_b);
        assert_eq!(cache.containers[&0][36].raw_767, shulker_a);

        // Subtest B (Finding #8): lossy DataComponentDecoder mapping distinct charges to identical output.
        let mut remap_b = RemapTable::new();
        remap_b.record_data_component_type(95, "modx:charge".to_string());
        let mut reg_b = BridgeRegistry::new();
        reg_b.register_data_component_decoder(
            "modx".to_owned(),
            Arc::new(|name, rest| {
                if name == "modx:charge" && rest.len() >= 2 {
                    Some(crate::api::DecodedComponent::translate(
                        2,
                        item::id_777::CUSTOM_MODEL_DATA,
                        vec![0, 0, 0, 0],
                    ))
                } else {
                    None
                }
            }),
        );
        let stone_777 = vanilla_item_name_to_777("minecraft:stone").unwrap();
        let stone_767 = map_vanilla_item_777_to_767(stone_777).unwrap();
        let make_charged = |bytes: [u8; 2]| {
            let mut w = Writer::new();
            w.varint(1);
            w.varint(stone_767);
            w.varint(1);
            w.varint(0);
            w.varint(95);
            w.bytes(&bytes);
            w.data
        };
        let charged_a = make_charged([0x11, 0x22]);
        let charged_b = make_charged([0x33, 0x44]);

        let mut cache_b = ContainerShadowCache::new();
        translate_container_set_slot_767_to_777(&make_set_slot(10, &charged_a), &mut cache_b, &remap_b, &reg_b).unwrap();
        translate_container_set_slot_767_to_777(&make_set_slot(36, &charged_b), &mut cache_b, &remap_b, &reg_b).unwrap();

        let cfp_a = cache_b.containers[&0][10].fingerprint.clone();
        let cfp_b = cache_b.containers[&0][36].fingerprint.clone();
        assert_ne!(cfp_a, cfp_b);

        let creq_b = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: stone_777,
            fingerprint: cfp_b,
            fallback_767: make_plain(stone_767),
            raw_777: cache_b.containers[&0][36].raw_777.clone(),
        };
        let creq_a = item::ParsedDelimitedSlot777 {
            count: 1,
            item_id_777: stone_777,
            fingerprint: cfp_a,
            fallback_767: make_plain(stone_767),
            raw_777: cache_b.containers[&0][10].raw_777.clone(),
        };
        assert_eq!(cache_b.resolve_and_apply_creative_slot(10, Some(creq_b)), charged_b);
        assert_eq!(cache_b.resolve_and_apply_creative_slot(36, Some(creq_a)), charged_a);
        assert_eq!(cache_b.containers[&0][10].raw_767, charged_b);
        assert_eq!(cache_b.containers[&0][36].raw_767, charged_a);
    }

    #[test]
    fn local_menu_and_oversized_stack_counts_behave_correctly() {
        let mut remap = RemapTable::new();
        remap.record_menu(35, "sbp_test:backpack".into());
        let seen_title = std::sync::Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let seen_title_clone = Arc::clone(&seen_title);
        let mut reg = BridgeRegistry::new();
        reg.register_menu_mapper(
            "sbp_test".into(),
            Arc::new(move |ctx| {
                if ctx.resource_id == "sbp_test:backpack" {
                    *seen_title_clone.lock().unwrap() = ctx.title_nbt.map(<[u8]>::to_vec);
                    Some(MappedMenu::handle_locally())
                } else {
                    None
                }
            }),
        );

        let mut open = Writer::new();
        open.varint(5);
        open.varint(35);
        write_nbt_text(&mut open, "My Backpack");
        let outcome =
            translate_open_screen_767_to_777_with_context(&open.data, None, &remap, &reg).unwrap();
        assert_eq!(outcome, OpenScreenOutcome::HandledLocally { container_id: 5 });
        let captured = seen_title.lock().unwrap().clone().expect("title_nbt passed");
        let mut tr = Reader::new(&captured);
        assert_eq!(read_nbt_value(&mut tr).unwrap(), NbtValue::String("My Backpack".into()));

        // B-BRIDGE-07: slot translation and rewrite_slot_count preserve counts up to i32::MAX unclamped.
        let stone_777 = vanilla_item_name_to_777("minecraft:stone").unwrap();
        let stone_767 = map_vanilla_item_777_to_767(stone_777).unwrap();
        for big_count in [100_000i32, i32::MAX] {
            let mut slot_w = Writer::new();
            slot_w.varint(big_count);
            slot_w.varint(stone_767);
            slot_w.varint(0);
            slot_w.varint(0);
            let mut sr = Reader::new(&slot_w.data);
            let mut out = Writer::new();
            let meta = item::translate_slot_767_to_777_with_meta(&mut sr, &mut out, &remap, &reg).unwrap();
            assert!(meta.synced);
            assert_eq!(meta.item_777, Some((stone_777, big_count)));
            let mut out_r = Reader::new(&meta.raw_777);
            assert_eq!(out_r.varint().unwrap(), big_count);
            let rewritten = rewrite_slot_count(&meta.raw_767, i32::MAX).unwrap();
            assert_eq!(Reader::new(&rewritten).varint().unwrap(), i32::MAX);
        }

        // Local container tracking clears cleanly on close and regular open.
        let mut cache = ContainerShadowCache::new();
        cache.open_local_container(5);
        assert!(cache.is_local_container(5));
        assert!(!cache.is_local_container(0));
        cache.open_container(6);
        assert!(!cache.is_local_container(5));
        assert!(!cache.is_local_container(6));
        cache.open_local_container(7);
        assert!(cache.is_local_container(7));
        cache.close_container(7);
        assert!(!cache.is_local_container(7));
    }
}
