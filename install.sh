#!/usr/bin/env bash
# RustMc installer (Termux and Linux):
#   curl -fsSL https://raw.githubusercontent.com/RustMc-Works/RustMc-BE/main/install.sh | bash
# It downloads the ready-made nightly build; where there is none, it compiles one.
# Options:  ... | bash -s -- --build       compile on this device even if a build exists
#           ... | bash -s -- --dir PATH    install folder (default ~/RustMc)
# Update an install later with:  cd ~/RustMc && ./update.sh
# A folder that has the sources (src/) gets the new sources as well.
set -euo pipefail

REPO="${RUSTMC_REPO:-RustMc-Works/RustMc-BE}"
REF="${RUSTMC_REF:-main}"
DIR="${RUSTMC_DIR:-$HOME/RustMc}"
RELEASE_URL="${RUSTMC_RELEASE_URL:-https://github.com/$REPO/releases/download/nightly}"
TARBALL_URL="${RUSTMC_TARBALL_URL:-https://codeload.github.com/$REPO/tar.gz/refs/heads/$REF}"
DATA_URL="${RUSTMC_DATA_URL:-https://raw.githubusercontent.com/pmmp/BedrockData/bedrock-1.21.50}"
# The libraries in rm-libs/ come from bedrock-rs (Apache-2.0), pinned to one commit.
LIBS_URL="${RUSTMC_LIBS_URL:-https://github.com/bedrock-crustaceans/bedrock-rs}"
LIBS_COMMIT="${RUSTMC_LIBS_COMMIT:-1b472399e270e746d6c6be79b22f3dd2109640d7}"
FACET_VERSION="0.50.0-rc.7"
FACET_SHA="7d33c21739c2d68ab096cdc48baf1bcebfbcc82496b96fddcb93aa96cd29775b"
DATA_FILES="f6aeb01ca776cd142d3b457962b0b5aec951f6c5e48aca9ff0fa6445982015b3:canonical_block_states.nbt
06acd8b491ea639d61fef172f1ec6bd0d27d805cd3d669cad8afe9c75faf4d48:biome_definitions.nbt
13e630ce5185d8a35bcd293e9a1c6248e37142460951987073e479702e87c9bc:block_id_to_item_id_map.json
51602a27608ba2371f81edb3ad7afbe620ee0431ff5dfc2ab5fbbd35f3545ac2:block_properties_table.json
40d79a9c697f1c73f2e0ee8832b8e854b8fd9a44deff9a8d57d8ff8b6524e36f:creativeitems.json
ff2dd738fe6017eb93d52cea0b18653a4c54b453d3d5cafc516cbbb2c37eab89:required_item_list.json"
if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    TTY=1
    B=$'\e[1m' R=$'\e[31m' G=$'\e[32m' Y=$'\e[33m' C=$'\e[36m' M=$'\e[35m' N=$'\e[0m'
else
    TTY=0
    B='' R='' G='' Y='' C='' M='' N=''
fi

WORK="$(mktemp -d)"
LOG="$WORK/install.log"
: >"$LOG"
trap 'rm -rf "$WORK"' EXIT

step() { printf '  %s-%s %s ... ' "$C" "$N" "$1"; }
ok() { printf '%sdone%s\n' "$G" "$N"; }
note() { printf '%s%s%s\n' "$Y" "$1" "$N"; }
die() {
    printf '%sfailed%s\n\n%s%s%s\n' "$R" "$N" "$R" "$1" "$N" >&2
    if [ -s "$LOG" ]; then
        tail -n 15 "$LOG" >&2
    fi
    exit 1
}
# Never let a command read stdin: with `curl | bash`, stdin is this script.
run() { "$@" </dev/null >>"$LOG" 2>&1; }
fetch() { run curl -fsSL --retry 3 --retry-delay 1 --connect-timeout 20 -o "$2" "$1"; }
have() { command -v "$1" >/dev/null 2>&1; }
sha() { if have sha256sum; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
is_termux() { case "${PREFIX:-}" in *com.termux*) return 0 ;; *) return 1 ;; esac; }
is_android() { [ "${RUSTMC_FORCE_ANDROID_FIX:-0}" = 1 ] || [ "$(uname -o 2>/dev/null)" = Android ]; }

# The name of the ready-made build for this device; empty when there is none.
target_name() {
    local arch
    case "$(uname -m)" in
        aarch64 | arm64) arch=aarch64 ;;
        x86_64 | amd64) arch=x86_64 ;;
        *) return 0 ;;
    esac
    [ "$(uname -s)" = Linux ] || return 0
    if [ "$(uname -o 2>/dev/null)" = Android ]; then
        printf 'android-%s' "$arch"
    else
        printf 'linux-%s' "$arch"
    fi
}

rust_ok() {
    have cargo && have rustc || return 1
    local v major minor
    v="$(rustc --version </dev/null | awk '{print $2}')"
    major="${v%%.*}"
    minor="${v#*.}"
    minor="${minor%%.*}"
    [ "$major" -gt 1 ] || [ "$minor" -ge 85 ]
}

check_system() {
    step "Checking system"
    have curl || die "curl is missing"
    have tar || die "tar is missing"
    have gzip || die "gzip is missing"
    ok
}

# --------------------------------------------------------------- ready-made build

install_prebuilt() {
    local target file
    target="$(target_name)"
    [ -n "$target" ] || return 1
    file="rustmc-nightly-$target.tar.gz"
    step "Downloading RustMc nightly"
    if ! fetch "$RELEASE_URL/$file" "$WORK/$file" || ! fetch "$RELEASE_URL/$file.sha256" "$WORK/$file.sha256"; then
        note "no ready-made build yet, compiling instead"
        return 1
    fi
    ok
    step "Verifying download"
    [ "$(sha "$WORK/$file")" = "$(cut -d' ' -f1 "$WORK/$file.sha256")" ] || die "checksum mismatch: $file"
    ok
    step "Installing files"
    mkdir -p "$WORK/bin"
    run tar -xzf "$WORK/$file" -C "$WORK/bin" || die "could not unpack"
    chmod +x "$WORK/bin/rustmc" "$WORK/bin/start.sh"
    if ! run "$WORK/bin/rustmc" --version; then
        note "it does not run on this device, compiling instead"
        return 1
    fi
    mkdir -p "$DIR"
    rm -f "$DIR/rustmc" # works even while the old server is running
    cp -R "$WORK/bin/." "$DIR/"
    ok
}

# ------------------------------------------------------------- build from source

install_prerequisites() {
    step "Installing prerequisites"
    if have git && have cc && rust_ok; then
        note "already there"
        return
    fi
    local sudo=''
    if [ "$(id -u)" != 0 ] && have sudo; then sudo=sudo; fi
    if is_termux; then
        run pkg install -y rust git clang binutils lld || { run pkg update -y && run pkg install -y rust git clang binutils lld; } || die "pkg could not install the packages"
    elif have apt-get; then
        run $sudo apt-get update && run $sudo apt-get install -y git curl build-essential || die "apt-get failed"
    elif have dnf; then
        run $sudo dnf install -y git curl gcc make || die "dnf failed"
    elif have pacman; then
        run $sudo pacman -Sy --noconfirm --needed git curl base-devel || die "pacman failed"
    elif have brew; then
        have git || run brew install git || die "brew failed"
    else
        die "install git, a C compiler and Rust 1.85 or newer, then run this again"
    fi
    if ! rust_ok; then
        is_termux && die "Rust is older than 1.85: run 'pkg upgrade' and try again"
        fetch https://sh.rustup.rs "$WORK/rustup.sh" || die "could not download rustup"
        run sh "$WORK/rustup.sh" -y --profile minimal || die "rustup failed"
        # shellcheck disable=SC1091
        . "$HOME/.cargo/env"
        rust_ok || die "Rust 1.85 or newer is needed"
    fi
    ok
}

download_source() {
    step "Downloading source"
    fetch "$TARBALL_URL" "$WORK/source.tar.gz" || die "could not download $TARBALL_URL"
    mkdir -p "$WORK/project"
    run tar -xzf "$WORK/source.tar.gz" -C "$WORK/project" --strip-components=1 || die "the archive is damaged"
    [ -f "$WORK/project/Cargo.toml" ] && [ -f "$WORK/project/src/main.rs" ] || die "the archive is not a RustMc project"
    mkdir -p "$DIR"
    if [ -d "$DIR/src" ]; then
        local backup
        backup="$DIR/backup/$(date +%Y%m%d-%H%M%S)"
        mkdir -p "$backup"
        cp -R "$DIR/src" "$DIR/Cargo.toml" "$backup/"
    fi
    # Only what is needed to build the server.
    cp -R "$WORK/project/src" "$WORK/project/Cargo.toml" "$WORK/project/Cargo.lock" "$DIR/"
    ok
}

# bedrock-rs writes one tint colour per skin piece; the client expects a list.
patch_libs() {
    local file="$DIR/rm-libs/crates/network/versions/v662/src/types/serialized_skin.rs"
    if [ -f "$file" ] && grep -q '^    pub piece_tint_color: String,$' "$file"; then
        awk '/^    pub piece_tint_color: String,$/ {
                print "    #[vec_repr(u32)]"
                print "    #[vec_endianness(le)]"
                print "    pub piece_tint_colors: Vec<String>,"
                next
            } { print }' "$file" >"$file.new"
        mv "$file.new" "$file"
    fi
    [ -f "$file" ] && grep -q 'pub piece_tint_colors: Vec<String>,' "$file" || die "the skin fix did not apply"
}

prepare_libs() {
    step "Preparing rm-libs"
    if [ -f "$DIR/rm-libs/Cargo.toml" ]; then
        patch_libs
        note "already there"
        return
    fi
    # Download only the library folders the server compiles (about 20 of 120 MB).
    local tmp="$WORK/libs"
    run git init -q "$tmp" &&
        run git -C "$tmp" remote add origin "$LIBS_URL" &&
        run git -C "$tmp" config core.sparseCheckout true || die "git failed"
    printf '%s\n' /Cargo.toml /LICENSE /NOTICE /bedrock/ /crates/network/ /crates/auth/ /crates/shared/ Cargo.toml lib.rs >"$tmp/.git/info/sparse-checkout"
    run git -C "$tmp" fetch -q --depth 1 --filter=blob:none origin "$LIBS_COMMIT" &&
        run git -C "$tmp" checkout -q FETCH_HEAD || die "could not download the libraries"
    rm -rf "$tmp/.git"
    mv "$tmp" "$DIR/rm-libs"
    patch_libs
    ok
}

# Android tags pointers in the top byte; facet-core used the top bit for itself and the
# server aborted while writing StartGame. Move its flag to another bit.
android_fix() {
    is_android || return 0
    step "Applying the Android fix"
    local target="$DIR/patches/facet-core"
    if [ ! -f "$target/Cargo.toml" ]; then
        fetch "https://static.crates.io/crates/facet-core/facet-core-$FACET_VERSION.crate" "$WORK/facet.crate" || die "could not download facet-core"
        [ "$(sha "$WORK/facet.crate")" = "$FACET_SHA" ] || die "checksum mismatch: facet-core"
        run tar -xzf "$WORK/facet.crate" -C "$WORK" || die "could not unpack facet-core"
        mkdir -p "$DIR/patches"
        rm -rf "$target"
        mv "$WORK/facet-core-$FACET_VERSION" "$target"
        local file="$target/src/types/ptr/tagged.rs"
        awk '/^const WIDE_TAG: usize = 1_usize << \(usize::BITS - 1\);$/ {
                print "#[cfg(all(target_os = \"android\", target_pointer_width = \"64\"))]"
                print "const WIDE_TAG: usize = 1_usize << 55;"
                print "#[cfg(not(all(target_os = \"android\", target_pointer_width = \"64\")))]"
            } { print }' "$file" >"$file.new"
        mv "$file.new" "$file"
        grep -q '1_usize << 55' "$file" || die "the Android fix did not apply"
    fi
    ok
}

build_settings() {
    step "Tuning the build"
    mkdir -p "$DIR/.cargo"
    : >"$DIR/.cargo/config.toml"
    if is_android; then
        printf '[patch.crates-io]\nfacet-core = { path = "patches/facet-core" }\n\n' >>"$DIR/.cargo/config.toml"
    fi
    # lld links much faster than the default linker, when the compiler accepts it.
    if have ld.lld && printf 'int main(void){return 0;}\n' | cc -x c - -fuse-ld=lld -o "$WORK/lld-test" >>"$LOG" 2>&1; then
        printf "[target.'cfg(unix)']\nrustflags = [\"-C\", \"link-arg=-fuse-ld=lld\"]\n" >>"$DIR/.cargo/config.toml"
    fi
    ok
}

download_crates() {
    step "Downloading dependencies"
    local host
    host="$(rustc -vV </dev/null | sed -n 's/^host: //p')"
    (cd "$DIR" && run cargo fetch --target "$host") || die "cargo fetch failed"
    ok
}

# progress DONE TOTAL: a bar on one line (every ten percent when there is no terminal).
LAST_TENTH=-1
progress() {
    local percent=0 width=24 filled bar='' i
    [ "$2" -gt 0 ] && percent=$(($1 * 100 / $2))
    [ "$percent" -gt 99 ] && [ "$3" != end ] && percent=99
    [ "$3" = end ] && percent=100
    filled=$((percent * width / 100))
    for ((i = 0; i < width; i++)); do
        if [ "$i" -lt "$filled" ]; then bar+='#'; else bar+='.'; fi
    done
    if [ "$TTY" = 1 ]; then
        printf '\r\033[K  %s-%s Compiling RustMc %s[%s]%s %3d%%' "$C" "$N" "$G" "$bar" "$N" "$percent"
    elif [ $((percent / 10)) != "$LAST_TENTH" ]; then
        LAST_TENTH=$((percent / 10))
        printf '  - Compiling RustMc [%s] %3d%%\n' "$bar" "$percent"
    fi
}

compile() {
    local total built pid jobs=()
    total="$( (cd "$DIR" && cargo tree -e normal,build --prefix none </dev/null 2>/dev/null) | sed 's/ (\*)$//' | sort -u | grep -c . || true)"
    # A phone runs out of memory with one compiler per core.
    if is_termux; then jobs=(-j "${RUSTMC_JOBS:-2}"); fi
    have termux-wake-lock && termux-wake-lock || true
    (cd "$DIR" && CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_RELEASE_INCREMENTAL=true \
        exec cargo build --release --color never ${jobs[@]+"${jobs[@]}"}) </dev/null >"$WORK/build.log" 2>&1 &
    pid=$!
    trap 'kill "$pid" 2>/dev/null; exit 130' INT TERM
    while kill -0 "$pid" 2>/dev/null; do
        built="$(grep -c '^ *Compiling ' "$WORK/build.log" || true)"
        progress "$built" "$total" run
        sleep 1
    done
    if ! wait "$pid"; then
        printf '\n'
        cp "$WORK/build.log" "$DIR/build.log"
        grep -E -A5 '^(error|warning: build failed)' "$WORK/build.log" | head -n 25 >&2 || tail -n 20 "$WORK/build.log" >&2
        printf '%sThe build failed. The whole log is in %s/build.log%s\n' "$R" "$DIR" "$N" >&2
        exit 1
    fi
    trap - INT TERM
    progress "$total" "$total" end
    printf '  %sdone%s\n' "$G" "$N"
    step "Installing files"
    rm -f "$DIR/rustmc"
    cp "${CARGO_TARGET_DIR:-$DIR/target}/release/rustmc" "$DIR/rustmc"
    printf '#!/bin/sh\ncd "$(dirname "$0")" && exec ./rustmc "$@"\n' >"$DIR/start.sh"
    chmod +x "$DIR/rustmc" "$DIR/start.sh"
    ok
}

# ------------------------------------------------------------------- game data

download_data() {
    step "Downloading game data"
    mkdir -p "$DIR/data"
    local entry name pids='' pid
    for entry in $DATA_FILES; do
        name="${entry#*:}"
        if [ -f "$DIR/data/$name" ] && [ "$(sha "$DIR/data/$name")" = "${entry%%:*}" ]; then
            continue
        fi
        # All files at the same time.
        fetch "$DATA_URL/$name" "$WORK/$name" &
        pids="$pids $!"
    done
    for pid in $pids; do
        wait "$pid" || die "could not download the game data"
    done
    for entry in $DATA_FILES; do
        name="${entry#*:}"
        [ -f "$WORK/$name" ] || continue
        [ "$(sha "$WORK/$name")" = "${entry%%:*}" ] || die "checksum mismatch: $name"
        mv "$WORK/$name" "$DIR/data/$name"
    done
    ok
}

# Leaves a one-word way to update this folder.
write_updater() {
    {
        printf '#!/usr/bin/env bash\n# Updates this folder to the newest RustMc.  --build compiles on this device.\n'
        printf 'here="$(cd "$(dirname "$0")" && pwd)"\n'
        printf 'script="$(curl -fsSL https://raw.githubusercontent.com/%s/%s/install.sh)" || exit 1\n' "$REPO" "$REF"
        printf 'exec bash -c "$script" install.sh --dir "$here" "$@"\n'
    } >"$DIR/update.sh.new"
    # Replaced in one step, because update.sh may be the script that is running.
    chmod +x "$DIR/update.sh.new"
    mv "$DIR/update.sh.new" "$DIR/update.sh"
}

main() {
    local from_source="${RUSTMC_FROM_SOURCE:-0}" prepare_only="${RUSTMC_PREPARE_ONLY:-0}" ready=0
    while [ $# -gt 0 ]; do
        case "$1" in
            --build) from_source=1 ;;
            --dir) DIR="${2:?--dir needs a path}"; shift ;;
            *) printf 'unknown option: %s\n' "$1" >&2; exit 2 ;;
        esac
        shift
    done

    printf '%s%sPreparing RustMc%s\n' "$B" "$M" "$N"
    check_system
    local has_source=0
    [ -f "$DIR/src/main.rs" ] && has_source=1
    if [ "$from_source" != 1 ] && [ "$prepare_only" != 1 ] && install_prebuilt; then
        ready=1
        # A source folder gets the new sources too, ready for `cargo build`.
        if [ "$has_source" = 1 ]; then
            download_source
            if have git; then
                prepare_libs
                android_fix
                build_settings
            fi
        fi
    fi
    if [ "$ready" != 1 ]; then
        install_prerequisites
        download_source
        prepare_libs
        android_fix
        build_settings
    fi
    download_data
    if [ "$ready" != 1 ] && [ "$prepare_only" != 1 ]; then
        download_crates
        compile
    fi
    [ "$prepare_only" = 1 ] || write_updater
    printf '%s%sDone%s\n' "$B" "$G" "$N"
    [ "$prepare_only" = 1 ] || printf 'Start the server: %scd %s && ./start.sh%s\nUpdate later with: %s./update.sh%s\n' "$B" "$DIR" "$N" "$B" "$N"
}

main "$@"
