#!/usr/bin/env bash
# RustMc installer (Termux and Linux):
#   curl -fsSL https://raw.githubusercontent.com/RustMc-Works/RustMc-BE/main/install.sh | bash
# Options:  ... | bash -s -- --build       compile right away
#           ... | bash -s -- --dir PATH    install folder (default ~/RustMc)
set -euo pipefail

REPO="${RUSTMC_REPO:-RustMc-Works/RustMc-BE}"
REF="${RUSTMC_REF:-main}"
DIR="${RUSTMC_DIR:-$HOME/RustMc}"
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
    B=$'\e[1m' R=$'\e[31m' G=$'\e[32m' Y=$'\e[33m' C=$'\e[36m' M=$'\e[35m' D=$'\e[2m' N=$'\e[0m'
else
    B='' R='' G='' Y='' C='' M='' D='' N=''
fi

WORK="$(mktemp -d)"
LOG="$WORK/install.log"
: >"$LOG"
STARTED=$SECONDS
STEP_STARTED=$SECONDS
trap 'rm -rf "$WORK"' EXIT

step() { STEP_STARTED=$SECONDS; printf '  %s-%s %s ... ' "$C" "$N" "$1"; }
ok() { printf '%sdone%s %s(%ss)%s\n' "$G" "$N" "$D" "$((SECONDS - STEP_STARTED))" "$N"; }
skip() { printf '%s%s%s\n' "$Y" "${1:-already there}" "$N"; }
warn() { printf '  %s!%s %s\n' "$Y" "$N" "$1"; }
die() {
    printf '%sfailed%s\n\n%s%s%s\n' "$R" "$N" "$R" "$1" "$N" >&2
    if [ -s "$LOG" ]; then
        printf '%s--- last lines of the log ---%s\n' "$D" "$N" >&2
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
    local free
    free="$(df -Pk "$HOME" 2>/dev/null | awk 'NR==2 {print $4}')"
    if [ -n "$free" ] && [ "$free" -lt 3000000 ]; then
        warn "less than 3 GB free: the first build may run out of space"
    fi
}

install_prerequisites() {
    step "Installing prerequisites"
    local missing=0
    have git || missing=1
    have cc || missing=1
    rust_ok || missing=1
    if [ "$missing" = 0 ]; then
        skip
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
        is_termux && die "Rust is still older than 1.85: run 'pkg upgrade' and try again"
        fetch https://sh.rustup.rs "$WORK/rustup.sh" || die "could not download rustup"
        run sh "$WORK/rustup.sh" -y --profile minimal || die "rustup failed"
        # shellcheck disable=SC1091
        . "$HOME/.cargo/env"
        rust_ok || die "Rust 1.85 or newer is needed"
    fi
    ok
}

download() {
    step "Downloading RustMc nightly"
    mkdir -p "$WORK/data"
    fetch "$TARBALL_URL" "$WORK/rustmc.tar.gz" &
    local project=$!
    # The game data downloads at the same time.
    local entry name pids=''
    for entry in $DATA_FILES; do
        name="${entry#*:}"
        if [ -f "$DIR/data/$name" ] && [ "$(sha "$DIR/data/$name")" = "${entry%%:*}" ]; then
            cp "$DIR/data/$name" "$WORK/data/$name"
        else
            fetch "$DATA_URL/$name" "$WORK/data/$name" &
            pids="$pids $!"
        fi
    done
    wait "$project" || die "could not download $TARBALL_URL (is the project pushed to the repository?)"
    local pid
    for pid in $pids; do
        wait "$pid" || die "could not download the game data"
    done
    ok
}

verify() {
    step "Verifying download"
    run gzip -t "$WORK/rustmc.tar.gz" || die "the project archive is damaged"
    mkdir -p "$WORK/project"
    run tar -xzf "$WORK/rustmc.tar.gz" -C "$WORK/project" --strip-components=1 || die "could not unpack"
    [ -f "$WORK/project/Cargo.toml" ] && [ -f "$WORK/project/src/main.rs" ] || die "the archive is not a RustMc project"
    local entry name
    for entry in $DATA_FILES; do
        name="${entry#*:}"
        [ "$(sha "$WORK/data/$name")" = "${entry%%:*}" ] || die "checksum mismatch: $name"
    done
    ok
}

install_files() {
    step "Installing files"
    mkdir -p "$DIR/data"
    if [ -d "$DIR/src" ]; then
        local backup
        backup="$DIR/backup/$(date +%Y%m%d-%H%M%S)"
        mkdir -p "$backup"
        cp -R "$DIR/src" "$DIR/Cargo.toml" "$backup/"
    fi
    # Only what is needed to run the server.
    rm -rf "$WORK/project/examples" "$WORK/project/update.sh" "$WORK/project/install.sh" "$WORK/project/README.md" "$WORK/project/.gitignore"
    cp -R "$WORK/project/." "$DIR/"
    cp "$WORK/data/"* "$DIR/data/"
    ok
}

prepare_libs() {
    step "Preparing rm-libs"
    if [ -f "$DIR/rm-libs/Cargo.toml" ]; then
        skip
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
        printf '[target.%s]\nrustflags = ["-C", "link-arg=-fuse-ld=lld"]\n' "'cfg(unix)'" >>"$DIR/.cargo/config.toml"
    fi
    ok
}

main() {
    local build=0
    while [ $# -gt 0 ]; do
        case "$1" in
            --build) build=1 ;;
            --dir) DIR="${2:?--dir needs a path}"; shift ;;
            *) printf 'unknown option: %s\n' "$1" >&2; exit 2 ;;
        esac
        shift
    done

    printf '%s%sPreparing RustMc%s\n' "$B" "$M" "$N"
    check_system
    install_prerequisites
    download
    verify
    install_files
    prepare_libs
    android_fix
    build_settings
    printf '%s%sDone%s %s(%ss)%s\n' "$B" "$G" "$N" "$D" "$((SECONDS - STARTED))" "$N"

    if [ "$build" = 1 ]; then
        printf '%sCompiling (the first build takes a while)%s\n' "$C" "$N"
        have termux-wake-lock && termux-wake-lock || true
        (cd "$DIR" && cargo build --release </dev/null)
    fi
    printf 'Start the server: %scd %s && cargo run --release%s\n' "$B" "$DIR" "$N"
}

main "$@"
