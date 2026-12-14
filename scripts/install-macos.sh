#!/bin/bash
# xita·xitad 를 ~/.local/bin 에 설치하고 xitad 를 사용자 LaunchAgent 로 등록한다 (다시 실행하면 갱신).
#
#   scripts/install-macos.sh            설치 + 등록(또는 재시작)
#   scripts/install-macos.sh --no-daemon 바이너리만 설치
#   scripts/install-macos.sh --uninstall LaunchAgent 해제·plist 삭제 (바이너리·~/.xita 는 남긴다)
#
# API 키는 plist 에 넣지 않는다. $XITA_HOME/auth.toml (0600) 에 등록한다 (값은 화면에 안 보이게 입력):
#   xita auth set ZAI_API_KEY      확인: xita auth list
set -euo pipefail

LABEL="app.xita.xitad"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PREFIX="${XITA_PREFIX:-$HOME/.local}"
XITA_HOME="${XITA_HOME:-$HOME/.xita}"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
DOMAIN="gui/$(id -u)"
LISTEN="127.0.0.1:4317"

unload() {
	if launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1; then
		launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || launchctl bootout "$DOMAIN" "$PLIST"
	fi
	# bootout 은 기다리지 않고 돌아온다. 이전 job 이 다 내려가기 전에 bootstrap 하면 error 5 로 실패한다.
	for _ in $(seq 1 20); do
		launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 || return 0
		sleep 0.25
	done
}

if [[ "${1:-}" == "--uninstall" ]]; then
	unload
	rm -f "$PLIST"
	echo "xitad LaunchAgent 해제: $PLIST 삭제 (바이너리 $PREFIX/bin/xita·xitad 와 $XITA_HOME 은 그대로)"
	exit 0
fi

echo "› 빌드·설치 → $PREFIX/bin"
cargo install --quiet --locked --force --path "$ROOT/crates/xita-cli" --root "$PREFIX"
cargo install --quiet --locked --force --path "$ROOT/crates/xita-daemon" --root "$PREFIX"
case ":$PATH:" in *":$PREFIX/bin:"*) ;; *) echo "! $PREFIX/bin 이 PATH 에 없다. 셸 설정에 추가하라." ;; esac

# 서명: 서명이 고정돼야 macOS 권한(TCC) 허용이 빌드마다 초기화되지 않는다.
# 기본은 로컬 자체 서명 인증서 "Xita Local". Apple Developer ID 를 쓰려면 XITA_SIGN_IDENTITY 로 바꾼다.
IDENTITY="${XITA_SIGN_IDENTITY:-Xita Local}"
sign() {
	codesign --force --timestamp=none -s "$IDENTITY" -i "$2" "$1" &
	local pid=$!
	for _ in $(seq 1 120); do
		if ! kill -0 "$pid" 2>/dev/null; then
			wait "$pid"
			return $?
		fi
		sleep 0.5
	done
	kill "$pid" 2>/dev/null || true
	echo "! 서명 대기 60초 초과: 키체인 창에서 '항상 허용'을 누른 뒤 다시 실행하라." >&2
	return 1
}
if security find-identity -p codesigning | grep -q "\"$IDENTITY\""; then
	echo "› 서명 ($IDENTITY)"
	sign "$PREFIX/bin/xita" app.xita.cli
	sign "$PREFIX/bin/xitad" app.xita.xitad
else
	echo "! 서명 인증서 '$IDENTITY' 가 없어 서명하지 않는다 (권한이 빌드마다 초기화될 수 있다)."
fi

[[ "${1:-}" == "--no-daemon" ]] && exit 0

echo "› LaunchAgent → $PLIST"
mkdir -p "$XITA_HOME/logs" "$(dirname "$PLIST")"
XITA_HOME="$XITA_HOME" "$PREFIX/bin/xitad" plist >"$PLIST.tmp"
plutil -lint "$PLIST.tmp" >/dev/null
mv "$PLIST.tmp" "$PLIST"
unload
if ! launchctl bootstrap "$DOMAIN" "$PLIST" 2>/dev/null; then
	sleep 1
	launchctl bootstrap "$DOMAIN" "$PLIST"
fi

for _ in $(seq 1 20); do
	if curl -fsS "http://$LISTEN/health" >/dev/null 2>&1; then
		echo "✓ xitad 실행 중: http://$LISTEN ($(curl -fsS "http://$LISTEN/health"))"
		exit 0
	fi
	sleep 0.5
done
echo "✗ xitad 가 응답하지 않는다. 로그: $XITA_HOME/logs/xitad.err.log" >&2
tail -n 20 "$XITA_HOME/logs/xitad.err.log" >&2 || true
exit 1
