//! A test bot for RustMc: joins like a real client and prints a summary of what the server
//! sent. Usage:
//!   cargo run --example bot -- 127.0.0.1:19132 NAME ROLE
//! Roles: actor, watcher, mover, faller, dier, digger (survival dig with crack overlay),
//! creative (asks for creative mode in the settings, then flies and drops without damage).
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use bedrock::auth::ClientData;
use bedrock::network::login::{ClientIdentity, NetworkSettings};
use bedrock::network::tokio::{Client, Connection};
use bedrock::protocol::v662::enums::{
    GameType, ItemUseInventoryTransactionType, PlayStatus, PlayerActionType, ResourcePackResponse,
    TextPacketType,
};
use bedrock::protocol::v662::packets::{
    ClientToServerHandshakePacket, InventoryTransactionPacket, LoginPacket, PlayerActionPacket,
    RequestChunkRadiusPacket, RequestNetworkSettingsPacket, ResourcePackClientResponsePacket,
    SetDefaultGameTypePacket, SetLocalPlayerAsInitializedPacket,
};
use bedrock::protocol::v662::types::{
    ActorRuntimeID, InventoryTransactionData, NetworkBlockPosition, NetworkItemStackDescriptor,
};
use bedrock::protocol::v712::types::ItemUseTransactionData;
use bedrock::protocol::{ProtoVersion, V766};
use tokio::time::{Instant, timeout};

type Protocol = V766;
type BoxError = Box<dyn std::error::Error>;
const PROTOCOL: i32 = Protocol::PROTOCOL_VERSION.cast_signed();

const START_FLYING: u128 = 1 << 42;

fn name_of(packet: &Protocol) -> String {
    format!("{packet:?}")
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or("?")
        .to_string()
}

async fn recv_one(conn: &mut Connection<Protocol>) -> Result<Protocol, BoxError> {
    let batch = conn.recv().await?;
    batch.into_iter().next().ok_or_else(|| "connection closed".into())
}

async fn login(conn: &mut Connection<Protocol>, identity: &ClientIdentity) -> Result<(), BoxError> {
    conn.send(&[Protocol::RequestNetworkSettingsPacket(Box::new(
        RequestNetworkSettingsPacket {
            client_network_version: PROTOCOL,
        },
    ))])
    .await?;
    let Protocol::NetworkSettingsPacket(settings) = recv_one(conn).await? else {
        return Err("expected network settings".into());
    };
    let settings = NetworkSettings::from_wire(
        settings.compression_algorithm as u16,
        settings.compression_threshold,
    )?;
    conn.enable_compression(settings.compression);
    conn.send(&[Protocol::LoginPacket(Box::new(LoginPacket {
        client_network_version: PROTOCOL,
        connection_request: identity.request().to_vec(),
    }))])
    .await?;
    loop {
        match recv_one(conn).await? {
            Protocol::ServerToClientHandshakePacket(handshake) => {
                conn.enable_encryption(identity.finish_encryption(&handshake.handshake_web_token)?);
                conn.send(&[Protocol::ClientToServerHandshakePacket(Box::new(
                    ClientToServerHandshakePacket {},
                ))])
                .await?;
            }
            Protocol::PlayStatusPacket(p) => match p.status {
                PlayStatus::LoginSuccess => return Ok(()),
                status => return Err(format!("login rejected: {status:?}").into()),
            },
            Protocol::DisconnectPacket(p) => return Err(format!("disconnected: {:?}", p.message).into()),
            other => return Err(format!("unexpected packet during login: {other:?}").into()),
        }
    }
}

fn auth_input(position: (f32, f32, f32), tick: u64, flags: u128) -> Protocol {
    Protocol::PlayerAuthInputPacket(Box::new(
        bedrock::protocol::v766::packets::PlayerAuthInputPacket {
            player_rotation: (0.0, 0.0),
            player_position: position,
            move_vector: (0.0, 0.0),
            player_head_rotation: 0.0,
            input_data: flags,
            input_mode: bedrock::protocol::v662::enums::InputMode::Touch,
            play_mode: bedrock::protocol::v766::packets::ClientPlayMode::Normal,
            new_interaction_model: bedrock::protocol::v662::enums::NewInteractionModel::Touch,
            interact_rotation: (0.0, 0.0),
            client_tick: tick,
            velocity: (0.0, 0.0, 0.0),
            item_use_transaction: None,
            item_stack_request: None,
            player_block_actions: None,
            client_predicted_vehicle: None,
            analog_move_vector: (0.0, 0.0),
            camera_orientation: (0.0, 0.0, 0.0),
            raw_move_vector: (0.0, 0.0),
        },
    ))
}

fn nothing() -> NetworkItemStackDescriptor {
    NetworkItemStackDescriptor {
        id: 0,
        stack_size: None,
        aux_value: None,
        net_id_variant: None,
        block_runtime_id: None,
        user_data_buffer: None,
    }
}

fn destroy(x: i32, y: u32, z: i32) -> Protocol {
    Protocol::InventoryTransactionPacket(Box::new(InventoryTransactionPacket {
        legacy_request_id: 0,
        legacy_set_item_slots: None,
        actions: vec![],
        data: InventoryTransactionData::ItemUse(ItemUseTransactionData {
            action_type: ItemUseInventoryTransactionType::Destroy,
            trigger_type: 0,
            block_position: NetworkBlockPosition { x, y, z },
            block_face: 1,
            hotbar_slot: 0,
            held_item: nothing(),
            player_position: (0.5, 65.62, 0.5),
            click_position: (0.0, 0.0, 0.0),
            block_runtime_id: 0,
            client_prediction: 0,
        }),
    }))
}

fn player_action(runtime_id: u64, action: PlayerActionType, x: i32, y: u32, z: i32) -> Protocol {
    Protocol::PlayerActionPacket(Box::new(PlayerActionPacket {
        player_runtime_id: ActorRuntimeID(runtime_id),
        action,
        block_position: NetworkBlockPosition { x, y, z },
        result_pos: NetworkBlockPosition { x: 0, y: 0, z: 0 },
        face: 1,
    }))
}

/// The "vanilla" role: dig with a crack overlay, loot the drop, throw an item, place and
/// light TNT, and survive it with a totem.
fn script(step: u32, runtime_id: u64, items: &[NetworkItemStackDescriptor]) -> Vec<Protocol> {
    use bedrock::protocol::v662::types::{
        BlockPos, InventoryAction, InventorySource, PlayerBlockActionData,
    };
    use bedrock::protocol::v662::enums::InventorySourceType;
    let place = |x, y, z, slot: usize| {
        let mut packet = destroy(x, y, z);
        if let Protocol::InventoryTransactionPacket(t) = &mut packet
            && let InventoryTransactionData::ItemUse(data) = &mut t.data
        {
            data.action_type = ItemUseInventoryTransactionType::Place;
            data.hotbar_slot = slot as i32;
            data.held_item = items[slot].clone();
        }
        packet
    };
    match step {
        1 => {
            println!("[bot] digging 2 63 0 (sent inside the movement packet)");
            let mut packet = auth_input((0.5, 65.62, 0.5), 1, 1 << 35);
            if let Protocol::PlayerAuthInputPacket(input) = &mut packet {
                input.player_block_actions = Some(vec![PlayerBlockActionData {
                    action_type: PlayerActionType::StartDestroyBlock,
                    position: Some(BlockPos { x: 2, y: 63, z: 0 }),
                    facing: Some(1),
                }]);
            }
            vec![packet]
        }
        2 => vec![destroy(2, 63, 0)],
        4 => {
            println!("[bot] walking to the drop");
            vec![auth_input((2.5, 64.62, 0.5), 4, 0)]
        }
        6 => {
            println!("[bot] throwing one stone");
            let mut one = items[1].clone();
            one.stack_size = Some(1);
            let mut rest = items[1].clone();
            rest.stack_size = Some(63);
            vec![
                auth_input((0.5, 65.62, 0.5), 6, 0),
                Protocol::InventoryTransactionPacket(Box::new(InventoryTransactionPacket {
                    legacy_request_id: 0,
                    legacy_set_item_slots: None,
                    actions: vec![
                        InventoryAction {
                            source: InventorySource { source_type: InventorySourceType::ContainerInventory(0) },
                            slot: 1,
                            from_item_descriptor: items[1].clone(),
                            to_item_descriptor: rest,
                        },
                        InventoryAction {
                            source: InventorySource { source_type: InventorySourceType::WorldInteraction(0) },
                            slot: 0,
                            from_item_descriptor: nothing(),
                            to_item_descriptor: one,
                        },
                    ],
                    data: InventoryTransactionData::Normal,
                })),
            ]
        }
        8 => {
            println!("[bot] placing TNT and lighting it");
            vec![place(-3, 63, 0, 4), place(-3, 64, 0, 5)]
        }
        9 => {
            println!("[bot] holding a totem");
            vec![Protocol::MobEquipmentPacket(Box::new(
                bedrock::protocol::v662::packets::MobEquipmentPacket {
                    target_runtime_id: ActorRuntimeID(runtime_id),
                    item: items[6].clone(),
                    slot: 6,
                    selected_slot: 6,
                    container_id: bedrock::protocol::v662::enums::ContainerID(0),
                },
            ))]
        }
        _ => vec![],
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let mut args = std::env::args().skip(1);
    let addr: SocketAddr = args.next().unwrap_or_else(|| "127.0.0.1:19132".into()).parse()?;
    let name = args.next().unwrap_or_else(|| "Bot".into());
    let role = args.next().unwrap_or_else(|| "actor".into());

    let client_data = ClientData::offline(Protocol::GAME_VERSION, &addr.to_string(), &name);
    let identity = ClientIdentity::offline(ClientIdentity::generate_key(), &name, &client_data)?;
    let mut conn = Client::new().timeout(Duration::from_secs(30)).connect::<Protocol>(addr).await?;
    login(&mut conn, &identity).await?;
    println!("[{name}] logged in");

    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    let mut runtime_id = 0u64;
    let mut spawned = false;
    let mut acted = false;
    let mut moved = 0u64;
    let started = Instant::now();
    let mut items: Vec<NetworkItemStackDescriptor> = Vec::new();
    let mut step = 0u32;
    let mut last_step = Instant::now();
    let run_for = Duration::from_secs(match role.as_str() {
        "watcher" => 9,
        "dier" => 8,
        "digger" | "creative" => 8,
        "vanilla" => 12,
        _ => 6,
    });

    while started.elapsed() < run_for {
        if spawned && role == "vanilla" && items.len() > 6 && last_step.elapsed() >= Duration::from_millis(600) {
            last_step = Instant::now();
            step += 1;
            for packet in script(step, runtime_id, &items) {
                conn.send(&[packet]).await?;
            }
        }
        if role == "vanilla" {
            // Items on the move send packets all the time, so do not wait for silence.
        }
        let wait = if role == "vanilla" { 100 } else { 500 };
        let Ok(batch) = timeout(Duration::from_millis(wait), conn.recv()).await else {
            if spawned && (role == "faller" || role == "dier") {
                // Drop from a height onto the ground: the server must hurt (or kill) us.
                let script: &[f32] = if role == "faller" {
                    &[65.62, 65.62, 90.0, 80.0, 70.0, 65.62, 65.62]
                } else {
                    &[65.62, 65.62, 130.0, 110.0, 90.0, 70.0, 65.62, 65.62]
                };
                if let Some(&eye_y) = script.get(moved as usize) {
                    moved += 1;
                    println!("[{name}] input step {moved}: eye y {eye_y}");
                    conn.send(&[auth_input((0.5, eye_y, 0.5), moved, 0)]).await?;
                }
            }
            if spawned && role == "creative" {
                moved += 1;
                match moved {
                    1 => {
                        println!("[{name}] asking for creative mode (settings screen)");
                        conn.send(&[Protocol::SetDefaultGameTypePacket(Box::new(
                            SetDefaultGameTypePacket {
                                default_game_type: GameType::Creative,
                            },
                        ))])
                        .await?;
                    }
                    2 => {
                        println!("[{name}] double jump: start flying");
                        conn.send(&[auth_input((0.5, 65.62, 0.5), moved, START_FLYING)]).await?;
                    }
                    3 => conn.send(&[auth_input((0.5, 120.0, 0.5), moved, 0)]).await?,
                    4 => conn.send(&[auth_input((0.5, 65.62, 0.5), moved, 0)]).await?,
                    _ => {}
                }
            }
            if spawned && role == "digger" {
                moved += 1;
                match moved {
                    1 => {
                        println!("[{name}] start digging 0 63 0");
                        conn.send(&[player_action(runtime_id, PlayerActionType::StartDestroyBlock, 0, 63, 0)])
                            .await?;
                    }
                    3 => {
                        println!("[{name}] block done: destroy");
                        conn.send(&[destroy(0, 63, 0)]).await?;
                    }
                    _ => {}
                }
            }
            if spawned && role == "mover" {
                // Walk far away from the spawn point; the server must send new chunks.
                moved += 1;
                let x = 100.0 + moved as f32 * 40.0;
                conn.send(&[auth_input((x, 65.62, 0.5), moved, 0)]).await?;
            }
            if spawned && !acted && role == "actor" {
                acted = true;
                // Chat, then break the grass block under the spawn point.
                conn.send(&[Protocol::TextPacket(Box::new(
                    bedrock::protocol::v685::packets::TextPacket {
                        message_type: TextPacketType::Chat {
                            player_name: name.clone(),
                            message: "hello from the bot".into(),
                        },
                        localize: false,
                        sender_xuid: String::new(),
                        platform_id: String::new(),
                        filtered_message: String::new(),
                    },
                ))])
                .await?;
                conn.send(&[destroy(0, 63, 0)]).await?;
                println!("[{name}] sent chat and a block break");
            }
            continue;
        };
        for packet in batch? {
            let kind = name_of(&packet);
            *seen.entry(kind.clone()).or_default() += 1;
            match &packet {
                Protocol::ResourcePacksInfoPacket(_) => {
                    conn.send(&[Protocol::ResourcePackClientResponsePacket(Box::new(
                        ResourcePackClientResponsePacket {
                            response: ResourcePackResponse::DownloadingFinished,
                            downloading_packs: vec![],
                        },
                    ))])
                    .await?;
                }
                Protocol::ResourcePackStackPacket(_) => {
                    conn.send(&[Protocol::ResourcePackClientResponsePacket(Box::new(
                        ResourcePackClientResponsePacket {
                            response: ResourcePackResponse::ResourcePackStackFinished,
                            downloading_packs: vec![],
                        },
                    ))])
                    .await?;
                }
                Protocol::StartGamePacket(start) => {
                    runtime_id = start.target_runtime_id.0;
                    println!("[{name}] StartGame: {} items in the item table", start.item_list.len());
                    conn.send(&[Protocol::RequestChunkRadiusPacket(Box::new(
                        RequestChunkRadiusPacket {
                            chunk_radius: 6,
                            max_chunk_radius: 6,
                        },
                    ))])
                    .await?;
                }
                Protocol::PlayStatusPacket(p) if matches!(p.status, PlayStatus::PlayerSpawn) => {
                    spawned = true;
                    conn.send(&[Protocol::SetLocalPlayerAsInitializedPacket(Box::new(
                        SetLocalPlayerAsInitializedPacket {
                            player_id: ActorRuntimeID(runtime_id),
                        },
                    ))])
                    .await?;
                }
                Protocol::DisconnectPacket(p) => {
                    println!("[{name}] kicked: {:?}", p.message);
                    return Ok(());
                }
                Protocol::TextPacket(t) => println!("[{name}] text: {:?}", t.message_type),
                Protocol::RespawnPacket(r) => {
                    println!("[{name}] respawn packet: {:?}", r.state);
                    if matches!(r.state, bedrock::protocol::v662::enums::PlayerRespawnState::SearchingForSpawn) {
                        conn.send(&[player_action(runtime_id, PlayerActionType::Respawn, 0, 0, 0)])
                            .await?;
                    }
                }
                Protocol::ActorEventPacket(e) => println!("[{name}] actor event: {:?}", e.event_id),
                Protocol::UpdateAttributesPacket(a) if a.attribute_list.len() == 1 => {
                    println!("[{name}] health is now {}", a.attribute_list[0].current_value);
                }
                Protocol::DeathInfoPacket(d) => println!("[{name}] death info: {}", d.death_cause_attack_name),
                Protocol::UpdateBlockPacket(u) if role != "vanilla" || (step < 6) => {
                    println!("[{name}] block update: {:?} -> {}", u.block_position, u.block_runtime_id as i32)
                }
                Protocol::AddItemActorPacket(a) => println!(
                    "[{name}] item entity {}: item {} x{:?}", a.target_runtime_id.0, a.item.id, a.item.stack_size
                ),
                Protocol::AddActorPacket(a) => println!("[{name}] entity {}: {}", a.target_runtime_id.0, a.actor_type),
                Protocol::TakeItemActorPacket(t) => println!("[{name}] picked up entity {}", t.item_runtime_id.0),
                Protocol::InventorySlotPacket(i) => println!(
                    "[{name}] slot {} is now item {} x{:?}", i.slot, i.item.id, i.item.stack_size
                ),
                Protocol::LevelEventPacket(e) => {
                    println!("[{name}] level event {} at {:?} data {}", e.event_id, e.position, e.data)
                }
                Protocol::SetPlayerGameTypePacket(g) => {
                    println!("[{name}] game type is now {:?}", g.player_game_type)
                }
                Protocol::UpdateAbilitiesPacket(a) if spawned => {
                    let layer = &a.data.layers[0];
                    println!(
                        "[{name}] abilities: may fly {}, flying {}",
                        layer.ability_values & (1 << 10) != 0,
                        layer.ability_values & (1 << 9) != 0
                    );
                }
                Protocol::CreativeContentPacket(c) => {
                    println!("[{name}] creative menu: {} items", c.write_entries.len())
                }
                Protocol::InventoryContentPacket(c) => {
                    let held: Vec<i32> = c.slots.iter().filter(|s| s.id != 0).map(|s| s.id).collect();
                    println!("[{name}] inventory window {}: {} slots, item ids {held:?}", c.inventory_id, c.slots.len());
                    if c.inventory_id == 0 && items.is_empty() {
                        items = c.slots.clone();
                    }
                }
                _ => {}
            }
        }
    }
    println!("[{name}] received: {seen:?}");
    conn.close().await;
    Ok(())
}
