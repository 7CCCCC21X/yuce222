# shellcheck shell=bash disable=SC2034
# 各脚本共用的路径和小函数。只被 source，不单独运行。

APP=predict-preopen
RUN_USER=preopen
# 测试脚本时把整套目录放到临时目录下；正常使用不要设
ROOT=${DEPLOY_ROOT:-}
HOME_DIR=$ROOT/opt/$APP
ETC=$ROOT/etc/$APP
ENV_FILE=$ETC/preopen.env
DATA=$ROOT/var/lib/$APP
LOGS=$ROOT/var/log/$APP
UNITS=$ROOT/etc/systemd/system
WRAPPER=$ROOT/usr/local/bin/$APP
KEEP_RELEASES=5

say() { printf '%s\n' "$*"; }
ok() { printf '✅ %s\n' "$*"; }
warn() { printf '⚠️  %s\n' "$*"; }
die() { printf '❌ %s\n' "$*" >&2; exit 1; }

need_root() {
  if [ "$(id -u)" != 0 ]; then
    die "要用 root 运行：sudo $0 $*"
  fi
}

# 解开的安装包目录（脚本所在目录的上一层）
package_dir() { cd "$(dirname "${BASH_SOURCE[1]}")/.." && pwd; }

# 同一时间只允许一个安装、升级、回滚
one_at_a_time() {
  mkdir -p "$HOME_DIR"
  exec 9>"$HOME_DIR/.deploy.lock"
  flock -n 9 || die "另一个安装、升级或回滚正在进行"
}

# 以服务账户、用服务的配置运行一个版本的程序
as_service() {
  local bin=$1
  shift
  if [ -n "$ROOT" ]; then
    "$bin" --env "$ENV_FILE" "$@"
  else
    runuser -u "$RUN_USER" -- "$bin" --env "$ENV_FILE" "$@"
  fi
}

# 控制台地址；off = 没开
bind_of() { local b; b=$(setting WEB_BIND); printf '%s' "${b:-127.0.0.1:8787}"; }
healthy() { [ "$(curl -fsS --max-time 5 -H "Host: localhost" "http://$(bind_of)/healthz" 2>/dev/null)" = ok ]; }

setting() { sed -n "s/^[[:space:]]*$1=//p" "$ENV_FILE" 2>/dev/null | tail -1 | sed 's/[[:space:]]#.*$//' | tr -d "\"'" | sed 's/[[:space:]]*$//'; }

# 没有这个链接时输出空，不算出错
release_of() { if [ -L "$HOME_DIR/$1" ]; then basename "$(readlink "$HOME_DIR/$1")"; fi; }
current_release() { release_of current; }
previous_release() { release_of previous; }

# 检查包：校验和对得上，程序能在这台机器上跑
check_package() {
  local pkg=$1
  [ -x "$pkg/$APP" ] || die "$pkg 里没有可执行的 $APP：请用 deploy/package.sh 打的包"
  [ -f "$pkg/SHA256SUMS" ] || die "$pkg 里没有 SHA256SUMS：请用 deploy/package.sh 打的包"
  (cd "$pkg" && sha256sum --quiet -c SHA256SUMS) || die "包里的文件和校验和对不上：重新上传"
  "$pkg/$APP" version >/dev/null 2>&1 || die "程序在这台机器上跑不起来（CPU 架构或系统版本不对）：$("$pkg/$APP" version 2>&1 | head -2)"
}

# 把包放进 releases，输出版本目录名
put_release() {
  local pkg=$1 name dir
  name=$("$pkg/$APP" version)-$(date -u +%Y%m%d-%H%M%S)
  dir=$HOME_DIR/releases/$name
  mkdir -p "$dir"
  cp -R "$pkg/$APP" "$pkg/deploy" "$dir/"
  if [ -d "$pkg/docs" ]; then cp -R "$pkg/docs" "$dir/"; fi
  chmod -R go-w "$dir"
  chmod 755 "$dir/$APP"
  printf '%s' "$name"
}

# 原子地切换当前版本；旧的记成 previous
switch_to() {
  local name=$1 old
  [ -x "$HOME_DIR/releases/$name/$APP" ] || die "没有这个版本：$name"
  old=$(current_release)
  if [ -n "$old" ] && [ "$old" != "$name" ]; then
    ln -sfn "releases/$old" "$HOME_DIR/previous.new" && mv -Tf "$HOME_DIR/previous.new" "$HOME_DIR/previous"
  fi
  ln -sfn "releases/$name" "$HOME_DIR/current.new" && mv -Tf "$HOME_DIR/current.new" "$HOME_DIR/current"
}

# 服务账户能在自己的目录里放符号链接：root 建目录、改权限之前先确认不是链接
real_dir() {
  local d
  for d in "$@"; do
    if [ -L "$d" ] || { [ -e "$d" ] && [ ! -d "$d" ]; }; then
      die "$d 不是普通目录（是符号链接或文件），没有动它：先看清楚是谁放的"
    fi
  done
}

put_units() {
  local from=$1
  install -d "$UNITS"
  install -m 644 "$from/$APP.service" "$from/$APP-health.service" "$from/$APP-health.timer" "$UNITS/"
  systemctl daemon-reload
}

# 重启只要一两秒，但要避开到点撤单：离下一次撤单 45 秒以上才动手，最多等 10 分钟
wait_quiet() {
  local left n=0
  while [ $n -lt 120 ]; do
    left=$(as_service "$HOME_DIR/current/$APP" next-cancel 2>/dev/null || echo -1)
    if [ "$left" -lt 0 ] || [ "$left" -ge 45 ]; then
      return 0
    fi
    if [ $n = 0 ]; then say "离下一次到点撤单只有 $left 秒，等它撤完再重启……"; fi
    sleep 5
    n=$((n + 1))
  done
  warn "等了 10 分钟都没有空档，直接继续（挂单都带签名到期时间，重启后会接着撤）"
}

# 重启并确认真的起来了
restart_and_check() {
  local n=0 seen=0
  systemctl restart "$APP" || return 1
  while [ $n -lt 40 ]; do
    if ! systemctl is-active --quiet "$APP"; then
      return 1
    fi
    if [ "$(bind_of)" = off ] || healthy; then
      seen=$((seen + 1))
      # 连着 5 次都正常才算数：刚起来就崩的不算
      if [ $seen -ge 5 ]; then
        return 0
      fi
    else
      seen=0
    fi
    sleep 1
    n=$((n + 1))
  done
  return 1
}

prune_releases() {
  local keep name n=0
  keep=" $(current_release) $(previous_release) "
  # 版本目录名都是脚本自己起的，没有空格
  # shellcheck disable=SC2045
  for name in $(ls -1t "$HOME_DIR/releases"); do
    n=$((n + 1))
    if [ $n -gt $KEEP_RELEASES ] && [ "${keep/ $name /}" = "$keep" ]; then
      rm -rf "${HOME_DIR:?}/releases/$name"
    fi
  done
}
