#!/bin/sh
# predict-preopen 命令：用服务账户和服务的配置运行，例如 sudo predict-preopen check
APP=predict-preopen
BIN=/opt/$APP/current/$APP
CONF=/etc/$APP/preopen.env
DATA=/var/lib/$APP
[ "$(id -u)" = 0 ] || { echo "要用 root 运行：sudo $APP $*" >&2; exit 1; }
case "$1" in
  run) echo "启动请用：sudo systemctl start $APP" >&2; exit 1 ;;
  migrate | restore)
    # 要读别的账户的文件：用 root 读，写出来的文件交还给服务账户
    "$BIN" --env "$CONF" "$@"
    code=$?
    chown -R preopen:preopen "$DATA"
    exit $code ;;
  *) exec runuser -u preopen -- "$BIN" --env "$CONF" "$@" ;;
esac
