//! Everything that happens once a player is in the world: the data a vanilla server sends
//! so the client behaves normally (attributes, actor data, abilities), chat, breaking and
//! placing blocks, and showing other players.
//!
//! The packet contents follow PocketMine-MP 5.23 (protocol 766), which is known to work with
//! the 1.21.50 client.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bedrock::auth::ClientData;
use bedrock::network::tokio::Connection;
use bedrock::protocol::v662::enums::{
    InventorySourceType, ActorEvent, BuildPlatform, CommandPermissionLevel, ContainerID, ContainerType, GameType,
    PlayerActionType, PlayerPermissionLevel, PlayerPositionMode, PlayerRespawnState,
    TextPacketType,
};
use bedrock::protocol::v685::enums::ActorDataIDs;
use bedrock::protocol::v662::packets::{
    ActorEventPacket, AddActorPacket, AddItemActorPacket, AddPlayerListEntry, AddPlayerPacket, ContainerOpenPacket, DeathInfoPacket,
    InteractAction, LevelEventPacket, LevelSoundEventPacket, MoveActorAbsolutePacket, TakeItemActorPacket, MovePlayerPacket, PlayerListPacket, RespawnPacket,
    RemoveActorPacket, SetActorDataPacket, SetPlayerGameTypePacket, UpdateAbilitiesPacket,
    UpdateBlockPacket,
};
use bedrock::protocol::v662::types::{
    ActorRuntimeID, ActorUniqueID, DataItem, NetworkBlockPosition, NetworkItemStackDescriptor,
    PersonaPiecesEntry, PropertySyncData, SerializedAbilitiesData, SerializedAbilitiesLayer,
    SerializedLayer, SerializedSkin, MoveActorAbsoluteData, InventoryAction,
};
use bedrock::protocol::v712::enums::ContainerEnumName;
use bedrock::protocol::v729::packets::{AttributeData, UpdateAttributesPacket};
use bedrock::protocol::v729::types::FullContainerName;
use bedrock::protocol::v748::packets::{InventoryContentPacket, InventorySlotPacket};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::blocks::{self, Prop};
use crate::entities::{Inventory, MINED_DELAY, SLOTS, Stack, THROWN_DELAY, TNT_FUSE};
use crate::items;
use bedrock::protocol::v766::enums::LevelSoundEventType;
use crate::server::{Animation, Event, PlayerInfo, PlayerState, Server};
use crate::world::{self, ChunkTracker};
use crate::{BoxError, Protocol, short};

/// Where a new or respawned player appears (the feet of the player).
pub const SPAWN: (f32, f32, f32) = (0.5, 64.0, 0.5);
const MAX_HEALTH: f32 = 20.0;
/// Below this height a player is out of the world and takes void damage.
const VOID_Y: f32 = -128.0;
/// The world border of vanilla; a client further out is cheating or broken.
const WORLD_LIMIT: f32 = 30_000_000.0;

/// Distance from the feet to the eyes, as PocketMine uses it for movement packets.
const EYE_OFFSET: f32 = 1.621;
const MAX_CHAT_CHARS: usize = 512;
const MAX_REACH_SURVIVAL: f32 = 7.0;
const MAX_REACH_CREATIVE: f32 = 13.0;
/// Block hash of minecraft:air.
const AIR: i32 = -604_749_536;

// LevelEvent IDs of the effects a vanilla server sends while somebody digs.
const LEVEL_PARTICLE_DESTROY_BLOCK: i32 = 2001;
const LEVEL_START_BLOCK_CRACKING: i32 = 3600;
const LEVEL_STOP_BLOCK_CRACKING: i32 = 3601;
const LEVEL_SOUND_TOTEM: i32 = 1052;

// Bits of the input flags of PlayerAuthInput.
const INPUT_START_FLYING: u128 = 1 << 42;
const INPUT_STOP_FLYING: u128 = 1 << 43;
const INPUT_SNEAKING: u128 = 1 << 8;

/// Window IDs of the inventory.
const WINDOW_INVENTORY: i32 = 0;
const WINDOW_OFFHAND: i32 = 119;
const TOTEM: &str = "totem_of_undying";

// ------------------------------------------------------------------ game mode

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Survival,
    Creative,
    Adventure,
    Spectator,
}

impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "survival" | "s" | "0" => Some(Self::Survival),
            "creative" | "c" | "1" => Some(Self::Creative),
            "adventure" | "a" | "2" => Some(Self::Adventure),
            "spectator" | "sp" | "6" => Some(Self::Spectator),
            _ => None,
        }
    }

    pub fn game_type(self) -> GameType {
        match self {
            Self::Survival => GameType::Survival,
            Self::Creative => GameType::Creative,
            Self::Adventure => GameType::Adventure,
            Self::Spectator => GameType::Spectator,
        }
    }

    /// The game mode a client asks for in its settings screen.
    pub fn from_game_type(game_type: &GameType) -> Option<Self> {
        match game_type {
            GameType::Survival => Some(Self::Survival),
            GameType::Creative => Some(Self::Creative),
            GameType::Adventure => Some(Self::Adventure),
            GameType::Spectator => Some(Self::Spectator),
            _ => None,
        }
    }

    fn is_creative(self) -> bool {
        self == Self::Creative
    }

    fn is_spectator(self) -> bool {
        self == Self::Spectator
    }

    fn may_fly(self) -> bool {
        matches!(self, Self::Creative | Self::Spectator)
    }

    fn finite_resources(self) -> bool {
        matches!(self, Self::Survival | Self::Adventure)
    }

    fn can_build(self) -> bool {
        matches!(self, Self::Survival | Self::Creative)
    }
}

// ----------------------------------------------------------- join-time packets

/// The abilities of a player. Every ability must be defined in the base layer, the fly and
/// walk speed included, otherwise the client rejects the packet.
pub fn abilities(mode: Mode, id: i64, flying: bool) -> SerializedAbilitiesData<Protocol> {
    // Bit numbers follow the AbilitiesIndex enum.
    const BUILD: u32 = 0;
    const MINE: u32 = 1;
    const DOORS: u32 = 2;
    const CONTAINERS: u32 = 3;
    const ATTACK_PLAYERS: u32 = 4;
    const ATTACK_MOBS: u32 = 5;
    const INVULNERABLE: u32 = 8;
    const FLYING: u32 = 9;
    const MAY_FLY: u32 = 10;
    const INFINITE_RESOURCES: u32 = 11;
    const NO_CLIP: u32 = 17;
    const ALL_SET: u32 = (1 << 19) - 1;

    let normal = !mode.is_spectator();
    let flags = [
        (BUILD, mode.can_build() && normal),
        (MINE, mode.can_build() && normal),
        (DOORS, normal),
        (CONTAINERS, normal),
        (ATTACK_PLAYERS, normal),
        (ATTACK_MOBS, normal),
        (INVULNERABLE, mode.is_creative() || mode.is_spectator()),
        (FLYING, mode.is_spectator() || (flying && mode.may_fly())),
        (MAY_FLY, mode.may_fly()),
        (INFINITE_RESOURCES, !mode.finite_resources()),
        (NO_CLIP, mode.is_spectator()),
    ];
    let values = flags
        .iter()
        .filter(|(_, on)| *on)
        .fold(0u32, |acc, (bit, _)| acc | (1 << bit));

    SerializedAbilitiesData {
        target_player_raw_id: id,
        player_permissions: PlayerPermissionLevel::Member,
        command_permissions: CommandPermissionLevel::Any,
        layers: vec![SerializedLayer {
            serialized_layer: SerializedAbilitiesLayer::Base,
            abilities_set: ALL_SET,
            ability_values: values,
            fly_speed: 0.05,
            walk_speed: 0.1,
        }],
    }
}

fn attribute(name: &str, min: f32, max: f32, default: f32) -> AttributeData<Protocol> {
    AttributeData {
        min_value: min,
        max_value: max,
        current_value: default,
        default_min: min,
        default_max: max,
        default_value: default,
        attribute_name: name.to_string(),
        attribute_modifiers: vec![],
    }
}

fn health_packet(id: i64, health: f32) -> Protocol {
    let mut health_attribute = attribute("minecraft:health", 0.0, MAX_HEALTH, MAX_HEALTH);
    health_attribute.current_value = health;
    Protocol::UpdateAttributesPacket(Box::new(UpdateAttributesPacket {
        target_runtime_id: ActorRuntimeID(id as u64),
        attribute_list: vec![health_attribute],
        ticks_since_sim_started: 0,
    }))
}

fn event_packet(id: i64, event: ActorEvent) -> Protocol {
    Protocol::ActorEventPacket(Box::new(ActorEventPacket {
        target_runtime_id: ActorRuntimeID(id as u64),
        event_id: event,
        data: 0,
    }))
}

fn respawn_packet(id: i64, state: PlayerRespawnState) -> Protocol {
    Protocol::RespawnPacket(Box::new(RespawnPacket {
        position: (SPAWN.0, SPAWN.1 + EYE_OFFSET, SPAWN.2),
        state,
        player_runtime_id: ActorRuntimeID(id as u64),
    }))
}

fn translated(message: &str, parameters: Vec<String>) -> Protocol {
    Protocol::TextPacket(Box::new(bedrock::protocol::v685::packets::TextPacket {
        message_type: TextPacketType::Translate {
            message: message.to_string(),
            parameter_list: parameters,
        },
        localize: true,
        sender_xuid: String::new(),
        platform_id: String::new(),
        filtered_message: String::new(),
    }))
}

/// Counts how far a player has fallen and reports the damage on landing, like vanilla:
/// every block of fall beyond three costs one health point.
#[derive(Default)]
pub struct FallTracker {
    last_y: Option<f32>,
    distance: f32,
}

impl FallTracker {
    pub fn reset(&mut self) {
        self.last_y = None;
        self.distance = 0.0;
    }

    /// Call with the feet height of every movement update. Returns the damage on landing.
    pub fn update(&mut self, y: f32, on_ground: bool) -> Option<f32> {
        let last = self.last_y.replace(y)?;
        // The last step before touching the ground counts too.
        if y < last {
            self.distance += last - y;
        }
        if on_ground {
            let fallen = std::mem::take(&mut self.distance);
            return (fallen > 3.0).then(|| (fallen - 3.0).ceil());
        }
        None
    }
}

/// True when the feet rest on top of a solid block.
fn standing_on_ground(world: &world::World, x: f32, y: f32, z: f32) -> bool {
    let below = (y - 0.01).floor();
    if y - (below + 1.0) > 0.02 {
        return false;
    }
    let by = below as i32;
    [(-0.3f32, -0.3f32), (0.3, -0.3), (-0.3, 0.3), (0.3, 0.3)]
        .iter()
        .any(|(dx, dz)| world.block((x + dx).floor() as i32, by, (z + dz).floor() as i32) != AIR)
}

/// The attributes of a fresh player, with the vanilla default values.
fn attributes_packet(id: i64) -> Protocol {
    const MAX: f32 = f32::MAX;
    Protocol::UpdateAttributesPacket(Box::new(UpdateAttributesPacket {
        target_runtime_id: ActorRuntimeID(id as u64),
        attribute_list: vec![
            attribute("minecraft:health", 0.0, 20.0, 20.0),
            attribute("minecraft:follow_range", 0.0, 2048.0, 16.0),
            attribute("minecraft:knockback_resistance", 0.0, 1.0, 0.0),
            attribute("minecraft:movement", 0.0, MAX, 0.1),
            attribute("minecraft:attack_damage", 0.0, MAX, 1.0),
            attribute("minecraft:absorption", 0.0, MAX, 0.0),
            attribute("minecraft:player.saturation", 0.0, 20.0, 20.0),
            attribute("minecraft:player.exhaustion", 0.0, 5.0, 0.0),
            attribute("minecraft:player.hunger", 0.0, 20.0, 20.0),
            attribute("minecraft:player.level", 0.0, 24791.0, 0.0),
            attribute("minecraft:player.experience", 0.0, 1.0, 0.0),
        ],
        ticks_since_sim_started: 0,
    }))
}

// Metadata flag bits of an actor (EntityMetadataFlags of the 1.21.50 protocol).
const FLAG_CAN_SHOW_NAMETAG: u32 = 14;
const FLAG_CAN_CLIMB: u32 = 19;
const FLAG_BREATHING: u32 = 35;
const FLAG_HAS_COLLISION: u32 = 48;
const FLAG_AFFECTED_BY_GRAVITY: u32 = 49;

fn item(id: ActorDataIDs, value: bedrock::protocol::v662::enums::DataItemType<Protocol>) -> DataItem<Protocol> {
    DataItem {
        data_item_id: id,
        data_item_type: value,
    }
}

/// The metadata a vanilla server gives every player. Without the gravity and collision flags
/// the client simulates a player that does not fall or run normally.
fn player_metadata(name: &str) -> Vec<DataItem<Protocol>> {
    use bedrock::protocol::v662::enums::DataItemType as T;
    let flags: i64 = (1 << FLAG_CAN_SHOW_NAMETAG)
        | (1 << FLAG_CAN_CLIMB)
        | (1 << FLAG_BREATHING)
        | (1 << FLAG_HAS_COLLISION)
        | (1 << FLAG_AFFECTED_BY_GRAVITY);
    vec![
        item(ActorDataIDs::Reserved0, T::Int64(flags)),
        item(ActorDataIDs::Name, T::String(name.to_string())),
        item(ActorDataIDs::AirSupply, T::Short(400)),
        item(ActorDataIDs::AirSupplyMax, T::Short(400)),
        item(ActorDataIDs::Reserved038, T::Float(1.0)), // scale
        item(ActorDataIDs::Reserved053, T::Float(0.6)), // bounding box width
        item(ActorDataIDs::Reserved054, T::Float(1.8)), // bounding box height
        item(ActorDataIDs::LeashHolder, T::Int64(-1)),
        item(ActorDataIDs::Owner, T::Int64(-1)),
        item(ActorDataIDs::Target, T::Int64(0)),
        item(ActorDataIDs::ColorIndex, T::Byte(0)),
        item(ActorDataIDs::PlayerFlags, T::Byte(0)),
        item(ActorDataIDs::NametagAlwaysShow, T::Byte(0)),
    ]
}

fn metadata_packet(id: i64, name: &str) -> Protocol {
    Protocol::SetActorDataPacket(Box::new(SetActorDataPacket {
        target_runtime_id: ActorRuntimeID(id as u64),
        actor_data: player_metadata(name),
        synced_properties: PropertySyncData {
            int_entries_list: vec![],
            float_entries_list: vec![],
        },
        tick: 0,
    }))
}

fn skipped(what: &str) -> bool {
    std::env::var("RUSTMC_SKIP")
        .map(|list| list.split(',').any(|item| item.trim() == what))
        .unwrap_or(false)
}

/// Sent right after StartGame (and the biome list): abilities, attributes and metadata.
pub async fn send_player_setup(
    conn: &mut Connection<Protocol>,
    info: &PlayerInfo,
    mode: Mode,
) -> Result<(), BoxError> {
    if skipped("abilities") {
        warn!("RUSTMC_SKIP: leaving out the abilities");
    } else {
        conn.send(&[Protocol::UpdateAbilitiesPacket(Box::new(
            UpdateAbilitiesPacket {
                data: abilities(mode, info.id, false),
            },
        ))])
        .await?;
    }
    if skipped("attributes") {
        warn!("RUSTMC_SKIP: leaving out the attributes");
    } else {
        conn.send(&[attributes_packet(info.id)]).await?;
    }
    if skipped("metadata") {
        warn!("RUSTMC_SKIP: leaving out the actor metadata");
    } else {
        conn.send(&[metadata_packet(info.id, &info.name)]).await?;
    }
    debug!("sent abilities, attributes and metadata");
    Ok(())
}

/// The creative menu. Sent right after StartGame, before the player is in the world.
pub async fn send_creative(conn: &mut Connection<Protocol>) -> Result<(), BoxError> {
    if skipped("items") {
        warn!("RUSTMC_SKIP: leaving out the item packets");
        return Ok(());
    }
    let items = items::get();
    if !items.is_loaded() {
        return Ok(());
    }
    conn.send(&[items.creative_packet()]).await?;
    debug!("sent the creative item list");
    Ok(())
}

/// Gives a new player the test items and shows them.
pub async fn send_inventory(
    conn: &mut Connection<Protocol>,
    server: &Server,
    id: i64,
) -> Result<(), BoxError> {
    if skipped("items") || !items::get().is_loaded() {
        return Ok(());
    }
    if let Some(inventory) = server.with_inventory(id, |inventory| inventory.clone()) {
        conn.send(&inventory_packets(&inventory)).await?;
    }
    debug!("sent the inventory");
    Ok(())
}

/// The whole inventory, main window and off hand.
fn inventory_packets(inventory: &Inventory) -> Vec<Protocol> {
    let content = |window: i32, container, slots: Vec<NetworkItemStackDescriptor>| {
        Protocol::InventoryContentPacket(Box::new(InventoryContentPacket {
            inventory_id: window as u32,
            slots,
            container_name_data: FullContainerName {
                container,
                dynamic_id: None,
            },
            storage_item: empty_item(),
        }))
    };
    vec![
        content(
            WINDOW_INVENTORY,
            ContainerEnumName::CombinedHotbarAndInventoryContainer,
            inventory.slots.iter().map(Stack::to_net).collect(),
        ),
        content(
            WINDOW_OFFHAND,
            ContainerEnumName::OffhandContainer,
            vec![inventory.offhand.to_net()],
        ),
    ]
}

fn slot_packet(slot: usize, stack: &Stack) -> Protocol {
    Protocol::InventorySlotPacket(Box::new(InventorySlotPacket {
        container_id: WINDOW_INVENTORY as u32,
        slot: slot as u32,
        container_name_data: FullContainerName {
            container: ContainerEnumName::CombinedHotbarAndInventoryContainer,
            dynamic_id: None,
        },
        storage_item: empty_item(),
        item: stack.to_net(),
    }))
}

fn item_entity_packet(id: i64, stack: &Stack, position: (f32, f32, f32), velocity: (f32, f32, f32)) -> Protocol {
    use bedrock::protocol::v662::enums::DataItemType as T;
    let flags: i64 = (1 << FLAG_HAS_COLLISION) | (1 << FLAG_AFFECTED_BY_GRAVITY);
    Protocol::AddItemActorPacket(Box::new(AddItemActorPacket {
        target_actor_id: ActorUniqueID(id),
        target_runtime_id: ActorRuntimeID(id as u64),
        item: stack.to_net(),
        position,
        velocity,
        entity_data: vec![item(ActorDataIDs::Reserved0, T::Int64(flags))],
        from_fishing: false,
    }))
}

fn tnt_packet(id: i64, position: (f32, f32, f32), velocity: (f32, f32, f32), fuse: u32) -> Protocol {
    use bedrock::protocol::v662::enums::DataItemType as T;
    // "Ignited" makes the block flash.
    let flags: i64 = (1 << 10) | (1 << FLAG_HAS_COLLISION) | (1 << FLAG_AFFECTED_BY_GRAVITY);
    Protocol::AddActorPacket(Box::new(AddActorPacket {
        target_actor_id: ActorUniqueID(id),
        target_runtime_id: ActorRuntimeID(id as u64),
        actor_type: "minecraft:tnt".to_string(),
        position,
        velocity,
        rotation: (0.0, 0.0),
        y_head_rotation: 0.0,
        y_body_rotation: 0.0,
        attributes: vec![],
        actor_data: vec![
            item(ActorDataIDs::Reserved0, T::Int64(flags)),
            item(ActorDataIDs::FuseTime, T::Int(fuse as i32)),
        ],
        synced_properties: PropertySyncData {
            int_entries_list: vec![],
            float_entries_list: vec![],
        },
        actor_links: vec![],
    }))
}

fn sound_packet(sound: LevelSoundEventType, position: (f32, f32, f32)) -> Protocol {
    Protocol::LevelSoundEventPacket(Box::new(LevelSoundEventPacket {
        event_id: sound,
        position,
        data: -1,
        actor_identifier: String::new(),
        is_baby_mob: false,
        is_global: false,
    }))
}

// --------------------------------------------------------------- skin and list

fn decode(text: &str) -> Vec<u8> {
    STANDARD.decode(text.trim()).unwrap_or_default()
}

fn decode_text(text: &str) -> String {
    String::from_utf8(decode(text)).unwrap_or_default()
}

/// Turns the skin the client sent at login into the packet form. Persona pieces are left
/// out: the client also sends the finished skin image, which is enough to show the player.
pub fn skin_from_client_data(data: &ClientData) -> SerializedSkin<Protocol> {
    let skin_image = decode(&data.skin_data);
    let cape_image = decode(&data.cape_data);
    SerializedSkin {
        skin_id: data.skin_id.clone(),
        play_fab_id: data.play_fab_id.clone(),
        skin_resource_patch: decode_text(&data.skin_resource_patch),
        skin_image_width: data.skin_image_width.max(0) as u32,
        skin_image_height: data.skin_image_height.max(0) as u32,
        skin_image_bytes: skin_image,
        animations: vec![],
        cape_image_width: data.cape_image_width.max(0) as u32,
        cape_image_height: data.cape_image_height.max(0) as u32,
        cape_image_bytes: cape_image,
        geometry_data: decode_text(&data.skin_geometry),
        geometry_data_engine_version: data.skin_geometry_version.clone(),
        animation_data: decode_text(&data.skin_animation_data),
        cape_id: data.cape_id.clone(),
        full_id: Uuid::new_v4().to_string(),
        arm_size: data.arm_size.clone(),
        skin_color: data.skin_colour.clone(),
        persona_pieces: Vec::<PersonaPiecesEntry>::new(),
        piece_tint_colors: vec![],
        is_premium_skin: data.premium_skin,
        is_persona_skin: false,
        is_persona_cape_on_classic_skin: data.cape_on_classic_skin,
        is_primary_user: true,
        overrides_player_appearance: data.override_skin,
    }
}

fn build_platform(device_os: i32) -> BuildPlatform {
    match device_os {
        1 => BuildPlatform::Google,
        2 => BuildPlatform::IOS,
        3 => BuildPlatform::OSX,
        4 => BuildPlatform::Amazon,
        5 => BuildPlatform::GearVR,
        7 => BuildPlatform::UWP,
        8 => BuildPlatform::Win32,
        9 => BuildPlatform::Dedicated,
        11 => BuildPlatform::Sony,
        12 => BuildPlatform::Nx,
        13 => BuildPlatform::Xbox,
        15 => BuildPlatform::Linux,
        other => BuildPlatform::Unknown(other),
    }
}

fn list_entry(info: &PlayerInfo) -> AddPlayerListEntry<Protocol> {
    AddPlayerListEntry {
        uuid: info.uuid,
        target_actor_id: ActorUniqueID(info.id),
        player_name: info.name.clone(),
        xbl_xuid: info.xuid.clone(),
        platform_chat_id: info.platform_chat_id.clone(),
        build_platform: build_platform(info.device_os),
        serialized_skin: info.skin.clone(),
        is_teacher: false,
        is_host: false,
        is_sub_client: false,
    }
}

pub fn player_list_add(infos: &[Arc<PlayerInfo>]) -> Protocol {
    Protocol::PlayerListPacket(Box::new(PlayerListPacket::Add {
        add_player_list: infos.iter().map(|info| list_entry(info)).collect(),
        is_trusted_skin: vec![true; infos.len()],
    }))
}

fn player_list_remove(uuid: Uuid) -> Protocol {
    Protocol::PlayerListPacket(Box::new(PlayerListPacket::Remove {
        remove_player_list: vec![uuid],
    }))
}

fn add_player_packet(info: &PlayerInfo, state: &PlayerState) -> Protocol {
    Protocol::AddPlayerPacket(Box::new(AddPlayerPacket {
        uuid: info.uuid,
        player_name: info.name.clone(),
        target_runtime_id: ActorRuntimeID(info.id as u64),
        platform_chat_id: String::new(),
        position: state.position,
        velocity: (0.0, 0.0, 0.0),
        rotation: (state.pitch, state.yaw),
        y_head_rotation: state.head_yaw,
        carried_item: empty_item(),
        player_game_type: state.mode.game_type(),
        entity_data: player_metadata(&info.name),
        synced_properties: PropertySyncData {
            int_entries_list: vec![],
            float_entries_list: vec![],
        },
        abilities_data: SerializedAbilitiesData {
            target_player_raw_id: info.id,
            player_permissions: PlayerPermissionLevel::Visitor,
            command_permissions: CommandPermissionLevel::Any,
            layers: vec![SerializedLayer {
                serialized_layer: SerializedAbilitiesLayer::Base,
                abilities_set: (1 << 19) - 1,
                ability_values: 0,
                fly_speed: 0.0,
                walk_speed: 0.0,
            }],
        },
        actor_links: vec![],
        device_id: String::new(),
        build_platform: BuildPlatform::Unknown(-1),
    }))
}

fn empty_item() -> NetworkItemStackDescriptor {
    NetworkItemStackDescriptor {
        id: 0,
        stack_size: None,
        aux_value: None,
        net_id_variant: None,
        block_runtime_id: None,
        user_data_buffer: None,
    }
}

fn move_packet(id: i64, state: &PlayerState) -> Protocol {
    Protocol::MovePlayerPacket(Box::new(MovePlayerPacket {
        player_runtime_id: ActorRuntimeID(id as u64),
        position: (
            state.position.0,
            state.position.1 + EYE_OFFSET,
            state.position.2,
        ),
        rotation: (state.pitch, state.yaw),
        y_head_rotation: state.head_yaw,
        position_mode: PlayerPositionMode::Normal,
        on_ground: state.on_ground,
        riding_runtime_id: ActorRuntimeID(0),
        tick: 0,
    }))
}

fn chat_packet(name: &str, xuid: &str, message: &str) -> Protocol {
    Protocol::TextPacket(Box::new(bedrock::protocol::v685::packets::TextPacket {
        message_type: TextPacketType::Chat {
            player_name: name.to_string(),
            message: message.to_string(),
        },
        localize: false,
        sender_xuid: xuid.to_string(),
        platform_id: String::new(),
        filtered_message: String::new(),
    }))
}

fn system_message(message: &str) -> Protocol {
    Protocol::TextPacket(Box::new(bedrock::protocol::v685::packets::TextPacket {
        message_type: TextPacketType::Raw(message.to_string()),
        localize: false,
        sender_xuid: String::new(),
        platform_id: String::new(),
        filtered_message: String::new(),
    }))
}

fn block_update(x: i32, y: i32, z: i32, hash: i32) -> Protocol {
    Protocol::UpdateBlockPacket(Box::new(UpdateBlockPacket {
        block_position: NetworkBlockPosition {
            x,
            y: y as u32, // negative heights wrap, exactly as the client expects
            z,
        },
        block_runtime_id: hash as u32,
        flags: 3, // update neighbours and send to the network
        layer: 0,
    }))
}

fn level_event(event_id: i32, position: (f32, f32, f32), data: i32) -> Protocol {
    Protocol::LevelEventPacket(Box::new(LevelEventPacket {
        event_id,
        position,
        data,
    }))
}

/// Characters a player must not be able to put in a chat message: controls, the colour
/// character (which would fake server messages) and invisible or direction-changing ones.
fn hidden_char(c: char) -> bool {
    c.is_control()
        || c == '§'
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

// -------------------------------------------------------------------- session

/// What one connection knows about its player while the game runs.
pub struct Session {
    pub info: Arc<PlayerInfo>,
    pub mode: Mode,
    pub state: PlayerState,
    pub tracker: ChunkTracker,
    pub radius: i32,
    chat_times: VecDeque<Instant>,
    last_radius_change: Instant,
    health: f32,
    dead: bool,
    fall: FallTracker,
    regen_seconds: u32,
    /// The window the client currently has open, if any.
    open_window: Option<(ContainerID, ContainerType)>,
    spawned: bool,
    /// True while the player flies (creative and spectator only).
    flying: bool,
    /// The block the player is digging, so the crack overlay can be shown and removed.
    digging: Option<(i32, i32, i32)>,
    sneaking: bool,
}

impl Session {
    pub fn new(info: Arc<PlayerInfo>, mode: Mode, state: PlayerState, radius: i32) -> Self {
        Self {
            info,
            mode,
            state,
            tracker: ChunkTracker::default(),
            radius,
            chat_times: VecDeque::new(),
            health: MAX_HEALTH,
            dead: false,
            fall: FallTracker::default(),
            regen_seconds: 0,
            last_radius_change: Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
            open_window: None,
            spawned: false,
            flying: mode.is_spectator(),
            digging: None,
            sneaking: false,
        }
    }

    /// Handles one packet from the client.
    pub async fn handle_packet(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        packet: &Protocol,
    ) -> Result<(), BoxError> {
        match packet {
            Protocol::PlayerAuthInputPacket(input) => {
                let (x, eye_y, z) = input.player_position;
                let numbers = [
                    x,
                    eye_y,
                    z,
                    input.player_rotation.0,
                    input.player_rotation.1,
                    input.player_head_rotation,
                ];
                if numbers.iter().any(|v| !v.is_finite()) {
                    return Err("the client sent a position or rotation that is not a number".into());
                }
                if [x, eye_y, z].iter().any(|v| v.abs() > WORLD_LIMIT) {
                    return Err("the client sent a position outside the world".into());
                }
                if self.dead {
                    return Ok(()); // the death screen is showing
                }
                self.sneaking = input.input_data & INPUT_SNEAKING != 0;
                if input.input_data & INPUT_START_FLYING != 0 {
                    self.set_flying(conn, true).await?;
                }
                if input.input_data & INPUT_STOP_FLYING != 0 {
                    self.set_flying(conn, false).await?;
                }
                let before = self.state;
                self.state.position = (x, eye_y - EYE_OFFSET, z);
                self.state.pitch = input.player_rotation.0;
                self.state.yaw = input.player_rotation.1;
                self.state.head_yaw = input.player_head_rotation;
                server.update_state(self.info.id, self.state);
                // An idle client reports 20 times a second; only changes go to the others.
                let changed = before.position != self.state.position
                    || before.yaw != self.state.yaw
                    || before.pitch != self.state.pitch
                    || before.head_yaw != self.state.head_yaw;
                if self.spawned && changed {
                    server.publish(Event::Moved {
                        id: self.info.id,
                        state: self.state,
                    });
                }
                self.follow_with_chunks(conn, server).await?;
                self.track_fall(conn, server).await?;
                // With the movement sent this way, digging arrives here, not in PlayerAction.
                for block_action in input.player_block_actions.iter().flatten() {
                    let position = block_action.position.as_ref().map(|p| (p.x, p.y, p.z));
                    self.block_action(conn, server, &block_action.action_type, position).await?;
                }
                if let Some(transaction) = &input.item_use_transaction {
                    self.item_use(conn, server, &transaction.item_use).await?;
                }
            }
            Protocol::SetLocalPlayerAsInitializedPacket(_) => {
                self.spawn_in_world(conn, server).await?;
            }
            Protocol::TextPacket(text) => self.chat(server, text),
            Protocol::InteractPacket(interact) => {
                if matches!(interact.action, InteractAction::OpenInventory) {
                    self.open_inventory(conn).await?;
                }
            }
            Protocol::ContainerClosePacket(close) => {
                if self.open_window.take().is_some() {
                    conn.send(&[Protocol::ContainerClosePacket(Box::new(
                        bedrock::protocol::v685::packets::ContainerClosePacket {
                            container_id: close.container_id.clone(),
                            container_type: close.container_type.clone(),
                            server_initiated_close: false,
                        },
                    ))])
                    .await?;
                }
            }
            Protocol::InventoryTransactionPacket(transaction) => {
                use bedrock::protocol::v662::types::InventoryTransactionData as Data;
                match &transaction.data {
                    Data::ItemUse(data) => self.item_use(conn, server, data).await?,
                    Data::Normal => {
                        self.inventory_transaction(conn, server, &transaction.actions).await?;
                    }
                    _ => {}
                }
            }
            Protocol::MobEquipmentPacket(held) => {
                let stack = Stack::from_net(&held.item);
                let window = i32::from(held.container_id.0);
                let (slot, selected) = (held.slot, held.selected_slot);
                server.with_inventory(self.info.id, |inventory| {
                    if window == WINDOW_INVENTORY {
                        inventory.held = usize::try_from(selected).map_or(0, |s| s.min(8));
                        if let Some(target) = usize::try_from(slot).ok().and_then(|s| inventory.slots.get_mut(s)) {
                            *target = stack;
                        }
                    } else if window == WINDOW_OFFHAND {
                        inventory.offhand = stack;
                    }
                });
            }
            Protocol::RequestChunkRadiusPacket(request) => {
                let wanted = world::accepted_radius(request.chunk_radius);
                // A client that keeps changing its view distance must not make the server
                // build and send the whole area again and again.
                if wanted != self.radius
                    && self.last_radius_change.elapsed() >= Duration::from_secs(2)
                {
                    self.last_radius_change = Instant::now();
                    self.radius = wanted;
                    world::send_radius_update(conn, wanted).await?;
                    self.tracker.reset();
                    self.follow_with_chunks(conn, server).await?;
                } else {
                    world::send_radius_update(conn, self.radius).await?;
                }
            }
            Protocol::PlayerActionPacket(action) => {
                let position = (
                    action.block_position.x,
                    action.block_position.y as i32,
                    action.block_position.z,
                );
                if matches!(action.action, PlayerActionType::Respawn) {
                    if self.dead {
                        self.respawn(conn, server).await?;
                    }
                } else {
                    self.block_action(conn, server, &action.action, Some(position)).await?;
                }
            }
            Protocol::SetDefaultGameTypePacket(request) => {
                // The settings screen of the game: the player changed the game mode.
                match Mode::from_game_type(&request.default_game_type) {
                    Some(mode) => self.set_mode(conn, server, mode).await?,
                    None => debug!("{}: unknown game mode requested", self.info.name),
                }
            }
            Protocol::RespawnPacket(respawn) => {
                if matches!(respawn.state, PlayerRespawnState::ClientReadyToSpawn) {
                    conn.send(&[respawn_packet(self.info.id, PlayerRespawnState::ReadyToSpawn)])
                        .await?;
                }
            }
            Protocol::MovePlayerPacket(_) => {}
            other => debug!("{}: {}", self.info.name, short(other)),
        }
        Ok(())
    }

    /// The packet for a movement event, or `None` for every other event (and for the
    /// player's own movement).
    fn movement_packet(&self, event: &Event) -> Option<Protocol> {
        match event {
            Event::Moved { id, state } if *id != self.info.id && self.spawned => {
                Some(move_packet(*id, state))
            }
            &Event::EntityMoved { id, position, on_ground } if self.spawned => Some(
                Protocol::MoveActorAbsolutePacket(Box::new(MoveActorAbsolutePacket {
                    move_data: MoveActorAbsoluteData {
                        actor_runtime_id: ActorRuntimeID(id as u64),
                        header: i8::from(on_ground),
                        position,
                        rotation_x: 0,
                        rotation_y: 0,
                        rotation_y_head: 0,
                    },
                })),
            ),
            _ => None,
        }
    }

    /// Passes on everything that is waiting. Movements are sent together in one batch,
    /// which saves compression and encryption work when many players are online.
    pub async fn handle_events(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        events: Vec<Event>,
    ) -> Result<(), BoxError> {
        let mut moves = Vec::new();
        for event in events {
            if let Some(packet) = self.movement_packet(&event) {
                moves.push(packet);
                continue;
            }
            if !moves.is_empty() {
                conn.send(&std::mem::take(&mut moves)).await?;
            }
            self.handle_event(conn, server, event).await?;
        }
        if !moves.is_empty() {
            conn.send(&moves).await?;
        }
        Ok(())
    }

    /// Handles something another connection published.
    async fn handle_event(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        event: Event,
    ) -> Result<(), BoxError> {
        match event {
            Event::Animate { id, animation } => {
                let event = match animation {
                    Animation::Hurt => ActorEvent::Hurt,
                    Animation::Death => ActorEvent::Death,
                    Animation::Totem => ActorEvent::TalismanActivate,
                };
                conn.send(&[event_packet(id, event)]).await?;
            }
            Event::Translated { message, parameters } => {
                conn.send(&[translated(&message, parameters)]).await?;
            }
            Event::System { message } => {
                conn.send(&[system_message(&message)]).await?;
            }
            Event::Chat { name, xuid, message } => {
                conn.send(&[chat_packet(&name, &xuid, &message)]).await?;
            }
            Event::Block { x, y, z, hash } => {
                conn.send(&[block_update(x, y, z, hash)]).await?;
            }
            Event::Level { event_id, position, data, except } => {
                if except != Some(self.info.id) {
                    conn.send(&[level_event(event_id, position, data)]).await?;
                }
            }
            Event::ItemSpawn { id, stack, position, velocity } if self.spawned => {
                conn.send(&[item_entity_packet(id, &stack, position, velocity)]).await?;
            }
            Event::TntSpawn { id, position, velocity, fuse } if self.spawned => {
                conn.send(&[tnt_packet(id, position, velocity, fuse)]).await?;
            }
            Event::EntityRemoved { id } => {
                conn.send(&[Protocol::RemoveActorPacket(Box::new(RemoveActorPacket {
                    target_actor_id: ActorUniqueID(id),
                }))])
                .await?;
            }
            Event::Pickup { item, taker, slots } => {
                let mut packets = vec![
                    Protocol::TakeItemActorPacket(Box::new(TakeItemActorPacket {
                        item_runtime_id: ActorRuntimeID(item as u64),
                        actor_runtime_id: ActorRuntimeID(taker as u64),
                    })),
                    Protocol::RemoveActorPacket(Box::new(RemoveActorPacket {
                        target_actor_id: ActorUniqueID(item),
                    })),
                ];
                if taker == self.info.id {
                    packets.extend(slots.iter().map(|(slot, stack)| slot_packet(*slot, stack)));
                }
                conn.send(&packets).await?;
            }
            Event::Blocks { changes } => {
                let packets: Vec<Protocol> = changes
                    .iter()
                    .map(|&(x, y, z, hash)| block_update(x, y, z, hash))
                    .collect();
                for group in packets.chunks(256) {
                    conn.send(group).await?;
                }
            }
            Event::Sound { sound, position } => {
                conn.send(&[sound_packet(sound, position)]).await?;
            }
            Event::Hurt { target, amount, cause } if target == self.info.id => {
                self.damage(conn, server, amount, cause).await?;
            }
            Event::ListAdd(other) if other.id != self.info.id => {
                conn.send(&[player_list_add(&[other])]).await?;
            }
            Event::Spawn(other) if other.id != self.info.id && self.spawned => {
                let state = server.state_of(other.id);
                if let Some(state) = state {
                    conn.send(&[add_player_packet(&other, &state)]).await?;
                }
            }
            Event::Left { id, uuid, name } if id != self.info.id => {
                conn.send(&[
                    Protocol::RemoveActorPacket(Box::new(RemoveActorPacket {
                        target_actor_id: ActorUniqueID(id),
                    })),
                    player_list_remove(uuid),
                    system_message(&format!("§e{name} left the game")),
                ])
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The client is in the world: show it to the others and the others to it.
    async fn spawn_in_world(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<(), BoxError> {
        if self.spawned {
            return Ok(());
        }
        self.spawned = true;
        self.state.spawned = true;
        server.update_state(self.info.id, self.state);
        info!("{} is in the world", self.info.name);

        let mut packets = Vec::new();
        for (other, state) in server.others(self.info.id) {
            if state.spawned {
                packets.push(add_player_packet(&other, &state));
            }
        }
        if !packets.is_empty() {
            conn.send(&packets).await?;
        }
        // Items and TNT that were already there.
        let entities: Vec<Protocol> = server
            .entities()
            .iter()
            .map(|entity| match entity.spawn_event() {
                Event::TntSpawn { id, position, velocity, fuse } => tnt_packet(id, position, velocity, fuse),
                Event::ItemSpawn { id, stack, position, velocity } => {
                    item_entity_packet(id, &stack, position, velocity)
                }
                _ => unreachable!("entities spawn as items or TNT"),
            })
            .collect();
        if !entities.is_empty() {
            conn.send(&entities).await?;
        }
        server.publish(Event::Spawn(self.info.clone()));
        server.publish(Event::System {
            message: format!("§e{} joined the game", self.info.name),
        });
        Ok(())
    }

    /// Sends the chunks around the player when the player entered another chunk.
    async fn follow_with_chunks(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<(), BoxError> {
        if let Some(center) = self.tracker.moved_to(self.state.position.0, self.state.position.2) {
            world::send_chunks(conn, server, &mut self.tracker, center, self.radius).await?;
        }
        Ok(())
    }

    fn chat(&mut self, server: &Server, text: &bedrock::protocol::v685::packets::TextPacket<Protocol>) {
        // Only plain chat is accepted from a client.
        let TextPacketType::Chat { message, .. } = &text.message_type else {
            return;
        };
        let now = Instant::now();
        while self
            .chat_times
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(5))
        {
            self.chat_times.pop_front();
        }
        if self.chat_times.len() >= 5 {
            return; // more than five messages in five seconds
        }
        self.chat_times.push_back(now);

        let message: String = message
            .chars()
            .filter(|&c| !hidden_char(c))
            .take(MAX_CHAT_CHARS)
            .collect();
        if message.trim().is_empty() {
            return;
        }
        info!("<{}> {message}", self.info.name);
        server.publish(Event::Chat {
            name: self.info.name.clone(),
            xuid: self.info.xuid.clone(),
            message,
        });
    }

    /// The abilities packet for the current game mode and flight state.
    fn abilities_packet(&self) -> Protocol {
        Protocol::UpdateAbilitiesPacket(Box::new(UpdateAbilitiesPacket {
            data: abilities(self.mode, self.info.id, self.flying),
        }))
    }

    /// The player starts or stops flying. Only creative and spectator players may; for
    /// anybody else the client is told its abilities again, which undoes the flight.
    async fn set_flying(
        &mut self,
        conn: &mut Connection<Protocol>,
        on: bool,
    ) -> Result<(), BoxError> {
        if on && !self.mode.may_fly() {
            debug!("{} tried to fly in {:?}", self.info.name, self.mode);
            conn.send(&[self.abilities_packet()]).await?;
            return Ok(());
        }
        if self.flying != on {
            self.flying = on;
            self.fall.reset();
            debug!("{} {} flying", self.info.name, if on { "started" } else { "stopped" });
        }
        Ok(())
    }

    /// Switches the game mode of the player (from the settings screen of the client).
    async fn set_mode(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        mode: Mode,
    ) -> Result<(), BoxError> {
        if self.mode == mode || self.dead {
            return Ok(());
        }
        info!("{} switched from {:?} to {:?}", self.info.name, self.mode, mode);
        self.mode = mode;
        self.state.mode = mode;
        server.update_state(self.info.id, self.state);
        self.flying = mode.is_spectator();
        self.fall.reset();
        self.stop_digging(server);
        conn.send(&[
            Protocol::SetPlayerGameTypePacket(Box::new(SetPlayerGameTypePacket {
                player_game_type: mode.game_type(),
            })),
            self.abilities_packet(),
        ])
        .await?;
        Ok(())
    }

    fn inventory(&self, server: &Server) -> Inventory {
        server
            .with_inventory(self.info.id, |inventory| inventory.clone())
            .unwrap_or_default()
    }

    fn eyes(&self) -> (f32, f32, f32) {
        let (x, y, z) = self.state.position;
        (x, y + EYE_OFFSET, z)
    }

    /// A step of digging (or a flight toggle) that the client reports.
    async fn block_action(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        action: &PlayerActionType,
        position: Option<(i32, i32, i32)>,
    ) -> Result<(), BoxError> {
        match action {
            PlayerActionType::StartDestroyBlock => {
                if let Some(position) = position {
                    self.start_digging(server, position);
                }
            }
            PlayerActionType::AbortDestroyBlock | PlayerActionType::StopDestroyBlock => {
                self.stop_digging(server);
            }
            PlayerActionType::CrackBlock | PlayerActionType::ContinueDestroyBlock => {
                // The player moved on to another block without letting go.
                if let Some(position) = position
                    && self.digging != Some(position)
                {
                    self.start_digging(server, position);
                }
            }
            PlayerActionType::PredictDestroyBlock => {
                if let Some(position) = position {
                    self.destroy_block(conn, server, position).await?;
                }
            }
            PlayerActionType::StartFlying => self.set_flying(conn, true).await?,
            PlayerActionType::StopFlying => self.set_flying(conn, false).await?,
            _ => {}
        }
        Ok(())
    }

    /// The player started to dig a block: every client shows the crack overlay, as the
    /// vanilla server does. Creative players break blocks at once, so nothing to show.
    fn start_digging(&mut self, server: &Server, (x, y, z): (i32, i32, i32)) {
        self.stop_digging(server);
        if self.mode != Mode::Survival || self.dead {
            return;
        }
        let hash = server.world().block(x, y, z);
        if hash == AIR {
            return;
        }
        let tool = blocks::tool(self.inventory(server).held_stack().name());
        let Some(ticks) = blocks::break_ticks(hash, tool) else {
            return; // bedrock does not crack
        };
        debug!("{} digs {x} {y} {z} ({ticks} ticks)", self.info.name);
        self.digging = Some((x, y, z));
        server.publish(Event::Level {
            event_id: LEVEL_START_BLOCK_CRACKING,
            position: (x as f32, y as f32, z as f32),
            data: (65_535 / ticks) as i32,
            except: None,
        });
    }

    /// Removes the crack overlay again.
    fn stop_digging(&mut self, server: &Server) {
        if let Some((x, y, z)) = self.digging.take() {
            server.publish(Event::Level {
                event_id: LEVEL_STOP_BLOCK_CRACKING,
                position: (x as f32, y as f32, z as f32),
                data: 0,
                except: None,
            });
        }
    }

    /// The player pressed the inventory button: open the player inventory window. The
    /// window belongs to no block and no other actor, so both are left empty like the
    /// vanilla server does (the actor ID is -1).
    async fn open_inventory(&mut self, conn: &mut Connection<Protocol>) -> Result<(), BoxError> {
        if self.open_window.is_some() {
            return Ok(());
        }
        let id = ContainerID::FIRST;
        self.open_window = Some((id.clone(), ContainerType::Inventory));
        let (x, y, z) = self.state.position;
        debug!("{} opens the inventory", self.info.name);
        conn.send(&[Protocol::ContainerOpenPacket(Box::new(ContainerOpenPacket {
            container_id: id,
            container_type: ContainerType::Inventory,
            position: NetworkBlockPosition {
                x: x.floor() as i32,
                y: y.floor() as i32 as u32,
                z: z.floor() as i32,
            },
            target_actor_id: ActorUniqueID(-1),
        }))])
        .await?;
        Ok(())
    }

    fn takes_damage(&self) -> bool {
        matches!(self.mode, Mode::Survival | Mode::Adventure) && !self.dead
    }

    /// Looks at the latest position: landing after a long fall hurts, the void kills.
    async fn track_fall(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<(), BoxError> {
        if !self.takes_damage() || self.flying {
            self.fall.reset();
            return Ok(());
        }
        let (x, y, z) = self.state.position;
        let on_ground = standing_on_ground(&server.world(), x, y, z);
        if let Some(damage) = self.fall.update(y, on_ground) {
            self.damage(conn, server, damage, "death.attack.fall").await?;
        }
        Ok(())
    }

    /// Takes health away; at zero the player dies.
    async fn damage(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        amount: f32,
        death_message: &str,
    ) -> Result<(), BoxError> {
        if !self.takes_damage() {
            return Ok(());
        }
        self.health = (self.health - amount).max(0.0);
        debug!("{} took {amount} damage, health {}", self.info.name, self.health);
        // A totem in either hand prevents death, except in the void.
        if self.health <= 0.0 && death_message != "death.attack.outOfWorld" && self.use_totem(conn, server).await? {
            self.health = 1.0;
            conn.send(&[health_packet(self.info.id, self.health)]).await?;
            return Ok(());
        }
        conn.send(&[health_packet(self.info.id, self.health)]).await?;
        if self.health > 0.0 {
            server.publish(Event::Animate {
                id: self.info.id,
                animation: Animation::Hurt,
            });
            return Ok(());
        }

        self.dead = true;
        self.state.dead = true;
        server.update_state(self.info.id, self.state);
        self.stop_digging(server);
        self.drop_everything(conn, server).await?;
        info!("{} died ({death_message})", self.info.name);
        server.publish(Event::Animate {
            id: self.info.id,
            animation: Animation::Death,
        });
        server.publish(Event::Translated {
            message: death_message.to_string(),
            parameters: vec![self.info.name.clone()],
        });
        conn.send(&[
            respawn_packet(self.info.id, PlayerRespawnState::SearchingForSpawn),
            Protocol::DeathInfoPacket(Box::new(DeathInfoPacket {
                death_cause_attack_name: death_message.to_string(),
                death_cause_message_list: vec![self.info.name.clone()],
            })),
        ])
        .await?;
        Ok(())
    }

    /// The player clicked "Respawn" on the death screen.
    async fn respawn(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<(), BoxError> {
        self.dead = false;
        self.state.dead = false;
        self.health = MAX_HEALTH;
        self.regen_seconds = 0;
        self.fall.reset();
        self.state.position = SPAWN;
        self.state.pitch = 0.0;
        self.state.yaw = 0.0;
        self.state.head_yaw = 0.0;
        self.state.on_ground = true;
        server.update_state(self.info.id, self.state);

        conn.send(&[
            Protocol::MovePlayerPacket(Box::new(MovePlayerPacket {
                player_runtime_id: ActorRuntimeID(self.info.id as u64),
                position: (SPAWN.0, SPAWN.1 + EYE_OFFSET, SPAWN.2),
                rotation: (0.0, 0.0),
                y_head_rotation: 0.0,
                position_mode: PlayerPositionMode::Teleport {
                    teleportation_cause: 0,
                    source_actor_type: 0,
                },
                on_ground: true,
                riding_runtime_id: ActorRuntimeID(0),
                tick: 0,
            })),
            attributes_packet(self.info.id),
            metadata_packet(self.info.id, &self.info.name),
        ])
        .await?;
        // The others lost the body when it died; show the player again.
        server.publish(Event::Spawn(self.info.clone()));
        // The chunk around the spawn point may have been left far behind.
        self.tracker.reset();
        self.follow_with_chunks(conn, server).await?;
        info!("{} respawned", self.info.name);
        Ok(())
    }

    /// Called once a second: health regeneration and the void.
    pub async fn tick(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<(), BoxError> {
        if !self.takes_damage() {
            return Ok(());
        }
        if self.state.position.1 < VOID_Y {
            return self.damage(conn, server, 4.0, "death.attack.outOfWorld").await;
        }
        if self.health < MAX_HEALTH {
            // Vanilla heals one point every four seconds while the player is well fed.
            self.regen_seconds += 1;
            if self.regen_seconds >= 4 {
                self.regen_seconds = 0;
                self.health = (self.health + 1.0).min(MAX_HEALTH);
                conn.send(&[health_packet(self.info.id, self.health)]).await?;
            }
        }
        Ok(())
    }

    /// Distance check from the eyes to the middle of a block.
    fn can_reach(&self, x: i32, y: i32, z: i32) -> bool {
        let limit = if self.mode.is_creative() {
            MAX_REACH_CREATIVE
        } else {
            MAX_REACH_SURVIVAL
        };
        let dx = x as f32 + 0.5 - self.state.position.0;
        let dy = y as f32 + 0.5 - (self.state.position.1 + EYE_OFFSET);
        let dz = z as f32 + 0.5 - self.state.position.2;
        dx * dx + dy * dy + dz * dz <= limit * limit
    }

    async fn use_totem(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<bool, BoxError> {
        let used = server.with_inventory(self.info.id, |inventory| {
            let held = inventory.held;
            if inventory.offhand.name() == TOTEM {
                inventory.offhand = Stack::default();
            } else if inventory.slots[held].name() == TOTEM {
                inventory.slots[held] = Stack::default();
            } else {
                return false;
            }
            true
        });
        if used != Some(true) {
            return Ok(false);
        }
        info!("{} was saved by a totem", self.info.name);
        let inventory = self.inventory(server);
        conn.send(&inventory_packets(&inventory)).await?;
        server.publish(Event::Animate {
            id: self.info.id,
            animation: Animation::Totem,
        });
        conn.send(&[level_event(LEVEL_SOUND_TOTEM, self.eyes(), 0)]).await?;
        Ok(true)
    }

    /// Vanilla: a dead survival player leaves everything behind.
    async fn drop_everything(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
    ) -> Result<(), BoxError> {
        let Some(old) = server.with_inventory(self.info.id, std::mem::take) else {
            return Ok(());
        };
        let (x, y, z) = self.state.position;
        for stack in old.slots.into_iter().chain([old.offhand]) {
            let velocity = (blocks::random() * 0.3 - 0.15, 0.3, blocks::random() * 0.3 - 0.15);
            server.drop_item(stack, (x, y + 0.5, z), velocity, THROWN_DELAY);
        }
        conn.send(&inventory_packets(&Inventory::default())).await?;
        Ok(())
    }

    /// The client moved items around in its inventory, or threw some out.
    async fn inventory_transaction(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        actions: &[InventoryAction<Protocol>],
    ) -> Result<(), BoxError> {
        if self.dead {
            return Ok(());
        }
        let creative = self.mode.is_creative();
        let thrown = server.with_inventory(self.info.id, |inventory| {
            let mut thrown = Vec::new();
            // How many of each item left the inventory in this transaction.
            let mut removed: std::collections::HashMap<i32, i32> = Default::default();
            for action in actions {
                let from = Stack::from_net(&action.from_item_descriptor);
                let to = Stack::from_net(&action.to_item_descriptor);
                match &action.source.source_type {
                    InventorySourceType::ContainerInventory(window)
                    | InventorySourceType::UntrackedInteractionUI(window)
                    | InventorySourceType::NonImplementedFeatureTODO(window) => {
                        *removed.entry(from.id).or_default() += i32::from(from.count);
                        *removed.entry(to.id).or_default() -= i32::from(to.count);
                        let slot = action.slot as usize;
                        if *window == WINDOW_INVENTORY && slot < SLOTS {
                            inventory.slots[slot] = to;
                        } else if *window == WINDOW_OFFHAND {
                            inventory.offhand = to;
                        }
                    }
                    InventorySourceType::WorldInteraction(_) => thrown.push(to),
                    _ => {}
                }
            }
            // A survival player can only throw what they really had.
            thrown.retain(|stack: &Stack| {
                creative || removed.get(&stack.id).copied().unwrap_or(0) >= i32::from(stack.count)
            });
            thrown
        });
        let (x, y, z) = self.state.position;
        let (yaw, pitch) = (self.state.yaw.to_radians(), self.state.pitch.to_radians());
        let velocity = (
            -yaw.sin() * pitch.cos() * 0.3,
            -pitch.sin() * 0.3 + 0.1,
            yaw.cos() * pitch.cos() * 0.3,
        );
        for stack in thrown.unwrap_or_default() {
            debug!("{} threw {} x{}", self.info.name, stack.name(), stack.count);
            server.drop_item(stack, (x, y + 1.3, z), velocity, THROWN_DELAY);
        }
        let _ = conn;
        Ok(())
    }

    /// Breaking and placing blocks.
    async fn item_use(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        data: &bedrock::protocol::v712::types::ItemUseTransactionData<Protocol>,
    ) -> Result<(), BoxError> {
        use bedrock::protocol::v662::enums::ItemUseInventoryTransactionType as Action;

        if self.dead {
            return Ok(());
        }

        let position = (
            data.block_position.x,
            data.block_position.y as i32,
            data.block_position.z,
        );
        match data.action_type {
            Action::Destroy => self.destroy_block(conn, server, position).await?,
            Action::Place => {
                let held = Stack::from_net(&data.held_item);
                // The client knows best what it holds (creative picks arrive only here).
                let slot = usize::try_from(data.hotbar_slot).map_or(0, |s| s.min(8));
                server.with_inventory(self.info.id, |inventory| {
                    inventory.held = slot;
                    inventory.slots[slot] = held.clone();
                });
                let click = blocks::Click {
                    face: i32::from(data.block_face),
                    point: data.click_position,
                    yaw: self.state.yaw,
                    pitch: self.state.pitch,
                };
                self.use_on_block(conn, server, position, click, held).await?;
            }
            Action::Use => {}
        }
        Ok(())
    }

    async fn destroy_block(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        (x, y, z): (i32, i32, i32),
    ) -> Result<(), BoxError> {
        let hash = server.world().block(x, y, z);
        if hash == AIR {
            return Ok(()); // already broken
        }
        let registry = blocks::get();
        let allowed = self.mode.can_build()
            && self.can_reach(x, y, z)
            // Bedrock and the like cannot be broken in survival.
            && (self.mode.is_creative() || registry.hardness(hash) >= 0.0);
        if !(allowed && server.world().replace_block(x, y, z, hash, AIR)) {
            // Put the block back on the client.
            conn.send(&[block_update(x, y, z, hash)]).await?;
            return Ok(());
        }
        debug!("{} broke the block at {x} {y} {z}", self.info.name);
        self.stop_digging(server);
        self.publish_block(server, x, y, z, AIR);
        // The breaking player shows the particles on their own.
        let middle = (x as f32 + 0.5, y as f32 + 0.5, z as f32 + 0.5);
        server.publish(Event::Level {
            event_id: LEVEL_PARTICLE_DESTROY_BLOCK,
            position: middle,
            data: hash,
            except: Some(self.info.id),
        });
        // The other half of a door or bed goes too.
        if let Some((px, py, pz)) = blocks::partner(hash, (x, y, z)) {
            let other = server.world().block(px, py, pz);
            if registry.name(other) == registry.name(hash) && server.world().set_block(px, py, pz, AIR) {
                self.publish_block(server, px, py, pz, AIR);
            }
        }
        if self.mode == Mode::Survival {
            let tool = blocks::tool(self.inventory(server).held_stack().name());
            for (name, count) in blocks::drops(registry.name(hash), tool) {
                if let Some(stack) = blocks::item_stack(&name, count) {
                    let velocity = (blocks::random() * 0.2 - 0.1, 0.2, blocks::random() * 0.2 - 0.1);
                    server.drop_item(stack, (middle.0, middle.1 - 0.2, middle.2), velocity, MINED_DELAY);
                }
            }
        }
        Ok(())
    }

    /// One item of the held stack was used up (survival).
    async fn consume(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        becomes: Option<Stack>,
    ) -> Result<(), BoxError> {
        if self.mode != Mode::Survival {
            return Ok(());
        }
        let changed = server.with_inventory(self.info.id, |inventory| {
            let slot = inventory.held;
            let stack = &mut inventory.slots[slot];
            stack.count = stack.count.saturating_sub(1);
            if stack.is_empty() {
                *stack = becomes.unwrap_or_default();
            }
            (slot, stack.clone())
        });
        if let Some((slot, stack)) = changed {
            conn.send(&[slot_packet(slot, &stack)]).await?;
        }
        Ok(())
    }

    /// A click on a block: light TNT, open a door, or place what is in the hand.
    async fn use_on_block(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        (x, y, z): (i32, i32, i32),
        click: blocks::Click,
        held: Stack,
    ) -> Result<(), BoxError> {
        if !self.mode.can_build() || !self.can_reach(x, y, z) {
            return Ok(());
        }
        let registry = blocks::get();
        let clicked = server.world().block(x, y, z);
        let item = held.name();

        if registry.name(clicked) == "tnt" && matches!(item, "flint_and_steel" | "fire_charge") {
            if server.world().replace_block(x, y, z, clicked, AIR) {
                self.publish_block(server, x, y, z, AIR);
                server.prime_tnt((x as f32 + 0.5, y as f32, z as f32 + 0.5), TNT_FUSE);
                if item == "fire_charge" {
                    self.consume(conn, server, None).await?;
                }
            }
            return Ok(());
        }

        // Doors, trapdoors and fence gates open and close (iron ones need redstone).
        if let Some(&Prop::Byte(open)) = registry.prop(clicked, "open_bit")
            && !self.sneaking
            && !registry.name(clicked).starts_with("iron_")
        {
            let toggle = |server: &Server, x, y, z| {
                let hash = server.world().block(x, y, z);
                let changed = blocks::get().with(hash, "open_bit", Prop::Byte(1 - open));
                if server.world().replace_block(x, y, z, hash, changed) {
                    server.publish(Event::Block { x, y, z, hash: changed });
                }
            };
            toggle(server, x, y, z);
            if let Some((px, py, pz)) = blocks::partner(clicked, (x, y, z)) {
                toggle(server, px, py, pz);
            }
            return Ok(());
        }

        if held.is_empty() {
            return Ok(());
        }
        let (dx, dy, dz) = match click.face {
            0 => (0, -1, 0),
            1 => (0, 1, 0),
            2 => (0, 0, -1),
            3 => (0, 0, 1),
            4 => (-1, 0, 0),
            5 => (1, 0, 0),
            _ => return Err("the client clicked on a face that does not exist".into()),
        };
        let target = (x + dx, y + dy, z + dz);
        let full = format!("minecraft:{item}");
        let default = items::get().block_of(&full).or_else(|| registry.default_of(item));

        // A slab on the open half of the same slab makes a double slab.
        if item.ends_with("_slab") {
            let double = item.replace("_slab", "_double_slab");
            let open_half = |hash, face: i32| {
                let top = registry.prop(hash, "minecraft:vertical_half") == Some(&Prop::Str("top".into()));
                (face == 1 && !top) || (face == 0 && top)
            };
            let spot = if registry.name(clicked) == item && open_half(clicked, click.face) {
                Some((x, y, z))
            } else {
                (registry.name(server.world().block(target.0, target.1, target.2)) == item).then_some(target)
            };
            if let (Some((sx, sy, sz)), Some(hash)) = (spot, registry.default_of(&double)) {
                if server.world().set_block(sx, sy, sz, hash) {
                    self.publish_block(server, sx, sy, sz, hash);
                    self.consume(conn, server, None).await?;
                }
                return Ok(());
            }
        }

        let placements = if item == "flint_and_steel" {
            registry.default_of("fire").map(|fire| vec![(target, fire)]).unwrap_or_default()
        } else {
            blocks::placement(&full, default, target, click)
        };
        if placements.is_empty() {
            return Ok(()); // not something that can be placed
        }
        let free = placements.iter().all(|&((px, py, pz), hash)| {
            let soft = ["grass_block", "stone", "dirt"];
            let solid = !["torch", "button", "sign", "wire", "rail", "sapling", "flower"]
                .iter()
                .any(|s| registry.name(hash).contains(s))
                || soft.contains(&registry.name(hash));
            let current = server.world().block(px, py, pz);
            (world::MIN_Y..=world::MAX_Y).contains(&py)
                && matches!(registry.name(current), "air" | "water" | "flowing_water" | "short_grass" | "fire")
                && !(solid && self.player_occupies(px, py, pz))
        });
        if free {
            for &((px, py, pz), hash) in &placements {
                server.world().set_block(px, py, pz, hash);
                self.publish_block(server, px, py, pz, hash);
            }
            debug!("{} placed {item} at {target:?}", self.info.name);
            if item != "flint_and_steel" {
                // An emptied bucket stays in the hand.
                let becomes = item
                    .ends_with("_bucket")
                    .then(|| blocks::item_stack("bucket", 1))
                    .flatten();
                self.consume(conn, server, becomes).await?;
            }
        } else {
            // Undo what the client drew on its own.
            let mut packets = Vec::new();
            for &((px, py, pz), _) in &placements {
                packets.push(block_update(px, py, pz, server.world().block(px, py, pz)));
            }
            let inventory = self.inventory(server);
            packets.push(slot_packet(inventory.held, inventory.held_stack()));
            conn.send(&packets).await?;
        }
        Ok(())
    }

    fn player_occupies(&self, x: i32, y: i32, z: i32) -> bool {
        let (px, py, pz) = self.state.position;
        let inside_x = (px - 0.3..=px + 0.3).contains(&(x as f32 + 0.5))
            || ((x as f32)..(x as f32 + 1.0)).contains(&px);
        let inside_z = (pz - 0.3..=pz + 0.3).contains(&(z as f32 + 0.5))
            || ((z as f32)..(z as f32 + 1.0)).contains(&pz);
        let inside_y = (y as f32) < py + 1.8 && (y as f32 + 1.0) > py;
        inside_x && inside_z && inside_y
    }

    fn publish_block(&self, server: &Server, x: i32, y: i32, z: i32, hash: i32) {
        server.publish(Event::Block { x, y, z, hash });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fall(tracker: &mut FallTracker, from: f32, to: f32) -> Option<f32> {
        // The player drops from `from` to `to` in steps, then touches the ground.
        let mut y = from;
        assert_eq!(tracker.update(y, true), None);
        while y > to {
            y = (y - 0.5).max(to);
            if y > to {
                assert_eq!(tracker.update(y, false), None);
            }
        }
        tracker.update(to, true)
    }

    #[test]
    fn fall_damage_follows_vanilla() {
        let mut tracker = FallTracker::default();
        assert_eq!(fall(&mut tracker, 70.0, 67.0), None, "three blocks are free");
        assert_eq!(fall(&mut tracker, 70.0, 66.0), Some(1.0));
        assert_eq!(fall(&mut tracker, 80.0, 70.0), Some(7.0));
        assert_eq!(fall(&mut tracker, 70.5, 70.0), None, "a step down");
    }

    #[test]
    fn a_jump_does_not_hurt() {
        let mut tracker = FallTracker::default();
        assert_eq!(tracker.update(64.0, true), None);
        for y in [64.4, 64.9, 65.2, 65.25, 65.0, 64.5, 64.1] {
            assert_eq!(tracker.update(y, false), None);
        }
        assert_eq!(tracker.update(64.0, true), None);
    }

    #[test]
    fn ground_detection_uses_the_blocks_below() {
        let world = world::World::new();
        assert!(standing_on_ground(&world, 0.5, 64.0, 0.5), "on the grass");
        assert!(!standing_on_ground(&world, 0.5, 64.6, 0.5), "in the air");
        assert!(!standing_on_ground(&world, 0.5, 70.0, 0.5), "high in the air");
    }

    #[test]
    fn abilities_match_the_game_mode() {
        let bit = |values: u32, n: u32| values & (1 << n) != 0;
        for mode in [Mode::Survival, Mode::Creative, Mode::Adventure, Mode::Spectator] {
            let layer = &abilities(mode, 1, false).layers[0];
            assert_eq!(layer.abilities_set, 0x7FFFF, "every ability is defined");
            assert_eq!(layer.ability_values & !layer.abilities_set, 0);
        }
        let survival = abilities(Mode::Survival, 1, false).layers[0].ability_values;
        assert!(bit(survival, 0) && bit(survival, 1), "can build and mine");
        assert!(!bit(survival, 8) && !bit(survival, 10), "not invulnerable, cannot fly");
        let creative = abilities(Mode::Creative, 1, false).layers[0].ability_values;
        assert!(bit(creative, 8) && bit(creative, 10) && bit(creative, 11));
        assert!(!bit(creative, 9), "creative players start on the ground");
        let adventure = abilities(Mode::Adventure, 1, false).layers[0].ability_values;
        assert!(!bit(adventure, 0) && !bit(adventure, 1), "cannot build or mine");
    }

    #[test]
    fn flying_is_only_possible_with_the_ability() {
        let bit = |values: u32, n: u32| values & (1 << n) != 0;
        let flying = abilities(Mode::Creative, 1, true).layers[0].ability_values;
        assert!(bit(flying, 9), "a flying creative player has the flying bit");
        let survival = abilities(Mode::Survival, 1, true).layers[0].ability_values;
        assert!(!bit(survival, 9), "a survival player never flies");
        assert!(Mode::Creative.may_fly() && !Mode::Survival.may_fly());
    }

    #[test]
    fn game_modes_round_trip() {
        for mode in [Mode::Survival, Mode::Creative, Mode::Adventure, Mode::Spectator] {
            assert_eq!(Mode::from_game_type(&mode.game_type()), Some(mode));
        }
    }

    #[test]
    fn chat_hides_colour_codes_and_invisible_characters() {
        assert!(hidden_char('§'));
        assert!(hidden_char('\u{202E}'));
        assert!(hidden_char('\n'));
        assert!(!hidden_char('a'));
    }
}
