#!/bin/bash
# 리눅스용 xita·xitad 를 docker 안에서 musl 정적 바이너리로 빌드해 릴리스 파일로 묶는다 (release.sh 가 부른다).
#
#   scripts/build-linux.sh <출력 폴더> [arm64] [amd64]     기본: arm64 amd64
#
# 결과: <출력 폴더>/xita-linux-<arch>.tar.gz 와 .sha256 (update.rs·install.sh 가 찾는 이름).
# 이미지: rust:<로컬 rustc major.minor>-alpine (XITA_LINUX_IMAGE 로 바꾼다). musl 정적이라 배포판·glibc 버전을 가리지 않는다.
# Apple Silicon 에서 amd64 는 에뮬레이션이라 느리다. 빌드 캐시는 docker 볼륨(xita-linux-cargo, xita-linux-<arch>-target)에 남는다.
# 소스는 읽기 전용으로 붙이고 호스트의 target/ 은 쓰지 않는다. XITA_RELEASE 가 있으면 버전 글자에 들어간다 (release.sh 와 같다).
#
# 변경 전 정책: 릴리스는 macOS arm64 한 벌뿐이었다.
# 변경 후 정책: 이 스크립트로 리눅스 arm64·amd64 를 같은 커밋에서 만들고, 컨테이너 안에서 --version 과 정적 링크를 확인한다.
# 변경 이유: 배포할 때 리눅스용도 같이 내게 (소유자 2026-11-15).
# 영향 범위: release.sh 의 릴리스 파일. 로컬 macOS 빌드·설치는 그대로다.
set -euo pipefail

OUT="${1:?사용법: scripts/build-linux.sh <출력 폴더> [arm64] [amd64]}"
shift
ARCHS=("$@")
[[ ${#ARCHS[@]} -gt 0 ]] || ARCHS=(arm64 amd64)
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
die() { echo "✗ $*" >&2; exit 1; }

docker info >/dev/null 2>&1 || die "docker 가 돌고 있지 않다 (Docker Desktop 을 켠다)"
RUSTV="$(rustc --version | awk '{print $2}')"
IMAGE="${XITA_LINUX_IMAGE:-rust:${RUSTV%.*}-alpine}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

ENVS=(-e CARGO_TARGET_DIR=/target)
[[ -n "${XITA_RELEASE:-}" ]] && ENVS+=(-e "XITA_RELEASE=$XITA_RELEASE")

for arch in "${ARCHS[@]}"; do
	case "$arch" in arm64 | amd64) ;; *) die "모르는 아키텍처: $arch (arm64 · amd64)" ;; esac
	asset="xita-linux-$arch.tar.gz"
	echo "› 리눅스 $arch ($IMAGE)"
	docker run --rm --platform "linux/$arch" \
		-v "$ROOT:/src:ro" -v xita-linux-cargo:/usr/local/cargo/registry -v "xita-linux-$arch-target:/target" -v "$OUT:/out" \
		"${ENVS[@]}" -w /src "$IMAGE" sh -euc '
			apk add --no-cache musl-dev binutils >/dev/null
			cargo build --locked --release -p xita-cli -p xita-daemon
			b=/target/release
			# 정적 링크 확인 (동적 로더가 없어야 어느 배포판에서도 돈다)
			for f in xita xitad; do
				readelf -h "$b/$f" >/dev/null
				if readelf -l "$b/$f" | grep -q "program interpreter"; then echo "✗ $f 가 정적 바이너리가 아니다" >&2; exit 1; fi
			done
			"$b/xita" --version
			"$b/xitad" --version
			tar -czf "/out/$1" -C "$b" xita xitad
		' sh "$asset"
	(cd "$OUT" && shasum -a 256 "$asset" >"$asset.sha256")
	echo "✓ $OUT/$asset"
done
