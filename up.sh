#!/usr/bin/env bash
set -e
cd /opt/luckyvn
curl -fLo bot.new https://github.com/hunglanh1/luckyvnrust/releases/latest/download/luckyvn-alpha-bot
chmod +x bot.new
pkill -x bot || true
sleep 1
mv -f bot.new bot
SERVER_MODE=custom nohup ./bot > bot.log 2>&1 &
sleep 2
curl -s 127.0.0.1:3000/healthz
echo ""
