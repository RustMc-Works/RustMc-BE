// RustMc: adapted from bedrock-rs `examples/server.rs` (Apache-2.0), ported to protocol 766.
mod blocks;
mod entities;
mod fire;
mod game;
mod items;
mod server;
mod world;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bedrock::auth::Login;
use bedrock::network::compression::Compression;
use bedrock::network::login::{LoginOptions, NetworkSettings, begin_encryption, check_protocol};
use bedrock::network::tokio::error::ConnectionError;
use bedrock::network::tokio::{Connection, Listener};
use bedrock::protocol::v662::enums::{
    ChatRestrictionLevel, Difficulty, EditorWorldType, EducationEditionOffer, GamePublishSetting,
    GeneratorType, PacketCompressionAlgorithm, PlayStatus, PlayerPermissionLevel,
    ServerAuthMovementMode, SpawnBiomeType,
};
use bedrock::protocol::v662::packets::{
    NetworkSettingsPacket, PlayStatusPacket, ServerToClientHandshakePacket, StartGamePacket,
};
use bedrock::protocol::v662::types::{
    ActorRuntimeID, ActorUniqueID, BaseGameVersion, EduSharedUriResource, Experiments,
    GameRulesChangedPacketData, NetworkBlockPosition, NetworkPermissions, SpawnSettings,
    SyncedPlayerMovementSettings,
};
use bedrock::protocol::v671::packets::ResourcePackStackPacket;
use bedrock::protocol::v685::types::LevelSettings;
use bedrock::protocol::v766::packets::ResourcePacksInfoPacket;
use bedrock::protocol::{ProtoVersion, Unknown, V766};
use bedrock::shared::world::dimension::Dimension;
use tokio::sync::{Semaphore, broadcast};
use tokio::time::{Instant, MissedTickBehavior, timeout};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::entities::Inventory;
use crate::game::{Mode, SPAWN, Session};
use crate::server::{Event, PlayerInfo, PlayerState, Server};

type Protocol = V766;
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Time allowed for the resource pack exchange. RustMc has no packs, so a client that
/// needs longer is not behaving.
const PACK_TIMEOUT: Duration = Duration::from_secs(60);


/// Time the client gets to ask for a view distance after StartGame.
const RADIUS_TIMEOUT: Duration = Duration::from_secs(10);

const PROTOCOL: i32 = Protocol::PROTOCOL_VERSION.cast_signed();

// ---------------------------------------------------------------- config

struct Config {
    addr_text: String,
    max_players: u32,
    require_auth: bool,
    login_timeout: Duration,
    idle_timeout: Duration, // zero = never kick for silence
    max_packets_per_sec: u32,
    max_batch_len: usize,
    game_mode: Mode,
}

fn env_parse<T>(key: &str, default: T) -> Result<T, BoxError>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    match std::env::var(key) {
        Ok(value) => Ok(value.trim().parse::<T>()?),
        Err(_) => Ok(default),
    }
}

impl Config {
    fn from_env() -> Result<Self, BoxError> {
        let addr_text =
            std::env::var("RUSTMC_ADDR").unwrap_or_else(|_| "127.0.0.1:19132".to_string());
        let addr: SocketAddr = addr_text.parse()?;
        let max_players: u32 = env_parse("RUSTMC_MAX_PLAYERS", 20u32)?.clamp(1, 1000);
        // Authentication is on by default whenever the server is reachable from other devices.
        let require_auth = match std::env::var("RUSTMC_AUTH").as_deref() {
            Ok("1") | Ok("true") => true,
            Ok("0") | Ok("false") => false,
            _ => !addr.ip().is_loopback(),
        };
        let game_mode = match std::env::var("RUSTMC_GAMEMODE") {
            Ok(text) => Mode::parse(&text)
                .ok_or("RUSTMC_GAMEMODE must be survival, creative, adventure or spectator")?,
            Err(_) => Mode::Survival,
        };
        Ok(Self {
            addr_text,
            max_players,
            require_auth,
            login_timeout: Duration::from_secs(env_parse("RUSTMC_LOGIN_TIMEOUT_SECS", 30u64)?),
            idle_timeout: Duration::from_secs(env_parse("RUSTMC_IDLE_TIMEOUT_SECS", 0u64)?),
            max_packets_per_sec: 2000,
            max_batch_len: 512,
            game_mode,
        })
    }
}

fn init_logging() {
    let level = std::env::var("RUSTMC_LOG")
        .ok()
        .and_then(|value| value.parse::<tracing::Level>().ok())
        .unwrap_or(tracing::Level::INFO);
    tracing_subscriber::fmt().with_max_level(level).init();
}

// --------------------------------------------------------------- helpers

fn short(value: &impl std::fmt::Debug) -> String {
    format!("{value:?}").chars().take(120).collect()
}

/// Player names come from the client: strip control characters and cap the
/// length before they reach the logs.
fn sanitize(raw: &str) -> String {
    // Control characters, zero-width characters and the Unicode direction overrides could be
    // used to fake other names or to confuse the log.
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
    };
    let name: String = raw.chars().filter(|&c| !hidden(c)).take(32).collect();
    let name = name.trim().to_string();
    if name.is_empty() { "Player".to_string() } else { name }
}

async fn recv_one(conn: &mut Connection<Protocol>) -> Result<Protocol, ConnectionError> {
    let batch = conn.recv().await?;
    batch
        .into_iter()
        .next()
        .ok_or(ConnectionError::ConnectionClosed)
}

fn play_status(status: PlayStatus) -> Protocol {
    Protocol::PlayStatusPacket(Box::new(PlayStatusPacket { status }))
}

// ----------------------------------------------------------------- login

async fn login(conn: &mut Connection<Protocol>, require_auth: bool) -> Result<Login, BoxError> {
    let settings = NetworkSettings::default();
    let options = LoginOptions::default().require_authentication(require_auth);

    let Protocol::RequestNetworkSettingsPacket(request) = recv_one(conn).await? else {
        return Err("expected a network settings request".into());
    };
    if let Err(error) = check_protocol(request.client_network_version, PROTOCOL) {
        let status = if request.client_network_version < PROTOCOL {
            PlayStatus::LoginFailedClientOld
        } else {
            PlayStatus::LoginFailedServerOld
        };
        conn.send(&[play_status(status)]).await?;
        return Err(error.into());
    }

    let algorithm = match settings.compression {
        Compression::Zlib { .. } => PacketCompressionAlgorithm::ZLib,
        Compression::Snappy { .. } => PacketCompressionAlgorithm::Snappy,
        Compression::None => PacketCompressionAlgorithm::None,
    };
    conn.send(&[Protocol::NetworkSettingsPacket(Box::new(
        NetworkSettingsPacket {
            compression_threshold: settings.threshold(),
            compression_algorithm: algorithm,
            client_throttle_enabled: false,
            client_throttle_threshold: 0,
            client_throttle_scalar: 0.0,
        },
    ))])
    .await?;
    conn.enable_compression(settings.compression);

    let Protocol::LoginPacket(packet) = recv_one(conn).await? else {
        return Err("expected a login".into());
    };
    check_protocol(packet.client_network_version, PROTOCOL)?;

    let login = options.verify(&packet.connection_request)?;
    let (token, encryption) = begin_encryption(&login)?;
    conn.send(&[Protocol::ServerToClientHandshakePacket(Box::new(
        ServerToClientHandshakePacket {
            handshake_web_token: token,
        },
    ))])
    .await?;
    conn.enable_encryption(encryption);

    let Protocol::ClientToServerHandshakePacket(_) = recv_one(conn).await? else {
        return Err("expected the client handshake".into());
    };
    conn.send(&[play_status(PlayStatus::LoginSuccess)]).await?;
    Ok(login)
}

// ------------------------------------------------------------ join world

async fn wait_for_resource_packs(conn: &mut Connection<Protocol>) -> Result<(), BoxError> {
    // The client answers with a few packets; wait until it reports the stack as finished.
    // (Compared through Debug for now; import the response enum later.)
    for _ in 0..16 {
        for packet in conn.recv().await? {
            if let Protocol::ResourcePackClientResponsePacket(p) = &packet {
                match format!("{:?}", p.response).as_str() {
                    "ResourcePackStackFinished" => return Ok(()),
                    // "I already have all the packs": the next answer finishes the stack.
                    "DownloadingFinished" => {}
                    // The client wants packs RustMc does not have, or refuses the exchange.
                    other => {
                        return Err(format!("the client answered the resource packs with {other}").into());
                    }
                }
            }
        }
    }
    Err("the client never finished the resource pack exchange".into())
}

/// After StartGame the client asks for a view distance. Everything else it sends in the
/// meantime is only logged.
async fn wait_for_chunk_radius(conn: &mut Connection<Protocol>) -> Result<i32, BoxError> {
    loop {
        for packet in conn.recv().await? {
            if let Protocol::RequestChunkRadiusPacket(request) = &packet {
                return Ok(request.chunk_radius);
            }
            debug!("while waiting for the chunk radius: {}", short(&packet));
        }
    }
}

/// Walks the client from the resource pack exchange to the moment it spawns, and returns the
/// state of the new player.
///
/// The order follows a vanilla server: StartGame, the biome table, the creative menu,
/// abilities, attributes and actor data, the player list, the answer to the client's view
/// distance request, then the chunks, then PlayerSpawn, then the inventory.
async fn join_world(
    conn: &mut Connection<Protocol>,
    server: &Server,
    info: &Arc<PlayerInfo>,
    mode: Mode,
) -> Result<Session, BoxError> {
    conn.send(&[
        Protocol::ResourcePacksInfoPacket(Box::new(ResourcePacksInfoPacket {
            resource_pack_required: false,
            has_addon_packs: false,
            has_scripts: false,
            world_template_uuid: Uuid::nil(),
            world_template_version: String::new(),
            resource_packs: vec![],
        })),
        Protocol::ResourcePackStackPacket(Box::new(ResourcePackStackPacket {
            texture_pack_required: false,
            addon_list: vec![],
            texture_pack_list: vec![],
            base_game_version: BaseGameVersion(String::from("1.0")),
            experiments: Experiments {
                experiments: vec![],
                ever_toggled: false,
            },
            include_editor_packs: false,
        })),
    ])
    .await?;

    timeout(PACK_TIMEOUT, wait_for_resource_packs(conn))
        .await
        .map_err(|_| "timed out during the resource pack exchange")??;
    debug!("resource packs done");

    conn.send(&[Protocol::StartGamePacket(Box::new(start_game_packet(
        info.id, mode,
    )))])
    .await?;
    debug!("sent StartGame");
    world::send_biomes(conn).await?;
    game::send_creative(conn).await?;
    game::send_player_setup(conn, info, mode).await?;

    // The same account still connected (a crashed game): drop the old session first.
    for (old, _) in server.others(info.id) {
        // Like vanilla, one name is online once.
        if old.uuid == info.uuid || old.name == info.name {
            server.publish(Event::Kick { target: old.id });
            leave(server, &old);
        }
    }
    // The player list holds everybody already online and the player itself; the skin the
    // client sees on its own arm comes from this list.
    let state = PlayerState {
        position: SPAWN,
        pitch: 0.0,
        yaw: 0.0,
        head_yaw: 0.0,
        on_ground: true,
        spawned: false,
        mode,
        dead: false,
    };
    if std::env::var("RUSTMC_SKIP").is_ok_and(|list| list.split(',').any(|i| i.trim() == "playerlist")) {
        warn!("RUSTMC_SKIP: leaving out the player list");
    } else {
        let mut listed: Vec<Arc<PlayerInfo>> =
            server.others(info.id).into_iter().map(|(other, _)| other).collect();
        listed.push(info.clone());
        conn.send(&[game::player_list_add(&listed)]).await?;
    }
    server.set_inventory(info.id, if items::get().is_loaded() { Inventory::starter() } else { Inventory::default() });
    server.add_player(info.clone(), state);
    server.publish(Event::ListAdd(info.clone()));

    let requested = match timeout(RADIUS_TIMEOUT, wait_for_chunk_radius(conn)).await {
        Ok(result) => result?,
        Err(_) => {
            warn!("the client never asked for a view distance, using the default");
            8
        }
    };
    let radius = world::accepted_radius(requested);
    debug!("the client asked for radius {requested}, using {radius}");
    world::send_radius_update(conn, radius).await?;

    let mut session = Session::new(info.clone(), mode, state, radius);
    if let Some(center) = session.tracker.moved_to(SPAWN.0, SPAWN.2) {
        world::send_chunks(conn, server, &mut session.tracker, center, radius).await?;
    }

    conn.send(&[play_status(PlayStatus::PlayerSpawn)]).await?;
    debug!("sent PlayerSpawn");
    game::send_inventory(conn, server, info.id).await?;
    Ok(session)
}

// ------------------------------------------------------------- game loop

async fn game_loop(
    conn: &mut Connection<Protocol>,
    server: &Server,
    cfg: &Config,
    session: &mut Session,
    mut events: broadcast::Receiver<Event>,
) {
    let name = session.info.name.clone();
    let mut window_start = Instant::now();
    let mut in_window: u32 = 0;
    let mut last_packet = Instant::now();
    let mut clock = tokio::time::interval(Duration::from_secs(1));
    // After a stall the missed ticks are dropped: health must not regenerate in a burst.
    clock.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = clock.tick() => {
                if !cfg.idle_timeout.is_zero() && last_packet.elapsed() >= cfg.idle_timeout {
                    warn!("{name}: no packets for {:?}, disconnecting", cfg.idle_timeout);
                    return;
                }
                if let Err(error) = session.tick(conn, server).await {
                    warn!("{name}: {error}");
                    return;
                }
            }
            received = conn.recv() => {
                let batch = match received {
                    Ok(batch) => batch,
                    Err(error) => {
                        debug!("{name}: connection ended: {error}");
                        return;
                    }
                };
                last_packet = Instant::now();

                if window_start.elapsed() >= Duration::from_secs(1) {
                    window_start = Instant::now();
                    in_window = 0;
                }
                if batch.len() > cfg.max_batch_len {
                    warn!("{name}: oversized packet batch, disconnecting");
                    return;
                }
                in_window = in_window.saturating_add(u32::try_from(batch.len()).unwrap_or(u32::MAX));
                if in_window > cfg.max_packets_per_sec {
                    warn!("{name}: too many packets per second, disconnecting");
                    return;
                }

                for packet in &batch {
                    if let Err(error) = session.handle_packet(conn, server, packet).await {
                        warn!("{name}: {error}");
                        return;
                    }
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        let mut waiting = vec![event];
                        while waiting.len() < 256
                            && let Ok(next) = events.try_recv()
                        {
                            waiting.push(next);
                        }
                        if let Err(error) = session.handle_events(conn, server, waiting).await {
                            warn!("{name}: could not pass an event on: {error}");
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        warn!("{name}: missed {missed} events (too slow)");
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

async fn handle_connection(unknown_conn: Connection<Unknown>, cfg: Arc<Config>, server: Arc<Server>) {
    let started = Instant::now();
    let mut conn = unknown_conn.into_ver::<Protocol>();

    let login = match timeout(cfg.login_timeout, login(&mut conn, cfg.require_auth)).await {
        Ok(Ok(login)) => login,
        Ok(Err(error)) => {
            warn!("login failed: {error}");
            conn.close().await;
            return;
        }
        Err(_) => {
            warn!("login timed out");
            conn.close().await;
            return;
        }
    };
    let identity = login.authentication.identity();
    let name = sanitize(&identity.display_name);
    let info = Arc::new(PlayerInfo {
        id: server.allocate_id(),
        // The account's own ID: with another one the client lists itself twice and does
        // not find its skin.
        uuid: identity.identity.as_deref().and_then(|text| Uuid::parse_str(text).ok()).unwrap_or_else(Uuid::new_v4),
        name: name.clone(),
        xuid: identity.xuid.chars().filter(char::is_ascii_digit).take(20).collect(),
        platform_chat_id: String::new(),
        device_os: login.client_data.device_os,
        skin: game::skin_from_client_data(&login.client_data),
    });
    info!("{name} logged in (id {})", info.id);

    // Listen before the player becomes visible, so nothing that happens while the join
    // is still running is lost.
    let events = server.events.subscribe();
    let mut session = match join_world(&mut conn, &server, &info, cfg.game_mode).await {
        Ok(session) => session,
        Err(error) => {
            warn!("{name}: join failed: {error}");
            leave(&server, &info);
            conn.close().await;
            return;
        }
    };
    info!("{name} joined in {:?} ({} online)", started.elapsed(), server.player_count());

    game_loop(&mut conn, &server, &cfg, &mut session, events).await;
    leave(&server, &info);
    conn.close().await;
    info!("{name} disconnected");
}

/// Takes a player out of the server and tells the others. A player that never made it
/// into the list leaves silently.
fn leave(server: &Server, info: &PlayerInfo) {
    if server.remove_player(info.id) {
        server.publish(Event::Left {
            id: info.id,
            uuid: info.uuid,
            name: info.name.clone(),
        });
    }
}

// ------------------------------------------------------------------ main

/// Resolves on Ctrl+C, and on SIGTERM where it exists (service managers, `kill`).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run(cfg: Arc<Config>) -> Result<(), BoxError> {
    let mut listener = Listener::builder()
        .raknet(
            cfg.addr_text
                .parse()
                .map_err(|e| format!("bad address: {e:?}"))?,
        )
        .name("RustMc")
        .sub_name("RustMc")
        .protocol::<Protocol>()
        .max_players(cfg.max_players.try_into().unwrap_or(20))
        .player_count(0)
        .bind()
        .await
        .map_err(|e| format!("could not bind {}: {e:?}", cfg.addr_text))?;

    let permits = Arc::new(Semaphore::new(cfg.max_players as usize));
    let server = Server::new();
    info!(
        "RustMc listening on {} (max players {}, authentication {})",
        cfg.addr_text,
        cfg.max_players,
        if cfg.require_auth { "on" } else { "OFF" }
    );
    info!("game mode: {:?} (change it with RUSTMC_GAMEMODE, or in the game settings)", cfg.game_mode);

    // Dropped items and TNT move 20 times a second.
    tokio::spawn(entities::run(Arc::clone(&server)));

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                info!("shutdown requested");
                break;
            }
            accepted = listener.accept() => {
                let conn = match accepted {
                    Ok(conn) => conn,
                    Err(error) => {
                        warn!("accept failed: {error:?}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    warn!("server full, turning a connection away");
                    let rejected = conn.into_ver::<Protocol>();
                    rejected.close().await;
                    continue;
                };
                let cfg = Arc::clone(&cfg);
                let server = Arc::clone(&server);
                tokio::spawn(async move {
                    let _permit = permit; // released when the player leaves
                    handle_connection(conn, cfg, server).await;
                });
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if std::env::args().any(|arg| arg == "--version") {
        println!("rustmc {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    init_logging();
    let cfg = match Config::from_env() {
        Ok(cfg) => Arc::new(cfg),
        Err(error) => {
            eprintln!("invalid configuration: {error}");
            std::process::exit(2);
        }
    };
    items::init();
    blocks::get(); // read the block states before the first player joins
    if let Err(error) = run(cfg).await {
        error!("fatal: {error}");
        std::process::exit(1);
    }
}

// ------------------------------------------------------- world settings

fn level_settings(mode: Mode) -> LevelSettings<Protocol> {
    LevelSettings {
        seed: 12345,
        spawn_settings: SpawnSettings {
            spawn_type: SpawnBiomeType::Default,
            user_defined_biome_name: String::from("RandomBiome"),
            dimension: i32::from(Dimension::Overworld),
        },
        generator_type: GeneratorType::Overworld,
        game_type: mode.game_type(),
        is_hardcore_enabled: false,
        game_difficulty: Difficulty::Peaceful,
        default_spawn_block_position: NetworkBlockPosition { x: 0, y: 64, z: 0 },
        achievements_disabled: true,
        editor_world_type: EditorWorldType::NonEditor,
        is_created_in_editor: false,
        is_exported_from_editor: false,
        day_cycle_stop_time: 2000,
        education_edition_offer: EducationEditionOffer::None,
        education_features_enabled: false,
        education_product_id: String::new(),
        rain_level: 0.0,
        lightning_level: 0.0,
        has_confirmed_platform_locked_content: false,
        multiplayer_enabled: true,
        lan_broadcasting_enabled: true,
        xbox_live_broadcast_setting: GamePublishSetting::FriendsOnly,
        platform_broadcast_setting: GamePublishSetting::FriendsOnly,
        commands_enabled: true,
        texture_packs_required: false,
        rule_data: GameRulesChangedPacketData { rules_list: vec![] },
        experiments: Experiments {
            experiments: vec![],
            ever_toggled: false,
        },
        bonus_chest_enabled: false,
        starting_map_enabled: false,
        player_permissions: PlayerPermissionLevel::Member,
        server_chunk_tick_range: 4,
        locked_behaviour_pack: false,
        locked_resource_pack: false,
        from_locked_template: false,
        use_msa_gamer_tags: false,
        from_template: false,
        has_locked_template_settings: false,
        only_spawn_v1_villagers: false,
        persona_disabled: false,
        custom_skins_disabled: false,
        emote_chat_muted: false,
        base_game_version: BaseGameVersion(Protocol::GAME_VERSION.to_string()),
        limited_world_width: 16,
        limited_world_depth: 16,
        nether_type: true,
        edu_shared_uri_resource: EduSharedUriResource {
            button_name: String::new(),
            link_uri: String::new(),
        },
        override_force_experimental_gameplay: None,
        chat_restriction_level: ChatRestrictionLevel::None,
        disable_player_interactions: false,
        server_id: String::new(),
        world_id: String::new(),
        scenario_id: String::new(),
    }
}

fn start_game_packet(id: i64, mode: Mode) -> StartGamePacket<Protocol> {
    // The item table tells the client which item has which ID; without the data files it
    // stays empty, like before.
    let item_list = if std::env::var("RUSTMC_SKIP").is_ok_and(|list| list.split(',').any(|i| i.trim() == "items")) {
        vec![]
    } else {
        items::get().item_list()
    };
    StartGamePacket {
        target_actor_id: ActorUniqueID(id),
        target_runtime_id: ActorRuntimeID(id as u64),
        actor_game_type: mode.game_type(),
        // The client wants the position of the eyes, 1.62 blocks above the feet.
        position: (SPAWN.0, SPAWN.1 + 1.62, SPAWN.2),
        rotation: (0.0, 0.0),
        settings: level_settings(mode),
        level_id: String::from("UmFuZG9tIFdvcmxk"),
        level_name: String::from("RustMc World"),
        template_content_identity: String::new(),
        is_trial: false,
        movement_settings: SyncedPlayerMovementSettings {
            // Same as PocketMine: the client simulates its own movement and reports it every tick.
            authority_mode: ServerAuthMovementMode::ServerAuthoritative,
            rewind_history_size: 0,
            server_authoritative_block_breaking: false,
        },
        current_level_time: 9000,
        enchantment_seed: 0,
        block_properties: vec![],
        item_list,
        multiplayer_correlation_id: Uuid::new_v4().to_string(),
        enable_item_stack_net_manager: false,
        server_version: Protocol::GAME_VERSION.to_string(),
        player_property_data: HashMap::new(),
        server_block_type_registry_checksum: 0,
        world_template_id: Uuid::nil(),
        server_enabled_client_side_generation: false,
        block_network_ids_are_hashes: true,
        network_permissions: NetworkPermissions {
            server_auth_sound_enabled: false,
        },
    }
}
