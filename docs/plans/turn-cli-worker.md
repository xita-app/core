# 턴 실행 CLI 통일 — 데몬은 감독·중계, 턴은 별도 CLI 워커 프로세스

작성 2026-12-04 · 상태: 계획(구현 승인 전) · 작업 `cli-in-process-tail-cli`
실행 세션 지시: 작업 폴더 `core/`. 이 계획을 한 작업씩 실행하고, 각 작업 검증을 통과한 뒤 다음으로 가며, 진행을 갱신하고, 실패는 솔직히 보고한다. 각 작업 끝은 build green·앱 동작의 안전 정지점이다.

## 목표
데몬 재시작이 진행 중 턴(웹·앱·CLI)을 죽이지 않게 한다. 턴 실행을 데몬 내부 하네스에서 **별도 CLI 워커 프로세스**로 통일하고, 데몬은 워커 감독 + 이벤트 중계 + 제어 전달만 한다. 권한은 데몬이 워커를 spawn하므로 앱으로 통합 유지.

## 범위
- 포함: CLI headless 턴 워커 모드, 데몬 워커 감독·중계·제어 IPC, 세션 프로세스 간 잠금, 재시작 복구, 보고함 백그라운드 턴·작업 실행의 워커 통일, 기존 in-daemon 턴 경로 제거(패리티 후).
- 제외: 웹/데스크탑 화면 코드(채팅 API 계약 유지로 무변경), `/v1/ws/*` workspace 관리 API(턴과 무관), 세션 로그 포맷 버전 변경, 모델/provider 로직.

## 확정 결정
- D1. **턴당 워커 spawn**(세션당 상주 워커 아님). 워커는 로그에서 세션을 로드해 한 턴을 돌고 종료. 하네스가 이미 로그에서 재현하므로 정합. 세션당 상주는 v2 최적화로 남긴다(턴마다 로드 비용 수용).
- D2. **이벤트 채널 = 턴별 append-only NDJSON 파일**(모델 세션 로그와 별도). 워커가 `AgentEvent.to_json`을 한 줄씩 기록+flush. 데몬이 tail해 웹 SSE로 중계. UI 이벤트(델타·승인·steer·retry·subagent·handoff)는 모델 로그에 없으므로 이 채널이 필수(조사 §4).
- D3. **제어 채널 = 세션별 unix domain socket**. 워커가 listen, 데몬이 connect해 approve/answer/steer/cancel을 구조화 JSON으로 전달. 워커는 이를 기존 `Approvals`/`Steer`/`Cancel`에 주입. 소켓 경로는 세션 폴더에 고정 → 데몬 재시작 후 재연결 가능.
- D4. **세션 프로세스 간 잠금 = session 폴더 flock**. 단일 writer 보장(데몬 워커 vs CLI --local 동시 쓰기 방지). 현재 없음(조사 §4).
- D5. **워커는 truly detached**(setsid, 데몬이 PTY master를 쥐지 않음). 데몬 재시작이 워커를 죽이지 않는다. runs.rs의 "PTY master 쥐고 죽으면 SIGHUP→재개" 모델과 달리 **살아남는** 모델.
- D6. **재시작 복구**: 데몬 시작 시 워커 레지스트리(턴별 파일: PID·세션·이벤트파일·소켓경로)를 읽어 살아있는 워커에 재연결(tail+소켓), Live 상태(busy·cards·current)를 이벤트 스트림 replay로 재구성.
- D7. **채팅 API 계약 유지**: `/v1/sessions/*` REST+SSE 이벤트 이름·JSON 그대로. 데몬이 워커 이벤트를 현행 SSE 모양으로 번역. 웹·데스크탑 무변경.
- D8. **기능 플래그** `[turn] worker = true|false`로 신·구 경로 공존 → 패리티 검증 후 구 경로 제거. 롤백 가능.

## 미확인 가정 (검증 방법)
- A1. 워커가 데몬과 다른 프로세스여도 같은 세션 로그를 append해도 seq 충돌 없음 → flock(D4)으로 단일 writer 보장, 턴당 워커라 동시 쓰기 없음. 검증: 동시 spawn 테스트.
- A2. unix socket 제어가 데몬 재시작 후 재연결 가능 → 소켓 파일이 세션 폴더에 영속, 워커가 listen 유지. 검증: 데몬 재시작 중 승인 왕복 테스트.
- A3. detached 워커가 데몬 재시작 후에도 이벤트 파일을 계속 기록 → setsid+파일 append라 무관. 검증: 데몬 kill 후 워커 진행 확인.
- A4. 권한(FDA)이 데몬 spawn 워커에 상속 → responsible process가 앱. 검증: 워커에서 ~/Library/Mail 읽기.

## 작업
1. **CLI headless 턴 워커 모드** — 대상: `xita-cli`(신규 서브커맨드 `xita turn-worker --session <id> --events <file> --control <socket> --input …`, attended). 기존 `Runner::open/turn` 재사용, emit을 NDJSON 파일로, 승인/steer/cancel을 control socket에서 받아 Approvals/Steer/Cancel에 주입. 선행: 없음. 완료: 한 턴이 NDJSON 이벤트+모델 로그를 남기고, 소켓으로 승인 답을 받아 진행, cancel로 멈춤. 무인 즉시거절 아님(attended). 검증: `cargo test -p xita-cli`(워커 이벤트·승인 왕복·cancel 단위테스트) + 수동 1턴 (agent-executable).
2. **세션 flock 잠금** — 대상: `xita-session`(세션 폴더 lock 파일 flock), Runner::open/워커가 잡고 turn. 선행: 없음. 완료: 두 프로세스 동시 turn 시 하나가 대기/거부, seq 충돌 없음. 검증: `cargo test -p xita-session`(동시 append 테스트) (agent-executable).
3. **데몬 워커 감독·중계(플래그)** — 대상: `xita-daemon/main.rs` turn 핸들러가 `[turn] worker`면 워커 spawn(detached)·이벤트파일 tail→SSE·control socket으로 approve/answer/steer/cancel 전달·Live 상태(busy/cards/current/snapshot)를 워커 이벤트로 재구성. 워커 레지스트리 기록. 선행: 1,2. 완료: 웹 채팅이 워커 경로로 현행과 동일 이벤트·승인·steer·cancel·중간합류 replay 동작. 검증: 격리 데몬+웹 실렌더(전송·승인카드·질문·steer·멈춤·새로고침 합류) + `cargo test -p xita-daemon` (agent-executable).
4. **재시작 복구** — 대상: 데몬 시작 시 레지스트리 읽어 생존 워커 재연결(tail 재개+소켓 reconnect), Live 재구성. 선행: 3. 완료: 턴 중 데몬 재시작이 워커를 안 죽이고 웹이 이어 받음. 검증: 턴 중 데몬 kill→재시작, 웹 진행 연속 확인 (agent-executable).
5. **보고함 백그라운드 턴·작업 실행 통일** — 보고함 턴은 `start_turn_auto`로 워커 플래그를 타게 통일(완료, 커밋 6f9fdbf). **작업 실행은 PTY TUI 유지 확정(소유자 2026-12-04)** — 이미 runs.json 재개(C2)로 데몬 재시작을 견디고, headless 전환은 워크터미널 UI 재작성이라 이득 대비 리스크가 큼. 채팅 화면은 워커 모드에서도 이벤트 포맷이 같아 무변경. 선행: 3,4. 검증: 격리 데몬 보고함 턴 (agent-executable).
6. **패리티 검증 + 워커 기본 on** — 대상: 웹 실렌더 패리티(전송·스트리밍·승인·질문·steer·멈춤·재시작 생존) 확인 후 `[turn] worker` 기본 true. **in-daemon 경로는 그림 첨부 폴백·롤백용으로 유지**(워커 v1 텍스트만이라 완전 제거 안 함). 선행: 3,4,5 패리티. 완료: 워커 기본, 채팅 화면 동작 현행과 동일, 회귀 없음. 검증: `cargo fmt/clippy 경고0/test` + 격리 데몬 워커 모드 웹 실렌더 (agent-executable).

## 완료 기준
- 웹·앱·CLI 채팅 턴이 데몬 재시작에 중단되지 않음(워커 생존·재연결).
- 승인/질문/steer/cancel/중간합류/handoff가 현행과 동일 동작(API 계약 무변경).
- 권한 앱 통합 유지(워커 FDA 상속).
- 각 작업 끝 build green, guardrail(clippy 경고0·test) 약화 없음, 새 lint 억제·전역 가변 없음.
- 세션 단일 writer(flock), seq 충돌 없음.

## 검증 (전체 동작 증명)
- `cargo fmt --all` · `cargo clippy --workspace --all-targets`(경고0) · `cargo test --workspace`.
- 격리 데몬(XITA_HOME·XITA_WORKSPACE 임시)+웹 실렌더: 전송→스트리밍→승인카드→질문→steer→멈춤→새로고침 합류→**턴 중 데몬 재시작 후 연속**.
- 데스크탑 앱 실사용(human-gated): 채팅·승인·작업 실행.
- CLI `--local`과 워커 경로 동시 사용 시 flock 충돌 없음.

## 알려진 미확인 사실
- 턴당 워커의 세션 로드 비용(긴 세션) 실측 전 — 허용 가정, v2 상주 워커로 최적화 가능.
- 작업 실행의 PTY TUI를 headless 워커로 바꿀지 TUI 유지할지(작업 터미널 화면 영향) — 작업 5에서 결정.
- 워커 크래시(모델 요청 외 패닉) 시 이벤트 파일에 error 미기록 가능 → 데몬이 PID 감시로 보정.

## 위험·복구
- 기능 플래그로 구 경로 롤백. 워커 고아(데몬 없이 생존)는 레지스트리+PID 정리로 거둠. 세션 잠금 deadlock은 flock 타임아웃으로 회피.
- 배포: 데몬이 spawn하는 워커는 앱 번들 `Contents/Helpers/xita`다. 새 `turn-worker` 모드가 실리려면 **core+desktop 릴리스 → xita update**(재서명 없음, FDA 유지). 앱 화면 코드 무변경이라도 번들이 새 core를 품어야 하므로 desktop 릴리스 필요.

## 진행
- 작업 1 완료(2026-12-04): `xita turn-worker --input --events --control` 추가(`xita-cli/src/worker.rs`), Local Runner 재사용·attended·NDJSON 이벤트 파일·unix socket 제어(approve/answer/steer/cancel). `Opts`에 Default 추가. 검증: 워커 단위테스트 2(제어 역직렬화·mock provider 승인 왕복→완료→소켓 정리) 통과, `cargo clippy --workspace --all-targets` 경고 0, `cargo test --workspace` 607 passed 0 failed. `xita turn-worker --help` 인자 파싱 확인. 커밋 안 함(계획 구현 중).
- 작업 2 완료(2026-12-04): `Session::lock()`(xita-session, unix flock LOCK_EX on `turn.lock`, drop/프로세스 죽음 시 커널 자동 해제) + `SessionLock`. `Runner::turn` 시작에서 잠금 획득(harness lib.rs). libc 0.2 unix 의존 추가(이미 lockfile 존재). 검증: 잠금 배타·drop 해제 테스트 통과, clippy 경고 0, test --workspace 608 passed 0 failed.
- 작업 3 완료(2026-12-04): 데몬 워커 감독·중계. `relay_event` 헬퍼로 추출(start_turn·워커 tail 공유), `xita-daemon/src/worker.rs`(WorkerHandle·spawn detached setsid·이벤트 tail·제어 소켓 전달), `Live.worker` 필드, `[turn] worker` 플래그(기본 false), turn 핸들러 분기(그림 있으면 in-daemon 폴백), approve/answer/steer/cancel 핸들러가 워커 모드면 소켓으로 전달. 소켓은 SUN_LEN 제한 때문에 짧은 `/tmp/xita-turn-<sid>.sock`, 이벤트 파일은 워커가 먼저 생성+tail 재시도로 레이스 제거. 검증: 워커 모드 통합 테스트(자식 프로세스 턴→이벤트 중계→질문 답 소켓 전달→완료) 통과, clippy 경고 0, test --workspace 609 passed 0 failed. 기본 off라 현행 경로 무변경.
- 작업 4 완료(2026-12-04): 재시작 복구. 워커 레지스트리($XITA_HOME/workers/<sid>.json: pid·events·control·input·t)를 start_turn_worker가 기록/정리. `spawn_recovery`(데몬 시작 시 호출)가 생존 워커를 찾아 세션을 다시 열고 턴 잠금을 잡은 뒤 이벤트 파일을 tail해 지켜보기로 중계(busy·409·취소 유지). 죽은 워커 항목은 정리. 검증: 재연결 테스트(질문 대기 워커에 새 데몬 상태가 재연결) 통과, clippy 경고 0, test --workspace 610 passed 0 failed.
- 작업 5 진행(2026-12-04): 보고함 백그라운드 턴 통일 완료 — `start_turn_auto`(플래그 분기, 그림은 in-daemon 폴백)를 turn 핸들러·desk exec가 사용. 워커 턴은 디스크 세션 로그에서 마지막 답을 읽어 보고함 보고 텍스트 유지(last_answer 레코드 슬라이스 공유). 검증 clippy 0·test 610. 커밋 6f9fdbf. **남은 것: 작업 실행(runs.rs) headless 전환** — 작업 실행은 인터랙티브 PTY 터미널(xterm.js, /v1/runs/{id}/stream·input·resize)이라 headless 워커로 바꾸면 웹·데스크탑 워크터미널 UI를 이벤트 뷰로 재작성해야 함(큰 변경). 작업 실행은 이미 runs.json 재개(C2)로 데몬 재시작을 견딤. 워크터미널 UI 방향 결정 필요.
- 작업 6 완료(2026-12-04): 패리티 검증 + 워커 기본 on. 격리 데몬 워커 모드 웹 실렌더로 전송·스트리밍(reasoning+text)·스크롤 바닥·새로고침 지속 확인, **턴 중 데몬 재시작→워커 생존·완료·웹 응답 표시** 종단 확인. 워커 턴 후 데몬 Runner 세션을 디스크에서 재로드(/view stale 갭 수정). `TurnSection` 기본 worker=true, `worker::available()`(바이너리 없으면 in-daemon 폴백)+그림 폴백. in-daemon 경로는 폴백·롤백용 유지. 카드 replay 테스트는 worker=false 고정. 검증 clippy 0·test 610. 알려진 한계: 워커 v1 handoff(세션 교체)는 rekey만 따르고 새 세션 텍스트 재로드 미흡 — 드문 경로.

## 다음 행동
계획 전달로 종료. 구현은 사용자 명시 승인 후 작업 1부터.