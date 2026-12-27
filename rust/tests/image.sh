#!/usr/bin/env bash
# 镜像冒烟测试：rust/tests/image.sh <镜像> [linux/amd64|linux/arm64]
# 不联网，只确认程序在镜像里起得来、权限对、健康检查有效、停得干净。
set -euo pipefail
image=$1 platform=${2:-linux/amd64}
name=upilot-smoke-$$
tmp=$(mktemp -d)
trap 'docker rm -fv $name >/dev/null 2>&1 || true; rm -rf "$tmp"' EXIT
fail() { echo "✗ $1"; docker logs $name 2>&1 | tail -30; exit 1; }

mkdir "$tmp/剧" && printf content > "$tmp/剧/a.mkv"
chmod -R a+rX "$tmp"
# 媒体目录只读挂载，与试跑的 compose 一致；/config 用镜像自带的空目录
docker run -d --name $name --platform "$platform" --network none -v "$tmp:/media/source:ro" "$image" >/dev/null

for _ in $(seq 60); do
  docker exec $name upilot-mini healthcheck >/dev/null 2>&1 && break
  [ "$(docker inspect -f '{{.State.Running}}' $name)" = true ] || fail "容器自己退出了"
  sleep 1
done
docker exec $name upilot-mini healthcheck || fail "健康检查一直不通过"
[ "$(docker exec $name id -u)" = 1000 ] || fail "不是用 uid 1000 运行"
[ "$(docker exec $name stat -c %a /config/config.yaml)" = 600 ] || fail "配置文件别的用户能读"
[ "$(docker exec $name date +%z)" = +0800 ] || fail "时区不对"
[ "$(docker exec $name uname -m)" = "$([ "$platform" = linux/arm64 ] && echo aarch64 || echo x86_64)" ] || fail "架构不对"
docker exec $name sh -c 'cd /usr/share/doc/upilot-mini && grep -q "GNU GENERAL PUBLIC LICENSE" LICENSE && test -s THIRD-PARTY.txt' || fail "没有附许可证"
for _ in $(seq 60); do
  docker logs $name 2>&1 | grep -q "a.mkv" && break
  sleep 1
done
docker logs $name 2>&1 | grep -q "a.mkv" || fail "没扫到文件"

docker stop -t 10 $name >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' $name)" = 0 ] || fail "没有正常退出"
echo "✓ $image（$platform）"
