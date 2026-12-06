#!/usr/bin/env bash
set -euo pipefail

REPO="${GITHUB_REPO:-hunglanh1/luckyvnrust}"
APP_DIR="/opt/luckyvn"

echo "=================================================="
echo "  CAI DAT LUCKYVN MANAGER 24/7 (SYSTEMD + HTTPS)"
echo "=================================================="

mkdir -p "$APP_DIR"
cd "$APP_DIR"

# Bat xTerm.js serial console de sau nay copy/paste tien hon
systemctl enable --now serial-getty@ttyS0 >/dev/null 2>&1 || true

echo "[1/5] Dang tai loi bot Linux moi nhat tu GitHub (${REPO})..."
curl -fLo "$APP_DIR/bot" "https://github.com/${REPO}/releases/latest/download/luckyvn-alpha-bot?t=$(date +%s)"
chmod +x "$APP_DIR/bot"

echo "[2/5] Dang tai Cloudflare Tunnel (cloudflared)..."
if [ ! -f "$APP_DIR/cf" ]; then
  curl -fLo "$APP_DIR/cf" "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
  chmod +x "$APP_DIR/cf"
fi

echo "[3/5] Tao script update loi nhanh (/opt/luckyvn/up.sh) giu nguyen link Web..."
cat > "$APP_DIR/up.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
cd "$APP_DIR"

OLD_HASH=""
if [ -f bot ]; then
  OLD_HASH=\$(sha256sum bot | awk '{print \$1}')
fi

echo "[1/3] Dang tai ban moi tu GitHub Release latest..."
curl -fLo bot.new "https://github.com/${REPO}/releases/latest/download/luckyvn-alpha-bot?t=\$(date +%s)"
chmod +x bot.new

NEW_HASH=\$(sha256sum bot.new | awk '{print \$1}')
if [ -n "\$OLD_HASH" ] && [ "\$OLD_HASH" = "\$NEW_HASH" ]; then
  echo "[CANH BAO] File tren GitHub Release van la ban cu (hay doi Actions tich xanh)."
  rm -f bot.new
  exit 1
fi

echo "[2/3] Thay loi bot (KHONG tat Cloudflare Tunnel, giu nguyen link Web)..."
systemctl stop luckyvn || pkill -9 -x bot || true
sleep 1
mv -f bot.new bot
systemctl start luckyvn
sleep 2

echo "[3/3] Kiem tra Web:"
curl -s http://127.0.0.1:3000/healthz
echo ""
echo "CAP NHAT THANH CONG! Link Web giu nguyen 100%."
EOF
chmod +x "$APP_DIR/up.sh"

echo "[4/5] Cai dat systemd chay nen 24/7 (luckyvn + luckyvn-cf)..."
cat > /etc/systemd/system/luckyvn.service <<EOF
[Unit]
Description=LuckyVN Manager Web & Bot
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$APP_DIR
Environment=HOST=0.0.0.0
Environment=PORT=3000
Environment=SERVER_MODE=custom
ExecStart=$APP_DIR/bot
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/luckyvn-cf.service <<EOF
[Unit]
Description=LuckyVN Cloudflare Quick Tunnel
After=network-online.target luckyvn.service
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=$APP_DIR
ExecStart=/bin/bash -c '$APP_DIR/cf tunnel --url http://127.0.0.1:3000 > $APP_DIR/cf.log 2>&1'
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now luckyvn
systemctl enable --now luckyvn-cf

echo "[5/5] Dang cho Web va link HTTPS khoi dong..."
sleep 6
echo -n "Health check: "
curl -s http://127.0.0.1:3000/healthz || true
echo ""

WEB_URL=$(grep -oE 'https://[a-zA-Z0-9-]+\.trycloudflare\.com' "$APP_DIR/cf.log" | tail -n 1 || true)
echo "=================================================="
if [ -n "$WEB_URL" ]; then
  echo "  LINK WEB HTTPS : $WEB_URL"
  echo "  DISCORD CB URI : $WEB_URL/auth/discord/callback"
else
  echo "  Dang tao link Cloudflare, hay go: grep trycloudflare $APP_DIR/cf.log"
fi
echo "  Update loi sau : /opt/luckyvn/up.sh  (giu nguyen link Web!)"
echo "=================================================="
