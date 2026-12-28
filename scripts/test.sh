#!/bin/bash
# 전체 시험을 돌리고 통과한 소스의 지문을 남긴다. 같은 소스가 하루 안에 이미 통과했으면 건너뛴다.
#
#   scripts/test.sh           필요할 때만 돌린다 (release.sh 가 부른다)
#   scripts/test.sh --force   늘 돌린다
#
# 변경 전 정책: release.sh 가 늘 시험을 새로 돌렸다. 커밋 전에 같은 소스로 통과했어도 한 번 더 기다렸다.
# 변경 후 정책: 지문은 작업 트리 내용(커밋 안 한 것 포함)과 컴파일러 버전이다. 커밋만 한 것이면 지문이 같아 건너뛰고, 한 글자라도
#   다르면 다시 돌린다. 시험 도중 소스가 바뀌면 남기지 않는다. 날짜·바깥 환경에 기대는 시험이 있어 하루가 지나면 다시 돌린다.
# 변경 이유: 릴리스 시간을 줄인다 (사용자 요청 2026-12-28).
# 영향 범위: release.sh 의 시험 단계. 시험 내용은 그대로다.
set -euo pipefail
cd "$(cd "$(dirname "$0")/.." && pwd)"

STAMP="$(git rev-parse --absolute-git-dir)/xita-tested"
fingerprint() {
	local index tree
	index="$(mktemp)"
	cp "$(git rev-parse --absolute-git-dir)/index" "$index"
	GIT_INDEX_FILE="$index" git add -A
	tree="$(GIT_INDEX_FILE="$index" git write-tree)"
	rm -f "$index"
	echo "$tree $(rustc --version)"
}

KEY="$(fingerprint)"
if [[ "${1:-}" != "--force" && -n "$(find "$STAMP" -mmin -1440 2>/dev/null)" && "$(cat "$STAMP")" == "$KEY" ]]; then
	echo "› core 시험 건너뜀: 같은 소스가 이미 통과했다"
	exit 0
fi
cargo test --locked --quiet
if [[ "$(fingerprint)" == "$KEY" ]]; then
	echo "$KEY" >"$STAMP"
else
	echo "! 시험하는 동안 소스가 바뀌어 통과 기록을 남기지 않는다" >&2
fi
echo "✓ core 시험"
