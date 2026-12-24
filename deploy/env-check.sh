#!/usr/bin/env bash
# 看清楚这台服务器（只读；只在临时目录写一个小文件量磁盘，量完就删）。
# 不改任何设置、不装任何东西、不碰别的程序。
#
# 用法：deploy/env-check.sh [--brief]      --brief：跳过几秒钟的网络和磁盘测量
set -uo pipefail
BRIEF=0
[ "${1:-}" = --brief ] && BRIEF=1
BAD=0
row() { printf '%-12s %s\n' "$1" "$2"; }
note() { BAD=1; printf '⚠️  %s\n' "$*"; }

meta() { curl -fsS --max-time 1 -H "Metadata-Flavor: Google" "http://metadata.google.internal/computeMetadata/v1/$1" 2>/dev/null; }

echo "—— 谷歌云"
if zone=$(meta instance/zone) && [ -n "$zone" ]; then
  zone=${zone##*/}
  row 项目 "$(meta project/project-id)"
  row 实例 "$(meta instance/name)"
  case "$zone" in
    asia-northeast1-*) where="东京" ;;
    asia-northeast2-*) where="大阪" ;;
    *) where="不在日本"; note "可用区 $zone 不在日本：延迟会大一些，其他照常" ;;
  esac
  row 可用区 "$zone（$where）"
  type=$(meta instance/machine-type)
  row 机型 "${type##*/}"
  case "${type##*/}" in
    e2-micro | e2-small | e2-medium | f1-micro | g1-small)
      note "这是共享 CPU 的机型：平时够用，但 CPU 被别人占用时撤单可能晚几毫秒到几十毫秒。要稳定在 1 毫秒内，用独享 CPU 的机型（如 n2、c3、c4）" ;;
  esac
  [ "$(meta instance/scheduling/preemptible)" = TRUE ] && note "这是抢占式（Spot）实例，随时可能被关机：不适合 7×24 小时交易"
else
  row 谷歌云 "读不到元数据（不是谷歌云的机器，或者元数据服务被关了）"
fi

echo "—— 系统"
row 系统 "$(. /etc/os-release 2>/dev/null && echo "${PRETTY_NAME:-未知}")"
row 内核 "$(uname -r) $(uname -m)"
row glibc "$(getconf GNU_LIBC_VERSION 2>/dev/null || echo 未知)"
row systemd "$(systemctl --version 2>/dev/null | head -1 || echo 没有)"
row CPU "$(nproc) 核，$(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1)"
[ "$(nproc)" -lt 2 ] && note "只有 1 个核：撤单线程会和别的线程抢 CPU"
row 内存 "$(awk '/MemTotal/{t=$2}/MemAvailable/{a=$2}END{printf "共 %.1f GB，可用 %.1f GB", t/1048576, a/1048576}' /proc/meminfo)"
[ "$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)" -lt 300 ] && note "可用内存不到 300 MB"
row 负载 "$(cut -d' ' -f1-3 /proc/loadavg)"
steal=$(awk '/^cpu /{t=0; for(i=2;i<=9;i++) t+=$i; printf "%.2f", $9*100/t}' /proc/stat)
row CPU被抢 "$steal%（开机以来的平均）"
target=/var/lib
row 磁盘 "$(df -h --output=source,size,avail "$target" | tail -1 | awk '{print $1"，共 "$2"，剩 "$3}')"
[ "$(df -m --output=avail "$target" | tail -1 | tr -d ' ')" -lt 2048 ] && note "$target 剩余不到 2 GB"

echo "—— 校时"
active=""
for s in chrony chronyd systemd-timesyncd ntp ntpsec ntpd; do
  systemctl is-active --quiet "$s" 2>/dev/null && active="$active $s"
done
# chrony 和 chronyd 是同一个服务的两个名字
[ "$active" = " chrony chronyd" ] && active=" chrony"
set -- $active
row 校时服务 "${active:- 没有在运行的}"
if [ $# -gt 1 ]; then note "同时开着 $# 个校时服务（$active）：它们会互相拉扯，只留一个。谷歌云镜像自带的是 chrony"; fi
if [ $# -eq 0 ]; then note "没有校时服务：时钟会慢慢走偏，影响撤单时刻。建议启用 chrony"; fi
if command -v chronyc >/dev/null 2>&1; then
  row 时钟偏差 "$(chronyc tracking 2>/dev/null | sed -n 's/^System time *: *//p')"
  row 时间源 "$(chronyc tracking 2>/dev/null | sed -n 's/^Reference ID *: *//p')"
fi
[ "$(timedatectl show -p NTPSynchronized --value 2>/dev/null)" = no ] && note "系统说时间还没有同步"

echo "—— 正在运行的机器人（只列出来，不动它们）"
found=$(ps -eo pid,user,etime,args 2>/dev/null | grep -E "main\.py|predict-preopen .*run" | grep -vE "grep|env-check|install\.sh|bash -c" || true)
echo "${found:-没有找到}" | cut -c1-160

if [ $BRIEF = 0 ]; then
  echo "—— 磁盘落盘速度（每次下单要等一次）"
  dir=$(mktemp -d "${TMPDIR:-/tmp}/preopen-check.XXXXXX")
  trap 'rm -rf "$dir"' EXIT
  python3 - "$dir/probe" <<'PY' 2>/dev/null || echo "没有 python3，跳过"
import os, sys, time
fd = os.open(sys.argv[1], os.O_CREAT | os.O_WRONLY, 0o600)
took = []
for i in range(200):
    a = time.perf_counter()
    os.write(fd, b"x" * 4096)
    os.fdatasync(fd)
    took.append((time.perf_counter() - a) * 1000)
took.sort()
print("写 4 KB 并落盘 200 次：中位 %.2f 毫秒，P99 %.2f 毫秒，最大 %.2f 毫秒" % (took[100], took[197], took[199]))
PY
  echo "—— 到 Predict 的网络（各 5 次）"
  host=api.predict.fun
  for _ in 1 2 3 4 5; do
    curl -o /dev/null -sS --max-time 8 -w "%{time_connect} %{time_appconnect} %{time_starttransfer}\n" "https://$host/v1/markets?first=1" 2>/dev/null
  done | awk -v h="$host" '{c+=$1; t+=$2; f+=$3; n++} END {if (n) printf "%s：TCP 连接 %.0f 毫秒，TLS 完成 %.0f 毫秒，首字节 %.0f 毫秒（平均，含新建连接；程序用长连接，只有最后一段）\n", h, c/n*1000, t/n*1000, f/n*1000; else print h"：连不上"}'
  echo "—— 三组模拟要连的地址（不开模拟就不用管）"
  for url in data-api.binance.vision/api/v3/time data-stream.binance.vision/ ws.predict.fun/; do
    read -r code tls < <(curl -o /dev/null -sS --max-time 8 -w '%{http_code} %{time_appconnect}\n' "https://$url" 2>/dev/null)
    case "$url:${code:-000}" in
      *:000) echo "${url%%/*}：连不上" ;;
      data-api*:403 | data-api*:451) echo "${url%%/*}：不给用（HTTP $code），多半是地区限制：B、C 两组会没有行情" ;;
      *) echo "${url%%/*}：连得上（TLS 完成 $(awk -v t="$tls" 'BEGIN {printf "%.0f", t * 1000}') 毫秒）" ;;
    esac
  done
fi
exit $BAD
