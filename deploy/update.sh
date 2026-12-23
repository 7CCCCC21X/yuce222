#!/usr/bin/env bash
# 升级到这个包里的版本：先备份账本，挑没有到点撤单的空档重启，起不来就自动退回。
# 重启期间挂单留在盘口，新版本启动后接管，排队位置不变。
#
# 用法：sudo deploy/update.sh
set -euo pipefail
source "$(dirname "$0")/lib.sh"
need_root "$@"
PKG=$(package_dir)

one_at_a_time
[ -L "$HOME_DIR/current" ] || die "还没有安装过：先运行 install.sh"
check_package "$PKG"
OLD=$(current_release)
# 先放进版本目录再试：安装包常解在 /root 或个人目录下，服务账户进不去
NAME=$(put_release "$PKG")
if ! as_service "$HOME_DIR/releases/$NAME/$APP" check-config; then
  rm -rf "${HOME_DIR:?}/releases/$NAME"
  die "新版本读不通现在的配置，没有升级"
fi
if [ -f "$(as_service "$HOME_DIR/current/$APP" ledger-path)" ]; then
  ok "账本已备份：$(as_service "$HOME_DIR/current/$APP" backup before-update)"
fi
# 服务单元和命令跟着版本走：退回时一起换回去
use_release() {
  switch_to "$1"
  install -m 755 "$HOME_DIR/releases/$1/deploy/wrapper.sh" "$WRAPPER"
  put_units "$HOME_DIR/releases/$1/deploy"
}
if ! systemctl is-active --quiet "$APP"; then
  use_release "$NAME"
  prune_releases
  ok "已换成 $NAME。服务原来就没有在运行，没有启动它"
  exit 0
fi
wait_quiet
use_release "$NAME"
if restart_and_check; then
  prune_releases
  ok "已升级：$OLD → $NAME"
else
  warn "新版本没有正常起来，自动退回 $OLD"
  journalctl -u "$APP" -n 25 --no-pager 2>/dev/null || true
  use_release "$OLD"
  if restart_and_check; then
    die "已退回 $OLD，正在正常运行；升级没有成功"
  fi
  die "退回以后也没有正常起来：看 journalctl -u $APP -n 80。已挂的单都带签名到期时间，到点自动失效"
fi
