//! Every block state of 1.21.50 with its network ID, plus the vanilla rules that depend on
//! the block: which way it faces when placed, what it drops, how long digging takes.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use tracing::warn;

use crate::items::{self, data_file};

pub const AIR: i32 = -604_749_536;

#[derive(Clone, Debug, PartialEq)]
pub enum Prop {
    Byte(i8),
    Int(i32),
    Str(String),
}

pub struct BlockState {
    pub name: String,
    pub props: BTreeMap<String, Prop>,
    pub hash: i32,
}

#[derive(Default)]
pub struct Blocks {
    states: Vec<BlockState>,
    by_hash: HashMap<i32, usize>,
    by_name: HashMap<String, Vec<usize>>,
    hardness: HashMap<String, f32>,
    blast: HashMap<String, f32>,
    /// How readily a block burns away, and how readily it catches fire.
    flammable: HashMap<String, (u16, u16)>,
}

// ------------------------------------------------------------------ loading

/// Reader for the "network" NBT of `canonical_block_states.nbt` (varint lengths).
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

enum Node {
    Value(Prop),
    Compound(BTreeMap<String, Node>),
}

impl Reader<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(b)
    }

    fn unsigned(&mut self) -> Option<u32> {
        let mut value = 0u32;
        for shift in (0..35).step_by(7) {
            let b = self.byte()?;
            value |= u32::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn string(&mut self) -> Option<String> {
        let len = self.unsigned()? as usize;
        let text = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        String::from_utf8(text.to_vec()).ok()
    }

    fn compound(&mut self, depth: u8) -> Option<BTreeMap<String, Node>> {
        if depth > 4 {
            return None;
        }
        let mut map = BTreeMap::new();
        loop {
            let tag = self.byte()?;
            if tag == 0 {
                return Some(map);
            }
            let name = self.string()?;
            let node = match tag {
                1 => Node::Value(Prop::Byte(self.byte()? as i8)),
                3 => {
                    let v = self.unsigned()?;
                    Node::Value(Prop::Int(((v >> 1) as i32) ^ -((v & 1) as i32)))
                }
                8 => Node::Value(Prop::Str(self.string()?)),
                10 => Node::Compound(self.compound(depth + 1)?),
                _ => return None,
            };
            map.insert(name, node);
        }
    }
}

fn put_name(out: &mut Vec<u8>, tag: u8, name: &str) {
    out.push(tag);
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u16).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

/// The network ID: FNV-1a of the little-endian NBT of name and states.
pub fn state_hash(name: &str, props: &BTreeMap<String, Prop>) -> i32 {
    let mut out = Vec::new();
    put_name(&mut out, 10, "");
    put_name(&mut out, 8, "name");
    put_text(&mut out, name);
    put_name(&mut out, 10, "states");
    for (key, value) in props {
        match value {
            Prop::Byte(v) => {
                put_name(&mut out, 1, key);
                out.push(*v as u8);
            }
            Prop::Int(v) => {
                put_name(&mut out, 3, key);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Prop::Str(v) => {
                put_name(&mut out, 8, key);
                put_text(&mut out, v);
            }
        }
    }
    out.extend_from_slice(&[0, 0]);
    let mut hash: u32 = 0x811c_9dc5;
    for byte in out {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    hash as i32
}

fn parse_states(bytes: &[u8]) -> Option<Vec<BlockState>> {
    let mut reader = Reader { bytes, at: 0 };
    let mut states = Vec::new();
    while reader.at < bytes.len() {
        if reader.byte()? != 10 {
            return None;
        }
        reader.string()?;
        let mut entry = reader.compound(0)?;
        let Some(Node::Value(Prop::Str(name))) = entry.remove("name") else {
            return None;
        };
        let Some(Node::Compound(nodes)) = entry.remove("states") else {
            return None;
        };
        let props: BTreeMap<String, Prop> = nodes
            .into_iter()
            .filter_map(|(key, node)| match node {
                Node::Value(value) => Some((key, value)),
                Node::Compound(_) => None,
            })
            .collect();
        let hash = state_hash(&name, &props);
        states.push(BlockState { name, props, hash });
    }
    Some(states)
}

static BLOCKS: OnceLock<Blocks> = OnceLock::new();

pub fn get() -> &'static Blocks {
    BLOCKS.get_or_init(Blocks::load)
}

impl Blocks {
    fn load() -> Self {
        let mut blocks = Blocks::default();
        match std::fs::read(data_file("canonical_block_states.nbt")) {
            Ok(bytes) => match parse_states(&bytes) {
                Some(states) => blocks.states = states,
                None => warn!("canonical_block_states.nbt is damaged"),
            },
            Err(error) => warn!("no block states ({error}): placing and drops are limited"),
        }
        for (index, state) in blocks.states.iter().enumerate() {
            blocks.by_hash.insert(state.hash, index);
            blocks.by_name.entry(state.name.clone()).or_default().push(index);
        }
        let table = std::fs::read_to_string(data_file("block_properties_table.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        if let Some(Value::Object(map)) = table {
            for (name, props) in map {
                if let Some(h) = props["hardness"].as_f64() {
                    blocks.hardness.insert(name.clone(), h as f32);
                }
                let burn = props["flammability"].as_u64().unwrap_or(0) as u16;
                let catch = props["flameEncouragement"].as_u64().unwrap_or(0) as u16;
                if burn > 0 || catch > 0 {
                    blocks.flammable.insert(name.clone(), (burn, catch));
                }
                if let Some(b) = props["blastResistance"].as_f64() {
                    blocks.blast.insert(name, b as f32);
                }
            }
        }
        blocks
    }

    pub fn state(&self, hash: i32) -> Option<&BlockState> {
        self.by_hash.get(&hash).map(|&i| &self.states[i])
    }

    /// The block name of a network ID, without the `minecraft:` prefix.
    pub fn name(&self, hash: i32) -> &str {
        match self.state(hash) {
            Some(state) => short_name(&state.name),
            None => match hash {
                AIR => "air",
                -2_144_268_767 => "stone",
                -2_108_756_090 => "dirt",
                -567_203_660 => "grass_block",
                -173_245_189 => "bedrock",
                _ => "unknown",
            },
        }
    }

    pub fn default_of(&self, name: &str) -> Option<i32> {
        let full = format!("minecraft:{name}");
        self.by_name.get(&full).map(|list| self.states[list[0]].hash)
    }

    pub fn prop(&self, hash: i32, key: &str) -> Option<&Prop> {
        self.state(hash)?.props.get(key)
    }

    /// The same block with one state changed; unchanged when the block has no such state.
    pub fn with(&self, hash: i32, key: &str, value: Prop) -> i32 {
        let Some(state) = self.state(hash) else {
            return hash;
        };
        if !state.props.contains_key(key) {
            return hash;
        }
        let mut wanted = state.props.clone();
        wanted.insert(key.to_string(), value);
        self.by_name[&state.name]
            .iter()
            .map(|&i| &self.states[i])
            .find(|other| other.props == wanted)
            .map_or(hash, |other| other.hash)
    }

    pub fn hardness(&self, hash: i32) -> f32 {
        match self.state(hash).and_then(|s| self.hardness.get(&s.name)) {
            Some(&h) => h,
            None => match self.name(hash) {
                "grass_block" => 0.6,
                "dirt" => 0.5,
                "stone" => 1.5,
                "bedrock" => -1.0,
                _ => 1.0,
            },
        }
    }

    pub fn flammability(&self, hash: i32) -> u16 {
        self.state(hash)
            .and_then(|s| self.flammable.get(&s.name))
            .map_or(0, |f| f.0)
    }

    pub fn flame_odds(&self, hash: i32) -> u16 {
        self.state(hash)
            .and_then(|s| self.flammable.get(&s.name))
            .map_or(0, |f| f.1)
    }

    pub fn blast_resistance(&self, hash: i32) -> f32 {
        match self.state(hash).and_then(|s| self.blast.get(&s.name)) {
            Some(&b) => b,
            None if self.name(hash) == "bedrock" => 3_600_000.0,
            None => 1.0,
        }
    }
}

pub fn short_name(name: &str) -> &str {
    name.strip_prefix("minecraft:").unwrap_or(name)
}

// ------------------------------------------------------------------ chance

/// A small random number generator (xorshift); good enough for drops and explosions.
pub fn random() -> f32 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut x = STATE.load(Ordering::Relaxed);
    if x == 0 {
        x = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0x9e37_79b9, |d| d.as_nanos() as u64 | 1);
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, Ordering::Relaxed);
    ((x >> 40) as f32) / ((1u32 << 24) as f32)
}

fn between(low: u16, high: u16) -> u16 {
    low + (random() * f32::from(high - low + 1)) as u16
}

// ------------------------------------------------------------------- tools

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToolKind {
    Hand,
    Pickaxe,
    Shovel,
    Axe,
    Shears,
    Sword,
    Hoe,
}

#[derive(Clone, Copy, Debug)]
pub struct Tool {
    pub kind: ToolKind,
    pub tier: u8,
    pub speed: f32,
}

pub const HAND: Tool = Tool {
    kind: ToolKind::Hand,
    tier: 0,
    speed: 1.0,
};

pub fn tool(item: &str) -> Tool {
    let item = short_name(item);
    let kind = if item.ends_with("_pickaxe") {
        ToolKind::Pickaxe
    } else if item.ends_with("_shovel") {
        ToolKind::Shovel
    } else if item.ends_with("_axe") {
        ToolKind::Axe
    } else if item.ends_with("_sword") {
        ToolKind::Sword
    } else if item.ends_with("_hoe") {
        ToolKind::Hoe
    } else if item == "shears" {
        ToolKind::Shears
    } else {
        return HAND;
    };
    let (tier, speed) = match item.split('_').next().unwrap_or("") {
        "wooden" => (1, 2.0),
        "golden" => (1, 12.0),
        "stone" => (2, 4.0),
        "iron" => (3, 6.0),
        "diamond" => (4, 8.0),
        "netherite" => (5, 9.0),
        _ => (1, 5.0),
    };
    Tool { kind, tier, speed }
}

/// The pickaxe tier a block needs to drop anything (0 = no pickaxe needed).
pub fn pickaxe_tier(block: &str) -> u8 {
    match block {
        "obsidian" | "crying_obsidian" | "ancient_debris" | "netherite_block" => 4,
        "diamond_ore" | "deepslate_diamond_ore" | "emerald_ore" | "deepslate_emerald_ore"
        | "gold_ore" | "deepslate_gold_ore" | "redstone_ore" | "deepslate_redstone_ore"
        | "lit_redstone_ore" | "diamond_block" | "emerald_block" | "gold_block" => 3,
        "iron_ore" | "deepslate_iron_ore" | "copper_ore" | "deepslate_copper_ore" | "lapis_ore"
        | "deepslate_lapis_ore" | "iron_block" | "lapis_block" => 2,
        _ => {
            let soft = ["glowstone", "redstone_wire", "redstone_torch", "button", "redstone_lamp"];
            if soft.iter().any(|s| block.contains(s)) || block.ends_with("_powder") {
                return 0;
            }
            let hard = [
                "stone", "cobble", "_ore", "brick", "concrete", "terracotta", "netherrack",
                "basalt", "blackstone", "deepslate", "tuff", "calcite", "andesite", "diorite",
                "granite", "prismarine", "quartz", "purpur", "copper", "furnace", "anvil",
                "hopper", "cauldron", "dripstone", "amethyst_block", "iron_", "smoker",
                "dispenser", "dropper", "observer", "enchanting_table", "lodestone", "rail",
                "coal_block", "bone_block", "nylium", "magma", "respawn_anchor", "bell",
            ];
            u8::from(hard.iter().any(|h| block.contains(h)))
        }
    }
}

fn best_tool(block: &str) -> ToolKind {
    if pickaxe_tier(block) > 0 || block.contains("ice") {
        ToolKind::Pickaxe
    } else if ["dirt", "grass_block", "sand", "gravel", "clay", "snow", "mud", "soul_soil", "podzol", "mycelium", "farmland", "grass_path", "powder"]
        .iter()
        .any(|s| block.contains(s))
    {
        ToolKind::Shovel
    } else if ["log", "wood", "planks", "stem", "fence", "bookshelf", "chest", "crafting", "barrel", "ladder", "sign", "door", "pumpkin", "melon"]
        .iter()
        .any(|s| block.contains(s))
    {
        ToolKind::Axe
    } else if block.contains("leaves") || block.contains("wool") || block == "web" {
        ToolKind::Shears
    } else {
        ToolKind::Hand
    }
}

/// Ticks needed to dig a block, the vanilla way; `None` when it cannot be broken.
pub fn break_ticks(hash: i32, tool: Tool) -> Option<u32> {
    let blocks = get();
    let hardness = blocks.hardness(hash);
    if hardness < 0.0 {
        return None;
    }
    let name = blocks.name(hash);
    let right = tool.kind == best_tool(name) && tool.kind != ToolKind::Hand;
    let harvest = pickaxe_tier(name) == 0
        || (tool.kind == ToolKind::Pickaxe && tool.tier >= pickaxe_tier(name));
    let base = if harvest { 1.5 } else { 5.0 };
    let speed = if right { tool.speed } else { 1.0 };
    Some(((hardness * base / speed * 20.0 - 0.001).ceil() as u32).max(1))
}

// ------------------------------------------------------------------- drops

/// What a block gives when a survival player (or an explosion) breaks it, following the
/// vanilla loot tables (without enchantments). Names are without `minecraft:`.
pub fn drops(block: &str, tool: Tool) -> Vec<(String, u16)> {
    let tier = pickaxe_tier(block);
    if tier > 0 && !(tool.kind == ToolKind::Pickaxe && tool.tier >= tier) {
        return Vec::new();
    }
    let one = |name: &str| vec![(name.to_string(), 1)];
    let many = |name: &str, low, high| vec![(name.to_string(), between(low, high))];
    let shears = tool.kind == ToolKind::Shears;
    let ore = block.strip_prefix("deepslate_").unwrap_or(block);
    match ore {
        "coal_ore" => return one("coal"),
        "iron_ore" => return one("raw_iron"),
        "gold_ore" => return one("raw_gold"),
        "copper_ore" => return many("raw_copper", 2, 5),
        "diamond_ore" => return one("diamond"),
        "emerald_ore" => return one("emerald"),
        "lapis_ore" => return many("lapis_lazuli", 4, 9),
        "redstone_ore" | "lit_redstone_ore" => return many("redstone", 4, 5),
        _ => {}
    }
    if block.ends_with("leaves") || block.ends_with("leaves_flowered") {
        if shears {
            return one(block);
        }
        let mut out = Vec::new();
        if random() < 0.05 {
            let tree = block.split("_leaves").next().unwrap_or("oak");
            out.push((format!("{tree}_sapling"), 1));
        }
        if random() < 0.02 {
            out.push(("stick".to_string(), between(1, 2)));
        }
        if (block.starts_with("oak_") || block.starts_with("dark_oak_")) && random() < 0.005 {
            out.push(("apple".to_string(), 1));
        }
        return out;
    }
    if block.contains("double_slab") || block.contains("double_cut_copper_slab") {
        return vec![(block.replace("double_", ""), 2)];
    }
    if block.contains("glass") {
        return if block == "tinted_glass" { one(block) } else { Vec::new() };
    }
    if block.ends_with("_door") {
        return one(block);
    }
    if block.ends_with("_wall_sign") || block.ends_with("_standing_sign") {
        let wood = block.replace("_wall_sign", "").replace("_standing_sign", "");
        return one(&format!("{wood}_sign"));
    }
    match block {
        "stone" => one("cobblestone"),
        "deepslate" => one("cobbled_deepslate"),
        "grass_block" | "mycelium" | "podzol" | "farmland" | "grass_path" => one("dirt"),
        "quartz_ore" => one("quartz"),
        "nether_gold_ore" => many("gold_nugget", 2, 6),
        "gravel" => one(if random() < 0.1 { "flint" } else { "gravel" }),
        "clay" => vec![("clay_ball".to_string(), 4)],
        "glowstone" => many("glowstone_dust", 2, 4),
        "sea_lantern" => many("prismarine_crystals", 2, 3),
        "melon_block" => many("melon_slice", 3, 7),
        "bookshelf" => vec![("book".to_string(), 3)],
        "snow" => vec![("snowball".to_string(), 4)],
        "ender_chest" => vec![("obsidian".to_string(), 8)],
        "web" => one("string"),
        "short_grass" | "tall_grass" | "fern" | "large_fern" => {
            if shears {
                one(block)
            } else if random() < 0.125 {
                one("wheat_seeds")
            } else {
                Vec::new()
            }
        }
        "redstone_wire" => one("redstone"),
        "standing_sign" | "wall_sign" => one("oak_sign"),
        "unpowered_repeater" | "powered_repeater" => one("repeater"),
        "unpowered_comparator" | "powered_comparator" => one("comparator"),
        "unlit_redstone_torch" => one("redstone_torch"),
        "reeds" => one("sugar_cane"),
        "trip_wire" => one("string"),
        "lit_furnace" => one("furnace"),
        "lit_redstone_lamp" => one("redstone_lamp"),
        "wheat" => one("wheat_seeds"),
        "carrots" => one("carrot"),
        "potatoes" => one("potato"),
        "beetroot" => one("beetroot_seeds"),
        "air" | "bedrock" | "fire" | "soul_fire" | "water" | "flowing_water" | "lava"
        | "flowing_lava" | "cake" | "mob_spawner" | "end_portal_frame" | "end_portal" | "portal"
        | "budding_amethyst" | "unknown" => Vec::new(),
        other => one(other),
    }
}

// --------------------------------------------------------------- placement

/// Items that place a block with another name.
fn placed_block(item: &str) -> Option<String> {
    let name = match item {
        "redstone" => "redstone_wire",
        "repeater" => "unpowered_repeater",
        "comparator" => "unpowered_comparator",
        "sugar_cane" => "reeds",
        "wheat_seeds" => "wheat",
        "carrot" => "carrots",
        "potato" => "potatoes",
        "beetroot_seeds" => "beetroot",
        "melon_seeds" => "melon_stem",
        "pumpkin_seeds" => "pumpkin_stem",
        "string" => "trip_wire",
        "sweet_berries" => "sweet_berry_bush",
        "glow_berries" => "cave_vines",
        "water_bucket" => "water",
        "lava_bucket" => "lava",
        "powder_snow_bucket" => "powder_snow",
        "oak_sign" => "standing_sign",
        "dark_oak_sign" => "darkoak_standing_sign",
        "chain" | "frame" | "glow_frame" | "nether_sprouts" => item,
        "nether_wart" | "kelp" | "cake" | "cauldron" | "brewing_stand" | "flower_pot" | "hopper"
        | "campfire" | "soul_campfire" | "bed" => item,
        other if other.ends_with("_door") => other,
        other if other.ends_with("_sign") && !other.ends_with("hanging_sign") => {
            return Some(other.replace("_sign", "_standing_sign"));
        }
        _ => return None,
    };
    Some(name.to_string())
}

/// Where and how a player clicked.
#[derive(Clone, Copy, Debug)]
pub struct Click {
    pub face: i32,
    /// Position of the click inside the block, each part 0 to 1.
    pub point: (f32, f32, f32),
    pub yaw: f32,
    pub pitch: f32,
}

/// 0 south, 1 west, 2 north, 3 east.
fn facing(yaw: f32) -> usize {
    ((yaw.rem_euclid(360.0) + 45.0) / 90.0) as usize % 4
}

const HORIZONTAL: [&str; 4] = ["south", "west", "north", "east"];

fn oriented(name: &str, mut hash: i32, click: Click) -> i32 {
    let blocks = get();
    let look = facing(click.yaw);
    let back = (look + 2) % 4;
    let top = click.face == 0 || (click.face > 1 && click.point.1 > 0.5);
    let axis = match click.face {
        0 | 1 => "y",
        2 | 3 => "z",
        _ => "x",
    };
    hash = blocks.with(hash, "pillar_axis", Prop::Str(axis.into()));
    let half = if top { "top" } else { "bottom" };
    hash = blocks.with(hash, "minecraft:vertical_half", Prop::Str(half.into()));
    hash = blocks.with(hash, "upside_down_bit", Prop::Byte(i8::from(top)));
    // Stairs and trapdoors number the directions east, west, south, north.
    let stair = [2, 1, 3, 0][look];
    hash = blocks.with(hash, "weirdo_direction", Prop::Int(stair));
    // A fence gate faces the way the player looks, a chest or furnace faces the player.
    let cardinal = if name.contains("gate") || name.ends_with("_door") { look } else { back };
    hash = blocks.with(hash, "minecraft:cardinal_direction", Prop::Str(HORIZONTAL[cardinal].into()));
    let direction = if name.contains("trapdoor") {
        stair
    } else if name.ends_with("_door") {
        [1, 2, 3, 0][look]
    } else {
        look as i32
    };
    hash = blocks.with(hash, "direction", Prop::Int(direction));
    let torch = match click.face {
        2 => "south",
        3 => "north",
        4 => "east",
        5 => "west",
        _ => "top",
    };
    hash = blocks.with(hash, "torch_facing_direction", Prop::Str(torch.into()));
    // facing_direction: 0 down, 1 up, 2 north, 3 south, 4 west, 5 east.
    let toward = [3, 4, 2, 5]; // the face that looks in the direction south, west, north, east
    let machine = ["piston", "dispenser", "dropper", "observer", "barrel", "crafter"];
    let value = if machine.iter().any(|m| name.contains(m)) {
        let observer = name.contains("observer");
        if click.pitch > 45.0 {
            i32::from(!observer)
        } else if click.pitch < -45.0 {
            i32::from(observer)
        } else {
            toward[if observer { look } else { back }]
        }
    } else {
        click.face
    };
    blocks.with(hash, "facing_direction", Prop::Int(value))
}

/// The blocks that placing `item` at `position` puts into the world: one, or two for doors
/// and beds. `default` is the block state of the creative menu entry, if there is one.
pub fn placement(
    item: &str,
    default: Option<i32>,
    position: (i32, i32, i32),
    click: Click,
) -> Vec<((i32, i32, i32), i32)> {
    let blocks = get();
    let item = short_name(item);
    let mut hash = match placed_block(item) {
        Some(name) => match blocks.default_of(&name) {
            Some(hash) => hash,
            None => return Vec::new(),
        },
        None => match default {
            Some(hash) => hash,
            None => return Vec::new(),
        },
    };
    // Signs on the side of a block hang on the wall.
    if blocks.name(hash).ends_with("standing_sign") {
        if click.face == 0 {
            return Vec::new();
        }
        if click.face > 1 {
            let wall = blocks.name(hash).replace("standing_sign", "wall_sign");
            if let Some(wall_hash) = blocks.default_of(&wall) {
                hash = blocks.with(wall_hash, "facing_direction", Prop::Int(click.face));
            }
        } else {
            let turn = ((click.yaw + 180.0).rem_euclid(360.0) / 22.5 + 0.5) as i32 % 16;
            hash = blocks.with(hash, "ground_sign_direction", Prop::Int(turn));
        }
        return vec![(position, hash)];
    }
    let name = blocks.name(hash).to_string();
    hash = oriented(&name, hash, click);
    let (x, y, z) = position;
    if name.ends_with("_door") {
        let upper = blocks.with(hash, "upper_block_bit", Prop::Byte(1));
        return vec![(position, hash), ((x, y + 1, z), upper)];
    }
    if name == "bed" {
        let (dx, dz) = [(0, 1), (-1, 0), (0, -1), (1, 0)][facing(click.yaw)];
        let head = blocks.with(hash, "head_piece_bit", Prop::Byte(1));
        return vec![(position, hash), ((x + dx, y, z + dz), head)];
    }
    vec![(position, hash)]
}

/// The other half of a door or bed, so both break together.
pub fn partner(hash: i32, (x, y, z): (i32, i32, i32)) -> Option<(i32, i32, i32)> {
    let blocks = get();
    let name = blocks.name(hash);
    if name.ends_with("_door") && !name.contains("trapdoor") {
        let upper = blocks.prop(hash, "upper_block_bit") == Some(&Prop::Byte(1));
        return Some((x, if upper { y - 1 } else { y + 1 }, z));
    }
    if name == "bed" {
        let Some(&Prop::Int(direction)) = blocks.prop(hash, "direction") else {
            return None;
        };
        let (dx, dz) = [(0, 1), (-1, 0), (0, -1), (1, 0)][direction as usize % 4];
        let head = blocks.prop(hash, "head_piece_bit") == Some(&Prop::Byte(1));
        let sign = if head { -1 } else { 1 };
        return Some((x + dx * sign, y, z + dz * sign));
    }
    None
}

/// The item a player sees for a block name, for drops.
pub fn item_stack(name: &str, count: u16) -> Option<crate::entities::Stack> {
    let descriptor = items::get().stack(&format!("minecraft:{name}"), count)?;
    Some(crate::entities::Stack::from_net(&descriptor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_match_the_official_ids() {
        assert_eq!(state_hash("minecraft:stone", &BTreeMap::new()), -2_144_268_767);
        let bedrock = BTreeMap::from([("infiniburn_bit".to_string(), Prop::Byte(0))]);
        assert_eq!(state_hash("minecraft:bedrock", &bedrock), -173_245_189);
    }

    #[test]
    fn vanilla_tools_and_drops() {
        let pick = tool("minecraft:wooden_pickaxe");
        assert!(drops("stone", HAND).is_empty(), "stone needs a pickaxe");
        assert_eq!(drops("stone", pick), vec![("cobblestone".to_string(), 1)]);
        assert!(drops("diamond_ore", pick).is_empty(), "wood is too weak for diamonds");
        assert_eq!(drops("diamond_ore", tool("iron_pickaxe")), vec![("diamond".to_string(), 1)]);
        assert_eq!(drops("grass_block", HAND), vec![("dirt".to_string(), 1)]);
        assert!(drops("glass", HAND).is_empty());
        assert_eq!(pickaxe_tier("glowstone"), 0);
        assert_eq!(pickaxe_tier("sand"), 0);
        assert_eq!(pickaxe_tier("sandstone"), 1);
    }

    #[test]
    fn digging_times_match_vanilla() {
        // By hand: grass 0.9 s, stone 7.5 s; with a wooden pickaxe stone takes 1.15 s.
        assert_eq!(break_ticks(-567_203_660, HAND), Some(18));
        assert_eq!(break_ticks(-2_144_268_767, HAND), Some(150));
        assert_eq!(break_ticks(-2_144_268_767, tool("wooden_pickaxe")), Some(23));
        assert_eq!(break_ticks(-173_245_189, HAND), None);
    }

    #[test]
    fn blocks_are_oriented_like_vanilla() {
        let blocks = get();
        if blocks.states.is_empty() {
            return; // needs the data files
        }
        let log = blocks.default_of("oak_log").unwrap();
        let click = Click { face: 5, point: (1.0, 0.2, 0.5), yaw: 90.0, pitch: 0.0 };
        let placed = placement("oak_log", Some(log), (0, 70, 0), click);
        assert_eq!(blocks.prop(placed[0].1, "pillar_axis"), Some(&Prop::Str("x".into())));
        let door = placement("wooden_door", None, (0, 64, 0), click);
        assert_eq!(door.len(), 2, "a door has two halves");
        assert_eq!(partner(door[0].1, (0, 64, 0)), Some((0, 65, 0)));
        let stairs = blocks.default_of("oak_stairs").unwrap();
        let placed = placement("oak_stairs", Some(stairs), (0, 70, 0), click);
        assert_eq!(blocks.prop(placed[0].1, "weirdo_direction"), Some(&Prop::Int(1)), "west");
    }
}
