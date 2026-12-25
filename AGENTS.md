# 설계 원칙

아래 설계 원칙을 따른다. 코드를 바꾸기 전에 읽는다.

1. **Model-visible ⟺ logged.** 모델에 보낸 요청은 세션 로그만으로 바이트 단위까지 다시 만들 수 있어야 한다. 메시지는 이벤트마다 순수 함수(`xita_session::derive`)로 한 번 만든다. 요청에 로그 밖의 내용을 끼워 넣지 않는다.
2. **캐시 안정성은 결과로 생긴다.** 1을 지키면 prefix cache가 유지된다. 요청 헤더(provider·model·도구 스키마)는 바뀔 때만 기록하고, 도구 목록은 이름순으로 고정한다. 프롬프트를 바꿔야 하면 history 뒤에 덧붙인다.
3. **Plugins, not loop changes.** 새 동작은 `Hook`(`on_request_error`·`pre_tool`·`post_tool`·`on_stop`)과 `Tool`로만 붙인다. 예외: 요청 직전 컨텍스트 정리(압축)는 세션 가변 접근이 필요해 `ContextGuard` 확장점으로 붙인다 — 루프는 guard의 내용물을 모르고 하네스가 넣는다(턴 중간 압축 체크). 이 밖에 루프를 바꿔야 하면 이 문서부터 고친다.
4. **실패해도 짝을 맞춘다.** 취소·실패 시 tool call마다 결과를 합성한다(`TOOL_OUTCOME_UNKNOWN`, `ABORTED_BEFORE_DISPATCH`, `TOOL_NOT_STARTED`). 결과를 모르는 도구는 자동 재시도하지 않는다.
5. **병렬은 분류로.** 도구는 호출 하나만 보고 Safe/Exclusive를 정한다. 모르면 Exclusive. 연속 Safe는 최대 `max_parallel`개 동시, Exclusive는 순서 barrier.
6. **재시도는 같은 요청을 다시 보낸다.** 프롬프트를 다시 조립하지 않는다. 일시적 오류 5종(RATE_LIMIT, SERVER, TIMEOUT, TRANSPORT, EMPTY_RESPONSE)만, `Retry-After` 우선.
7. **세션 포맷 버전은 정수 하나.** `session.vN.jsonl`. 미래 버전은 거부, 과거 버전은 인접 migration, 기존 파일은 고치거나 지우지 않는다. 이벤트 종류 추가는 `"ignorable": true`.
8. **No hardcoded tunables. Misconfiguration fails loud.** 바뀔 수 있는 값은 검증되는 설정으로 둔다. 모르는 key, 없는 profile, 정의 안 된 provider는 바로 에러.
9. **설정은 층으로.** 표는 재귀 병합, `id`가 있는 행 배열은 같은 id면 통째로 교체·없으면 추가.
10. **Model Experience.** 모든 crate 문서에 "What the model sees / Token effect / KV Cache effect"를 적는다.
11. **추론은 출처로만 돌려보낸다.** 추론(서명·암호문 포함)은 `Reasoning.source`(`provider/api`)가 같은 요청에만 넣는다. 모델을 바꾸면 이전 추론은 보내지 않는다.
12. **로그는 밖으로 보내지 않는다.**

커널(`xita-llm`·`xita-session`·`xita-tools`·`xita-loop`)에는 바뀌지 않는 기초만 둔다. 프롬프트·도구·정책·재시도·압축은 하네스 층에 둔다.

# 제품 컨셉 (작업 전에 먼저 읽는다)

- **XITA 는 제품 진행·출시 관리 도구다.** 여러 제품(앱)을 혼자 또는 작은 팀으로 운영하는 사람이 제품·할 일·마일스톤·출시·출시 준비·결정·인사이트·메모를 관리한다. 본체는 xita 데스크탑(`../desktop`)이다.
- **xita cli(`xita`)는 헬퍼다.** 사용자가 던지는 아이디어·요청을 받아 같은 workspace(`~/.xita-workspace`)에 정리하고, xita 데스크탑이 그걸 보여 준다. xita cli 로 XITA 자신을 고치고 키우는 것(자가개선)도 헬퍼의 일이다.
- **채팅앱이 아니다.** xita 데스크탑을 대화 중심으로 바꾸지 않는다. 범용 코딩 에이전트 기능(서브에이전트·MCP 같은 것)을 더 늘리는 일은 따로 요청이 있을 때만 한다.

# 용어

문서·주석·화면 문구에서 제품 구성은 이 이름으로만 부른다 (데스크톱·CLI 헬퍼·웹 콘솔·관리 앱 같은 다른 이름을 쓰지 않는다).

| 이름 | 가리키는 것 |
| --- | --- |
| xita cli | 터미널 에이전트 `xita` |
| xita 데스크탑 | macOS 앱 (`../desktop`, Xita.app) |
| xita 모바일앱 | 모바일 앱 |
| xita 웹 | 데몬이 `/app/` 으로 띄우는 웹 화면 |

# 저장소

| 위치 | 내용 |
| --- | --- |
| `core` (여기) | Rust: xita cli(`xita`), `xitad` 데몬, 하네스, workspace 코어 둘(`xita-domain`: 에이전트 도구용, `xita-ws`: xita 데스크탑용 — 옛 xita-core 를 옮긴 것). `scripts/release.sh`(macOS·리눅스 릴리스)·`scripts/build-linux.sh`·`scripts/install.sh`(공통 설치), brew cask. `docs/`: 계약(`docs/PORTFOLIO.md`)·설계(`docs/plans/`). 도메인맵(`docs/domain/`)은 로컬에만 두고 git 에 넣지 않는다 |
| `../desktop` | SwiftUI 앱. `XitaManage`(관리 화면, 본체) · `XitaCoreBridge`(xitad `/v1/ws/…` 클라이언트) · `Xita`(진입점·데몬 연결·에이전트 대화 창) |
| 옛 `xita` 저장소 | TS 서버·옛 macOS 앱·xita 웹. 참고용. 도구·문서는 옮겼다 (도메인맵도 이제 여기 `docs/domain/` 을 고친다. 커밋하지 않는다) |

# 고치고 확인하는 순서

1. 바꾸기 전에 관련 파일·호출부·테스트를 읽는다. xita 데스크탑이 쓰는 API(`crates/xita-daemon/src/ws.rs`)는 `../desktop/Sources/XitaCoreBridge/Bridge.swift` 와 같이 바꾼다.
2. 검증: `cargo fmt` → `cargo clippy --workspace --all-targets`(경고 0) → `cargo test --workspace`. xita 데스크탑을 건드렸으면 `../desktop` 에서 `swift build` · `swift test`(관리 화면 테스트는 `target/debug/xitad` 를 띄우므로 먼저 `cargo build`).
3. 실제 동작 확인은 디버그 빌드로 따로 띄운다: `XITA_HOME=<임시> XITA_WORKSPACE=<workspace 사본> ./target/debug/xitad serve --listen 127.0.0.1:4319`. 실제 `~/.xita-workspace` 에 쓰는 확인은 하지 않는다.
4. 고친 코드는 릴리스·업데이트 뒤에야 설치된 `xitad`(기본 4317)에 반영된다. 설치된 데몬 재시작, `xita update`, `scripts/release.sh`, commit·push 는 저장소 관리자의 확인을 받고 한다. commit 에 `Co-authored-by:` 를 넣지 않는다.
5. 릴리스는 `scripts/release.sh` 하나로 core(macOS·리눅스) → desktop 순서로 올라간다(GitHub 러너 쓰지 않음).
6. xita 웹은 `crates/xita-daemon/web/` 정적 파일(app·index 와 터미널용 `vendor/` xterm.js)을 `include_str!` 로 넣으므로 고친 뒤 다시 빌드해야 반영된다. xita 데스크탑·웹 화면은 같은 API 를 같이 맞춘다 (`docs/PORTFOLIO.md`).

# 알려진 한계

- 민감도 라우팅(민감한 작업을 로컬 provider 로 강제)은 없다. 사용자가 AI 분석 모델·섹션별 모델(`[portfolio.models]`)을 고르고, 설정 화면이 수익·크래시·리뷰 문장이 그 제공자에게 전송된다고 알린다. 로컬만 쓰려면 로컬 provider 를 등록해 고른다. 모델 대체 체인은 하네스 턴 단위로만 있고 서브에이전트·포트폴리오 조언에는 없다.
- `xita-domain` 과 `xita-ws` 는 같은 파일 형식을 다른 코드로 쓴다(리비전 잠금은 `.xita/workspace.lock` 으로 맞춰 둠). 하나로 합칠 예정이다. 확인된 차이: `/v1/ws/op` 는 `a: b` 같은 값을 따옴표 없이 써서 xita-domain 이 그 문서를 못 읽는다.
