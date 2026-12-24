#!/bin/sh
# 容器里只跑三组模拟。下面这几项写死，平台上设的变量盖不过：不登录、不下单，也不碰私钥。
set -eu
unset PREDICT_PRIVATE_KEY PREDICT_PRIVATE_KEY_FILE SECRETS_DIR CREDENTIALS_DIRECTORY LIVE_CONFIRM
export DRY_RUN=true LIVE=off LIVE_TRADING_ALLOWED=off

# 数据放在挂上的磁盘里；没挂的话，每次重新部署都从头记
DATA_DIR="${RAILWAY_VOLUME_MOUNT_PATH:-/data}"
mkdir -p "$DATA_DIR"
export DATA_DIR
if [ -n "${RAILWAY_ENVIRONMENT_ID:-}" ] && [ -z "${RAILWAY_VOLUME_MOUNT_PATH:-}" ]; then
  echo "⚠️ 这个服务没有挂 Volume：重新部署以后，之前记的成绩和延迟都会丢" >&2
fi

export LAB="${LAB:-on}" LAB_NODE="${LAB_NODE:-${RAILWAY_REPLICA_REGION:-}}"

# 设了口令才开控制台。平台在外面加 HTTPS，域名由平台告诉我们
if [ -n "${WEB_PASSWORD_HASH:-}" ]; then
  export WEB_BIND="0.0.0.0:${PORT:-8787}" WEB_ALLOW_PLAIN=on
  export WEB_ALLOWED_HOSTS="${WEB_ALLOWED_HOSTS:-${RAILWAY_PUBLIC_DOMAIN:-}}"
else
  echo "没有设 WEB_PASSWORD_HASH：不开控制台，成绩用 Telegram 的 /lab 看" >&2
  export WEB_BIND=off
fi
exec predict-preopen run
