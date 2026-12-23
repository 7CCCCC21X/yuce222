#!/usr/bin/env bash
# 从开发机把安装包送到服务器并安装或升级。会先说清楚要做什么，输入 yes 才动手。
#
# 用法：deploy/deploy.sh 用户@主机
#       deploy/deploy.sh --gcloud 实例名 --zone asia-northeast1-b [--project 项目] [--tunnel-through-iap]
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || { sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
if [ "$1" = --gcloud ]; then
  HOST=${2:?写上实例名}
  shift 2
  OPTS=("$@")
  remote() { gcloud compute ssh "$HOST" "${OPTS[@]}" --command "$1"; }
  remote_tty() { gcloud compute ssh "$HOST" "${OPTS[@]}" -- -t "$1"; }
  send() { gcloud compute scp "${OPTS[@]}" "$1" "$HOST:$2"; }
else
  HOST=$1
  remote() { ssh "$HOST" "$1"; }
  remote_tty() { ssh -t "$HOST" "$1"; }
  send() { scp "$1" "$HOST:$2"; }
fi
ARCH=$(remote "uname -m" | tr -d '\r\n')
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
NAME=predict-preopen-$VERSION-$ARCH
# 每次都重新打包：版本号没变、代码变了的时候，不能把旧程序送上去（没改过的话编译会直接跳过）
bash deploy/package.sh "$ARCH"
if remote "test -L /opt/predict-preopen/current" 2>/dev/null; then
  DO=update.sh WORD="升级（先备份账本，挑没有到点撤单的空档重启，起不来自动退回）"
else
  DO=install.sh WORD="第一次安装（默认模拟运行，装好不会自己启动）"
fi
echo "目标：$HOST（$ARCH）"
echo "版本：$VERSION，$(cut -c1-16 "dist/$NAME.tar.gz.sha256")…"
echo "动作：$WORD"
read -r -p "输入 yes 继续：" SURE
[ "$SURE" = yes ] || { echo "没有动任何东西"; exit 1; }
# 放在名字猜不到、只有自己进得去的目录里：别人换不了校验之后、安装之前的文件
DIR=$(remote "mktemp -d" | tr -d '\r\n')
case "$DIR" in /*) ;; *) echo "❌ 在服务器上建临时目录没成" >&2; exit 1 ;; esac
send "dist/$NAME.tar.gz" "$DIR/$NAME.tar.gz"
SUM=$(cut -d' ' -f1 "dist/$NAME.tar.gz.sha256")
remote_tty "set -e; cd '$DIR'; trap 'cd /; rm -rf \"$DIR\"' EXIT; echo '$SUM  $NAME.tar.gz' | sha256sum -c --quiet; tar -xzf '$NAME.tar.gz'; sudo bash '$NAME/deploy/$DO'"
