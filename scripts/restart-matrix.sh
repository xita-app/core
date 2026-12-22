#!/bin/bash
# 재시작 회귀 매트릭스 — 데몬 재시작·화면 닫기·취소·워커 사망을 섞어도 턴이 끊기거나 409·답 소실이 없는지 격리 환경에서 본다.
#
#   scripts/restart-matrix.sh [시나리오 번호...]        (기본: 전부)
#   XITA_MATRIX_XITAD=<xitad> XITA_MATRIX_CLI=<xita> scripts/restart-matrix.sh   설치본과 대조할 때
#
# 기본 바이너리는 target/debug (먼저 cargo build). 실제 ~/.xita·~/.xita-workspace·4317 데몬은 건드리지 않는다:
# 시나리오마다 임시 XITA_HOME·workspace 를 만들고 포트 4398(가짜 모델)·4399(데몬)를 쓴다.
# 7~10 은 실제 TUI 를 전용 tmux 소켓(-L xita-matrix)에 띄운다 (tmux 필요). 7 은 2분 넘게 걸린다.
# 하나라도 FAIL 이면 exit 1. 데몬 재시작·연결·409 를 고친 뒤에는 이것을 돌리고 보고한다.
set -u
CORE="$(cd "$(dirname "$0")/.." && pwd)"
DIR="$CORE/scripts/restart-matrix"
XITAD="${XITA_MATRIX_XITAD:-$CORE/target/debug/xitad}"
CLI="${XITA_MATRIX_CLI:-$CORE/target/debug/xita}"
MOCK_PORT=4398
B=http://127.0.0.1:4399
ANSWER=매트릭스_최종답
PNG=iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==
PASS=0
FAIL=0
FAILED=()
DAEMON=
MOCK=

for bin in "$XITAD" "$CLI"; do [[ -x "$bin" ]] || { echo "✗ 실행 파일이 없다: $bin (cargo build)"; exit 2; }; done
if curl -s -m 1 "$B/health" >/dev/null || curl -s -m 1 "http://127.0.0.1:$MOCK_PORT" >/dev/null; then
	echo "✗ 포트 4398/4399 가 이미 쓰이고 있다"
	exit 2
fi

check() { # 이름 조건(0=참) 설명
	if [[ "$2" == 0 ]]; then
		PASS=$((PASS + 1)); echo "  ✔ $1"
	else
		FAIL=$((FAIL + 1)); FAILED+=("$SCEN: $1"); echo "  ✘ $1 — $3"
	fi
}
jq_() { python3 -I -c "import json,sys;v=json.load(sys.stdin);$1" 2>/dev/null; }

setup() { # 시나리오이름 mock모드 지연초
	SCEN="$1"
	ROOT="/tmp/xita-restart-matrix/$1"
	rm -rf "$ROOT"
	mkdir -p "$ROOT/home" "$ROOT/ws" "$ROOT/cwd"
	cat >"$ROOT/home/config.toml" <<EOF
default_provider = "mock"

[[providers]]
id = "mock"
base_url = "http://127.0.0.1:$MOCK_PORT/v1"
models = ["m"]
timeout_secs = 90

[retry]
attempts = 1
base_ms = 1
max_ms = 1

[turn]
worker = true
EOF
	export XITA_HOME="$ROOT/home" XITA_WORKSPACE="$ROOT/ws" XITA_WORKER_BIN="$CLI" XITA_DAEMON="$B"
	python3 -I "$DIR/mock_llm.py" "$MOCK_PORT" "$2" "$3" &
	MOCK=$!
	start_daemon
	H="Authorization: Bearer $(cat "$ROOT/home/daemon.token")"
	echo "■ $SCEN"
}
start_daemon() {
	"$XITAD" serve --listen 127.0.0.1:4399 >>"$ROOT/daemon.log" 2>&1 &
	DAEMON=$!
	for _ in $(seq 75); do curl -s -m 1 "$B/health" >/dev/null && return; sleep 0.2; done
	echo "  ! 데몬이 뜨지 않았다"
}
restart_daemon() {
	kill -TERM "$DAEMON" 2>/dev/null; wait "$DAEMON" 2>/dev/null
	start_daemon
	sleep 1.5
}
teardown() {
	kill "$DAEMON" "$MOCK" 2>/dev/null; wait "$DAEMON" "$MOCK" 2>/dev/null
	for f in "$ROOT"/home/workers/*.json; do
		[[ -f "$f" ]] && kill -9 "$(jq_ 'print(v["pid"])' <"$f")" 2>/dev/null
	done
	sleep 0.5
}
api() { curl -s -m "${3:-5}" -H "$H" -H 'content-type: application/json' -X "$1" "$B$2" ${4:+-d "$4"}; }
new_session() { api POST /v1/sessions 5 "{\"cwd\":\"$ROOT/cwd\"}" | jq_ 'print(v["id"])'; }
busy() { api GET "/v1/sessions/$1" | jq_ 'print(str(v.get("busy")).lower())'; }
worker_count() { ls "$ROOT/home/workers" 2>/dev/null | wc -l | tr -d ' '; }
wait_workers_done() { for _ in $(seq $((${1:-60} * 2))); do [[ $(worker_count) == 0 ]] && return 0; sleep 0.5; done; return 1; }
wait_busy_false() { for _ in $(seq $((${2:-30} * 2))); do [[ $(busy "$1") == false ]] && return 0; sleep 0.5; done; return 1; }
has_answer() { api GET "/v1/sessions/$1" | grep -q "$ANSWER${2:-}"; }
wait_events_has() { for _ in $(seq $((${3:-20} * 4))); do grep -q "$2" "$ROOT/home/sessions/$1/turn-events.ndjson" 2>/dev/null && return 0; sleep 0.25; done; return 1; }
start_turn() { # 세션 입력 [추가 JSON] — 턴 스트림을 뒤에서 읽어 파일로 남긴다
	curl -s -N -m 120 -H "$H" -H 'content-type: application/json' -X POST "$B/v1/sessions/$1/turn" \
		-d "{\"input\":\"$2\"${3:-}}" >"$ROOT/turn-$1.sse" 2>&1 &
}
turn_code() { curl -s -o "$ROOT/turn2.out" -w '%{http_code}' -m "${3:-3}" -H "$H" -H 'content-type: application/json' -X POST "$B/v1/sessions/$1/turn" -d "{\"input\":\"$2\"}"; }

# 1. xita cli 턴 도중 데몬 재시작 → 같은 턴에 다시 붙어 최종 답까지
s1() {
	setup 1-cli-reattach slow 10
	(cd "$ROOT/cwd" && "$CLI" run "재시작 검증" >"$ROOT/cli.out" 2>&1) &
	local cli=$!
	sleep 3
	check "턴이 워커로 돈다" "$([[ $(worker_count) == 1 ]]; echo $?)" "레지스트리 $(worker_count)"
	restart_daemon
	wait "$cli"; local rc=$?
	check "cli 가 정상 종료" "$([[ $rc == 0 ]]; echo $?)" "exit $rc: $(head -c 200 "$ROOT/cli.out")"
	check "최종 답을 받았다" "$(grep -q "$ANSWER" "$ROOT/cli.out"; echo $?)" "$(head -c 200 "$ROOT/cli.out")"
	check "끊김 문구 없음" "$(! grep -q -E '끊겼다|lost the connection' "$ROOT/cli.out"; echo $?)" "$(head -c 200 "$ROOT/cli.out")"
	teardown
}

# 2. 재시작 → 화면 close → 다시 열기 → 워커 턴을 잊지 않고, 끝난 뒤 답이 대화에 남는다
s2() {
	setup 2-close-reopen slow 45
	local sid; sid=$(new_session)
	start_turn "$sid" "첫 말"
	sleep 2
	restart_daemon
	check "재시작 뒤 busy" "$([[ $(busy "$sid") == true ]]; echo $?)" "busy=$(busy "$sid")"
	local closed; closed=$(api POST "/v1/sessions/$sid/close" 15 '{}')
	check "close 가 워커 턴을 놓지 않는다" "$(grep -q '"running":true' <<<"$closed"; echo $?)" "$closed"
	check "다시 열어도 busy" "$([[ $(busy "$sid") == true ]]; echo $?)" "busy=$(busy "$sid")"
	local st; st=$(api GET /v1/status)
	check "status: 도는 턴 1 · 끊기는 턴 0" "$(jq_ 'sys.exit(0 if (v.get("busy_turns"),v.get("fragile_turns"))==(1,0) else 1)' <<<"$st"; echo $?)" "$st"
	wait_workers_done 90
	sleep 1
	check "끝난 뒤 busy 풀림" "$([[ $(busy "$sid") == false ]]; echo $?)" "busy=$(busy "$sid")"
	check "워커 답이 대화에 남는다" "$(has_answer "$sid"; echo $?)" "대화에 답 없음"
	teardown
}

# 3. 질문 대기 중 재시작 → 카드가 다시 오고, 답이 워커에 닿아 턴이 끝난다
s3() {
	setup 3-question-restart ask 2
	local sid; sid=$(new_session)
	start_turn "$sid" "고를 게 있어"
	wait_events_has "$sid" ask_user 20
	restart_daemon
	local ev; ev=$(curl -s -N -m 3 -H "$H" "$B/v1/sessions/$sid/events")
	check "다시 붙은 화면이 질문 카드를 받는다" "$(grep -q '"replay":true' <<<"$ev" && grep -q ask_user <<<"$ev"; echo $?)" "$(head -c 200 <<<"$ev")"
	local ans; ans=$(api POST "/v1/sessions/$sid/answer" 5 '{"id":"q1","answers":[{"selected":["A"]}]}')
	check "답이 워커에 닿는다" "$(grep -q '"answered":true' <<<"$ans"; echo $?)" "$ans"
	wait_workers_done 30
	sleep 1
	check "최종 답이 대화에 남는다" "$(has_answer "$sid"; echo $?)" "대화에 답 없음"
	teardown
}

# 4. 재시작 뒤 취소 → 워커가 멈추고 busy 가 풀리며, 다음 턴은 409 가 아니다
s4() {
	setup 4-cancel-after-restart slow 45
	local sid; sid=$(new_session)
	start_turn "$sid" "첫 말"
	sleep 2
	restart_daemon
	local c; c=$(api POST "/v1/sessions/$sid/cancel" 20 '{}')
	check "취소가 받아진다" "$(grep -q '"cancelled":true' <<<"$c"; echo $?)" "$c"
	wait_workers_done 15
	check "워커가 끝났다" "$([[ $(worker_count) == 0 ]]; echo $?)" "레지스트리 $(worker_count)"
	check "busy 풀림" "$(wait_busy_false "$sid" 10; echo $?)" "busy=$(busy "$sid")"
	local code; code=$(turn_code "$sid" "두번째 말")
	check "다음 턴이 받아진다 (409 아님)" "$([[ $code == 200 ]]; echo $?)" "HTTP $code $(head -c 120 "$ROOT/turn2.out")"
	teardown
}

# 5. 질문 대기 중 워커 강제 사망 → 잠금이 풀리고, 다음 턴이 짝 없는 도구 호출로 provider 에 거절되지 않는다
s5() {
	setup 5-worker-killed ask 1
	local sid; sid=$(new_session)
	start_turn "$sid" "고를 게 있어"
	wait_events_has "$sid" ask_user 20
	local pid; pid=$(jq_ 'print(v["pid"])' <"$ROOT/home/workers/$sid.json")
	kill -9 "$pid"
	check "busy 풀림" "$(wait_busy_false "$sid" 15; echo $?)" "busy=$(busy "$sid")"
	curl -s -N -m 30 -H "$H" -H 'content-type: application/json' -X POST "$B/v1/sessions/$sid/turn" -d '{"input":"이어서"}' >"$ROOT/turn2.sse" 2>&1
	check "다음 턴이 거절 없이 끝난다" "$(grep -q 'event: summary' "$ROOT/turn2.sse" && ! grep -q 'event: error' "$ROOT/turn2.sse"; echo $?)" "$(grep -m1 -A1 'event: error' "$ROOT/turn2.sse" | tail -1 | head -c 200)"
	check "다음 턴이 답한다" "$(grep -q "$ANSWER" "$ROOT/turn2.sse"; echo $?)" "답 없음"
	teardown
}

# 6. 그림이 붙은 턴도 워커로 돌아, 도중 재시작을 건너 최종 답까지 (그림도 모델에 전달)
s6() {
	setup 6-image-restart slow 10
	local sid; sid=$(new_session)
	start_turn "$sid" "이 그림 봐" ",\"images\":[{\"media_type\":\"image/png\",\"data\":\"$PNG\"}]"
	sleep 2
	check "그림 턴이 워커로 돈다" "$([[ $(worker_count) == 1 ]]; echo $?)" "레지스트리 $(worker_count) (데몬 안에서 돈다)"
	local st; st=$(api GET /v1/status)
	check "재시작에 끊기는 턴 0" "$(jq_ 'sys.exit(0 if v.get("fragile_turns")==0 else 1)' <<<"$st"; echo $?)" "$st"
	restart_daemon
	wait_workers_done 30
	sleep 1
	check "재시작을 건너 최종 답" "$(has_answer "$sid"; echo $?)" "대화에 답 없음"
	check "그림이 모델에 전달됐다" "$(has_answer "$sid" " 그림받음"; echo $?)" "답에 그림 표식 없음"
	teardown
}

# ── 실제 xita cli 화면(TUI) 칸: 전용 tmux 소켓(-L xita-matrix)에 띄워 키를 보내고 화면 글자를 읽는다 (사용자 tmux 무접촉)
TM=(tmux -L xita-matrix)
tui_start() { # 이름 [xita 인자...]
	TS="$1"; shift
	"${TM[@]}" kill-session -t "$TS" 2>/dev/null
	"${TM[@]}" new-session -d -s "$TS" -x 140 -y 45 \
		"cd '$ROOT/cwd' && XITA_HOME='$XITA_HOME' XITA_WORKSPACE='$XITA_WORKSPACE' XITA_DAEMON='$B' XITA_WORKER_BIN='$CLI' '$CLI' $*; sleep 600"
}
pane() { "${TM[@]}" capture-pane -p -t "$TS" -S -300 2>/dev/null; }
keys() { "${TM[@]}" send-keys -t "$TS" "$@"; }
wait_pane() { for _ in $(seq $((${2:-20} * 4))); do pane | grep -q -- "$1" && return 0; sleep 0.25; done; return 1; }
tui_stop() { pane >"$ROOT/pane.txt" 2>/dev/null; "${TM[@]}" kill-session -t "$TS" 2>/dev/null; }

# 7. 2분 넘게 돈 턴 도중 재시작 → xita cli 가 다시 붙는다 (다시 붙기 기한을 턴 시작부터 세던 결함)
s7() {
	setup 7-long-turn-restart slow 140
	# 모델이 140초 동안 아무것도 안 보내므로 provider 무응답 한도를 넉넉히 (임시 홈 설정, 워커는 턴마다 설정을 읽는다)
	sed -i '' 's/^timeout_secs = 90$/timeout_secs = 300/' "$ROOT/home/config.toml"
	(cd "$ROOT/cwd" && "$CLI" run "긴 턴" >"$ROOT/cli.out" 2>&1) &
	local cli=$!
	sleep 125
	restart_daemon
	wait "$cli"; local rc=$?
	check "2분 넘은 턴도 다시 붙어 최종 답" "$(grep -q "$ANSWER" "$ROOT/cli.out"; echo $?)" "exit $rc: $(head -c 200 "$ROOT/cli.out")"
	check "끊김 문구 없음" "$(! grep -q -E '끊겼다|lost the connection' "$ROOT/cli.out"; echo $?)" "$(head -c 200 "$ROOT/cli.out")"
	teardown
}

# 8. TUI 가 질문을 기다리는 중 재시작 → 같은 화면에 카드가 남고 키로 답해 끝까지
s8() {
	setup 8-tui-question-restart ask 2
	tui_start s8
	wait_pane '/ 를 치면' 15
	keys '고를 게 있어' Enter
	wait_pane '어느 쪽' 20
	restart_daemon
	sleep 2
	check "재시작 뒤에도 화면에 질문 카드" "$(pane | grep -q '어느 쪽'; echo $?)" "$(pane | tail -8)"
	keys 1
	wait_workers_done 30
	check "키로 답해 최종 답이 화면에" "$(wait_pane "$ANSWER" 20; echo $?)" "$(pane | tail -8)"
	check "끊김·409 문구 없음" "$(! pane | grep -q -E '끊겼|409|lost the connection'; echo $?)" "$(pane | grep -E '끊겼|409' | head -3)"
	tui_stop; teardown
}

# 9. 다른 화면이 시작한 질문 턴 → 재시작 → TUI 를 -s 로 새로 연다 → 도는 턴에 붙어 카드에 답하고 다음 말도 409 없이
s9() {
	setup 9-tui-open-running ask 2
	local sid; sid=$(new_session)
	start_turn "$sid" "웹에서 보낸 말"
	wait_events_has "$sid" ask_user 20
	restart_daemon
	tui_start s9 -s "$sid"
	check "새로 연 화면이 도는 턴에 붙는다" "$(wait_pane '도는 중인 턴에 붙었' 15; echo $?)" "$(pane | tail -8)"
	check "질문 카드가 보인다" "$(wait_pane '어느 쪽' 10; echo $?)" "$(pane | tail -8)"
	keys 1
	wait_workers_done 30
	check "답해 최종 답이 화면에" "$(wait_pane "$ANSWER" 20; echo $?)" "$(pane | tail -8)"
	sleep 1
	keys '다음 말' Enter
	wait_workers_done 30
	sleep 1
	check "다음 말이 409 없이 돈다" "$(! pane | grep -q -E '409|이미 도는 턴'; echo $?)" "$(pane | grep -E '409|이미 도는' | head -3)"
	tui_stop; teardown
}

# 10. TUI 가 쉬는 동안 다른 화면이 턴을 시작 → 실시간으로 붙고, 도중 재시작이 끼어도 답까지 화면에
s10() {
	setup 10-tui-idle-watch slow 8
	local sid; sid=$(new_session)
	tui_start s10 -s "$sid"
	wait_pane '/ 를 치면' 15
	start_turn "$sid" "다른 화면의 말"
	check "쉬던 화면이 다른 화면의 턴을 그린다" "$(wait_pane '다른 화면의 말' 10; echo $?)" "$(pane | tail -8)"
	sleep 1
	restart_daemon
	wait_workers_done 30
	check "재시작을 건너 답이 화면에" "$(wait_pane "$ANSWER" 25; echo $?)" "$(pane | tail -8)"
	check "끊김 문구 없음" "$(! pane | grep -q -E '끊겼|lost the connection'; echo $?)" "$(pane | grep '끊겼' | head -3)"
	tui_stop; teardown
}

# 11. 쿼터 소진(429 insufficient_quota) → 재시도 없이 TUI 에 모델 폴백 카드 → 막힌 provider 의 다른 모델(mock/m2)은 선택지에 없고
#     키로 다른 provider 모델을 고르면 그 모델로 이어서 답한다 (사용자 2026-12-05: Alibaba 쿼터 소진 때 카드 답이 소용없던 결함)
s11() {
	setup 11-quota-fallback-card quota 0
	sed -i '' 's/^models = \["m"\]$/models = ["m", "m2"]/' "$ROOT/home/config.toml"
	python3 -I "$DIR/mock_llm.py" 4397 slow 1 &
	local mock2=$!
	cat >>"$ROOT/home/config.toml" <<EOF

[[providers]]
id = "mock2"
base_url = "http://127.0.0.1:4397/v1"
models = ["m"]
timeout_secs = 30

[fallback]
chain = ["mock/m2", "mock2/m"]
EOF
	tui_start s11
	wait_pane '/ 를 치면' 15
	keys '쿼터 확인' Enter
	check "쿼터 소진 뒤 폴백 카드가 뜬다" "$(wait_pane '어떤 모델로 이어갈까요' 30; echo $?)" "$(pane | tail -10)"
	# 실패한 요청마다 '시도 N' 이 찍힌다 — 재시도가 있었으면 '시도 2' (매트릭스 설정은 재시도 1회)
	check "쿼터 소진은 재시도하지 않는다" "$(! pane | grep -q '시도 2'; echo $?)" "$(pane | grep '시도' | head -3)"
	check "막힌 provider 의 다른 모델은 선택지에 없다" "$(! pane | grep -q 'mock/m2'; echo $?)" "$(pane | grep -E 'mock' | head -4)"
	keys 1
	check "고른 대체 모델로 이어서 답한다" "$(wait_pane "$ANSWER" 30; echo $?)" "$(pane | tail -10)"
	check "쿼터 오류로 끝나지 않는다" "$(! pane | grep -q '✗ llm'; echo $?)" "$(pane | grep -E '✗' | head -3)"
	tui_stop
	kill "$mock2" 2>/dev/null; wait "$mock2" 2>/dev/null
	teardown
}

# 12. 큰 대화의 cli 턴 도중 재시작 + 같은 순간 다른 화면(다시 뜬 앱)이 세션 조회·보기를 연달아 → cli 가 같은 턴에 다시 붙어 답까지
#     (사용자 2026-12-10: xita update 가 데몬과 앱을 함께 다시 띄우면 cli 가 '재시작되는 사이 이 턴이 끝났거나 멈췄다' 로 손을 놓음.
#      앱의 조회가 Runner 잠금을 쥔 순간 워커 붙기가 try_lock 에 실패해 조용히 포기 → 지켜보기 머리(watch/turn)가 오지 않음)
s12() {
	setup 12-reattach-under-load slow 12
	local sid
	sid=$(new_session)
	# 실제 세션처럼 기록이 커서 조회가 잠금을 오래 쥐게 한다 (약 1.5MB 입력 한 턴, 인자 길이 한도를 피해 파일로)
	python3 -I -c 'import json,sys; json.dump({"input": "가" * 500000}, open(sys.argv[1], "w"))' "$ROOT/big.json"
	curl -s -N -m 60 -H "$H" -H 'content-type: application/json' -X POST "$B/v1/sessions/$sid/turn" --data-binary @"$ROOT/big.json" >/dev/null
	wait_busy_false "$sid" 30
	(cd "$ROOT/cwd" && "$CLI" run -s "$sid" "부하 중 재시작" >"$ROOT/cli.out" 2>&1) &
	local cli=$!
	sleep 3
	check "턴이 워커로 돈다" "$([[ $(worker_count) == 1 ]]; echo $?)" "레지스트리 $(worker_count)"
	kill -TERM "$DAEMON" 2>/dev/null; wait "$DAEMON" 2>/dev/null
	# 다시 뜬 앱처럼: 데몬이 뜨는 순간부터 세션 조회·보기를 여러 갈래로 연달아 보낸다
	local hammers=()
	for _ in 1 2 3 4; do
		( for _ in $(seq 120); do
			curl -s -m 2 -H "$H" "$B/v1/sessions/$sid" >/dev/null
			curl -s -m 2 -H "$H" "$B/v1/sessions/$sid/view" >/dev/null
		done ) &
		hammers+=($!)
	done
	start_daemon
	wait "$cli"; local rc=$?
	kill "${hammers[@]}" 2>/dev/null; wait "${hammers[@]}" 2>/dev/null
	check "cli 가 정상 종료" "$([[ $rc == 0 ]]; echo $?)" "exit $rc: $(tail -c 300 "$ROOT/cli.out")"
	check "최종 답을 받았다" "$(grep -q "$ANSWER" "$ROOT/cli.out"; echo $?)" "$(tail -c 300 "$ROOT/cli.out")"
	check "끊김·턴 놓침 문구 없음" "$(! grep -q -E '끊겼다|lost the connection|끝났거나 멈췄다|ended or stopped' "$ROOT/cli.out"; echo $?)" "$(tail -c 300 "$ROOT/cli.out")"
	teardown
}

# 13. TUI 가 보낸 턴이 셸 도구를 오래 돌리는 도중 재시작 → 같은 화면에서 답까지 (사용자 2026-12-10: 업데이트 때마다
#     Muxy 의 xita 화면이 '재시작되는 사이 이 턴이 끝났거나 멈췄다' 로 손을 놓고, 턴은 워커에서 계속 돌아 답을 못 봄)
s13() {
	setup 13-tui-tool-restart tool 40
	tui_start s13
	wait_pane '/ 를 치면' 15
	keys '도구 중 재시작' Enter
	wait_events_has "$(ls "$ROOT/home/sessions" | head -1)" '"tool/call"' 20
	sleep 3
	check "턴이 워커로 돈다" "$([[ $(worker_count) == 1 ]]; echo $?)" "레지스트리 $(worker_count)"
	restart_daemon
	check "재시작을 건너 답이 화면에" "$(wait_pane "$ANSWER" 90; echo $?)" "$(pane | tail -12)"
	check "끊김·턴 놓침 문구 없음" "$(! pane | grep -q -E '끊겼다|lost the connection|끝났거나 멈췄다|ended or stopped'; echo $?)" "$(pane | grep -E '끊겼|멈췄다|stopped' | head -3)"
	tui_stop
	teardown
}

# 14. xita update 순서 그대로: TUI 턴의 도구 실행 중 데몬 재시작 → 새 데몬이 뜨자마자 앱이 종료하며 그 세션을 닫고(close)
#     다시 떠서 연다(open·view·events) → TUI 가 같은 턴을 끝까지 그린다 (업데이트는 데몬 재시작 직후 Xita.app 을 quit·open 한다)
s14() {
	setup 14-update-sequence tool 40
	tui_start s14
	wait_pane '/ 를 치면' 15
	keys '업데이트 순서 재현' Enter
	local sid
	for _ in $(seq 40); do sid=$(ls "$ROOT/home/sessions" 2>/dev/null | head -1); [[ -n "$sid" ]] && break; sleep 0.25; done
	wait_events_has "$sid" '"tool/call"' 20
	# 앱이 같은 세션을 열어 두고 지켜본다 (제품 채팅이 같은 폴더의 최근 대화를 연다)
	api POST /v1/sessions 5 "{\"id\":\"$sid\",\"cwd\":\"$ROOT/cwd\"}" >/dev/null
	sleep 2
	check "턴이 워커로 돈다" "$([[ $(worker_count) == 1 ]]; echo $?)" "레지스트리 $(worker_count)"
	kill -TERM "$DAEMON" 2>/dev/null; wait "$DAEMON" 2>/dev/null
	start_daemon
	# 앱 quit → 세션 닫기, 곧바로 다시 떠서 열기·보기·지켜보기
	api POST "/v1/sessions/$sid/close" 5 '{}' >/dev/null
	api POST /v1/sessions 5 "{\"id\":\"$sid\",\"cwd\":\"$ROOT/cwd\"}" >/dev/null
	api GET "/v1/sessions/$sid/view" >/dev/null
	curl -s -N -m 80 -H "$H" "$B/v1/sessions/$sid/events" >"$ROOT/app-events.sse" 2>&1 &
	local app=$!
	check "재시작을 건너 답이 화면에" "$(wait_pane "$ANSWER" 90; echo $?)" "$(pane | tail -12)"
	check "끊김·턴 놓침 문구 없음" "$(! pane | grep -q -E '끊겼다|lost the connection|끝났거나 멈췄다|ended or stopped'; echo $?)" "$(pane | grep -E '끊겼|멈췄다|stopped' | head -3)"
	check "다시 뜬 앱도 같은 턴의 끝을 받는다" "$(grep -q 'summary' "$ROOT/app-events.sse"; echo $?)" "$(tail -c 200 "$ROOT/app-events.sse")"
	kill "$app" 2>/dev/null; wait "$app" 2>/dev/null
	tui_stop
	teardown
}

# 15. 재시작 뒤 새 데몬이 도는 워커에 늦게 붙는다 (머리 watch/turn 이 3초 넘게 늦음) → TUI 가 손을 놓지 않고 기다렸다 붙어 답까지
#     (사용자 2026-12-10: 업데이트 뒤 '재시작되는 사이 이 턴이 끝났거나 멈췄다' — 턴은 워커에서 계속 도는데 화면만 포기.
#      늦게 붙는 상황을 확정적으로 만들려고 재시작 동안 워커 레지스트리를 잠시 치웠다가 6초 뒤 되돌린다)
s15() {
	setup 15-late-head tool 40
	tui_start s15
	wait_pane '/ 를 치면' 15
	keys '늦은 붙기' Enter
	local sid reg
	for _ in $(seq 40); do sid=$(ls "$ROOT/home/sessions" 2>/dev/null | head -1); [[ -n "$sid" ]] && break; sleep 0.25; done
	wait_events_has "$sid" '"tool/call"' 20
	sleep 2
	check "턴이 워커로 돈다" "$([[ $(worker_count) == 1 ]]; echo $?)" "레지스트리 $(worker_count)"
	reg=$(ls "$ROOT/home/workers"/*.json | head -1)
	kill -TERM "$DAEMON" 2>/dev/null; wait "$DAEMON" 2>/dev/null
	mv "$reg" "$ROOT/registry.hold"
	start_daemon
	sleep 6
	mv "$ROOT/registry.hold" "$reg"
	check "늦게 붙어도 답이 화면에" "$(wait_pane "$ANSWER" 90; echo $?)" "$(pane | tail -12)"
	check "끊김·턴 놓침 문구 없음" "$(! pane | grep -q -E '끊겼다|lost the connection|끝났거나 멈췄다|ended or stopped'; echo $?)" "$(pane | grep -E '끊겼|멈췄다|stopped' | head -3)"
	tui_stop
	teardown
}

# 16. 다른 턴이 도는 동안 보낸 말은 409 가 아니라 데몬 대기열(202)에 들어가고, 앞 턴이 끝나면 요청을 보낸 화면 없이
#     데몬이 순서대로 돌린다 — 페이지가 숨거나 닫혀도 진행된다 (queue.rs, 소유자 2026-12-21)
s16() {
	setup 16-daemon-queue ask 2
	local sid; sid=$(new_session)
	start_turn "$sid" "첫 말"
	wait_events_has "$sid" ask_user 20
	local code; code=$(turn_code "$sid" "대기 둘째")
	check "도는 턴에 보낸 말은 409 가 아니라 대기열(202)" "$([[ $code == 202 ]] && grep -q '"queued":true' "$ROOT/turn2.out"; echo $?)" "HTTP $code $(head -c 160 "$ROOT/turn2.out")"
	code=$(turn_code "$sid" "대기 셋째")
	local st; st=$(api GET "/v1/sessions/$sid")
	check "조회에 대기열 2개 · 멈춤 아님" "$(jq_ 'sys.exit(0 if [q["input"] for q in v.get("queue") or []]==["대기 둘째","대기 셋째"] and v.get("held") is False else 1)' <<<"$st"; echo $?)" "$st"
	local ans; ans=$(api POST "/v1/sessions/$sid/answer" 5 '{"id":"q1","answers":[{"selected":["A"]}]}')
	check "첫 질문에 답이 닿는다" "$(grep -q '"answered":true' <<<"$ans"; echo $?)" "$ans"
	wait_workers_done 60
	sleep 1
	check "요청한 화면 없이 대기열이 모두 돌아 끝난다" "$(wait_busy_false "$sid" 10; echo $?)" "busy=$(busy "$sid")"
	st=$(api GET "/v1/sessions/$sid")
	check "대화에 순서대로 남는다" "$(jq_ 'sys.exit(0 if [i.get("text") for i in v.get("items") or [] if i.get("role")=="user"]==["첫 말","대기 둘째","대기 셋째"] else 1)' <<<"$st"; echo $?)" "$st"
	check "대기열이 비고 멈춤이 아니다" "$(jq_ 'sys.exit(0 if not (v.get("queue") or []) and v.get("held") is False else 1)' <<<"$st"; echo $?)" "$st"
	teardown
}

# 17. 긴 턴 도중 대기열에 넣고 취소 → 남은 대기열은 멈추고(held) 보내지 않는다 · '계속'(/queue continue)을 보내면 데몬이 돌린다
s17() {
	setup 17-queue-held slow 8
	local sid; sid=$(new_session)
	start_turn "$sid" "첫 말"
	sleep 2
	local code; code=$(turn_code "$sid" "대기 둘째")
	check "도는 턴에 보낸 말은 대기열(202)에 들어간다" "$([[ $code == 202 ]]; echo $?)" "HTTP $code $(head -c 160 "$ROOT/turn2.out")"
	local c; c=$(api POST "/v1/sessions/$sid/cancel" 20 '{}')
	check "취소가 받아진다" "$(grep -q '"cancelled":true' <<<"$c"; echo $?)" "$c"
	wait_workers_done 15
	wait_busy_false "$sid" 10
	local st; st=$(api GET "/v1/sessions/$sid")
	check "남은 대기열은 멈춘다(held) · 보내지 않는다" "$(jq_ 'sys.exit(0 if v.get("held") is True and [q["input"] for q in v.get("queue") or []]==["대기 둘째"] and v.get("busy") is False else 1)' <<<"$st"; echo $?)" "$st"
	sleep 3
	st=$(api GET "/v1/sessions/$sid")
	check "3초 뒤에도 멈춰 있다" "$(jq_ 'sys.exit(0 if v.get("held") is True and v.get("busy") is False else 1)' <<<"$st"; echo $?)" "$st"
	local q; q=$(api POST "/v1/sessions/$sid/queue" 5 '{"action":"continue"}')
	check "'계속' 이 멈춤을 푼다" "$(grep -q '"held":false' <<<"$q"; echo $?)" "$q"
	# 풀린 직후에는 워커가 아직 띄기 전이라 레지스트리가 비어 있다 — 바쁨이 풀릴 때까지 기다린다
	check "풀린 뒤 대기열의 말이 데몬에서 돈다" "$(wait_busy_false "$sid" 40; echo $?)" "busy=$(busy "$sid")"
	check "대화에 첫 말·대기 둘째 순으로 남고 답이 있다" "$(has_answer "$sid" && jq_ 'sys.exit(0 if [i.get("text") for i in v.get("items") or [] if i.get("role")=="user"]==["첫 말","대기 둘째"] else 1)' <<<"$(api GET "/v1/sessions/$sid")"; echo $?)" "$(api GET "/v1/sessions/$sid")"
	teardown
}

# 18. 워커 턴 도중 대기열에 넣고 데몬 재시작 → 대기열이 세션 폴더에서 되살아나고, 살아 있는 워커 턴이 끝나면 새 데몬이 이어서 돈다
#     (대기열이 데몬 메모리에만 있어 재시작하면 사라지던 결함 — queue.rs, 소유자 2026-12-21)
s18() {
	setup 18-queue-restart ask 2
	local sid; sid=$(new_session)
	start_turn "$sid" "첫 말"
	wait_events_has "$sid" ask_user 20
	local code; code=$(turn_code "$sid" "대기 둘째")
	check "도는 턴에 보낸 말은 대기열(202)에 들어간다" "$([[ $code == 202 ]]; echo $?)" "HTTP $code $(head -c 120 "$ROOT/turn2.out")"
	check "대기열이 세션 폴더에 남는다" "$([[ -f "$ROOT/home/sessions/$sid/queue.json" ]]; echo $?)" "$(ls "$ROOT/home/sessions/$sid")"
	restart_daemon
	local st; st=$(api GET "/v1/sessions/$sid" 5)
	check "재시작 뒤에도 대기열이 살아 있다(멈춤 아님)" "$(jq_ 'sys.exit(0 if [q["input"] for q in v.get("queue") or []]==["대기 둘째"] and v.get("held") is False else 1)' <<<"$st"; echo $?)" "$st"
	local ans; ans=$(api POST "/v1/sessions/$sid/answer" 5 '{"id":"q1","answers":[{"selected":["A"]}]}')
	check "살아 있는 워커 턴에 답이 닿는다" "$(grep -q '"answered":true' <<<"$ans"; echo $?)" "$ans"
	check "재시작 뒤 데몬이 대기열의 말을 이어서 돈다" "$(wait_busy_false "$sid" 60; echo $?)" "busy=$(busy "$sid")"
	local st2; st2=$(api GET "/v1/sessions/$sid")
	check "대화에 첫 말·대기 둘째 순으로 남는다" "$(jq_ 'sys.exit(0 if [i.get("text") for i in v.get("items") or [] if i.get("role")=="user"]==["첫 말","대기 둘째"] else 1)' <<<"$st2"; echo $?)" "$st2"
	check "빈 대기열 파일은 지워진다" "$([[ ! -f "$ROOT/home/sessions/$sid/queue.json" ]]; echo $?)" "$(ls "$ROOT/home/sessions/$sid")"
	teardown
}

echo "restart-matrix · xitad=$XITAD · xita=$CLI"
for n in "${@:-1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18}"; do
	for m in $n; do "s$m"; done
done
echo "── PASS $PASS · FAIL $FAIL"
for f in "${FAILED[@]+"${FAILED[@]}"}"; do echo "  ✘ $f"; done
[[ $FAIL == 0 ]]
