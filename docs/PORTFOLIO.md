# 포트폴리오 — 앱 현황 자동 수집·분석

xita 데스크탑·xita 웹이 같이 쓰는 데몬(`xitad`) API 계약이다. 데몬이 모으고 계산한다. 화면은 보여 주고 사람의 결정만 받는다.

## 무엇을 모으나

| 무엇 | 어디서 | 필요한 것 |
| --- | --- | --- |
| 로컬 버전 (versionName·versionCode)·패키지명 | 저장소(`repo_path`)의 `app/build.gradle.kts` | 제품에 `repo_path` |
| 스토어 트랙별 versionCode | Google Play Developer API (edit 을 만들어 읽고 커밋 없이 버림) | Play 서비스 계정 키 파일 |
| 최근 리뷰 | Play `reviews.list` | 〃 |
| 크래시율·ANR율·주요 오류 | Play Developer Reporting API | 〃 (Play Console 에서 계정에 보고서 권한) |
| App Store 버전·평점 | iTunes lookup (`bundle_id`, 공개 API) | 제품에 `bundle_id` |
| 광고 수익 (일×앱) | AdMob API (OAuth) | AdMob OAuth 클라이언트 파일 + 동의 1회 |
| 미배포 변경 | 저장소 git 로그 | `repo_path` |
| 진행 중 작업 | workspace 할 일·마일스톤 | — |

키 파일 내용은 응답·로그 어디에도 싣지 않는다 (있는지 여부만).

## 구성 (모노레포 · 여러 저장소)

제품 하나가 앱·웹·CLI 처럼 여러 앱으로 되어 있으면 각각을 구성(component)으로 본다. `repo_path` 폴더(그 폴더가 든 git 저장소의 맨 위나, 따로 된 저장소면 부모 저장소의 맨 위에 앱이 둘 이상이면 그 맨 위)의 바로 아래 폴더와 `apps`·`packages`·`services` 같은 묶음 폴더 한 단계 아래에서 앱(Android·Apple·웹·Rust/Go)을 찾는다. 대표 구성은 `repo_path` 폴더 자신, 없으면 모바일 → macOS → 웹 → 서버 → CLI 순. 구성마다 패키지명·버전·스토어·미배포를 따로 보고, 미배포 커밋은 하위 폴더면 그 폴더 기록으로 한정한다. 제품에 직접 적은 `package`·`bundle_id`·`admob_app_id` 는 대표 구성에만 쓴다.

## 제품 필드 (product frontmatter)

기존 필드(`name`, `status`, `production_status`, `monetization`, `repo_path`, `portfolio`, `codename`, `version`)에 더해:

| 필드 | 값 | 비면 |
| --- | --- | --- |
| `app_type` | `ANDROID` · `IOS` · `MACOS` · `WEB` · `SERVER` · `CLI` · `LIBRARY` · `OTHER` | 저장소에서 추정 (`app_type_source: "detected"`) |
| `package` | Android applicationId (`com.example.app`) | gradle `applicationId` |
| `bundle_id` | Apple bundle id | 없음 |
| `admob_app_id` | `ca-app-pub-…~…` | `AndroidManifest.xml` 의 APPLICATION_ID |
| `web_url` | 서비스 주소 | 없음 |
| `github_repo` | `owner/repo` | `repo_path` 의 `git remote origin` |
| `linear_project` | Linear 프로젝트 이름·id·주소(끝의 uuid 로 매칭) | 이름이 제품 이름과 같은 프로젝트 |

할 일(change)에 `source_url` 이 있으면 GitHub·Linear 이슈에서 가져온 것이다 (중복 가져오기를 막는 데 쓴다).

쓰기는 기존 `POST /v1/ws/op` (`target: "product"`, `kind: "update_field"`)로 한다.

## 설정

`config.toml` (손으로 쓰는 값, 검증됨):

```toml
[portfolio]
refresh_hours = 6        # 자동 수집 주기. 0 = 끔
advice_hours = 24        # 신호가 그대로면 AI 조언을 다시 받지 않는 시간
recent_commits = 30      # 미배포 커밋을 최대 몇 개까지 보여 주나
close_hours = 1          # 마친 일 규칙 정리 주기(시간, AI 없음). 0 = 수집 뒤 한 바퀴에서만
```

`settings.toml` (화면이 쓰는 값, 이 컴퓨터 전용):

```toml
[portfolio]
play_key = "~/…/play-account.json"     # Play 서비스 계정 키 파일 경로
admob_client = "~/…/admob-client.json" # AdMob OAuth 클라이언트 파일 경로
admob_token = "~/…/admob-token.json"   # 동의 후 데몬이 쓰는 파일 경로 (비면 $XITA_HOME/admob-token.json)
play_sales_bucket = "pubsite_prod_rev_…" # Play 판매 보고서 버킷 (선택)
advice_provider = "zai"                # AI 분석에 쓸 provider·model. 비면 기본 선택(settings provider/model)
advice_model = "glm-5.3"

[portfolio.models]                     # 자가 관리 섹션별 모델 (없는 섹션은 위 분석 모델)
code_review = "claude/claude-opus-5-6" # judge · reviews · code_review · research · discover · planning

[portfolio.efforts]                    # 섹션별 생각 깊이 low|medium|high|xhigh|max (없는 섹션은 섹션 기본값: judge 는 low, 나머지 medium)
growth = "medium"

[portfolio.aside]                      # 웹 조사(경쟁 제품·새 제품)를 Aside 브라우저 에이전트에게 (aside CLI)
enabled = false                        # 없으면 aside 가 설치돼 있을 때 켬
model = "openai/gpt-5.6-sol"           # 비면 Aside 기본
effort = "high"                        # off|minimal|low|medium|high|xhigh|max|ultrabrowse, 비면 Aside 기본
```

## 저장 위치 (workspace 아래, 데몬만 쓴다)

| 파일 | 내용 |
| --- | --- |
| `revenue/admob-daily.json` | `{updated_at, days: {"YYYY-MM-DD": {"<admob app id>": {"e": USD, "i": 노출}}}}` (기존 형식 그대로, 날짜 단위 병합) |
| `revenue/acquisition.json` | `{updated_at, days: {"<패키지>": {"YYYY-MM-DD": {visitors, acquisitions, installs, uninstalls, active}}}, sources: {"<패키지>": {"YYYY-MM": [{source, term, visitors, acquisitions}]}}}` (Play 스토어 유입, 받은 달은 통째로 바꾼다) |
| `monitor/outcomes.json` | 나간 제안 `{"<할 일 id>": {product, title, kind, metric, shipped, package, admob_app_id}}` (성적표의 기준일) |
| `monitor/facts.json` | 마지막 수집 결과 (아래 `products[]` 의 store·vitals·reviews 부분과 수집 시각·오류) + `issues: {"<이슈 주소>": {closed, state, checked_at, error}}` (열린 할 일이 가져온 GitHub·Linear 이슈 상태, 한 번에 최대 30개, 한 건 15초 제한, 실패하면 지난 값 + error) |
| `monitor/latest.json` | 마지막 신호·조언 보고서 (+ 날짜별 사본 `monitor/YYYY-MM-DD.json`) |
| `monitor/state.json` | `{dismissed: {"<advice id>": ts}, last_refresh, last_advice}` |

## API

모든 응답은 `/v1/ws` 와 같이 HTTP 200 + `{"ok":true,…}` 또는 `{"ok":false,"code","message","recoverable"}`. 인증은 다른 API 와 같은 Bearer 토큰.

### `GET /v1/portfolio`

수집 캐시 + workspace 를 합쳐 바로 돌려준다 (외부 호출 없음).

```jsonc
{
  "ok": true,
  "collected_at": "2026-10-28T09:00:00Z",   // 마지막 수집, 없으면 null
  "refreshing": false,                      // 지금 수집 중
  "connections": { "play": true, "admob": true, "admob_client": true },
  "totals": {
    "products": 16, "live": 12,
    "revenue_7d": 0.42, "revenue_prev_7d": 0.31,      // USD, AdMob 없으면 null
    "sales_7d": [{ "currency": "KRW", "d7": 13000, "prev7": 9000 }],  // 판매(Play 판매 보고서·직접 적은 판매) 통화별, 없으면 []
    "unreleased": 4,          // 사용자에게 닿는 미배포 변경이 있는 제품 수
    "in_progress": 7,         // BUILD·REVIEW·SHIP_READY 할 일 수
    "needs_you": 3            // REVIEW·SHIP_READY 할 일 + 충돌 + 대기 중 위임
  },
  "products": [{
    "id": "sample-app", "name": "샘플 앱", "archived": false,
    "status": "PRODUCTION",                 // production_status, 없으면 status 대문자
    "monetization": "무료+광고",
    "app_type": "ANDROID", "app_type_source": "set" | "detected",
    "package": "com.x.y" | null, "bundle_id": null, "admob_app_id": "ca-app-pub-…~…" | null, "web_url": null,
    "test_ads": false,                       // AdIds.kt 의 REAL_* 가 모두 비었거나 Google 테스트 퍼블리셔 ID
    "missing_assets": ["개인정보처리방침"],     // Android 구성에서 찾지 못한 출시 준비물 (개인정보처리방침·스토어 문구·피처 그래픽)
    "repo_path": "/abs/path" | null, "repo_exists": true,
    "local": {                               // 저장소 실측, 저장소 없으면 null
      "version_name": "1.4.0", "version_code": 105,
      "branch": "main", "dirty": 2,         // 커밋 안 한 파일 수
      "last_commit": { "hash": "a1b2c3d", "date": "2026-10-27", "title": "…" } | null
    } | null,
    "store": {                               // 연결 안 됐거나 해당 없으면 null
      "source": "play" | "appstore",
      "tracks": { "production": 104, "internal": 105 },   // play
      "version": "1.4.0",                                  // appstore (play 는 null)
      "rating": 4.5, "ratings": 120,                       // appstore, play 는 null
      "checked_at": "…", "error": null | "권한 없음 (403)"
    } | null,
    "unreleased": {                          // 저장소 없으면 null
      "builds_ahead": 1 | null,              // 로컬 versionCode − production versionCode (알 수 있을 때만)
      "basis": "version_code" | "release" | "tag" | "none",  // 무엇 이후의 커밋인가
                                             // version_code 는 `gitCommitCount() + N` 이고 production ≥ N 일 때만 (그 전 빌드는 커밋과 못 맞춘다)
      "since": "104" | "2026-10-01" | "v1.3.0" | null,
      "commits": [{ "hash": "…", "date": "2026-10-27", "title": "…" }],  // 최근 것 먼저, 최대 recent_commits
      "count": 12,                           // 전체 개수 (commits 는 잘릴 수 있다)
      "user_facing": 3 | null,               // 그중 앱에 들어가는 파일을 고친 커밋 수 (문서·테스트·빌드 설정 제외, 10개 이하면 주석만 바뀐 것도 제외). null = 모름
      "ready_changes": [{ "id": "…", "name": "…", "status": "SHIP_READY" }]  // 출시 대기 할 일
    } | null,
    "sales": { "currency": "KRW", "d7": 13000, "prev7": 9000, "d30": 41000, "orders30": 12, "daily": [/* 30일 */] },  // 판매 기록이 있으면 (가장 큰 통화, 대표·구성 패키지 모두)
    "orders": { "d7": 2, "prev7": 1, "d30": 6, "amounts30": { "KRW": 20000, "EUR": 2.00 } },  // 판매 기록이 있으면: 통화와 상관없는 주문 수, 30일 통화별 금액
    "acquisition": {                         // 스토어 유입 기록이 있으면 (기록된 마지막 날 until 부터 28일)
      "until": "2026-10-24", "visitors28": 200, "visitors_prev28": 100, "acquisitions28": 50, "acquisitions_prev28": 20,
      "conversion": 0.25, "conversion_prev": 0.2, "installs28": 60, "uninstalls28": 10, "active_devices": 80,
      "top_sources": [{ "source": "Google Play search", "term": "…", "visitors": 10, "acquisitions": 3 }],
      "visitors_source_hidden": 30         // 방문이 적어 Google 이 경로를 가린 방문자 수 (최근 두 달)
    },
    "revenue": {                             // admob_app_id 가 있고 기록이 있으면
      "d7": 0.12, "prev7": 0.08, "d30": 0.40, "impressions7": 140, "impressions14": 260,
      "daily": [0.01, 0.0, …]                // 최근 30일, 오래된 것부터
    } | null,
    "vitals": {                              // Play Reporting
      "crash_rate": 0.012, "anr_rate": 0.003, "users": 230,   // 28일 사용자 가중 비율(0~1, 최신 날짜 값), users = 28일 일평균 사용자
      "issues": [{ "type": "CRASH" | "ANR", "cause": "java.lang.NullPointerException", "location": "MainActivity.kt", "reports": 12, "users": 5 }],
      "checked_at": "…", "error": null,
      "note": null | "집계 없음 — 사용자가 적으면 Play 가 바이탈을 내주지 않습니다"
    } | null,
    "reviews": {
      "recent": [{ "stars": 2, "text": "…", "date": "2026-10-25", "lang": "ko" }],   // 최근 것 먼저, 최대 10 (Play API 는 최근 1주 글 리뷰만 준다)
      "avg_recent": 3.8, "checked_at": "…", "error": null
    } | null,
    "components": [{                         // 제품을 이루는 앱들. 첫 번째가 대표 (위 local·store·unreleased 는 대표 값)
      "name": "AndroidApp", "rel": "AndroidApp", "path": "/abs/…", "app_type": "ANDROID",
      "package": "…", "bundle_id": null, "admob_app_id": null, "test_ads": false,
      "local": {…}, "store": {…}, "unreleased": {…}, "vitals": {…}, "reviews": {…}
    }],
    "github_repo": "owner/repo" | null,
    "github": { "repo": "owner/repo", "url": "…", "private": true, "stars": 0, "open_issues": 2, "open_prs": 1,
                "release": { "tag": "v1.2.0", "name": "…", "date": "2026-10-01", "url": "…" } | null,
                "ci": { "name": "CI", "status": "completed", "conclusion": "success" | "failure" | null, "url": "…", "date": "…" } | null,
                "checked_at": "…", "error": null | "비공개 저장소 — 설정에서 GitHub 를 연결하세요" } | null,
    "linear": { "project": "SampleApp", "project_id": "…", "open": 5, "in_progress": 2, "checked_at": "…", "error": null } | null,
    "work": { "idea": 3, "plan": 1, "build": 2, "review": 1, "ship_ready": 0, "paused": 0,
              "doing": ["진행 중 할 일 이름", …] },     // BUILD·REVIEW·SHIP_READY 이름, 최대 5
    "milestone": { "id": "…", "name": "…", "target_date": "2026-11-01" | null, "progress": 40, "overdue": false } | null
  }]
}
```

### `POST /v1/portfolio/refresh`

지금 수집한다 (스토어·리뷰·바이탈·AdMob 최근 30일). 끝날 때까지 기다렸다가 `GET /v1/portfolio` 와 같은 응답. 이미 수집 중이면 그 결과를 같이 기다린다. 개별 실패는 해당 제품의 `error` 로 남기고(지난 값은 둔다) 전체는 `ok:true`. 수집이 끝나면 뒤에서 조언을 갱신한다 (아래 자동 조언).

자동: 데몬은 `refresh_hours` 마다 수집하고, 규칙 신호가 바뀌었거나 마지막 AI 조언이 `advice_hours` 보다 오래됐으면 AI 조언(포트폴리오 전체)을 새로 받는다. 모델이 없거나 실패하면 규칙 조언.

### `GET /v1/portfolio/revenue?days=30&product=<id>`

```jsonc
{ "ok": true, "days": 30, "until": "2026-10-28", "currency": "USD", "updated_at": "…",
  "total": { "earnings": 1.2, "impressions": 900 },
  "daily": [{ "date": "2026-09-29", "earnings": 0.01, "impressions": 4, "recorded": true }],
  "apps": [{ "app_id": "ca-app-pub-…~…", "product": "sample-app" | null, "label": "샘플 앱",
             "earnings": 0.4, "impressions": 300, "daily": [0.01, …] }] }
```
`days` 1~365. `product` 를 주면 그 제품 앱만.

### 판매 수익

Google Play 판매 보고서(Cloud Storage 버킷의 `sales/salesreport_YYYYMM.zip`, 이번 달과 지난 두 달)를 수집 때 받아 `revenue/sales-daily.json` 에 날짜·패키지·통화별로 쌓는다. 버킷은 settings `play_sales_bucket` (Play Console › 보고서 다운로드 › 재무 › Cloud Storage URI 복사, `gs://pubsite_prod_rev_…` 그대로 넣어도 된다). 서비스 계정에 재무 데이터 보기 권한이 있어야 한다. Play 밖에서 판 것은 직접 적는다(`revenue/manual-sales.json`). 금액은 통화별로만 더한다.

- `GET /v1/portfolio/sales?days=30&product=<id>` →
  ```jsonc
  { "ok": true, "days": 30, "until": "2026-10-28", "dates": ["2026-09-29", …], "updated_at": "…" | null,
    "connected": true,                      // 버킷 설정됨
    "errors": ["판매 보고서: …"],            // 마지막 수집에서 판매 보고서를 못 읽은 이유
    "currencies": [{ "currency": "KRW", "total": 39000, "orders": 3, "prev_total": 13000, "daily": [0, …] }],
    "products": [{ "product": "sample-app", "label": "SampleApp", "known": true, "currency": "KRW", "total": 39000, "orders": 3, "daily": [0, …] }],
    "entries": [{ "id": "s-…", "date": "2026-10-25", "product": "sample-app", "label": "SampleApp", "amount": 13000, "currency": "KRW", "source": "홈페이지", "note": "" }] }
  ```
  `daily` 는 `dates` 와 같은 순서(오래된 것부터). 환불은 음수로 빠지고 취소된 주문은 넣지 않는다.
- `POST /v1/portfolio/sales` body `{date: "YYYY-MM-DD", product: "<제품 id>", amount, currency: "KRW", source?, note?}` → `{ok, entry}` (직접 적은 판매)
- `DELETE /v1/portfolio/sales/{id}` → `{ok}` (직접 적은 것만)

### 스토어 유입

판매와 같은 버킷에서 앱마다 `stats/store_performance/store_performance_<패키지>_YYYYMM_traffic_source.csv`(방문·설치·유입 경로·검색어)와 `stats/installs/installs_<패키지>_YYYYMM_country.csv`(설치·삭제·활성 기기)를 수집 때 읽는다. 이번 달과 지난달은 매번, 그 전달은 기록이 없을 때만. 서비스 계정에 앱 정보 보기 권한이 있어야 하고, 없으면 수집 오류로 남는다. 보고서는 며칠 늦게 올라온다.

### `GET /v1/portfolio/advice`

```jsonc
{ "ok": true, "report": {
    "at": "…", "source": "rule" | "<provider>/<model>",
    "signals": [{ "key": "pending:sample-app:105", "product": "sample-app" | null,
                  "severity": "high" | "medium" | "low", "title": "…", "detail": "…" }],
    "advice": [{ "id": "a1b2c3d4e5f6", "product": "sample-app" | null,
                 "kind": "revenue" | "marketing" | "store" | "pricing" | "feature" | "error" | "release" | "work",
                 "impact": "high" | "medium" | "low",
                 "title": "…", "why": "…", "action": "…" }],
    "errors": [] } | null }
```
숨긴 조언은 빠진다.

규칙 신호 (비용 0): 라이브인데 테스트 광고 ID · 라이브 Android 앱의 출시 준비물 누락(`assets`, 앱 폴더와 이름이 같은 위 폴더에서 `privacy` 가 든 html·md, `store-listing*` 또는 등록정보 기록·기본값, `feature-graphic*.png` 를 찾는다. `app`·빌드 폴더는 보지 않는다) · 사용자에게 닿는 새 빌드가 프로덕션에 안 나감(`user_facing` 이 0 이면 내지 않는다) · 7일 수익 반토막 · 지난주 3건 이상 팔리다 이번 주 0건(`orders-drop`) · 28일 스토어 방문 20명 미만(`no-traffic`, 이때 노출 0 신호는 내지 않는다) · 방문 50명 이상인데 설치 15% 미만(`low-conv`) · 14일 노출 0 · 크래시율 1% 이상 / ANR 0.47% 이상 · 별점 3 이하 리뷰 · 14일 넘게 멈춘 진행 중 할 일 · 기한 지난 마일스톤 · 출시 대기 할 일 방치(7일+) · xita cli 가 시작(`xita_work_start`)하고 4~14일 그대로인 진행 중 할 일(`agent-stall`) · 가져온 이슈가 닫혔는데 아직 IDEA·PLAN·BUILD·PAUSED 인 할 일(`issue-closed`, GitHub 는 `GET /repos/{o}/{r}/issues/{n}`, Linear 는 토큰이 있을 때 `issue(id)`).

### `POST /v1/portfolio/analyze`

```jsonc
// body (모두 선택)
{ "product": "sample-app", "provider": "zai", "model": "glm-5.3" }
```
AI 로 분석해 조언을 새로 만든다. `product` 를 주면 그 제품만 깊게(수익·기능·오류·출시 제안), 없으면 포트폴리오 전체 우선순위. provider/model 이 없으면 settings `[portfolio] advice_*`, 그것도 없으면 기본 선택. 모델에 보내는 것: 제품 이름·한 줄 설명·확정된 결정 제목·종류·상태·버전·수익 수치·주문 수와 금액·스토어 유입·바이탈·오류 이슈·최근 리뷰 문장·진행 중 작업·규칙 신호 (키·경로·코드는 보내지 않는다). AI 가 실패하면 규칙 신호로 만든 조언을 돌려주고 `source: "rule"`, `errors` 에 사유. 응답은 `GET /v1/portfolio/advice` 와 같다. 제품 분석 결과는 `report.advice` 에서 그 제품 조언을 바꿔 끼운다.

### `POST /v1/portfolio/advice/{id}/dismiss`

숨긴다. 응답은 `GET /v1/portfolio/advice` 와 같다. "할 일로 만들기"는 화면이 `/v1/ws/op` 로 할 일을 만든 뒤 이 API 로 숨긴다.

### `GET /v1/portfolio/settings` · `PUT /v1/portfolio/settings`

```jsonc
{ "ok": true, "settings": { "play_key": "…", "admob_client": "…", "admob_token": "…", "play_sales_bucket": "…",
                            "advice_provider": "", "advice_model": "" },
  "present": { "play_key": true, "admob_client": true, "admob_token": true, "play_sales_bucket": true } }   // 파일이 있나
```
PUT body 는 `settings` 객체 또는 `{settings: {...}}` (보낸 키만 바꾼다, 모르는 키는 거절). 경로는 `~` 허용, 파일 내용은 읽어 돌려주지 않는다. `advice_provider` 는 있는 provider, `advice_model` 은 그 provider 의 모델이어야 한다. 응답은 GET 과 같다.

### 섹션별 모델 (`/v1/portfolio/models`)

- `GET` → `{base: "provider/model"|null, auto_research, efforts, sections: [{id, label, hint, value, effort, default_effort, recommended, why, toggle, enabled, follow}], aside: {installed, enabled, model, effort, efforts, models, recommended}}`
- `recommended` 는 섹션마다 정한 선호 계열 순서(예: 코드 리뷰 `claude-opus` → `claude-sonnet` → `claude-fable` …)에서 연결된 provider 에 있는 첫 계열의 가장 높은 버전 (`provider/model`, 없으면 null). 새 버전이 목록에 들어오면 추천도 따라 바뀐다. `-preview`·`-flash` 처럼 이름이 다르면 다른 계열이다. `why` 는 그 이유. 보여 주기만 하고 저절로 정하지 않는다.
- `aside.models` 는 Aside 가 주는 모델(`aside/<id>`) 목록, `aside.recommended` 는 웹 조사 추천(`aside/claude-sonnet-5-6`). aside CLI 에 목록 명령이 없어 데몬이 목록을 든다.
- `PUT {section, value}` → 그 섹션 모델 (`value` 는 있는 `provider/model`, 빈 값은 분석 모델 따름). `PUT {aside: {enabled?, model?, effort?}}` → Aside 설정. 응답은 GET 과 같다.
- `PUT {section, effort}` → 그 섹션의 생각 깊이 (`low`·`medium`·`high`·`xhigh`·`max`, settings.toml `[portfolio.efforts]`). 빈 값은 섹션 기본값(`default_effort`: `judge` 는 low, 나머지 medium)이고 채팅에서 마지막에 쓴 값을 따르지 않는다. 조언(분석 모델)도 medium 이다. 섹션 모델·분석 모델·대체 모델에 모두 적용하고, 모델이 지원하지 않으면 한 단계씩 낮춘다.
- `PUT {section, enabled}` → 섹션 켜기·끄기 (settings.toml `[portfolio] sections_off`, `toggle: false` 인 기획 위저드는 안 됨). `PUT {auto_research}` → 자동 조사 전체 (`auto_research = false` 면 섹션 전부와 크래시·조언 제안을 쉬고 출시·버전 맞추기만).
- 섹션 모델 → 분석 모델 → 모델 대체 순서로 묻는다 (같은 모델은 한 번). 기획 위저드는 `planning` 섹션.
- `review`(검수)는 자동 조사와 상관없이 도는 섹션이다. `follow` 는 모델을 안 골랐을 때 화면에 보일 말이고(다른 섹션은 null), 이 값이 있으면 `auto_research` 가 꺼져도 켜진 것으로 본다. 안 고르면 분석 모델이 아니라 만든 모델과 계열이 다른 연결된 모델을 쓰고, 없으면 같은 모델의 새 세션을 쓴다. 고른 모델이 있으면 그것만 쓴다.

### AdMob 연결 (OAuth 동의)

- `GET /v1/portfolio/admob/auth` → `{ok, url}` 동의 화면 주소 (redirect = `http://127.0.0.1:<port>/v1/portfolio/admob/callback`, 한 번 쓰는 `state`).
- `GET /v1/portfolio/admob/callback?code=&state=` → 토큰을 `admob_token` 경로에 0600 으로 쓰고 "연결됐습니다" HTML. 이 경로만 Bearer 없이 받고 `state` 로 확인한다.

### 외부 서비스 (GitHub · Linear)

토큰은 auth.toml(0600)에 `XITA_GITHUB_TOKEN`·`XITA_LINEAR_TOKEN`. 환경변수가 먼저고, GitHub 는 그다음으로 이 맥의 `gh auth token`. 저장·삭제는 같은 맥에서 온 요청만.

- `GET /v1/integrations` → `{ok, github: {configured, source: "env"|"file"|"keychain"|"gh", account, error?}, linear: {…}}` (계정 확인을 실제로 한다)
- `PUT /v1/integrations/{github|linear}` body `{token}` → 토큰을 확인한 뒤 저장 `{ok, account}` (틀리면 저장하지 않고 `ok:false`)
- `DELETE /v1/integrations/{github|linear}` → auth.toml 과 키체인(xita 항목)의 토큰을 지운다 `{ok, still}`. `still` = 그래도 연결되는 출처(`env`·`gh`, xita 가 지우지 않는다) 또는 null
- `GET /v1/integrations/{github|linear}/issues?product=<id>` → `{ok, service, target: "owner/repo" | "<Linear 프로젝트>", issues: [{key: "#12" | "ENG-3", title, url, labels: [], created_at, state, body, imported, change}]}`
  `change` 는 이미 가져온 이슈의 할 일 id (가져오지 않았으면 없다). 화면은 이걸로 그 이슈의 작업을 바로 시작할 수 있다.
  가져오기: 화면이 `/v1/ws/op` 로 할 일(IDEA)을 만들며 `source_url` = 이슈 url, `intent` = 이슈 본문 앞부분.
- `GET /v1/integrations/github/status?product=<id>` → 제품 저장소의 PR·Actions 실행 (요청 때 바로 읽는다):
  ```jsonc
  { "ok": true, "service": "github", "target": "owner/repo",
    "prs": [{ "key": "#12", "title": "…", "url": "…", "author": "…", "branch": "feat/x", "draft": false,
              "updated_at": "2026-11-20", "checks": { "state": "success"|"failure"|"pending"|"error", "count": 3 } | null }],
    "runs": [{ "key": "9876", "name": "CI", "status": "completed", "conclusion": "success" | null, "branch": "main",
               "sha": "a1b2c3d", "url": "…", "date": "2026-11-20", "actor": "…" }] }
  ```
  열린 PR 은 최근 수정 순 최대 20개. 각 head 커밋의 CI 상태는 Actions(check-runs) 를 먼저 보고 없으면 옛 commit status 로 정한다(`state`: success·failure·pending, `count`: 검사 개수. 못 읽으면 `checks: null`). Actions 실행은 최근 15개.

### Provider (모델 연결) 관리

xita cli `xita connect` · `/models` 와 같은 코드(`xita_harness::connect`)를 쓴다. 같은 맥에서 온 요청만 받는다(키가 오가므로).

- `GET /v1/providers` →
  ```jsonc
  { "ok": true,
    "default": { "provider": "zai", "model": "glm-5.3" },
    "providers": [{ "id": "zai", "api": "openai-chat", "preset": "zai" | null, "base_url": "…",
                    "models": ["glm-5.3", …], "key": "set" | "missing" | "none",
                    "editable": true }],          // providers.toml 에서 온 것만 지울 수 있다
    "presets": [{ "id": "zai", "label": "Z.ai", "key": "required" | "optional" | "none", "base_url": "…", "api": "…", "hint": "키 받는 곳 안내" }] }
  ```
- `POST /v1/providers` body = `xita_harness::connect::Draft` (`{preset, id, api, base_url, key?}`, 키 포함) → `{ok, provider, model, lines}`. 키는 auth.toml 에만. 기본 모델이 아직 없으면 이것을 기본으로 둔다.
- `DELETE /v1/providers/{id}` → `{ok, lines}` (`editable` 인 것만).
- `POST /v1/providers/{id}/models` → 모델 목록을 다시 받아 `{ok, models}`.
- `PUT /v1/providers/default` body `{provider, model}` → 새 세션 기본 모델 (settings provider/model). 응답은 `GET /v1/providers` 와 같다.
- `PUT /v1/providers/fallback` body `{chain: ["provider/model", …] | null}` → 모델 대체 순서 (settings `fallback`, `/fallback` 과 같은 값). `null` 은 config.toml `[fallback] chain` 으로 되돌리고 빈 목록은 끈다. 정의되지 않은 provider·형식 오류는 거절, 겹치면 하나만. `GET /v1/providers` 응답의 `fallback: {chain, custom}` 이 지금 값이다. 키를 다루지 않으므로 토큰 인증만으로 어느 기기에서든 가능.

### 자가 관리 (`/v1/portfolio/autopilot`)

수집(`refresh_hours`·"지금 수집") 뒤 데몬이 한 바퀴 돈다 (`[portfolio] autopilot = true`, 끄려면 false).
1. 출시 동기화: Play production versionCode ≥ 출시의 대상 빌드(`version_code` 필드 → notes 의 "versionCode N" → 이름이 로컬 버전이고 스토어가 로컬을 따라잡음)면 RELEASED(`complete_release`), 출시의 `change_ids` 할 일은 SHIPPED. 스토어 = 로컬 빌드면 제품 `version` 을 로컬 버전 이름으로.
2. 할 일 정리: 제품마다 열린 할 일(최대 25)과 최근 90일 커밋·스토어/로컬 빌드를 분석 모델에 보내 끝남·불필요·유지를 받는다. 확신 `autopilot_confidence`(기본 0.8) 이상만: 끝남 → 스토어에 나갔으면 SHIPPED, 아니면 SHIP_READY / 불필요(+0.05) → CANCELLED. 할 일 목록이 같으면 24시간에 한 번. 한 바퀴 최대 20건.
3. 리뷰: 별점 3 이하 새 리뷰를 묶어 할 일(IDEA, `source: autopilot:review`) 최대 3개/제품.
4. 조언: 효과 큼(high)인 조언(진행 관리 `work` 제외)을 할 일(IDEA, `source: autopilot:advice`, `source_key` 로 한 번만, 숨긴 조언 제외).
5. 품질: Play 바이탈 이슈(보고 많은 순 2개/제품)를 "크래시 수정" 할 일로. 저장소에 새 커밋이 있으면(하루 한 번) 지난번 리뷰한 커밋부터(처음은 14일) 변경분(최대 24,000자, 잠금 파일·이미지·빌드 산출물 제외)을 AI 코드 리뷰 → 높음·중간 결함을 "결함:" 할 일로(`source: autopilot:quality`, 파일:줄 포함).
6. 경쟁 제품(제품마다 주 1회, 한 바퀴에 오래 안 본 3개까지): 제품 문서(xita 제품 문서·workspace 문서(`product` 가 이 제품인 artifact, 등록정보 제외)·저장소 README·docs·이름이 같은 위 폴더의 README·docs·Play 설명)로 먼저 제품 성격(분류·하는 일·사용자·차별점·찾는 플랫폼·플랫폼별 기능 검색어)을 정리한다(문서가 바뀔 때만 다시, `monitor/state.json` 의 `profiles`). 그 검색어로 Google Play(4)·App Store(4)·Mac App Store(3)를 찾고, Aside 가 켜져 있으면 웹·데스크톱까지 실제 페이지를 열어 가격·평점·불만·강점을 모은다(한 바퀴의 제품들을 동시에, 하나당 최대 15분). 같은 제품은 Play 패키지·App Store id·주소로 하나로 합치고 번호(`c1`…)를 붙인다. 분석 모델이 같은 일을 하지 않는 후보를 번호로 버리고(`relevant`) 비교 → 할 일 최대 2개/제품(`source: autopilot:competitor`), 플랫폼별 표·불만·시장 메모는 인사이트(SECONDARY, `<id>-i-competitors-<날짜>`).
6-1. 이슈 정리(섹션 `issues`): 제품마다 GitHub 저장소(토큰 없으면 공개 저장소만)와 Linear 프로젝트의 열린 이슈를 읽어, 목록이 바뀌었고 마지막 정리 뒤 하루가 지났으면 중복 묶음·오래된 이슈·우선순위를 인사이트(`<id>-i-issues-<날짜>`)로, 아직 할 일이 아닌 중요한 이슈를 할 일(최대 3개/제품, `source: autopilot:issues`, `source_url` 에 이슈 주소)로 제안한다. 이슈 쪽에는 아무것도 쓰지 않는다. 상태는 `monitor/state.json` 의 `issues_seen`.
7. 새 제품(주 1회): GitHub 주간 트렌딩·Hacker News Show HN(최근 7일, 40점 이상)·App Store 한국 유료·무료 상위 25·Aside 웹 신호(Product Hunt·스토어 급상승·커뮤니티 요청)·경쟁 조사 기록과 포트폴리오를 보고 아이디어 최대 3개를 메모함(`kind: product-idea`)에 담는다. 메모의 "기획 시작"이 `POST /v1/plans {idea}` 로 기획 위저드를 연다.
8. 성장 담당(섹션 `growth`, 2026-12-22): 운영 중(`PRODUCTION`) 제품마다 주 1회, 한 바퀴에 3개까지(팔리거나 방문이 많은 것부터). 유입·전환·주문·광고 수익·라이브 스토어 문구·최근 경쟁 조사·확정된 결정·지난 제안의 성적표를 보고 병목 하나(유입·설치 전환·수익화·재사용)를 진단해 인사이트(DERIVED, `<id>-i-growth-<날짜>`)로 남기고, 바로 쓸 초안이 있는 제안을 최대 3개 할 일(`source: autopilot:growth`)로 만든다. 초안이 없는 제안은 버린다. 시각은 `monitor/state.json` 의 `grown`.

성장 담당·경쟁 제품의 할 일에는 `proposal_kind`·`proposal_impact`·`expected`(기대 효과)·`metric`(볼 지표)이 붙고, 보고함 카드와 성적표가 이 값을 쓴다.

구조: 1(출시 동기화)을 먼저 한 뒤 2~8 은 조사원으로 동시에 돈다. 조사원은 쓰지 않고 결과(할 일 제안·이동·인사이트·아이디어·자기 상태 칸)만 돌려준다. 정리 담당이 제안을 모아 이미 있는 할 일·서로와 겹치는 것을 AI(섹션 `triage`)로 합치거나(살린 할 일 의도에 "함께 나온 제안"으로 남김) 빼고, 출처별 상한을 지킨 뒤 분석 잠금을 짧게 잡고 한 번에 쓴다. 합쳐지거나 빠진 제안 열쇠는 `monitor/state.json` 의 `triaged` 에 남아 다시 제안되지 않는다. 정리 AI 가 실패하면 제안을 그대로 쓴다. AI 분석은 웹 조사를 기다리지 않는다. 출처별 새 할 일 상한(한 바퀴): 리뷰 4 · 크래시 4 · 결함 6 · 이슈 6 · 경쟁 제품 8 · 조언 4 · 성장 6. 꺼 둔 섹션(`sections_off`)은 빈 결과를 낸다(정리 담당을 끄면 AI 합치기 없이 같은 열쇠·상한만). 분석은 섹션별 모델(`judge`·`reviews`·`code_review`·`issues`·`research`·`growth`·`discover`·`triage`) → 분석 모델 → 모델 대체 순서.

모든 쓰기는 journal 에 남는다. 증거 기반 출시·SHIPPED 는 정책표 승인을 거치지 않는다 (사실을 근거로).
- `GET /v1/portfolio/autopilot` → `{enabled, running, last, result, recent: [{at, kind: release|move|version|new|judge|review|research|idea|triage|undo, product, target, name, from, to, reason, by, op_id}]}` (`monitor/autopilot.jsonl`)
- 마친 일 규칙 정리(2026-12-09): 작업 결과(review 문서 `{할 일 id}-r{n}`, 필드 `change`)가 있는 REVIEW·SHIP_READY 할 일은 origin 과 상관없이 모델 판정 없이 SHIPPED 로 닫는다(`by: rule`, 근거에 가장 최근 review id, 한 번에 20개까지). 한 바퀴는 출시 동기화와 함께 매 바퀴(하루 제한 무관), 자동정리는 AI 판정 앞에 돈다. 수집 주기와 따로 `close_hours`(기본 1시간)마다도 이 정리만 돈다(`autopilot = false` 면 쉼, 상한 없이 남은 게 없을 때까지). AI 판정(2번)은 IDEA·PLAN·BUILD 만 본다. 둘 다 이동 뒤 보고함에서 연결 할 일이 끝난 처리 보고를 확인 처리한다. 닫히기 전에도 이런 할 일은 `totals.in_progress·needs_you` 와 앱·웹 할 일 목록에서 에이전트 기록처럼 기본 숨긴다.
- `POST /v1/portfolio/autopilot` → 지금 한 바퀴를 뒤에서 시작 (수집 없이 마지막 값으로, 몇 분). 응답·`GET` 의 `running`, 끝나면 `result: {synced, closed, judged, desk_done, new_tasks, crashes, defects, from_competitors, from_growth, from_advice, from_reviews, product_ideas, errors}`
- `POST /v1/portfolio/autopilot/undo` `{op_id}` → 그 쓰기를 되돌린다
- 보고함(`GET /v1/desk`)이 이 기록을 나누는 법(2026-12-22): 자동 조사가 만든 제안(`kind: new` 이면서 `by: autopilot:*`, `kind: idea`)은 `decide` 의 제안 카드로 온다(할 일이 아이디어 단계인 동안, 최근 14일). 바뀐 것 없는 판정과 결함 없는 코드 리뷰는 빼고, 나머지는 `log` 의 `type: record` 로 온다. `log` 는 확인을 요구하지 않고 어떤 숫자에도 세지 않으며 14일 뒤 저절로 빠진다. 새 제안은 앱별로 모두 묶어 매출에 가까운 종류·영향이 큰 앱부터 5개 앱까지 `decide` 에, 나머지 앱은 `backlog` 에 준다(한 앱의 제안은 갈라지지 않는다). `counts.decide` 는 앱(제품 없는 제안은 한 장) 수다. `apps: [{product, headline, summary, at, by, shown, items: [{id, note, also}], dropped: [{id, title, reason}]}]` 는 정리 담당(섹션 `triage`)이 앱마다 취합한 최종 보고다. 자가 관리 한 바퀴·AI 분석·할 일 정리가 끝날 때 아직 정하지 않은 제안 전부(조언 포함)를 모아 만들고 `monitor/briefs.json` 에 둔다. 제안 구성이 그대로인 앱은 다시 묻지 않는다. 보고가 없거나 실패하면 `headline` 없이 묶기만 하고, 보고 뒤에 온 제안은 뒤에 붙는다. 진행 관리(`work`, high 제외)·영향 낮은 배포 안내·제목이 '점검·확인·모니터링'으로 끝나는 제안은 올리지 않는다. `reports` 에는 실패했거나 보고의 '남은 일'에 소유자가 정할 것이 있는 처리만 남고, 나머지는 스스로 `done` 이 된다. 카드에는 `expected`·`metric` 이 붙는다. 제품 없는 새 제품 제안에는 메모 본문 전체가 `detail`(markdown, 없으면 칸이 없다)로 붙는다(2026-12-28, 저장하지 않고 줄 때마다 메모에서 읽는다). `outcomes: [{change, product, title, kind, metric, shipped, days, measure: visitors|acquisitions|orders|ad_usd, verdict: better|worse|same|unclear|measuring, before?, after?}]` 는 나간 제안의 앞뒤 같은 기간(7~28일) 수치, `paused` 는 자동 조사가 꺼져 있는지다.
- 승인과 실행: `POST /v1/desk/advice/{id}` `{action: "process", ship: true}` 는 커밋·푸시·스토어 문구 업로드(이미지 제외)·프로덕션 배포(심사 제출)까지 승인한다. 처리 세션은 바깥 작업이 막힌 채로 돌고, 보고 끝의 `ship` 블록(`push`·`listing`·`deploy`·`notes_ko`·`notes_en`)에 적은 것만 턴이 성공했을 때 데몬이 올린다. 순서는 버전 번호 커밋(숫자로 적힌 versionCode 만) → 푸시 → 스토어 문구 → 배포이고, 앞이 실패하면 뒤는 하지 않는다. `deploy` 는 푸시를 포함한다. 푸시는 제품 저장소마다 지금 브랜치를 올리고(전에 밀린 커밋 포함) 강제로 밀지 않는다. 원격이 없는 저장소는 건너뛴다. 커밋하지 않은 변경이 있거나 앱 이름에 가격·홍보 문구가 있으면 올리지 않고 실패로 보고한다. 스토어 문구나 앱이 나가면 할 일에 `live_at` 을 적는다(푸시만 했으면 적지 않는다). `ship` 이 없으면 이 컴퓨터의 커밋까지만. xita 웹이 꺼져 있으면 `ship` 은 같은 맥에서만 받는다. 가격 변경·유료 광고·외부 게시는 하지 않고 초안을 남은 일에 적는다
- 같은 제품은 한 번에(2026-12-23): `POST /v1/desk/approve` `{ids, later?, drop?, ship?}` 는 고른 제안을 모두 줄에 넣고 보고함을 돌려준다(`ship` 이 없으면 `true`, `false` 면 작업만). `later` 의 제안('모두 나중에')은 지우지 않고 30일 뒤 다시 올린다. `drop` 의 제안(앱 보고에서 체크를 뺀 것, 2026-12-24)은 삭제(`reason: unneeded`)하고 카드의 삭제처럼 만들어 둔 아이디어 할 일을 취소한다(하나라도 맡기거나 지울 수 없으면 아무것도 바꾸지 않는다: `DESK_UNKNOWN`·`DESK_BUSY`, 비면 `DESK_EMPTY`). 처리를 시작할 때 같은 제품에서 같은 범위로 맡긴(`queued`) 제안만 하나로 모은다. 이미 보고된 제안은 모으지 않고 자기 보고로 남는다(2026-12-24). 작업·검증·배포·보고는 한 번이다. 카드에는 `with: [{id, title, why, action, report}]`(함께 처리한 제안), `ship`, `pending` 이 붙고, 모인 제안은 따로 나오지 않으며 대표의 상태(확인·삭제·되살리기 등)를 따라간다. 처리 중에 같은 제품을 더 승인하면 먼저 끝난 것의 푸시·배포를 미뤘다가(`pending: true`) 줄의 마지막 처리가 성공할 때 합쳐 한 번만 내보낸다. 출시 노트는 같은 줄을 빼고 언어마다 500자까지 합친다. 마지막 처리가 실패하거나 멈추면 남겨 두고, 다음 처리나 '다시 처리'가 성공할 때 함께 나간다. '다시 처리'는 처음 맡긴 범위 그대로다
- 검수(2026-12-28): 처리 턴이 성공하고 제품 저장소의 코드가 바뀌었으면, 새 세션이 원래 요청과 변경분만 받아(만든 쪽 말은 주지 않는다) 검증 명령을 돌리고 확인한다. 재현 방법이 있는 문제만 불합격이고 나머지는 보고의 `## 검수` 에 참고로 남는다. 불합격이면 만든 세션에 돌려보내 고치고 다시 검수한다(2번까지). 그래도 남으면 `## 남은 일 (검수)` 로 남기고, `ship` 이어도 내보내지 않고 실패로 보고한다. 검수 모델이 답하지 못하면 `검수하지 못했습니다` 라고만 적고 처리는 전처럼 이어진다. 섹션 `review` 를 끄면 하지 않는다
- 저장소가 겹칠 때(2026-12-28): 같은 저장소에서 다른 작업(작업 터미널의 도는 턴)이 돌고 있으면 분리 폴더(`/v1/worktrees`)를 만들어 바로 처리하고, 보고에 `## 남은 일 (합치기)` 를 남긴다. 바뀐 것이 없으면 분리 폴더를 지운다. `ship` 인 처리와 논의 세션을 잇는 처리, 분리 폴더를 만들 수 없는 저장소는 차례를 기다린다(30분까지, 넘으면 실패 보고). 안 합친 분리 폴더가 있는 제안을 `ship` 으로 맡기면 시작하지 않고 먼저 합치라고 알린다
- `ship` 블록은 그 처리의 답 전체에서 가장 나중 것을 쓰고, 모두 `false` 면 취소다. 대화 화면은 블록을 한 줄 글로 보인다. Android 앱이 없는 제품은 `deploy` 여도 푸시까지만 하고 배포를 남은 일로 알린다
- 제안 카드의 '할 일로'는 이미 있는 할 일을 소유자 것으로 올리고, 삭제는 그 할 일을 취소, 다시 꺼내기는 되살린다
- `POST /v1/portfolio/tidy` body `{provider, model, effort, instruction, product}` (모두 선택, 빈 값 = xita 기본값·전체 제품) → **할 일 정리만** 뒤에서 시작한다. 수집·리뷰·조사 없이 마지막 값으로 판정하되 하루 제한(`JUDGE_HOURS`)을 건너뛰고, 고른 모델·effort 와 추가 지시(`owner_instruction`)를 판정에 싣는다. `product` 를 주면 그 제품만. 응답은 `GET /v1/portfolio/autopilot` 과 같은 모양이고 `running` 도 같이 쓴다(한 바퀴와 겹치지 않는다). 이동은 같은 journal 경로라 `autopilot/undo` 로 되돌릴 수 있고 `recent` 에 `judge`·`move` 로 쌓인다. 설정 `[autopilot] enabled` 와 무관하게 돈다(사람이 누른 것). AI 판정 전에 위 마친 일 규칙 정리를 먼저 하므로 모델이 없어도 그 부분은 된다(결과에 `closed`). xita 데스크탑·xita 웹의 '할 일'·'보고함' 자동정리 버튼은 입력 시트 없이 빈 본문으로 부른다(2026-12-09).

### 배포 (`/v1/deploy/*`)

소유자의 옛 배포 도구 `deploy.py` 와 `portfolio/docs/deploy-setup.md`·`portfolio/docs/new-app-playbook.md` 를 따른다. Android(Google Play)만.

- 트랙: 프로덕션이라고 명시하지 않으면 `internal` (에이전트 도구 기본값). 프로덕션은 `confirmed`(사람이 제품 id 를 다시 입력하거나 승인된 요청).
- Play 키: 앱 폴더 `play-account.json` → 설정 `play_key` → 위 폴더의 `secrets/play-account.json`.
- 서명: gradle 이 `keystore.properties`(storeFile·storePassword·keyAlias·keyPassword)로 한다. gradle 이 그 파일을 읽는데 앱 폴더·gradle 에 적힌 경로·위 폴더의 `secrets/` 어디에도 없으면 시작하지 않는다(서명 없는 AAB 방지, 리허설은 점검 안 함). 환경변수 서명(`…STORE_FILE`)은 통과.
- versionCode: 대부분 앱은 `gitCommitCount()+100` 이라 **커밋해야 올라간다**. 숫자로 적힌 앱만 `bump` 로 +1. 이미 올라간 번호면 그 번호를 트랙에 다시 걸고 "새 커밋 없음" 경고를 남긴다.
- `GET /v1/deploy/{product}` → `{android, package, version_code(로컬), gradlew, play_key, signing_problem, tracks(키가 있으면 트랙별 versionCode), last_job}`.
- `POST /v1/deploy/{product}` body `{track, notes?(ko-KR), notes_en?, notes_ja?, submit=false, notes_only=false, bump=true, dry_run=false, confirmed=false}` → `{job}`. 같은 맥에서만. 제품마다 한 번에 하나.
- 순서: 점검 → versionCode +1(숫자일 때만, 리허설은 안 함) → `./gradlew bundleRelease` (30분 상한) → edit → bundle 업로드 → 트랙 지정 + commit(`changesNotSentForReview`, 못 쓰면 일반 commit). 프로덕션은 초안, `submit` 이면 심사 제출(completed)이고 출시 이력이 없는 앱이라 거부되면(트랙 지정이든 commit 이든) 초안으로 다시. 끝나면 이벤트 `DEPLOYED`.
- `notes_only`: 빌드·업로드 없이 트랙의 첫 릴리스 노트만 바꾼다 (versionCode·상태 유지). 이벤트 `RELEASE_NOTES_UPDATED`.
- 하지 않는 것(소유자 도구에도 없음): 단계적 출시(userFraction), mapping·네이티브 심볼 업로드, 배포 뒤 git 태그. 스토어 등록정보는 아래 `/v1/store-listing/*`.
- `GET /v1/deploy/jobs/{id}` → `{status: running|done|failed, log(최대 800줄), result}`. 작업은 메모리에만 있다.
- 에이전트의 `xita_deploy` 는 승인 요청(`deploy`)을 남기고, 승인되면 데몬이 `confirmed` 로 시작해 결과를 요청에 남긴다.

### 스토어 등록정보 (`/v1/store-listing/*`)

옛 `upload-store-listing.py` 이식. Android(Google Play)만. 카테고리·태그는 Play API 에 없어 Play Console 에서 직접 한다.

- 문구 원본: 제품 레코드 artifact `<제품 id>-store-listing` (`kind: store-listing`, 쓰기는 journal 에 남아 `xita_undo` 로 되돌린다). 레코드가 없으면 비어 있고, 깨졌으면 오류. 형식은 `{"ko-KR": {title, short, full, keywords?}}`. `keywords` 는 기록용이라 올리지 않는다.
- 글자 수: 앱 이름 30 · 짧은 설명 80 · 자세한 설명 4000. 넘으면 저장·업로드를 거절한다.
- 이미지(앱 저장소 `docs/store/`): `app-icon-512.png`, `feature-graphic-<ko>.png` → `feature-graphic.png`, `<ko>/phone-screenshot-<한 자리>.png` → `phone-screenshot-<한 자리>.png`. 언어 폴더·파일이 없으면 기본 세트를 상속한다. 아이콘은 ko-KR(없으면 첫 언어)에만 올린다. 아이콘·언어별 피처 그래픽·언어별 스크린샷 2~8장이 맞지 않으면 edit 을 열기 전에 멈춘다(스토어 스크린샷을 지우지 않게). 문구만 올릴 때(`no_images`)는 보지 않는다.
- `GET /v1/store-listing/{product}` → `{source: "record"|null, listing, problems, limits, android, package, assets: {icon, langs: {<lang>: {feature, screenshots}}}, asset_problems, play_key, last_job}`. Android 앱이 아니면 `android: false, message`.
- `PUT /v1/store-listing/{product}` body `{listing}` → 저장 뒤 GET 과 같은 응답. 전체를 바꾼다. 스토어에는 올리지 않는다.
- `GET /v1/store-listing/{product}/live` → `{package, listing}` 스토어의 지금 문구. edit 을 열어 읽고 커밋 없이 버린다.
- `POST /v1/store-listing/{product}/upload` body `{dry_run=false, no_images=false, confirmed=false}` → `{job}`. 같은 맥에서만. 실제 업로드는 `confirmed` 가 있어야 시작한다. 작업은 배포와 같은 작업표(`GET /v1/deploy/jobs/{id}`, `track: "listing"`, 제품마다 한 번에 하나)를 쓴다.
- 순서: edit → 언어별 문구 PUT → 아이콘·피처 그래픽 DELETE 후 업로드 → 스크린샷 전량 DELETE 후 업로드 → commit. 실패하면 edit 을 버린다(commit 전에는 스토어에 영향 없음). edit 이 만료되면 처음부터 한 번 더. Play 가 자동 검토 제출을 거부하면 `changesNotSentForReview=true` 로 commit 하고 결과에 `sent_for_review: false`(Play Console 에서 검토로 보내야 한다). 끝나면 이벤트 `STORE_LISTING_UPDATED`.
- `dry_run`: 아무것도 올리지 않는다. 올릴 내용·점검 결과를 로그와 `result.problems` 로, Play 키가 있으면 라이브 차이를 `result.live: {checked, changed, langs: [{lang, state: same|changed|new|live_only, fields: [{field, ours, live}]}]}` 로 준다 (`ours`·`live` 는 처음 다른 줄). 스토어에만 있는 언어는 올려도 그대로 둔다.
- 에이전트: `xita_store_listing`(읽기) · `xita_store_listing_set`(한 언어의 칸만 고치기) · `xita_store_listing_upload`(승인 요청 `store.listing`, `dry_run` 은 정책표와 상관없이 바로). 결과는 `xita_records kind=approval`. xita 웹: 제품 › 등록정보. xita 데스크탑은 승인만 받는다.

### 마케팅 (`/v1/marketing/*`)

제품마다 홍보 채널을 골라 바로 가져다 쓸 글·이미지·영상을 만들고 모아 둔다. 게시는 하지 않는다 — 소유자가 복사해서 쓴다.

- 채널(고정): `blog` 블로그 · `instagram` 인스타그램 · `threads` 스레드 · `x` X · `community` 국내 커뮤니티 · `reddit` 레딧 · `shortform` 숏폼 · `launch` 런칭 플랫폼.
- 콘텐츠: artifact `<제품 id>-mk-<YYYYMMDD>-<uniq>` (`kind: marketing`, `channel`, `status: DRAFT|USED|ARCHIVED`, `name`, `angle`, `batch`, `used_at`). 본문은 `## ` 구역으로 나눈 마크다운이고 화면은 구역마다 복사 단추를 단다. 첨부(이미지·영상·자막: png·jpg·webp·gif·mp4·mov·webm·srt·vtt, 하나 100MB, 콘텐츠 하나에 16개)는 `<workspace>/assets/<콘텐츠 id>/`.
- 브리프: artifact `<제품 id>-marketing-brief` (`kind: marketing-brief`) 한 편 — 타깃·확인된 사실·말투·쓰지 않을 주장. 만들기마다 먼저 읽는다.
- 쓰기는 journal 에 남아 `xita_undo` 로 되돌린다. 첨부 파일은 되돌리지 않는다(삭제는 파일도 지운다).
- `GET /v1/marketing/{product}` → `{product, name, has_repo, channels: [{id, label, hint}], model: {section: "marketing", value, effort, efforts}, statuses, brief: {body, updated_at}|null, items: [{id, channel, channel_label, status, title, angle, batch, created_at, updated_at, used_at, body, sections: [{title, text}], files: [{name, bytes, mime, url}]}], runs: [{id, channels, count, note, session, model, effort, state: running|done|failed|stopped, started_at, finished_at, report}]}`. 콘텐츠는 새것부터. `model.value`·`model.effort` 는 설정 › 섹션별 모델의 '마케팅 콘텐츠' 값(빈 값 = xita 기본), `efforts` 는 고를 수 있는 깊이.
- `PUT /v1/marketing/{product}/brief` body `{body}` → GET 과 같은 응답. 통째로 바꾼다.
- `PUT /v1/marketing/{product}/items/{id}` body `{title?, body?, status?}` → `{item}`. 준 것만. `USED` 로 처음 바꾸면 `used_at` 을 남긴다.
- `POST /v1/marketing/{product}/items/{id}/delete` → `{op_id}`. `GET …/items/{id}/files/{name}` → 첨부 원본(토큰 필요, 웹은 받아서 object URL 로 붙인다).
- `POST /v1/marketing/{product}/generate` body `{channels: [id], count=1 (1~3), note?, model?: "provider/model", effort?}` → `{run}`. 모델·깊이는 요청 → 섹션별 모델 `marketing`(`[portfolio.models]`·`[portfolio.efforts]`) → xita 기본 순서. 연결 안 된 provider·목록에 없는 모델·모르는 깊이는 시작하지 않고 오류. 제품 저장소(없으면 workspace)에서 무인 세션(auto·hands-off·attended=false, origin `marketing`)을 열어 `marketing` 스킬을 따르는 턴을 돌린다. 에이전트가 `xita_marketing_save` 로 콘텐츠를 저장한다. 제품마다 한 번에 하나(`MARKETING_BUSY`). 진행·보고는 데몬 메모리에만 있고(제품마다 최근 10개) 재시작하면 사라진다 — 저장한 콘텐츠는 남는다. `run.session` 으로 그 대화를 열어 지켜볼 수 있다.
- `POST /v1/marketing/{product}/runs/{run}/cancel` → 도는 만들기를 멈춘다.
- 에이전트: `xita_marketing`(브리프·목록·본문 읽기) · `xita_marketing_save`(콘텐츠 만들기·고치기, `channel=brief` 는 브리프). 채팅에서 "블로그 글 써줘" 처럼 시켜도 같은 곳에 쌓인다. 스킬은 하네스 스킬 폴더의 `marketing`(채널별 지침·렌더 스크립트). xita 웹: 제품 › 마케팅. xita 데스크탑: 제품 › 현황 › 마케팅.

### 광고 ID (`/v1/portfolio/adids/{product}`)

옛 대시보드·웹 콘솔의 광고 ID 화면 이식. 앱 저장소의 `AdIds.kt`(`REAL_BANNER`·`REAL_INTERSTITIAL`·`REAL_REWARDED`)와 매니페스트의 APPLICATION_ID 를 고친다. 커밋하지 않는다.

- `GET` → `{found, ids: {app_id, banner, interstitial, rewarded, native}}`. `AdIds.kt` 가 없으면 `found: false, message`.
- `PUT` body `{app_id?, banner?, interstitial?, rewarded?}` → `{found, changed: [파일], ids}`. 같은 맥에서만. 준 칸만 바꾸고, 광고 단위의 빈 문자열은 비우기(테스트 ID 로 돌아감). 앱 ID 는 비울 수 없다. 형식(`ca-app-pub-숫자/숫자`, 앱 ID 는 `~`)이 틀리거나 Google 테스트 ID 거나 고칠 자리가 없으면 어떤 파일도 쓰지 않고 오류. 바뀌면 이벤트 `AD_IDS_UPDATED`.
- 에이전트 `xita_ad_ids_set` (`xita_undo` 대상 아님, ask·plan 모드에서는 묻는다). xita 웹: 제품 › 배포.

### 검색·변경내역·전체 동기화

옛 웹 콘솔·planner 대시보드 이식. xita 웹 '검색', '활동'.

- `GET /v1/portfolio/search?q=` → `{hits: [{kind, id, name, product, portfolio, snippet}]}`. 제품·할 일·결정·문서·메모·인사이트·출시·기능·마일스톤·참고 자료의 id·제목·본문을 대소문자 없이 찾는다. 처음 50건.
- `GET /v1/portfolio/changelog?product=` → `{entries: [{product, app, hash, when, date, author, title}], sync_job}`. 저장소마다 최근 40개, 합쳐서 최근 300개, 시각 역순. `product` 를 주면 보관한 제품도 본다. 원격을 fetch 하지 않는다.
- `POST /v1/portfolio/sync` → `{job}`. 같은 맥에서만. 제품 저장소를 저장소마다 한 번 `git pull --ff-only` 한 뒤(60초 제한, 인증 프롬프트 없음) 수집과 조언 갱신을 돌린다. 실패한 저장소는 건너뛰고 끝까지 간다. 한 번에 하나, 진행은 `GET /v1/deploy/jobs/{id}`, 이벤트 `PORTFOLIO_SYNCED`.

### 포트폴리오 문서 (`/v1/portfolio/docs`)

옛 planner 문서 22개의 원본은 `portfolio/docs` 다. 이 API 는 workspace 사본(같은 id)을 돌려주므로, 원본을 고치면 `portfolio/tools/sync-docs.py` 로 반영한다.

workspace 문서를 읽는다 (옛 웹 콘솔 문서 화면 이식). 쓰기는 `/v1/ws/op`.

- `GET /v1/portfolio/docs` → `{docs: [{id, name, kind, product, source, updated_at}]}`. `portfolio`·`imported_from` 이 있는 artifact (2026-10-16 에 옮긴 planner 문서·스펙·아이디어 포함) + 가이드(`kind: guide`), 등록정보·에셋 제외. 종류·이름순.
- `GET /v1/portfolio/docs/{id}` → `{doc: {…, body}}`. artifact 면 무엇이든.
- xita 웹 '문서', xita 데스크탑 '문서'(제품 화면 문서·⌘K 에서도 연다), 에이전트 `xita_records kind=document`(이 제품 + 제품 없는 공용 문서, 파일 경로 포함).

### 가이드·에셋 보관소 (`/v1/portfolio/guides` · `/v1/portfolio/assets`)

기획을 시작할 때 골라 쓰는 가이드 문서와 참고 파일을 미리 올려 두는 곳이다. 토큰만 맞으면 읽고 쓴다 (기획 변경 API 와 같은 규칙).

- 가이드는 workspace 문서(`artifact`, `kind: guide`)다. `GET /v1/portfolio/guides` → `{guides: [{id, name, kind, updated_at, chars}]}`(이름순), `POST` `{name, body}` → `{guide}`(이름 200자, 본문 20만 자까지). 삭제는 문서와 같다(`/v1/ws/op`).
- 에셋은 파일이 `<workspace>/assets/<id>/` 에, 이름·종류·크기는 문서(`artifact`, `kind: asset`)에 있다. `GET /v1/portfolio/assets` → `{assets: [{id, name, kind, file, mime, image, size, updated_at}]}`(최신순), `POST` `{name, data_url: "data:<종류>;base64,…"}` → `{asset}`(8MB 까지, 파일 이름은 글자·숫자·`-`·`_`·`.` 만), `GET …/{id}/file`(원본), `POST …/{id}/delete`(문서와 파일을 함께).
- xita 웹 '문서'(가이드 올리기 창·에셋 카드), xita 데스크탑 '문서'(도구 모음·에셋 묶음·미리 보기).

### 승인 요청 (`/v1/approvals`)

`proposals/` 문서 중 `kind: ACTION` (`action`·`target`·`params`·`expires_ms`). 상태 `pending → approved → applied|failed|running(배포) / rejected / expired`.
`GET` → `{pending, recent(20)}`, `POST /v1/approvals/{id}` `{decision: approve|reject, note?}` → 승인이면 바로 실행. 30초마다 만료 처리와, 다른 경로(xita 데스크탑 제안 버튼)로 `approved` 가 된 요청 실행을 한다.

### 작업 실행 (`/v1/runs`)

xita 데스크탑 '작업 시작'이 쓴다. 데몬이 PTY 에서 로그인 셸을 거쳐 `xita chat [-p provider -m model -e effort] "/work <change>"` 를 띄운다 (`command` 를 주면 그 명령 줄). `instruction` 을 주면 `/work <change> <지침 한 줄>` 로 합쳐 나간다(2000자 제한). 할 일마다 하나 — 살아 있는 실행이 있으면 `existing: true` 로 그것을 돌려준다. 끝난 실행은 닫을 때까지 목록에 남는다. 같은 맥은 늘, 다른 기기는 토큰 + xita 웹이 켜져 있을 때 (`/v1/dev` 와 같은 규칙). 실행 목록은 `$XITA_HOME/runs.json` 에 남아 데몬이 다시 뜨면 끝나지 않은 실행을 같은 id 로 이어 띄운다 (xita 는 할 일의 `agent_session` 을 `-s` 로).

- `GET /v1/runs` → `{runs: [{id, change, product, cwd, provider, model, effort, agent, split, started_ms, exited}]}` (최근 것부터). `split` 은 분리 폴더에서 하는 실행인지
- `POST /v1/runs` body `{change, product?, cwd, provider?, model?, effort?, instruction?, command?, cols?, rows?}` → `{existing, run}`. change·provider·model 은 `[A-Za-z0-9-_./:@+]`, effort 는 none…ultra.
- `GET /v1/runs/{id}/stream` (SSE: `data` = base64 출력 조각, 처음은 최근 256KB, `exit`) · `POST …/input {data}` · `POST …/resize {cols, rows}` · `POST …/close`
- 그 폴더에서 다른 작업(살아 있는 작업 터미널, 보고함 처리)이 돌고 있으면 분리 폴더를 만들어 거기서 시작한다(`run.split: true`, 할 일의 `run_dir` 에 그 폴더). 만들 수 없으면(git 저장소가 아니거나, 저장소 여럿을 묶은 폴더, 브랜치 위가 아님) 409.

### 분리 폴더 (`/v1/worktrees`)

폴더가 겹칠 때만 데몬이 만드는 git worktree. 자리는 `<제품 폴더>/.xita/worktrees/<id>`, 브랜치는 `xita/<id>`, 목록은 `$XITA_HOME/worktrees.json`. 저장소의 `info/exclude` 에 적어 변경으로 보이지 않게 한다. git 에 없는 빌드 파일은 `local.properties` 와 `<제품 폴더>/.xita/worktree-files`(한 줄에 상대 경로 하나)에 적은 것을 복사한다. 받는 요청은 `/v1/runs` 와 같은 규칙이다.

- `GET /v1/worktrees` → `{worktrees: [{id, title, product, branch, into, path, created_ms, commits, dirty, error, merging, working}]}`. `error` 는 마지막 합치기가 멈춘 이유.
- `POST /v1/worktrees/{id}/merge` → `{merging: true}` 로 바로 돌아오고 뒤에서 한다: 남은 변경 커밋(제목 = 할 일 이름) → `into` 의 최신 커밋 위로 옮기기 → `[verification]` 검증 명령(없으면 자동 감지, 그것도 없으면 건너뜀) → `into` 에 빨리감기 → 터미널·폴더·브랜치 정리, 거기서 일한 세션은 제품 폴더로 되돌림. 충돌·검증 실패·원래 폴더의 겹치는 변경·원래 폴더에서 도는 작업이 있으면 멈추고 `error` 에 남긴다. 원래 폴더는 바뀌지 않는다. 푸시하지 않는다.
- `POST /v1/worktrees/{id}/discard` → `{last_commit}`. 합치지 않은 변경까지 지운다(화면이 먼저 확인받는다).
- 도는 작업이 있거나 이미 합치는 중이면 409.

### 기획 위저드 (`/v1/plans`)

옛 TS `planning.ts` 를 옮긴 것. 8단계(이름 → 문제·타깃 → MVP → 확장 → 수익화 → 출시·홍보 → 위험·지표 → 최종 검토). 세션은 `<workspace>/planning/<id>.json` + `.md`.
첨부: `POST /v1/plans`·`POST /v1/plans/{id}/turn` 에 `attachments: [{kind: "image", data_url: "data:image/*;base64,…"} | {kind: "text", name?, content}]`(최대 8개, 그림 약 4MB, 글 20만 자). 글은 메시지 안에 블록으로, 그림은 메시지 그림으로 이번 AI 호출에만 간다. 세션 파일에는 친 말만 남는다. 그림을 못 받는 모델이면 그림을 뺀 표시를 넣어 다시 보낸다. xita 웹은 `[Image #n]`·`[File #n:이름]`·`[Paste #n +N lines]` 표시로 보여 주고 표시를 지우면 첨부도 빠진다.
AI 는 고른 모델(`advice_provider` 가 있으면 그것) → 모델 대체 순서(`/fallback`, 없으면 `[fallback] chain`), 전부 실패하거나 JSON 이 아니면 단계별 기본 질문. 확정하면 제품(id = 코드네임, DEVELOPMENT) · 기획서(artifact `<id>-plan`) · 수익 모델 결정 · 마일스톤 · 할 일을 만들고 `PLAN_CONFIRMED`. 응답은 `{plan, name, stages, markdown, problems(확정을 막는 빈칸), gaps(빈 단계)}`.

가이드·에셋·작업 폴더: `POST /v1/plans` 에 `guides: [id]`·`assets: [id]`(각 8개까지, 보관소에 있는 것만 — 없으면 거절)·`workdir`(이 맥의 절대 경로, `~/` 가능)을 함께 보낼 수 있고, 작성 중에는 `POST /v1/plans/{id}/setup` `{guides?, assets?, workdir?}` 로 바꾼다(보낸 것만). 고른 가이드는 **그 기획의 모든 단계 AI 호출**의 system 문구에 본문으로 들어가고(편당 앞 6만 자), 에셋 중 그림은 매 단계 그림으로 실린다 — 첨부와 달리 기획 내내 유지된다. 확정하면 `workdir` 이 있을 때 폴더를 만들고(없으면; 같은 이름의 파일이 있으면 거절) 제품의 `repo_path` 로 등록하며, 기획서 끝에 '작업 환경'(작업 폴더·참고 가이드·참고 에셋 경로)을 남긴다. 루트·홈 자체·상대 경로·`..` 는 거절한다. 제품 채팅은 `repo_path` 에서 열리므로 확정 뒤 '채팅 시작'으로 그 폴더에서 바로 시작한다.

### xita 웹

`GET /app/…` 는 정적 파일(데몬에 내장)이라 토큰 없이 받는다(`/` 는 `/app/` 으로). 이 맥(loopback)이나 Tailscale 기기(100.64.0.0/10)에서 주소 이름도 127.0.0.1·localhost·Tailscale IP 그대로면 index 에 토큰을 넣어 줘 주소만 열어도 바로 뜬다(DNS rebinding 방지로 Host 확인). 그 밖에는 주소 `#token=…` 이나 붙여 넣은 토큰을 이 기기 저장소에 두고 API 를 부른다. `xita web` 이 토큰을 붙인 주소를 브라우저로 연다. xita 데스크탑 "웹에서 열기"도 같다.

다른 기기: 데몬은 127.0.0.1 에 더해 이 맥의 Tailscale 주소(100.64.0.0/10)의 같은 포트에도 붙는다 (1분마다 다시 보고, settings `tailscale = false` 면 안 붙음). 같은 와이파이·인터넷에는 열지 않는다. `GET /v1/web` 의 `remote` 가 그 주소이고, xita 데스크탑 설정 › xita 웹에서 토큰을 붙인 주소를 복사한다.

켜기·끄기: `GET /v1/web` → `{enabled, remote}`, `PUT /v1/web` `{enabled}` (xita 데스크탑 설정 › xita 웹, settings.toml `web`). 끄면 `/app/…` 은 꺼져 있다는 안내 페이지(403), `/v1/dev/…` 는 403 이고 열린 웹 터미널을 모두 닫는다. `xita web` 도 열지 않는다. 적지 않았으면 켬.

### 제품 채팅 사이드바 (`/v1/dev/*`)

xita 웹 제품 화면의 '채팅'은 세션 API(`/v1/sessions`, `cwd` = 제품 폴더)로 대화하고, 오른쪽 사이드바는 아래 API 를 쓴다. xita 데스크탑은 같은 일을 앱 안에서 직접 한다. 모두 토큰이 있어야 하고, 경로는 절대 경로(`~/` 허용)만 받는다. 토큰이 곧 이 맥 사용자 권한의 셸이다.

- `GET /v1/dev/files?path=` → `{path, entries: [{name, dir, size}]}` (폴더 먼저, `.git`·`node_modules`·`build` 등은 감춤).
- `GET /v1/dev/file?path=` → `{path, size, text}`. 400KB 넘으면 `text: null, note: "too_large"`, 글자가 아니면 `note: "binary"`.
- `POST /v1/dev/open` `{path, reveal?}` → 이 맥의 기본 앱(또는 Finder)으로 연다.
- `POST /v1/dev/git/repos` `{dirs}` → `{repos}` (각 폴더의 git 맨 위, 중복 제거).
- `GET /v1/dev/git?repo=` → `{branch, changes: [{code, path}], log}`; `GET /v1/dev/git/diff?repo=&path=` → `{text}` (git 이 모르는 새 파일은 내용).
- `POST /v1/dev/git/commit` `{repo, message}` → `add -A` 후 커밋, `{ok, output}`. push 는 하지 않는다. 화면이 확인을 받은 뒤 부른다.
- `GET /v1/dev/git/branches?repo=` → `{current, branches}` (로컬 브랜치, 이름순).
- `POST /v1/dev/git/switch` `{repo, branch}` → 목록에 있는 로컬 브랜치로만 `git switch`, `{ok, output}`. 커밋 안 한 변경이 덮이면 git 이 거절한 출력을 그대로 준다.
- 터미널: `POST /v1/dev/term` `{cwd, cols, rows}` → `{id}` (`$SHELL -l` 을 PTY 로). `GET /v1/dev/term/{id}/stream` SSE — 먼저 최근 출력(최대 256KB), 이어서 새 출력, 이벤트 `data`(base64 바이트)·`exit`. `POST …/input` `{data}`, `POST …/resize` `{cols, rows}`, `POST …/close`. 셸은 데몬이 떠 있는 동안 남아 다시 붙을 수 있다 (동시에 16개까지).

