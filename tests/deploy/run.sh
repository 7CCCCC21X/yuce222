#!/usr/bin/env bash
# 部署脚本的演练：整套目录放在临时目录里，用假的 systemctl 起真的程序（模拟运行、不联网），
# 走一遍 安装 → 启动 → 升级 → 坏版本自动退回 → 手动回滚 → 状态。不碰本机的 systemd 和任何系统目录。
#
# 用法：tests/deploy/run.sh [程序]
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 1
BIN=${1:-target/debug/predict-preopen}
T=$(mktemp -d)
export DEPLOY_ROOT=$T/root PATH="$T/bin:$PATH"
mkdir -p "$T/bin" "$DEPLOY_ROOT"
fail=0
check() { if eval "$2"; then echo "✅ $1"; else echo "❌ $1"; fail=1; fi; }

cat >"$T/bin/systemctl" <<'S'
#!/usr/bin/env bash
# 假的 systemctl：只认识这几件事
R=$DEPLOY_ROOT; PID=$R/pid
# 被杀掉、还没人收尸的进程不算活着
alive() { [ -f "$PID" ] && [ -d "/proc/$(cat "$PID")" ] && ! grep -q '^State:.Z' "/proc/$(cat "$PID")/status"; }
stop() { alive && kill "$(cat "$PID")" && while alive; do sleep 0.1; done; rm -f "$PID"; }
start() { LOG=$R/journal; env -u NOTIFY_SOCKET "$R/opt/predict-preopen/current/predict-preopen" --env "$R/etc/predict-preopen/preopen.env" run >>"$LOG" 2>&1 9>&- & echo $! >"$PID"; sleep 0.5; }
echo "$*" >>"$R/systemctl.log"
case "$1" in
  start) case "$2" in *health*) ;; *) alive || start ;; esac ;;
  stop) stop ;;
  restart) stop; start ;;
  is-active) if alive; then [ "$2" = --quiet ] || echo active; exit 0; else [ "$2" = --quiet ] || echo inactive; exit 3; fi ;;
  show) case "$*" in *MainPID*) cat "$PID" 2>/dev/null || echo 0 ;; *NRestarts*) echo 0 ;; *) echo "刚才" ;; esac ;;
esac
exit 0
S
printf '#!/bin/sh\nexit 0\n' >"$T/bin/journalctl"
chmod +x "$T/bin/"*

pack() { # 目录 程序
  mkdir -p "$1"; cp "$2" "$1/predict-preopen"; cp -R deploy docs README.md "$1/"
  (cd "$1" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum >SHA256SUMS)
}
pack "$T/a" "$BIN"
E=$DEPLOY_ROOT/etc/predict-preopen/preopen.env
H=$DEPLOY_ROOT/opt/predict-preopen

bash "$T/a/deploy/install.sh" >"$T/install.log" 2>&1; code=$?
check "安装成功" "[ $code = 0 ]"
check "没有自己启动" "! systemctl is-active --quiet predict-preopen"
check "默认模拟运行" "grep -q '^DRY_RUN=true' '$E'"
check "只写了自己的目录" "[ \"\$(cd $DEPLOY_ROOT && find . -mindepth 3 -maxdepth 3 | grep -v predict-preopen | grep -v 'usr/local/bin' | sort | tr '\n' ' ')\" = './etc/systemd/system ' ]"
# 换成这里能跑的配置：目录在临时目录里，接口指向没人监听的本机端口
sed -i "s#/var/#$DEPLOY_ROOT/var/#g; s#/etc/#$DEPLOY_ROOT/etc/#g; s#^WEB_BIND=.*#WEB_BIND=127.0.0.1:18878#; s|^# PREDICT_API_BASE=.*|PREDICT_API_BASE=http://127.0.0.1:9|" "$E"
echo "BSC_RPC_URL=http://127.0.0.1:9" >>"$E"
echo "我改过的" >>"$DEPLOY_ROOT/etc/predict-preopen/mark"
bash "$T/a/deploy/install.sh" >"$T/again.log" 2>&1
check "再装一次不覆盖配置" "grep -q 18878 '$E'"
systemctl start predict-preopen
sleep 1
check "服务起来了，健康检查正常" "curl -fsS -H 'Host: localhost' http://127.0.0.1:18878/healthz | grep -q ok"
bash "$T/a/deploy/status.sh" >"$T/status.log" 2>&1
check "状态脚本看得到" "grep -q 健康检查正常 '$T/status.log'"

sleep 1; first=$(readlink "$H/current")
bash "$T/a/deploy/update.sh" >"$T/update.log" 2>&1; code=$?
check "升级成功并在运行" "[ $code = 0 ] && [ \"\$(readlink $H/current)\" != '$first' ] && systemctl is-active --quiet predict-preopen"
check "升级前备份了账本" "ls $DEPLOY_ROOT/var/lib/predict-preopen/backups | grep -q before-update"
second=$(readlink "$H/current")

# 能回答版本和检查，但一运行就退出的坏版本
cat >"$T/bad.sh" <<'S'
#!/bin/sh
for a in "$@"; do case "$a" in run) exit 1 ;; version) echo 9.9.9; exit 0 ;; esac; done
exit 0
S
chmod +x "$T/bad.sh"; pack "$T/b" "$T/bad.sh"
bash "$T/b/deploy/update.sh" >"$T/bad.log" 2>&1; code=$?
check "坏版本自动退回" "[ $code != 0 ] && [ \"\$(readlink $H/current)\" = '$second' ] && systemctl is-active --quiet predict-preopen && grep -q 已退回 '$T/bad.log'"
echo x >>"$T/b/docs/部署说明.md"
bash "$T/b/deploy/update.sh" >"$T/sum.log" 2>&1
check "被改过的包不收" "grep -q 校验和对不上 '$T/sum.log'"

bash "$H/current/deploy/rollback.sh" "$(basename "$first")" >"$T/rollback.log" 2>&1; code=$?
check "手动回滚" "[ $code = 0 ] && [ \"\$(readlink $H/current)\" = '$first' ] && curl -fsS -H 'Host: localhost' http://127.0.0.1:18878/healthz | grep -q ok"
check "配置和自己的文件都还在" "grep -q 我改过的 $DEPLOY_ROOT/etc/predict-preopen/mark"

kill -9 "$(cat "$DEPLOY_ROOT/pid")"; sleep 0.3
bash "$H/current/deploy/health.sh" >"$T/h1.log" 2>&1; bash "$H/current/deploy/health.sh" >"$T/h2.log" 2>&1
check "停了两分钟才报警，只报一次" "! grep -q 🚨 '$T/h1.log' && grep -q 🚨 '$T/h2.log' && ! bash $H/current/deploy/health.sh | grep -q 🚨"
systemctl start predict-preopen; sleep 1
check "恢复时说一声" "bash $H/current/deploy/health.sh | grep -q 恢复正常"
systemctl stop predict-preopen
check "没有动过防火墙、内核参数和别的服务" "! grep -vE '^(is-active|show|--version)|predict-preopen|daemon-reload' '$DEPLOY_ROOT/systemctl.log' | grep -q . && ! grep -rnE '^[^#]*(iptables|nft |ufw |firewall-cmd|gcloud compute firewall|sysctl )' deploy/*.sh"
if [ $fail != 0 ]; then tail -n 12 "$T"/*.log; tail -5 "$DEPLOY_ROOT/journal"; fi
rm -rf "$T"
exit $fail
