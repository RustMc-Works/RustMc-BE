//! Fire like vanilla: it ages, burns flammable blocks away, spreads to what catches
//! easily, goes out without fuel, and hurts whoever stands in it.

use crate::blocks::{self, AIR};
use crate::game::Mode;
use crate::server::{Event, Server};

/// The most fire blocks that are simulated, so a burning forest cannot stall the server.
const MAX_FIRES: usize = 2048;
/// Vanilla updates a fire block every 30 to 40 ticks.
const UPDATE_CHANCE: f32 = 1.0 / 35.0;

const SIDES: [(i32, i32, i32); 6] = [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1)];

fn set(server: &Server, (x, y, z): (i32, i32, i32), hash: i32) {
    if server.world().set_block(x, y, z, hash) {
        server.publish(Event::Block { x, y, z, hash });
    }
}

fn block(server: &Server, (x, y, z): (i32, i32, i32)) -> i32 {
    server.world().block(x, y, z)
}

fn ignite(server: &Server, position: (i32, i32, i32)) {
    if server.fire_count() >= MAX_FIRES {
        return;
    }
    if let Some(fire) = blocks::get().default_of("fire") {
        set(server, position, fire);
        server.add_fire(position);
    }
}

fn update(server: &Server, position @ (x, y, z): (i32, i32, i32), age: u8) {
    let registry = blocks::get();
    let current = block(server, position);
    if registry.name(current) != "fire" {
        server.remove_fire(position);
        return;
    }
    let below = block(server, (x, y - 1, z));
    if matches!(registry.name(below), "netherrack" | "soul_sand" | "soul_soil" | "magma") {
        return; // burns forever
    }
    let neighbours = SIDES.map(|(dx, dy, dz)| (x + dx, y + dy, z + dz));
    let fuel = neighbours
        .iter()
        .any(|&p| registry.flammability(block(server, p)) > 0);
    let age = (age + (blocks::random() * 3.0) as u8).min(15);
    let dies = (!fuel && (age >= 3 || below == AIR))
        || (age >= 15 && registry.flammability(below) == 0 && blocks::random() < 0.25);
    if dies {
        set(server, position, AIR);
        server.remove_fire(position);
        return;
    }
    server.set_fire_age(position, age);
    // Burn the neighbours away; fire sometimes takes their place.
    for target in neighbours {
        let hash = block(server, target);
        let odds = f32::from(registry.flammability(hash));
        let limit = if target.1 == y { 300.0 } else { 250.0 };
        if odds <= 0.0 || blocks::random() * limit >= odds {
            continue;
        }
        if registry.name(hash) == "tnt" {
            set(server, target, AIR);
            let (tx, ty, tz) = target;
            server.prime_tnt((tx as f32 + 0.5, ty as f32, tz as f32 + 0.5), crate::entities::TNT_FUSE);
        } else if blocks::random() * f32::from(age + 10) < 5.0 {
            ignite(server, target);
        } else {
            set(server, target, AIR);
        }
    }
    // Spread to free places next to blocks that catch fire easily.
    for dx in -1..=1 {
        for dz in -1..=1 {
            for dy in -1..=4 {
                let target = (x + dx, y + dy, z + dz);
                if block(server, target) != AIR {
                    continue;
                }
                let catches = SIDES
                    .iter()
                    .map(|(ax, ay, az)| {
                        registry.flame_odds(block(server, (target.0 + ax, target.1 + ay, target.2 + az)))
                    })
                    .max()
                    .unwrap_or(0);
                if catches == 0 {
                    continue;
                }
                let height = 100.0 * (1.0 + (dy - 1).max(0) as f32);
                if blocks::random() * height <= f32::from(catches + 40) / f32::from(age + 30) * 10.0 {
                    ignite(server, target);
                }
            }
        }
    }
}

/// Runs every server tick.
pub fn tick(server: &Server, tick: u64) {
    for (position, age) in server.fires() {
        if blocks::random() < UPDATE_CHANCE {
            update(server, position, age);
        }
    }
    if tick % 10 != 0 {
        return;
    }
    let registry = blocks::get();
    for (info, state) in server.others(0) {
        if !state.spawned || state.dead || !matches!(state.mode, Mode::Survival | Mode::Adventure) {
            continue;
        }
        let (x, y, z) = state.position;
        let feet = block(server, (x.floor() as i32, (y + 0.1).floor() as i32, z.floor() as i32));
        let (amount, cause) = match registry.name(feet) {
            "fire" | "soul_fire" => (1.0, "death.attack.inFire"),
            "lava" | "flowing_lava" => (4.0, "death.attack.lava"),
            _ => continue,
        };
        server.publish(Event::Hurt {
            target: info.id,
            amount,
            cause,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planks_burn_away_and_the_fire_goes_out() {
        let registry = blocks::get();
        let (Some(planks), Some(fire)) = (registry.default_of("oak_planks"), registry.default_of("fire")) else {
            return; // needs the data files
        };
        assert!(registry.flammability(planks) > 0, "planks burn");
        let server = Server::new();
        set(&server, (0, 64, 0), planks);
        set(&server, (0, 65, 0), fire);
        server.add_fire((0, 65, 0));
        for tick_number in 0..200_000 {
            tick(&server, tick_number);
            if server.fire_count() == 0 {
                break;
            }
        }
        assert_eq!(server.fire_count(), 0, "the fire went out");
        assert_ne!(block(&server, (0, 64, 0)), planks, "the planks are gone");
    }

    #[test]
    fn fire_on_bare_ground_goes_out() {
        let Some(fire) = blocks::get().default_of("fire") else {
            return;
        };
        let server = Server::new();
        set(&server, (3, 64, 3), fire);
        server.add_fire((3, 64, 3));
        for tick_number in 0..20_000 {
            tick(&server, tick_number);
        }
        assert_eq!(block(&server, (3, 64, 3)), AIR);
    }
}
