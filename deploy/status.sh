#!/usr/bin/env bash
# 一眼看清现在的状态（只读）。用法：sudo deploy/status.sh
set -uo pipefail
source "$(dirname "$0")/lib.sh"
need_root "$@"
BIN=$HOME_DIR/current/$APP
say "版本      $(current_release)（上一个 $(previous_release)）"
if systemctl is-active --quiet "$APP"; then
  ok "服务在运行，从 $(systemctl show -p ActiveEnterTimestamp --value "$APP") 开始，自动重启过 $(systemctl show -p NRestarts --value "$APP") 次"
else
  warn "服务没有在运行（$(systemctl is-active "$APP")）"
fi
bind=$(bind_of)
if [ "$bind" = off ]; then
  say "控制台    关着（WEB_BIND=off）"
elif healthy; then
  ok "健康检查正常（http://$bind）"
else
  warn "健康检查没有应答（http://$bind/healthz）"
fi
as_service "$BIN" check-config || true
left=$(as_service "$BIN" next-cancel 2>/dev/null || echo -1)
if [ "$left" -ge 0 ]; then say "下次撤单  $left 秒后"; else say "下次撤单  没有挂单"; fi
pid=$(systemctl show -p MainPID --value "$APP" 2>/dev/null || echo 0)
if [ "${pid:-0}" -gt 0 ] && [ -r "/proc/$pid/status" ]; then
  say "内存      $(awk '/VmRSS/{printf "%.0f MB", $2/1024}' "/proc/$pid/status")，线程 $(awk '/Threads/{print $2}' "/proc/$pid/status")"
fi
say "磁盘      $(df -h --output=avail,pcent "$DATA" | tail -1 | awk '{print "剩 "$1"，已用 "$2}')"
say "最近备份  $(as_service "$BIN" backups 2>/dev/null | head -1 | xargs -r basename)"
if command -v timedatectl >/dev/null 2>&1; then
  say "校时      $(timedatectl show -p NTPSynchronized --value 2>/dev/null | sed 's/yes/已同步/;s/no/⚠️ 没有同步/')"
fi
say ""
say "最近的警告和错误："
if ! journalctl -u "$APP" --since "-24h" --no-pager -o cat 2>/dev/null | grep -E " (WARN|ERROR) " | tail -8 | grep .; then
  say "  （24 小时内没有）"
fi
