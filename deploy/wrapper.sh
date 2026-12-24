#!/bin/sh
# predict-preopen 命令：用服务账户和服务的配置运行，例如 sudo predict-preopen check
# 另有两个这里自己做的：
#   secret <变量名>   不回显地输入一个密钥，存进 /etc/predict-preopen/secrets
APP=predict-preopen
RUN_USER=preopen
BIN=/opt/$APP/current/$APP
CONF=/etc/$APP/preopen.env
SECRETS=/etc/$APP/secrets
[ "$(id -u)" = 0 ] || { echo "要用 root 运行：sudo $APP $*" >&2; exit 1; }
# 导出、备份写出来的文件只给服务账户自己读，和服务本身一样
umask 077
case "${1:-}" in
  run) echo "启动请用：sudo systemctl start $APP" >&2; exit 1 ;;
  secret)
    case "${2:-}" in
      PREDICT_PRIVATE_KEY | PREDICT_API_KEY | PREOPEN_API_KEY | PREOPEN_API_KEYS | LAB_API_KEY | TELEGRAM_BOT_TOKEN | WEB_PASSWORD_HASH | WEB_VIEWER_PASSWORD_HASH) ;;
      *) echo "写明是哪一个：PREDICT_PRIVATE_KEY、PREDICT_API_KEY、PREOPEN_API_KEY、PREOPEN_API_KEYS、LAB_API_KEY、TELEGRAM_BOT_TOKEN、WEB_PASSWORD_HASH、WEB_VIEWER_PASSWORD_HASH" >&2; exit 2 ;;
    esac
    if [ -t 0 ]; then
      printf '粘贴 %s（不会显示），然后回车：' "$2" >&2
      stty -echo
      trap 'stty echo' EXIT INT TERM
    fi
    IFS= read -r value || [ -n "$value" ] || { echo "没有读到内容" >&2; exit 1; }
    [ -t 0 ] && { stty echo; trap - EXIT INT TERM; echo >&2; }
    [ -n "$value" ] || { echo "是空的，没有保存" >&2; exit 1; }
    # 先建好权限对的空文件再写内容，内容一刻也不会让别人读到
    new=$(mktemp "$SECRETS/.new.XXXXXX") && chown "root:$RUN_USER" "$new" && chmod 640 "$new" || exit 1
    printf '%s' "$value" >"$new" && mv -f "$new" "$SECRETS/$2" || { rm -f "$new"; exit 1; }
    echo "已保存 $SECRETS/$2。重启服务后生效：sudo systemctl restart $APP" ;;
  migrate)
    # 要读旧机器人账户的文件，所以用 root 启动；程序把源文件复制出来之后，自己换成服务账户的身份再写
    exec "$BIN" --env "$CONF" "$@" ;;
  *) exec runuser -u "$RUN_USER" -- "$BIN" --env "$CONF" "$@" ;;
esac
