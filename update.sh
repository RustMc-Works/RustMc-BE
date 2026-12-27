#!/usr/bin/env bash
# Puts this version into an existing ~/rustmc (the setup with ~/bedrock-rs) and starts it.
set -euo pipefail
SRC="$(cd "$(dirname "$0")" && pwd)"
DIR="${1:-$HOME/rustmc}"
URL="https://raw.githubusercontent.com/pmmp/BedrockData/bedrock-1.21.50"
G=$'\e[32m' R=$'\e[31m' N=$'\e[0m'
cd "$DIR"

backup="backup/$(date +%Y%m%d-%H%M%S)"
mkdir -p "$backup" examples data
cp -R src Cargo.toml "$backup/"
cp "$SRC"/src/*.rs src/
cp "$SRC"/examples/bot.rs examples/
grep -q '^serde_json' Cargo.toml || sed -i '/^\[dependencies\]/a serde_json = "1"' Cargo.toml
echo "${G}code updated${N} (old one in $DIR/$backup)"

files="canonical_block_states.nbt biome_definitions.nbt block_id_to_item_id_map.json block_properties_table.json creativeitems.json required_item_list.json"
for f in $files; do
    [ -s "data/$f" ] || { curl -fsSL --retry 3 -o "data/$f.part" "$URL/$f" && mv "data/$f.part" "data/$f"; } &
done
wait
for f in $files; do
    [ -s "data/$f" ] || { echo "${R}could not download $f${N}"; exit 1; }
done
echo "${G}game data ready${N}"

# A release build is much faster to play on; the first one takes a while.
RUSTMC_LOG="${RUSTMC_LOG:-info}" cargo run --release
