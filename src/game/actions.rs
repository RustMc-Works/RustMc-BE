//! Using items: throwing, the bow and trident, fireworks, tools on blocks, spawn eggs,
//! boats and minecarts, attacking, and changing the skin.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bedrock::network::tokio::Connection;
use bedrock::protocol::v662::enums::ItemUseOnActorInventoryTransactionType;

use super::{Mode, Session, metadata_packet_using};
use crate::blocks::{self, AIR, Click, Prop};
use crate::entities::{MINED_DELAY, Shot, Stack};
use crate::server::{Event, PlayerInfo, Server};
use crate::{BoxError, Protocol};

/// Vanilla (Bedrock) attack damage of what is in the hand.
fn attack_damage(item: &str) -> f32 {
    if item == "trident" {
        return 9.0;
    }
    let tool = blocks::tool(item);
    let base = match tool.kind {
        blocks::ToolKind::Sword => 4.0,
        blocks::ToolKind::Axe => 3.0,
        blocks::ToolKind::Pickaxe => 2.0,
        blocks::ToolKind::Shovel => 1.0,
        _ => return 1.0,
    };
    // Wood and gold hit alike; each better material adds one.
    let material = if item.starts_with("golden") { 1.0 } else { f32::from(tool.tier) };
    base + material
}

/// Armor points of one worn piece.
pub(super) fn armor_points(item: &str) -> f32 {
    let Some((material, piece)) = item.rsplit_once('_') else {
        return 0.0;
    };
    let slot = match piece {
        "helmet" => 0,
        "chestplate" => 1,
        "leggings" => 2,
        "boots" => 3,
        _ => return 0.0,
    };
    let points: [f32; 4] = match material {
        "leather" => [1.0, 3.0, 2.0, 1.0],
        "golden" => [2.0, 5.0, 3.0, 1.0],
        "chainmail" => [2.0, 5.0, 4.0, 1.0],
        "iron" => [2.0, 6.0, 5.0, 2.0],
        "diamond" | "netherite" => [3.0, 8.0, 6.0, 3.0],
        "turtle" => [2.0, 0.0, 0.0, 0.0],
        _ => return 0.0,
    };
    points[slot]
}

/// What a spawn egg, boat, minecart or armor stand puts into the world:
/// (entity identifier, variant, health).
fn creature_of(item: &str) -> Option<(String, i32, f32)> {
    if let Some(mob) = item.strip_suffix("_spawn_egg") {
        let identifier = match mob {
            "villager" => "villager_v2",
            "zombie_villager" => "zombie_villager_v2",
            "evoker" => "evocation_illager",
            other => other,
        };
        let health = match mob {
            "chicken" | "cod" | "salmon" => 4.0,
            "sheep" => 8.0,
            "pig" | "cow" | "mooshroom" | "wolf" | "cat" => 10.0,
            "iron_golem" => 100.0,
            "warden" => 500.0,
            _ => 20.0,
        };
        return Some((format!("minecraft:{identifier}"), 0, health));
    }
    if matches!(item, "armor_stand" | "minecart" | "chest_minecart" | "hopper_minecart" | "tnt_minecart") {
        return Some((format!("minecraft:{item}"), 0, 4.0));
    }
    let woods = ["oak", "spruce", "birch", "jungle", "acacia", "dark_oak", "mangrove", "bamboo", "cherry", "pale_oak"];
    let (wood, chest) = if let Some(wood) = item.strip_suffix("_chest_boat").or_else(|| item.strip_suffix("_chest_raft")) {
        (wood, true)
    } else {
        (item.strip_suffix("_boat").or_else(|| item.strip_suffix("_raft"))?, false)
    };
    let variant = woods.iter().position(|w| *w == wood)? as i32;
    let identifier = if chest { "minecraft:chest_boat" } else { "minecraft:boat" };
    Some((identifier.to_string(), variant, 4.0))
}

impl Session {
    /// The direction the player looks in, as a vector of length one.
    fn look(&self) -> (f32, f32, f32) {
        let (yaw, pitch) = (self.state.yaw.to_radians(), self.state.pitch.to_radians());
        (-yaw.sin() * pitch.cos(), -pitch.sin(), yaw.cos() * pitch.cos())
    }

    fn throw(&self, server: &Server, shot: Shot, speed: f32, returns: Option<Stack>) {
        let (x, y, z) = self.eyes();
        let (dx, dy, dz) = self.look();
        server.shoot(
            shot,
            self.info.id,
            (x + dx * 0.3, y - 0.1 + dy * 0.3, z + dz * 0.3),
            (dx * speed, dy * speed, dz * speed),
            returns,
        );
    }

    /// The player used an item without aiming at a block.
    pub(super) async fn use_in_air(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        held: Stack,
    ) -> Result<(), BoxError> {
        let shot = match held.name() {
            "snowball" => Some(Shot::Snowball),
            "egg" => Some(Shot::Egg),
            "ender_pearl" => Some(Shot::EnderPearl),
            _ => None,
        };
        if let Some(shot) = shot {
            self.throw(server, shot, 1.5, None);
            return self.consume(conn, server, None).await;
        }
        match held.name() {
            // The client boosts the glider itself; the rocket is used up. Not a second time
            // when the same click was already used on a block.
            "firework_rocket" => {
                if self.last_rocket.is_none_or(|at| at.elapsed() > Duration::from_millis(200)) {
                    self.consume(conn, server, None).await?;
                }
            }
            "trident" | "bow" => {
                self.using = Some(Instant::now());
                conn.send(&[metadata_packet_using(self.info.id, &self.info.name, true)]).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The player let go of a bow or trident.
    pub(super) async fn release(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        held: Stack,
    ) -> Result<(), BoxError> {
        let seconds = self.using.take().map_or(1.0, |at| at.elapsed().as_secs_f32());
        conn.send(&[metadata_packet_using(self.info.id, &self.info.name, false)]).await?;
        if self.dead {
            return Ok(());
        }
        let survival = self.mode == Mode::Survival;
        match held.name() {
            "trident" if seconds >= 0.4 => {
                let returns = survival.then(|| Stack { count: 1, ..held.clone() });
                self.consume(conn, server, None).await?;
                self.throw(server, Shot::Trident, 2.5, returns);
            }
            "bow" => {
                let charge = seconds.min(1.0);
                let power = (charge * charge + 2.0 * charge) / 3.0;
                if power < 0.1 {
                    return Ok(());
                }
                let mut returns = None;
                if survival {
                    let taken = server.with_inventory(self.info.id, |inventory| {
                        let slot = inventory.slots.iter().position(|s| s.name() == "arrow")?;
                        let arrow = Stack { count: 1, ..inventory.slots[slot].clone() };
                        inventory.slots[slot].count -= 1;
                        if inventory.slots[slot].is_empty() {
                            inventory.slots[slot] = Stack::default();
                        }
                        Some((slot, inventory.slots[slot].clone(), arrow))
                    });
                    let Some(Some((slot, stack, arrow))) = taken else {
                        return Ok(()); // no arrows
                    };
                    conn.send(&[super::slot_packet(slot, &stack)]).await?;
                    returns = Some(arrow);
                }
                self.throw(server, Shot::Arrow, power * 3.0, returns);
            }
            _ => {}
        }
        Ok(())
    }

    /// The player clicked an entity or another player.
    pub(super) fn use_on_entity(
        &mut self,
        server: &Server,
        target: i64,
        action: &ItemUseOnActorInventoryTransactionType,
    ) {
        if self.dead || self.mode == Mode::Spectator || target == self.info.id {
            return;
        }
        if !matches!(action, ItemUseOnActorInventoryTransactionType::Attack) {
            return;
        }
        let amount = attack_damage(self.inventory(server).held_stack().name());
        let Some(state) = server.state_of(target) else {
            server.damage_entity(target, amount);
            return;
        };
        let (x, y, z) = self.state.position;
        let (tx, ty, tz) = state.position;
        let near = (tx - x).powi(2) + (ty - y).powi(2) + (tz - z).powi(2) <= 49.0;
        if near && matches!(state.mode, Mode::Survival | Mode::Adventure) && !state.dead {
            server.publish(Event::Hurt { target, amount, cause: "death.attack.player" });
            let (dx, _, dz) = self.look();
            server.publish(Event::Motion { target, motion: (dx * 0.4, 0.4, dz * 0.4) });
        }
    }

    /// Tools and buckets used on a block. Returns true when the click was handled.
    pub(super) async fn tool_on_block(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        (x, y, z): (i32, i32, i32),
        face: i32,
        held: &Stack,
    ) -> Result<bool, BoxError> {
        let registry = blocks::get();
        let clicked = server.world().block(x, y, z);
        let name = registry.name(clicked).to_string();
        let item = held.name();
        let open_above = server.world().block(x, y + 1, z) == AIR;
        let soil = matches!(name.as_str(), "grass_block" | "dirt" | "coarse_dirt" | "podzol" | "mycelium" | "dirt_with_roots");

        let changed = if item.ends_with("_hoe") && face != 0 && open_above && (soil || name == "grass_path") {
            registry.default_of(if name == "coarse_dirt" { "dirt" } else { "farmland" })
        } else if item.ends_with("_shovel") && face != 0 && open_above && soil {
            registry.default_of("grass_path")
        } else if item.ends_with("_axe")
            && !name.starts_with("stripped_")
            && ["_log", "_wood", "_stem", "_hyphae"].iter().any(|s| name.ends_with(s))
        {
            registry.default_of(&format!("stripped_{name}")).map(|stripped| {
                match registry.prop(clicked, "pillar_axis") {
                    Some(axis) => registry.with(stripped, "pillar_axis", axis.clone()),
                    None => stripped,
                }
            })
        } else if item == "shears" && name == "pumpkin" {
            if let Some(seeds) = blocks::item_stack("pumpkin_seeds", 1) {
                server.drop_item(seeds, (x as f32 + 0.5, y as f32 + 1.0, z as f32 + 0.5), (0.0, 0.2, 0.0), MINED_DELAY);
            }
            registry.default_of("carved_pumpkin")
        } else if item == "bone_meal" && registry.prop(clicked, "growth").is_some() {
            let grown = registry.with(clicked, "growth", Prop::Int(7));
            if grown == clicked {
                return Ok(true);
            }
            self.consume(conn, server, None).await?;
            Some(grown)
        } else if item == "bucket"
            && matches!(name.as_str(), "water" | "lava" | "powder_snow")
            && !matches!(registry.prop(clicked, "liquid_depth"), Some(Prop::Int(depth)) if *depth != 0)
        {
            if let Some(full) = blocks::item_stack(&format!("{name}_bucket"), 1) {
                self.fill_bucket(conn, server, full).await?;
            }
            Some(AIR)
        } else {
            None
        };
        let Some(changed) = changed else {
            return Ok(false);
        };
        if server.world().replace_block(x, y, z, clicked, changed) {
            server.publish(Event::Block { x, y, z, hash: changed });
        }
        Ok(true)
    }

    /// A survival player turns one empty bucket into a full one.
    async fn fill_bucket(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        full: Stack,
    ) -> Result<(), BoxError> {
        if self.mode != Mode::Survival {
            return Ok(());
        }
        let changed = server.with_inventory(self.info.id, |inventory| {
            let held = inventory.held;
            if inventory.slots[held].count <= 1 {
                inventory.slots[held] = full;
                return vec![(held, inventory.slots[held].clone())];
            }
            let Some(mut slots) = inventory.add(&full) else {
                return Vec::new();
            };
            inventory.slots[held].count -= 1;
            slots.push(held);
            slots.into_iter().map(|s| (s, inventory.slots[s].clone())).collect()
        });
        let packets: Vec<Protocol> = changed
            .unwrap_or_default()
            .iter()
            .map(|(slot, stack)| super::slot_packet(*slot, stack))
            .collect();
        if !packets.is_empty() {
            conn.send(&packets).await?;
        }
        Ok(())
    }

    /// Spawn eggs, boats, minecarts, armor stands and rockets. Returns true when handled.
    pub(super) async fn spawn_from_item(
        &mut self,
        conn: &mut Connection<Protocol>,
        server: &Server,
        (x, y, z): (i32, i32, i32),
        click: Click,
        held: &Stack,
    ) -> Result<bool, BoxError> {
        let item = held.name();
        if item == "firework_rocket" {
            let (px, py, pz) = click.point;
            // Just outside the clicked face.
            let out = if click.face == 1 { 0.05 } else { 0.0 };
            server.launch_rocket((x as f32 + px, y as f32 + py + out, z as f32 + pz));
            self.last_rocket = Some(Instant::now());
            self.consume(conn, server, None).await?;
            return Ok(true);
        }
        let Some((identifier, variant, health)) = creature_of(item) else {
            return Ok(false);
        };
        let (dx, dy, dz) = match click.face {
            0 => (0, -1, 0),
            1 => (0, 1, 0),
            2 => (0, 0, -1),
            3 => (0, 0, 1),
            4 => (-1, 0, 0),
            _ => (1, 0, 0),
        };
        let position = ((x + dx) as f32 + 0.5, (y + dy) as f32, (z + dz) as f32 + 0.5);
        // Breaking a boat or minecart gives it back; a mob drops nothing yet.
        let drop = (!item.ends_with("_spawn_egg") && self.mode == Mode::Survival)
            .then(|| Stack { count: 1, ..held.clone() });
        server.place_creature(&identifier, position, drop, variant, health);
        self.consume(conn, server, None).await?;
        Ok(true)
    }

    /// The player picked another skin while online.
    pub(super) fn change_skin(
        &mut self,
        server: &Server,
        packet: &bedrock::protocol::v662::packets::PlayerSkinPacket<Protocol>,
    ) {
        let info = Arc::new(PlayerInfo {
            skin: packet.serialized_skin.clone(),
            ..(*self.info).clone()
        });
        self.info = info.clone();
        server.update_info(info);
        server.publish(Event::Skin {
            uuid: self.info.uuid,
            skin: packet.serialized_skin.clone(),
            new_name: packet.new_skin_name.clone(),
            old_name: packet.old_skin_name.clone(),
        });
    }
}
