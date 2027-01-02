# XITA 에이전트 OS 도메인 지도

## 현황

- **지금**: 베타로 쓰는 중. 터미널·맥 앱·웹에서 말로 시키면 제품 기록과 작업, 배포까지 이어진다.
- **된 것**: 말로 기록하고 되돌리기, 제품 분석과 보고함 제안, 맡긴 작업의 처리·검수, 검증을 통과해야 턴을 끝내는 게이트, 겹치는 작업은 분리 폴더에서 하고 버튼으로 합치기, 승인하면 스토어 배포까지.
- **남은 것**: 모바일앱, 민감한 작업은 로컬 모델만 쓰기, 홍보 글 게시.
- **최근 바뀐 것**: 2027-01-02 검증을 돌렸는데도 막히던 턴을 줄이고, 같은 보고를 두 번 보내지 않으며, 모델 제공사로 보내던 운영 기록을 끈다.
- **정할 것**: XITA 를 제품으로 팔지, 화면마다 답하는 방식을 어디에 둘지.
<!-- milestones:start -->
<!-- milestones:end -->

## 한눈 지도

초록은 됨, 점선은 계획 `[미구현]`.

```mermaid
flowchart TB
  subgraph S["화면 (얇은 창)"]
    S1["xita cli (ratatui)"]:::done
    S2["xita 데스크탑 (SwiftUI, 관리 화면)"]:::done
    S4["xita 웹 (/app)"]:::done
    S3["xita 모바일앱 [미구현]"]:::plan
  end
  subgraph G["xitad (127.0.0.1:4317, LaunchAgent)"]
    G1["세션·에이전트 루프 + 도구 (검증 게이트)"]:::done
    G2["workspace 코어: 기록·journal·리비전"]:::done
    G3["포트폴리오 수집·규칙 신호 (refresh_hours)"]:::done
    G4["맡긴 작업: 처리·분리 폴더·검수·합치기"]:::done
    G5["민감한 작업은 로컬 모델만 [미구현]"]:::plan
  end
  subgraph D["저장"]
    D1["~/.xita-workspace (Markdown)"]:::done
    D2["$XITA_HOME (세션·메모리·하네스)"]:::done
  end
  subgraph X["외부"]
    X1["LLM: provider 프리셋 (ollama·Alibaba·z.ai·Claude·opencode 무료)"]:::done
    X2["Play·App Store·AdMob·GitHub·Linear"]:::done
    X3["커뮤니티 홍보 게시 [미구현]"]:::plan
  end
  S --> G1 --> G2 --> D1
  G1 --> D2
  G3 --> G1
  G3 --> G4 --> G1
  G1 --> X1
  G5 -.-> X1
  G2 --> X2
  G2 -.-> X3
  classDef done fill:#1a7f37,stroke:#1a7f37,color:#ffffff
  classDef plan fill:#f6f8fa,stroke:#6e7781,color:#24292f,stroke-dasharray:4 3
```

**워크플로우:** [workflow.html](./workflow.html)을 브라우저에서 열면 "말로 기록", "말로 배포", "먼저 조언"과 예외 4개 시나리오가 재생된다.

---

아래는 자세한 내용이다.

> 대상 사용자: 앱 여러 개를 혼자 운영하는 개발자(소유자 1인) · 수익 모델: 없음, 개인 도구 `[가정]` (관리 대상 앱의 AdMob 수익을 극대화하는 것이 목적) · 플랫폼: CLI, macOS 데스크톱, 모바일, 웹 콘솔 · 작성일: 2026-10-21 · 코드 동기화: 2026-11-01 (xita-app/core·desktop)
> `[가정]` 확인 안 된 전제 · `[추정]` 출처 없는 값 · `[확인 필요]` 출시 전 반드시 검증 · `모름` 도메인 공백
> `[코드: 경로]` 코드에서 확인 (`xita-app/…` 는 `~/workspace/xita-app` 기준 현행 코드, `apps/…`·`rust/…`·`macos/…` 는 옛 xita 저장소. 옛 경로는 2026-10-21 기록) · `[미구현]` 기획엔 있고 코드엔 없음

**방향 한 줄:** 사람은 상태만 보고 말로 시킨다. 에이전트는 말을 **작업 요청(Operation)**으로 바꾸고, 코어는 정책에 따라 자동 반영할지 승인을 받을지 정한다. 모든 화면(xita cli·xita 데스크탑·xita 웹·xita 모바일앱)은 같은 코어에 붙는 얇은 창이다.

**지금 코드 (2026-11-01):** Rust 데몬 `xitad` 하나가 세션·도구·workspace·포트폴리오 수집을 맡고, xita cli·xita 데스크탑·xita 웹이 HTTP·SSE로 붙는다. 말은 Operation 상태기계가 아니라 `xita_*` 기록 도구 호출로 바로 쓰이고, 쓰기마다 journal(`op_id`)이 남아 `xita_undo`로 되돌린다. 승인은 SHIPPED 이동과 도구 실행 모드(auto·ask·plan)에만 있다. xita 모바일앱은 아직 xitad에 붙지 않는다.

## 렌즈 표

| 렌즈 | 내용 | 신뢰 | 출처 |
| --- | --- | --- | --- |
| 1. 주체 | 소유자(유일한 사람), 에이전트, 코어, 외부 실행 대상(Play·AdMob·커뮤니티), LLM 제공사, 코딩 에이전트(opencode·codex·claude code·qwen-code) | 높음 | [코드: xita-app/core/crates/xita-ws/src/agent.rs] |
| 2. 핵심 루프 | 말한다 → 기록·실행된다 → 대시보드로 확인 → 조언을 받는다 → 다시 말한다 | 높음 | [코드: xita-app/core/crates/xita-harness/src/work_tools.rs], [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs] |
| 3. 상태 수명주기 | 승인 요청(proposal kind ACTION: pending→approved→applied·failed·running / rejected / expired) + Change 상태(IDEA→PLAN→BUILD→REVIEW→SHIP_READY→SHIPPED) | 높음 | [코드: xita-app/core/crates/xita-domain/src/work.rs] |
| 4. 숫자 규칙 | 수집 주기, 재시도, 승인 만료, 자동 반영 기준, 신호 기준값 | 중간 | [코드: xita-app/core/crates/xita-harness/src/config.rs], [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs] |
| 5. 돈 흐름 | 들어옴: AdMob, Play 판매 보고서, 수동 판매 입력. 나감: LLM 구독·토큰, M5 전기, 스토어 수수료 | 중간 | [코드: xita-app/core/crates/xita-daemon/src/portfolio/revenue.rs], [코드: xita-app/core/crates/xita-daemon/src/portfolio/sales.rs] |
| 6. 예외·어뷰징 | 잘못 알아들음, 프롬프트 주입(홍보 댓글·웹 내용), 모델 전부 실패, 외부 실행 실패, 동시 수정 | 낮음 | 아래 표 |
| 7. 운영·CS | 1인. 사람이 할 일은 승인과 확인만. 키 갱신, 쿼터 소진 대응이 남음 | 중간 | 아래 표 |
| 8. 규제 | 스토어 정책, AdMob 무효 트래픽, 커뮤니티 홍보 규칙, LLM 제공사 데이터 정책 | 낮음 | [확인 필요] |
| 9. 고유 렌즈 | ① 에이전트 런타임(harness)과 모델 라우팅 ② 화면 배포·설치 형태 | 중간 | 조사 결과 |

## 1. 주체

```mermaid
sequenceDiagram
  actor O as 소유자
  participant S as 화면
  participant A as 에이전트
  participant C as 코어
  participant L as LLM
  participant X as Play·AdMob
  O->>S: "버스웬 다크모드 넣고 내부 테스트 올려"
  S->>A: 메시지 + 보고 있던 화면
  A->>L: 맥락 + 도구 목록
  L-->>A: 작업 요청 2건
  A->>C: Change 생성, 배포 요청
  C-->>S: 기록 완료 1건, 승인 대기 1건
  O->>S: 승인
  C->>X: 내부 테스트 업로드
  C-->>S: 결과 한 줄
```

- **사람은 소유자 한 명.** 권한·멀티 테넌트는 필요 없다. 데몬 인증은 `$XITA_HOME/daemon.token` Bearer 하나다 [코드: xita-app/core/crates/xita-daemon/src/main.rs]. "기기"는 동기화 요청의 `DeviceIdentity`(맥·iOS·안드로이드)로만 있고, 기기별 토큰은 `[미구현]` [코드: xita-app/core/crates/xita-ws/src/sync.rs].
- **코딩 에이전트는 별도 주체로 유지.** handoff 마크다운을 만들어 opencode·codex·claude code·qwen-code에 넘긴다(실행은 opt-in) [코드: xita-app/core/crates/xita-ws/src/agent.rs]. xita cli 자신도 `xita_work_start`로 handoff를 받아 일하고 `xita_work_finish`로 마친다 [코드: xita-app/core/crates/xita-harness/src/work_tools.rs].
- Play 업로드(배포)는 2026-11-02 옮겼다. 에이전트 요청은 승인 뒤 데몬이 실행한다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/deploy.rs]. 홍보 게시는 아직 없다 `[미구현]`.

## 2. 핵심 루프

```mermaid
flowchart LR
  A["말하기 (어느 화면이든)"] --> B["작업 요청으로 변환"] --> C["자동 기록 / 승인 후 실행"] --> D["대시보드·한 줄 보고"] --> E["주기 조언"] --> A
```

- 지금 코드의 한 바퀴: 말한다 → `xita_*` 도구가 workspace에 바로 쓰고 `op_id` 한 줄 보고 → xita 데스크탑이 같은 workspace를 보여 준다 → 데몬이 수집·규칙 신호·조언을 만든다 [코드: xita-app/core/crates/xita-harness/src/work_tools.rs], [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs].
- 첫 바퀴: 설치 직후 "내 프로젝트 보여줘" 한 마디로 현황이 나와야 한다. planner import는 옛 TS 서버에만 있고 옮기지 않았다 `[미구현]` [코드: xita-app/core/AGENTS.md].
- 할 일 진행 (2026-11-02): xita 데스크탑·xita 웹 '작업 시작' → 모델·effort 고르기 → xitad 가 PTY 에서 `xita chat -p -m -e "/work <id>"` 를 띄운다 → 제품 화면 '만드는 중'·'작업 보드'에서 그 터미널을 앱 안에서 본다. 실행 목록은 `$XITA_HOME/runs.json` 에 남아 데몬이 다시 떠도 할 일의 `agent_session` 으로 이어 간다 [코드: xita-app/core/crates/xita-daemon/src/runs.rs], [코드: xita-app/desktop/Sources/XitaManage/Views/WorkRuns.swift].
- 겹침·검수·합치기 (2026-12-28): 같은 저장소에서 작업이 돌고 있으면 새 작업은 분리 폴더(git worktree)에서 하고, 원래 브랜치에 넣는 것은 작업 보드의 '합치기' 버튼으로만 한다(커밋 → 최신 위로 옮기기 → 검증 → 빨리감기). 보고함에서 맡긴 작업이 코드를 바꾸면 다른 모델의 새 세션이 요청과 변경만 보고 검수하고, 재현된 문제는 만든 세션에 2번까지 돌려보낸다. 배포는 원래 폴더에서만 한다 [코드: xita-app/core/crates/xita-daemon/src/worktree.rs], [코드: xita-app/core/crates/xita-daemon/src/desk/check.rs].
- 분리 폴더의 작업 기록 (2027-01-02): 데몬이 분리 폴더에서 시작한 할 일은 그 폴더(`run_dir`)를 기준으로 시작 커밋과 변경을 모은다. `run_dir`이 없으면 제품 폴더를 쓴다 [코드: xita-app/core/crates/xita-harness/src/work_tools.rs].
- 턴 마감 검증 (2027-01-02): `shell` 로 돈 검증 명령은 `check_probe` 가 그 명령만의 종료 코드를 남긴다. 옵션·파이프·`&&` 로 묶은 전체 테스트도 인정하고, 범위를 줄인 실행·백그라운드·다른 폴더 실행은 인정하지 않는다. 지문은 커밋·스테이징과 무관한 내용 기준이며, 막을 때는 앞 보고를 되풀이하지 말라고 알린다 [코드: xita-app/core/crates/xita-harness/src/verify.rs], [코드: xita-app/core/crates/xita-harness/src/check_probe.rs], [코드: xita-app/core/crates/xita-harness/src/fs_tools.rs].
- 자가 관리 (2026-11-03): 수집 뒤 데몬이 스스로 출시·버전을 스토어 빌드에 맞추고, 출시된 할 일을 SHIPPED, AI 판정(확신 0.8 이상)으로 끝난·불필요 할 일을 정리, 별점 3 이하 리뷰와 효과 큰 조언을 할 일(IDEA)로 만든다. 모두 journal·`monitor/autopilot.jsonl` 에 남아 되돌릴 수 있다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/autopilot.rs]. 같은 날 확장: 크래시·AI 코드 리뷰 결함 할 일, 주 1회 Play 경쟁 앱 조사(할 일 + 인사이트), 주 1회 GitHub 트렌딩·Show HN 에서 새 제품 아이디어(메모함 → 기획 위저드). 같은 날 2차: 경쟁 조사는 제품 문서(README·docs·planner 기획서)로 제품 성격·플랫폼·기능 검색어를 먼저 정리하고 Google Play·App Store·Mac App Store·웹(Aside 브라우저 에이전트)을 함께 본다. 새 제품은 App Store 한국 차트·Aside 웹 신호를 더한다. AI 일마다 섹션별 모델(`[portfolio.models]`: 할 일 정리·리뷰·코드 리뷰·경쟁 조사·새 제품·기획 위저드·정리 담당)을 고른다. 한 바퀴는 조사원들이 동시에 조사만 하고 정리 담당 하나가 겹치는 제안을 합쳐 한 번에 쓴다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/models.rs].
- 다시 오는 이유: `refresh_hours`(기본 6시간) 수집 뒤의 조언과 규칙 신호 [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs].

## 3. 상태 수명주기

신규 핵심 객체 **Operation(작업 요청)**. 2026-11-02 구현은 둘로 나뉜다: 바로 쓰는 기록은 journal(되돌리기), 승인이 필요한 일(정책표)은 승인 요청 문서(`proposals` kind ACTION)가 상태기계다 [코드: xita-app/core/crates/xita-domain/src/approvals.rs]. 하나의 Operation 객체로 합치는 일은 `[미구현]`.

```mermaid
stateDiagram-v2
  state "받음" as Received
  state "제안됨" as Proposed
  state "분류됨" as Classified
  state "자동 반영" as Applied
  state "승인 대기" as AwaitingApproval
  state "승인됨" as Approved
  state "실행 중" as Executing
  state "완료" as Done
  state "거절·만료" as Rejected
  state "되돌림" as Reverted
  state "실패" as Failed
  [*] --> Received
  Received --> Proposed: 모델이 해석
  Received --> Failed: 모델 전부 실패
  Proposed --> Classified: 정책표 판정
  Classified --> Applied: 기록성 작업
  Classified --> AwaitingApproval: 외부·파괴적 작업
  AwaitingApproval --> Approved: 소유자 승인
  AwaitingApproval --> Rejected: 거절 또는 만료
  Approved --> Executing
  Executing --> Done: 성공
  Executing --> Failed: 외부 오류
  Applied --> Done
  Applied --> Reverted: 그거 아니야
  Done --> [*]
```

**지금 코드에 있는 것 (Operation 상태기계 대신):**

| 개념 | 실제 | 근거 |
| --- | --- | --- |
| 에이전트 쓰기 기록 | journal `{op_id, ts, summary, kind, id, before, undone}` → `.xita/agent-ops.jsonl`. 상태 필드 없이 `undone` 하나 | [코드: xita-app/core/crates/xita-domain/src/journal.rs] |
| 되돌리기 (Reverted) | `xita_undo`·`POST /v1/undo` 가 쓰기 전 내용을 새 리비전으로 복원, 새 문서면 삭제, `AGENT_UNDO` 이벤트 | [코드: xita-app/core/crates/xita-domain/src/journal.rs], [코드: xita-app/core/crates/xita-daemon/src/main.rs] |
| 자동 반영 / 승인 분류 (Classified) | 분류 단계 없음. 기록성 도구는 바로 쓰고, `NEEDS_APPROVAL = ["SHIPPED"]` 만 막는다 | [코드: xita-app/core/crates/xita-domain/src/work.rs] |
| 도구 실행 승인 | 모드 `auto`(기본)·`ask`·`plan`, 결정 Allow·Always·Remember·Deny. 업무 종류와는 무관 | [코드: xita-app/core/crates/xita-harness/src/permissions.rs] |
| xita 데스크탑 변경 | `OperationEngine` 판정 Safe·SafeNonOverlap·Conflict·Rejected, 결과 APPLIED·DEDUPED·CONFLICT·REJECTED | [코드: xita-app/core/crates/xita-ws/src/operation.rs] |

Change 수명주기: IDEA·PLAN·BUILD·REVIEW·SHIP_READY·SHIPPED·PAUSED·CANCELLED [코드: xita-app/core/crates/xita-domain/src/work.rs]. SHIPPED·CANCELLED가 끝 상태다. 같은 전이표가 `xita-domain`과 `xita-ws`에 따로 있다 [코드: xita-app/core/crates/xita-ws/src/lifecycle.rs].
- SHIPPED: 에이전트는 못 옮긴다(오류 "소유자 승인 필요"). 사람은 xita 데스크탑에서 REVIEW·SHIP_READY일 때 `POST /v1/ws/changes/{id}/approve`로 승인한다 [코드: xita-app/core/crates/xita-ws/src/operation.rs], [코드: xita-app/core/crates/xita-daemon/src/ws.rs].
- 승인 요청은 `proposals/` 문서(kind ACTION, `action`·`target`·`params`·`expires_ms`)이고, 만료는 24시간(`[approval] expire_hours`) [코드: xita-app/core/crates/xita-domain/src/approvals.rs].

## 4. 숫자 규칙

| 규칙 | 공식 후보 | 파라미터 | 기준값 | 설정값화 |
| --- | --- | --- | --- | --- |
| 수집·조언 주기 | A: 고정 N시간 / B: 신호 있을 때만 알림(침묵 규약) | `config.toml [portfolio] refresh_hours`, `advice_hours` | 수집 6시간(0이면 끔), 신호가 그대로면 24시간 안에는 AI 조언을 다시 받지 않음 [코드: xita-app/core/crates/xita-harness/src/config.rs], [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs] | 예 (구현) |
| 모델 실패 대기 | A: 고정 cooldown / B: 지수 백오프 | `[retry] attempts·base_ms·max_ms·jitter` | B 구현: 2회, 500ms→최대 10초, jitter 0.1, `Retry-After` 우선, 일시 오류 5종만. 그래도 실패한 턴은 모델 대체 순서의 다음 모델로 이어서 돌린다(결정 D4, 하네스 턴 단위, 기본 빈 목록. 순서는 `/fallback`·xita 데스크탑·xita 웹 설정에서 지정 → settings.toml `fallback`, 없으면 `[fallback] chain`) [코드: xita-app/core/crates/xita-harness/src/settings.rs] `fallback_chain`, [코드: xita-app/core/crates/xita-harness/src/config.rs], [코드: xita-app/core/crates/xita-harness/src/lib.rs] `fall_back` | 예 (구현) |
| 자동 반영 범위 | A: 종류별 정책표 / B: 모델 확신도 임계값 / C: A+B | 작업 종류, 확신도 | A 구현: `[approval] require = ["work.ship", "release.complete", "deploy"]`, 나머지 기록은 바로 쓰고 `xita_undo` [코드: xita-app/core/crates/xita-domain/src/approvals.rs] | 예 (구현) |
| 승인 만료 | A: 만료 없음 / B: N시간 후 만료 | 만료 시간 | B 구현: `[approval] expire_hours = 24`, 데몬이 30초마다 만료 처리 [코드: xita-app/core/crates/xita-daemon/src/approvals.rs] | 예 (구현) |
| 모델 창 크기 | A: provider 공통값 / B: 모델별 최대 | 모델별 컨텍스트 | B 구현 (2026-11-02 소유자 요청): models.dev `limit.context` — 같은 provider → 이름이 이어지는 provider → 과반 값, 없으면 공통값. `/context-window` 가 마지막에 덮는다 [코드: xita-app/core/crates/xita-harness/src/model_limits.rs] | 예 (구현) |
| 대화 → 기록 정리 시점 | A: 매 턴 / B: 대화 종료·N분 무응답 / C: 명시적 "정리해" | 대기 시간 | 추천 B+C `[가정]` | 예 |
| 루프·컨텍스트 설정값 | 설정 | `max_parallel`, `max_steps`, `[spill] max_inline_chars`, `[context] retain_ratio`, `[memory] index_max_chars`, `[product] brief_items`, `[models] max_age_days`·`providers` | 10, 0(무제한), 50,000자, 0.16, 25,000자, 15, 365일·zai·alibaba(적은 provider 의 받아 온 모델 목록은 출시 시각 최신순, 이보다 오래된 모델은 뺌, 0=거르지 않음) [코드: xita-app/core/crates/xita-harness/src/config.rs] | 예 (구현) |
| 분석 섹션의 추론 강도 | A: 채팅에서 마지막에 쓴 값 / B: 섹션 기본값 / C: 모두 최고 | 채팅 설정과 분석을 떼어 놓는다 | B 구현 (2026-12-28, 소유자 요청): 정한 값 → 섹션 기본값(할 일 정리 low, 나머지와 조언 medium). 정답을 아는 문제 5개로 재니 low·medium·high 가 결함을 똑같이 찾았다. 추천 모델은 계열로 적고 연결된 것 중 최신 버전을 고른다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/models.rs] `default_effort`·`newest` | 예 (구현) |
| explore 자식의 추론 강도 | A: 세션 effort 그대로 / B: 능동형 — 낮은 단계로 시작해 품질 신호가 나면 올림 / C: 심판 모델이 품질을 판정 | 모델 호출을 더 쓰지 않고 로그에서 판정 | B 구현 (2026-11-25, 소유자 결정): `[subagent] adaptive_effort = true`, `effort_floor = "low"`, `settle_steps = 3`, `budget_steps = 30`. 올림 신호는 도구 실패·같은 호출 반복·찾기 실패 2회 연속·예산 초과·빈 보고·반복 종료·도구 호출 0회·근거 없음·`ESCALATE` 이고 상한은 세션 effort. 근거 A/B 실험(2026-11-23): 같은 조사 low 71초·medium 126초·max 214초, 정답 5/5 동일 [코드: xita-app/core/crates/xita-harness/src/adaptive.rs] | 예 (구현) |
| 서브에이전트 난이도·모델 (`weight`) | A: 오케스트레이터가 모델·effort 를 직접 지정 / B: 난이도만 고르고 값은 하네스가 매핑 / C: 신호 적응만 | 판단이 단순·일관되고 범위는 코드가 보장 | B 구현 (2026-11-25): `agent` 도구에 `weight`(light·normal·heavy). 모델은 언제나 세션 모델(explore 의 자동 선택은 아래 행). general 은 light·normal 이 세션 effort 한 단계 아래부터 적응(`[subagent] general_step_down = true` — A/B glm-5.3·세션 max: 세션 값 3회·한 단계 아래 3회 모두 통과, 자식 모델 시간 64→54초, 과제 1개라 표본 작음), heavy 는 세션 값. effort 가 세션 값을 넘지 않는 것은 컨트롤러 상한이 보장 [코드: xita-app/core/crates/xita-harness/src/subagent.rs] | 예 (구현) |
| explore 자식의 모델 자동 선택 | A: 이름(flash)·출시일 / B: 세션 로그의 스텝당 초 중앙값 / C: 자동 선택 안 함 | 속도만 보고 고르면 조용히 틀린 모델로 간다 | B 를 구현하고 **기본은 꺼둠** (`[subagent] model_routing = false`). 2026-11-25 실험 — flash 라고 빠르지 않다(glm-5.3-flash 가 glm-5.3 보다 느림), 어려운 8문항에서 glm-5.3-flash 0/8(보고는 "검토 완료"), deepseek-v4.1-flash 8/8·8/8. 켜면 후보(models.dev 에서 폐기 안 됨·도구 호출 지원) 중 표본 30개 이상이고 부모의 0.85배 이하인 가장 빠른 것. `[subagent] explore_model` 로 고정(이 스위치와 무관). 켜기 전에 "정답 아는 과제로 자격 확인" 장치가 먼저다(후속) [코드: xita-app/core/crates/xita-harness/src/model_speed.rs] | 아니오 (자격 장치 남음) |
| auto 모드의 권한 범위 | A: 프로젝트 수준도 재확인(2026-11-04) / B: full access — 시스템·홈 파국만 재확인 / C: 전부 묻지 않음 | 모드 이름의 뜻에 충실 — auto 는 "묻지 않고 실행", 파국만 사람에게 | B 구현 (2026-11-26, 소유자 결정 xita-d-auto-full-access): 허용 폴더 밖 쓰기·인증 파일 읽기·쓰기·프로젝트 수준 위험 작업은 묻지 않고, 변경을 버리는 git 은 백업 뒤 진행한다. 묻는 것은 시스템·홈 파국만(sudo·디스크 지우기·끄기·curl\|sh·launchctl 언로드·홈 전체·홈 핵심 폴더·다른 사용자의 홈·/Applications·볼륨 하나 삭제·시스템 폴더·셸 설정·LaunchAgents 쓰기). ask·plan 은 그대로. 허용 폴더 밖을 실제로 다 쓰려면 전체 디스크 접근 권한이 데몬에 있어야 한다(할 일: xitad 를 SMAppService 로 등록해 Xita 앱 하나로 묶기) [코드: xita-app/core/crates/xita-harness/src/danger.rs, permissions.rs] | 예 (구현) |
| 질문 카드 글 복사 | A: 단추(글 선택 불가) / B: 글 줄 + 누름은 감시로 판정 / C: 복사 키만 | 드래그 복사가 되면서 누르기가 깨지지 않아야 | B (2026-11-25, 소유자 요청): 앱·웹은 선택지 줄을 단추가 아닌 글 줄로 — 앱은 앱 이벤트 감시로 4pt 안 움직인 누름을 고르기로 보고, 웹은 카드 안 글을 고른 채 놓은 누름을 답으로 보지 않는다. cli 는 `c`(한글 자판 `ㅊ`)로 질문·선택지 복사. 확인 카드 줄은 그대로 [코드: xita-app/desktop/Sources/XitaAgent/ChatViews.swift, xita-app/core/crates/xita-daemon/web/app.js, xita-app/core/crates/xita-cli/src/tui.rs] | 예 (구현) |
| AI 사용량 화면 · `GET /v1/usage` | A: CLI 에서만 조회 / B: 데몬이 조회해 앱·웹이 같은 API 로 그림 / C: 각 화면이 직접 provider 호출 | 키는 데몬만 쓰고 응답에 비밀이 없게 — 앱·웹은 같은 API | B 구현 (2026-11-26, 소유자 요청): 데몬이 연결된 provider 별로 5시간·주간(·월간) 창의 사용률·초기화 시각과 지금 페이스의 소진 예상(expected = 경과/창길이×100, eta = (100−actual)/(actual/경과))을 5분 캐시로 돌려준다. Z.AI 코딩 플랜(키)·Claude 구독(Claude Code 로그인, macOS 키체인)은 되고, Alibaba Token Plan 키는 사용량 API 인증이 안 돼 "지원 안 함", 그 밖도 같다. 어느 기기에서든 읽을 수 있게 둠(`/v1/providers` 와 달리 쓰기가 없음). 사이드바 메뉴 "AI 사용량" [코드: xita-app/core/crates/xita-daemon/src/usage.rs, web/app.js, xita-app/desktop/Sources/XitaManage/Views/UsageView.swift] | 예 (구현) |
| xita cli 작업 정체 (`agent-stall`) | 고정 일수 | 정체 일수 | 4~14일 (15일부터는 기존 `stale`) [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs] | 아니오 (기존 규칙 신호와 같이 상수) |
| 가져온 이슈 상태 조회 | 수집마다 열린 할 일의 이슈만 | 한 번 최대 개수 | 30개, 동시 4개, 한 건 15초 제한. GitHub 토큰 없는 한도 시간당 60회 안쪽 [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs] | 아니오 |

주기별 하루 점검 횟수 = 24 / 주기(시간). AI 조언 호출은 신호가 바뀌었거나 `advice_hours`가 지났을 때만이라 이 값이 상한이다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs].

```mermaid
xychart-beta
  title "점검 주기별 하루 점검 횟수"
  x-axis "주기(시간)" [0.5, 1, 2, 3, 6, 12]
  y-axis "회/일" 0 --> 50
  line [48, 24, 12, 8, 4, 2]
```

## 5. 돈 흐름

값은 상대 비율이 아니라 **구조만** 보이기 위한 동일 가중치다. 실제 금액은 제품마다 다르다 (xita 의 수익 화면에서 본다).

```mermaid
sankey-beta
AdMob,"소유자 수익",10
"Play 판매 보고서·수동 판매","소유자 수익",10
"소유자 수익","LLM 구독 (z.ai·Alibaba)",6
"소유자 수익","M5 전기·장비",4
"소유자 수익","스토어 등록비·수수료",4
"소유자 수익",순이익,6
```

- **XITA 자체는 돈을 벌지 않는다** `[가정]`. 그래서 핵심 숫자는 "AI 비용 ≤ 늘어난 수익"이다. 옛 TS 서버에는 무료·로컬 우선 라우팅이 있었지만 [코드: apps/server/app/v4/ai_router.ts], 현행 코드에는 비용·민감도 기준 자동 라우팅이 없다 `[미구현]`. 조언 모델은 `advice_provider`로 고르고, 토큰 가격은 `pricing.rs`가 계산한다 [코드: xita-app/core/crates/xita-harness/src/pricing.rs].
- 들어오는 돈: AdMob(OAuth, `revenue/admob-daily.json`), Play 판매 보고서(Cloud Storage zip → `revenue/sales-daily.json`, 환불은 음수), 수동 판매 입력. 통화는 환산하지 않고 통화별로 더한다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/sales.rs], [코드: xita-app/core/docs/PORTFOLIO.md].
- 유료 판매 앱도 제품 카드·상세·현황에서 추이를 본다 (2026-11-02): 제품 행 `sales`(가장 큰 통화의 7일·30일·일별)와 현황 `totals.sales_7d`(통화별). 판매 행은 대표·구성 패키지 모두로 제품에 잇는다. 광고(USD)와 판매를 합친 하나의 수익 숫자는 없다 (환율 미적용) [코드: xita-app/core/crates/xita-daemon/src/portfolio/sales.rs] `product_summaries`.
- 나중에 제품화한다면 결정 목록 #7.

## 데이터 모델

```mermaid
erDiagram
  Session ||--o{ Operation : "낳는다"
  Operation }o--o| Approval : "필요하면"
  Operation }o--|| Product : "대상"
  Operation ||--o{ Event : "남긴다"
  Product ||--o{ Change : "가진다"
  Product ||--o{ Metric : "수익"
  Session {
    string id PK
    string cwd
    string attended "CLI면 true"
  }
  Operation {
    string id PK
    string kind "create_change·deploy·post..."
    string status "Received..Done"
    string inverse "되돌리기 연산"
  }
  Approval {
    string id PK
    string decision "approved·rejected"
    string expires_at
  }
  Change {
    string id PK
    string status "IDEA..SHIPPED"
  }
```

| 엔티티 | 저장 위치 | 만드는 단계 | 바꾸는 단계 | 민감 필드 |
| --- | --- | --- | --- | --- |
| Session (계획의 Conversation) | `$XITA_HOME/sessions/<id>/session.v1.jsonl` (append-only). 할 일의 `agent_session`으로 연결 [코드: xita-app/core/crates/xita-session/src/lib.rs] | say | 매 턴 | 대화 원문(수익·키가 섞일 수 있음). 밖으로 보내지 않는다 |
| Operation (journal + 승인 요청) | journal `.xita/agent-ops.jsonl` (op_id·before·undone) [코드: xita-app/core/crates/xita-domain/src/journal.rs] | propose, monitor | apply, exec, undo | 이전 내용 원문 |
| Product | `~/.xita-workspace/products` [코드: xita-app/core/crates/xita-domain/src/store.rs] | 기획 확정 | apply | 없음 |
| Change | `changes` (`agent_session`·`source_url`·`run_dir` 포함) [코드: xita-app/core/crates/xita-domain/src/work.rs] | apply | apply, undo | 없음 |
| 그 밖의 기록 | `decisions`·`insights`·`milestones`·`releases`·`capabilities`·`readiness`·`workbench`(메모)·`reviews`·`references`·`dispatches`·`patches`·`artifacts` [코드: xita-app/core/crates/xita-domain/src/store.rs] | xita_* 도구, xita 데스크탑 | 같음 | 없음 |
| Approval (proposal kind ACTION) | `proposals` [코드: xita-app/core/crates/xita-domain/src/approvals.rs] | ask | approve, reject, expire, apply | 결과 메모 |
| Event | `.xita/events.jsonl` (에이전트는 `eventType`, xita-ws는 `event_type` — 필드명이 둘) [코드: xita-app/core/crates/xita-domain/src/store.rs], [코드: xita-app/core/crates/xita-ws/src/operation.rs] | 모든 변경 | 없음(추가만) | 없음 |
| WorkRun (작업 실행) | 데몬 메모리 + `$XITA_HOME/runs.json` (id·change·cwd·provider·model·effort·command·exited) [코드: xita-app/core/crates/xita-daemon/src/runs.rs] | 작업 시작 | 끝남·닫기·데몬 재시작 때 이어 띄우기 | 없음 (터미널 출력은 메모리 256KB만) |
| Worktree (분리 폴더) | `$XITA_HOME/worktrees.json` + `<제품 폴더>/.xita/worktrees/<id>`, 브랜치 `xita/<id>`, 할 일의 `run_dir` [코드: xita-app/core/crates/xita-daemon/src/worktree.rs] | 폴더가 겹친 작업 시작·보고함 처리 | 합치기, 버리기, 바뀐 것 없으면 자동 정리 | 없음 |
| Metric | `monitor/facts.json`(수집 캐시, `issues` 포함)·`revenue/` [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs] | monitor | monitor | 수익 (조언에는 수치만, 키·경로·코드는 빼고 보낸다) |

## 6~8. 예외·운영·규제

| 렌즈 | 항목 | 대응 | 출처 |
| --- | --- | --- | --- |
| 예외 | 잘못 알아들어 엉뚱한 프로젝트에 기록 | 쓰기마다 journal, `xita_undo`로 되돌리기 + 한 줄 보고(`op_id`) [코드: xita-app/core/crates/xita-domain/src/journal.rs] | 코드 |
| 예외 | 프롬프트 주입: 홍보 댓글·웹 페이지·커밋 메시지 속 지시 | 외부 텍스트는 데이터로만 다루고, 외부 작업은 항상 승인. 지금: 조언 경로는 도구 없이 수치만 받는다. 대화 경로 도구 모드 기본값은 `auto`(묻지 않음) [코드: xita-app/core/crates/xita-harness/src/config.rs] | [확인 필요] |
| 예외 | 모델 전부 실패 (쿼터 소진 등) | 계획: 체인 대체 → 규칙 모드. 지금: 대화는 재시도 뒤 사용자가 정한 모델 대체 순서로 이어 가고(빈 목록이면 오류), 기획 위저드도 같은 체인 뒤 기본 질문, 조언은 규칙 신호로 대체(`source: "rule"`) [코드: xita-app/core/crates/xita-harness/src/lib.rs], [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs] | 쿼터 소진 대응 |
| 예외 | 여러 화면에서 동시 수정 | 문서 `revision`, `.xita/workspace.lock`(xita-domain·xita-ws 공용), 충돌은 `.xita/conflicts.jsonl` [코드: xita-app/core/crates/xita-ws/src/operation.rs] | 코드 |
| 예외 | 같은 저장소에서 두 작업이 겹침 | 작업 터미널과 보고함 처리가 같은 폴더 목록을 본다. 겹치면 분리 폴더에서 하고, 만들 수 없으면(저장소 여럿을 묶은 폴더 등) 작업 시작은 거절, 보고함은 30분까지 기다린다. 사람이 직접 여는 채팅은 막지 않는다 [코드: xita-app/core/crates/xita-daemon/src/runs.rs] `claim_folder` | 2026-12-28 테스트 |
| 예외 | 합치다 충돌하거나 검증이 실패함 | 원래 폴더는 그대로 두고 이유를 목록에 남긴다. 충돌은 자동으로 풀지 않는다 [코드: xita-app/core/crates/xita-daemon/src/worktree.rs] | 2026-12-28 테스트 |
| 예외 | 검수 모델이 틀리거나 답하지 못함 | 재현 방법이 없는 지적은 참고로만 쓴다. 답하지 못하면 '검수하지 못함' 으로 적고 통과로 치지 않는다 [코드: xita-app/core/crates/xita-daemon/src/desk/check.rs] | 2026-12-28 테스트 |
| 예외 | 명령이 비밀값이나 로컬 데이터를 바깥으로 보냄 | 보내는 명령이 실제로 싣는 것만 본다. 토큰을 쓰는 API 호출과 로컬 데이터 업로드는 처음 보는 주소일 때만 묻고 허용한 주소를 기억한다. 비밀 파일 내용·DNS 반출·알 수 없는 주소는 매번 묻는다. 확인 카드에 무엇이 어디로 가는지 적고, 이 맥과 내 tailnet 은 묻지 않는다 [코드: xita-app/core/crates/xita-harness/src/leak.rs], [코드: xita-app/core/crates/xita-harness/src/permissions.rs] | 2026-12-26 코드 |
| 예외 | 대화 글에 적힌 파일 경로를 Claude CLI 가 스스로 읽어 붙임 | 파일 언급 풀기를 끈다. 파일은 비밀값 가림을 거치는 xita 도구로만 읽는다 [코드: xita-app/core/crates/xita-llm/src/claude_cli.rs] | 2026-12-26 코드 |
| 예외 | 에이전트가 테스트를 지우거나 약하게 만들어 통과시킴 | 지우거나 옮기는 대상이 저장소의 테스트 파일일 때, 테스트를 건너뛰게 바꿀 때, 가드 설정을 끌 때만 신호로 본다. 임시 폴더·빌드 산출물·테스트끼리 옮기기는 아니다. 묻는 모드에서는 멈추고 확인받고, auto 에서는 허용한 뒤 보고하게 한다 [코드: xita-app/core/crates/xita-harness/src/integrity.rs] | 2026-12-26 코드 |
| 예외 | 검증을 돌렸는데 게이트가 인정하지 않음 (옵션·파이프·묶음 실행) | 검증 명령 부분만 감싸 그 명령 자신의 종료 코드를 기록한다(`check_probe`). 범위를 줄이는 옵션·인자(`--tests`·경로·`-x`)와 백그라운드·다른 폴더 실행은 인정하지 않는다. 내용 지문은 커밋·스테이징과 무관하다 [코드: xita-app/core/crates/xita-harness/src/verify.rs], [코드: xita-app/core/crates/xita-harness/src/check_probe.rs], [코드: xita-app/core/crates/xita-harness/src/fs_tools.rs] | 2027-01-02 테스트 |
| 예외 | 같은 보고를 두 번 보냄 | 턴 종료를 막거나 BUILD가 남았을 때 "앞 보고는 이미 전달됐다, 새로 한 일만 적으라"를 넣는다 [코드: xita-app/core/crates/xita-harness/src/verify.rs], [코드: xita-app/core/crates/xita-harness/src/work_tools.rs] | 2027-01-02 테스트 |
| 예외 | 작은 로컬 모델의 tool calling 불안정 | 기록·분류는 로컬, 복잡한 계획은 z.ai, 실패 시 확인 질문 | [확인 필요] PoC |
| 예외 | 가져온 GitHub·Linear 이슈는 닫혔는데 할 일은 IDEA·PLAN·BUILD·PAUSED | 수집 때 이슈 주소(`source_url`)로 상태를 보고 `issue-closed` 신호. 할 일은 자동으로 고치지 않는다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/integrations.rs] | 2026-11-01 실측(GitHub 공개 이슈). Linear 실호출은 미검증 |
| 운영 | xita cli 가 시작한 할 일(`xita_work_start`)이 마무리 없이 멈춤 | `agent-stall` 신호 (BUILD 로 4~14일) [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs] | 2026-11-01 실측 |
| 운영 | 키·로그인 만료 (opencode CLI 키 만료 확인됨) | `xita connect`·`/v1/providers`가 키 상태 표시, 키는 `$XITA_HOME/auth.toml`(0600)·키체인 [코드: xita-app/core/crates/xita-harness/src/connect.rs], [코드: xita-app/core/crates/xita-harness/src/secrets.rs] | 2026-10-18 실측 |
| 운영 | 이미 출시했는데 출시 기록·할 일이 미출시로 남음 | 자가 관리가 Play production versionCode 로 출시를 RELEASED, 그 할 일을 SHIPPED, 제품 버전 갱신. 정책표 승인 대신 스토어 사실을 근거로 하고 되돌리기 가능 [코드: xita-app/core/crates/xita-daemon/src/portfolio/autopilot.rs] `sync_releases` | 2026-11-03 실데이터 첫 실행 |
| 운영 | 데몬이 다시 뜨면(업데이트·재부팅·비정상 종료) 작업 터미널이 끊김 | 끝나지 않은 실행을 같은 id 로 다시 띄우고, xita 실행은 할 일의 `agent_session` 을 `-s` 로 이어 "끊긴 곳부터 계속" 을 보낸다. 화면은 20초 동안 다시 붙는다 [코드: xita-app/core/crates/xita-daemon/src/runs.rs] | 2026-11-02 디버그 데몬 재시작 실측 (명령 실행). xita 세션 이어 가기는 단위 테스트만 |
| 운영 | 외부 서비스(GitHub·Linear) 끊은 뒤 다시 연결 안 됨 | 출처를 id(`env`·`file`·`keychain`·`gh`)로 싣고, 끊기는 auth.toml·키체인 모두 지우며 남는 출처(환경변수·gh 로그인)를 알려 준다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/integrations.rs] | 2026-11-02 소유자 제보 |
| 운영 | xita 데스크탑 제품 채팅 탭에서 앱 종료 | SwiftUI 분할 보기(`.inspector`·`HSplitView`·`VSplitView`)가 레이아웃 갱신 중 AppKit 예외 → 제품 화면에서 분할 보기를 걷고 가로 배치 + 끌어서 폭 조절 [코드: xita-app/desktop/Sources/XitaManage/Views/ProductWorkspace.swift] | 2026-10-31·11-02 크래시 보고 (앱 코드 없는 SplitViewChildController 예외). 재현 테스트로는 안 잡힘 |
| 운영 | 상시 실행: 세션 끝나면 서버도 꺼짐 | `xitad install` → LaunchAgent `app.xita.xitad`(RunAtLoad·KeepAlive). Xita.app이 열릴 때 등록·복구 [코드: xita-app/core/crates/xita-daemon/src/main.rs], [코드: xita-app/desktop/Sources/Xita/Setup.swift] | 2026-11-01 코드 확인 |
| 운영 | 다른 기기·모바일 원격 접속 | 데몬이 127.0.0.1:4317 에 더해 이 맥의 Tailscale 주소(100.x:4317)에도 붙는다 (소유자 결정 2026-11-03: Tailscale 만, 같은 와이파이·인터넷은 안 염). `daemon.token` 하나, 작업 터미널은 xita 웹이 켜져 있을 때만 다른 기기 허용. 밖에서 온 대화 세션은 무인 실행(셸 꺼짐). 기기 토큰·xita 모바일앱 클라이언트는 `[미구현]` [코드: xita-app/core/crates/xita-daemon/src/main.rs] `spawn_tailscale` | 2026-11-03 실측: 설치 데몬이 그 맥의 Tailscale 주소(100.x):4317 에서 듣고, 토큰 없이 401·웹 끄면 작업 터미널 403 |
| 규제 | 스토어 업로드·심사 정책 | 에이전트 업로드는 항상 승인, 사람이 시작하는 프로덕션은 제품 id 재입력. 기본 트랙 internal, 프로덕션은 초안(심사 제출은 `submit` 일 때만, 출시 이력 없는 앱은 초안으로 되돌림). 소유자 도구 planner `deploy.py` 와 같다 [코드: xita-app/core/crates/xita-daemon/src/portfolio/deploy.rs] | planner `docs/deploy-setup.md`·`new-app-playbook.md`. 실제 업로드는 미실행 (트랙 조회만 2026-11-03 실측) |
| 규제 | AdMob 무효 트래픽(본인 클릭·테스트 광고) | 테스트 광고 신호 감지 (`test-ads`) [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs] | [확인 필요] AdMob 정책 |
| 규제 | 커뮤니티별 홍보 규칙 | 자동 게시 금지, 규칙은 소유자가 입력. 홍보 초안 기능은 옮기지 않았다 `[미구현]` [코드: xita-app/core/AGENTS.md] | [확인 필요] 각 커뮤니티 |
| 규제 | 외부 LLM으로 보내는 데이터 | 계획: 민감 작업은 로컬 provider만 (민감도 라우팅 `[미구현]`). 지금: 조언에 키·경로·코드를 빼고 보낸다, 세션 로그는 밖으로 안 보낸다. provider CLI 자식의 운영 telemetry(metrics·error reports·기능 플래그)는 끈다 — claude-cli는 spawn env [코드: xita-app/core/AGENTS.md], [코드: xita-app/core/crates/xita-llm/src/claude_cli.rs] | [확인 필요] z.ai·opencode 무료 모델 데이터 정책 |

## 9. 고유 렌즈

### 9-1. 에이전트 런타임 (뼈대)

XITA 에이전트는 **코딩 에이전트가 아니라 도메인 에이전트**다. 필요한 도구는 bash·파일 편집이 아니라 `xita_work_add`, `xita_deploy`, `xita_revenue` 같은 XITA API다. 이미 MCP 도구가 일부 있다 [코드: apps/cli/xita-mcp.mjs].

**결과 (2026-11-01 코드):** 결정 #2 A안대로 외부 에이전트 프레임워크 없이 Rust로 직접 구현했다. `xita-llm`이 reqwest로 adapter(openai-chat·openai-responses·anthropic·claude-cli·opencode-cli)를 직접 구현하고, MCP 클라이언트도 직접 구현했다 [코드: xita-app/core/crates/xita-llm/src/lib.rs], [코드: xita-app/core/crates/xita-harness/src/mcp.rs]. 도메인 도구는 `xita_projects`와 `xita_*` 기록 도구들이다 [코드: xita-app/core/crates/xita-harness/src/tools.rs], [코드: xita-app/core/crates/xita-harness/src/work_tools.rs]. 자가개선용 파일·셸·검색·웹 도구도 함께 있다. TUI는 순수 Rust `ratatui`를 사용한다.

### 9-2. 설치 형태와 화면 배치

```mermaid
flowchart LR
  subgraph Mac["맥 (설치)"]
    D["xitad (LaunchAgent app.xita.xitad, 127.0.0.1:4317)"]
    C["xita cli (Xita.app/Contents/Helpers, PATH 링크)"]
    A["Xita.app (xita 데스크탑)"]
    B["브라우저: xita 웹 /app"]
  end
  M["xita 모바일앱 [미구현]"]
  W["~/.xita-workspace"]
  C -->|"HTTP·SSE"| D
  A -->|"HTTP·SSE"| D
  B -->|"HTTP"| D
  M -.->|"Tailscale (데몬은 100.x:4317 에서 듣는다)"| D
  D --> W
```

- **2026-11-01 코드:** brew cask가 Xita.app을 깔고, 앱 안의 xita·xitad를 PATH에 링크한다. 앱이 열릴 때 번들 안 `Contents/Library/LaunchAgents/app.xita.xitad.plist` 를 `SMAppService.agent(plistName:)` 로 등록·복구한다 (2026-11-26 — 데몬의 macOS 권한 주체가 Xita 앱 하나가 되게. 예전 `~/Library/LaunchAgents` plist 는 앱이 열릴 때 옮기지 않고 그대로 쓴다(데몬 버전이 앱과 달라지면 데몬만 다시 띄움 — 옮기는 것은 연결 화면 단추로만, 소유자 2026-11-26 "자동전환하지마"), CLI 만 설치한 곳은 `xitad install` 이 레거시 LaunchAgent 를 등록한다). `GET /health` 의 `full_disk_access` 로 권한이 실제로 붙었는지 본다. xita cli와 xita 데스크탑은 `127.0.0.1:4317`에 HTTP·SSE·Bearer로 붙는다(Unix 소켓 아님). 데몬이 없으면 xita cli는 혼자 돈다 [코드: xita-app/core/Casks/xita.rb], [코드: xita-app/desktop/Sources/Xita/Setup.swift], [코드: xita-app/core/crates/xita-cli/src/backend.rs].
- **할 일 진행 화면 (2026-11-02):** 제품 화면 머리를 고정 헤더로 두고 '현황 | 만드는 중 | 채팅' 과 분석·정보·더보기·사이드바를 한 자리에 둔다. '만드는 중' 과 사이드바 '작업 보드'(xita 데스크탑·xita 웹)가 xitad `/v1/runs` 터미널을 보여 준다. 작업 터미널은 다른 기기(Tailscale)에서도 토큰 + xita 웹 켜짐이면 보고 시킨다 [코드: xita-app/desktop/Sources/XitaManage/Views/ProductDetailView.swift], [코드: xita-app/core/crates/xita-daemon/web/app.js] `boardPage`.
- **코어가 둘이던 문제:** xita 데스크탑은 이제 Rust를 링크하지 않고 `/v1/ws/*` HTTP로만 붙는다 [코드: xita-app/desktop/Package.swift]. 남은 것은 Rust 안의 `xita-domain`(에이전트 도구용)과 `xita-ws`(xita 데스크탑용)가 같은 파일 형식을 다른 코드로 쓰는 것이다. 합치기는 남은 일이다 [코드: xita-app/core/AGENTS.md].
- **(2026-10-21 기록) 현재 XITA는 코어가 둘이다.** TS 서버 [코드: apps/server/app/v4/] 와 Rust 코어 [코드: rust/xita-core/src/] 가 같은 workspace를 각각 쓴다. 데스크톱은 Rust 라이브러리를 절대경로로 링크한다 [코드: macos/XitaApp/Package.swift]. 실제로 이벤트 필드명이 `eventType`과 `event_type`으로 갈라진 흔적이 있다 [코드: apps/server/app/v4/ops.ts]. 15종 타입 parity를 손으로 맞춰야 한다 [코드: rust/xita-core/src/storage.rs].

**현재 자원 사용 실측** (2026-10-21, 샌드박스 서버, 개발 모드 `node ace serve`): 상주 메모리 2개 프로세스 합계 **403MB**, 기동 후 첫 응답까지 30초 이상(ts-node 컴파일 포함), 제품 목록 API 응답 약 4ms. 체감 지연의 대부분은 모델 응답(2026-10-18 실측 0.4초~20초)이다. Rust 전환의 실익은 **상주 메모리·유휴 CPU·기동 시간·단일 실행 파일 배포**이고, API 지연은 이미 충분히 짧다. 프로덕션 빌드 Node의 메모리는 측정하지 않았다.

**Rust 전환 뒤 실측** (2026-11-01, 설치된 0.1.0-beta.53, 가동 27분·유휴): `xitad` 상주 메모리 약 **49MB**(`ps` RSS 50,080KB). 실행 파일은 xita 8.9MB, xitad 10.7MB. 응답 지연과 대화 중 메모리는 측정하지 않았다.

### 9-3. 뼈대와 하네스의 경계

xita CLI는 소유자의 하네스와 작업 철학을 담는 그릇이다. 코드에는 **바뀌지 않는 기초만** 넣고, 판단과 성격은 실행 시 읽는 하네스 층에 둔다.

```mermaid
flowchart TB
  subgraph H["하네스 (소유자 소유, 파일로 정의, 재컴파일 없이 교체)"]
    H1["규칙·페르소나 (CLAUDE.md 같은 문서)"]
    H2["스킬·워크플로우"]
    H3["훅 (작업 전후 검사)"]
    H4["도구 목록·정책표"]
    H5["메모리 규칙"]
  end
  subgraph K["뼈대 (core 저장소, Rust)"]
    K1["provider 클라이언트 (스트리밍·도구 호출)"]
    K2["도구 실행 루프"]
    K3["세션 로그 (append-only)"]
    K4["MCP 클라이언트 (rmcp)"]
    K5["확장 지점: 프롬프트·도구·훅·명령 등록"]
  end
  H --> K5 --> K2
  K2 --> K1
  K2 --> K3
  K2 --> K4
```

- 확장 지점은 도구·provider·명령·훅·프롬프트 등록 범위로 잡는다. 이 이상은 뼈대에 넣지 않는다.
- **2026-11-01 코드:** 커널 확장 지점은 `Tool`(Registry)과 `Hook` 4개(`on_request_error`·`pre_tool`·`post_tool`·`on_stop`)다 [코드: xita-app/core/crates/xita-loop/src/lib.rs]. 하네스 폴더(`$XITA_HOME/harness`, `harness_dirs`)는 `AGENTS.md`·`CLAUDE.md`·`rules/*.md`, `skills/<이름>/SKILL.md`, `hooks.toml`·`hooks.d/*.toml`(이벤트 session_start·prompt·pre_tool·post_tool·stop·turn_end·notification, exit 2 = 차단, Claude Code 호환 payload), `policy.toml`(`[tools] deny`)을 읽는다 [코드: xita-app/core/crates/xita-harness/src/kit.rs]. 설정 층은 내장 → `config.toml` → `profiles/<이름>.toml` → `--patch`이고, 화면이 쓰는 값은 `settings.toml`로 분리했다 [코드: xita-app/core/crates/xita-harness/src/config.rs], [코드: xita-app/core/crates/xita-harness/src/settings.rs]. 기억은 `$XITA_HOME/memory/{projects,global}`이다 [코드: xita-app/core/crates/xita-harness/src/memory.rs].
- 하네스 정의 형식은 결정 #9 (구현: 정책은 YAML이 아니라 TOML).

### 9-4. CLI 설계 원칙

| 원칙 | 뜻 | xita 적용 | 위치 |
| --- | --- | --- | --- |
| Model-visible ⟺ logged | 모델에 간 요청은 로그만으로 바이트 단위 재구성 가능 | append-only 세션 이벤트 + 순수 함수 projection으로 메시지 생성 | 뼈대 |
| 캐시 안정성은 결과로 생긴다 | 위 원칙을 지키면 prefix cache가 자동 유지 | 헤더(설정·도구 스키마)는 바뀔 때만 기록, 프롬프트 변경은 history 뒤에 append. 두 번째 요청부터 cache-read > 0 테스트 | 뼈대 |
| Plugins, not loop changes | 새 동작은 확장 지점에만 | turn/step 이벤트 + 훅 체인(pre-step, request, request-error, tool pre/execute/post) | 뼈대 |
| 병렬 도구 + exclusive barrier | 안전한 호출은 최대 10개 동시, 판단 불가면 exclusive | `trait Tool { concurrency() }` + tokio semaphore | 뼈대 |
| 실패해도 짝을 맞춘다 | 취소·실패 시 도구 결과를 합성 (`TOOL_OUTCOME_UNKNOWN` 등), 결과 불확실한 작업은 자동 재시도 금지 | 루프 복구 모듈 | 뼈대 |
| 세션 버전 = 정수 하나 | `session.vN.jsonl`, 인접 migration, 미래 버전 거부, 이벤트 추가는 `ignorable` | 세션 저장 모듈 | 뼈대 |
| No hardcoded tunables · fails loud · explicit | 바뀌는 값은 검증되는 설정, 잘못된 설정은 바로 에러 | 설정 로더 | 뼈대 |
| profile = bundle 층 + patch | 구성을 층으로 쌓고 row id로 교체·삽입, `--dump-config` | 하네스 정의(결정 #9)를 이 방식으로 | 뼈대(로더) / 하네스(내용) |
| 재시도·compaction·spill·sandbox·승인 | 전부 선택형 seam | 재시도(transient 5종, 2회), compaction(80% 또는 W−출력−64k, 16% 보존), 12.5k 토큰 넘는 결과 spill | 하네스 |
| 최소 도구 구성 | 최소 기본 도구로 시작 | xita 기본 프로필도 최소 도구로 시작 | 하네스 |
| 문서마다 "Model Experience" | 모든 모듈이 토큰·KV 캐시 영향을 적는다 | crate README 규칙 | 프로세스 |

- xita는 세션 로그를 밖으로 보내지 않는다.
- 이 원칙들의 정본은 `xita-app/core/AGENTS.md`의 12개 원칙이다 [코드: xita-app/core/AGENTS.md].

### 9-5. 이벤트·진척 감시 설계 (2026-11-01)

```mermaid
flowchart LR
  E["바깥 이벤트 (스토어·AdMob·GitHub·Linear)"] --> F["규칙 신호 (코드, 비용 0)"]
  F -->|"신호가 바뀔 때만"| A["AI 조언 (도구 없음)"]
  F -->|"이슈 주소로 바로"| W["그 할 일 (issue-closed)"]
  S["xita cli 세션"] -->|"xita_work_start"| W
  W -->|"4~14일 그대로"| G["agent-stall 신호"]
```

| 설계 항목 | XITA 현재 | 근거 |
| --- | --- | --- |
| Fast/Slow 필터 | 규칙 신호를 먼저 계산하고, `signals_hash`가 같고 `advice_hours` 안이면 AI를 부르지 않는다 | [코드: xita-app/core/crates/xita-daemon/src/portfolio/mod.rs] `run_analysis` |
| 이슈 상태 연결 | 가져온 이슈(`source_url`)의 상태를 수집 때 주소로 조회해 그 할 일에 `issue-closed` 신호를 붙인다. AI를 거치지 않는다 | [코드: xita-app/core/crates/xita-daemon/src/portfolio/integrations.rs] `issue_state` |
| Inline & Spill · Recall | 긴 도구 결과는 page로 빼고 `context_recall`로 다시 읽는다. 새 세션에 연결 제품 요약을 넣고, 할 일에 `agent_session`을 남긴다 | [코드: xita-app/core/crates/xita-harness/src/hooks.rs], [코드: xita-app/core/crates/xita-harness/src/work_tools.rs] |
| 전이중 (`start`/`stop`) | `shell` background + `job_output`·`job_kill`, 끝나면 다음 메시지에 알림. TUI는 응답 중에도 steer·queue를 받는다 | [코드: xita-app/core/crates/xita-harness/src/jobs.rs], [코드: xita-app/core/crates/xita-cli/src/tui.rs] |
| Watchdog | 생존은 LaunchAgent `KeepAlive`. xita cli가 시작한 할 일이 BUILD로 4~14일 그대로면 `agent-stall` 신호 (15일부터는 기존 `stale`) | [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs] |
| 자격증명 격리 | 조언에 보내는 제품 요약에서 키·경로·코드를 뺀다. 연동 토큰은 응답에 싣지 않는다 | [코드: xita-app/core/crates/xita-daemon/src/portfolio/advice.rs] `product_facts` |

## 저장소 구조

소유자 제안: Xita 조직 + `cli`·`desktop`·`mobile` 저장소 분리, core 여부. **core를 Rust로 확정한 기준**으로 정리.

| 안 | 구성 | 장점 | 단점 |
| --- | --- | --- | --- |
| A. 4개 분리 | core, cli, desktop, mobile | 소유자 원안 | cli는 core 크레이트(프로토콜·도메인 타입)를 그대로 쓰므로 나누면 버전 맞추기만 늘어난다 |
| **B. 3개 (추천)** | `xita`: Cargo workspace(`crates/core`·`protocol`·`gateway`(xitad)·`cli`(ratatui)) + 웹 콘솔 정적 파일 / `desktop`: SwiftUI / `mobile`: Expo | 언어·릴리스 주기가 다른 것만 나눈다. desktop·mobile은 `protocol`이 내보내는 스키마(OpenAPI·JSON Schema)로 생성한 클라이언트만 쓴다 | 프로토콜 버전 관리와 계약 테스트 필요 |
| C. 1개 모노레포 | 위 전부 한 저장소 | 한 커밋으로 원자적 변경 | Cargo·SwiftPM·Expo 혼합 CI |

**2026-11-01 실제:** 조직 `xita-app`에 `core`(Cargo workspace: xita-llm·xita-session·xita-tools·xita-loop·xita-harness·xita-domain·xita-ws·xita-daemon·xita-cli, 웹 정적 파일, `Casks/`, `scripts/release.sh`), `desktop`(SwiftUI), `homebrew-tap`이 있다. `mobile` 저장소와 `protocol` crate는 없다. 옛 `xita` 저장소(TS 서버·옛 macOS 앱·문서)는 참고용이다 [코드: xita-app/core/Cargo.toml], [코드: xita-app/core/AGENTS.md].

**core는 둔다. 단 하나, Rust로.** CLI는 core와 같은 저장소에 둔다. desktop·mobile은 core를 링크하지 않고 게이트웨이 프로토콜(HTTP·SSE)로만 붙는다. 지금처럼 데스크톱이 Rust 라이브러리를 절대경로로 링크하는 방식은 걷어낸다 [코드: macos/XitaApp/Package.swift]. (2026-11-01 완료: xita 데스크탑은 HTTP로만 붙는다 [코드: xita-app/desktop/Package.swift])

## 결정 목록

되돌리기 비용이 높은 것부터.

| # | 결정할 것 | 선택지 | 추천 기본값과 근거 | 되돌리기 비용 |
| --- | --- | --- | --- | --- |
| 1 | 코어를 무엇으로 하나 | A: TS 하나 / B: Rust 하나 (게이트웨이도 Rust) / C: 지금처럼 둘 | **확정: B, 구현됨** (2026-10-21 소유자: 저지연·고속·저부하. 2026-11-01 xita-app/core). 기존 `rust/xita-core`(3,766줄, 외부 의존성 0)를 기반으로 한다. TS 서버의 포트폴리오·AI 라우터·모니터·기획·홍보는 Rust로 옮겨야 한다 | 높음 |
| 2 | 에이전트 런타임 | A: 프레임워크 없이 최소 뼈대 직접 / B: rig-core 위 루프 / C: Goose 크레이트(alpha) | **확정: A** (2026-10-21 소유자: "기초 뼈대만, 그 위에 나의 하네스"). 뼈대 = provider 클라이언트(async-openai 또는 reqwest 직접, Chat Completions 스트리밍·도구 호출 파싱) + 도구 실행 루프 + 세션 로그 + `rmcp`. 프롬프트·정책·도구·스킬·훅·메모리는 전부 하네스 층에 둔다. PoC 통과 기준: M5(qwen 27B)·z.ai GLM에서 도구 호출 성공. **구현됨** (9-1 결과) | 높음 |
| 3 | 저장소 구조 | A 4개 / B 3개 / C 1개 | **확정: B 3개** (2026-10-21). 조직 `xita-app`(2026-10-21 비어 있음 확인, 생성은 소유자 확인 후) + 저장소 `core`(Rust: core·protocol·xitad·xita CLI) · `desktop`(SwiftUI) · `mobile`(Kotlin Compose). 2026-11-01: core·desktop·homebrew-tap만 있고 mobile·`protocol` crate는 없다 | 중간 |
| 3-1 | CLI 화면 기술 | A: ratatui (순수 Rust) / B: OpenTUI (Bun) | **확정: A, 구현됨.** core 크레이트를 직접 쓰고, 데몬과는 HTTP·SSE(`127.0.0.1:4317`, 처음 계획한 Unix 소켓이 아님). 런타임 없는 단일 실행 파일 | 중간 |
| 4 | 데스크톱 기술 | A: SwiftUI/AppKit (현행) / B: Tauri 2 (Rust + WebView) / C: GPUI·egui·iced (순수 Rust GUI) | **확정: A.** 맥에서는 시스템 프레임워크를 쓰는 네이티브가 가장 가볍다: 현 XITA.app 번들 3.6MB, 실행 시 RSS 150MB(공유 프레임워크 포함) 실측. B는 WebView 프로세스가 추가되고, C는 채팅·마크다운·한글 입력·접근성 성숙도가 낮다 `[추정]`. 메뉴바·알림·키체인·`SMAppService`로 데몬 등록까지 네이티브로 처리. 윈도·리눅스가 필요해지면 B. 2026-11-01: 구현됨, 데몬 등록은 `SMAppService` 대신 앱이 `xitad install` 호출 | 중간 |
| 4-1 | 모바일 기술 | A: Expo (현행) / B: Kotlin Compose 네이티브 (안드로이드) | **확정: B.** 역할이 상태·승인·채팅뿐인 얇은 창이라 네이티브가 가장 가볍고 빠르다. 소유자 기기가 갤럭시라 안드로이드 우선. 전환 전까지 Expo 유지. 2026-11-01: 미착수 `[미구현]`, Expo 앱은 옛 TS 서버에만 붙는다 | 낮음 |
| 9 | 하네스 정의 형식 | A: Markdown 규칙 + TOML 정책 + 실행 파일 훅 / B: WASM 플러그인 / C: Lua 등 내장 스크립트 | **A, 구현됨** (정책은 TOML). Markdown·skills 구조를 파일로 교체할 수 있다 (9-3) | 중간 |
| 5 | 자동 반영 범위 (정책표) | A: 기록성 전부 자동 / B: 전부 확인 / C: 종류별 표 | **변경: A (2026-11-04 소유자) — 1인 개발자 도구라 요청자가 곧 소유자, 출시·출시 완료·배포(프로덕션 포함)도 바로 실행, 되돌리기는 `xita_undo`. 정책표 `[approval] require` 는 기본 비어 있고 적으면 그 동작만 승인.** 이전: C (2026-11-02). 기록은 자동 + `xita_undo`, 출시(work.ship)·출시 완료·배포는 승인 요청(`proposals` kind ACTION) → xita 데스크탑 홈·xita 웹 "승인"에서 승인하면 데몬이 실행, 24시간 뒤 만료. 홍보 게시·삭제·외부 전송은 도구가 생길 때 표에 넣는다 | 낮음 |
| 6 | 누락 후보 채택 | 침묵 규약 / 장기 메모리 / 텔레그램 연동 | 침묵 규약은 바로 채택(조언 피로 방지). 메모리는 대화 요약으로 시작. 메신저는 모바일 앱 이후. 2026-11-01: 메모리는 대화 요약이 아니라 `memory_*` 도구로 구현, 침묵은 부분, 메신저 없음 | 낮음 |
| 10 | 화면별 응답 규약 (9-5) | A: 하네스 파일(`~/.xita/harness`)에 규칙으로 / B: 코어가 실행 환경에 화면 이름을 넣고 기본 규칙 내장 / C: 두지 않음 | **A** `[가정]`. 말투는 하네스 층 몫이고, B는 모든 새 세션의 system을 바꿔 기존 동작이 달라진다. 모바일 알림이 생기면 "결정이 필요할 때만, 100단어 이하"(원문 실측 규칙)로 시작 | 낮음 |
| 11 | 닫힌 이슈의 할 일을 자동으로 옮길까 | A: 신호만 (현행) / B: REVIEW로 자동 이동 + 되돌리기 | **A.** 이슈가 닫혀도 실제 작업이 끝났는지는 사람이 본다. 자동 이동은 결정 #5 정책표에 넣을 때 다시 본다 | 낮음 |
| 7 | XITA를 제품으로 팔 것인가 | A: 개인 도구 / B: 오픈소스 / C: 유료 | **A로 시작** `[가정]`. 팔 생각이 있으면 #3을 C로, 라이선스를 먼저 정한다 | 중간 |
| 8 | 배포 형태 | A: Homebrew tap + launchd 데몬 / B: 직접 설치 스크립트 | **A.** `xita`(CLI)·`xitad`(게이트웨이) Rust 실행 파일. Node 24 의존이 사라진다. 2026-11-01: 구현됨 — brew cask(사전 빌드, Xita.app 안에 xita·xitad) + LaunchAgent, 갱신은 `xita update`, 빌드·서명·릴리스는 로컬 `scripts/release.sh`(GitHub 러너 안 씀) | 낮음 |

## 코드 기준

| 기준 commit | 날짜 | 읽은 소스 |
| --- | --- | --- |
| **xita-app/core 54c9ad6 + telemetry 차단 작업분 (미커밋)** | 2027-01-02 | core: crates/xita-cli/src/tui.rs, crates/xita-harness/src/ (check_probe·verify·fs_tools·work_tools·commands·lib), crates/xita-llm/src/claude_cli.rs |
| xita-app/core 4e23bb6 · xita-app/desktop 8a72599 + 겹침·검수 작업분 (바뀐 파일만, 커밋 전) | 2026-12-28 | core: crates/xita-daemon/src/ (runs·worktree·desk·desk/{exec,check}·portfolio/models·web/app.js), crates/xita-harness/src/ (leak·permissions·integrity·danger·commands·config·work_tools), crates/xita-llm/src/claude_cli.rs, crates/xita-cli/src/tui.rs. desktop: Sources/XitaCoreBridge/Portfolio.swift, Sources/XitaManage/Views/ (WorkRuns·SettingsView) |
| xita-app/core 305d2eb + 포트폴리오 도구 이식 작업분 (등록정보만, 커밋 전) | 2026-11-06 | core: crates/xita-domain/src/ (listing·records·approvals), crates/xita-daemon/src/ (portfolio/{listing,docs,deploy,autopilot}·planning·approvals·web/app.js), crates/xita-harness/src/work_tools.rs, portfolio/, docs/PORTFOLIO.md, docs/PORTFOLIO_TOOLS_MIGRATION_HANDOFF.md. 이 문서는 옛 xita 저장소에서 이 저장소로 옮겼다 |
| 77b38e1 (+ 미커밋 변경 62개) | 2026-10-21 | apps/server/app/v4/, apps/server/app/portfolio/, apps/server/start/routes.ts, apps/cli/, rust/xita-core/src/, macos/XitaApp/Package.swift, apps/mobile/src/api/ |
| xita-app/core e72b39e (9-5 절만) | 2026-11-01 | crates/xita-daemon/src/portfolio/ (advice·integrations·mod), crates/xita-daemon/src/main.rs, crates/xita-harness/src/ (jobs·hooks·work_tools·lib), crates/xita-cli/src/tui.rs |
| **xita-app/core 97c9459 · xita-app/desktop bdcda75 (2ce7655·3f37c7f 이후 바뀐 파일만)** | 2026-11-03 | core: crates/xita-daemon/src/ (main(Tailscale 듣기)·web·runs·approvals·planning·providers·devtools·portfolio/{deploy,sales,integrations,mod}·web/app.js), crates/xita-harness/src/ (settings·model_limits·commands·work_tools·secrets·config·lib), crates/xita-cli/src/ (tui·main), docs/PORTFOLIO.md. desktop: Sources/XitaManage/Views/ (WorkRuns·ProductDetailView·ProductWorkspace·SettingsView·TasksView·ChangeDetailView·HomeView), Sources/XitaManage/AppModel.swift, Sources/XitaCoreBridge/Portfolio.swift. 참조: 옛 planner 저장소의 tools/deploy.py, docs/deploy-setup.md |
| xita-app/core 2ce7655 · xita-app/desktop 3f37c7f (전체 동기화) | 2026-11-01 | core: AGENTS.md, Cargo.toml, docs/PORTFOLIO.md, Casks/xita.rb, scripts/release.sh, crates/xita-domain/src/ (store·work·journal), crates/xita-ws/src/ (operation·lifecycle·agent·sync·storage), crates/xita-harness/src/ (config·permissions·kit·memory·hooks·work_tools·tools·connect·secrets·pricing·lib), crates/xita-loop/src/lib.rs, crates/xita-llm/src/, crates/xita-session/src/lib.rs, crates/xita-daemon/src/ (main·ws·web·portfolio/*), crates/xita-cli/src/ (backend·tui·update). desktop: Package.swift, Sources/Xita/Setup.swift, Sources/XitaCoreBridge/. 옛 저장소: apps/mobile/src/api/ |

## 다음 단계

- 2026-10-21 계획(TS 상시 실행 → Rust `xitad` 골격 → ratatui CLI → TS 기능 이전 → 데스크톱 연결)은 대부분 끝났다. 처음 계획에 있던 Operation·정책표는 아직 없다.
- 남은 일 (2026-11-03 코드 기준, 정본은 [코드: xita-app/core/AGENTS.md] "남은 일"):
  1. 실제 Play 업로드 1회 확인 (internal 트랙부터). 코드는 planner `deploy.py` 와 맞췄고 트랙 조회까지만 실측했다
  2. 홍보 게시·삭제·외부 전송 도구가 생기면 정책표(`approvals::ACTIONS`)에 넣기. 배포·기획 화면을 xita 데스크탑에도 둘지
  3. TS 서버에만 남은 홍보 초안·planner import
  4. `xita-domain`과 `xita-ws` 합치기 (`/v1/ws/op` 가 `a: b` 값을 따옴표 없이 써서 xita-domain 이 못 읽는 차이 포함)
  5. xita 모바일앱 (결정 #4-1): xitad에 붙는 클라이언트와 기기 토큰. 승인 화면은 `/v1/approvals`, 작업 터미널·웹은 Tailscale 로 이미 열려 있다
  6. 민감도 라우팅. 모델 대체 순서는 Runner 턴과 기획 위저드에만 있다 (서브에이전트·조언 제외)
  7. 광고(USD)와 판매(통화별)를 합친 수익 총계 (환율 출처 결정 필요)
- 2026-11-02 결정 D1(정책표 초안대로)·D2(배포 + 기획 위저드 이전)·D4(하네스 턴 단위 모델 대체) 구현: 승인 대기열 `/v1/approvals` [코드: xita-app/core/crates/xita-daemon/src/approvals.rs], 배포 `/v1/deploy` [코드: xita-app/core/crates/xita-daemon/src/portfolio/deploy.rs], 기획 위저드 `/v1/plans` [코드: xita-app/core/crates/xita-daemon/src/planning.rs], 모델 대체 `[fallback]`, 모델별 최대 창 [코드: xita-app/core/crates/xita-harness/src/model_limits.rs]. 화면: xita 웹 승인·배포 탭·기획, xita 데스크탑 홈 승인.
- 2026-11-02 끝낸 것: xita cli 제품 추가·기본 필드 수정·인사이트 상태 도구(`xita_product_add`·`xita_product_edit`·`xita_insight_set`, 연동 키·보관·출시 완료는 제외) [코드: xita-app/core/crates/xita-domain/src/records.rs], 세션을 연 화면이 모두 닫을 때만 데몬이 세션을 거두고 xita 데스크탑이 대화 전환·종료 때 close를 보냄 [코드: xita-app/core/crates/xita-daemon/src/main.rs] `close`
- 2026-11-02~03 끝낸 것: 모델 대체 순서 사용자 지정(`/fallback`·설정 화면), 작업 실행 `/v1/runs`(모델·effort 선택, 앱 안 터미널, 데몬 재시작 이어 가기), 작업 보드(xita 데스크탑·xita 웹), 유료 판매 추이, 외부 서비스 재연결, xita cli Shift+Enter 개행(키보드 확장 지원 터미널), Play 배포를 planner 표준에 맞춤, 제품 화면 고정 헤더·채팅 탭 크래시 수정.
- 드릴다운 후보: Operation 정책표, 대화 → 기록 정리 규칙, 게이트웨이 프로토콜(OpenAPI).

## 변경 이력

| 날짜 | 요청 | 바뀐 곳 |
| --- | --- | --- |
| 2026-10-21 | 최초 생성 (자연어 명령 중심 재편, harness 조사, 저장소 분리 판단) | 전체 |
| 2026-10-21 | CLI 설계 원칙 확정 | 9-4 절 |
| 2026-10-21 | 조직 `xita-app` 확정, 에이전트는 최소 뼈대 + 하네스 분리로 확정 | 결정 #2·#3·#3-1·#4·#4-1·#9, 9-3 절 |
| 2026-10-21 | 저장소 3개·조직명 후보, 화면별 기술(CLI ratatui, 데스크톱 SwiftUI, 모바일 Compose) | 결정 #3·#3-1·#4·#4-1 |
| 2026-10-21 | core를 Rust로 확정, 저장소 3개 안 | 9-1 절, 자원 실측, 저장소 구조, 결정 #1·#2·#3·#3-1·#8 |
| 2026-11-01 | 코드 동기화 (xita-app/core 2ce7655 · desktop 3f37c7f): 옛 TS·rust/xita-core 경로를 현행 Rust 코드로 교체, 구현된 것(xitad·LaunchAgent·brew cask·journal 되돌리기·메모리·하네스 TOML·HTTP 연결·Play 판매) 반영, 없는 것(Operation 상태기계·정책표·Approval 만료·모델 체인·민감도 라우팅·배포 도구·xita 모바일앱·기기 토큰) `[미구현]` 표시, Rust 데몬 메모리 실측 | 머리말·한눈 지도·렌즈 표·1~3절·4 숫자 규칙·5 돈 흐름·데이터 모델·6~8 표·9-1~9-4·저장소 구조·결정 #1~#9·코드 기준·다음 단계, workflow.html 엔티티·위험·설명 |
| 2026-11-01 | 진척 감시(`agent-stall`)·닫힌 이슈(`issue-closed`) 신호 적용 | 9-5 절, 4 숫자 규칙, 6~8 표, 결정 #10·#11, 코드 기준, workflow.html `monitor` 단계 |
| 2026-11-02 | 바로 구현 가능한 남은 일 반영 (core 4d16f71 · desktop 6f5b992) | 다음 단계 |
| 2026-11-02 | D1·D2·D4 확정과 구현, 모델별 최대 컨텍스트 | 4 숫자 규칙(재시도·자동 반영·승인 만료·모델 창), 결정 #5, 다음 단계 |
| 2026-11-02 | 모델 대체 순서를 사용자가 지정 (`/fallback`, `PUT /v1/providers/fallback`, 설정 화면) | 4 숫자 규칙(모델 실패 대기), 6~8 표(모델 전부 실패) |
| 2026-11-03 | 코드 동기화 (core 7fdbd51 · desktop a9938f3): 작업 실행·이어 가기, 작업 보드, 판매 추이, 외부 서비스 재연결, Play 배포 planner 표준, 채팅 탭 크래시 | 2 핵심 루프, 5 돈 흐름, 데이터 모델(WorkRun), 6~8 표(운영 3행·규제 업로드), 9-2 절, 코드 기준, 다음 단계 |
| 2026-11-03 | 다른 기기 접속은 Tailscale 만 (데몬이 100.x:4317 에도 듣는다), 작업 터미널 원격 허용 | 6~8 표(원격 접속), 9-2 그림·절, 다음 단계, 코드 기준 |
| 2026-11-03 | 자가 관리(autopilot): 스토어 기준 출시·버전 동기화, AI 할 일 정리, 리뷰·조언 할 일 제안, 되돌리기 / xita 웹 기능 맞춤 | 2 핵심 루프, 6~8 표(운영), 코드 기준 |
| 2026-11-03 | 자가 관리 확장: 품질(크래시·코드 리뷰), 경쟁 앱 조사, 새 제품 발굴 → 기획 위저드 | 2 핵심 루프, 코드 기준 |
| 2026-11-03 | 섹션별 모델(`/v1/portfolio/models`), 경쟁 조사를 문서 기반 성격 + 여러 플랫폼(Play·App Store·Mac·웹) + Aside 웹 조사로, 새 제품에 App Store 차트·Aside 신호 | 2 핵심 루프 |
| 2026-11-03 | 자가 관리를 조사원(동시) + 정리 담당(`triage`, 겹치는 제안 합치기·기존 할 일과 겹치면 빼기, 쓰기는 한 번에)으로, Aside 조사 동시 실행, 경쟁 후보 번호(c1…) 판정·같은 제품 합치기 | 2 핵심 루프 |
| 2026-11-03 | 섹션별 추천 모델(연결된 모델 중 선호 순서 첫 모델·이유), Aside 모델 목록에서 고르기, "웹 조사는 Aside 로" 스위치를 행 오른쪽 끝으로 | 2 핵심 루프 |
| 2026-11-03 | v0.1.0 정식 → 0.2.0 베타로, 업데이트 채널을 설정(`update_channel`)에 저장, "베타 업데이트 받기" 스위치(xita 데스크탑·xita 웹·`xita update --beta`) | 7 운영 |
| 2026-11-03 | 자가 관리에 이슈 정리 섹션(`issues`, GitHub·Linear 열린 이슈 → 중복·오래된 것·우선순위 인사이트와 할 일, 이슈는 읽기만), 섹션별 켜기·끄기(`sections_off`), 자동 조사 전체 끄기(`auto_research`) | 2 핵심 루프 |
| 2026-11-03 | xita 웹 채팅: 대기열 기본(입력창 위 카드, 즉시 반영·고치기·빼기), 멈춤·첨부 아이콘, 파일 첨부(`/v1/sessions/{id}/attach` → `.xita/attachments/`), 추론 뇌 아이콘, 채팅 안 승인 카드 | 3 상태 수명주기 |
| 2026-11-03 | 배포 승인을 다른 기기에서도(xita 웹이 켜져 있을 때, `/v1/runs` 와 같은 규칙. 직접 배포 시작은 여전히 이 맥만), xita 웹 채팅이 떠 있는 동안 승인 요청·진행 중 배포를 4초마다 따라감 | 8 규제·권한 |
| 2026-11-03 | 세션 지켜보기 스트림(`/v1/sessions/{id}/events`, `origin` 으로 자기 턴 거름): xita cli·웹·데스크탑 어디서 보낸 턴이든 같은 세션을 연 채팅에 실시간으로 보임. xita 데스크탑 제품 채팅에도 소유자 승인 카드(4초마다)·실행 중 배포 줄 | 2 핵심 루프 |
| 2026-11-03 | xita cli 알림을 Xita.app 이 띄움(`xita://notify`): 누르면 작업 터미널(`XITA_RUN_ID`)이면 xita 데스크탑의 그 작업으로, 아니면 그 터미널 앱·탭(tty)으로. xita 데스크탑 채팅: 모델·effort 를 입력창 아래로, 긴 대화 제목 자르기 | 7 운영 |
| 2026-11-03 | 채팅(xita 데스크탑·웹): 최신 응답으로 가는 ↓ 단추, 들어올 때 맨 아래, 데스크탑은 맨 아래를 볼 때만 따라 내려감 | 3 상태 수명주기 |
| 2026-11-03 | 배포 수정: 앱마다 Play edit 하나(배포 중 트랙 조회 건너뜀 — 새 edit 이 배포 edit 을 만료시키던 문제), 만료 시 새 edit 으로 한 번 재시도, commit 에 Content-Length: 0 (HTTP 411) | 6 예외 |
| 2026-11-04 | 채팅 입력창 여러 줄(기본 3줄, ↩ 보내기·⇧↩ 줄바꿈, 데스크탑은 NSTextView), 파일 도구가 임시 폴더와 사용자가 메시지에 적은 경로(`granted.json`)를 열기 | 8 규제·권한 |
| 2026-11-04 | 채팅 모델·effort 를 입력창 아래(뇌 아이콘+값, 현재 값 체크), 상태 줄 게이지 → 턴 메트릭(TTFT·TPS·토큰·캐시·컨텍스트, cli 와 같은 정의). claude-cli·opencode-cli 시간 제한을 무출력 600초(전체 상한 6배)로 | 7 운영 |
| 2026-11-04 | 배포 직접 지시: 이번 턴 소유자 메시지의 배포 문장을 `owner_quote` 로 대조하면 승인 없이 실행(프로덕션은 프로덕션 뜻 필요, 물음·실패 보고 제외), 하네스가 모델의 `_` 인자를 지움 | 8 규제·권한 |
| 2026-11-04 | 채팅 상태에 git 브랜치(.git/HEAD), xita 데스크탑 오른쪽 사이드바 탭 줄 전체 폭, TUI 최신으로 단추(클릭·Ctrl+End) | 3 상태 수명주기 |
| 2026-11-04 | 결정 #5 변경: 승인 기본 없음(출시·출시 완료·배포 모두 바로 실행, 프로덕션 고정 승인 제거), `[approval] require` 로만 승인, 데몬 실행 간격 5초 | 결정 목록 #5, 8 규제·권한 |
| 2026-11-04 | 심각한 작업 재확인: auto 모드에서도 sudo·rm -r(임시·빌드 폴더 제외)·강제 push·reset --hard·DB 삭제·디스크 지우기·publish·시스템/보안 설정 파일 쓰기는 채팅에서 한 번 더 허용을 받는다(항상 허용에 남지 않음) | 8 규제·권한 |
| 2026-11-04 | 채팅 상태 줄: 모델 글자 빼고 컨텍스트 링(초록·노랑·빨강) 하나, xita 웹은 탭 복귀·온라인 복귀 때 뒤에서 다시 붙어 대화를 맞춤 | 3 상태 수명주기 |
| 2026-11-04 | 재확인 목록 추가: docker 볼륨 삭제(volume rm/prune·system prune·compose down -v), DB 마이그레이션·시드 실행, terraform destroy/apply·kubectl delete, 프로젝트 .env 쓰기. 위험 호출은 `reason`(왜 하는지) 없이는 묻지도 않고 다시 부르게 하며, 확인 창에 이유를 보인다 | 8 규제·권한 |
| 2026-11-04 | 위험 작업 지속 허용: "이 세션 동안 허용"·"항상 허용"이면 같은 종류(판정 이유 앞부분)를 그 세션 동안 묻지 않음, settings.toml 에는 저장하지 않아 새 세션에서 다시 물음 | 8 규제·권한 |
| 2026-11-04 | 재확인 예외(auto 모드만): 명령에 테스트 표시가 분명한 데이터 작업(마이그레이션·시드·DB 지우기·docker 볼륨 삭제·.env.test 쓰기), 프로젝트 .env 가 로컬 환경+로컬 DB 인 마이그레이션·시드, 임시 폴더·이 세션에서 에이전트가 만든 파일·폴더 삭제(`created.json`)는 묻지 않음. 운영 흔적이 있거나 근거가 모자라면 묻고, ask 모드는 모두 묻는다 | 8 규제·권한 |
| 2026-11-25 | explore 자식 적응 effort: 읽기·검색만 하는 서브에이전트는 `low` 로 시작하고 도구 실패·같은 호출 반복·찾기 실패 2회 연속·예산 초과가 나면 한 단계씩 올린다(상한은 세션 effort, 3스텝 연속 깨끗하면 한 단계 내림). 빈 보고·반복 종료·도구 호출 0회·근거 없음·`ESCALATE` 보고는 한 단계 올려 같은 자식을 한 번 이어서 돈다. 루프는 그대로 두고 provider 래퍼가 요청마다 바꾼다 — 스텝마다 `effort_sent` 에 남는다 | 7 운영 |
| 2026-11-25 | 서브에이전트 난이도·모델: `agent` 도구에 `weight`(light·normal·heavy). general light·normal 은 세션 effort 한 단계 아래부터 적응(기본 켜짐, heavy 는 세션 값). explore 모델 자동 선택은 속도표(세션 로그의 스텝당 초)로 구현만 하고 기본은 꺼둠 — 속도만 보면 조용히 틀린 모델로 간다(glm-5.3-flash 어려운 8문항 0/8). `explore_model` 로 고정. 모델은 자식 설정에서 정해 요청 헤더가 처음부터 실제 모델이 된다(커널 변경 없음). 캐시 `cache/model-speed.json`·`cache/models/models-dev-facts.json` | 7 운영 |
| 2026-11-25 | 질문 카드 글 복사: 앱·웹은 선택지 이름·설명·머리·안내문을 드래그로 고를 수 있다(단추 → 글 줄, 앱의 누름은 이벤트 감시로 판정). cli 는 `c` 로 질문·선택지 복사 | 7 운영 |
| 2026-11-26 | auto 모드 = full access (소유자 결정 xita-d-auto-full-access): 허용 폴더 밖 쓰기·인증 파일 읽기·쓰기·프로젝트 수준 위험 작업(강제 push·DB 삭제·publish·.env 쓰기·폴더 삭제 등)을 묻지 않는다 — 변경을 버리는 git(reset --hard·clean -f·stash drop 등)은 백업 뒤 진행. 재확인은 시스템·홈 파국만: sudo·디스크 지우기·끄기·curl\|sh·launchctl 언로드·홈 전체·홈 핵심 폴더(~/Library·~/Documents …)·다른 사용자의 홈·/Applications·볼륨 하나 삭제, 시스템 폴더·셸 설정·~/Library/LaunchAgents 쓰기. 2026-11-04 의 재확인 목록·테스트 환경 예외·created.json 예외와 auto 의 허용 폴더 밖 승인 카드는 이 행으로 대체된다. ask·plan 은 그대로. 서브에이전트 자식은 권한 훅을 거치지 않아 HandsOffHook 이 같은 판정을 한다 | 8 규제·권한 |
| 2026-11-26 | AI 사용량: 데몬 `GET /v1/usage` — 연결된 provider 별 5시간·주간(·월간) 사용률·초기화 시각·소진 예상(5분 캐시, 응답에 키 없음, 어느 기기든). 앱·웹 사이드바 메뉴 "AI 사용량"(60초 갱신·새로 고침). Z.AI·Claude 구독은 조회되고 Alibaba Token Plan 키는 인증이 안 돼 지원 안 함 | 7 운영 |
| 2026-11-26 | Alibaba Token Plan 사용량은 `bl usage token-plan --output json`(이 기기의 bl CLI 콘솔 로그인)로 조회한다 — bl 2.9.0 은 월간 창(`per1MonthPercentage`·`per1MonthResetTime`)만 준다. bl 이 없으면 "이 기기에 bl CLI 가 없습니다", 로그인이 안 됐으면 "bl CLI 로그인이 필요합니다" | 7 운영 |
| 2026-11-26 | 데몬 등록을 레거시 LaunchAgent plist 에서 `SMAppService.agent(plistName:)` 로 — plist 는 Xita.app/Contents/Library/LaunchAgents/ 에 두고 `BundleProgram = Contents/Helpers/xitad`(앱을 옮겨도 따라감). 데몬의 TCC 권한 주체가 Xita 앱 하나가 된다. 예전 plist 는 앱이 열릴 때 자동으로 옮기지 않는다(같은 날 소유자가 끔 — 권한은 이미 데몬에 붙어 있고 새 방식은 미검증): 그대로 두고 데몬 버전이 앱과 달라지면 옛 job 을 `kickstart -k` 로만 다시 띄운다. 옮기기(백업·bootout·등록, 실패 시 복원)는 연결 화면 단추로만 한다. `/health` 에 `full_disk_access` 추가. 새 방식의 실제 등록·TCC 귀속은 아직 확인하지 못함 | 7 운영 |
| 2026-12-11 | AI 사용량에 종류 `headers`(마지막 응답 기준): 조회 API 없이 모델 응답 머리로만 한도를 주는 HTTP provider(EXAONE: `x-{second,minute,day}-rate-limit[-remaining]`, 호출 수) — 커널(`xita-llm/http.rs`)이 성공 응답 머리를 읽고 하네스(`ratelimits.rs`)가 provider 별 마지막 값을 `cache/rate-limits.json` 에 남기면 `/v1/usage` 가 일일·시간당·분당 호출(초당은 뺌)·OpenAI 꼴 요청·토큰 한도 창으로 보인다. 확인용 호출은 하지 않는다(EXAONE 일일 100회). 남긴 적 없으면 전처럼 '지원 안 함'. 같은 날 EXAONE 프리셋을 `k-exaone`·창 1,048,576·`preserve_thinking` 으로 갱신(12-07 이름 통합) | 7 운영 |
| 2026-12-19 | 턴 도중 대화 열기·보기(`POST /v1/sessions`·`GET /view`)는 턴 시작 때 찍어 둔 화면의 transcript 를 그 세션 폴더 로그(`commands::transcript_from_log`)로 바꿔 준다 — 긴 턴 도중 새로고침·다시 열면 그 턴 내역이 통째로 빠지던 것을 고침. 웹·앱·cli 는 `watch/turn` 의 t 이후 시각의 기록 사용자 줄이 있으면 사용자 말을 다시 붙이지 않는다 | 7 운영 |
| 2026-12-19 | 질문 카드 아래 단추: [이전](두 번째 질문부터)·[답하지 않기]·[확정](여러 개 고르기는 하나 이상 켰을 때만), 직접 입력 중엔 [목록으로]·[확정]. 키(↩·Esc·←)는 그대로 — 키보드 없는 폰 웹에서도 답하게. 터치 기기 웹은 키 안내를 숨긴다 | 7 운영 |
| 2026-12-22 | 매출 성장 루프: 스토어 유입·앱별 주문 수집, 성장 담당 섹션(`growth`, 병목 진단 + 바로 쓸 초안이 있는 마케팅·스토어·가격 제안), 보고함은 매출 효과순 5개만·자동 기록은 확인 없이 `log` 로·정할 것 없는 처리는 스스로 닫힘, 승인(`ship`)하면 스토어 문구·프로덕션 배포까지 데몬이 실행, 나간 제안의 앞뒤 성적표, 문서·주석만 바뀐 빌드는 배포 제안에서 제외 | 2 핵심 루프, 6 예외, 8 규제·권한 |
| 2026-12-28 | 저장소 겹침 막기(작업 터미널·보고함 처리 공용), 겹칠 때만 분리 폴더와 합치기·버리기 버튼, 보고함 처리의 검수(다른 모델의 새 세션, 되돌리기 2번, 남으면 배포 멈춤)와 섹션별 모델 '검수' | 2 핵심 루프, 데이터 모델(Worktree), 6 예외 |
| 2026-12-28 | 코드 동기화 (core 4e23bb6 · desktop 8a72599): 맨 위를 현황과 됨·계획 색으로 바꿈. 외부 반출 가드(처음 보는 주소만 묻고 기억), 테스트 약화 감지 기준, Claude CLI 파일 자동 첨부 끔을 예외에 추가. 이미 만들어진 승인 요청·배포·모델 대체의 `[미구현]` 을 워크플로우에서 뗌 | 현황, 한눈 지도, 6 예외, 코드 기준, workflow.html (note·Approval·exec·llmfail) |
| 2026-12-28 | 분석 섹션의 추론 강도를 채팅과 분리(할 일 정리 low, 나머지 medium), 추천 모델은 계열의 최신 버전으로 | 4 숫자 규칙 |
| 2026-12-28 | 보고함의 새 제품 제안 카드에 메모 본문 전체(`detail`)를 붙여 웹·데스크탑에서 펼쳐 읽는다. 저장하지 않고 줄 때마다 메모에서 읽는다 | 2 핵심 루프(보고함 카드) |
| 2027-01-02 | 코드 동기화 (core 54c9ad6 + 미커밋): 검증 게이트가 옵션·파이프·묶음 실행도 검증 명령 자체의 종료 코드로 인정하고 내용 지문은 커밋과 무관하게, 막을 때 앞 보고를 되풀이하지 않게, 분리 폴더 변경은 `run_dir` 기준, claude-cli provider는 telemetry off env로 실행 | 현황·한눈 지도, 2 핵심 루프, 데이터 모델(Change `run_dir`), 6~8 표(검증 인정·보고 중복·외부 LLM 데이터), 코드 기준, workflow.html(`llm`·`record` 위험) |
