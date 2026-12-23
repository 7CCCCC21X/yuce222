#!/usr/bin/env bash
# 每分钟由 systemd 定时器运行：程序停了、卡住了，或者恢复了，发一条 Telegram（配置了的话）。
# 程序在运行时它自己会发各种提醒；这里只管它自己发不出来的情况。
set -uo pipefail
source "$(dirname "$0")/lib.sh"
STATE=$DATA/health.state

tell() {
  local token chat text="$1"
  say "$text"
  token=$(cat "$ETC/secrets/TELEGRAM_BOT_TOKEN" 2>/dev/null || setting TELEGRAM_BOT_TOKEN)
  chat=$(setting ADMIN_USER_ID)
  [ -n "$token" ] && [ -n "$chat" ] || return 0
  # 令牌走标准输入，不出现在进程列表里
  printf 'url = "https://api.telegram.org/bot%s/sendMessage"\n' "$token" |
    curl -fsS --max-time 10 -K - -o /dev/null --data-urlencode "chat_id=$chat" --data-urlencode "text=$text" 2>/dev/null || say "Telegram 没发出去"
}

why=""
if ! systemctl is-active --quiet "$APP"; then
  why="服务没有在运行（$(systemctl is-active "$APP")）"
elif [ "$(bind_of)" != off ] && ! healthy; then
  why="服务在运行，但健康检查不正常"
fi
bad=$(cat "$STATE" 2>/dev/null || echo 0)
case "$bad" in *[!0-9]* | "") bad=0 ;; esac
if [ -n "$why" ]; then
  bad=$((bad + 1))
  # 连着两次才算，之后每小时提醒一次
  if [ $bad = 2 ] || [ $((bad % 60)) = 0 ]; then
    tell "🚨 预挂机器人：$why（$(hostname)）。已挂的单都带签名到期时间，到点自动失效。看日志：journalctl -u $APP -n 50"
  fi
else
  [ "$bad" -ge 2 ] && tell "✅ 预挂机器人恢复正常（$(hostname)）"
  bad=0
fi
echo "$bad" >"$STATE"
