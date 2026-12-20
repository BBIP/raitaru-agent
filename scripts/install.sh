#!/bin/sh
# Raitaru Agent 설치 스크립트
#
#   curl -fsSL <배포 주소>/install.sh | sudo sh -s -- --server-url https://api.example.com --token <등록 토큰>
#   sudo sh install.sh --server-url <URL> --token <등록 토큰> [--download-base <URL>] [--force] [--allow-downgrade]
#   sudo sh install.sh                      # 업데이트: 기존 설정(서버 주소 등)을 그대로 쓴다
#   sudo sh install.sh --server-url <URL> --binary ./raitaru-agent --sha256 <64자 hex> [--token ...]
#
#   바이너리: 기본은 --download-base에서 raitaru-agent-<arch>와 SHA256SUMS를 받아 체크섬을 확인한다.
#     그 전에 SHA256SUMS의 서명(SHA256SUMS.minisig)을 아래 MINISIGN_PUBKEY로 확인한다. minisign이 필요하다.
#     서명에 적힌 버전이 설치된 Agent보다 낮으면 멈춘다(옛 릴리스를 다시 올려 되돌리는 공격 방지).
#     일부러 낮은 버전으로 바꿀 때만 --allow-downgrade를 붙인다.
#     --binary <파일> 또는 --url <주소>를 주면 --sha256 <64자 hex>가 필요하다.
#   --token: 웹 대시보드에서 받은 일회용 등록 토큰. 서비스 사용자로 `raitaru-agent enroll`을 실행해
#     credential을 만든다. credential이 이미 있으면 실패한다(--force면 다시 등록해 덮어씀).
#   (개발용) --dev-token <토큰> 또는 환경 변수 RAITARU_DEV_TOKEN, --credential-file <파일>.
#   체크섬이 맞지 않거나 등록에 실패하면 기존 설치를 바꾸지 않고 끝낸다.
#
# 하는 일:
#   1. 바이너리 SHA-256 확인 → /usr/local/bin/raitaru-agent
#   2. 로그인 불가 시스템 사용자 raitaru-agent 생성(root로 상시 실행하지 않음)
#   3. /etc/raitaru-agent/agent.env(0640 root:raitaru-agent), credential(0600 raitaru-agent)
#      agent.env에 직접 넣은 다른 설정은 업데이트해도 남는다.
#   4. systemd unit 설치·시작. 재전송 버퍼는 /var/lib/raitaru-agent(StateDirectory)
#
# 참고: --sha256을 직접 주면 서명은 확인하지 않는다. 그 값은 실행하는 사람이 확인한 것으로 본다.
set -eu

BIN_DST=/usr/local/bin/raitaru-agent
CONF_DIR=/etc/raitaru-agent
UNIT=/etc/systemd/system/raitaru-agent.service
SVC_USER=raitaru-agent

# 기본 배포 위치: 이 저장소(raitaru-agent)의 최신 GitHub 릴리스. 이전 주소(OCI Object Storage
# .../b/raitaru-releases/o/latest)에도 같은 파일을 올리므로 --download-base로 쓸 수 있다.
DEFAULT_DOWNLOAD_BASE="https://github.com/BBIP/raitaru-agent/releases/latest/download"
# 릴리스 서명 공개 키(minisign). 릴리스 CI도 이 값으로 서명을 다시 확인한다.
MINISIGN_PUBKEY="RWQYrX4mfLqjhW9Yh2psIdn82HhXvn9Uce9tIJztzj2Vk01GKFNcAsg9"

BINARY=""; URL=""; SHA256=""; SERVER_URL=""; CRED_SRC=""; TOKEN=""; FORCE=0; ALLOW_DOWNGRADE=0
DOWNLOAD_BASE="$DEFAULT_DOWNLOAD_BASE"
DEV_TOKEN="${RAITARU_DEV_TOKEN:-}"

die() { echo "install.sh: $*" >&2; exit 1; }
usage() {
  # 파이프(curl | sh)로 실행하면 $0이 파일이 아니다.
  # 2번째 줄부터 첫 주석 블록 끝까지 출력한다.
  if [ -f "$0" ]; then awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"
  else echo "사용법: sh install.sh --server-url <URL> --token <등록 토큰> [--download-base <URL>] [--force]"; fi
  exit "${1:-0}"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --binary) BINARY="${2:?}"; shift 2 ;;
    --url) URL="${2:?}"; shift 2 ;;
    --sha256) SHA256="${2:?}"; shift 2 ;;
    --server-url) SERVER_URL="${2:?}"; shift 2 ;;
    --dev-token) DEV_TOKEN="${2:?}"; shift 2 ;;
    --credential-file) CRED_SRC="${2:?}"; shift 2 ;;
    --token) TOKEN="${2:?}"; shift 2 ;;
    --download-base) DOWNLOAD_BASE="${2:?}"; shift 2 ;;
    --force) FORCE=1; shift ;;
    --allow-downgrade) ALLOW_DOWNGRADE=1; shift ;;
    -h|--help) usage 0 ;;
    *) echo "알 수 없는 옵션: $1" >&2; usage 1 ;;
  esac
done

[ "$(id -u)" -eq 0 ] || die "root 권한이 필요합니다(sudo)."
# 업데이트: --server-url이 없으면 기존 설정의 값을 쓴다.
if [ -z "$SERVER_URL" ] && [ -f "$CONF_DIR/agent.env" ]; then
  SERVER_URL="$(sed -n 's/^RAITARU_SERVER_URL=//p' "$CONF_DIR/agent.env" | tail -n 1)"
fi
[ "$(uname -s)" = Linux ] || die "Linux 전용입니다."
ARCH="$(uname -m)"
case "$ARCH" in x86_64|aarch64) ;; *) die "지원하지 않는 아키텍처: $ARCH" ;; esac
[ -n "$SERVER_URL" ] || die "--server-url이 필요합니다."
case "$SERVER_URL" in https://*) ;; *) die "--server-url은 https://로 시작해야 합니다(http는 쓸 수 없음)." ;; esac
# 값은 agent.env와 su -c 명령에 들어가므로 따옴표·공백·$·역슬래시를 막는다.
case "$SERVER_URL" in *[[:space:]]*|*\"*|*\'*|*\$*|*\\*) die "--server-url에 쓸 수 없는 문자가 있습니다." ;; esac
case "$DEV_TOKEN" in *[[:space:]]*|*\"*|*\$*|*\\*) die "토큰에 쓸 수 없는 문자가 있습니다." ;; esac
case "$TOKEN" in *[[:space:]]*|*\"*|*\'*|*\$*|*\\*) die "--token에 쓸 수 없는 문자가 있습니다. 설치 명령을 그대로 복사했는지 확인하세요." ;; esac
[ -z "$TOKEN" ] || [ -z "$CRED_SRC" ] || die "--token과 --credential-file은 함께 쓸 수 없습니다."
if [ -n "$BINARY" ] || [ -n "$URL" ]; then
  echo "$SHA256" | grep -Eq '^[0-9a-fA-F]{64}$' || die "--binary/--url에는 --sha256 <64자 hex>가 필요합니다."
fi
command -v sha256sum >/dev/null 2>&1 || die "sha256sum이 없습니다(coreutils)."
# 배포 위치에서 받을 때는 서명을 반드시 확인한다. 아무것도 바꾸기 전에 확인한다.
if [ -z "$BINARY" ] && [ -z "$URL" ] && [ -z "$SHA256" ] && ! command -v minisign >/dev/null 2>&1; then
  echo "install.sh: minisign이 없어 릴리스 서명을 확인할 수 없습니다. 아무것도 설치하지 않았습니다." >&2
  echo "  먼저 설치하세요: Debian/Ubuntu: apt-get install -y minisign" >&2
  echo "                   Fedora·RHEL(EPEL): dnf install -y minisign / Alpine: apk add minisign" >&2
  echo "  패키지가 없으면: https://github.com/jedisct1/minisign/releases" >&2
  exit 1
fi
# Agent는 시스템 CA 인증서로 서버 TLS를 검증한다. 없으면 등록도 전송도 하지 못한다.
CA_OK=0
for f in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt /etc/ssl/ca-bundle.pem /etc/ssl/cert.pem; do
  [ -s "$f" ] && CA_OK=1
done
if [ "$CA_OK" -eq 0 ]; then
  echo "install.sh: 시스템 CA 인증서가 없습니다. 아무것도 설치하지 않았습니다." >&2
  echo "  먼저 설치하세요: Debian/Ubuntu: apt-get install -y ca-certificates" >&2
  echo "                   RHEL/Fedora: dnf install -y ca-certificates / Alpine: apk add ca-certificates" >&2
  exit 1
fi
# 등록은 일회용 토큰을 쓰므로, 이미 등록된 서버면 아무것도 바꾸기 전에 멈춘다.
if [ -n "$TOKEN" ] && [ -e "$CONF_DIR/credential" ] && [ "$FORCE" -ne 1 ]; then
  die "이미 등록된 서버입니다($CONF_DIR/credential). 업데이트만 하려면 --token 없이, 다시 등록하려면 --force를 붙이세요."
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT INT TERM

# 버전 $1이 $2보다 낮으면 참. 점으로 나눈 숫자를 앞에서부터 비교한다(1.2.10 > 1.2.9).
ver_lt() {
  awk -v a="$1" -v b="$2" 'BEGIN {
    na = split(a, x, "."); nb = split(b, y, "."); n = na > nb ? na : nb
    for (i = 1; i <= n; i++) { p = x[i] + 0; q = y[i] + 0; if (p < q) exit 0; if (p > q) exit 1 }
    exit 1 }'
}

fetch() {
  command -v curl >/dev/null 2>&1 || die "curl이 없습니다."
  curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1" || die "다운로드 실패: $1"
}

# 1. 바이너리 확보와 체크섬 확인
if [ -n "$URL" ]; then
  case "$URL" in https://*) ;; *) die "--url은 https만 허용합니다." ;; esac
  fetch "$URL" "$TMP/raitaru-agent"
elif [ -n "$BINARY" ]; then
  [ -f "$BINARY" ] || die "바이너리가 없습니다: $BINARY"
  cp "$BINARY" "$TMP/raitaru-agent"
else
  DOWNLOAD_BASE="${DOWNLOAD_BASE%/}"
  case "$DOWNLOAD_BASE" in https://*) ;; *) die "--download-base는 https만 허용합니다." ;; esac
  NAME="raitaru-agent-$ARCH"
  fetch "$DOWNLOAD_BASE/$NAME" "$TMP/raitaru-agent"
  if [ -z "$SHA256" ]; then
    fetch "$DOWNLOAD_BASE/SHA256SUMS" "$TMP/SHA256SUMS"
    fetch "$DOWNLOAD_BASE/SHA256SUMS.minisig" "$TMP/SHA256SUMS.minisig"
    minisign -Vq -P "$MINISIGN_PUBKEY" -m "$TMP/SHA256SUMS" -x "$TMP/SHA256SUMS.minisig" \
      || die "SHA256SUMS 서명이 맞지 않습니다. 설치하지 않습니다."
    echo "서명 확인: SHA256SUMS (minisign)"
    # 서명이 보증하는 trusted comment("raitaru-agent <버전>")로 버전을 알아낸다.
    NEW_VER="$(sed -n 's/^trusted comment: raitaru-agent \([0-9][0-9A-Za-z.+-]*\)$/\1/p' "$TMP/SHA256SUMS.minisig" | head -n 1)"
    [ -n "$NEW_VER" ] || die "서명에 버전이 없습니다. 설치하지 않습니다."
    OLD_VER=""
    if [ -x "$BIN_DST" ]; then
      OLD_VER="$("$BIN_DST" --version 2>/dev/null | sed -n 's/^raitaru-agent \([0-9][0-9A-Za-z.+-]*\)$/\1/p')" || OLD_VER=""
    fi
    if [ -n "$OLD_VER" ] && ver_lt "$NEW_VER" "$OLD_VER"; then
      [ "$ALLOW_DOWNGRADE" -eq 1 ] || die "받은 릴리스($NEW_VER)가 설치된 버전($OLD_VER)보다 낮습니다. 배포 위치가 바뀌었을 수 있어 설치하지 않습니다. 일부러 낮추려면 --allow-downgrade를 붙이세요."
      echo "경고: $OLD_VER → $NEW_VER 로 낮춥니다(--allow-downgrade)." >&2
    fi
    echo "릴리스 버전: $NEW_VER${OLD_VER:+ (설치된 버전 $OLD_VER)}"
    # sha256sum 형식: "<hex>  <이름>"(바이너리 모드면 이름 앞에 *)
    SHA256="$(awk -v n="$NAME" '$2 == n || $2 == "*" n { print $1; exit }' "$TMP/SHA256SUMS")"
  fi
  echo "$SHA256" | grep -Eq '^[0-9a-fA-F]{64}$' || die "SHA256SUMS에 $NAME 체크섬이 없습니다."
fi
ACTUAL="$(sha256sum "$TMP/raitaru-agent" | cut -d' ' -f1)"
EXPECTED="$(echo "$SHA256" | tr 'A-F' 'a-f')"
[ "$ACTUAL" = "$EXPECTED" ] || die "체크섬 불일치(기대 $EXPECTED, 실제 $ACTUAL). 설치하지 않습니다."
echo "체크섬 확인: $ACTUAL"

# 2. 전용 사용자
if ! id "$SVC_USER" >/dev/null 2>&1; then
  NOLOGIN="$(command -v nologin || echo /usr/sbin/nologin)"
  if command -v useradd >/dev/null 2>&1; then
    useradd --system --no-create-home --home-dir /nonexistent --shell "$NOLOGIN" "$SVC_USER"
  elif adduser --system --no-create-home --disabled-login --group "$SVC_USER" 2>/dev/null; then
    :
  else
    # BusyBox(adduser·addgroup 짧은 옵션)
    addgroup -S "$SVC_USER"
    adduser -S -D -H -G "$SVC_USER" -s "$NOLOGIN" "$SVC_USER"
  fi
  echo "사용자 생성: $SVC_USER"
fi

# 3. 등록: 기존 설치를 바꾸기 전에 한다. 실패하면 실행 중인 Agent와 설정은 그대로 남는다.
#    새 바이너리를 서비스 사용자 권한으로 실행하고, 결과는 임시 디렉터리에 받은 뒤 옮긴다.
#    토큰은 명령줄 인자(ps에 보임) 대신 환경 변수로 넘긴다.
chmod 0711 "$TMP"
chmod 0755 "$TMP/raitaru-agent"
if [ -n "$TOKEN" ]; then
  install -d -m 0700 -o "$SVC_USER" -g "$SVC_USER" "$TMP/enroll"
  ENROLL_CRED="$TMP/enroll/credential"
  NEW_BIN="$TMP/raitaru-agent"
  ENROLL_FAIL=0
  if command -v runuser >/dev/null 2>&1; then
    RAITARU_ENROLL_TOKEN="$TOKEN" runuser -u "$SVC_USER" -- "$NEW_BIN" enroll --server-url "$SERVER_URL" --credential-file "$ENROLL_CRED" || ENROLL_FAIL=1
  elif command -v setpriv >/dev/null 2>&1; then
    RAITARU_ENROLL_TOKEN="$TOKEN" setpriv --reuid "$SVC_USER" --regid "$SVC_USER" --init-groups -- \
      "$NEW_BIN" enroll --server-url "$SERVER_URL" --credential-file "$ENROLL_CRED" || ENROLL_FAIL=1
  else
    # 값은 위에서 따옴표·공백·$·역슬래시를 막았다. su는 환경 변수를 넘긴다(- 없이 실행).
    RAITARU_ENROLL_TOKEN="$TOKEN" su -s /bin/sh "$SVC_USER" -c "'$NEW_BIN' enroll --server-url '$SERVER_URL' --credential-file '$ENROLL_CRED'" || ENROLL_FAIL=1
  fi
  [ "$ENROLL_FAIL" -eq 0 ] || die "등록에 실패했습니다(원인은 위 메시지). 기존 설치는 바꾸지 않았습니다."
  # 서비스 사용자가 쓸 수 있는 디렉터리의 파일이므로 일반 파일인지 확인한 뒤 옮긴다.
  [ -f "$ENROLL_CRED" ] && [ ! -L "$ENROLL_CRED" ] || die "등록 결과 파일이 올바르지 않습니다: $ENROLL_CRED"
fi

# 4. 실행 중이면 멈춘 뒤 바꾼다.
HAS_SYSTEMD=0
if [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1; then HAS_SYSTEMD=1; fi
if [ "$HAS_SYSTEMD" -eq 1 ]; then systemctl stop raitaru-agent 2>/dev/null || true; fi

install -m 0755 -o root -g root "$TMP/raitaru-agent" "$BIN_DST"

# 5. 설정과 credential. 기존 agent.env에서 install.sh가 관리하는 줄만 바꾸고 나머지는 남긴다.
install -d -m 0750 -o root -g "$SVC_USER" "$CONF_DIR"
umask 077
MANAGED='^(# raitaru-agent 설정 |RAITARU_SERVER_URL=|RAITARU_CREDENTIAL_FILE=|RAITARU_BUFFER_PATH=)'
if [ -n "$DEV_TOKEN" ]; then MANAGED="$MANAGED|^(# 개발용 고정 토큰|RAITARU_DEV_TOKEN=)"; fi
{
  echo "# raitaru-agent 설정 (install.sh가 만듦). 바꾼 뒤: systemctl restart raitaru-agent"
  echo "RAITARU_SERVER_URL=$SERVER_URL"
  echo "RAITARU_CREDENTIAL_FILE=$CONF_DIR/credential"
  echo "RAITARU_BUFFER_PATH=/var/lib/raitaru-agent/buffer.jsonl"
  if [ -n "$DEV_TOKEN" ]; then echo "# 개발용 고정 토큰(운영에서는 credential을 쓴다)"; echo "RAITARU_DEV_TOKEN=$DEV_TOKEN"; fi
  if [ -f "$CONF_DIR/agent.env" ]; then grep -vE "$MANAGED" "$CONF_DIR/agent.env" || true; fi
} > "$TMP/agent.env"
install -m 0640 -o root -g "$SVC_USER" "$TMP/agent.env" "$CONF_DIR/agent.env"
if [ -n "$CRED_SRC" ]; then
  [ -f "$CRED_SRC" ] || die "credential 파일이 없습니다: $CRED_SRC"
  install -m 0600 -o "$SVC_USER" -g "$SVC_USER" "$CRED_SRC" "$CONF_DIR/credential"
  echo "credential 설치: $CONF_DIR/credential (0600)"
fi
umask 022
if [ -n "$TOKEN" ]; then
  install -m 0600 -o "$SVC_USER" -g "$SVC_USER" "$ENROLL_CRED" "$CONF_DIR/credential"
  echo "credential 저장: $CONF_DIR/credential (0600 $SVC_USER)"
elif [ ! -s "$CONF_DIR/credential" ] && [ -z "$DEV_TOKEN" ]; then
  echo "경고: credential이 없습니다. --token <등록 토큰>으로 다시 실행해야 전송할 수 있습니다." >&2
fi

# 6. systemd unit(systemd가 없는 환경에서도 파일은 남긴다)
mkdir -p "$(dirname "$UNIT")"
cat > "$UNIT" <<'UNIT_EOF'
[Unit]
Description=Raitaru monitoring agent
Documentation=https://github.com/BBIP/raitaru-agent
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=raitaru-agent
Group=raitaru-agent
EnvironmentFile=/etc/raitaru-agent/agent.env
ExecStart=/usr/local/bin/raitaru-agent
Restart=always
RestartSec=10
# 종료 신호를 받으면 남은 창을 버퍼 파일에 넘기고 끝낸다.
KillSignal=SIGTERM
TimeoutStopSec=30
StateDirectory=raitaru-agent
StateDirectoryMode=0700
# 권한 최소화. GPU(/dev/nvidia*)를 읽어야 하므로 PrivateDevices는 쓰지 않는다.
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictSUIDSGID=yes
LockPersonality=yes
CapabilityBoundingSet=
AmbientCapabilities=
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK
MemoryMax=128M

[Install]
WantedBy=multi-user.target
UNIT_EOF
chmod 0644 "$UNIT"

if [ "$HAS_SYSTEMD" -eq 1 ]; then
  systemctl daemon-reload
  systemctl enable --now raitaru-agent
  echo "설치 완료. 상태: systemctl status raitaru-agent / 로그: journalctl -u raitaru-agent -f"
else
  echo "경고: systemd가 없어 서비스를 시작하지 않았습니다. 파일만 설치했습니다." >&2
fi
