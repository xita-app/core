#!/bin/sh
# xita·xitad 를 GitHub Release 에서 받아 설치한다 — macOS(Apple Silicon)·리눅스(arm64·amd64) 공통, POSIX sh.
#
#   curl -fsSL <이 파일 주소> | sh                  안정 릴리스
#   curl -fsSL <이 파일 주소> | sh -s -- --beta     베타까지 가장 새 것
#   sh install.sh --version v0.3.0-beta.14 --prefix /usr/local
#   sh install.sh --from ./dist                     미리 받은 파일(xita-<os>-<arch>.tar.gz 와 .sha256)로
#
# 받는 방법은 차례로: gh(로그인돼 있으면) → GH_TOKEN·GITHUB_TOKEN 을 붙인 curl → 그냥 curl(공개 저장소).
# sha256 을 확인한 뒤 <prefix>/bin(기본 ~/.local/bin) 의 xita·xitad 를 바꾼다. 설정(~/.xita)·데몬 등록은 건드리지 않는다.
# 저장소는 XITA_REPO(기본 xita-app/core), 설치 위치는 XITA_PREFIX 로도 바꾼다.
#
# 변경 전 정책: 설치는 macOS brew cask 나 소스 빌드(install-macos.sh)뿐이었다.
# 변경 후 정책: 이 스크립트 하나로 macOS·리눅스에 릴리스 바이너리를 설치·갱신한다 (curl 한 줄).
# 변경 이유: 모든 OS 에서 curl 같은 공통 방식으로 설치하게 (소유자 2026-11-15).
# 영향 범위: <prefix>/bin/xita·xitad 만. 받은 파일은 임시 폴더에서 지운다.
set -eu

REPO="${XITA_REPO:-xita-app/core}"
PREFIX="${XITA_PREFIX:-$HOME/.local}"
CHANNEL=stable
TAG=""
FROM=""

say() { printf '%s\n' "$*"; }
die() {
	printf '✗ %s\n' "$*" >&2
	exit 1
}
has() { command -v "$1" >/dev/null 2>&1; }
usage() {
	cat <<'EOF'
xita 설치 (macOS Apple Silicon · 리눅스 arm64/amd64)

  curl -fsSL <install.sh 주소> | sh [-s -- 옵션]

  --beta           베타까지 가장 새 릴리스 (기본: 안정)
  --version TAG    이 릴리스 (예: v0.3.0-beta.14)
  --prefix DIR     설치 위치 DIR/bin (기본 ~/.local, XITA_PREFIX)
  --from DIR       DIR 의 xita-<os>-<arch>.tar.gz(+.sha256)로 설치 (받지 않는다)

비공개 저장소면 gh auth login 하거나 GH_TOKEN 을 넣는다. 저장소: XITA_REPO (기본 xita-app/core)
EOF
}

while [ $# -gt 0 ]; do
	case "$1" in
	--beta) CHANNEL=beta ;;
	--version)
		[ $# -ge 2 ] || die "--version 뒤에 태그를 적는다 (예: v0.3.0)"
		TAG="$2"
		shift
		;;
	--prefix)
		[ $# -ge 2 ] || die "--prefix 뒤에 폴더를 적는다"
		PREFIX="$2"
		shift
		;;
	--from)
		[ $# -ge 2 ] || die "--from 뒤에 폴더를 적는다"
		FROM="$2"
		shift
		;;
	-h | --help)
		usage
		exit 0
		;;
	*) die "모르는 옵션: $1 (--help)" ;;
	esac
	shift
done
case "$TAG" in "" | v*) ;; *) TAG="v$TAG" ;; esac

# 이 OS·CPU 의 릴리스 파일 (release.sh·xita update 와 같은 이름)
OS="$(uname -s)"
ARCH="$(uname -m)"
# Apple Silicon 에서 Rosetta 로 띄운 셸은 x86_64 로 보인다
if [ "$OS/$ARCH" = Darwin/x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then ARCH=arm64; fi
case "$OS/$ARCH" in
Darwin/arm64) ASSET=xita-macos-arm64.tar.gz ;;
Linux/aarch64 | Linux/arm64) ASSET=xita-linux-arm64.tar.gz ;;
Linux/x86_64 | Linux/amd64) ASSET=xita-linux-amd64.tar.gz ;;
*) die "이 OS·CPU 용 릴리스가 없다: $OS $ARCH (macOS Apple Silicon, 리눅스 arm64·amd64)" ;;
esac

has tar || die "tar 가 필요하다"
if has sha256sum; then
	SUM="sha256sum -c"
elif has shasum; then
	SUM="shasum -a 256 -c"
else
	die "sha256sum 또는 shasum 이 필요하다"
fi

TMP="$(mktemp -d 2>/dev/null || mktemp -d -t xita)"
trap 'rm -rf "$TMP"' EXIT
trap 'exit 1' INT TERM

TOKEN="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
# GitHub API (토큰이 있으면 붙인다)
api() {
	if [ -n "$TOKEN" ]; then
		curl -fsSL -H "Authorization: Bearer $TOKEN" -H "Accept: application/vnd.github+json" "https://api.github.com/repos/$REPO/$1"
	else
		curl -fsSL -H "Accept: application/vnd.github+json" "https://api.github.com/repos/$REPO/$1"
	fi
}
# API JSON 의 첫 (draft 가 아닌) 릴리스 태그. 쉼표로 쪼개 한 줄에 한 키로 읽는다 (jq 없이).
# 찾은 뒤에도 끝까지 읽는다 — 먼저 끝내면 앞의 curl 이 "Failure writing output" 을 찍는다
first_tag() { tr ',' '\n' | awk -F'"' '!f && $2 == "tag_name" { t = $4 } !f && $2 == "draft" && t != "" && $3 ~ /false/ { print t; f = 1 }'; }
# 릴리스 JSON 에서 이름이 $1 인 파일의 API 주소 (같은 이유로 끝까지 읽는다)
asset_url() { tr ',' '\n' | awk -F'"' -v n="$1" '!f && $2 == "url" && $4 ~ /\/releases\/assets\// { u = $4 } !f && $2 == "name" && $4 == n && u != "" { print u; f = 1 }'; }

if [ -n "$FROM" ]; then
	VIA=from
	[ -f "$FROM/$ASSET" ] && [ -f "$FROM/$ASSET.sha256" ] || die "$FROM 에 $ASSET 와 $ASSET.sha256 이 없다"
	cp "$FROM/$ASSET" "$FROM/$ASSET.sha256" "$TMP/"
	TAG="${TAG:-(로컬 파일)}"
else
	if has gh && gh auth status >/dev/null 2>&1; then
		VIA=gh
	elif has curl; then
		VIA=curl
	else
		die "curl 또는 gh 가 필요하다"
	fi
	if [ -z "$TAG" ]; then
		if [ "$VIA" = gh ] && [ "$CHANNEL" = beta ]; then
			TAG="$(gh release list --repo "$REPO" --limit 30 --exclude-drafts --json tagName,createdAt --jq 'sort_by(.createdAt) | last | .tagName' || true)"
		elif [ "$VIA" = gh ]; then
			TAG="$(gh release view --repo "$REPO" --json tagName --jq .tagName || true)"
		elif [ "$CHANNEL" = beta ]; then
			TAG="$(api 'releases?per_page=30' | first_tag || true)"
		else
			TAG="$(api releases/latest | first_tag || true)"
		fi
		[ -n "$TAG" ] || die "$REPO 의 릴리스를 찾지 못했다 — 비공개 저장소면 gh auth login 하거나 GH_TOKEN 을 넣는다"
	fi
	say "› xita $TAG ($ASSET) — $VIA 로 받는다"
	if [ "$VIA" = curl ] && [ -n "$TOKEN" ]; then
		api "releases/tags/$TAG" >"$TMP/release.json" || die "$TAG 릴리스를 읽지 못했다 (토큰 권한·태그를 확인한다)"
	fi
	for f in "$ASSET" "$ASSET.sha256"; do
		if [ "$VIA" = gh ]; then
			gh release download "$TAG" --repo "$REPO" --pattern "$f" --dir "$TMP" --clobber >/dev/null 2>&1 || OK=no
		elif [ -n "$TOKEN" ]; then
			URL="$(asset_url "$f" <"$TMP/release.json")"
			if [ -n "$URL" ]; then
				curl -fsSL -H "Authorization: Bearer $TOKEN" -H "Accept: application/octet-stream" -o "$TMP/$f" "$URL" || OK=no
			else
				OK=no
			fi
		else
			curl -fsSL -o "$TMP/$f" "https://github.com/$REPO/releases/download/$TAG/$f" || OK=no
		fi
		[ "${OK:-}" != no ] && [ -s "$TMP/$f" ] ||
			die "$TAG 에서 $f 를 받지 못했다 — 이 릴리스에 이 플랫폼 파일이 없거나(--beta 로 더 새 릴리스를 받는다), 비공개 저장소라 로그인이 필요하다 (gh auth login 또는 GH_TOKEN)"
	done
fi

(cd "$TMP" && $SUM "$ASSET.sha256" >/dev/null 2>&1) || die "sha256 이 맞지 않는다 ($ASSET) — 받다가 깨졌을 수 있으니 다시 실행한다"
tar -xzf "$TMP/$ASSET" -C "$TMP" xita xitad || die "$ASSET 을 풀지 못했다"

BIN="$PREFIX/bin"
mkdir -p "$BIN" || die "$BIN 을 만들지 못했다 (--prefix 로 쓸 수 있는 곳을 고른다)"
for f in xita xitad; do
	# 같은 폴더에 둔 뒤 옮겨야 실행 중인 파일도 한 번에 바뀐다
	cp "$TMP/$f" "$BIN/.$f.new" && chmod 755 "$BIN/.$f.new" && mv -f "$BIN/.$f.new" "$BIN/$f" ||
		die "$BIN/$f 를 바꾸지 못했다 (쓰기 권한을 확인한다)"
done
if [ "$OS" = Darwin ]; then xattr -d com.apple.quarantine "$BIN/xita" "$BIN/xitad" 2>/dev/null || true; fi
VER="$("$BIN/xita" --version 2>/dev/null)" || die "설치한 xita 가 실행되지 않는다: $BIN/xita"
say "✓ $VER → $BIN/xita, $BIN/xitad"

case ":$PATH:" in
*":$BIN:"*) ;;
*) say "! $BIN 이 PATH 에 없다. 셸 설정에 추가한다: export PATH=\"$BIN:\$PATH\"" ;;
esac
say "다음: xita connect (LLM provider 연결) · 업데이트: xita update (gh 로그인) 또는 이 명령을 다시 실행"
if [ "$OS" = Linux ]; then
	say "리눅스에서 클립보드 그림 붙이기(Ctrl+V): Wayland 는 wl-clipboard, X11 은 xclip 이 필요하다 (큰 그림은 ImageMagick 으로 줄인다)"
else
	say "앱(Xita.app)까지 쓰려면: brew install --cask xita-app/core/xita"
fi
