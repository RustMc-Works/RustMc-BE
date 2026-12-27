//! A tiny flat world for protocol 766: bedrock at the bottom, stone, three layers of dirt
//! and a grass surface at y=63. Every chunk is identical, so the payload is built once.
//!
//! With `block_network_ids_are_hashes` the network ID of a block is the FNV-1a 32-bit
//! hash of its state NBT (name + states, little-endian NBT). All the hashes below were
//! checked against the official 1.21.50 block state list.
//!
//! Debug switch: `RUSTMC_SKIP=biome,abilities,chunks` leaves those packets out, so a
//! "Server sent broken packet" error can be traced to one packet by trial.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use bedrock::network::tokio::Connection;
use bedrock::protocol::v662::packets::{
    BiomeDefinitionListPacket, ChunkRadiusUpdatedPacket, LevelChunkPacket,
    NetworkChunkPublisherUpdatePacket,
};
use bedrock::protocol::v662::types::{BlockPos, ChunkPos};
use tracing::{debug, warn};

use crate::server::Server;
use crate::{BoxError, Protocol};

const AIR: i32 = -604_749_536;
const STONE: i32 = -2_144_268_767;
const DIRT: i32 = -2_108_756_090;
const GRASS_BLOCK: i32 = -567_203_660;
const BEDROCK: i32 = -173_245_189; // minecraft:bedrock, infiniburn_bit = false

const MIN_SUBCHUNK: i32 = -4; // the world bottom is y = -64
const SUBCHUNKS: u32 = 8; // y = -64 ..= 63
const SURFACE_Y: i32 = 63; // topmost solid block
pub const MAX_VIEW_RADIUS: i32 = 6; // in chunks
const PLAINS: i32 = 1; // biome id

fn block_at(y: i32) -> i32 {
    match y {
        -64 => BEDROCK,
        -63..=59 => STONE,
        60..=62 => DIRT,
        63 => GRASS_BLOCK,
        _ => AIR,
    }
}

fn skipped(what: &str) -> bool {
    std::env::var("RUSTMC_SKIP")
        .map(|list| list.split(',').any(|item| item.trim() == what))
        .unwrap_or(false)
}

/// Zig-zag encoded signed VarInt32.
fn push_varint(out: &mut Vec<u8>, value: i32) {
    let mut v = ((value << 1) ^ (value >> 31)) as u32;
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

/// Valid bit widths of a paletted storage and the smallest one that fits a palette.
fn bits_for(palette_len: usize) -> u32 {
    match palette_len {
        0..=2 => 1,
        3..=4 => 2,
        5..=8 => 3,
        9..=16 => 4,
        17..=32 => 5,
        33..=64 => 6,
        65..=256 => 8,
        _ => 16,
    }
}

/// One paletted storage in network format: header, packed indices, palette.
fn push_storage(out: &mut Vec<u8>, indices: &[u16; 4096], palette: &[i32]) {
    let bits = bits_for(palette.len());
    let per_word = (32 / bits) as usize;
    let mut words = vec![0u32; 4096usize.div_ceil(per_word)];
    for (i, &index) in indices.iter().enumerate() {
        words[i / per_word] |= u32::from(index) << ((i % per_word) as u32 * bits);
    }
    out.push(((bits as u8) << 1) | 1); // lowest bit: network (runtime ID) palette
    for word in words {
        out.extend_from_slice(&word.to_le_bytes());
    }
    push_varint(out, palette.len() as i32);
    for &id in palette {
        push_varint(out, id);
    }
}

fn push_biomes(out: &mut Vec<u8>) {
    // One storage per sub chunk of the whole 24-section column, all plains.
    for _ in 0..24 {
        push_storage(out, &[0u16; 4096], &[PLAINS]);
    }
}

/// Writes one sub chunk from a function that returns the block at (x, y, z) inside it.
fn push_subchunk(out: &mut Vec<u8>, index: i32, block: impl Fn(usize, usize, usize) -> i32) {
    let mut palette: Vec<i32> = Vec::new();
    let mut indices = [0u16; 4096];
    for x in 0..16usize {
        for z in 0..16usize {
            for y in 0..16usize {
                let id = block(x, y, z);
                let slot = match palette.iter().position(|&p| p == id) {
                    Some(slot) => slot,
                    None => {
                        palette.push(id);
                        palette.len() - 1
                    }
                };
                indices[(x << 8) | (z << 4) | y] = slot as u16;
            }
        }
    }
    out.push(9); // sub chunk format version
    out.push(1); // one block layer
    out.push(index as i8 as u8); // absolute sub chunk index (-4 = lowest)
    push_storage(out, &indices, &palette);
}

fn flat_chunk_data() -> Vec<u8> {
    let mut out = Vec::new();
    for index in MIN_SUBCHUNK..MIN_SUBCHUNK + SUBCHUNKS as i32 {
        push_subchunk(&mut out, index, |_, y, _| block_at(index * 16 + y as i32));
    }
    push_biomes(&mut out);
    out.push(0); // border blocks
    // No block entities, so nothing follows.
    out
}

/// The overworld is 384 blocks high: y = -64 ..= 319.
pub const MIN_Y: i32 = -64;
pub const MAX_Y: i32 = 319;

/// One edited sub chunk: 16 x 16 x 16 block IDs, indexed by y, z, x.
type Section = Box<[i32; 4096]>;

/// The blocks of the world. Only sub chunks that somebody changed are stored (16 KB each);
/// everything else is the flat world.
pub struct World {
    flat: Vec<u8>,
    edited: HashMap<(i32, i32), [Option<Section>; 24]>,
}

fn flat_section(sub: usize) -> Section {
    let mut section = Box::new([AIR; 4096]);
    for (y, row) in section.chunks_mut(256).enumerate() {
        row.fill(block_at(MIN_Y + (sub * 16 + y) as i32));
    }
    section
}

impl World {
    pub fn new() -> Self {
        Self {
            flat: flat_chunk_data(),
            edited: HashMap::new(),
        }
    }

    fn slot(x: i32, y: i32, z: i32) -> (usize, usize) {
        let height = (y - MIN_Y) as usize;
        (height / 16, (height % 16) * 256 + ((z & 15) as usize) * 16 + (x & 15) as usize)
    }

    /// The block hash at a position (air outside the world).
    pub fn block(&self, x: i32, y: i32, z: i32) -> i32 {
        if !(MIN_Y..=MAX_Y).contains(&y) {
            return AIR;
        }
        let (sub, index) = Self::slot(x, y, z);
        match self.edited.get(&(x >> 4, z >> 4)).and_then(|column| column[sub].as_ref()) {
            Some(section) => section[index],
            None => block_at(y),
        }
    }

    /// Changes one block. Returns false when the position is outside the world.
    pub fn set_block(&mut self, x: i32, y: i32, z: i32, hash: i32) -> bool {
        if !(MIN_Y..=MAX_Y).contains(&y) {
            return false;
        }
        let (sub, index) = Self::slot(x, y, z);
        let column = self.edited.entry((x >> 4, z >> 4)).or_default();
        column[sub].get_or_insert_with(|| flat_section(sub))[index] = hash;
        true
    }

    /// Checks and changes a block in one step, so two players acting on the same block
    /// at the same moment cannot both succeed. Returns true when the block was changed.
    pub fn replace_block(&mut self, x: i32, y: i32, z: i32, expected: i32, hash: i32) -> bool {
        self.block(x, y, z) == expected && self.set_block(x, y, z, hash)
    }

    /// The payload of a LevelChunk packet and its number of sub chunks.
    pub fn chunk_payload(&self, cx: i32, cz: i32) -> (Vec<u8>, u32) {
        let Some(column) = self.edited.get(&(cx, cz)) else {
            return (self.flat.clone(), SUBCHUNKS);
        };
        let section = |sub: usize| -> Option<Section> {
            match &column[sub] {
                Some(section) => Some(section.clone()),
                None => (sub < SUBCHUNKS as usize).then(|| flat_section(sub)),
            }
        };
        let is_empty = |sub: usize| section(sub).is_none_or(|s| s.iter().all(|&b| b == AIR));
        // Send sub chunks up to the highest one that contains something.
        let count = (0..24).rev().find(|&sub| !is_empty(sub)).map_or(0, |top| top + 1);
        let mut out = Vec::new();
        for sub in 0..count {
            let index = MIN_SUBCHUNK + sub as i32;
            match section(sub).filter(|s| s.iter().any(|&b| b != AIR)) {
                Some(blocks) => {
                    push_subchunk(&mut out, index, |x, y, z| blocks[y * 256 + z * 16 + x]);
                }
                None => out.extend_from_slice(&[9, 0, index as i8 as u8]), // no block layers
            }
        }
        push_biomes(&mut out);
        out.push(0); // border blocks
        (out, count as u32)
    }
}

/// The client builds its biome table from this packet, and the chunks refer to biome IDs.
/// Read the official 1.21.50 list (network NBT) from `biome_definitions.nbt` (the `data`
/// folder, or the path in `RUSTMC_BIOMES`). Read once, then kept.
fn load_biomes() -> &'static HashMap<String, nbtx::Value> {
    static BIOMES: OnceLock<HashMap<String, nbtx::Value>> = OnceLock::new();
    BIOMES.get_or_init(|| {
        let path = std::env::var("RUSTMC_BIOMES")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| crate::items::data_file("biome_definitions.nbt"));
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(
                    "could not read {}: {error}. Joining will probably fail: \
                     download biome_definitions.nbt (run install.sh)",
                    path.display()
                );
                return HashMap::new();
            }
        };
        match nbtx::from_varint_bytes::<HashMap<String, nbtx::Value>>(&mut bytes.as_slice()) {
            Ok(map) => {
                debug!("loaded {} biome definitions from {}", map.len(), path.display());
                map
            }
            Err(error) => {
                warn!("could not parse {}: {error:?}", path.display());
                HashMap::new()
            }
        }
    })
}

/// Sent right after StartGame: the biome table.
pub async fn send_biomes(conn: &mut Connection<Protocol>) -> Result<(), BoxError> {
    if skipped("biome") {
        warn!("RUSTMC_SKIP: leaving out the biome list");
        return Ok(());
    }
    conn.send(&[Protocol::BiomeDefinitionListPacket(Box::new(
        BiomeDefinitionListPacket {
            biome_definition_data: load_biomes().clone(),
        },
    ))])
    .await?;
    debug!("sent the biome list");
    Ok(())
}

/// The client asked for a view distance; the server answers with what it will really use.
pub fn accepted_radius(requested: i32) -> i32 {
    requested.clamp(2, MAX_VIEW_RADIUS)
}

pub async fn send_radius_update(
    conn: &mut Connection<Protocol>,
    radius: i32,
) -> Result<(), BoxError> {
    conn.send(&[Protocol::ChunkRadiusUpdatedPacket(Box::new(
        ChunkRadiusUpdatedPacket {
            chunk_radius: radius,
        },
    ))])
    .await?;
    debug!("sent the chunk radius {radius}");
    Ok(())
}

/// Which chunks a client already has, so only new ones are sent as the player walks.
#[derive(Default)]
pub struct ChunkTracker {
    sent: HashSet<(i32, i32)>,
    center: Option<(i32, i32)>,
}

impl ChunkTracker {
    /// The chunk the player currently stands in, if it changed since the last call.
    pub fn moved_to(&mut self, x: f32, z: f32) -> Option<(i32, i32)> {
        let chunk = ((x.floor() as i32) >> 4, (z.floor() as i32) >> 4);
        if self.center == Some(chunk) {
            None
        } else {
            self.center = Some(chunk);
            Some(chunk)
        }
    }

    /// Forget everything, for example after a change of view distance.
    pub fn reset(&mut self) {
        self.sent.clear();
        self.center = None;
    }
}

/// Tells the client where the loaded area is centred and sends the chunks it lacks,
/// nearest first.
pub async fn send_chunks(
    conn: &mut Connection<Protocol>,
    server: &Server,
    tracker: &mut ChunkTracker,
    center: (i32, i32),
    radius: i32,
) -> Result<(), BoxError> {
    if skipped("chunks") {
        warn!("RUSTMC_SKIP: leaving out the chunks");
        return Ok(());
    }

    conn.send(&[Protocol::NetworkChunkPublisherUpdatePacket(Box::new(
        NetworkChunkPublisherUpdatePacket {
            new_view_position: BlockPos {
                x: center.0 * 16 + 8,
                y: SURFACE_Y + 1,
                z: center.1 * 16 + 8,
            },
            new_view_radius: (radius * 16) as u32,
            server_built_chunks: vec![],
        },
    ))])
    .await?;

    // The client keeps exactly the chunks inside this circle and drops the others, so a
    // chunk outside it must be sent again when the player comes back.
    let reach = i64::from(radius) * i64::from(radius) + i64::from(radius);
    let distance = |&(x, z): &(i32, i32)| {
        let dx = i64::from(x - center.0);
        let dz = i64::from(z - center.1);
        dx * dx + dz * dz
    };
    tracker.sent.retain(|chunk| distance(chunk) <= reach);

    let mut wanted: Vec<(i32, i32)> = Vec::new();
    for dx in -radius..=radius {
        for dz in -radius..=radius {
            let chunk = (center.0 + dx, center.1 + dz);
            if distance(&chunk) <= reach && !tracker.sent.contains(&chunk) {
                wanted.push(chunk);
            }
        }
    }
    wanted.sort_by_key(distance);

    for group in wanted.chunks(8) {
        let packets: Vec<Protocol> = {
            let world = server.world();
            group
                .iter()
                .map(|&(x, z)| {
                    let (data, sub_chunk_count) = world.chunk_payload(x, z);
                    Protocol::LevelChunkPacket(Box::new(LevelChunkPacket {
                        chunk_position: ChunkPos { x, z },
                        dimension_id: 0,
                        sub_chunk_count,
                        sub_chunk_limit: 0,
                        cache_enabled: false,
                        cache_blobs: vec![],
                        serialized_chunk_data: data,
                    }))
                })
                .collect()
        };
        conn.send(&packets).await?;
        tracker.sent.extend(group.iter().copied());
    }
    debug!("sent {} chunks around {center:?}", wanted.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads one storage back the way the client does and returns (palette, indices).
    fn read_storage(data: &[u8], at: &mut usize) -> (Vec<i32>, Vec<u16>) {
        let header = data[*at];
        *at += 1;
        assert_eq!(header & 1, 1, "network palette flag");
        let bits = u32::from(header >> 1);
        let per_word = (32 / bits) as usize;
        let word_count = 4096usize.div_ceil(per_word);
        let mut indices = Vec::new();
        for w in 0..word_count {
            let word = u32::from_le_bytes(data[*at + w * 4..*at + w * 4 + 4].try_into().unwrap());
            for k in 0..per_word {
                if indices.len() < 4096 {
                    indices.push(((word >> (k as u32 * bits)) & ((1 << bits) - 1)) as u16);
                }
            }
        }
        *at += word_count * 4;
        let varint = |at: &mut usize| {
            let mut v = 0u32;
            let mut shift = 0;
            loop {
                let b = data[*at];
                *at += 1;
                v |= u32::from(b & 0x7f) << shift;
                shift += 7;
                if b & 0x80 == 0 {
                    break;
                }
            }
            ((v >> 1) as i32) ^ -((v & 1) as i32)
        };
        let count = varint(at);
        let palette = (0..count).map(|_| varint(at)).collect();
        (palette, indices)
    }

    #[test]
    fn chunk_payload_has_the_expected_layout() {
        let data = flat_chunk_data();
        let mut at = 0;
        for index in MIN_SUBCHUNK..MIN_SUBCHUNK + SUBCHUNKS as i32 {
            assert_eq!(data[at], 9, "sub chunk version");
            assert_eq!(data[at + 1], 1, "layer count");
            assert_eq!(data[at + 2], index as i8 as u8, "sub chunk index");
            at += 3;
            let (palette, indices) = read_storage(&data, &mut at);
            for x in 0..16usize {
                for z in 0..16usize {
                    for y in 0..16usize {
                        let slot = indices[(x << 8) | (z << 4) | y] as usize;
                        assert_eq!(palette[slot], block_at(index * 16 + y as i32));
                    }
                }
            }
        }
        for _ in 0..24 {
            let (palette, indices) = read_storage(&data, &mut at);
            assert_eq!(palette, vec![PLAINS]);
            assert!(indices.iter().all(|&i| i == 0));
        }
        assert_eq!(data[at], 0, "border block count");
        assert_eq!(at + 1, data.len(), "nothing may follow the border blocks");
    }

    #[test]
    fn edited_chunk_keeps_its_changes() {
        let mut world = World::new();
        assert_eq!(world.block(3, 63, 4), GRASS_BLOCK);
        assert!(world.set_block(3, 63, 4, AIR));
        assert!(world.set_block(3, 100, 4, STONE));
        assert!(!world.set_block(3, 400, 4, STONE), "above the world");
        assert_eq!(world.block(3, 63, 4), AIR);
        assert_eq!(world.block(3, 100, 4), STONE);
        assert_eq!(world.block(19, 63, 4), GRASS_BLOCK, "the next chunk is untouched");

        let (data, count) = world.chunk_payload(0, 0);
        assert_eq!(count, 11, "sub chunks -4 ..= 6");
        let mut at = 0;
        for sub in 0..count as usize {
            assert_eq!(data[at], 9);
            let layers = data[at + 1];
            at += 3;
            if layers == 0 {
                continue;
            }
            let (palette, indices) = read_storage(&data, &mut at);
            let y_base = MIN_Y + sub as i32 * 16;
            for y in 0..16usize {
                let slot = indices[(3 << 8) | (4 << 4) | y] as usize;
                assert_eq!(palette[slot], world.block(3, y_base + y as i32, 4));
            }
        }
    }

    #[test]
    fn replace_block_only_works_once() {
        let mut world = World::new();
        assert!(world.replace_block(1, 63, 1, GRASS_BLOCK, AIR));
        assert!(!world.replace_block(1, 63, 1, GRASS_BLOCK, AIR), "already gone");
        assert!(world.replace_block(1, 63, 1, AIR, STONE));
        assert_eq!(world.block(1, 63, 1), STONE);
    }

    #[test]
    fn biome_file_round_trips() {
        let path = crate::items::data_file("biome_definitions.nbt");
        let Ok(bytes) = std::fs::read(path) else {
            return; // the file is optional for the test run
        };
        let map = nbtx::from_varint_bytes::<HashMap<String, nbtx::Value>>(&mut bytes.as_slice())
            .expect("parse");
        assert!(map.contains_key("plains"));
        let again = nbtx::to_varint_bytes(&map).expect("encode");
        assert_eq!(again.len(), bytes.len(), "re-encoded size");
    }
}
