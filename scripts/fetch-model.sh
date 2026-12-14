#!/bin/sh
# Download the live-correction model into src-tauri/models/ (bundled into the
# app at build time — see tauri.conf.json bundle.resources). The file is
# git-ignored and ~378 MB; the app refuses to start live correction without it.
set -e

DIR="$(cd "$(dirname "$0")/.." && pwd)/src-tauri/models"
FILE="$DIR/Qwen3-0.6B-Q4_K_M.gguf"
URL="https://huggingface.co/unsloth/Qwen3-0.6B-GGUF/resolve/main/Qwen3-0.6B-Q4_K_M.gguf"

mkdir -p "$DIR"

if [ -f "$FILE" ] && [ "$(stat -f%z "$FILE")" -gt 300000000 ]; then
    echo "Model already present: $FILE"
    exit 0
fi

echo "Downloading Qwen3-0.6B-Q4_K_M (~378 MB) from Hugging Face…"
curl -L --fail --retry 3 --progress-bar -o "$FILE.part" "$URL"
mv "$FILE.part" "$FILE"
echo "Done: $FILE"