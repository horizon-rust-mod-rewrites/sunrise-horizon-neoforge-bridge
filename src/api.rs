//! Public extension API for downstream Sunrise native mods (`nf_serverpassword`,
//! `nf_create`, `sunrise-force-join-neoforge`, etc.).
//!
//! # ABI & Crate-Boundary Discipline
//! Every type exposed from this module is built strictly from Rust `std` primitives
//! (`String`, `Vec<u8>`, `&[u8]`, `[u8; 16]`, `Option`, closures, and simple
//! `#[non_exhaustive]` structs/enums). No third-party crate types cross this boundary,
//! preventing duplicate-crate mismatches when Sunrise links multiple native mods.
//!
//! # Init-Order Safety
//! All registration functions write into a process-wide
//! `OnceLock<RwLock<BridgeRegistry>>`, so downstream mods may register channels,
//! mappers, fallback providers, server matchers, and session hooks in any init order.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

/// Network flow direction for a NeoForge custom payload channel (relative to the server).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChannelFlow {
    /// Client-to-server only (C2S).
    Serverbound,
    /// Server-to-client only (S2C).
    Clientbound,
    /// Both directions (C2S and S2C).
    Bidirectional,
}

impl ChannelFlow {
    /// NeoForge `neoforge:register` / `c:register` flow wire discriminant.
    #[allow(dead_code)]
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Serverbound => "serverbound",
            Self::Clientbound => "clientbound",
            Self::Bidirectional => "bidirectional",
        }
    }
}

/// Declarative specification of a NeoForge Configuration or Play custom channel.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct ChannelSpec {
    /// Namespaced channel identifier (e.g. `"my_mod:sync"`).
    pub id: String,
    /// NeoForge protocol version string negotiated in `c:register` / `neoforge:register` (e.g. `"1"`).
    pub version: String,
    /// Direction of traffic on this channel.
    pub flow: ChannelFlow,
    /// Whether the channel is optional during NeoForge negotiation.
    pub optional: bool,
}

impl ChannelSpec {
    /// Construct a new [`ChannelSpec`].
    pub fn new(
        id: impl Into<String>,
        version: impl Into<String>,
        flow: ChannelFlow,
        optional: bool,
    ) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
            flow,
            optional,
        }
    }
}

/// Outcome returned by a registered Login custom query (`0x04`) handler.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoginQueryResponse {
    /// Answer the server's Login custom query with `understood = true` and the given payload bytes.
    Reply(Vec<u8>),
    /// Decline to handle this query (fall back to the next handler, or `understood = false`).
    NotUnderstood,
    /// Abort the connection and disconnect the client during Login with the given reason message.
    Disconnect(String),
}

/// Outcome returned by a registered Configuration or Play custom payload handler.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PayloadAction {
    /// Payload was fully consumed by the handler; do not forward raw bytes to Sunrise.
    Handled,
    /// Pass the payload along to the Sunrise client as-is.
    PassThrough,
    /// Abort the connection and disconnect the client with the given reason message.
    Disconnect(String),
}

/// Outbound C2S custom payload buffer passed to channel handlers.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PayloadReply {
    outbound: Vec<(String, Vec<u8>)>,
}

impl PayloadReply {
    /// Create an empty reply buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue a C2S custom payload packet to be sent back to the NeoForge server.
    pub fn send(&mut self, channel: &str, data: &[u8]) {
        self.outbound.push((channel.to_owned(), data.to_vec()));
    }

    /// Number of queued outbound payloads.
    pub fn len(&self) -> usize {
        self.outbound.len()
    }

    /// Returns `true` if no outbound payloads have been queued.
    pub fn is_empty(&self) -> bool {
        self.outbound.is_empty()
    }

    /// Consume the buffer and return all queued `(channel, payload_bytes)` pairs.
    pub(crate) fn into_packets(self) -> Vec<(String, Vec<u8>)> {
        self.outbound
    }
}

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

fn next_connection_id() -> u64 {
    NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed)
}

/// Metadata describing an active bridged NeoForge session.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionInfo {
    /// Clean upstream `host:port` of the NeoForge server.
    pub server_address: String,
    /// Player username observed during Login (`ServerHello` / `LoginFinished`).
    pub player_name: String,
    /// Player UUID bytes (big-endian) observed during Login.
    pub player_uuid: [u8; 16],
    /// Monotonically increasing opaque identifier unique per bridged connection.
    pub connection_id: u64,
}

impl SessionInfo {
    /// Construct a new [`SessionInfo`] with a fresh unique `connection_id`.
    pub fn new(
        server_address: impl Into<String>,
        player_name: impl Into<String>,
        player_uuid: [u8; 16],
    ) -> Self {
        Self::with_connection_id(server_address, player_name, player_uuid, next_connection_id())
    }

    /// Construct a new [`SessionInfo`] with an explicit `connection_id`.
    pub fn with_connection_id(
        server_address: impl Into<String>,
        player_name: impl Into<String>,
        player_uuid: [u8; 16],
        connection_id: u64,
    ) -> Self {
        Self {
            server_address: server_address.into(),
            player_name: player_name.into(),
            player_uuid,
            connection_id,
        }
    }
}

/// Context provided to fallback channel probe providers when a NeoForge server
/// rejects channel negotiation during Configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChannelProbeContext {
    /// Clean upstream `host:port` of the server that rejected negotiation.
    pub server_address: String,
    /// Raw disconnect reason text/JSON received from the server.
    pub disconnect_reason: String,
    /// Channels the bridge offered during the failed negotiation attempt.
    pub offered_channels: Vec<ChannelSpec>,
}

impl ChannelProbeContext {
    /// Construct a new [`ChannelProbeContext`].
    pub fn new(
        server_address: impl Into<String>,
        disconnect_reason: impl Into<String>,
        offered_channels: Vec<ChannelSpec>,
    ) -> Self {
        Self {
            server_address: server_address.into(),
            disconnect_reason: disconnect_reason.into(),
            offered_channels,
        }
    }
}

/// Action returned by a 1-to-many Play packet filter ([`PlayPacketFilter`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FilterAction {
    /// Leave the packet unchanged.
    PassThrough,
    /// Drop the packet without sending replacements.
    Drop,
    /// Replace the packet with `packets` (0, 1, or many packets) and optionally emit `replies`
    /// directly back to the opposite direction (e.g. C2S `CONTAINER_CLOSE` when dropping `OPEN_SCREEN`).
    Replace {
        packets: Vec<(i32, Vec<u8>)>,
        replies: Vec<(i32, Vec<u8>)>,
    },
}

impl FilterAction {
    /// Replace the input packet with a single `(packet_id, payload)` pair.
    pub fn replace_one(packet_id: i32, payload: Vec<u8>) -> Self {
        Self::Replace {
            packets: vec![(packet_id, payload)],
            replies: Vec::new(),
        }
    }

    /// Replace the input packet with zero, one, or more `(packet_id, payload)` pairs.
    pub fn replace_many(packets: Vec<(i32, Vec<u8>)>) -> Self {
        Self::Replace {
            packets,
            replies: Vec::new(),
        }
    }

    /// Drop the input packet while sending `replies` back to the sender peer.
    pub fn drop_with_replies(replies: Vec<(i32, Vec<u8>)>) -> Self {
        Self::Replace {
            packets: Vec::new(),
            replies,
        }
    }
}

/// Equipment slot enum matching Sunrise `EquipmentSlot` (`sunrise-core/src/equipment_slot.rs`).
///
/// The bridge converts these variants to the `minecraft:equippable` wire ordinal
/// (`mainhand=0, feet=1, legs=2, chest=3, head=4, offhand=5, body=6, saddle=7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
#[non_exhaustive]
pub enum EquippableSlot {
    MainHand = 0,
    OffHand = 1,
    Feet = 2,
    Legs = 3,
    Chest = 4,
    Head = 5,
    Body = 6,
    Saddle = 7,
}

/// Rich item remap result returned by [`ExtendedItemMapper`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MappedItem {
    /// Target Sunrise `26.3` (`777`) item ID.
    pub item_id: i32,
    /// Optional synthesized `ITEM_NAME` text (only applied if the item lacks `CUSTOM_NAME` and `ITEM_NAME`).
    pub item_name: Option<String>,
    /// Additional plain-text lore lines appended to `LORE` (preserving any existing lore lines).
    pub lore: Vec<String>,
    /// Optional `EQUIPPABLE` slot hint synthesized when the item does not already define one.
    pub equippable_slot: Option<EquippableSlot>,
}

impl MappedItem {
    /// Construct a new [`MappedItem`] targeting `item_id`.
    pub fn new(item_id: i32) -> Self {
        Self {
            item_id,
            item_name: None,
            lore: Vec::new(),
            equippable_slot: None,
        }
    }

    /// Attach a synthesized `ITEM_NAME` hint.
    pub fn with_item_name(mut self, name: impl Into<String>) -> Self {
        self.item_name = Some(name.into());
        self
    }

    /// Append a single lore line.
    pub fn with_lore_line(mut self, line: impl Into<String>) -> Self {
        self.lore.push(line.into());
        self
    }

    /// Append multiple lore lines.
    pub fn with_lore(mut self, lines: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.lore.extend(lines.into_iter().map(Into::into));
        self
    }

    /// Attach a synthesized `EQUIPPABLE` slot hint.
    pub fn with_equippable_slot(mut self, slot: EquippableSlot) -> Self {
        self.equippable_slot = Some(slot);
        self
    }
}

/// Context passed to [`ContextualBlockMapper`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockMapContext<'a> {
    /// Original `"namespace:path"` block identifier.
    pub resource_id: &'a str,
    /// Raw `767` wire block state ID.
    pub raw_state_id: u32,
    /// Zero-based state offset within the block when known from block state counting.
    pub state_offset: Option<u32>,
    /// Total state count for this block when known from block state counting.
    pub state_count: Option<u32>,
    /// Optional block-state properties (e.g. `("waterlogged", "true")`, `("facing", "north")`).
    pub properties: &'a [(String, String)],
}

/// Property definition for a modded block state used to compute state counts and decode
/// mixed-radix `state_offset` values into [`BlockMapContext::properties`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockStatePropertyDef {
    /// Block-state property name (e.g. `"facing"`, `"waterlogged"`, `"type"`).
    pub name: String,
    /// Ordered allowed values matching Minecraft's `StateDefinition` registration order
    /// (first property varies slowest, last property varies fastest).
    pub values: Vec<String>,
}

impl BlockStatePropertyDef {
    /// Construct a new block-state property definition.
    pub fn new(
        name: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            name: name.into(),
            values: values.into_iter().map(Into::into).collect(),
        }
    }
}

/// Context passed to [`BlockEntityTranslator`] for `BLOCK_ENTITY_DATA` and chunk-load block entities.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockEntityContext<'a> {
    /// Original `"namespace:path"` block entity type identifier (or `"unknown:block_entity_<id>"`).
    pub resource_id: &'a str,
    /// Raw `767` wire `minecraft:block_entity_type` ID.
    pub wire_type_id: i32,
    /// World block position `(x, y, z)`.
    pub position: (i32, i32, i32),
    /// Unnamed-root `767` network NBT bytes.
    pub raw_nbt: &'a [u8],
    /// Active session metadata when invoked during Play packet translation.
    pub session: Option<&'a SessionInfo>,
}

/// Translated Sunrise `26.3` (`777`) block entity returned by a [`BlockEntityTranslator`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TranslatedBlockEntity {
    /// Target `777` `minecraft:block_entity_type` ID.
    pub type_id_777: i32,
    /// Unnamed-root `777` network NBT compound bytes (empty slice encodes an empty compound).
    pub nbt_777: Vec<u8>,
}

impl TranslatedBlockEntity {
    /// Construct a new [`TranslatedBlockEntity`].
    pub fn new(type_id_777: i32, nbt_777: Vec<u8>) -> Self {
        Self {
            type_id_777,
            nbt_777,
        }
    }
}

/// Context passed to [`MenuMapper`] for `OPEN_SCREEN` and `neoforge:advanced_open_screen`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MenuMapContext<'a> {
    /// Original `"namespace:path"` menu type identifier (or `"unknown:menu_<id>"`).
    pub resource_id: &'a str,
    /// Raw `767` wire `minecraft:menu` ID.
    pub menu_id_767: i32,
    /// Container window ID.
    pub container_id: i32,
    /// Optional extra payload bytes from `neoforge:advanced_open_screen` (`None` for vanilla `OPEN_SCREEN`).
    pub extra_data: Option<&'a [u8]>,
    /// Optional unnamed-root `777` network NBT `Component` bytes of the screen title.
    pub title_nbt: Option<&'a [u8]>,
    /// Active session metadata when invoked during Play packet translation.
    pub session: Option<&'a SessionInfo>,
}

/// Translated Sunrise `26.3` (`777`) menu mapping returned by a [`MenuMapper`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MappedMenu {
    /// Target `777` `minecraft:menu` ID (unused when `handle_locally` is `true`).
    pub menu_id_777: i32,
    /// Optional plain-text title replacing the server-supplied screen title.
    pub title_override: Option<String>,
    /// When `true`, claim this `window_id` for a mod-owned custom screen without forwarding
    /// vanilla `OPEN_SCREEN` or auto-sending C2S `CONTAINER_CLOSE`.
    pub handle_locally: bool,
}

impl MappedMenu {
    /// Construct a new [`MappedMenu`] targeting `menu_id_777`.
    pub fn new(menu_id_777: i32) -> Self {
        Self {
            menu_id_777,
            title_override: None,
            handle_locally: false,
        }
    }

    /// Claim this menu window for local handling by a mod-owned custom screen.
    pub fn handle_locally() -> Self {
        Self {
            menu_id_777: -1,
            title_override: None,
            handle_locally: true,
        }
    }

    /// Replace the screen title with plain text `title`.
    pub fn with_title_override(mut self, title: impl Into<String>) -> Self {
        self.title_override = Some(title.into());
        self
    }
}

/// Built-in or dynamically synced `767` registry categories exposed to read-only session lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RegistryKind {
    Block,
    Item,
    EntityType,
    Fluid,
    BlockEntityType,
    Menu,
    DataComponentType,
    ParticleType,
    SoundEvent,
    MobEffect,
    Potion,
    Enchantment,
    JukeboxSong,
}

/// Result of translating a single `ItemStack` slot between `767` and `777`/`779` wire formats.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TranslatedSlotBytes {
    /// Encoded destination slot bytes.
    pub bytes: Vec<u8>,
    /// Number of bytes consumed from the input buffer.
    pub consumed: usize,
    /// `true` when the input buffer remained aligned at the next slot boundary.
    pub synced: bool,
}

/// A single encoded Sunrise `26.3` (`777`) `SynchedEntityData` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntityMetadataEntry777 {
    /// Accessor index (`0..=254`; `0xFF` is reserved as the end-of-data sentinel).
    pub index: u8,
    /// `777` `EntityDataSerializers` ID.
    pub serializer_id: i32,
    /// Serialized `777` entry value bytes (excluding index and serializer ID header).
    pub value: Vec<u8>,
}

impl EntityMetadataEntry777 {
    /// Construct a new encoded `777` entity metadata entry.
    pub fn new(index: u8, serializer_id: i32, value: Vec<u8>) -> Self {
        Self {
            index,
            serializer_id,
            value,
        }
    }
}

/// Result returned by an [`EntityDataSerializerDecoder`] for a modded `1.21.1` entity data serializer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodedEntityDataSerializer {
    /// Exact number of wire bytes consumed from the serializer value slice.
    pub consumed: usize,
    /// Zero or more translated Sunrise `26.3` (`777`) metadata entries to emit.
    pub translated: Vec<EntityMetadataEntry777>,
}

impl DecodedEntityDataSerializer {
    /// Consume `consumed` bytes without emitting any `777` metadata entry.
    pub fn skip(consumed: usize) -> Self {
        Self {
            consumed,
            translated: Vec::new(),
        }
    }

    /// Consume `consumed` bytes and emit one translated `777` metadata entry.
    pub fn translate(consumed: usize, index: u8, serializer_id: i32, value: Vec<u8>) -> Self {
        Self {
            consumed,
            translated: vec![EntityMetadataEntry777::new(index, serializer_id, value)],
        }
    }

    /// Consume `consumed` bytes and emit multiple translated `777` metadata entries.
    pub fn translate_many(consumed: usize, translated: Vec<EntityMetadataEntry777>) -> Self {
        Self {
            consumed,
            translated,
        }
    }
}

/// Context passed to [`EntityMetadataTranslator`] for each decoded `SET_ENTITY_DATA` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntityMetadataContext<'a> {
    /// Original `"namespace:path"` entity type identifier when known.
    pub entity_resource_id: Option<&'a str>,
    /// Network entity ID.
    pub entity_id: i32,
    /// Raw `767` entity type ID when tracked from `ADD_ENTITY`.
    pub entity_type_767: Option<i32>,
    /// Whether this entity was spawned through a placeholder/modded entity mapping.
    pub is_placeholder: bool,
    /// Raw `767` metadata accessor index.
    pub index_767: u8,
    /// Raw `767` `EntityDataSerializers` ID.
    pub serializer_id_767: i32,
    /// Serializer resource name from `neoforge:frozen_registry`, if recorded.
    pub serializer_name: Option<&'a str>,
    /// Raw `767` wire bytes of this entry's value payload.
    pub raw_value_767: &'a [u8],
    /// Active session metadata when invoked during Play packet translation.
    pub session: Option<&'a SessionInfo>,
}

/// Action returned by an [`EntityMetadataTranslator`] for a decoded `SET_ENTITY_DATA` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EntityMetadataAction {
    /// Keep the bridge's default translated output for this entry.
    Default,
    /// Drop this metadata entry.
    Drop,
    /// Emit zero or more custom `777` metadata entries instead of the default output.
    Replace(Vec<EntityMetadataEntry777>),
}

/// Context passed to [`ContextualEntityMapper`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntityMapContext<'a> {
    /// Original `"namespace:path"` entity type identifier.
    pub resource_id: &'a str,
    /// Active session metadata when invoked during Play packet translation.
    pub session: Option<&'a SessionInfo>,
    /// Network entity ID when invoked for a specific spawned entity.
    pub entity_id: Option<i32>,
    /// Raw `767` numeric entity type ID.
    pub entity_type_767: i32,
}

/// Result returned by a [`DataComponentDecoder`] for a modded `1.21.1` wire data component.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodedComponent {
    /// Exact number of wire bytes consumed from the component payload slice.
    pub consumed: usize,
    /// Zero or more translated Sunrise `26.3` (`777`) `(component_id_777, wire_bytes)` pairs.
    pub translated: Vec<(i32, Vec<u8>)>,
}

impl DecodedComponent {
    /// Consume `consumed` wire bytes without emitting any `777` component.
    pub fn skip(consumed: usize) -> Self {
        Self {
            consumed,
            translated: Vec::new(),
        }
    }

    /// Consume `consumed` wire bytes and emit a single translated `777` component.
    pub fn translate(consumed: usize, id_777: i32, bytes: Vec<u8>) -> Self {
        Self {
            consumed,
            translated: vec![(id_777, bytes)],
        }
    }

    /// Consume `consumed` wire bytes and emit multiple translated `777` components.
    pub fn translate_many(consumed: usize, translated: Vec<(i32, Vec<u8>)>) -> Self {
        Self {
            consumed,
            translated,
        }
    }
}

/// Result returned by a [`ParticleOptionDecoder`] for a modded `1.21.1` particle option payload.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecodedParticle {
    /// Exact number of option bytes consumed from the slice following the particle type ID.
    pub consumed: usize,
    /// Optional encoded Sunrise `26.3` (`777`) `ParticleOptions` replacement (defaults to `poof`).
    pub replacement_777: Option<Vec<u8>>,
}

impl DecodedParticle {
    /// Consume `consumed` bytes and fall back to a parameterless vanilla particle (`poof`).
    pub fn skip(consumed: usize) -> Self {
        Self {
            consumed,
            replacement_777: None,
        }
    }

    /// Consume `consumed` bytes and emit `replacement_777`.
    pub fn replace(consumed: usize, replacement_777: Vec<u8>) -> Self {
        Self {
            consumed,
            replacement_777: Some(replacement_777),
        }
    }
}

/// Strategy for translating Sunrise `777` C2S `INTERACT` into NeoForge `767` entity interaction packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EntityInteractMode {
    /// Emit only `767` `INTERACT` (action `0`). Default for standard mobs, villagers, and vehicles.
    Interact,
    /// Emit only `767` `INTERACT_AT` (action `2`). Default for `minecraft:armor_stand`.
    InteractAt,
    /// Emit `INTERACT_AT` (action `2`) followed by `INTERACT` (action `0`).
    Both,
}

/// Verified Sunrise `26.3` (`777`) vanilla entity type IDs commonly used as placeholders.
///
/// Note on `SET_PASSENGERS`: in Sunrise `814d486`, `Entity.couldAcceptPassenger` returns `false`
/// for [`ARMOR_STAND`], so passengers sent for modded vehicles/seats mapped to `ARMOR_STAND` will
/// not visually attach. Map rideable modded vehicles or seats to [`MINECART`] or [`OAK_BOAT`]
/// instead when passenger rendering is desired.
pub mod entity_placeholders {
    /// `minecraft:armor_stand` (`777`/`779` ID `5`). Does NOT accept passengers in `SET_PASSENGERS`.
    pub const ARMOR_STAND: i32 = 5;
    /// `minecraft:minecart` (`777` ID `86`, `779` ID `88`). Accepts passengers in `SET_PASSENGERS`.
    pub const MINECART: i32 = if crate::target::TARGET.is_horizon_779() {
        88
    } else {
        86
    };
    /// `minecraft:oak_boat` (`777` ID `90`, `779` ID `92`). Accepts passengers in `SET_PASSENGERS`.
    pub const OAK_BOAT: i32 = if crate::target::TARGET.is_horizon_779() {
        92
    } else {
        90
    };
}

/// Bundle of optional session lifecycle hooks for a bridged NeoForge connection.
#[derive(Default, Clone)]
#[non_exhaustive]
pub struct SessionLifecycleHooks {
    pub on_connect: Option<SessionHook>,
    pub on_disconnect: Option<SessionHook>,
    pub on_respawn: Option<SessionHook>,
    pub on_start_configuration: Option<SessionHook>,
}

/// Result of comparing or loading a runtime Sunrise `registries.json` against compiled tables.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegistrySyncReport {
    /// Number of recognized built-in registries inspected.
    pub registries_checked: usize,
    /// Total number of entries whose runtime `protocol_id` differed from the static table.
    pub drifted_entries: usize,
    /// Up to 32 sample descriptions of drifted entries.
    pub drift_samples: Vec<String>,
}

/// Handler invoked for S2C Login custom query (`0x04`) packets on a registered channel.
pub type LoginQueryHandler =
    Arc<dyn Fn(&SessionInfo, &[u8]) -> LoginQueryResponse + Send + Sync + 'static>;

pub type PayloadHandler =
    Arc<dyn Fn(&SessionInfo, &[u8], &mut PayloadReply) -> PayloadAction + Send + Sync + 'static>;
pub type PacketFilter = Arc<dyn Fn(&SessionInfo, &[u8]) -> Option<Vec<u8>> + Send + Sync + 'static>;
pub type PlayPacketFilter =
    Arc<dyn Fn(&SessionInfo, &[u8]) -> FilterAction + Send + Sync + 'static>;
pub type BlockMapper = Arc<dyn Fn(&str) -> Option<u32> + Send + Sync + 'static>;
pub type ContextualBlockMapper =
    Arc<dyn Fn(&BlockMapContext<'_>) -> Option<u32> + Send + Sync + 'static>;
pub type BlockStateCounter = Arc<dyn Fn(&str) -> Option<u32> + Send + Sync + 'static>;
pub type BlockStateSchemaProvider =
    Arc<dyn Fn(&str) -> Option<Vec<BlockStatePropertyDef>> + Send + Sync + 'static>;
pub type BlockStatePropertyResolver =
    Arc<dyn Fn(&str, u32) -> Option<Vec<(String, String)>> + Send + Sync + 'static>;
pub type BlockEntityTranslator =
    Arc<dyn Fn(&BlockEntityContext<'_>) -> Option<TranslatedBlockEntity> + Send + Sync + 'static>;
pub type MenuMapper =
    Arc<dyn Fn(&MenuMapContext<'_>) -> Option<MappedMenu> + Send + Sync + 'static>;
pub type ItemMapper = Arc<dyn Fn(&str) -> Option<i32> + Send + Sync + 'static>;
pub type ExtendedItemMapper = Arc<dyn Fn(&str) -> Option<MappedItem> + Send + Sync + 'static>;
pub type EntityMapper = Arc<dyn Fn(&str) -> Option<i32> + Send + Sync + 'static>;
pub type ContextualEntityMapper =
    Arc<dyn Fn(&EntityMapContext<'_>) -> Option<i32> + Send + Sync + 'static>;
pub type EntityDataSerializerDecoder =
    Arc<dyn Fn(&str, &[u8]) -> Option<DecodedEntityDataSerializer> + Send + Sync + 'static>;
pub type EntityMetadataTranslator =
    Arc<dyn Fn(&EntityMetadataContext<'_>) -> EntityMetadataAction + Send + Sync + 'static>;
pub type DataComponentDecoder =
    Arc<dyn Fn(&str, &[u8]) -> Option<DecodedComponent> + Send + Sync + 'static>;
pub type ParticleOptionDecoder =
    Arc<dyn Fn(&str, &[u8]) -> Option<DecodedParticle> + Send + Sync + 'static>;
pub type CommandArgumentSkipper =
    Arc<dyn Fn(&str, &[u8]) -> Option<usize> + Send + Sync + 'static>;
pub type EntityInteractModeResolver =
    Arc<dyn Fn(&str) -> Option<EntityInteractMode> + Send + Sync + 'static>;
pub type ChannelProbeProvider =
    Arc<dyn Fn(&ChannelProbeContext) -> Vec<ChannelSpec> + Send + Sync + 'static>;
pub type SessionHook = Arc<dyn Fn(&SessionInfo) + Send + Sync + 'static>;
pub type ServerMatcher = Arc<dyn Fn(&str) -> Option<String> + Send + Sync + 'static>;

#[derive(Clone)]
pub(crate) struct RegisteredChannel {
    pub spec: ChannelSpec,
    pub handler: PayloadHandler,
}

#[derive(Clone)]
enum RegisteredPacketFilter {
    Legacy(PacketFilter),
    Multi(PlayPacketFilter),
}

/// Output of running registered 1-to-1 and 1-to-many Play packet filters over one packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FilteredPackets {
    pub packets: Vec<(i32, Vec<u8>)>,
    pub replies: Vec<(i32, Vec<u8>)>,
}

/// Result of resolving an item identifier through extended and legacy mappers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ItemMapResolution {
    pub item: MappedItem,
    pub via_fallback: bool,
}

/// Thread-safe registry holding all registered channels, mappers, decoder hooks,
/// fallback providers, server matchers, and session lifecycle hooks.
#[derive(Default, Clone)]
pub(crate) struct BridgeRegistry {
    login_query_handlers: BTreeMap<String, Vec<LoginQueryHandler>>,
    fallback_login_query_handlers: BTreeMap<String, Vec<LoginQueryHandler>>,
    config_channels: BTreeMap<String, RegisteredChannel>,
    play_channels: BTreeMap<String, RegisteredChannel>,
    clientbound_filters: BTreeMap<i32, Vec<RegisteredPacketFilter>>,
    serverbound_filters: BTreeMap<i32, Vec<RegisteredPacketFilter>>,
    block_mappers: BTreeMap<String, Vec<BlockMapper>>,
    contextual_block_mappers: BTreeMap<String, Vec<ContextualBlockMapper>>,
    block_state_counters: BTreeMap<String, Vec<BlockStateCounter>>,
    block_state_schemas: BTreeMap<String, Vec<BlockStateSchemaProvider>>,
    fallback_block_state_schemas: Vec<BlockStateSchemaProvider>,
    block_state_property_resolvers: BTreeMap<String, Vec<BlockStatePropertyResolver>>,
    fallback_block_state_property_resolvers: Vec<BlockStatePropertyResolver>,
    block_entity_translators: BTreeMap<String, Vec<BlockEntityTranslator>>,
    fallback_block_entity_translators: Vec<BlockEntityTranslator>,
    menu_mappers: BTreeMap<String, Vec<MenuMapper>>,
    fallback_menu_mappers: Vec<MenuMapper>,
    item_mappers: BTreeMap<String, Vec<ItemMapper>>,
    extended_item_mappers: BTreeMap<String, Vec<ExtendedItemMapper>>,
    entity_mappers: BTreeMap<String, Vec<EntityMapper>>,
    contextual_entity_mappers: BTreeMap<String, Vec<ContextualEntityMapper>>,
    entity_data_serializer_decoders: BTreeMap<String, Vec<EntityDataSerializerDecoder>>,
    fallback_entity_data_serializer_decoders: Vec<EntityDataSerializerDecoder>,
    entity_metadata_translators: BTreeMap<String, Vec<EntityMetadataTranslator>>,
    fallback_entity_metadata_translators: Vec<EntityMetadataTranslator>,
    fallback_block_mappers: Vec<BlockMapper>,
    fallback_contextual_block_mappers: Vec<ContextualBlockMapper>,
    fallback_item_mappers: Vec<ItemMapper>,
    fallback_extended_item_mappers: Vec<ExtendedItemMapper>,
    fallback_entity_mappers: Vec<EntityMapper>,
    fallback_contextual_entity_mappers: Vec<ContextualEntityMapper>,
    data_component_decoders: BTreeMap<String, Vec<DataComponentDecoder>>,
    fallback_data_component_decoders: Vec<DataComponentDecoder>,
    particle_option_decoders: BTreeMap<String, Vec<ParticleOptionDecoder>>,
    fallback_particle_option_decoders: Vec<ParticleOptionDecoder>,
    command_argument_skippers: BTreeMap<String, Vec<CommandArgumentSkipper>>,
    fallback_command_argument_skippers: Vec<CommandArgumentSkipper>,
    entity_interact_modes: BTreeMap<String, Vec<EntityInteractModeResolver>>,
    fallback_entity_interact_modes: Vec<EntityInteractModeResolver>,
    channel_probe_providers: Vec<ChannelProbeProvider>,
    session_connect_hooks: Vec<SessionHook>,
    session_disconnect_hooks: Vec<SessionHook>,
    session_respawn_hooks: Vec<SessionHook>,
    session_reconfigure_hooks: Vec<SessionHook>,
    server_matchers: Vec<ServerMatcher>,
}

impl BridgeRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register_login_query_handler(
        &mut self,
        channel: String,
        handler: LoginQueryHandler,
    ) {
        self.login_query_handlers
            .entry(channel)
            .or_default()
            .push(handler);
    }

    pub(crate) fn register_fallback_login_query_handler(
        &mut self,
        channel: String,
        handler: LoginQueryHandler,
    ) {
        self.fallback_login_query_handlers
            .entry(channel)
            .or_default()
            .push(handler);
    }

    pub(crate) fn register_config_channel(&mut self, spec: ChannelSpec, handler: PayloadHandler) {
        self.config_channels
            .insert(spec.id.clone(), RegisteredChannel { spec, handler });
    }

    pub(crate) fn register_play_channel(&mut self, spec: ChannelSpec, handler: PayloadHandler) {
        self.play_channels
            .insert(spec.id.clone(), RegisteredChannel { spec, handler });
    }

    pub(crate) fn register_clientbound_play_filter(&mut self, id: i32, filter: PacketFilter) {
        self.clientbound_filters
            .entry(id)
            .or_default()
            .push(RegisteredPacketFilter::Legacy(filter));
    }

    pub(crate) fn register_clientbound_play_packet_filter(
        &mut self,
        id: i32,
        filter: PlayPacketFilter,
    ) {
        self.clientbound_filters
            .entry(id)
            .or_default()
            .push(RegisteredPacketFilter::Multi(filter));
    }

    pub(crate) fn register_serverbound_play_filter(&mut self, id: i32, filter: PacketFilter) {
        self.serverbound_filters
            .entry(id)
            .or_default()
            .push(RegisteredPacketFilter::Legacy(filter));
    }

    pub(crate) fn register_serverbound_play_packet_filter(
        &mut self,
        id: i32,
        filter: PlayPacketFilter,
    ) {
        self.serverbound_filters
            .entry(id)
            .or_default()
            .push(RegisteredPacketFilter::Multi(filter));
    }

    /// Run legacy and 1-to-many filters for a clientbound `767` Play packet.
    pub(crate) fn filter_clientbound_play_packets(
        &self,
        packet_id: i32,
        session: &SessionInfo,
        payload: &[u8],
    ) -> Option<FilteredPackets> {
        let filters = self.clientbound_filters.get(&packet_id)?;
        Some(run_filters_multi(filters, packet_id, session, payload))
    }

    /// Run legacy and 1-to-many filters for a serverbound `767` Play packet.
    pub(crate) fn filter_serverbound_play_packets(
        &self,
        packet_id: i32,
        session: &SessionInfo,
        payload: &[u8],
    ) -> Option<FilteredPackets> {
        let filters = self.serverbound_filters.get(&packet_id)?;
        Some(run_filters_multi(filters, packet_id, session, payload))
    }

    pub(crate) fn register_block_mapper(&mut self, namespace: String, mapper: BlockMapper) {
        self.block_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_contextual_block_mapper(
        &mut self,
        namespace: String,
        mapper: ContextualBlockMapper,
    ) {
        self.contextual_block_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_block_state_counter(
        &mut self,
        namespace: String,
        counter: BlockStateCounter,
    ) {
        self.block_state_counters
            .entry(namespace)
            .or_default()
            .push(counter);
    }

    pub(crate) fn register_block_state_schema(
        &mut self,
        namespace: String,
        provider: BlockStateSchemaProvider,
    ) {
        self.block_state_schemas
            .entry(namespace)
            .or_default()
            .push(provider);
    }

    pub(crate) fn register_fallback_block_state_schema(
        &mut self,
        provider: BlockStateSchemaProvider,
    ) {
        self.fallback_block_state_schemas.push(provider);
    }

    pub(crate) fn register_block_state_property_resolver(
        &mut self,
        namespace: String,
        resolver: BlockStatePropertyResolver,
    ) {
        self.block_state_property_resolvers
            .entry(namespace)
            .or_default()
            .push(resolver);
    }

    pub(crate) fn register_fallback_block_state_property_resolver(
        &mut self,
        resolver: BlockStatePropertyResolver,
    ) {
        self.fallback_block_state_property_resolvers.push(resolver);
    }

    pub(crate) fn register_block_entity_translator(
        &mut self,
        namespace: String,
        translator: BlockEntityTranslator,
    ) {
        self.block_entity_translators
            .entry(namespace)
            .or_default()
            .push(translator);
    }

    pub(crate) fn register_fallback_block_entity_translator(
        &mut self,
        translator: BlockEntityTranslator,
    ) {
        self.fallback_block_entity_translators.push(translator);
    }

    pub(crate) fn register_menu_mapper(&mut self, namespace: String, mapper: MenuMapper) {
        self.menu_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_fallback_menu_mapper(&mut self, mapper: MenuMapper) {
        self.fallback_menu_mappers.push(mapper);
    }

    pub(crate) fn register_entity_data_serializer_decoder(
        &mut self,
        namespace: String,
        decoder: EntityDataSerializerDecoder,
    ) {
        self.entity_data_serializer_decoders
            .entry(namespace)
            .or_default()
            .push(decoder);
    }

    pub(crate) fn register_fallback_entity_data_serializer_decoder(
        &mut self,
        decoder: EntityDataSerializerDecoder,
    ) {
        self.fallback_entity_data_serializer_decoders.push(decoder);
    }

    pub(crate) fn register_entity_metadata_translator(
        &mut self,
        namespace: String,
        translator: EntityMetadataTranslator,
    ) {
        self.entity_metadata_translators
            .entry(namespace)
            .or_default()
            .push(translator);
    }

    pub(crate) fn register_fallback_entity_metadata_translator(
        &mut self,
        translator: EntityMetadataTranslator,
    ) {
        self.fallback_entity_metadata_translators.push(translator);
    }

    pub(crate) fn register_item_mapper(&mut self, namespace: String, mapper: ItemMapper) {
        self.item_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_extended_item_mapper(
        &mut self,
        namespace: String,
        mapper: ExtendedItemMapper,
    ) {
        self.extended_item_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_entity_mapper(&mut self, namespace: String, mapper: EntityMapper) {
        self.entity_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_contextual_entity_mapper(
        &mut self,
        namespace: String,
        mapper: ContextualEntityMapper,
    ) {
        self.contextual_entity_mappers
            .entry(namespace)
            .or_default()
            .push(mapper);
    }

    pub(crate) fn register_fallback_block_mapper(&mut self, mapper: BlockMapper) {
        self.fallback_block_mappers.push(mapper);
    }

    pub(crate) fn register_fallback_contextual_block_mapper(
        &mut self,
        mapper: ContextualBlockMapper,
    ) {
        self.fallback_contextual_block_mappers.push(mapper);
    }

    pub(crate) fn register_fallback_item_mapper(&mut self, mapper: ItemMapper) {
        self.fallback_item_mappers.push(mapper);
    }

    pub(crate) fn register_fallback_extended_item_mapper(&mut self, mapper: ExtendedItemMapper) {
        self.fallback_extended_item_mappers.push(mapper);
    }

    pub(crate) fn register_fallback_entity_mapper(&mut self, mapper: EntityMapper) {
        self.fallback_entity_mappers.push(mapper);
    }

    pub(crate) fn register_fallback_contextual_entity_mapper(
        &mut self,
        mapper: ContextualEntityMapper,
    ) {
        self.fallback_contextual_entity_mappers.push(mapper);
    }

    pub(crate) fn register_data_component_decoder(
        &mut self,
        namespace: String,
        decoder: DataComponentDecoder,
    ) {
        self.data_component_decoders
            .entry(namespace)
            .or_default()
            .push(decoder);
    }

    pub(crate) fn register_fallback_data_component_decoder(
        &mut self,
        decoder: DataComponentDecoder,
    ) {
        self.fallback_data_component_decoders.push(decoder);
    }

    pub(crate) fn register_particle_option_decoder(
        &mut self,
        namespace: String,
        decoder: ParticleOptionDecoder,
    ) {
        self.particle_option_decoders
            .entry(namespace)
            .or_default()
            .push(decoder);
    }

    pub(crate) fn register_fallback_particle_option_decoder(
        &mut self,
        decoder: ParticleOptionDecoder,
    ) {
        self.fallback_particle_option_decoders.push(decoder);
    }

    pub(crate) fn register_command_argument_skipper(
        &mut self,
        namespace: String,
        skipper: CommandArgumentSkipper,
    ) {
        self.command_argument_skippers
            .entry(namespace)
            .or_default()
            .push(skipper);
    }

    pub(crate) fn register_fallback_command_argument_skipper(
        &mut self,
        skipper: CommandArgumentSkipper,
    ) {
        self.fallback_command_argument_skippers.push(skipper);
    }

    pub(crate) fn register_entity_interact_mode(
        &mut self,
        namespace: String,
        resolver: EntityInteractModeResolver,
    ) {
        self.entity_interact_modes
            .entry(namespace)
            .or_default()
            .push(resolver);
    }

    pub(crate) fn register_fallback_entity_interact_mode(
        &mut self,
        resolver: EntityInteractModeResolver,
    ) {
        self.fallback_entity_interact_modes.push(resolver);
    }

    pub(crate) fn register_channel_probe_provider(&mut self, provider: ChannelProbeProvider) {
        self.channel_probe_providers.push(provider);
    }

    pub(crate) fn register_session_hooks(
        &mut self,
        on_connect: SessionHook,
        on_disconnect: SessionHook,
    ) {
        self.session_connect_hooks.push(on_connect);
        self.session_disconnect_hooks.push(on_disconnect);
    }

    pub(crate) fn register_session_respawn_hook(&mut self, hook: SessionHook) {
        self.session_respawn_hooks.push(hook);
    }

    pub(crate) fn register_session_reconfigure_hook(&mut self, hook: SessionHook) {
        self.session_reconfigure_hooks.push(hook);
    }

    pub(crate) fn register_session_lifecycle_hooks(&mut self, hooks: SessionLifecycleHooks) {
        if let Some(h) = hooks.on_connect {
            self.session_connect_hooks.push(h);
        }
        if let Some(h) = hooks.on_disconnect {
            self.session_disconnect_hooks.push(h);
        }
        if let Some(h) = hooks.on_respawn {
            self.session_respawn_hooks.push(h);
        }
        if let Some(h) = hooks.on_start_configuration {
            self.session_reconfigure_hooks.push(h);
        }
    }

    pub(crate) fn register_server_matcher(&mut self, matcher: ServerMatcher) {
        self.server_matchers.push(matcher);
    }

    pub(crate) fn config_channel_specs(&self) -> Vec<ChannelSpec> {
        self.config_channels
            .values()
            .map(|entry| entry.spec.clone())
            .collect()
    }

    pub(crate) fn play_channel_specs(&self) -> Vec<ChannelSpec> {
        self.play_channels
            .values()
            .map(|entry| entry.spec.clone())
            .collect()
    }

    pub(crate) fn dispatch_login_query(
        &self,
        channel: &str,
        session: &SessionInfo,
        data: &[u8],
    ) -> LoginQueryResponse {
        if let Some(handlers) = self.login_query_handlers.get(channel) {
            for handler in handlers {
                match handler(session, data) {
                    LoginQueryResponse::NotUnderstood => continue,
                    other => return other,
                }
            }
        }
        if let Some(handlers) = self.fallback_login_query_handlers.get(channel) {
            for handler in handlers {
                match handler(session, data) {
                    LoginQueryResponse::NotUnderstood => continue,
                    other => return other,
                }
            }
        }
        LoginQueryResponse::NotUnderstood
    }

    pub(crate) fn dispatch_config_payload(
        &self,
        channel: &str,
        session: &SessionInfo,
        data: &[u8],
        reply: &mut PayloadReply,
    ) -> Option<PayloadAction> {
        let entry = self.config_channels.get(channel)?;
        Some((entry.handler)(session, data, reply))
    }

    pub(crate) fn dispatch_play_payload(
        &self,
        channel: &str,
        session: &SessionInfo,
        data: &[u8],
        reply: &mut PayloadReply,
    ) -> Option<PayloadAction> {
        let entry = self.play_channels.get(channel)?;
        Some((entry.handler)(session, data, reply))
    }

    /// Resolve a modded block identifier (`"namespace:path"`) through namespace-specific
    /// mappers first, falling back to registered fallback mappers only if none claim it.
    #[cfg(test)]
    pub(crate) fn map_block(&self, resource_id: &str) -> Option<u32> {
        let ctx = BlockMapContext {
            resource_id,
            raw_state_id: 0,
            state_offset: None,
            state_count: None,
            properties: &[],
        };
        self.map_block_with_context(&ctx)
    }

    /// Resolve a modded block using contextual metadata:
    /// namespace contextual -> namespace legacy -> fallback contextual -> fallback legacy.
    pub(crate) fn map_block_with_context(&self, ctx: &BlockMapContext<'_>) -> Option<u32> {
        if let Some((ns, _)) = ctx.resource_id.split_once(':') {
            if let Some(mappers) = self.contextual_block_mappers.get(ns) {
                for mapper in mappers {
                    if let Some(mapped) = mapper(ctx) {
                        return Some(mapped);
                    }
                }
            }
            if let Some(mappers) = self.block_mappers.get(ns) {
                for mapper in mappers {
                    if let Some(mapped) = mapper(ctx.resource_id) {
                        return Some(mapped);
                    }
                }
            }
        }
        for fallback in &self.fallback_contextual_block_mappers {
            if let Some(mapped) = fallback(ctx) {
                return Some(mapped);
            }
        }
        for fallback in &self.fallback_block_mappers {
            if let Some(mapped) = fallback(ctx.resource_id) {
                return Some(mapped);
            }
        }
        None
    }

    /// How many block states a modded block (`"namespace:path"`) has on the server, from the
    /// first counter or schema provider that knows the block.
    pub(crate) fn count_block_states(&self, resource_id: &str) -> Option<u32> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(counters) = self.block_state_counters.get(ns) {
                if let Some(count) = counters.iter().find_map(|counter| counter(resource_id)) {
                    return Some(count);
                }
            }
            if let Some(schemas) = self.block_state_schemas.get(ns) {
                if let Some(count) = schemas
                    .iter()
                    .find_map(|provider| provider(resource_id).and_then(|s| block_state_schema_count(&s)))
                {
                    return Some(count);
                }
            }
        }
        self.fallback_block_state_schemas
            .iter()
            .find_map(|provider| provider(resource_id).and_then(|s| block_state_schema_count(&s)))
    }

    /// Resolve block-state `(property, value)` pairs for a modded block offset:
    /// namespace property resolvers -> namespace schemas -> fallback property resolvers -> fallback schemas.
    pub(crate) fn resolve_block_state_properties(
        &self,
        resource_id: &str,
        state_offset: u32,
    ) -> Vec<(String, String)> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(resolvers) = self.block_state_property_resolvers.get(ns) {
                for resolver in resolvers {
                    if let Some(props) = resolver(resource_id, state_offset) {
                        return props;
                    }
                }
            }
            if let Some(schemas) = self.block_state_schemas.get(ns) {
                for provider in schemas {
                    if let Some(props) = provider(resource_id)
                        .and_then(|schema| decode_block_state_schema(&schema, state_offset))
                    {
                        return props;
                    }
                }
            }
        }
        for resolver in &self.fallback_block_state_property_resolvers {
            if let Some(props) = resolver(resource_id, state_offset) {
                return props;
            }
        }
        for provider in &self.fallback_block_state_schemas {
            if let Some(props) = provider(resource_id)
                .and_then(|schema| decode_block_state_schema(&schema, state_offset))
            {
                return props;
            }
        }
        Vec::new()
    }

    /// Invoke namespace-scoped block-entity translators for `ctx.resource_id`.
    pub(crate) fn translate_block_entity_namespace(
        &self,
        ctx: &BlockEntityContext<'_>,
    ) -> Option<TranslatedBlockEntity> {
        let (ns, _) = ctx.resource_id.split_once(':')?;
        let translators = self.block_entity_translators.get(ns)?;
        for translator in translators {
            if let Some(translated) = translator(ctx) {
                return Some(translated);
            }
        }
        None
    }

    /// Invoke fallback block-entity translators when no vanilla or namespace translator handled `ctx`.
    pub(crate) fn translate_block_entity_fallback(
        &self,
        ctx: &BlockEntityContext<'_>,
    ) -> Option<TranslatedBlockEntity> {
        for translator in &self.fallback_block_entity_translators {
            if let Some(translated) = translator(ctx) {
                return Some(translated);
            }
        }
        None
    }

    /// Invoke namespace-scoped menu mappers for `ctx.resource_id`.
    pub(crate) fn map_menu_namespace(&self, ctx: &MenuMapContext<'_>) -> Option<MappedMenu> {
        let (ns, _) = ctx.resource_id.split_once(':')?;
        let mappers = self.menu_mappers.get(ns)?;
        for mapper in mappers {
            if let Some(mapped) = mapper(ctx) {
                return Some(mapped);
            }
        }
        None
    }

    /// Invoke fallback menu mappers when no vanilla or namespace mapper handled `ctx`.
    pub(crate) fn map_menu_fallback(&self, ctx: &MenuMapContext<'_>) -> Option<MappedMenu> {
        for mapper in &self.fallback_menu_mappers {
            if let Some(mapped) = mapper(ctx) {
                return Some(mapped);
            }
        }
        None
    }

    /// Resolve a modded item identifier with full metadata and whether it came from a fallback mapper:
    /// namespace extended -> namespace legacy -> fallback extended -> fallback legacy.
    pub(crate) fn map_item_detailed(&self, resource_id: &str) -> Option<ItemMapResolution> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(mappers) = self.extended_item_mappers.get(ns) {
                for mapper in mappers {
                    if let Some(item) = mapper(resource_id) {
                        return Some(ItemMapResolution {
                            item,
                            via_fallback: false,
                        });
                    }
                }
            }
            if let Some(mappers) = self.item_mappers.get(ns) {
                for mapper in mappers {
                    if let Some(item_id) = mapper(resource_id) {
                        return Some(ItemMapResolution {
                            item: MappedItem::new(item_id),
                            via_fallback: false,
                        });
                    }
                }
            }
        }
        for fallback in &self.fallback_extended_item_mappers {
            if let Some(item) = fallback(resource_id) {
                return Some(ItemMapResolution {
                    item,
                    via_fallback: true,
                });
            }
        }
        for fallback in &self.fallback_item_mappers {
            if let Some(item_id) = fallback(resource_id) {
                return Some(ItemMapResolution {
                    item: MappedItem::new(item_id),
                    via_fallback: true,
                });
            }
        }
        None
    }

    /// Resolve a modded item identifier (`"namespace:path"`) through namespace-specific
    /// mappers first, falling back to registered fallback mappers only if none claim it.
    #[cfg(test)]
    pub(crate) fn map_item(&self, resource_id: &str) -> Option<i32> {
        self.map_item_detailed(resource_id)
            .map(|res| res.item.item_id)
    }

    /// Resolve a modded entity identifier (`"namespace:path"`) through namespace-specific
    /// mappers first, falling back to registered fallback mappers only if none claim it.
    #[cfg(test)]
    pub(crate) fn map_entity(&self, resource_id: &str) -> Option<i32> {
        let ctx = EntityMapContext {
            resource_id,
            session: None,
            entity_id: None,
            entity_type_767: 0,
        };
        self.map_entity_with_context(&ctx)
    }

    /// Resolve a modded entity using contextual metadata:
    /// namespace contextual -> namespace legacy -> fallback contextual -> fallback legacy.
    pub(crate) fn map_entity_with_context(&self, ctx: &EntityMapContext<'_>) -> Option<i32> {
        if let Some((ns, _)) = ctx.resource_id.split_once(':') {
            if let Some(mappers) = self.contextual_entity_mappers.get(ns) {
                for mapper in mappers {
                    if let Some(mapped) = mapper(ctx) {
                        return Some(mapped);
                    }
                }
            }
            if let Some(mappers) = self.entity_mappers.get(ns) {
                for mapper in mappers {
                    if let Some(mapped) = mapper(ctx.resource_id) {
                        return Some(mapped);
                    }
                }
            }
        }
        for fallback in &self.fallback_contextual_entity_mappers {
            if let Some(mapped) = fallback(ctx) {
                return Some(mapped);
            }
        }
        for fallback in &self.fallback_entity_mappers {
            if let Some(mapped) = fallback(ctx.resource_id) {
                return Some(mapped);
            }
        }
        None
    }

    /// Decode or skip a modded `1.21.1` `EntityDataSerializers` payload by `"namespace:path"`.
    pub(crate) fn decode_entity_data_serializer(
        &self,
        resource_id: &str,
        remaining: &[u8],
    ) -> Option<DecodedEntityDataSerializer> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(decoders) = self.entity_data_serializer_decoders.get(ns) {
                for decoder in decoders {
                    if let Some(decoded) = decoder(resource_id, remaining) {
                        return Some(decoded);
                    }
                }
            }
        }
        for fallback in &self.fallback_entity_data_serializer_decoders {
            if let Some(decoded) = fallback(resource_id, remaining) {
                return Some(decoded);
            }
        }
        None
    }

    /// Return whether any entity metadata translator hook is registered.
    pub(crate) fn has_entity_metadata_translators(&self) -> bool {
        !self.entity_metadata_translators.is_empty()
            || !self.fallback_entity_metadata_translators.is_empty()
    }

    /// Invoke entity metadata translators (namespace-scoped first, then fallback) until one
    /// returns a non-[`EntityMetadataAction::Default`] decision.
    pub(crate) fn translate_entity_metadata(
        &self,
        ctx: &EntityMetadataContext<'_>,
    ) -> EntityMetadataAction {
        if let Some((ns, _)) = ctx.entity_resource_id.and_then(|id| id.split_once(':')) {
            if let Some(translators) = self.entity_metadata_translators.get(ns) {
                for translator in translators {
                    let action = translator(ctx);
                    if action != EntityMetadataAction::Default {
                        return action;
                    }
                }
            }
        }
        for fallback in &self.fallback_entity_metadata_translators {
            let action = fallback(ctx);
            if action != EntityMetadataAction::Default {
                return action;
            }
        }
        EntityMetadataAction::Default
    }

    /// Decode or skip a modded `1.21.1` data component payload by `"namespace:path"`.
    pub(crate) fn decode_data_component(
        &self,
        resource_id: &str,
        remaining: &[u8],
    ) -> Option<DecodedComponent> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(decoders) = self.data_component_decoders.get(ns) {
                for decoder in decoders {
                    if let Some(decoded) = decoder(resource_id, remaining) {
                        return Some(decoded);
                    }
                }
            }
        }
        for fallback in &self.fallback_data_component_decoders {
            if let Some(decoded) = fallback(resource_id, remaining) {
                return Some(decoded);
            }
        }
        None
    }

    /// Decode or skip a modded `1.21.1` particle option payload by `"namespace:path"`.
    pub(crate) fn decode_particle_option(
        &self,
        resource_id: &str,
        remaining: &[u8],
    ) -> Option<DecodedParticle> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(decoders) = self.particle_option_decoders.get(ns) {
                for decoder in decoders {
                    if let Some(decoded) = decoder(resource_id, remaining) {
                        return Some(decoded);
                    }
                }
            }
        }
        for fallback in &self.fallback_particle_option_decoders {
            if let Some(decoded) = fallback(resource_id, remaining) {
                return Some(decoded);
            }
        }
        None
    }

    /// Skip the property bytes of a modded `1.21.1` Brigadier command argument parser.
    pub(crate) fn skip_command_argument(
        &self,
        resource_id: &str,
        remaining: &[u8],
    ) -> Option<usize> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(skippers) = self.command_argument_skippers.get(ns) {
                for skipper in skippers {
                    if let Some(consumed) = skipper(resource_id, remaining) {
                        return Some(consumed);
                    }
                }
            }
        }
        for fallback in &self.fallback_command_argument_skippers {
            if let Some(consumed) = fallback(resource_id, remaining) {
                return Some(consumed);
            }
        }
        None
    }

    /// Resolve how C2S `INTERACT` should be emitted for `resource_id`.
    pub(crate) fn resolve_entity_interact_mode(
        &self,
        resource_id: &str,
    ) -> Option<EntityInteractMode> {
        if let Some((ns, _)) = resource_id.split_once(':') {
            if let Some(resolvers) = self.entity_interact_modes.get(ns) {
                for resolver in resolvers {
                    if let Some(mode) = resolver(resource_id) {
                        return Some(mode);
                    }
                }
            }
        }
        for fallback in &self.fallback_entity_interact_modes {
            if let Some(mode) = fallback(resource_id) {
                return Some(mode);
            }
        }
        None
    }

    /// Query all registered fallback channel probe providers after a negotiation rejection,
    /// deduplicating returned channels by `id` while preserving provider registration order.
    pub(crate) fn probe_channels(&self, ctx: &ChannelProbeContext) -> Vec<ChannelSpec> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for provider in &self.channel_probe_providers {
            for spec in provider(ctx) {
                if seen.insert(spec.id.clone()) {
                    out.push(spec);
                }
            }
        }
        out
    }

    pub(crate) fn match_server(&self, raw_address: &str) -> Option<String> {
        for matcher in &self.server_matchers {
            if let Some(upstream) = matcher(raw_address) {
                return Some(upstream);
            }
        }
        None
    }

    pub(crate) fn connect_hooks(&self) -> Vec<SessionHook> {
        self.session_connect_hooks.clone()
    }

    pub(crate) fn disconnect_hooks(&self) -> Vec<SessionHook> {
        self.session_disconnect_hooks.clone()
    }

    pub(crate) fn respawn_hooks(&self) -> Vec<SessionHook> {
        self.session_respawn_hooks.clone()
    }

    pub(crate) fn start_configuration_hooks(&self) -> Vec<SessionHook> {
        self.session_reconfigure_hooks.clone()
    }

    #[cfg(test)]
    pub(crate) fn fire_on_connect(&self, session: &SessionInfo) {
        for hook in &self.session_connect_hooks {
            hook(session);
        }
    }

    #[cfg(test)]
    pub(crate) fn fire_on_disconnect(&self, session: &SessionInfo) {
        for hook in &self.session_disconnect_hooks {
            hook(session);
        }
    }

    #[cfg(test)]
    pub(crate) fn fire_on_respawn(&self, session: &SessionInfo) {
        for hook in &self.session_respawn_hooks {
            hook(session);
        }
    }

    #[cfg(test)]
    pub(crate) fn fire_on_start_configuration(&self, session: &SessionInfo) {
        for hook in &self.session_reconfigure_hooks {
            hook(session);
        }
    }
}

fn block_state_schema_count(schema: &[BlockStatePropertyDef]) -> Option<u32> {
    let mut total = 1u32;
    for prop in schema {
        let len = u32::try_from(prop.values.len()).ok()?;
        if len == 0 {
            return None;
        }
        total = total.checked_mul(len)?;
    }
    Some(total)
}

/// Decode a zero-based `state_offset` using Minecraft's `StateDefinition` mixed-radix order
/// (first property varies slowest, last property varies fastest).
fn decode_block_state_schema(
    schema: &[BlockStatePropertyDef],
    offset: u32,
) -> Option<Vec<(String, String)>> {
    let mut rem = offset;
    let mut out = vec![(String::new(), String::new()); schema.len()];
    for (idx, prop) in schema.iter().enumerate().rev() {
        let radix = u32::try_from(prop.values.len()).ok()?;
        if radix == 0 {
            return None;
        }
        let val_idx = (rem % radix) as usize;
        rem /= radix;
        out[idx] = (prop.name.clone(), prop.values[val_idx].clone());
    }
    (rem == 0).then_some(out)
}

/// Each filter runs in registration order over all current packets matching `target_id`.
fn run_filters_multi(
    filters: &[RegisteredPacketFilter],
    target_id: i32,
    session: &SessionInfo,
    payload: &[u8],
) -> FilteredPackets {
    let mut packets = vec![(target_id, payload.to_vec())];
    let mut replies = Vec::new();
    for filter in filters {
        let mut next_packets = Vec::with_capacity(packets.len());
        for (pkt_id, pkt_payload) in packets {
            if pkt_id != target_id {
                next_packets.push((pkt_id, pkt_payload));
                continue;
            }
            match filter {
                RegisteredPacketFilter::Legacy(f) => {
                    if let Some(replaced) = f(session, &pkt_payload) {
                        next_packets.push((pkt_id, replaced));
                    } else {
                        next_packets.push((pkt_id, pkt_payload));
                    }
                }
                RegisteredPacketFilter::Multi(f) => match f(session, &pkt_payload) {
                    FilterAction::PassThrough => next_packets.push((pkt_id, pkt_payload)),
                    FilterAction::Drop => {}
                    FilterAction::Replace {
                        packets: repl,
                        replies: rep,
                    } => {
                        next_packets.extend(repl);
                        replies.extend(rep);
                    }
                },
            }
        }
        packets = next_packets;
    }
    FilteredPackets { packets, replies }
}

static REGISTRY: OnceLock<RwLock<Arc<BridgeRegistry>>> = OnceLock::new();

fn registry_lock() -> &'static RwLock<Arc<BridgeRegistry>> {
    REGISTRY.get_or_init(|| RwLock::new(Arc::new(BridgeRegistry::new())))
}

/// Return a lock-free snapshot of the current global [`BridgeRegistry`].
///
/// Cloning the outer `Arc` lets packet pumps and hook dispatch run without holding
/// the registry `RwLock`, preventing re-entrant deadlocks if a hook invokes bridge APIs.
pub(crate) fn global_registry_snapshot() -> Arc<BridgeRegistry> {
    match registry_lock().read() {
        Ok(guard) => Arc::clone(&guard),
        Err(poisoned) => Arc::clone(&poisoned.into_inner()),
    }
}

fn with_registry_mut(f: impl FnOnce(&mut BridgeRegistry)) {
    if let Ok(mut guard) = registry_lock().write() {
        f(Arc::make_mut(&mut guard));
    }
}

/// Register a Login-phase custom query (`ClientboundCustomQueryPacket`, `0x04`) handler
/// for a specific channel identifier (e.g. `"automodpack:connect"`).
///
/// Primary handlers run before fallback handlers registered via
/// [`register_fallback_login_query_handler`]. Returning [`LoginQueryResponse::NotUnderstood`]
/// allows subsequent handlers to inspect the query; if no handler claims it, the bridge
/// replies with `understood = false`.
pub fn register_login_query_handler<F>(channel: impl Into<String>, handler: F)
where
    F: Fn(&SessionInfo, &[u8]) -> LoginQueryResponse + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_login_query_handler(channel.into(), Arc::new(handler));
    });
}

/// Register a fallback Login-phase custom query (`0x04`) handler for a specific channel
/// identifier. Invoked only when no primary handler registered via
/// [`register_login_query_handler`] claims the query.
pub fn register_fallback_login_query_handler<F>(channel: impl Into<String>, handler: F)
where
    F: Fn(&SessionInfo, &[u8]) -> LoginQueryResponse + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_login_query_handler(channel.into(), Arc::new(handler));
    });
}

/// Register a NeoForge Configuration-phase custom channel and its payload handler.
pub fn register_config_channel<F>(spec: ChannelSpec, handler: F)
where
    F: Fn(&SessionInfo, &[u8], &mut PayloadReply) -> PayloadAction + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_config_channel(spec, Arc::new(handler));
    });
}

/// Register a NeoForge Play-phase custom channel and its payload handler.
pub fn register_play_channel<F>(spec: ChannelSpec, handler: F)
where
    F: Fn(&SessionInfo, &[u8], &mut PayloadReply) -> PayloadAction + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_play_channel(spec, Arc::new(handler));
    });
}

/// Register a filter for one clientbound vanilla Play packet, by its 1.21.1 (767) packet ID.
///
/// The filter sees the 767 payload as the server sent it, before the bridge translates it, so it
/// also sees fields that a mod on the server added. Return `Some` to replace the payload (still in
/// the 767 format) or `None` to leave it. Filters run on the connection's network thread, in
/// registration order, and must not register anything themselves.
///
/// Phase-control `START_CONFIGURATION` packets bypass filters and cannot be dropped, altered, or
/// synthesized by filters on other packet IDs.
pub fn register_clientbound_play_filter<F>(packet_id: i32, filter: F)
where
    F: Fn(&SessionInfo, &[u8]) -> Option<Vec<u8>> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_clientbound_play_filter(packet_id, Arc::new(filter));
    });
}

/// Register a 1-to-many filter for one clientbound vanilla Play packet (`767` ID).
///
/// Returning [`FilterAction::Replace`] can emit zero, one, or more packets to translate and
/// optional C2S `replies` sent back to the server. Phase-control `START_CONFIGURATION` packets
/// bypass filters and cannot be dropped or synthesized; server-received `RESPAWN` still fires
/// respawn hooks even if dropped, while filter-synthesized `RESPAWN` packets do not.
pub fn register_clientbound_play_packet_filter<F>(packet_id: i32, filter: F)
where
    F: Fn(&SessionInfo, &[u8]) -> FilterAction + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_clientbound_play_packet_filter(packet_id, Arc::new(filter));
    });
}

/// Register a filter for one serverbound vanilla Play packet, by its 1.21.1 (767) packet ID.
///
/// The filter sees the 767 payload after the bridge has translated it, just before it is sent.
/// Phase-control `CONFIGURATION_ACKNOWLEDGED` packets bypass filters so the client/server
/// state transition stays synchronized. Otherwise it works like [`register_clientbound_play_filter`].
pub fn register_serverbound_play_filter<F>(packet_id: i32, filter: F)
where
    F: Fn(&SessionInfo, &[u8]) -> Option<Vec<u8>> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_serverbound_play_filter(packet_id, Arc::new(filter));
    });
}

/// Register a 1-to-many filter for one serverbound vanilla Play packet (`767` ID).
///
/// Phase-control `CONFIGURATION_ACKNOWLEDGED` packets bypass filters so the client/server
/// state transition stays synchronized.
pub fn register_serverbound_play_packet_filter<F>(packet_id: i32, filter: F)
where
    F: Fn(&SessionInfo, &[u8]) -> FilterAction + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_serverbound_play_packet_filter(packet_id, Arc::new(filter));
    });
}

/// Register a namespace-scoped block mapper (`"namespace:block"` -> Sunrise 26.3 block state ID).
pub fn register_block_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&str) -> Option<u32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_block_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a namespace-scoped contextual block mapper receiving [`BlockMapContext`].
pub fn register_contextual_block_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&BlockMapContext<'_>) -> Option<u32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_contextual_block_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a namespace-scoped block state counter (`"namespace:block"` -> number of block states
/// the block has on the 1.21.1 server, the product of the sizes of its properties).
///
/// NeoForge numbers block states block by block in registry order, but only sends the names of the
/// blocks. A block that no counter knows is taken to have one state. If it has more, the names of
/// all modded blocks after it are wrong, so count every block of the namespace.
pub fn register_block_state_counter<F>(namespace: impl Into<String>, counter: F)
where
    F: Fn(&str) -> Option<u32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_block_state_counter(namespace.into(), Arc::new(counter));
    });
}

/// Register a namespace-scoped block-state property schema provider used to compute state counts
/// and decode `state_offset` values into [`BlockMapContext::properties`].
pub fn register_block_state_schema<F>(namespace: impl Into<String>, provider: F)
where
    F: Fn(&str) -> Option<Vec<BlockStatePropertyDef>> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_block_state_schema(namespace.into(), Arc::new(provider));
    });
}

/// Register a fallback block-state property schema provider.
pub fn register_fallback_block_state_schema<F>(provider: F)
where
    F: Fn(&str) -> Option<Vec<BlockStatePropertyDef>> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_block_state_schema(Arc::new(provider));
    });
}

/// Register a namespace-scoped resolver converting `(resource_id, state_offset)` into
/// [`BlockMapContext::properties`].
pub fn register_block_state_property_resolver<F>(namespace: impl Into<String>, resolver: F)
where
    F: Fn(&str, u32) -> Option<Vec<(String, String)>> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_block_state_property_resolver(namespace.into(), Arc::new(resolver));
    });
}

/// Register a fallback resolver converting `(resource_id, state_offset)` into
/// [`BlockMapContext::properties`].
pub fn register_fallback_block_state_property_resolver<F>(resolver: F)
where
    F: Fn(&str, u32) -> Option<Vec<(String, String)>> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_block_state_property_resolver(Arc::new(resolver));
    });
}

/// Register a namespace-scoped block-entity NBT translator invoked for `BLOCK_ENTITY_DATA`
/// and chunk-load block entities.
pub fn register_block_entity_translator<F>(namespace: impl Into<String>, translator: F)
where
    F: Fn(&BlockEntityContext<'_>) -> Option<TranslatedBlockEntity> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_block_entity_translator(namespace.into(), Arc::new(translator));
    });
}

/// Register a fallback block-entity NBT translator invoked only when no vanilla mapping or
/// namespace-scoped translator handled the block entity.
pub fn register_fallback_block_entity_translator<F>(translator: F)
where
    F: Fn(&BlockEntityContext<'_>) -> Option<TranslatedBlockEntity> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_block_entity_translator(Arc::new(translator));
    });
}

/// Register a namespace-scoped menu mapper invoked for `OPEN_SCREEN` and
/// `neoforge:advanced_open_screen`.
pub fn register_menu_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&MenuMapContext<'_>) -> Option<MappedMenu> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_menu_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a fallback menu mapper invoked only when no vanilla mapping or namespace-scoped
/// mapper handled the menu.
pub fn register_fallback_menu_mapper<F>(mapper: F)
where
    F: Fn(&MenuMapContext<'_>) -> Option<MappedMenu> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_menu_mapper(Arc::new(mapper));
    });
}

/// Register a namespace-scoped `1.21.1` `EntityDataSerializers` decoder/skipper hook so modded
/// serializers do not truncate trailing vanilla metadata entries.
pub fn register_entity_data_serializer_decoder<F>(namespace: impl Into<String>, decoder: F)
where
    F: Fn(&str, &[u8]) -> Option<DecodedEntityDataSerializer> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_entity_data_serializer_decoder(namespace.into(), Arc::new(decoder));
    });
}

/// Register a fallback `1.21.1` `EntityDataSerializers` decoder/skipper hook.
pub fn register_fallback_entity_data_serializer_decoder<F>(decoder: F)
where
    F: Fn(&str, &[u8]) -> Option<DecodedEntityDataSerializer> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_entity_data_serializer_decoder(Arc::new(decoder));
    });
}

/// Register a namespace-scoped typed `SET_ENTITY_DATA` metadata translator hook.
pub fn register_entity_metadata_translator<F>(namespace: impl Into<String>, translator: F)
where
    F: Fn(&EntityMetadataContext<'_>) -> EntityMetadataAction + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_entity_metadata_translator(namespace.into(), Arc::new(translator));
    });
}

/// Register a fallback typed `SET_ENTITY_DATA` metadata translator hook.
pub fn register_fallback_entity_metadata_translator<F>(translator: F)
where
    F: Fn(&EntityMetadataContext<'_>) -> EntityMetadataAction + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_entity_metadata_translator(Arc::new(translator));
    });
}

/// Register a namespace-scoped item mapper (`"namespace:item"` -> Sunrise 26.3 item ID).
pub fn register_item_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&str) -> Option<i32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_item_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a namespace-scoped extended item mapper returning [`MappedItem`].
pub fn register_extended_item_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&str) -> Option<MappedItem> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_extended_item_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a namespace-scoped entity mapper (`"namespace:entity"` -> Sunrise 26.3 entity type ID).
pub fn register_entity_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&str) -> Option<i32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_entity_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a namespace-scoped contextual entity mapper receiving [`EntityMapContext`].
pub fn register_contextual_entity_mapper<F>(namespace: impl Into<String>, mapper: F)
where
    F: Fn(&EntityMapContext<'_>) -> Option<i32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_contextual_entity_mapper(namespace.into(), Arc::new(mapper));
    });
}

/// Register a namespace-scoped `1.21.1` data-component decoder/skipper hook.
pub fn register_data_component_decoder<F>(namespace: impl Into<String>, decoder: F)
where
    F: Fn(&str, &[u8]) -> Option<DecodedComponent> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_data_component_decoder(namespace.into(), Arc::new(decoder));
    });
}

/// Register a fallback `1.21.1` data-component decoder/skipper hook.
pub fn register_fallback_data_component_decoder<F>(decoder: F)
where
    F: Fn(&str, &[u8]) -> Option<DecodedComponent> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_data_component_decoder(Arc::new(decoder));
    });
}

/// Register a namespace-scoped `1.21.1` particle-option decoder/skipper hook.
pub fn register_particle_option_decoder<F>(namespace: impl Into<String>, decoder: F)
where
    F: Fn(&str, &[u8]) -> Option<DecodedParticle> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_particle_option_decoder(namespace.into(), Arc::new(decoder));
    });
}

/// Register a fallback `1.21.1` particle-option decoder/skipper hook.
pub fn register_fallback_particle_option_decoder<F>(decoder: F)
where
    F: Fn(&str, &[u8]) -> Option<DecodedParticle> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_particle_option_decoder(Arc::new(decoder));
    });
}

/// Register a namespace-scoped `1.21.1` Brigadier command-argument property skipper hook.
pub fn register_command_argument_skipper<F>(namespace: impl Into<String>, skipper: F)
where
    F: Fn(&str, &[u8]) -> Option<usize> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_command_argument_skipper(namespace.into(), Arc::new(skipper));
    });
}

/// Register a fallback `1.21.1` Brigadier command-argument property skipper hook.
pub fn register_fallback_command_argument_skipper<F>(skipper: F)
where
    F: Fn(&str, &[u8]) -> Option<usize> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_command_argument_skipper(Arc::new(skipper));
    });
}

/// Register a namespace-scoped resolver controlling C2S `INTERACT` vs `INTERACT_AT` emission.
pub fn register_entity_interact_mode<F>(namespace: impl Into<String>, resolver: F)
where
    F: Fn(&str) -> Option<EntityInteractMode> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_entity_interact_mode(namespace.into(), Arc::new(resolver));
    });
}

/// Register a fallback resolver controlling C2S `INTERACT` vs `INTERACT_AT` emission.
pub fn register_fallback_entity_interact_mode<F>(resolver: F)
where
    F: Fn(&str) -> Option<EntityInteractMode> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_entity_interact_mode(Arc::new(resolver));
    });
}

/// Register a fallback channel probe provider invoked when a server rejects NeoForge
/// channel negotiation with missing/mismatched channels.
pub fn register_channel_probe_provider<F>(provider: F)
where
    F: Fn(&ChannelProbeContext) -> Vec<ChannelSpec> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_channel_probe_provider(Arc::new(provider));
    });
}

/// Register a fallback block mapper invoked only when no namespace-specific mapper claims
/// an unknown modded block identifier.
pub fn register_fallback_block_mapper<F>(mapper: F)
where
    F: Fn(&str) -> Option<u32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_block_mapper(Arc::new(mapper));
    });
}

/// Register a fallback contextual block mapper receiving [`BlockMapContext`].
pub fn register_fallback_contextual_block_mapper<F>(mapper: F)
where
    F: Fn(&BlockMapContext<'_>) -> Option<u32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_contextual_block_mapper(Arc::new(mapper));
    });
}

/// Register a fallback item mapper invoked only when no namespace-specific mapper claims
/// an unknown modded item identifier.
pub fn register_fallback_item_mapper<F>(mapper: F)
where
    F: Fn(&str) -> Option<i32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_item_mapper(Arc::new(mapper));
    });
}

/// Register a fallback extended item mapper returning [`MappedItem`].
pub fn register_fallback_extended_item_mapper<F>(mapper: F)
where
    F: Fn(&str) -> Option<MappedItem> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_extended_item_mapper(Arc::new(mapper));
    });
}

/// Register a fallback entity mapper invoked only when no namespace-specific mapper claims
/// an unknown modded entity identifier.
pub fn register_fallback_entity_mapper<F>(mapper: F)
where
    F: Fn(&str) -> Option<i32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_entity_mapper(Arc::new(mapper));
    });
}

/// Register a fallback contextual entity mapper receiving [`EntityMapContext`].
pub fn register_fallback_contextual_entity_mapper<F>(mapper: F)
where
    F: Fn(&EntityMapContext<'_>) -> Option<i32> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_fallback_contextual_entity_mapper(Arc::new(mapper));
    });
}

/// Register session lifecycle callbacks fired when a bridged NeoForge session connects
/// (enters Play) and disconnects.
pub fn register_session_hooks<C, D>(on_connect: C, on_disconnect: D)
where
    C: Fn(&SessionInfo) + Send + Sync + 'static,
    D: Fn(&SessionInfo) + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_session_hooks(Arc::new(on_connect), Arc::new(on_disconnect));
    });
}

/// Register a callback fired whenever the server sends Play `RESPAWN` (after translation
/// succeeds), even if a clientbound filter drops the packet. It does not fire for synthetic
/// `RESPAWN` packets emitted by a filter on another packet ID.
///
/// Invoked outside the registry and translator locks, so callbacks may safely call `register_*`.
pub fn register_session_respawn_hook<F>(hook: F)
where
    F: Fn(&SessionInfo) + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_session_respawn_hook(Arc::new(hook));
    });
}

/// Register a callback fired whenever the server sends Play `START_CONFIGURATION` (reconfigure).
///
/// Invoked outside the registry and translator locks, so callbacks may safely call `register_*`.
pub fn register_session_reconfigure_hook<F>(hook: F)
where
    F: Fn(&SessionInfo) + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_session_reconfigure_hook(Arc::new(hook));
    });
}

/// Register a bundle of optional session lifecycle hooks (`on_connect`, `on_disconnect`,
/// `on_respawn`, `on_start_configuration`).
///
/// All lifecycle callbacks run outside the registry and translator locks.
pub fn register_session_lifecycle_hooks(hooks: SessionLifecycleHooks) {
    with_registry_mut(|guard| {
        guard.register_session_lifecycle_hooks(hooks);
    });
}

/// Register a custom server address matcher. Return `Some("host:port")` to intercept
/// and proxy the connection through the bridge, or `None` to leave it untouched.
pub fn register_server_matcher<F>(matcher: F)
where
    F: Fn(&str) -> Option<String> + Send + Sync + 'static,
{
    with_registry_mut(|guard| {
        guard.register_server_matcher(Arc::new(matcher));
    });
}

/// Load a Sunrise prepared `registries.json` file (or directory containing `registries.json`),
/// check every known built-in registry for ID drift against the compiled static tables, log any
/// discrepancies, and install runtime overrides so `777` wire IDs follow the loaded snapshot.
///
/// Must be called at startup or while no bridged sessions are active; returns `Err` if called
/// while any session is active.
pub fn load_sunrise_registries_json(path: &Path) -> Result<RegistrySyncReport, String> {
    let file_path = if path.is_dir() {
        path.join("registries.json")
    } else {
        path.to_path_buf()
    };
    let text = std::fs::read_to_string(&file_path)
        .map_err(|e| format!("failed to read {}: {e}", file_path.display()))?;
    load_sunrise_registries_json_str(&text)
}

/// Parse a Sunrise prepared `registries.json` document from a string, verify against compiled
/// static `777` tables, log any drift, and install runtime `777` ID overrides.
///
/// Must be called at startup or while no bridged sessions are active; returns `Err` if called
/// while any session is active.
pub fn load_sunrise_registries_json_str(json: &str) -> Result<RegistrySyncReport, String> {
    crate::vanilla_registries::load_sunrise_registries_json_str(json)
}

/// Load a Horizon prepared `registries.json` document from disk, verify against compiled
/// static tables for the active target, log any drift, and install runtime ID overrides.
pub fn load_horizon_registries_json(path: &Path) -> Result<RegistrySyncReport, String> {
    load_sunrise_registries_json(path)
}

/// Parse a Horizon prepared `registries.json` document from a string, verify against compiled
/// static tables for the active target, log any drift, and install runtime ID overrides.
pub fn load_horizon_registries_json_str(json: &str) -> Result<RegistrySyncReport, String> {
    load_sunrise_registries_json_str(json)
}

/// Snapshot metadata for all currently active bridged sessions in Play phase.
pub fn active_sessions() -> Vec<SessionInfo> {
    crate::proxy::active_sessions()
}

/// Return the `connection_id` of the most recently entered active Play session, if any.
pub fn active_connection_id() -> Option<u64> {
    crate::proxy::active_connection_id()
}

/// Queue an out-of-band serverbound Play `CUSTOM_PAYLOAD` (`767` `0x12`) on `connection_id`.
///
/// Fails if the session does not exist, has disconnected, or is not currently in Play phase.
pub fn send_play_payload(connection_id: u64, channel: &str, data: &[u8]) -> Result<(), String> {
    let mut w = crate::wire::Writer::with_capacity(channel.len() + data.len() + 5);
    w.string(channel);
    w.bytes(data);
    crate::proxy::send_serverbound_play_raw(
        connection_id,
        crate::translate::play::c2s_767::CUSTOM_PAYLOAD,
        &w.data,
    )
}

/// Queue an out-of-band serverbound Play `CUSTOM_PAYLOAD` (`767` `0x12`) on the active Play session.
pub fn send_play_payload_active(channel: &str, data: &[u8]) -> Result<(), String> {
    let conn_id =
        active_connection_id().ok_or_else(|| "no active bridged Play session".to_owned())?;
    send_play_payload(conn_id, channel, data)
}

/// Queue a raw serverbound Play packet (`767` packet ID and wire payload) on `connection_id`.
///
/// Rejects negative packet IDs and phase-control `CONFIGURATION_ACKNOWLEDGED` (`0x0C`).
pub fn send_serverbound_play_raw(
    connection_id: u64,
    packet_id_767: i32,
    payload_767: &[u8],
) -> Result<(), String> {
    crate::proxy::send_serverbound_play_raw(connection_id, packet_id_767, payload_767)
}

/// Queue a serverbound `CONTAINER_CLOSE` (`767` `0x0F`) and evict `container_id` from the shadow cache.
pub fn send_container_close(connection_id: u64, container_id: i32) -> Result<(), String> {
    send_serverbound_play_raw(
        connection_id,
        crate::translate::play::c2s_767::CONTAINER_CLOSE,
        &[container_id as u8],
    )
}

/// Queue a serverbound `CONTAINER_BUTTON_CLICK` (`767` `0x0D`) for a mod-owned custom screen.
pub fn send_container_button_click(
    connection_id: u64,
    container_id: i32,
    button_id: i32,
) -> Result<(), String> {
    let mut w = crate::wire::Writer::with_capacity(10);
    w.varint(container_id);
    w.varint(button_id);
    send_serverbound_play_raw(
        connection_id,
        crate::translate::gameplay::ids_767::serverbound::CONTAINER_BUTTON_CLICK,
        &w.data,
    )
}

/// Queue a serverbound `RENAME_ITEM` (`767` `0x2A`) packet for an anvil-like custom screen.
pub fn send_rename_item(connection_id: u64, name: &str) -> Result<(), String> {
    let mut w = crate::wire::Writer::with_capacity(name.len() + 5);
    w.string(name);
    send_serverbound_play_raw(
        connection_id,
        crate::translate::gameplay::ids_767::serverbound::RENAME_ITEM,
        &w.data,
    )
}

/// Resolve a `767` numeric registry ID to its `"namespace:path"` resource identifier using the
/// session's `RemapTable` snapshot (`neoforge:frozen_registry` + `RegistryData` + vanilla tables).
pub fn registry_name(connection_id: u64, kind: RegistryKind, id_767: i32) -> Option<String> {
    let remap = crate::proxy::session_remap_snapshot(connection_id)?;
    remap.registry_name_767(kind, id_767)
}

/// Resolve a `"namespace:path"` resource identifier to its `767` numeric registry ID using the
/// session's `RemapTable` snapshot.
pub fn registry_id_767(
    connection_id: u64,
    kind: RegistryKind,
    resource_name: &str,
) -> Option<i32> {
    let remap = crate::proxy::session_remap_snapshot(connection_id)?;
    remap.registry_id_767_by_name(kind, resource_name)
}

/// Translate one MC `1.21.1` (`767`) `ItemStack.OPTIONAL_STREAM_CODEC` slot into the active target
/// (`777`/`779`) wire format using the session's `RemapTable` snapshot and registered hooks.
pub fn translate_slot_767_to_777(
    connection_id: u64,
    raw_767: &[u8],
) -> Result<TranslatedSlotBytes, String> {
    let remap = crate::proxy::session_remap_snapshot(connection_id)
        .ok_or_else(|| format!("unknown bridged connection_id {connection_id}"))?;
    let registry = global_registry_snapshot();
    let mut r = crate::wire::Reader::new(raw_767);
    let mut w = crate::wire::Writer::with_capacity(raw_767.len() + 8);
    let synced =
        crate::translate::item::translate_slot_767_to_777(&mut r, &mut w, &remap, &registry)
            .map_err(|e| e.to_string())?;
    Ok(TranslatedSlotBytes {
        bytes: w.data,
        consumed: r.position(),
        synced,
    })
}

/// Translate one Sunrise `777` / Horizon `779` `DelimitedSlot` into MC `1.21.1` (`767`) wire format
/// using the session's `RemapTable` snapshot and registered hooks.
pub fn translate_delimited_slot_777_to_767(
    connection_id: u64,
    raw_777_delimited: &[u8],
) -> Result<TranslatedSlotBytes, String> {
    let remap = crate::proxy::session_remap_snapshot(connection_id)
        .ok_or_else(|| format!("unknown bridged connection_id {connection_id}"))?;
    let registry = global_registry_snapshot();
    let mut r = crate::wire::Reader::new(raw_777_delimited);
    let mut w = crate::wire::Writer::with_capacity(raw_777_delimited.len() + 8);
    crate::translate::item::translate_delimited_slot_777_to_767(&mut r, &mut w, &remap, &registry)
        .map_err(|e| e.to_string())?;
    Ok(TranslatedSlotBytes {
        bytes: w.data,
        consumed: r.position(),
        synced: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn namespace_mapper_takes_precedence_over_fallback() {
        let mut reg = BridgeRegistry::new();
        reg.register_fallback_block_mapper(Arc::new(|_| Some(9999)));
        reg.register_block_mapper(
            "create".to_owned(),
            Arc::new(|id| (id == "create:cogwheel").then_some(4242)),
        );

        assert_eq!(reg.map_block("create:cogwheel"), Some(4242));
        // Unclaimed ID in the same namespace falls through to fallback mapper.
        assert_eq!(reg.map_block("create:unknown_part"), Some(9999));
        // Unknown namespace falls through to fallback mapper.
        assert_eq!(reg.map_block("mekanism:pipe"), Some(9999));
    }

    #[test]
    fn block_state_counters_are_asked_only_for_their_namespace() {
        let mut reg = BridgeRegistry::new();
        reg.register_block_state_counter(
            "create".to_owned(),
            Arc::new(|id| (id == "create:shaft").then_some(6)),
        );
        reg.register_block_state_counter("create".to_owned(), Arc::new(|_| Some(2)));

        assert_eq!(reg.count_block_states("create:shaft"), Some(6));
        // The first counter does not know this one, so the second is asked.
        assert_eq!(reg.count_block_states("create:cogwheel"), Some(2));
        assert_eq!(reg.count_block_states("mekanism:pipe"), None);
    }

    #[test]
    fn item_and_entity_mappers_respect_namespace_precedence() {
        let mut reg = BridgeRegistry::new();
        reg.register_fallback_item_mapper(Arc::new(|_| Some(777)));
        reg.register_fallback_entity_mapper(Arc::new(|_| Some(88)));
        reg.register_item_mapper(
            "create".to_owned(),
            Arc::new(|id| (id == "create:wrench").then_some(123)),
        );
        reg.register_entity_mapper(
            "create".to_owned(),
            Arc::new(|id| (id == "create:contraption").then_some(44)),
        );

        assert_eq!(reg.map_item("create:wrench"), Some(123));
        assert_eq!(reg.map_item("other:gem"), Some(777));
        assert_eq!(reg.map_entity("create:contraption"), Some(44));
        assert_eq!(reg.map_entity("other:boss"), Some(88));
    }

    #[test]
    fn config_and_play_channel_dispatch_collects_payload_replies() {
        let mut reg = BridgeRegistry::new();
        reg.register_config_channel(
            ChannelSpec::new("nf_auth:challenge", "1", ChannelFlow::Bidirectional, false),
            Arc::new(|session, data, reply| {
                let mut resp = b"ok:".to_vec();
                resp.extend_from_slice(session.player_name.as_bytes());
                resp.push(b':');
                resp.extend_from_slice(data);
                reply.send("nf_auth:response", &resp);
                PayloadAction::Handled
            }),
        );
        reg.register_play_channel(
            ChannelSpec::new("nf_demo:ping", "1", ChannelFlow::Bidirectional, true),
            Arc::new(|_session, data, reply| {
                reply.send("nf_demo:pong", data);
                PayloadAction::Handled
            }),
        );

        let session = SessionInfo::new("play.example.org:25565", "Capy", [7u8; 16]);
        let mut cfg_reply = PayloadReply::new();
        let cfg_action = reg.dispatch_config_payload(
            "nf_auth:challenge",
            &session,
            b"nonce",
            &mut cfg_reply,
        );
        assert_eq!(cfg_action, Some(PayloadAction::Handled));
        assert_eq!(
            cfg_reply.into_packets(),
            vec![("nf_auth:response".to_owned(), b"ok:Capy:nonce".to_vec())]
        );

        let mut play_reply = PayloadReply::new();
        let play_action =
            reg.dispatch_play_payload("nf_demo:ping", &session, b"42", &mut play_reply);
        assert_eq!(play_action, Some(PayloadAction::Handled));
        assert_eq!(
            play_reply.into_packets(),
            vec![("nf_demo:pong".to_owned(), b"42".to_vec())]
        );
    }

    #[test]
    fn channel_probe_provider_deduplicates_and_preserves_order() {
        let mut reg = BridgeRegistry::new();
        reg.register_channel_probe_provider(Arc::new(|ctx| {
            if ctx.disconnect_reason.contains("missing channels") {
                vec![
                    ChannelSpec::new("mod_a:net", "1", ChannelFlow::Bidirectional, false),
                    ChannelSpec::new("mod_b:net", "2", ChannelFlow::Clientbound, true),
                ]
            } else {
                Vec::new()
            }
        }));
        reg.register_channel_probe_provider(Arc::new(|_| {
            vec![
                ChannelSpec::new("mod_a:net", "99", ChannelFlow::Bidirectional, false),
                ChannelSpec::new("mod_c:net", "1", ChannelFlow::Serverbound, false),
            ]
        }));

        let ctx = ChannelProbeContext::new(
            "nf.example.org:25565",
            "Server rejected missing channels: mod_a:net",
            Vec::new(),
        );
        let probed = reg.probe_channels(&ctx);
        assert_eq!(probed.len(), 3);
        assert_eq!(probed[0].id, "mod_a:net");
        assert_eq!(probed[0].version, "1");
        assert_eq!(probed[1].id, "mod_b:net");
        assert_eq!(probed[2].id, "mod_c:net");
    }

    #[test]
    fn session_lifecycle_hooks_fire_on_connect_and_disconnect() {
        let mut reg = BridgeRegistry::new();
        let connects = Arc::new(AtomicUsize::new(0));
        let disconnects = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&connects);
        let d = Arc::clone(&disconnects);
        reg.register_session_hooks(
            Arc::new(move |s| {
                assert_eq!(s.player_name, "Capy");
                c.fetch_add(1, Ordering::SeqCst);
            }),
            Arc::new(move |s| {
                assert_eq!(s.server_address, "127.0.0.1:25565");
                d.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let info = SessionInfo::new("127.0.0.1:25565", "Capy", [0u8; 16]);
        reg.fire_on_connect(&info);
        reg.fire_on_disconnect(&info);
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        assert_eq!(disconnects.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn extended_api_supports_connection_ids_multi_filters_contextual_mappers_and_hooks() {
        let a = SessionInfo::new("srv.example:25565", "Alice", [1u8; 16]);
        let b = SessionInfo::new("srv.example:25565", "Bob", [2u8; 16]);
        assert_ne!(a.connection_id, 0);
        assert_ne!(b.connection_id, 0);
        assert_ne!(a.connection_id, b.connection_id);
        let c = SessionInfo::with_connection_id("srv.example:25565", "Carol", [3u8; 16], 42);
        assert_eq!(c.connection_id, 42);

        let mut reg = BridgeRegistry::new();
        reg.register_clientbound_play_packet_filter(
            0x26,
            Arc::new(|_, payload| {
                FilterAction::replace_many(vec![
                    (0x26, payload.to_vec()),
                    (0x27, vec![9, 9]),
                ])
            }),
        );
        reg.register_clientbound_play_packet_filter(
            0x26,
            Arc::new(|_, _| FilterAction::drop_with_replies(vec![(0x18, vec![7])])),
        );
        let filtered = reg
            .filter_clientbound_play_packets(0x26, &a, &[1, 2])
            .expect("filter registered");
        assert_eq!(filtered.packets, vec![(0x27, vec![9, 9])]);
        assert_eq!(filtered.replies, vec![(0x18, vec![7])]);

        reg.register_contextual_block_mapper(
            "ctxmod".to_owned(),
            Arc::new(|ctx| {
                (ctx.resource_id == "ctxmod:slab" && ctx.state_offset == Some(1)).then_some(4321)
            }),
        );
        let props = vec![("axis".to_owned(), "y".to_owned())];
        let block_ctx = BlockMapContext {
            resource_id: "ctxmod:slab",
            raw_state_id: 27_001,
            state_offset: Some(1),
            state_count: Some(2),
            properties: &props,
        };
        assert_eq!(reg.map_block_with_context(&block_ctx), Some(4321));

        reg.register_contextual_entity_mapper(
            "ctxmod".to_owned(),
            Arc::new(|ctx| {
                ctx.entity_id
                    .filter(|_| ctx.resource_id == "ctxmod:turret")
                    .map(|_| entity_placeholders::ARMOR_STAND)
            }),
        );
        let ent_ctx = EntityMapContext {
            resource_id: "ctxmod:turret",
            session: Some(&a),
            entity_id: Some(77),
            entity_type_767: 250,
        };
        assert_eq!(
            reg.map_entity_with_context(&ent_ctx),
            Some(entity_placeholders::ARMOR_STAND)
        );

        let respawns = Arc::new(AtomicUsize::new(0));
        let reconfigs = Arc::new(AtomicUsize::new(0));
        let r1 = Arc::clone(&respawns);
        let r2 = Arc::clone(&reconfigs);
        let mut hooks = SessionLifecycleHooks::default();
        hooks.on_respawn = Some(Arc::new(move |_| {
            r1.fetch_add(1, Ordering::SeqCst);
        }));
        hooks.on_start_configuration = Some(Arc::new(move |_| {
            r2.fetch_add(1, Ordering::SeqCst);
        }));
        reg.register_session_lifecycle_hooks(hooks);
        reg.fire_on_respawn(&a);
        reg.fire_on_start_configuration(&a);
        assert_eq!(respawns.load(Ordering::SeqCst), 1);
        assert_eq!(reconfigs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn new_extension_hooks_resolve_schemas_block_entities_menus_and_metadata() {
        let mut reg = BridgeRegistry::new();

        // Mixed-radix block-state schema: axis (3) x waterlogged (2) = 6 states.
        reg.register_block_state_schema(
            "chem".to_owned(),
            Arc::new(|id| {
                (id == "chem:pipe").then(|| {
                    vec![
                        BlockStatePropertyDef::new("axis", ["x", "y", "z"]),
                        BlockStatePropertyDef::new("waterlogged", ["false", "true"]),
                    ]
                })
            }),
        );
        assert_eq!(reg.count_block_states("chem:pipe"), Some(6));
        assert_eq!(
            reg.resolve_block_state_properties("chem:pipe", 3),
            vec![
                ("axis".to_owned(), "y".to_owned()),
                ("waterlogged".to_owned(), "true".to_owned()),
            ]
        );
        assert!(reg.resolve_block_state_properties("chem:pipe", 6).is_empty());

        // Block-entity translator precedence: namespace before fallback.
        reg.register_fallback_block_entity_translator(Arc::new(|_| {
            Some(TranslatedBlockEntity::new(9, vec![0x0A, 0x00]))
        }));
        reg.register_block_entity_translator(
            "chem".to_owned(),
            Arc::new(|ctx| {
                (ctx.resource_id == "chem:tank" && ctx.position == (1, 64, -2))
                    .then(|| TranslatedBlockEntity::new(1, vec![0x0A, 0x00]))
            }),
        );
        let be_ctx = BlockEntityContext {
            resource_id: "chem:tank",
            wire_type_id: 50,
            position: (1, 64, -2),
            raw_nbt: &[0x0A, 0x00],
            session: None,
        };
        assert_eq!(
            reg.translate_block_entity_namespace(&be_ctx)
                .map(|t| t.type_id_777),
            Some(1)
        );
        assert_eq!(
            reg.translate_block_entity_fallback(&be_ctx)
                .map(|t| t.type_id_777),
            Some(9)
        );

        // Menu mapper precedence and extra data visibility.
        reg.register_menu_mapper(
            "chem".to_owned(),
            Arc::new(|ctx| {
                (ctx.resource_id == "chem:mixer" && ctx.extra_data == Some(&[1, 2]))
                    .then(|| MappedMenu::new(2).with_title_override("Mixer"))
            }),
        );
        let menu_ctx = MenuMapContext {
            resource_id: "chem:mixer",
            menu_id_767: 30,
            container_id: 4,
            extra_data: Some(&[1, 2]),
            title_nbt: None,
            session: None,
        };
        assert_eq!(
            reg.map_menu_namespace(&menu_ctx),
            Some(MappedMenu::new(2).with_title_override("Mixer"))
        );

        // Entity data serializer decoder and typed metadata translator.
        reg.register_entity_data_serializer_decoder(
            "chem".to_owned(),
            Arc::new(|name, bytes| {
                (name == "chem:vec2" && bytes.len() >= 2)
                    .then(|| DecodedEntityDataSerializer::skip(2))
            }),
        );
        assert_eq!(
            reg.decode_entity_data_serializer("chem:vec2", &[7, 8, 9]),
            Some(DecodedEntityDataSerializer::skip(2))
        );
        assert!(!reg.has_entity_metadata_translators());
        reg.register_entity_metadata_translator(
            "chem".to_owned(),
            Arc::new(|ctx| {
                if ctx.index_767 == 9 {
                    EntityMetadataAction::Drop
                } else {
                    EntityMetadataAction::Default
                }
            }),
        );
        assert!(reg.has_entity_metadata_translators());
        let meta_ctx = EntityMetadataContext {
            entity_resource_id: Some("chem:drone"),
            entity_id: 5,
            entity_type_767: Some(200),
            is_placeholder: true,
            index_767: 9,
            serializer_id_767: 1,
            serializer_name: None,
            raw_value_767: &[1],
            session: None,
        };
        assert_eq!(
            reg.translate_entity_metadata(&meta_ctx),
            EntityMetadataAction::Drop
        );
    }
}
