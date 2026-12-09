#!/usr/bin/env sh
# Kodagen installer for macOS and Linux.
# Installs Rust (rustup) if cargo is missing, then builds Kodagen and installs it to ~/.cargo/bin.
set -eu
cd "$(dirname "$0")"

say() { printf '\033[1;35m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31mGagal:\033[0m %s\n' "$*" >&2; exit 1; }
ORIG_PATH="$PATH"
as_root() { if [ "$(id -u)" -eq 0 ]; then "$@"; else sudo "$@"; fi; }

# 1. Rust / cargo
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
if ! command -v cargo >/dev/null 2>&1; then
    say "Rust (cargo) belum ada. Menginstall lewat rustup…"
    if command -v curl >/dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -sSf https://static.rust-lang.org/rustup/rustup-init.sh | sh -s -- -y --profile minimal
    elif command -v wget >/dev/null 2>&1; then
        wget -qO- https://static.rust-lang.org/rustup/rustup-init.sh | sh -s -- -y --profile minimal
    else
        die "butuh curl atau wget untuk mengunduh rustup."
    fi
    . "$HOME/.cargo/env"
fi
say "Memakai $(cargo --version)"

# 2. C linker + (Linux) libraries the window needs at runtime
case "$(uname -s)" in
Darwin)
    if ! xcode-select -p >/dev/null 2>&1; then
        say "Menginstall Xcode Command Line Tools (dibutuhkan untuk build)…"
        xcode-select --install || true
        die "selesaikan instalasi di jendela yang muncul, lalu jalankan ./install.sh lagi."
    fi
    ;;
Linux)
    need=""
    command -v cc >/dev/null 2>&1 || need="cc"
    if command -v ldconfig >/dev/null 2>&1; then
        ldconfig -p 2>/dev/null | grep -q 'libxkbcommon-x11.so.0' || need="$need xkb"
        ldconfig -p 2>/dev/null | grep -q 'libGL.so.1' || need="$need gl"
    fi
    if [ -n "$need" ]; then
        say "Menginstall paket sistem yang dibutuhkan (mungkin diminta password sudo)…"
        if command -v apt-get >/dev/null 2>&1; then
            as_root apt-get update -qq && as_root apt-get install -y build-essential libxkbcommon-x11-0 libgl1
        elif command -v dnf >/dev/null 2>&1; then
            as_root dnf install -y gcc libxkbcommon-x11 mesa-libGL
        elif command -v pacman >/dev/null 2>&1; then
            as_root pacman -S --needed --noconfirm base-devel libxkbcommon-x11 libglvnd
        elif command -v zypper >/dev/null 2>&1; then
            as_root zypper install -y gcc libxkbcommon-x11-0 Mesa-libGL1
        else
            say "Package manager tidak dikenali. Pastikan ada: compiler C (gcc/clang), libxkbcommon-x11, libGL."
        fi
    fi
    ;;
esac

# 3. Build + install
say "Build Kodagen (release). Pertama kali bisa beberapa menit…"
cargo install --path . --locked --force
bin="${CARGO_HOME:-$HOME/.cargo}/bin/kodagen"
[ -x "$bin" ] || die "binary tidak ditemukan di $bin"

# 4. Shortcut
case "$(uname -s)" in
Darwin)
    app="$HOME/Applications/Kodagen.app/Contents"
    mkdir -p "$app/MacOS"
    cp "$bin" "$app/MacOS/Kodagen"
    cat >"$app/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Kodagen</string>
  <key>CFBundleExecutable</key><string>Kodagen</string>
  <key>CFBundleIdentifier</key><string>app.kodagen</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
EOF
    say "Shortcut dibuat: ~/Applications/Kodagen.app"
    ;;
Linux)
    apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    mkdir -p "$apps"
    cat >"$apps/kodagen.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Kodagen
Comment=Coding agent dengan API key Anda sendiri
Exec=$bin
Icon=utilities-terminal
Terminal=false
Categories=Development;
EOF
    say "Shortcut dibuat di menu aplikasi (kodagen.desktop)"
    ;;
esac

say "Selesai! Jalankan dengan perintah: kodagen"
case ":$ORIG_PATH:" in
*":$(dirname "$bin"):"*) ;;
*) say "Catatan: buka terminal baru (atau jalankan '. \$HOME/.cargo/env') agar perintah kodagen dikenali." ;;
esac
