#!/bin/sh
# Paraglide installer for Linux (x86_64):
#   curl -fsSL https://priyanshusaini105.github.io/paraglide/install.sh | sh
# Installs to ~/.local/share/paraglide (or $PARAGLIDE_DIR), puts `paraglide` in ~/.local/bin, adds
# an app-menu entry, and downloads the Whisper speech model (466 MB) unless it's already there.
# Running it again upgrades Paraglide and keeps your model and .env.
set -eu

REPO=priyanshusaini105/paraglide
DIR=${PARAGLIDE_DIR:-$HOME/.local/share/paraglide}
BIN=$HOME/.local/bin
APPS=$HOME/.local/share/applications
MODEL_URL=https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin

say() { printf '%s\n' "$*"; }
[ "$(uname -s)" = Linux ] || { say "This installer is for Linux. On Windows use install.ps1 (see the README)."; exit 1; }
[ "$(uname -m)" = x86_64 ] || { say "Paraglide builds are x86_64 only for now."; exit 1; }
command -v curl >/dev/null || { say "Please install curl first."; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
say "Downloading the latest Paraglide..."
curl -fsSL "https://github.com/$REPO/releases/latest/download/paraglide-linux-x86_64.tar.gz" -o "$tmp/p.tar.gz"
tar xzf "$tmp/p.tar.gz" -C "$tmp"

mkdir -p "$DIR/models" "$BIN" "$APPS"
# Everything but your own files: the model and .env stay.
cp "$tmp/paraglide-linux-x86_64/paraglide" "$tmp/paraglide-linux-x86_64/README.md" "$tmp/paraglide-linux-x86_64/.env.example" \
   "$tmp/paraglide-linux-x86_64/LICENSE-MIT" "$tmp/paraglide-linux-x86_64/LICENSE-APACHE" "$DIR/"
chmod +x "$DIR/paraglide"
curl -fsSL "https://raw.githubusercontent.com/$REPO/main/assets/icon-256.png" -o "$DIR/icon.png" || true

if [ ! -s "$DIR/models/ggml-small.bin" ]; then
  say "Downloading the speech model (466 MB, once)..."
  curl -fL --progress-bar "$MODEL_URL" -o "$DIR/models/ggml-small.bin.part"
  mv "$DIR/models/ggml-small.bin.part" "$DIR/models/ggml-small.bin"
fi

ln -sf "$DIR/paraglide" "$BIN/paraglide"
cat > "$APPS/paraglide.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Paraglide
Comment=Say it, your computer does it
Exec=$DIR/paraglide ui
Icon=$DIR/icon.png
Terminal=false
Categories=Utility;Accessibility;
DESKTOP

say ""
say "Paraglide is installed. Open it from your app menu, or run: paraglide"
say "It starts in dry run. The first time, paste your OpenRouter key in Settings (the gear)."
say "To check your setup: paraglide doctor"
case ":$PATH:" in *":$BIN:"*) ;; *) say "(Add $BIN to your PATH to run paraglide from a terminal.)" ;; esac
