[English](README.md) | 한국어

# XITA Core

**XITA**의 Rust 코어입니다. 터미널 에이전트(`xita`), 로컬 게이트웨이 데몬(`xitad`), 그리고 둘이 함께 쓰는 커널·하네스·workspace 크레이트가 들어 있습니다.

XITA는 여러 제품을 혼자 또는 작은 팀으로 운영하는 사람을 위한 **제품 진행·출시 관리 도구**입니다. 제품·할 일·마일스톤·출시·결정·메모 관리는 **xita 데스크탑**([xita-app/desktop](https://github.com/xita-app/desktop))이 맡고, **xita cli**(`xita`)는 그 옆에서 돕는 헬퍼입니다. 말로 던진 아이디어와 요청을 같은 workspace에 정리하고, 저장소에서 직접 코드 작업도 수행합니다.

설계 원칙과 작업 규칙은 [AGENTS.md](AGENTS.md)에 있습니다.

## 미리보기

### xita cli (터미널 TUI)
![xita cli TUI](docs/images/xita-cli-tui.png)

### xita 웹 — 현황 대시보드 · 제품 채팅 워크스페이스
![xita web 현황](docs/images/xita-web-home.png)
![xita web 제품 채팅](docs/images/xita-web-chat.png)

## 설치

### macOS (Apple Silicon) — 앱 + CLI

```sh
brew tap xita-app/core https://github.com/xita-app/core
brew install --cask xita-app/core/xita    # Xita.app + xita cli + xitad 데몬
open -a Xita                              # 처음 한 번: 데몬 등록 (로그인 시 자동 실행)
xita connect                              # 사용할 LLM provider 연결
```

- **업데이트**: `xita update` (xita 데스크탑·xita cli·데몬을 함께 바꿉니다). `--check`는 확인만 하고, `--beta` / `--stable`로 채널을 전환합니다.
- **제거**: `brew uninstall --cask xita` (데몬 등록 해제, 설정과 세션은 `~/.xita`에 남습니다).
- **직접 설치**: [xita-app/desktop Releases](https://github.com/xita-app/desktop/releases)에서 `Xita-macos-arm64.zip`을 받아 `/Applications`에 넣고 열어도 됩니다. 처음 열 때 CLI 링크와 데몬 등록을 자동으로 처리합니다.

### 리눅스 (arm64·amd64) · macOS CLI만 — 한 줄 설치

```sh
curl -fsSL https://raw.githubusercontent.com/xita-app/core/main/scripts/install.sh | sh -s -- --beta
xita connect
```

- `~/.local/bin`에 `xita`·`xitad`를 설치합니다(`--prefix <폴더>`로 변경). 안정 릴리스만 받으려면 `--beta`를 빼세요.
- 옵션: `--beta`, `--version <태그>`, `--prefix <폴더>`, `--from <로컬 폴더>`.
- 리눅스에서 클립보드 그림 붙이기(`Ctrl+V`)는 Wayland면 `wl-clipboard`, X11이면 `xclip`이 필요하며 큰 그림은 ImageMagick으로 줄입니다. 데몬은 필요할 때 `xitad serve`로 띄웁니다.
- 업데이트는 `xita update` 또는 설치 스크립트 재실행, 제거는 `rm ~/.local/bin/xita ~/.local/bin/xitad`.

## 사용

```sh
xita                                  # 대화 (터미널이면 TUI, 아니면 줄 단위)
xita -p <provider> -m <model> -e high # provider·모델·추론 강도 지정 (-m 은 provider/model 지원)
xita run "이번 주 할 일 정리해줘"       # 한 번 실행
xita run --json "..."                 # NDJSON 이벤트 스트림 (headless)
xita chat "/work <할 일 id>"          # 첫 메시지와 함께 대화 열기
xita -s <session-id>                  # 세션 이어가기
xita web                              # 브라우저로 xita 웹 열기
xita sessions [--all]                 # 이 폴더 세션 목록 (--all: 전체 폴더)
xita models [--remote] [--json]       # provider·모델 목록 및 학습된 effort 지원
xita efforts [--probe] [--json]       # 추론 강도 목록 (--probe: 현재 모델 직접 확인)
xita config                           # 병합된 최종 설정 출력
```

### 다른 앱·스크립트에서 호출하기

`-m`(모델명 또는 `provider/model`)과 `-e`(`none|low|medium|high|xhigh|max|ultra`)로 실행 인자를 넘길 수 있습니다.

```sh
xita -m "$MODEL" -e "$EFFORT"
xita run -m "$MODEL" -e "$EFFORT" "..."
```

선택 가능한 값은 `xita models --json`과 `xita efforts --json`으로 조회합니다. 모델별 effort 지원 여부는 요청 응답을 통해 자동으로 학습해 `$XITA_HOME/cache/effort.json`에 저장합니다.

## TUI

`/`를 입력하면 명령 목록이 뜨고 실시간으로 걸러집니다.

| 명령 | 설명 |
| --- | --- |
| `/models [provider/model \| refresh]` | 모델 선택 · provider 목록 새로고침 |
| `/connect`, `/disconnect [id]` | provider 연결 · 해제 |
| `/effort <level \| default \| probe>` | 추론 강도 설정 (`none` … `ultra`) |
| `/mode [auto \| ask \| plan]` | 권한 모드 전환 (`Shift+Tab`) |
| `/fallback [add\|remove\|set\|clear]` | 턴 단위 대체 모델 순서 설정 |
| `/context-usage`, `/context-window`, `/compact` | 컨텍스트 사용량 · 창 제한 · 압축 |
| `/cost` | 세션 토큰 사용량·비용 |
| `/rewind [turn [all\|chat\|files]]` | 특정 턴으로 대화·파일 수정 되감기 |
| `/new`, `/fork`, `/sessions [all]`, `/resume [id]`, `/reload`, `/rename <title>` | 세션 관리 |
| `/update` | `xita update` 실행 후 같은 세션으로 재진입 |
| `/work [id]` | 제품 할 일 골라 시작 |
| `/go [auto \| ask]` | `plan` 모드 종료 후 계획 실행 |
| `/permissions [clear [kind]]` | `ask` 모드 항상 허용 목록 조회·초기화 |
| `/jobs`, `/harness`, `/mcp`, `/memory` | 백그라운드 작업 · 하네스 · MCP 서버 · 기억 |
| `/language [ko \| en]` | 화면 언어 전환 |
| `/clear`, `/help`, `/exit` | 화면 지우기 · 도움말 · 종료 |

- **단축키**: `Enter` 보내기 · `Shift+Enter` / `Alt+Enter` / `Ctrl+J` 줄바꿈 · `↑↓` 줄 이동·입력 기록 · `→` 다음 메시지 제안 채우기 · `Shift+Tab` 권한 모드 · `Ctrl+V` 클립보드 그림 · `Ctrl+O` 도구 결과 전체 펴기/접기 · `Esc` 멈춤 · `Ctrl+D` 종료. `!`로 시작하면 셸 명령을 바로 실행해 다음 턴에 전달합니다.
- **Steer & Queue**: 응답 중에 `Enter`를 누르면 현재 턴의 다음 단계에 끼워 넣고(steer), `Tab`을 누르면 응답 종료 후 새 턴으로 보냅니다(queue). xita 웹·xita 데스크탑 채팅도 동일합니다.
- **대화형 카드**: 도구 승인 카드에 이 세션/항상 허용의 실제 적용 범위를 표시하며, 질문 카드(`ask_user`)는 방향키·숫자 선택, 직접 입력, `c` 키 복사를 지원합니다.
- **인라인 그래픽**: Kitty-graphics 지원 터미널(Kitty, Ghostty, WezTerm 등)에서는 `mermaid`·`svg` 블록을 인라인 그림으로 렌더링하고, 그 외 터미널에서는 텍스트로 깔끔하게 대체합니다.
- **사용자 정의 명령**: `$XITA_HOME/harness/commands/<이름>.md` 파일이 `/<이름>` 명령이 되며 `$ARGUMENTS`로 뒤쪽 인자를 받습니다.

## 에이전트 기능

- **내장 도구**: `read_file`, `grep`, `glob`, `edit_file`, `write_file`, `shell`(백그라운드 job 포함), `todo_write`, `ask_user`, `web_fetch`, `web_search`, `agent`(서브에이전트), `memory_*`, `xita_*` workspace 도구, MCP 서버 도구.
- **권한 모드**:
  - `auto` (기본): full-access 실행. 시스템·홈 파국 동작(`sudo`, 디스크 포맷·지우기, 종료·재시작, `curl | sh`, `launchctl` 언로드, `/`·`~` 전체 삭제, 시스템 폴더·셸 설정·`~/Library/LaunchAgents` 쓰기)만 재확인합니다.
  - `ask`: 파일 수정·셸·MCP 실행 전 확인 (`y` 한 번 · `a` 이 세션 동안 · `r` 해당 범위 항상 허용).
  - `plan`: 읽기 전용 계획 모드 (`/go`로 실행 전환).
- **시크릿 마스킹·외부 반출 가드 (`leak`)**: 도구 결과에서 감지된 시크릿은 모델과 세션 로그에 넘기기 전에 마스킹하고, 시크릿을 실은 외부 도구 호출은 거절합니다. 외부 반출은 `auto` 모드를 포함해 모든 모드에서 확인합니다(루프백·tailnet 제외). 비밀 파일 내용과 DNS 반출은 매번, 토큰을 쓰는 API 호출과 로컬 파일 업로드는 처음 보는 주소일 때만 묻고, 카드에 무엇이 어디로 가는지 보여 줍니다. 허용한 주소는 `/permissions` 로 지웁니다.
- **안전한 수정·되감기**: 기존 파일은 읽은 뒤에만 수정하며 `/rewind`로 되돌릴 수 있습니다. `auto` 모드에서 변경을 버리는 git 명령(`reset --hard`, `clean -f`, `checkout -- .`, `stash drop`, `branch -D`)은 실행 직전 자동 스냅샷을 남깁니다.
- **서브에이전트 (`agent`)**: `explore`(읽기 전용)·`general`·`research` 종류와 난이도(`weight`: `light`/`normal`/`heavy`), 적응형 추론 강도를 지원합니다(`config.toml`의 `[subagent]`).
- **프로젝트 지침·스킬**: git 저장소 루트부터 작업 폴더까지(비-git 래퍼 폴더에서는 하위 git 저장소 포함) `AGENTS.md`·`CLAUDE.md`·`DESIGN.md`와 `.agents/skills`·`.claude/skills` 스킬을 읽어 병합합니다.
- **컨텍스트·기억**: 긴 도구 결과는 디스크에 페이징(`context_recall`로 필요한 구간만 조회)하고, 창 한계에 가까워지면 자동 압축합니다. 세션을 넘는 기억은 `$XITA_HOME/memory/`에 저장합니다(`memory_write` / `memory_read`).

### 말로 기록하기 (`xita_*` 도구)

등록된 제품 저장소에서 세션을 열면 해당 제품에 자동 연결되어 공유 workspace(`$XITA_WORKSPACE`, 기본 `~/.xita-workspace`)에 바로 기록합니다.

| 도구 | 역할 |
| --- | --- |
| `xita_projects`, `xita_work`, `xita_records` | 제품 목록 · 작업 보드 · 결정/인사이트/출시/기능/메모함/승인/문서 조회 |
| `xita_work_add`, `xita_work_move`, `xita_work_edit`, `xita_work_start`, `xita_work_finish` | 할 일·마일스톤 관리, handoff 시작·리뷰 마감 |
| `xita_decision_*`, `xita_insight_*`, `xita_memo_*` | 결정·인사이트·메모 기록 및 편집 |
| `xita_release_*`, `xita_capability_*`, `xita_readiness_set`, `xita_product_*` | 출시 계획·완료, 기능, 출시 준비, 제품 정보 관리 |
| `xita_store_listing*`, `xita_ad_ids_set`, `xita_deploy` | Google Play 등록정보, AdMob ID, 빌드·업로드 |
| `xita_undo` | 저널 기반 기록 되돌리기 |

## Provider 및 설정

`xita connect`(또는 TUI `/connect`)로 provider를 연결합니다. OpenAI, Anthropic, Google Gemini, DeepSeek, xAI, Mistral, Groq, OpenRouter, LiteLLM, Ollama, LM Studio, vLLM, Moonshot, MiniMax, Together AI, Fireworks AI, Cerebras, Z.ai, Alibaba, Claude 구독(`claude-cli`), OpenCode(`opencode-cli`), Gemini 구독(`agy-cli`), Custom 엔드포인트를 지원합니다.

| wire 형식 (`api`) | 경로 / 런타임 | 비고 |
| --- | --- | --- |
| `openai-chat` (기본) | `{base}/chat/completions` | `reasoning_content` 추론 지원 |
| `openai-responses` | `{base}/responses` | reasoning item 유지 |
| `anthropic-messages` | `{base}/v1/messages` | thinking 블록, prompt caching (`cache_ttl` 5m/1h) |
| `claude-cli` | `claude -p` | Claude Code 구독 로그인 사용 |
| `opencode-cli` | `opencode run` | OpenCode provider 사용 |
| `agy-cli` | `agy -p` | Antigravity CLI 로그인 사용 |

설정은 내장 기본값 → `$XITA_HOME/config.toml` → `--profile <name>` → `--patch <file>` 순으로 병합됩니다(`$XITA_HOME` 기본 `~/.xita`).

- API 키는 `$XITA_HOME/auth.toml`(`0600`)에 저장하거나 `api_key_env`로 참조합니다.
- 하네스 커스터마이징은 `$XITA_HOME/harness/`(`AGENTS.md`, `CLAUDE.md`, `rules/*.md`, `skills/<name>/SKILL.md`, `hooks.toml`, `policy.toml`, `commands/*.md`)에 둡니다.
- MCP 서버는 `config.toml`의 `[[mcp]]`로 등록합니다(stdio `command` 또는 streamable HTTP `url`).

## 데몬 (`xitad`) · 포트폴리오 · xita 웹

`xita`는 실행 중인 `xitad`가 있으면 턴과 명령을 데몬에 위임합니다(`--local`로 프로세스 내 실행 가능). 덕분에 `xita cli`, **xita 데스크탑**, **xita 웹**이 같은 세션·설정·workspace를 공유합니다.

```sh
xitad serve     # 127.0.0.1:4317 (+ 선택적 Tailscale 100.64.0.0/10 바인딩)
xitad install   # 자동 실행 등록 (macOS Xita.app 은 SMAppService 사용)
```

- `GET /health`를 제외한 모든 요청은 `$XITA_HOME/daemon.token` Bearer 토큰이 필요합니다.
- **포트폴리오 수집·AI 제안**: 저장소 상태, Google Play(트랙·바이탈·리뷰), App Store(버전·평점), AdMob 수익, Play 판매 보고서, GitHub 이슈/PR/CI, Linear 프로젝트를 주기적으로 모아 규칙 신호와 AI 제안을 만듭니다. API 계약은 [docs/PORTFOLIO.md](docs/PORTFOLIO.md)를 참고하세요.
- **xita 웹**: `xita web`으로 데몬에 내장된 `/app/` 웹 화면을 엽니다(xita 데스크탑과 동일한 제품 관리 + 채팅·터미널·탐색기·Git·브라우저 제공).
- **AI 사용량**: `GET /v1/usage`로 연결된 지원 제공자의 쿼터 사용량 창을 조회합니다.

## 크레이트 구성

| crate | 역할 |
| --- | --- |
| `xita-llm` | LLM 어댑터, 메시지·스트림 타입, `Provider` trait, wire 구현 |
| `xita-session` | append-only 세션 로그(`session.vN.jsonl`)와 순수 메시지 projection |
| `xita-tools` | `Tool` trait과 레지스트리 |
| `xita-loop` | turn/step 루프, 훅, 병렬 도구 실행, 취소·실패 처리 |
| `xita-harness` | 설정 층, 재시도, 컨텍스트 압축, leak 가드, 내장 도구, 슬래시 명령, `Runner` |
| `xita-domain` | 에이전트 도구용 workspace(Markdown + YAML) 읽기·쓰기 |
| `xita-ws` | 관리 화면용 workspace 연산 (operation·충돌·승인·출시 준비·handoff) |
| `xita-cli` | `xita` 실행 파일 (TUI·줄 단위·NDJSON·자가 업데이트) |
| `xita-daemon` | `xitad` HTTP + SSE 게이트웨이, 포트폴리오 수집, 내장 웹 UI |

## 개발

```sh
cargo build
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
scripts/install-macos.sh   # 소스 빌드를 ~/.local/bin 에 설치 (--uninstall 로 해제)
```

릴리스는 `scripts/release.sh`(베타) 또는 `scripts/release.sh --stable`로 로컬에서 빌드·서명(`XITA_SIGN_IDENTITY`)·공증(`XITA_NOTARY_PROFILE`) 후 업로드합니다. 리눅스 musl 빌드(`arm64`/`amd64`)는 Docker에서 `scripts/build-linux.sh`로 생성합니다(`XITA_SKIP_LINUX=1`로 생략 가능).

## 라이선스

[MIT](LICENSE)
