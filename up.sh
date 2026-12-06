#!/usr/bin/env bash
set -e
cd /opt/luckyvn

OLD_HASH=""
if [ -f bot ]; then
  OLD_HASH=$(sha256sum bot | awk '{print $1}')
fi

echo "[1/4] Dang tai ban moi tu GitHub Release latest..."
curl -fLo bot.new "https://github.com/hunglanh1/luckyvnrust/releases/latest/download/luckyvn-alpha-bot"
chmod +x bot.new

NEW_HASH=$(sha256sum bot.new | awk '{print $1}')
if [ -n "$OLD_HASH" ] && [ "$OLD_HASH" = "$NEW_HASH" ]; then
  echo "[CANH BAO] File tai ve GIONG HET ban cu!"
  echo "=> Kiem tra GitHub tab Actions xem da tich xanh va buoc Publish Release da thanh cong chua."
  rm -f bot.new
  exit 1
fi

echo "[2/4] Dang dung loi bot cu (giu nguyen link Cloudflare cf)..."
pkill -x bot || true
sleep 1
pkill -9 -x bot || true
sleep 1

echo "[3/4] Thay loi moi va khoi chay..."
mv -f bot.new bot
SERVER_MODE=custom nohup ./bot > bot.log 2>&1 &
sleep 2

echo "[4/4] Kiem tra Web:"
curl -s 127.0.0.1:3000/healthz
echo ""
echo "CAP NHAT THANH CONG! Bam Ctrl+Shift+R tren trinh duyet de nap giao dien moi."
