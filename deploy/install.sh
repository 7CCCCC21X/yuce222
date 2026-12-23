#!/usr/bin/env bash
# 第一次安装（可以重复运行，不会覆盖已有的配置和账本）。
# 只动这几处：/opt/predict-preopen、/etc/predict-preopen、/var/lib/predict-preopen、/var/log/predict-preopen、
# /usr/local/bin/predict-preopen、三个 predict-preopen 开头的 systemd 单元、一个叫 preopen 的系统用户。
# 不改内核参数、不改防火墙、不碰别的服务。装好后默认是模拟运行，而且不会自己启动。
#
# 用法：sudo deploy/install.sh [--start]
set -euo pipefail
source "$(dirname "$0")/lib.sh"
need_root "$@"
START=0
if [ "${1:-}" = --start ]; then START=1; fi
PKG=$(package_dir)

one_at_a_time
check_package "$PKG"
say "== 1. 看一下这台机器（只读）"
bash "$PKG/deploy/env-check.sh" --brief || warn "环境检查有提醒，见上面"

say "== 2. 服务账户和目录"
if [ -z "$ROOT" ] && ! id "$RUN_USER" >/dev/null 2>&1; then
  useradd --system --user-group --no-create-home --home-dir "$DATA" --shell /usr/sbin/nologin "$RUN_USER"
  ok "建了系统用户 $RUN_USER（不能登录）"
fi
own() { [ -n "$ROOT" ] || chown -h "$@"; }
real_dir "$HOME_DIR" "$HOME_DIR/releases" "$ETC" "$ETC/secrets" "$DATA" "$LOGS"
install -d -m 755 "$HOME_DIR/releases"
install -d -m 750 "$ETC" "$ETC/secrets"
own "root:$RUN_USER" "$ETC" "$ETC/secrets"
install -d -m 750 "$DATA" "$LOGS"
own "$RUN_USER:$RUN_USER" "$DATA" "$LOGS"

say "== 3. 程序"
NAME=$(put_release "$PKG")
switch_to "$NAME"
prune_releases
ok "版本 $NAME"

say "== 4. 配置"
if [ -e "$ENV_FILE" ]; then
  ok "已有配置 $ENV_FILE，没有动它"
else
  install -m 640 "$PKG/deploy/.env.example" "$ENV_FILE"
  own "root:$RUN_USER" "$ENV_FILE"
  ok "写了默认配置 $ENV_FILE（模拟运行）"
fi

say "== 5. 命令和服务"
install -d "$(dirname "$WRAPPER")"
install -m 755 "$PKG/deploy/wrapper.sh" "$WRAPPER"
put_units "$PKG/deploy"
systemctl enable "$APP" "$APP-health.timer" >/dev/null
ok "开机自动启动已打开"

if [ $START = 1 ]; then
  as_service "$HOME_DIR/current/$APP" check-config || die "配置读不通，先改 $ENV_FILE"
  if restart_and_check; then
    systemctl start "$APP-health.timer"
    ok "已经在运行"
  else
    systemctl --no-pager -n 30 status "$APP" || true
    die "没有启动成功：看 journalctl -u $APP -n 50"
  fi
else
  cat <<TEXT

装好了，还没有启动。接下来：
  1. 设控制台口令：   sudo $APP hash-password
     把输出的整行写进 $ENV_FILE
  2. 放接口 Key：     sudo $APP secret PREDICT_API_KEY
     （输入时不显示。私钥等真正要上实盘时再放：sudo $APP secret PREDICT_PRIVATE_KEY）
  3. 检查：           sudo $APP check
  4. 启动（模拟运行）： sudo systemctl start $APP $APP-health.timer
  5. 看状态：         sudo $HOME_DIR/current/deploy/status.sh
从旧机器人切换过来，请照 docs/切换方案.md 一步一步做。
TEXT
fi
