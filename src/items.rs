//! The item registry, the creative inventory and the block data (hardness), read once at
//! startup from the BedrockData files (`data/` folder, see `install.sh`).
//!
//! * `canonical_block_states.nbt`  every block state (read by `blocks.rs`)
//! * `required_item_list.json`     item name -> runtime ID, sent to the client in StartGame
//! * `creativeitems.json`          the creative menu
//! * `block_id_to_item_id_map.json` which items place a block
//! * `block_properties_table.json` hardness of every block
//!
//! Without the files the server still runs, with an empty item list (as before).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bedrock::protocol::v662::packets::{CreativeContentPacket, ItemComponentPacket, ItemsEntry, WriteEntry};
use bedrock::protocol::v662::types::{ItemData, NetworkItemInstanceDescriptor, NetworkItemStackDescriptor};
use serde_json::Value;
use tracing::{info, warn};

use crate::Protocol;

/// The items every new player starts with (hotbar slot 0, 1, ...): enough to test placing
/// a block, placing another one, and holding an item that is no block.
pub const STARTER_ITEMS: [(&str, u16); 8] = [
    ("minecraft:stone_pickaxe", 1),
    ("minecraft:stone", 64),
    ("minecraft:oak_planks", 64),
    ("minecraft:oak_log", 64),
    ("minecraft:tnt", 64),
    ("minecraft:flint_and_steel", 1),
    ("minecraft:totem_of_undying", 1),
    ("minecraft:totem_of_undying", 1),
];

#[derive(Default)]
pub struct Items {
    list: Vec<ItemData>,
    ids: HashMap<String, i32>,
    names: HashMap<i32, String>,
    /// Item name -> hash of the block the item places.
    item_blocks: HashMap<String, i32>,
    creative: Vec<WriteEntry<Protocol>>,
}

static ITEMS: OnceLock<Items> = OnceLock::new();

/// The registry; empty until `init` ran.
pub fn get() -> &'static Items {
    ITEMS.get_or_init(Items::default)
}

pub fn init() {
    let items = Items::load();
    let _ = ITEMS.set(items);
}

/// Where a data file lives: `RUSTMC_DATA`, then `data/` in the project, then the project
/// folder itself, then the current folder.
pub fn data_file(name: &str) -> PathBuf {
    let mut candidates = Vec::new();
    if let Ok(dir) = std::env::var("RUSTMC_DATA") {
        candidates.push(PathBuf::from(dir).join(name));
    }
    // Next to the program: that is where a ready-made build keeps its data.
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("data").join(name));
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest.join("data").join(name));
    candidates.push(manifest.join(name));
    candidates.push(PathBuf::from("data").join(name));
    candidates.push(PathBuf::from(name));
    candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .unwrap_or_else(|| PathBuf::from("data").join(name))
}

fn fnv1a32(bytes: &[u8]) -> i32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash as i32
}

/// The network ID of a block: the FNV-1a hash of its state NBT (name, then states, in
/// little-endian NBT). `states` is the base64 NBT of the states compound as it appears in
/// the creative item list; `None` means a block without states.
pub fn block_hash(name: &str, states: Option<&str>) -> Option<i32> {
    let payload: Vec<u8> = match states {
        // The compound starts with `0a 00 00` (tag, empty name); the hash covers what follows.
        Some(text) => {
            let bytes = STANDARD.decode(text.trim()).ok()?;
            if bytes.len() < 4 || bytes[..3] != [0x0a, 0, 0] {
                return None;
            }
            bytes[3..].to_vec()
        }
        None => vec![0],
    };
    let mut nbt = vec![0x0a, 0, 0];
    nbt.extend_from_slice(&[0x08, 4, 0]);
    nbt.extend_from_slice(b"name");
    nbt.extend_from_slice(&(name.len() as u16).to_le_bytes());
    nbt.extend_from_slice(name.as_bytes());
    nbt.extend_from_slice(&[0x0a, 6, 0]);
    nbt.extend_from_slice(b"states");
    nbt.extend_from_slice(&payload);
    nbt.push(0);
    Some(fnv1a32(&nbt))
}

/// The extra data of an item stack: optional NBT, then the (empty) can-place-on and
/// can-destroy lists.
fn user_data(nbt: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::new();
    match nbt {
        Some(nbt) => {
            out.extend_from_slice(&[0xff, 0xff, 1]);
            out.extend_from_slice(nbt);
        }
        None => out.extend_from_slice(&[0, 0]),
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

fn read_json(name: &str) -> Option<Value> {
    let path = data_file(name);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            warn!("could not read {}: {error}", path.display());
            return None;
        }
    };
    match serde_json::from_str(&text) {
        Ok(value) => Some(value),
        Err(error) => {
            warn!("could not parse {}: {error}", path.display());
            None
        }
    }
}

impl Items {
    fn load() -> Self {
        let mut items = Items::default();
        let Some(Value::Object(required)) = read_json("required_item_list.json") else {
            warn!("no item list: the client will have no items (run install.sh to download the data files)");
            return items;
        };
        for (name, entry) in &required {
            let id = entry["runtime_id"].as_i64().unwrap_or(0) as i16;
            let component_based = entry["component_based"].as_bool().unwrap_or(false);
            items.list.push(ItemData {
                name: name.clone(),
                id,
                is_component_based: component_based,
            });
            items.ids.insert(name.clone(), i32::from(id));
            items.names.insert(i32::from(id), name.clone());
        }

        // Which item places which block, and how hard each block is.
        let block_to_item: HashMap<String, String> = match read_json("block_id_to_item_id_map.json") {
            Some(Value::Object(map)) => map
                .into_iter()
                .filter_map(|(block, item)| item.as_str().map(|item| (block, item.to_string())))
                .collect(),
            _ => HashMap::new(),
        };
        // Several blocks can belong to one item (tnt and underwater_tnt, furnace and
        // lit_furnace): the block with the item's own name wins.
        let mut pairs: Vec<(&String, &String)> = block_to_item.iter().collect();
        pairs.sort_by_key(|(block, item)| (block != item, block.starts_with("minecraft:lit_"), block.len()));
        let mut item_to_block: HashMap<&str, &str> = HashMap::new();
        for (block, item) in pairs {
            item_to_block.entry(item.as_str()).or_insert(block.as_str());
        }

        if let Some(Value::Array(entries)) = read_json("creativeitems.json") {
            for entry in &entries {
                let Some(name) = entry["name"].as_str() else { continue };
                let Some(&id) = items.ids.get(name) else { continue };
                let meta = entry["meta"].as_u64().unwrap_or(0) as u32;
                let states = entry["block_states"].as_str();
                let nbt = entry["nbt"].as_str().and_then(|text| STANDARD.decode(text.trim()).ok());

                let mut block = 0;
                if let Some(&block_name) = item_to_block.get(name) {
                    if let Some(hash) = block_hash(block_name, states) {
                        block = hash;
                        // The first creative entry of an item is its default block.
                        items.item_blocks.entry(name.to_string()).or_insert(hash);
                    }
                }
                items.creative.push(WriteEntry {
                    creative_net_id: items.creative.len() as u32 + 1,
                    item_instance: NetworkItemInstanceDescriptor {
                        id,
                        stack_size: Some(1),
                        aux_value: Some(meta),
                        block_runtime_id: Some(block),
                        user_data_buffer: Some(user_data(nbt.as_deref())),
                    },
                });
            }
        }
        info!(
            "item registry: {} items, {} creative entries",
            items.list.len(),
            items.creative.len()
        );
        items
    }

    pub fn is_loaded(&self) -> bool {
        !self.list.is_empty()
    }

    /// The table for StartGame.
    pub fn item_list(&self) -> Vec<ItemData> {
        self.list.clone()
    }

    pub fn creative_packet(&self) -> Protocol {
        Protocol::CreativeContentPacket(Box::new(CreativeContentPacket {
            write_entries: self.creative.clone(),
        }))
    }

    /// One stack as the client wants it in an inventory packet.
    pub fn stack(&self, name: &str, count: u16) -> Option<NetworkItemStackDescriptor> {
        let id = *self.ids.get(name)?;
        Some(NetworkItemStackDescriptor {
            id,
            stack_size: Some(count),
            aux_value: Some(0),
            net_id_variant: Some(None),
            block_runtime_id: Some(self.item_blocks.get(name).copied().unwrap_or(0)),
            user_data_buffer: Some(user_data(None)),
        })
    }

    /// The official server marks some vanilla items as "component based" and lists them
    /// in this packet with empty data; without the entry a client may not draw them.
    pub fn component_packet(&self) -> Protocol {
        Protocol::ItemComponentPacket(Box::new(ItemComponentPacket {
            items: self
                .list
                .iter()
                .filter(|item| item.is_component_based)
                .map(|item| ItemsEntry {
                    component_item_name: item.name.clone(),
                    component_data: HashMap::new(),
                })
                .collect(),
        }))
    }

    /// The full name of an item ID.
    pub fn name_of(&self, id: i32) -> Option<&str> {
        self.names.get(&id).map(String::as_str)
    }

    /// The default block an item places, if it is a block item.
    pub fn block_of(&self, name: &str) -> Option<i32> {
        self.item_blocks.get(name).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_hashes_match_the_official_ids() {
        assert_eq!(block_hash("minecraft:stone", None), Some(-2_144_268_767));
        assert_eq!(block_hash("minecraft:dirt", None), Some(-2_108_756_090));
        assert_eq!(block_hash("minecraft:grass_block", None), Some(-567_203_660));
        assert_eq!(block_hash("minecraft:air", None), Some(-604_749_536));
        // bedrock with infiniburn_bit = false
        assert_eq!(
            block_hash("minecraft:bedrock", Some("CgAAAQ4AaW5maW5pYnVybl9iaXQAAA==")),
            Some(-173_245_189)
        );
    }

    #[test]
    fn empty_item_data_is_ten_bytes() {
        assert_eq!(user_data(None), vec![0; 10]);
        let with_nbt = user_data(Some(&[1, 2, 3]));
        assert_eq!(&with_nbt[..6], &[0xff, 0xff, 1, 1, 2, 3]);
        assert_eq!(with_nbt.len(), 3 + 3 + 8);
    }

    #[test]
    fn the_real_data_files_load() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        if !manifest.join("data/required_item_list.json").exists() {
            return; // the data files are optional for the test run
        }
        let items = Items::load();
        assert!(items.is_loaded());
        for (name, count) in STARTER_ITEMS {
            assert!(items.stack(name, count).is_some(), "{name} must exist");
        }
        assert_eq!(items.block_of("minecraft:tnt"), Some(crate::blocks::get().default_of("tnt").unwrap()));
        assert!(items.creative.len() > 1000);
    }
}
