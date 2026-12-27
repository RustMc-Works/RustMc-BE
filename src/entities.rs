//! Inventories, dropped items and primed TNT. The server moves the entities 20 times a
//! second, like vanilla, and tells every client what happened.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bedrock::protocol::v766::enums::LevelSoundEventType;
use bedrock::protocol::v662::types::NetworkItemStackDescriptor;
use tokio::time::MissedTickBehavior;

use crate::blocks::{self, AIR};
use crate::game::Mode;
use crate::items;
use crate::server::{Event, Server};
use crate::world::World;

/// Slots of the main inventory: the hotbar (0 to 8) and three rows.
pub const SLOTS: usize = 36;
/// Vanilla removes a dropped item after five minutes.
const DESPAWN_TICKS: u32 = 6000;
/// Ticks before an item can be picked up: after mining, and after throwing it.
pub const MINED_DELAY: u32 = 10;
pub const THROWN_DELAY: u32 = 40;
pub const TNT_FUSE: u32 = 80;

const LEVEL_PARTICLES_EXPLOSION: i32 = 2025;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stack {
    pub id: i32,
    pub count: u16,
    pub meta: u32,
    pub block: i32,
    pub data: Vec<u8>,
}

impl Stack {
    pub fn from_net(item: &NetworkItemStackDescriptor) -> Self {
        if item.id == 0 {
            return Self::default();
        }
        Self {
            id: item.id,
            count: item.stack_size.unwrap_or(1),
            meta: item.aux_value.unwrap_or(0),
            block: item.block_runtime_id.unwrap_or(0),
            data: item.user_data_buffer.clone().unwrap_or_default(),
        }
    }

    pub fn to_net(&self) -> NetworkItemStackDescriptor {
        if self.is_empty() {
            return NetworkItemStackDescriptor {
                id: 0,
                stack_size: None,
                aux_value: None,
                net_id_variant: None,
                block_runtime_id: None,
                user_data_buffer: None,
            };
        }
        NetworkItemStackDescriptor {
            id: self.id,
            stack_size: Some(self.count),
            aux_value: Some(self.meta),
            net_id_variant: Some(None),
            block_runtime_id: Some(self.block),
            user_data_buffer: Some(self.data.clone()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.id == 0 || self.count == 0
    }

    pub fn same_kind(&self, other: &Self) -> bool {
        self.id == other.id && self.meta == other.meta && self.data == other.data
    }

    /// The item name without `minecraft:` (empty for an empty slot).
    pub fn name(&self) -> &'static str {
        if self.is_empty() {
            return "";
        }
        items::get().name_of(self.id).map_or("", blocks::short_name)
    }

    /// How many of this item fit in one slot.
    pub fn max_count(&self) -> u16 {
        let name = self.name();
        let single = [
            "_pickaxe", "_axe", "_shovel", "_sword", "_hoe", "_helmet", "_chestplate",
            "_leggings", "_boots", "_boat", "minecart", "potion", "music_disc",
        ];
        if single.iter().any(|s| name.contains(s))
            || matches!(name, "totem_of_undying" | "flint_and_steel" | "shears" | "bow" | "shield" | "elytra" | "trident" | "bed" | "water_bucket" | "lava_bucket" | "milk_bucket" | "cake")
        {
            1
        } else if name.ends_with("_sign") || matches!(name, "egg" | "snowball" | "ender_pearl" | "bucket") {
            16
        } else {
            64
        }
    }
}

#[derive(Clone, Debug)]
pub struct Inventory {
    pub slots: Vec<Stack>,
    pub offhand: Stack,
    /// The selected hotbar slot.
    pub held: usize,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            slots: vec![Stack::default(); SLOTS],
            offhand: Stack::default(),
            held: 0,
        }
    }
}

impl Inventory {
    pub fn starter() -> Self {
        let mut inventory = Self::default();
        for (slot, (name, count)) in items::STARTER_ITEMS.iter().enumerate() {
            if let Some(item) = items::get().stack(name, *count) {
                inventory.slots[slot] = Stack::from_net(&item);
            }
        }
        inventory
    }

    pub fn held_stack(&self) -> &Stack {
        &self.slots[self.held.min(SLOTS - 1)]
    }

    /// Puts the whole stack in, filling started stacks first. Returns the changed slots,
    /// or `None` (and changes nothing) when it does not fit.
    pub fn add(&mut self, stack: &Stack) -> Option<Vec<usize>> {
        let max = stack.max_count();
        let room: u32 = self
            .slots
            .iter()
            .map(|slot| {
                if slot.is_empty() {
                    u32::from(max)
                } else if slot.same_kind(stack) {
                    u32::from(max.saturating_sub(slot.count))
                } else {
                    0
                }
            })
            .sum();
        if room < u32::from(stack.count) {
            return None;
        }
        let mut left = stack.count;
        let mut changed = Vec::new();
        for empty_round in [false, true] {
            for (index, slot) in self.slots.iter_mut().enumerate() {
                if left == 0 {
                    break;
                }
                if !empty_round && !slot.is_empty() && slot.same_kind(stack) && slot.count < max {
                    let moved = left.min(max - slot.count);
                    slot.count += moved;
                    left -= moved;
                    changed.push(index);
                } else if empty_round && slot.is_empty() {
                    let moved = left.min(max);
                    *slot = Stack { count: moved, ..stack.clone() };
                    left -= moved;
                    changed.push(index);
                }
            }
        }
        Some(changed)
    }
}

#[derive(Clone, Debug)]
pub enum Kind {
    Item(Stack),
    Tnt { fuse: u32 },
}

#[derive(Clone, Debug)]
pub struct Entity {
    pub id: i64,
    pub kind: Kind,
    pub position: (f32, f32, f32),
    pub velocity: (f32, f32, f32),
    pub age: u32,
    pub pickup_delay: u32,
}

impl Entity {
    /// The event that makes a client show this entity.
    pub fn spawn_event(&self) -> Event {
        match &self.kind {
            Kind::Item(stack) => Event::ItemSpawn {
                id: self.id,
                stack: stack.clone(),
                position: self.position,
                velocity: self.velocity,
            },
            Kind::Tnt { fuse } => Event::TntSpawn {
                id: self.id,
                position: self.position,
                velocity: self.velocity,
                fuse: *fuse,
            },
        }
    }
}

/// Blocks an item or TNT falls through.
fn is_solid(world: &World, x: f32, y: f32, z: f32) -> bool {
    let hash = world.block(x.floor() as i32, y.floor() as i32, z.floor() as i32);
    if hash == AIR {
        return false;
    }
    let name = blocks::get().name(hash);
    let open = [
        "water", "lava", "torch", "button", "sign", "rail", "wire", "sapling", "flower", "fire",
        "reeds", "tulip", "mushroom",
    ];
    !open.iter().any(|o| name.contains(o))
}

/// One tick of falling and sliding.
fn step(world: &World, entity: &mut Entity) -> bool {
    let (mut x, mut y, mut z) = entity.position;
    let (mut vx, mut vy, mut vz) = entity.velocity;
    let mut on_ground = false;
    vy -= 0.04;
    if is_solid(world, x + vx, y + 0.1, z) {
        vx = 0.0;
    }
    x += vx;
    if is_solid(world, x, y + 0.1, z + vz) {
        vz = 0.0;
    }
    z += vz;
    if vy <= 0.0 && is_solid(world, x, y + vy, z) {
        y = (y + vy).floor() + 1.0;
        vy = 0.0;
        on_ground = true;
    } else if vy > 0.0 && is_solid(world, x, y + vy + 0.25, z) {
        vy = 0.0;
    } else {
        y += vy;
    }
    let drag = if on_ground { 0.6 } else { 0.98 };
    entity.position = (x, y, z);
    entity.velocity = (vx * drag, vy * 0.98, vz * drag);
    on_ground
}

fn try_pickup(server: &Server, entity: &Entity, stack: &Stack) -> bool {
    let (x, y, z) = entity.position;
    for (info, state) in server.others(0) {
        let (px, py, pz) = state.position;
        if !state.spawned
            || state.dead
            || state.mode == Mode::Spectator
            || (px - x).abs() > 1.3
            || (pz - z).abs() > 1.3
            || !(-0.8..=2.2).contains(&(y - py))
        {
            continue;
        }
        let changed = server.with_inventory(info.id, |inventory| {
            inventory.add(stack).map(|slots| {
                slots
                    .into_iter()
                    .map(|slot| (slot, inventory.slots[slot].clone()))
                    .collect::<Vec<_>>()
            })
        });
        if let Some(Some(slots)) = changed {
            server.publish(Event::Pickup {
                item: entity.id,
                taker: info.id,
                slots,
            });
            return true;
        }
    }
    false
}

/// Moves every entity by one tick.
pub fn tick(server: &Server) {
    let entities = server.take_entities();
    let mut alive = Vec::with_capacity(entities.len());
    for mut entity in entities {
        entity.age += 1;
        let before = entity.position;
        let on_ground = step(&server.world(), &mut entity);
        let moved = (before.0 - entity.position.0).abs()
            + (before.1 - entity.position.1).abs()
            + (before.2 - entity.position.2).abs()
            > 0.001;
        match &mut entity.kind {
            Kind::Tnt { fuse } => {
                *fuse = fuse.saturating_sub(1);
                if *fuse == 0 {
                    server.publish(Event::EntityRemoved { id: entity.id });
                    explode(server, entity.position);
                    continue;
                }
            }
            Kind::Item(stack) => {
                entity.pickup_delay = entity.pickup_delay.saturating_sub(1);
                if entity.age >= DESPAWN_TICKS || entity.position.1 < -128.0 {
                    server.publish(Event::EntityRemoved { id: entity.id });
                    continue;
                }
                let stack = stack.clone();
                if entity.pickup_delay == 0 && try_pickup(server, &entity, &stack) {
                    continue;
                }
            }
        }
        if moved {
            server.publish(Event::EntityMoved {
                id: entity.id,
                position: entity.position,
                on_ground,
            });
        }
        alive.push(entity);
    }
    server.return_entities(alive);
}

pub async fn run(server: Arc<Server>) {
    let mut clock = tokio::time::interval(Duration::from_millis(50));
    clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        clock.tick().await;
        tick(&server);
    }
}

/// A TNT explosion (power 4) with the vanilla ray method: rays from the centre lose
/// strength with distance and with the blast resistance of what they cross.
pub fn explode(server: &Server, center: (f32, f32, f32)) {
    let registry = blocks::get();
    let mut hit: HashSet<(i32, i32, i32)> = HashSet::new();
    let mut changes = Vec::new();
    let mut loot: HashMap<String, (u16, (i32, i32, i32))> = HashMap::new();
    let mut chained = Vec::new();
    {
        let mut world = server.world();
        for i in 0..16 {
            for j in 0..16 {
                for k in 0..16 {
                    if ![i, j, k].iter().any(|&v| v == 0 || v == 15) {
                        continue;
                    }
                    let mut d = [i, j, k].map(|v| v as f32 / 15.0 * 2.0 - 1.0);
                    let length = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                    d = d.map(|v| v / length * 0.3);
                    let mut power = 4.0 * (0.7 + blocks::random() * 0.6);
                    let mut p = [center.0, center.1 + 0.5, center.2];
                    while power > 0.0 {
                        let cell = (p[0].floor() as i32, p[1].floor() as i32, p[2].floor() as i32);
                        let hash = world.block(cell.0, cell.1, cell.2);
                        if hash != AIR {
                            power -= (registry.blast_resistance(hash) + 0.3) * 0.3;
                            if power > 0.0 {
                                hit.insert(cell);
                            }
                        }
                        p = [p[0] + d[0], p[1] + d[1], p[2] + d[2]];
                        power -= 0.225;
                    }
                }
            }
        }
        let strong = blocks::tool("diamond_pickaxe");
        for &(x, y, z) in &hit {
            let hash = world.block(x, y, z);
            if hash == AIR || registry.hardness(hash) < 0.0 {
                continue;
            }
            if !world.set_block(x, y, z, AIR) {
                continue;
            }
            changes.push((x, y, z, AIR));
            if registry.name(hash) == "tnt" {
                chained.push((x, y, z));
                continue;
            }
            for (name, count) in blocks::drops(registry.name(hash), strong) {
                let entry = loot.entry(name).or_insert((0, (x, y, z)));
                entry.0 = entry.0.saturating_add(count);
            }
        }
    }
    server.publish(Event::Blocks { changes });
    for (x, y, z) in chained {
        let fuse = 10 + (blocks::random() * 20.0) as u32;
        server.prime_tnt((x as f32 + 0.5, y as f32, z as f32 + 0.5), fuse);
    }
    // Drops are merged into stacks, so a big explosion does not create hundreds of entities.
    for (name, (mut count, (x, y, z))) in loot {
        while count > 0 {
            let part = count.min(64);
            count -= part;
            if let Some(stack) = blocks::item_stack(&name, part) {
                let velocity = (blocks::random() * 0.2 - 0.1, 0.25, blocks::random() * 0.2 - 0.1);
                server.drop_item(stack, (x as f32 + 0.5, y as f32 + 0.3, z as f32 + 0.5), velocity, MINED_DELAY);
            }
        }
    }
    server.publish(Event::Level {
        event_id: LEVEL_PARTICLES_EXPLOSION,
        position: center,
        data: 4,
        except: None,
    });
    server.publish(Event::Sound {
        sound: LevelSoundEventType::Explode,
        position: center,
    });
    for (info, state) in server.others(0) {
        let (px, py, pz) = state.position;
        let distance = ((px - center.0).powi(2) + (py - center.1).powi(2) + (pz - center.2).powi(2)).sqrt();
        if distance < 8.0 {
            let impact = 1.0 - distance / 8.0;
            server.publish(Event::Hurt {
                target: info.id,
                amount: ((impact * impact + impact) / 2.0 * 7.0 * 8.0 + 1.0).floor(),
                cause: "death.attack.explosion",
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stack(id: i32, count: u16) -> Stack {
        Stack { id, count, ..Stack::default() }
    }

    #[test]
    fn inventory_merges_then_uses_empty_slots() {
        let mut inventory = Inventory::default();
        inventory.slots[3] = stack(5, 60);
        let changed = inventory.add(&stack(5, 10)).unwrap();
        assert_eq!(changed, vec![3, 0]);
        assert_eq!(inventory.slots[3].count, 64);
        assert_eq!(inventory.slots[0].count, 6);
    }

    #[test]
    fn a_full_inventory_takes_nothing() {
        let mut inventory = Inventory::default();
        inventory.slots.fill(stack(1, 64));
        assert_eq!(inventory.add(&stack(2, 1)), None);
        assert_eq!(inventory.add(&stack(1, 1)), None);
    }

    #[test]
    fn items_fall_to_the_ground() {
        let world = World::new();
        let mut entity = Entity {
            id: 9,
            kind: Kind::Item(stack(1, 1)),
            position: (0.5, 68.0, 0.5),
            velocity: (0.0, 0.0, 0.0),
            age: 0,
            pickup_delay: 0,
        };
        for _ in 0..100 {
            step(&world, &mut entity);
        }
        assert_eq!(entity.position.1, 64.0);
    }
}
