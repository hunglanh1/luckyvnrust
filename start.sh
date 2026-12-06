#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

# Nap file .env neu co
if [ -f ".env" ]; then
  set -a
  # shellcheck disable=SC1091
  source ".env"
  set +a
fi

BIN="./luckyvn-alpha-bot"

# Neu chua co binary va co khai bao GITHUB_REPO (vd: user/repo), tu dong tai ban Linux tu GitHub Release latest
if [ ! -f "$BIN" ] && [ -n "${GITHUB_REPO:-}" ]; then
  echo "[LuckyVN] Dang tai binary Linux moi nhat tu GitHub Release (${GITHUB_REPO})..."
  URL="https://github.com/${GITHUB_REPO}/releases/latest/download/luckyvn-alpha-bot"
  if [ -n "${GITHUB_TOKEN:-}" ]; then
    curl -fL -H "Authorization: Bearer ${GITHUB_TOKEN}" "$URL" -o "$BIN"
  else
    curl -fL "$URL" -o "$BIN"
  fi
fi

if [ ! -f "$BIN" ]; then
  echo "[Loi] Khong tim thay file ./luckyvn-alpha-bot!"
  echo "Hay tai file luckyvn-alpha-bot tu GitHub Actions (Artifacts) hoac Releases roi upload vao thu muc nay."
  echo "Luu y: Khong nen cargo build truc tiep tren goi RAM <= 2GB vi se bi OOM."
  exit 1
fi

chmod +x "$BIN"
exec "$BIN"
