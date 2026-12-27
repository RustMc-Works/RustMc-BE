//! State that every connection shares: the world, the list of players and the event bus.
//!
//! Each connection runs in its own task. When something happens that other players must
//! see (a chat message, a changed block, a player moving), the task publishes an `Event`
//! and every other task turns it into packets for its own client.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bedrock::protocol::v766::enums::LevelSoundEventType;
use bedrock::protocol::v662::types::SerializedSkin;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::Protocol;
use crate::entities::{Entity, Inventory, Kind, Stack};
use crate::game::Mode;
use crate::world::World;

/// What the server knows about a player. It does not change after the login.
#[derive(Clone, Debug)]
pub struct PlayerInfo {
    /// Used as the unique actor ID and as the runtime ID.
    pub id: i64,
    pub uuid: Uuid,
    pub name: String,
    pub xuid: String,
    pub platform_chat_id: String,
    pub device_os: i32,
    pub skin: SerializedSkin<Protocol>,
}

/// Where a player is. The position is the feet, not the eyes.
#[derive(Clone, Copy, Debug)]
pub struct PlayerState {
    pub position: (f32, f32, f32),
    pub pitch: f32,
    pub yaw: f32,
    pub head_yaw: f32,
    pub on_ground: bool,
    /// False until the client reports that it is in the world.
    pub spawned: bool,
    pub mode: Mode,
    /// The death screen is showing.
    pub dead: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Animation {
    Hurt,
    Death,
    Totem,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// Something an actor does that every client animates (being hurt, dying).
    Animate {
        id: i64,
        animation: Animation,
    },
    /// A message the client translates itself, for example a death message.
    Translated {
        message: String,
        parameters: Vec<String>,
    },
    /// A server message without a sender (joins, leaves).
    System {
        message: String,
    },
    Chat {
        name: String,
        xuid: String,
        message: String,
    },
    Block {
        x: i32,
        y: i32,
        z: i32,
        hash: i32,
    },
    /// A world effect every client shows: the crack overlay of a block being dug, the
    /// particles of a broken block. `except` is the player whose own client already
    /// shows it.
    Level {
        event_id: i32,
        position: (f32, f32, f32),
        data: i32,
        except: Option<i64>,
    },
    ItemSpawn {
        id: i64,
        stack: Stack,
        position: (f32, f32, f32),
        velocity: (f32, f32, f32),
    },
    TntSpawn {
        id: i64,
        position: (f32, f32, f32),
        velocity: (f32, f32, f32),
        fuse: u32,
    },
    EntityMoved {
        id: i64,
        position: (f32, f32, f32),
        on_ground: bool,
    },
    EntityRemoved {
        id: i64,
    },
    /// A player collected an item; `slots` are the inventory slots that changed.
    Pickup {
        item: i64,
        taker: i64,
        slots: Vec<(usize, Stack)>,
    },
    /// Several blocks at once (an explosion).
    Blocks {
        changes: Vec<(i32, i32, i32, i32)>,
    },
    Sound {
        sound: LevelSoundEventType,
        position: (f32, f32, f32),
    },
    /// Damage from the world to one player.
    Hurt {
        target: i64,
        amount: f32,
        cause: &'static str,
    },
    /// A new player appeared in the player list.
    ListAdd(Arc<PlayerInfo>),
    /// A player is now in the world and must be spawned for everybody else.
    Spawn(Arc<PlayerInfo>),
    Moved {
        id: i64,
        state: PlayerState,
    },
    Left {
        id: i64,
        uuid: Uuid,
        name: String,
    },
}

pub struct Server {
    pub world: Mutex<World>,
    pub events: broadcast::Sender<Event>,
    players: Mutex<HashMap<i64, (Arc<PlayerInfo>, PlayerState)>>,
    next_id: AtomicI64,
    inventories: Mutex<HashMap<i64, Inventory>>,
    entities: Mutex<Vec<Entity>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in one connection must not poison the whole server.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Server {
    pub fn new() -> Arc<Self> {
        let (events, _) = broadcast::channel(4096);
        Arc::new(Self {
            world: Mutex::new(World::new()),
            events,
            players: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            inventories: Mutex::new(HashMap::new()),
            entities: Mutex::new(Vec::new()),
        })
    }

    pub fn allocate_id(&self) -> i64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        lock(&self.world)
    }

    pub fn publish(&self, event: Event) {
        // An error only means that nobody is listening.
        let _ = self.events.send(event);
    }

    /// Reads or changes a player's inventory; `None` when the player has left.
    pub fn with_inventory<T>(&self, id: i64, f: impl FnOnce(&mut Inventory) -> T) -> Option<T> {
        lock(&self.inventories).get_mut(&id).map(f)
    }

    pub fn set_inventory(&self, id: i64, inventory: Inventory) {
        lock(&self.inventories).insert(id, inventory);
    }

    fn add_entity(&self, kind: Kind, position: (f32, f32, f32), velocity: (f32, f32, f32), delay: u32) {
        let entity = Entity {
            id: self.allocate_id(),
            kind,
            position,
            velocity,
            age: 0,
            pickup_delay: delay,
        };
        let event = entity.spawn_event();
        lock(&self.entities).push(entity);
        self.publish(event);
    }

    /// Throws an item into the world.
    pub fn drop_item(&self, stack: Stack, position: (f32, f32, f32), velocity: (f32, f32, f32), delay: u32) {
        if !stack.is_empty() {
            self.add_entity(Kind::Item(stack), position, velocity, delay);
        }
    }

    pub fn prime_tnt(&self, position: (f32, f32, f32), fuse: u32) {
        self.add_entity(Kind::Tnt { fuse }, position, (0.0, 0.2, 0.0), 0);
        self.publish(Event::Sound {
            sound: LevelSoundEventType::Ignite,
            position,
        });
    }

    /// The entities a player who just joined must be shown.
    pub fn entities(&self) -> Vec<Entity> {
        lock(&self.entities).clone()
    }

    pub fn take_entities(&self) -> Vec<Entity> {
        std::mem::take(&mut *lock(&self.entities))
    }

    pub fn return_entities(&self, mut entities: Vec<Entity>) {
        let mut list = lock(&self.entities);
        entities.append(&mut list);
        *list = entities;
    }

    pub fn add_player(&self, info: Arc<PlayerInfo>, state: PlayerState) {
        lock(&self.players).insert(info.id, (info, state));
    }

    /// Returns true when the player was really in the list.
    pub fn remove_player(&self, id: i64) -> bool {
        lock(&self.inventories).remove(&id);
        lock(&self.players).remove(&id).is_some()
    }

    pub fn update_state(&self, id: i64, state: PlayerState) {
        if let Some(entry) = lock(&self.players).get_mut(&id) {
            entry.1 = state;
        }
    }

    pub fn state_of(&self, id: i64) -> Option<PlayerState> {
        lock(&self.players).get(&id).map(|entry| entry.1)
    }

    /// Everybody except `except`, for the player list and for spawning.
    pub fn others(&self, except: i64) -> Vec<(Arc<PlayerInfo>, PlayerState)> {
        lock(&self.players)
            .values()
            .filter(|(info, _)| info.id != except)
            .map(|(info, state)| (info.clone(), *state))
            .collect()
    }

    pub fn player_count(&self) -> usize {
        lock(&self.players).len()
    }
}
