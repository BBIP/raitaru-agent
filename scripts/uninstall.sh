#!/bin/sh
# Raitaru Agent 제거 스크립트
#
#   sudo sh uninstall.sh [--keep-config]
#
# 서비스·바이너리·전용 사용자·재전송 버퍼·설정(/etc/raitaru-agent, credential 포함)을 지운다.
# --keep-config면 /etc/raitaru-agent를 남긴다.
# 서버 쪽 credential 폐기와 이력 삭제는 웹 대시보드에서 서버를 삭제해야 한다.
set -eu

KEEP_CONFIG=0
while [ $# -gt 0 ]; do
  case "$1" in
    --keep-config) KEEP_CONFIG=1; shift ;;
    -h|--help) awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"; exit 0 ;;
    *) echo "알 수 없는 옵션: $1" >&2; exit 1 ;;
  esac
done

[ "$(id -u)" -eq 0 ] || { echo "uninstall.sh: root 권한이 필요합니다(sudo)." >&2; exit 1; }

if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  systemctl disable --now raitaru-agent 2>/dev/null || true
fi
rm -f /etc/systemd/system/raitaru-agent.service
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then
  systemctl daemon-reload
fi
rm -f /usr/local/bin/raitaru-agent
rm -rf /var/lib/raitaru-agent
if [ "$KEEP_CONFIG" -eq 0 ]; then
  rm -rf /etc/raitaru-agent
fi
if id raitaru-agent >/dev/null 2>&1; then
  if command -v userdel >/dev/null 2>&1; then DEL="userdel raitaru-agent"; else DEL="deluser --system raitaru-agent"; fi
  $DEL || echo "경고: 사용자 raitaru-agent를 지우지 못했습니다(남은 프로세스 확인 후 직접 지우세요)." >&2
fi
echo "제거 완료. 서버 목록에서도 이 서버를 삭제해 credential을 폐기하세요."
