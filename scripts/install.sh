#!/usr/bin/env bash
# Install the static porch-chat to ~/.local/bin, keeping the previous binary
# as porch-chat.bak. Idempotent: installing the same build twice changes
# nothing (the .bak is not overwritten with an identical copy).
#
#   nix run .#install                  # build static + install
#   nix run .#install -- --rollback    # swap porch-chat <-> porch-chat.bak
#   scripts/install.sh --from PATH     # install a given binary
#   scripts/install.sh --rollback      # same rollback without nix
#
# Override the destination with PORCH_CHAT_BIN_DIR (default ~/.local/bin).
set -euo pipefail

dir="${PORCH_CHAT_BIN_DIR:-$HOME/.local/bin}"
dest="$dir/porch-chat"
bak="$dir/porch-chat.bak"
from=""
mode="install"

while [ $# -gt 0 ]; do
  case "$1" in
    --from) from="${2:?--from needs a path}"; shift 2 ;;
    --rollback) mode="rollback"; shift ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "install: unknown argument: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$dir"

if [ "$mode" = "rollback" ]; then
  if [ ! -f "$bak" ]; then
    echo "rollback: no $bak to roll back to" >&2
    exit 1
  fi
  # Swap, so a rollback can itself be undone with another --rollback.
  tmp="$dir/.porch-chat.swap.$$"
  cp -p "$bak" "$tmp"
  if [ -f "$dest" ]; then cp -p "$dest" "$bak"; fi
  mv -f "$tmp" "$dest"
  chmod 0755 "$dest"
  echo "rolled back: $dest <- previous build (the replaced one is now $bak)"
  exit 0
fi

if [ -z "$from" ]; then
  # Build the static musl binary from this checkout.
  repo="$(cd "$(dirname "$0")/.." && pwd)"
  out="$(nix --extra-experimental-features 'nix-command flakes' build "$repo#porch-chat-static" --no-link --print-out-paths)"
  from="$out/bin/porch-chat"
fi
[ -x "$from" ] || { echo "install: $from is not an executable" >&2; exit 1; }

if [ -f "$dest" ] && cmp -s "$from" "$dest"; then
  echo "up to date: $dest (unchanged; $( [ -f "$bak" ] && echo "rollback copy kept" || echo "no rollback copy" ))"
  exit 0
fi

if [ -f "$dest" ]; then
  cp -p "$dest" "$bak"
  echo "previous build kept as $bak"
fi
tmp="$dir/.porch-chat.new.$$"
cp "$from" "$tmp"
chmod 0755 "$tmp"
mv -f "$tmp" "$dest"   # atomic replace on the same filesystem
echo "installed: $dest"
case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "note: $dir is not on PATH in this shell" ;;
esac
