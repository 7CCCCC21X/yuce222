#!/usr/bin/env bash
# 真 systemd 演练：用 docker 起一个由 systemd 启动的 Ubuntu 20.04（不联网，和本机隔开），
# 在里面 安装 → 启动 → 杀进程 → 卡死 → 升级 → 坏版本自动退回 → 回滚 → 恢复备份 → 断电重启。结束后删掉。
#
# 用法：tests/deploy/systemd.sh <安装包.tar.gz> [基础镜像，默认 ubuntu:20.04]
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 1
PKG=$(realpath "$1")
BASE=${2:-ubuntu:20.04}
T=$(mktemp -d)
VM=preopen-test-$$
IMAGE=preopen-systemd:$(printf '%s' "$BASE" | tr ':/' '--')
fail=0
finish() { docker rm -f "$VM" >/dev/null 2>&1; rm -rf "$T"; }
trap finish EXIT

# 官方镜像里没有 systemd，装上（只有这一步要联网）
docker image inspect "$IMAGE" >/dev/null 2>&1 || docker build -q --network host -t "$IMAGE" \
  --build-arg http_proxy --build-arg https_proxy --build-arg no_proxy - <<D || exit 1
FROM $BASE
RUN apt-get update -q && apt-get install -yq --no-install-recommends systemd systemd-sysv dbus curl ca-certificates sudo procps iproute2 && rm -rf /var/lib/apt/lists
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
D

# 在里面运行一条命令
in_vm() { docker exec "$VM" bash -c "$1"; }
check() {
  if eval "$2"; then echo "✅ $1"; else echo "❌ $1"; fail=1; fi
}
has() { in_vm "$1" >/dev/null 2>&1; }
until_true() { # 秒 命令
  local n=0
  while [ $n -lt $(($1 * 2)) ]; do
    if has "$2"; then return 0; fi
    sleep 0.5
    n=$((n + 1))
  done
  return 1
}
booted() { until_true 40 "systemctl is-system-running 2>/dev/null | grep -qE 'running|degraded'" || { echo "❌ 里面的 systemd 没起来"; docker logs "$VM" 2>&1 | tail -20; exit 1; }; }

# 只把 systemd 自己要用的那一层交给它，不共享外面的挂载点：否则它关机时会把外面的也改成只读
if [ -d /sys/fs/cgroup/systemd ]; then
  CGROUP=(--cgroupns host --tmpfs /sys/fs/cgroup -v /sys/fs/cgroup/systemd:/sys/fs/cgroup/systemd:rw)
else
  CGROUP=(--cgroupns private)
fi
docker run -d --name "$VM" --network none --cap-add SYS_ADMIN --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
  "${CGROUP[@]}" --tmpfs /run --tmpfs /run/lock --tmpfs /tmp "$IMAGE" >/dev/null || exit 1
booted
pid() { in_vm "systemctl show -p MainPID --value predict-preopen" 2>/dev/null; }
well() { until_true "${1:-30}" "systemctl is-active --quiet predict-preopen && curl -fsS -H 'Host: localhost' http://127.0.0.1:8787/healthz | grep -qx ok"; }

check "里面是真的 systemd（$(in_vm 'systemctl --version | head -1'), $(in_vm '. /etc/os-release; echo $PRETTY_NAME'), $(in_vm 'getconf GNU_LIBC_VERSION')）" "[ \"\$(in_vm 'cat /proc/1/comm')\" = systemd ]"

echo "== 安装"
docker cp "$PKG" "$VM:/root/a.tar.gz"
in_vm "mkdir /root/a && tar -C /root/a --strip-components=1 -xzf /root/a.tar.gz"
in_vm "touch /root/before; sleep 1.1; bash /root/a/deploy/install.sh" >"$T/install.log" 2>&1; code=$?
check "安装成功" "[ $code = 0 ]"
[ $code = 0 ] || cat "$T/install.log"
check "没有自己启动，开机自启已打开" "! has 'systemctl is-active predict-preopen' && has 'systemctl is-enabled predict-preopen predict-preopen-health.timer'"
check "服务账户不能登录、没有密码" "has 'getent passwd preopen | grep -q nologin' && has 'grep -qE \"^preopen:[!*]\" /etc/shadow'"
check "配置和密钥目录别的用户读不到" "[ \"\$(in_vm 'stat -c %U:%G:%a /etc/predict-preopen /etc/predict-preopen/secrets /etc/predict-preopen/preopen.env /var/lib/predict-preopen | tr \"\\n\" \" \"')\" = 'root:preopen:750 root:preopen:750 root:preopen:640 preopen:preopen:750 ' ]"
touched=$(in_vm "find / -xdev -newer /root/before ! -path '/proc/*' ! -path '/sys/*' ! -path '/run/*' ! -path '/dev/*' ! -path '/tmp/*' ! -path '/var/tmp/*' ! -path '/root/*' ! -path '/var/log/journal*' ! -path '/var/lib/systemd/*' ! -path '*predict-preopen*' -type f | sort | tr '\n' ' '")
check "没有动自己以外的系统文件（只多了用户记录：$touched）" "[ -z \"\$(echo $touched | tr ' ' '\n' | grep -vE '^/etc/(passwd|shadow|group|gshadow|subuid|subgid)-?$|^/etc/\.pwd\.lock$|^/var/log/(lastlog|faillog|btmp|wtmp)$')\" ]"

echo "== 配置和启动"
hash=$(in_vm "printf 'console-password-1\nconsole-password-1\n' | predict-preopen hash-password" 2>/dev/null | grep -oE 'WEB_PASSWORD_HASH=.*' | head -1)
check "口令只留下哈希" "[ -n '$hash' ] && ! echo '$hash' | grep -q console-password"
printf '%s\n' "$hash" "PREOPEN_15M=on" "PREOPEN_MARKETS=btc5" "PREDICT_API_BASE=http://127.0.0.1:9" "BSC_RPC_URL=http://127.0.0.1:9" |
  docker exec -i "$VM" bash -c "cat >>/etc/predict-preopen/preopen.env"
in_vm "echo sim-key-000000000000 | predict-preopen secret PREDICT_API_KEY" >"$T/secret.log" 2>&1
check "录入密钥：不回显，只有 root 和服务账户能读" "! grep -q sim-key '$T/secret.log' && [ \"\$(in_vm 'stat -c %U:%G:%a:%s /etc/predict-preopen/secrets/PREDICT_API_KEY')\" = root:preopen:640:20 ]"
in_vm "predict-preopen check-config" >"$T/check.log" 2>&1; code=$?
check "check-config 读得到配置和密钥" "[ $code = 0 ]"
[ $code = 0 ] || cat "$T/check.log"
in_vm "systemctl start predict-preopen predict-preopen-health.timer"
check "启动，健康检查正常" "well 20"
one=$(pid)
check "不是 root 在跑，也没有任何特权" "[ \"\$(in_vm 'stat -c %U /proc/$one')\" = preopen ] && has 'grep -qE \"^CapEff:.0+\$\" /proc/$one/status && grep -qE \"^NoNewPrivs:.1\" /proc/$one/status && grep -qE \"^Seccomp:.2\" /proc/$one/status'"
check "崩溃不写转储，内存有上限" "has 'grep -qE \"^Max core file size +0 +0\" /proc/$one/limits' && [ \"\$(in_vm 'systemctl show -p MemoryMax --value predict-preopen')\" = 1572864000 ]"
check "进程参数和环境里没有密钥" "! has 'tr \"\\0\" \" \" </proc/$one/cmdline | grep -q sim-key || tr \"\\0\" \" \" </proc/$one/environ | grep -q sim-key'"
check "日志里没有密钥" "! has 'journalctl -u predict-preopen --no-pager | grep -q sim-key-0' && ! has 'grep -rq sim-key-0 /var/log/predict-preopen'"
check "账本和日志文件只有自己读得到" "[ -z \"\$(in_vm 'find /var/lib/predict-preopen /var/log/predict-preopen -type f -perm /077')\" ]"
code=$(echo '{"user":"admin","password":"console-password-1"}' | docker exec -i "$VM" curl -s -o /dev/null -w '%{http_code}' -H content-type:application/json -d @- http://127.0.0.1:8787/api/login)
check "控制台登录得上" "[ '$code' = 200 ]"
check "同一份账本开不了第二个" "! has 'timeout 10 runuser -u preopen -- /opt/predict-preopen/current/predict-preopen --env /etc/predict-preopen/preopen.env run'"
check "只听本机" "! has 'ss -Hltn | grep -v 127.0.0.1 | grep -q 8787'"
in_vm "bash /opt/predict-preopen/current/deploy/status.sh" >"$T/status.log" 2>&1
check "状态脚本：运行中、健康检查正常" "grep -q 健康检查正常 '$T/status.log'"
grade=$(in_vm "systemd-analyze security predict-preopen --no-pager 2>/dev/null | tail -1")
echo "   $grade"

echo "== 意外"
in_vm "kill -9 $one"
check "被杀掉：几秒内自动重启" "well 20 && [ \"\$(pid)\" != $one ]"
two=$(pid)
begin=$(date +%s)
in_vm "kill -STOP $two"
check "整个卡死：看门狗发现后重启（$((WAIT=130)) 秒内）" "until_true $WAIT '[ \$(systemctl show -p MainPID --value predict-preopen) != $two ]' && well 30"
echo "   用了 $(($(date +%s) - begin)) 秒"
in_vm "systemctl stop predict-preopen; systemctl start predict-preopen-health.service; systemctl start predict-preopen-health.service"
check "停了会被健康检查发现" "[ \"\$(in_vm 'cat /var/lib/predict-preopen/health.state')\" -ge 2 ]"
in_vm "systemctl start predict-preopen"
well 20
in_vm "systemctl start predict-preopen-health.service"
check "恢复后记录清零" "[ \"\$(in_vm 'cat /var/lib/predict-preopen/health.state')\" = 0 ]"

echo "== 升级和回滚"
first=$(in_vm "basename \$(readlink /opt/predict-preopen/current)")
in_vm "cp -a /root/a /root/b; bash /root/b/deploy/update.sh" >"$T/update.log" 2>&1; code=$?
second=$(in_vm "basename \$(readlink /opt/predict-preopen/current)")
check "升级成功，先备份了账本" "[ $code = 0 ] && [ '$first' != '$second' ] && well 5 && has 'ls /var/lib/predict-preopen/backups | grep -q before-update'"
[ $code = 0 ] || cat "$T/update.log"
# 坏版本：能回答 version 和 check-config，一运行就退出
in_vm "cp -a /root/a /root/c && rm /root/c/predict-preopen && chmod 755 /root /root/a && echo '# 坏版本的单元' >>/root/c/deploy/predict-preopen.service"
docker exec -i "$VM" bash -c "cat >/root/c/predict-preopen && chmod 755 /root/c/predict-preopen" <<'S'
#!/bin/sh
case "$*" in *run) exit 1 ;; *) exec /root/a/predict-preopen "$@" ;; esac
S
in_vm "bash /root/c/deploy/update.sh" >"$T/sum.log" 2>&1
check "校验和对不上的包不收" "grep -q 校验和对不上 '$T/sum.log'"
in_vm "cd /root/c && rm SHA256SUMS && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum >/tmp/sums && mv /tmp/sums SHA256SUMS"
in_vm "bash /root/c/deploy/update.sh" >"$T/bad.log" 2>&1; code=$?
check "起不来的版本：自动退回原来的，继续运行" "[ $code != 0 ] && [ \"\$(in_vm 'basename \$(readlink /opt/predict-preopen/current)')\" = '$second' ] && well 5"
check "服务单元也一起退回去了" "grep -q 退回 '$T/bad.log' && ! has 'grep -q 坏版本的单元 /etc/systemd/system/predict-preopen.service'"
in_vm "bash /opt/predict-preopen/current/deploy/rollback.sh $first" >"$T/rollback.log" 2>&1; code=$?
check "手动回滚" "[ $code = 0 ] && [ \"\$(in_vm 'basename \$(readlink /opt/predict-preopen/current)')\" = '$first' ] && well 5"
[ $code = 0 ] || cat "$T/rollback.log"

echo "== 备份和恢复"
file=$(in_vm "predict-preopen backup drill" | grep -oE '/var/lib/[^ ]+' | tail -1)
in_vm "systemctl stop predict-preopen && predict-preopen restore '$file'" >"$T/restore.log" 2>&1; code=$?
in_vm "systemctl start predict-preopen"
check "从备份恢复后能启动，文件还是服务账户的" "[ $code = 0 ] && well 20 && [ -z \"\$(in_vm 'find /var/lib/predict-preopen ! -user preopen')\" ]"
[ $code = 0 ] || cat "$T/restore.log"
check "恢复之后是暂停状态" "has 'runuser -u preopen -- grep -a -q . \$(predict-preopen ledger-path) && predict-preopen verify \$(predict-preopen ledger-path)' && grep -q 暂停 '$T/restore.log'"

echo "== 服务账户被人控制之后，借 root 的命令做不了别的事"
D=/var/lib/predict-preopen
in_vm "echo top-secret >/root/only-root && cp '$file' /root/private.sqlite3 && chmod 600 /root/only-root /root/private.sqlite3; stat -c %U:%G:%a /etc/shadow /etc/sudoers /root/only-root" >"$T/before"
in_vm "systemctl stop predict-preopen"
# 在自己的目录里到处放指向系统文件的链接，然后等管理员来恢复、安装、升级
in_vm "runuser -u preopen -- sh -c 'mv $D/backups $D/old-backups; ln -s /root $D/backups; ln -s /etc/shadow $D/preopen.dry.sqlite3.new; ln -s /etc/sudoers $D/x.sqlite3; ln -s /root/only-root $D/stolen.sqlite3; ln -s /root/private.sqlite3 $D/private.sqlite3'"
in_vm "predict-preopen restore '$D/stolen.sqlite3'; predict-preopen restore '$D/x.sqlite3'; predict-preopen restore '$D/private.sqlite3' && echo 恢复了别人的账本; bash /root/a/deploy/install.sh" >"$T/evil.log" 2>&1
check "系统文件的归属和权限没变" "in_vm 'stat -c %U:%G:%a /etc/shadow /etc/sudoers /root/only-root' | cmp -s - '$T/before'"
check "root 才能读的内容没有被带出来" "! grep -qE 'top-secret|恢复了别人的账本' '$T/evil.log' && ! has 'grep -rq top-secret $D /var/log/predict-preopen'"
in_vm "rm -f $D/backups $D/preopen.dry.sqlite3.new $D/x.sqlite3 $D/stolen.sqlite3 $D/private.sqlite3; mv $D/old-backups $D/backups; systemctl start predict-preopen"
check "清掉链接后照常启动" "well 20"

echo "== 断电重启"
# 直接杀掉，不给任何收尾的机会
docker kill -s KILL "$VM" >/dev/null && docker start "$VM" >/dev/null
booted
check "来电后自己起来了，账本是好的" "well 40 && has 'predict-preopen verify \$(predict-preopen ledger-path)'"
check "健康检查定时器也在" "has 'systemctl is-active predict-preopen-health.timer'"
bad=$(in_vm "journalctl -u predict-preopen --no-pager -b | grep -ciE 'permission denied|operation not permitted|权限|panick'")
check "加固没有挡住程序自己要做的事" "[ '$bad' = 0 ]"
[ "$bad" = 0 ] || in_vm "journalctl -u predict-preopen --no-pager -b | grep -iE 'permission denied|operation not permitted|权限|panick' | head -5"
[ $fail = 0 ] && echo "全部通过" || echo "有没通过的"
exit $fail
