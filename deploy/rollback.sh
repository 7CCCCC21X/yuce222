#!/usr/bin/env bash
# 退回上一个版本（或指定的版本）。账本不动：各版本共用同一种格式。
#
# 用法：sudo deploy/rollback.sh [版本目录名]      不写 = 上一个版本
#       sudo deploy/rollback.sh --list           列出还留着的版本
set -euo pipefail
source "$(dirname "$0")/lib.sh"
if [ "${1:-}" = --list ]; then
  # shellcheck disable=SC2045
  for name in $(ls -1t "$HOME_DIR/releases" 2>/dev/null); do
    mark=""
    if [ "$name" = "$(current_release)" ]; then mark="  ← 正在用"; fi
    if [ "$name" = "$(previous_release)" ]; then mark="  ← 上一个"; fi
    say "$name$mark"
  done
  exit 0
fi
need_root "$@"
one_at_a_time
OLD=$(current_release)
NAME=${1:-$(previous_release)}
[ -n "$NAME" ] || die "没有上一个版本可以退回"
[ "$NAME" != "$OLD" ] || die "现在用的就是 $NAME"
[ -x "$HOME_DIR/releases/$NAME/$APP" ] || die "没有这个版本：$NAME（用 --list 看有哪些）"
as_service "$HOME_DIR/releases/$NAME/$APP" check-config || die "这个版本读不通现在的配置，没有退回"
if [ -f "$(as_service "$HOME_DIR/current/$APP" ledger-path)" ]; then
  ok "账本已备份：$(as_service "$HOME_DIR/current/$APP" backup before-rollback)"
fi
RUNNING=0
if systemctl is-active --quiet "$APP"; then
  RUNNING=1
  wait_quiet
fi
switch_to "$NAME"
install -m 755 "$HOME_DIR/current/deploy/wrapper.sh" "$WRAPPER"
put_units "$HOME_DIR/current/deploy"
if [ $RUNNING = 0 ]; then
  ok "已换回 $NAME。服务没有在运行，没有启动它"
elif restart_and_check; then
  ok "已退回：$OLD → $NAME"
else
  die "$NAME 没有正常起来：看 journalctl -u $APP -n 80"
fi
