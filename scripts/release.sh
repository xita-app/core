#!/bin/bash
# 로컬에서 빌드·서명해 GitHub Release 로 올린다 (CI 러너는 쓰지 않는다).
#
#   scripts/release.sh           베타 v<버전>-beta.<N> (prerelease. N = 이 버전의 마지막 베타 + 1)
#   scripts/release.sh --stable  안정 v<버전> (Latest). 그 뒤에는 Cargo.toml 버전을 올려야 다음 베타가 나간다.
#
# 끝나면 xita 데스크탑 저장소(XITA_DESKTOP_DIR, 기본 ../desktop)의 release.sh 를 같은 인자로 이어서 돌린다:
# 앱으로 설치한 사람은 Xita.app 안의 xita·xitad 를 쓰므로 앱을 다시 묶어 내야 받는다. XITA_SKIP_DESKTOP=1 이면 건너뛴다.
#
# 받는 쪽: `xita update`, brew cask(Casks/xita.rb), scripts/install.sh. 서명은 XITA_SIGN_IDENTITY 인증서(기본 "Xita Local")라
# 어느 맥에서 받아도 서명이 같다 (macOS 권한 허용이 업데이트마다 초기화되지 않는다).
#
# 리눅스: 같은 릴리스에 xita-linux-arm64·amd64.tar.gz 도 올린다 (scripts/build-linux.sh, docker 필요).
#   XITA_LINUX_ARCHS 로 고르고(기본 "arm64 amd64"), XITA_SKIP_LINUX=1 이면 건너뛴다.
set -euo pipefail

REPO="xita-app/core"
ASSET="xita-macos-arm64.tar.gz"
IDENTITY="${XITA_SIGN_IDENTITY:-Xita Local}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
die() { echo "✗ $*" >&2; exit 1; }

[[ -z "$(git status --porcelain)" ]] || die "커밋하지 않은 변경이 있다"
git fetch -q origin main
[[ "$(git rev-parse HEAD)" == "$(git rev-parse origin/main)" ]] || die "HEAD 가 origin/main 과 다르다 (push 먼저)"
IDS="$(security find-identity -p codesigning)"
[[ "$IDS" == *"\"$IDENTITY\""* ]] || die "서명 인증서 '$IDENTITY' 가 없다"

# 이어서 낼 데스크탑 앱의 공증 자격 증명을 core 를 내기 전에 확인 (2026-11-13)
# 변경 전 정책: core 를 먼저 올린 뒤 데스크탑 릴리스가 공증 단계에서 프로필을 처음 썼다. 없으면 core 만 나가고 앱은 멈췄다.
# 변경 후 정책: 데스크탑까지 이어서 내고(XITA_SKIP_DESKTOP 아님) Developer ID 로 서명하면, 맨 앞에서 `notarytool history` 로
#   공증 프로필을 써 본다. 안 되면 core 도 내지 않고 멈춘다 (앱 없이 core 만 낼 거면 XITA_SKIP_DESKTOP=1).
# 변경 이유: 공증 프로필이 키체인에서 사라져 core beta.11 만 나가고 앱 beta.15 가 멈춘 반쪽 릴리스 (소유자 2026-11-13).
# 영향 범위: core 릴리스의 시작 확인만.
DESKTOP="${XITA_DESKTOP_DIR:-$ROOT/../desktop}"
if [[ "${XITA_SKIP_DESKTOP:-}" != 1 && -x "$DESKTOP/scripts/release.sh" && "$IDENTITY" == "Developer ID Application:"* ]]; then
	# 프로필 이름은 기본값 없이 받는다 (2026-11-15, 공개 준비 — 기기마다 다른 키체인 이름을 저장소에 두지 않는다)
	NOTARY="${XITA_NOTARY_PROFILE:-}"
	[[ -n "$NOTARY" ]] || die "앱 공증 프로필 이름이 없다: XITA_NOTARY_PROFILE=<xcrun notarytool store-credentials 로 저장한 이름> 을 정하거나, 앱 없이 core 만 내려면 XITA_SKIP_DESKTOP=1"
	xcrun notarytool history --keychain-profile "$NOTARY" >/dev/null 2>&1 ||
		die "앱 공증 프로필 '$NOTARY' 을 쓸 수 없다 (키체인에 없거나, 앱 암호가 만료됐거나, 네트워크가 안 된다). xcrun notarytool store-credentials $NOTARY --apple-id <Apple ID> --team-id <팀 ID> 로 다시 저장하거나, 앱 없이 core 만 내려면 XITA_SKIP_DESKTOP=1"
fi

# 리눅스 빌드 (2026-11-15)
# 변경 전 정책: 릴리스 파일은 xita-macos-arm64.tar.gz 한 벌이었다.
# 변경 후 정책: 리눅스 arm64·amd64 도 docker 안에서 musl 정적으로 만들어 같은 릴리스에 올린다. docker 가 없으면 맨 앞에서 멈춘다
#   (올린 뒤 일부 플랫폼이 빠지는 반쪽 릴리스를 막는다). XITA_SKIP_LINUX=1 이면 리눅스 없이 낸다.
# 변경 이유: 배포할 때 리눅스용도 같이 내게 (소유자 2026-11-15).
# 영향 범위: 릴리스 파일 목록과 걸리는 시간 (amd64 는 Apple Silicon 에서 에뮬레이션이라 느리다).
LINUX=()
if [[ "${XITA_SKIP_LINUX:-}" != 1 ]]; then
	read -r -a LINUX <<<"${XITA_LINUX_ARCHS:-arm64 amd64}"
	docker info >/dev/null 2>&1 || die "리눅스 빌드에 docker 가 필요하다 (Docker Desktop 을 켠다). 리눅스 없이 내려면 XITA_SKIP_LINUX=1"
fi

VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)"
[[ -n "$VERSION" ]] || die "Cargo.toml 에서 버전을 못 찾았다"
if gh release view "v$VERSION" --repo "$REPO" >/dev/null 2>&1; then
	die "v$VERSION 은 이미 안정 릴리스다. Cargo.toml 버전을 올린다"
fi
if [[ "${1:-}" == "--stable" ]]; then
	RELEASE="$VERSION"
else
	LAST="$(gh release list --repo "$REPO" --limit 100 --json tagName --jq '.[].tagName' |
		sed -n "s/^v${VERSION//./\\.}-beta\.\([0-9]*\)$/\1/p" | sort -n | tail -1)"
	RELEASE="$VERSION-beta.$((${LAST:-0} + 1))"
fi
TAG="v$RELEASE"
SHA="$(git rev-parse HEAD)"
echo "› $TAG ($(git log -1 --format='%h %s'))"

# 시험·빌드를 겹쳐 돌린다 (2026-12-28)
# 변경 전 정책: 시험 → 맥 빌드 → 리눅스 arm64 → amd64 → core 게시 → 앱 시험 → 앱 묶기를 차례로 했다 (18분쯤).
# 변경 후 정책: 리눅스 빌드는 뒤에서 먼저 시작하고, 그동안 core 시험 → 맥 빌드 → 앱 시험을 한다. 시험은 같은 소스가 이미 통과했으면
#   건너뛴다 (scripts/test.sh). 하나라도 실패하면 아무것도 올리지 않는다.
# 변경 이유: 릴리스 시간을 줄이고, 앱 시험이 core 게시 뒤에 실패해 core 만 나가는 일을 막는다 (사용자 요청 2026-12-28).
# 영향 범위: 단계의 순서뿐이다. 올리는 파일은 같다.
DIST="$(mktemp -d)"
LINUX_PID=""
cleanup() {
	if [[ -n "$LINUX_PID" ]]; then
		kill "$LINUX_PID" 2>/dev/null || true
		for arch in "${LINUX[@]}"; do docker kill "xita-linux-$arch" >/dev/null 2>&1 || true; done
	fi
	rm -rf "$DIST"
}
trap cleanup EXIT
if [[ ${#LINUX[@]} -gt 0 ]]; then
	XITA_RELEASE="$RELEASE" scripts/build-linux.sh "$DIST/linux" "${LINUX[@]}" >"$DIST/linux.log" 2>&1 &
	LINUX_PID=$!
	echo "› 리눅스 빌드 시작 (뒤에서): ${LINUX[*]}"
fi

scripts/test.sh
# option_env!("XITA_RELEASE") 가 바뀌면 cargo 가 다시 빌드한다
XITA_RELEASE="$RELEASE" cargo build --locked --release -p xita-cli -p xita-daemon
echo "✓ 맥 빌드"
if [[ "${XITA_SKIP_DESKTOP:-}" != 1 && -x "$DESKTOP/scripts/test.sh" ]]; then
	"$DESKTOP/scripts/test.sh"
fi

cp target/release/xita target/release/xitad "$DIST/"
codesign --force --timestamp=none -s "$IDENTITY" -i app.xita.cli "$DIST/xita"
codesign --force --timestamp=none -s "$IDENTITY" -i app.xita.xitad "$DIST/xitad"
"$DIST/xita" update --help >/dev/null
tar -czf "$DIST/$ASSET" -C "$DIST" xita xitad
(cd "$DIST" && shasum -a 256 "$ASSET" > "$ASSET.sha256")
FILES=("$DIST/$ASSET" "$DIST/$ASSET.sha256")
if [[ -n "$LINUX_PID" ]]; then
	echo "› 리눅스 빌드를 기다린다"
	if ! wait "$LINUX_PID"; then
		tail -40 "$DIST/linux.log" >&2
		die "리눅스 빌드 실패"
	fi
	LINUX_PID=""
	grep -E '^(›|✓)|Finished' "$DIST/linux.log" || true
	for arch in "${LINUX[@]}"; do
		FILES+=("$DIST/linux/xita-linux-$arch.tar.gz" "$DIST/linux/xita-linux-$arch.tar.gz.sha256")
	done
fi

# 릴리스 노트: 설치 방법(scripts/install.md, 두 저장소 같은 내용) + 커밋
NOTES="$(cat scripts/install.md)

commit ${SHA:0:7}: $(git log -1 --format=%s)"
if [[ "${1:-}" == "--stable" ]]; then
	gh release create "$TAG" "${FILES[@]}" --repo "$REPO" --target "$SHA" \
		--title "$TAG" --notes "$NOTES" --generate-notes --latest
else
	gh release create "$TAG" "${FILES[@]}" --repo "$REPO" --target "$SHA" \
		--title "$TAG" --notes "$NOTES" --prerelease --latest=false
fi
echo "✓ $TAG"

# DESKTOP 은 맨 앞(공증 프로필 확인)에서 정했다
if [[ "${XITA_SKIP_DESKTOP:-}" == 1 ]]; then
	echo "› xita 데스크탑 릴리스 건너뜀 (XITA_SKIP_DESKTOP=1)"
elif [[ -x "$DESKTOP/scripts/release.sh" ]]; then
	echo "› xita 데스크탑 릴리스 ($DESKTOP): 방금 낸 $TAG 를 앱에 묶는다"
	"$DESKTOP/scripts/release.sh" "$@"
else
	echo "! xita 데스크탑 저장소가 없어 앱 릴리스는 건너뜀: $DESKTOP (앱 사용자는 다음 앱 릴리스 때 받는다)" >&2
fi
