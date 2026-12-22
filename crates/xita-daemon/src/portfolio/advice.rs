//! 신호와 조언.
//!
//! - 규칙 신호(비용 0): 수집 결과·workspace 를 보고 사람이 볼 문제를 고른다 (`rule_signals`, 순수 함수).
//! - 조언: 신호를 그대로 옮긴 규칙 조언, 또는 AI 가 신호·수치를 보고 쓴 우선순위 조언.
//! - 보고서: `<workspace>/monitor/latest.json` (+ 날짜별 사본), 숨김·시각은 `monitor/state.json`.
//!   옛 TS 보고서(`project` 필드, kind 없음)도 읽는다.
//! - 자동으로 고치거나 배포하지 않는다. 조언은 할 일 후보일 뿐이다.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::dates;

pub const KINDS: &[&str] = &["revenue", "marketing", "store", "pricing", "feature", "error", "release", "work"];
const IMPACTS: &[&str] = &["high", "medium", "low"];

/// 할 일·마일스톤 한 줄 (규칙 입력)
#[derive(Debug, Clone, Default)]
pub struct WorkRow {
    pub id: String,
    pub product: String,
    pub name: String,
    pub status: String,
    /// 할 일: updated_at, 마일스톤: target_date
    pub date: String,
    /// 할 일: xita cli 세션이 `xita_work_start` 로 시작했다 (`agent_session`)
    pub agent: bool,
    /// 할 일: 가져온 이슈(`source_url`)가 닫혔으면 (주소, 상태 이름). 수집(`facts.json` 의 `issues`)이 채운다
    pub issue_closed: Option<(String, String)>,
}

/// xita cli 가 시작한 할 일이 이 날수를 넘게 그대로면 멈춘 것으로 본다 (14일 넘으면 `stale` 이 맡는다)
const AGENT_STALL_DAYS: i64 = 3;
/// 28일 스토어 방문이 이보다 적으면 사용자가 들어오지 않는 것으로 본다
const NO_TRAFFIC: u64 = 20;
/// 전환율을 말할 수 있는 최소 방문자와, 낮다고 보는 기준
const CONVERSION_MIN_VISITORS: u64 = 50;
const LOW_CONVERSION: f64 = 0.15;
/// 이슈가 닫혔을 때 알릴 할 일 상태 (검토·출시 단계는 이슈가 먼저 닫히는 게 자연스러워 뺀다)
pub const ISSUE_OPEN_WORK: &[&str] = &["IDEA", "PLAN", "BUILD", "PAUSED"];

fn signal(key: String, product: Option<&str>, severity: &str, title: String, detail: String) -> Value {
    json!({"key": key, "product": product, "severity": severity, "title": title, "detail": detail})
}

fn usd(x: f64) -> String {
    format!("${x:.2}")
}

/// 규칙 신호. `products` 는 `GET /v1/portfolio` 의 products 행
pub fn rule_signals(products: &[Value], changes: &[WorkRow], milestones: &[WorkRow], today: i64) -> Vec<Value> {
    let mut out = Vec::new();
    for p in products.iter().filter(|p| p["archived"] != true) {
        let id = p["id"].as_str().unwrap_or_default();
        let name = p["name"].as_str().unwrap_or(id);
        let live = p["status"] == "PRODUCTION";
        let android = p["app_type"] == "ANDROID";
        if live && android && p["test_ads"] == true {
            out.push(signal(
                format!("test-ads:{id}"),
                Some(id),
                "high",
                format!("{name}: 라이브인데 테스트 광고 ID"),
                "실광고 ID 가 없어서 광고가 보여도 수익이 0 입니다.".into(),
            ));
        }
        // 출시 준비물: 라이브 Android 앱 (옛 TS 신호 `assets:`, 파일 찾는 규칙은 repo::missing_assets)
        let missing: Vec<&str> =
            p["missing_assets"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if live && android && !missing.is_empty() {
            out.push(signal(
                format!("assets:{id}:{}", missing.join(",")),
                Some(id),
                "low",
                format!("{name}: 출시 준비물 누락 ({})", missing.join(", ")),
                "저장소에서 찾지 못했습니다. 스토어 전환율·심사에 영향을 줍니다. 다른 곳에서 관리한다면 이 조언을 숨기세요.".into(),
            ));
        }
        let un = &p["unreleased"];
        if let (Some(ahead), Some(prod)) = (un["builds_ahead"].as_i64(), p["store"]["tracks"]["production"].as_u64())
            && ahead > 0
            // 사용자에게 닿는 변경이 없으면(문서·빌드 설정만) 배포하라고 하지 않는다. 모르면(null) 전처럼 알린다
            && un["user_facing"].as_u64() != Some(0)
        {
            let local = p["local"]["version_code"].as_u64().unwrap_or(prod + ahead as u64);
            out.push(signal(
                format!("pending:{id}:{local}"),
                Some(id),
                "medium",
                format!("{name}: 새 빌드가 프로덕션에 안 나감"),
                format!("로컬 {local} · 프로덕션 {prod}. 고친 내용이 사용자에게 닿지 않고 있어요."),
            ));
        }
        let r = &p["revenue"];
        if let (Some(d7), Some(prev)) = (r["d7"].as_f64(), r["prev7"].as_f64())
            && prev >= 0.05
            && d7 < prev * 0.5
        {
            out.push(signal(
                format!("rev-drop:{id}"),
                Some(id),
                "high",
                format!("{name}: 7일 수익 {}% 감소", ((1.0 - d7 / prev) * 100.0).round()),
                format!("{} → {}. 광고 노출·크래시·순위 변화를 확인하세요.", usd(prev), usd(d7)),
            ));
        }
        /* 판매·유입 신호 (새, 2026-12-22)
         * 변경 전 정책: 수익 신호는 광고 수익 감소와 노출 0 뿐이었다. 판매가 끊기거나 스토어 방문이 없어도 알 수 없었고,
         *   사용자가 없는 앱에도 광고 상태를 점검하라고 했다.
         * 변경 후 정책: 주문이 끊김(orders-drop) · 스토어 방문이 거의 없음(no-traffic) · 방문은 있는데 설치가 적음(low-conv)을 더한다.
         *   방문이 거의 없다고 확인된 앱은 노출 0 신호 대신 no-traffic 하나만 낸다. 유입 기록이 없으면(모름) 전과 같다.
         * 변경 이유: 광고 점검보다 사용자를 데려오는 일이 먼저인 앱을 가려낸다 (사용자 요청 2026-12-22).
         * 영향 범위: 신호·규칙 조언 목록과 signals_hash. */
        let o = &p["orders"];
        if let (Some(0), Some(prev)) = (o["d7"].as_i64(), o["prev7"].as_i64())
            && prev >= 3
        {
            out.push(signal(
                format!("orders-drop:{id}"),
                Some(id),
                "high",
                format!("{name}: 이번 주 판매 0건"),
                format!("지난주에는 {prev}건 팔렸습니다. 결제 흐름·스토어 노출·최근 변경을 확인하세요."),
            ));
        }
        let acq = &p["acquisition"];
        let visitors = acq["visitors28"].as_u64();
        let no_traffic = live && visitors.is_some_and(|v| v < NO_TRAFFIC);
        if no_traffic {
            out.push(signal(
                format!("no-traffic:{id}"),
                Some(id),
                "medium",
                format!("{name}: 28일 스토어 방문 {}명", visitors.unwrap_or(0)),
                "사용자가 들어오지 않고 있습니다. 광고·기능보다 검색 노출과 외부 유입이 먼저입니다.".into(),
            ));
        }
        if live
            && let (Some(v), Some(c)) = (visitors, acq["conversion"].as_f64())
            && v >= CONVERSION_MIN_VISITORS
            && c < LOW_CONVERSION
        {
            out.push(signal(
                format!("low-conv:{id}"),
                Some(id),
                "medium",
                format!("{name}: 스토어 방문자 중 {:.0}%만 설치", c * 100.0),
                format!("28일 방문 {v}명. 아이콘·첫 스크린샷·짧은 설명이 기대와 맞는지 보세요."),
            ));
        }
        if live && android && !no_traffic && p["test_ads"] != true && r["impressions14"].as_u64() == Some(0) {
            out.push(signal(
                format!("no-impr:{id}"),
                Some(id),
                "medium",
                format!("{name}: 14일간 광고 노출 0"),
                "광고 ID 는 있는데 노출이 없습니다. 사용자가 없거나 광고가 안 뜨는 상태일 수 있어요.".into(),
            ));
        }
        let v = &p["vitals"];
        if let Some(c) = v["crash_rate"].as_f64().filter(|c| *c >= 0.01) {
            out.push(signal(
                format!("crash:{id}"),
                Some(id),
                "high",
                format!("{name}: 크래시율 {:.2}%", c * 100.0),
                "Play 기준(1.09%)에 가까우면 노출이 줄어듭니다. 주요 오류부터 고치세요.".into(),
            ));
        }
        if let Some(a) = v["anr_rate"].as_f64().filter(|a| *a >= 0.0047) {
            out.push(signal(
                format!("anr:{id}"),
                Some(id),
                "medium",
                format!("{name}: ANR율 {:.2}%", a * 100.0),
                "Play 기준(0.47%)을 넘었습니다. 메인 스레드 작업을 확인하세요.".into(),
            ));
        }
        let low: Vec<&Value> = p["reviews"]["recent"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|rv| rv["stars"].as_u64().is_some_and(|s| (1..=3).contains(&s)))
            .filter(|rv| rv["date"].as_str().and_then(dates::parse_day).is_some_and(|d| today - d <= 14))
            .collect();
        if let Some(first) = low.first() {
            out.push(signal(
                format!("reviews:{id}:{}", first["date"].as_str().unwrap_or_default()),
                Some(id),
                if low.len() >= 2 { "medium" } else { "low" },
                format!("{name}: 최근 2주 낮은 별점 리뷰 {}개", low.len()),
                format!("\"{}\"", first["text"].as_str().unwrap_or_default().chars().take(80).collect::<String>()),
            ));
        }
    }
    /*
     * 변경 전 정책: 할 일 신호는 진행 중 14일 초과(stale)와 출시 직전 7일 초과(ship-wait)뿐이었다.
     * 변경 후 정책: 두 가지를 더한다. 둘 다 코드 규칙이라 AI 를 부르지 않는다.
     *   - agent-stall: xita cli 세션이 시작한(agent_session) BUILD 할 일이 3일 넘게(14일까지) 그대로
     *   - issue-closed: 가져온 GitHub·Linear 이슈가 닫혔는데 할 일은 아직 IDEA·PLAN·BUILD·PAUSED
     * 변경 이유: 작업 진척 감시(Watchdog)와
     *   Thread 라우팅(바깥 이벤트를 id 로 그 일에 바로 붙인다)을 XITA 관리 도메인에 적용 (사용자 요청).
     * 영향 범위: 신호·규칙 조언 목록과 signals_hash. 시작한 세션이 없거나 가져온 이슈가 없으면 신호는 전과 같다.
     */
    for c in changes {
        let age = dates::parse_day(&c.date).map(|d| today - d);
        if c.agent
            && c.status == "BUILD"
            && let Some(a) = age.filter(|a| (AGENT_STALL_DAYS + 1..=14).contains(a))
        {
            out.push(signal(
                format!("agent-stall:{}", c.id),
                Some(&c.product),
                "low",
                format!("'{}' xita cli 가 시작하고 {a}일째 그대로", c.name),
                "세션에서 시작했지만 마치지 않았어요. 이어서 끝내거나 보류하세요.".into(),
            ));
        }
        if let Some((url, state)) = &c.issue_closed
            && ISSUE_OPEN_WORK.contains(&c.status.as_str())
        {
            out.push(signal(
                format!("issue-closed:{}", c.id),
                Some(&c.product),
                "medium",
                format!("'{}' 연결 이슈가 닫혔는데 할 일은 {}", c.name, c.status),
                format!("{url} 이(가) '{state}' 상태예요. 할 일을 마치거나 취소하세요."),
            ));
        }
        match (c.status.as_str(), age) {
            ("BUILD", Some(a)) if a > 14 => out.push(signal(
                format!("stale:{}", c.id),
                Some(&c.product),
                "low",
                format!("'{}' 진행 중으로 {a}일째", c.name),
                "끝낼지, 보류할지, 범위를 줄일지 정하세요.".into(),
            )),
            ("SHIP_READY", Some(a)) if a > 7 => out.push(signal(
                format!("ship-wait:{}", c.id),
                Some(&c.product),
                "medium",
                format!("'{}' 출시 직전으로 {a}일째", c.name),
                "다 만든 것이 사용자에게 나가지 않고 있어요. 출시하거나 이유를 남기세요.".into(),
            )),
            _ => {}
        }
    }
    for m in milestones {
        if m.status.eq_ignore_ascii_case("done") {
            continue;
        }
        if let Some(d) = dates::parse_day(&m.date)
            && d < today
        {
            out.push(signal(
                format!("overdue:{}", m.id),
                Some(&m.product),
                "medium",
                format!("마일스톤 '{}' 기한 지남 ({})", m.name, dates::ymd(d)),
                "기한을 다시 잡거나 범위를 줄이세요.".into(),
            ));
        }
    }
    let rank = |s: &Value| IMPACTS.iter().position(|x| s["severity"] == *x).unwrap_or(3);
    out.sort_by_key(rank);
    out
}

fn kind_of(key: &str) -> &'static str {
    match key.split(':').next().unwrap_or_default() {
        "test-ads" | "rev-drop" | "no-impr" | "orders-drop" => "revenue",
        "no-traffic" => "marketing",
        "low-conv" => "store",
        "pending" | "ship-wait" | "assets" => "release",
        "crash" | "anr" => "error",
        "reviews" => "feature",
        _ => "work",
    }
}

/// FNV-1a 64 → 12자 (같은 제품·제목이면 같은 id: 숨김이 다음 보고서에도 유지된다)
pub fn advice_id(product: Option<&str>, title: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in product.unwrap_or_default().bytes().chain([0u8]).chain(title.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")[..12].to_string()
}

pub fn from_signals(signals: &[Value]) -> Vec<Value> {
    signals
        .iter()
        .take(10)
        .map(|s| {
            let product = s["product"].as_str();
            let title = s["title"].as_str().unwrap_or_default();
            json!({
                "id": advice_id(product, title), "product": product,
                "kind": kind_of(s["key"].as_str().unwrap_or_default()),
                "impact": s["severity"], "title": title, "why": s["detail"],
                "action": action_for(s["key"].as_str().unwrap_or_default()),
            })
        })
        .collect()
}

fn action_for(key: &str) -> &'static str {
    match key.split(':').next().unwrap_or_default() {
        "test-ads" => "AdIds.kt 에 실광고 ID 를 넣고 다시 배포",
        "assets" => "스토어 이미지·문서를 만들어 저장소에 두기",
        "pending" | "ship-wait" => "프로덕션으로 배포",
        "rev-drop" | "no-impr" => "광고 노출·크래시·순위 확인",
        "orders-drop" => "결제 흐름과 스토어 노출 확인",
        "no-traffic" => "검색 키워드에 맞춰 스토어 제목·설명을 고치고 외부 유입 채널 하나를 시작",
        "low-conv" => "첫 스크린샷과 짧은 설명을 바꿔 전환율 비교",
        "crash" | "anr" => "주요 오류 수정 후 배포",
        "reviews" => "리뷰 내용을 할 일로 정리",
        "overdue" => "기한 다시 잡기",
        "agent-stall" => "이어서 끝내거나 보류하기",
        "issue-closed" => "할 일 마치기 또는 취소",
        _ => "끝내기·보류·범위 줄이기 중 결정",
    }
}

// ---- AI ------------------------------------------------------------------------------

/* 보고함 결정을 피하는 규칙 (새)
 * 변경 전 정책: 분석은 지난 결정을 몰라, 소유자가 숨긴 제안을 다음 분석에서 같은 말로 다시 냈다.
 * 변경 후 정책: 입력의 declined(지운 제안·이유·메모)와 같거나 비슷한 제안, in_progress(논의·처리·할 일로 넘어간 제안)와
 *   겹치는 제안은 내지 않게 두 프롬프트 끝에 적는다.
 * 변경 이유: 보고함의 삭제 이유를 다음 분석이 따르게 (소유자 2026-11-13).
 * 영향 범위: 포트폴리오·제품 분석 AI 프롬프트. 신호가 같아 AI 를 부르지 않는 조건은 그대로.
 */
macro_rules! desk_rules {
    () => {
        "
추가 규칙 (사용자의 지난 결정):
- 입력의 declined 는 사용자가 지운 제안이다. 같거나 비슷한 제안은 다시 하지 않는다. reason: already=이미 했음, wrong=그 방향은 틀림, unneeded=필요 없음. note 가 있으면 그 말을 따른다.
- 입력의 in_progress 는 이미 논의·처리·할 일로 넘어간 제안의 제목이다. 이것과 겹치는 제안도 하지 않는다.
- 제품의 owner_decisions 는 사용자가 확정한 결정이다. 어긋나는 제안은 하지 않는다.
- 제품의 about 이 그 앱이 하는 일이다. 이름만 보고 기능을 짐작하지 않는다. about 이 없으면 기능·결제 화면을 지어내지 말고 수치로 말할 수 있는 제안만 한다."
    };
}

/* 성장 책임자 관점 (변경, 2026-12-22)
 * 변경 전 정책: '이번 주에 할 일'을 물어 배포 정리·진행 관리 조언이 절반을 넘었다. 판매·유입은 입력에 없었다.
 * 변경 후 정책: 매출을 키울 일을 묻는다. 앱별 주문·스토어 방문·전환율·검색어를 입력에 더하고, 마케팅·스토어·가격 종류를 연다.
 *   배포 정리·일정 관리·'확인하세요'로 끝나는 제안은 내지 않게 한다.
 * 변경 이유: 실제 성장하는 분석과 제안을 받는다 (사용자 요청 2026-12-22).
 * 영향 범위: 포트폴리오·제품 분석 AI 프롬프트와 입력. 응답 모양은 종류 셋이 늘어난 것 말고 같다. */
pub const PORTFOLIO_SYSTEM: &str = concat!("너는 앱 여러 개를 운영하는 1인 회사의 성장 책임자다. 목표는 매출이다. 주어진 수치와 신호만 근거로 매출을 가장 크게 키울 일을 우선순위대로 제안한다.
규칙:
- 한국어, 짧고 구체적으로. 매출 효과가 큰 것부터. 최대 5개. 좋은 제안이 없으면 적게 낸다.
- 먼저 병목을 가른다: 스토어 방문이 적으면 유입(marketing·store), 방문은 있는데 설치가 적으면 store, 설치는 있는데 돈이 안 되면 pricing·revenue. 사용자가 거의 없는 앱의 광고 위치 조정은 제안하지 않는다.
- 이미 팔리는 앱(orders)과 유입이 있는 앱을 먼저 키운다. 가망이 낮은 앱에 일을 늘리지 않는다.
- 배포 정리, 일정·보류 정리, '확인하세요·점검하세요'로 끝나는 제안은 하지 않는다. action 은 바로 만들거나 바꿀 수 있는 일이어야 한다.
- 근거 없는 추측·지어낸 수치 금지. 데이터에 없는 사실은 \"확인 필요\"라고 쓴다.
- 사람이 읽는 문장으로 쓴다. 입력 JSON 의 키 이름(d7·daily_users·crash_rate 같은)이나 null 을 그대로 쓰지 않는다 (예: \"최근 7일 수익\", \"크래시율\", \"값 없음\").
- 값이 없는 지표에 note 가 있으면 그 이유를 따른다 (예: 사용자가 적어 Play 가 바이탈을 주지 않으면 '모니터링 연결 확인'을 제안하지 않는다).
- kind: revenue(광고·수익화) | marketing(유입·홍보) | store(스토어 문구·이미지·키워드) | pricing(가격·유료화) | feature(기능 제안) | error(오류 개선) | release(사용자에게 닿을 변경의 배포)
- 각 항목: title(한 줄), why(숫자 근거), action(바로 할 일 한 줄), impact(high|medium|low), kind, product(관련 제품 id, 없으면 null).
출력은 JSON 하나만: {\"advice\":[{\"title\":\"\",\"why\":\"\",\"action\":\"\",\"impact\":\"high\",\"kind\":\"revenue\",\"product\":null}]}", desk_rules!());

pub const PRODUCT_SYSTEM: &str = concat!("너는 1인 앱 개발자의 제품 코치다. 앱 하나의 수익·리뷰·오류·미배포 변경·진행 중 작업을 보고, 수익 개선·기능 제안·오류 개선·출시 측면에서 할 일을 제안한다.
규칙:
- 한국어, 짧고 구체적으로. 매출 효과가 큰 것부터. 최대 6개. 유입·전환·결제 중 어디가 막혔는지 먼저 가르고 그 병목을 푸는 제안부터 낸다.
- 리뷰 문장·오류 원인·수치를 근거로 든다. 데이터에 없는 사실은 지어내지 않고 \"확인 필요\"라고 쓴다.
- 사람이 읽는 문장으로 쓴다. 입력 JSON 의 키 이름이나 null 을 그대로 쓰지 않는다. 값이 없는 지표에 note 가 있으면 그 이유를 따른다.
- kind: revenue | marketing(유입·홍보) | store(스토어 문구·이미지·키워드) | pricing(가격·유료화) | feature | error | release
- 각 항목: title(한 줄), why(근거), action(바로 할 일 한 줄), impact(high|medium|low), kind.
출력은 JSON 하나만: {\"advice\":[{\"title\":\"\",\"why\":\"\",\"action\":\"\",\"impact\":\"high\",\"kind\":\"feature\"}]}", desk_rules!());

/// 모델에 보낼 제품 요약 (키·경로·코드는 넣지 않는다)
pub fn product_facts(p: &Value, deep: bool) -> Value {
    let mut f = json!({
        "id": p["id"], "name": p["name"], "type": p["app_type"], "status": p["status"], "monetization": p["monetization"],
        "local_version": p["local"]["version_name"], "local_code": p["local"]["version_code"],
        "store": p["store"]["tracks"], "store_version": p["store"]["version"],
        "revenue_usd": {"d7": p["revenue"]["d7"], "prev7": p["revenue"]["prev7"], "d30": p["revenue"]["d30"], "impressions7": p["revenue"]["impressions7"]},
        "orders": p["orders"], "store_traffic": p["acquisition"],
        "crash_rate": p["vitals"]["crash_rate"], "anr_rate": p["vitals"]["anr_rate"], "daily_users": p["vitals"]["users"],
        "vitals_note": p["vitals"]["note"],
        "review_avg_recent": p["reviews"]["avg_recent"],
        "unreleased_user_facing_commits": p["unreleased"]["user_facing"],
        "work": p["work"],
    });
    if deep {
        f["error_issues"] = p["vitals"]["issues"].clone();
        f["recent_reviews"] = p["reviews"]["recent"].clone();
        f["unreleased_titles"] = Value::Array(
            p["unreleased"]["commits"].as_array().into_iter().flatten().take(15).map(|c| c["title"].clone()).collect(),
        );
        f["milestone"] = p["milestone"].clone();
    }
    f
}

/// 모델 응답에서 조언을 꺼낸다. `force_product` 가 있으면 모든 조언을 그 제품으로 단다
pub fn parse_ai(text: &str, known: &[String], force_product: Option<&str>, max: usize) -> Vec<Value> {
    let (Some(a), Some(b)) = (text.find('{'), text.rfind('}')) else { return vec![] };
    let Ok(v) = serde_json::from_str::<Value>(&text[a..=b]) else { return vec![] };
    v["advice"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| {
            let title = x["title"].as_str()?.trim();
            if title.is_empty() {
                return None;
            }
            let product = force_product
                .map(str::to_string)
                .or_else(|| x["product"].as_str().filter(|p| known.iter().any(|k| k == p)).map(str::to_string));
            let impact = x["impact"].as_str().filter(|i| IMPACTS.contains(i)).unwrap_or("medium");
            let kind = x["kind"].as_str().filter(|k| KINDS.contains(k)).unwrap_or("work");
            Some(json!({
                "id": advice_id(product.as_deref(), title), "product": product, "kind": kind, "impact": impact,
                "title": title, "why": x["why"].as_str().unwrap_or_default().trim(),
                "action": x["action"].as_str().unwrap_or_default().trim(),
            }))
        })
        .take(max)
        .collect()
}

// ---- 보고서 파일 -------------------------------------------------------------------

pub fn dir(ws_root: &Path) -> PathBuf {
    ws_root.join("monitor")
}

fn read(p: &Path) -> Option<Value> {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok())
}

fn write(p: &Path, v: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())? + "\n";
    xita_domain::store::atomic_write(p, &text).map_err(|e| e.to_string())
}

pub fn load_state(ws_root: &Path) -> Value {
    let mut s = read(&dir(ws_root).join("state.json")).unwrap_or_else(|| json!({}));
    if !s["dismissed"].is_object() {
        s["dismissed"] = json!({});
    }
    s
}

pub fn save_state(ws_root: &Path, s: &Value) -> Result<(), String> {
    write(&dir(ws_root).join("state.json"), s)
}

/// 옛 TS 보고서 행도 같은 모양으로 (`project` → `product`, kind 없으면 work)
pub fn normalize(a: &Value) -> Value {
    let product = a["product"].as_str().or_else(|| a["project"].as_str());
    let title = a["title"].as_str().unwrap_or_default();
    json!({
        "id": a["id"].as_str().map(str::to_string).unwrap_or_else(|| advice_id(product, title)),
        "product": product,
        "kind": a["kind"].as_str().filter(|k| KINDS.contains(k)).unwrap_or("work"),
        "impact": a["impact"].as_str().filter(|i| IMPACTS.contains(i)).unwrap_or("medium"),
        "title": title, "why": a["why"].as_str().unwrap_or_default(), "action": a["action"].as_str().unwrap_or_default(),
    })
}

/* 마지막 보고서 (숨긴 조언 빼고). 없으면 None
 * 변경 전 정책: `state.json` 의 `dismissed` 에 든 조언만 뺐다.
 * 변경 후 정책: 보고함(`monitor/desk.json`)에서 처리 줄(queued·processing)·보고(reported)·확인(done)·할 일(todo)·삭제(deleted)·
 *   기한 전 '나중에'(later) 인 조언도 뺀다. 논의 중·기한이 된 '나중에' 는 그대로 보인다.
 * 변경 이유: 보고함에서 정했거나 AI 가 처리 중인 제안이 옛 조언 목록·자가 관리(조언→할 일)에 다시 나오지 않게 (소유자 2026-11-13).
 * 영향 범위: `GET /v1/portfolio/advice`·analyze·dismiss 응답의 advice 와 자가 관리의 조언→할 일 후보. 보고서 파일은 그대로.
 */
pub fn visible(ws_root: &Path) -> Option<Value> {
    let mut r = read(&dir(ws_root).join("latest.json"))?;
    let state = load_state(ws_root);
    let decided = crate::desk::hidden(ws_root, dates::today());
    let advice: Vec<Value> = r["advice"]
        .as_array()
        .into_iter()
        .flatten()
        .map(normalize)
        .filter(|a| a["id"].as_str().is_none_or(|id| state["dismissed"].get(id).is_none() && !decided.contains(id)))
        .collect();
    let signals: Vec<Value> = r["signals"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let mut s = s.clone();
            if s.get("product").is_none() {
                s["product"] = s["project"].clone();
            }
            if let Some(o) = s.as_object_mut() {
                o.remove("project");
                o.remove("action");
            }
            s
        })
        .collect();
    r["advice"] = Value::Array(advice);
    r["signals"] = Value::Array(signals);
    if !r["errors"].is_array() {
        r["errors"] = json!([]);
    }
    Some(
        json!({"at": r["at"], "source": r["source"], "signals": r["signals"], "advice": r["advice"], "errors": r["errors"]}),
    )
}

pub fn raw_latest(ws_root: &Path) -> Option<Value> {
    read(&dir(ws_root).join("latest.json"))
}

pub fn save_report(ws_root: &Path, r: &Value) -> Result<(), String> {
    let d = dir(ws_root);
    write(&d.join("latest.json"), r)?;
    let day = r["at"].as_str().unwrap_or_default().chars().take(10).collect::<String>();
    if !day.is_empty() {
        write(&d.join(format!("{day}.json")), r)?;
    }
    Ok(())
}

/// 신호 키 목록의 해시 (같으면 AI 를 다시 부르지 않는다)
pub fn signals_hash(signals: &[Value]) -> String {
    let keys: Vec<&str> = signals.iter().filter_map(|s| s["key"].as_str()).collect();
    advice_id(None, &keys.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn product(extra: Value) -> Value {
        let mut p =
            json!({"id": "app", "name": "앱", "status": "PRODUCTION", "app_type": "ANDROID", "archived": false});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    }

    #[test]
    fn rules_cover_release_revenue_errors_and_reviews() {
        let today = dates::days_from_civil(2026, 10, 28);
        let p = product(json!({
            "test_ads": true,
            "local": {"version_code": 106},
            "store": {"tracks": {"production": 104}},
            "unreleased": {"builds_ahead": 2},
            "revenue": {"d7": 0.1, "prev7": 0.5, "impressions14": 3},
            "vitals": {"crash_rate": 0.02, "anr_rate": 0.001},
            "reviews": {"recent": [{"stars": 2, "text": "자꾸 꺼져요", "date": "2026-10-27"}, {"stars": 5, "text": "좋아요", "date": "2026-10-27"}]},
        }));
        let changes = vec![
            WorkRow {
                id: "c1".into(),
                product: "app".into(),
                name: "오래된 일".into(),
                status: "BUILD".into(),
                date: "2026-09-01".into(),
                ..Default::default()
            },
            WorkRow {
                id: "c2".into(),
                product: "app".into(),
                name: "최근 일".into(),
                status: "BUILD".into(),
                date: "2026-10-27".into(),
                ..Default::default()
            },
            WorkRow {
                id: "c3".into(),
                product: "app".into(),
                name: "다 만든 일".into(),
                status: "SHIP_READY".into(),
                date: "2026-10-01".into(),
                ..Default::default()
            },
        ];
        let ms = vec![WorkRow {
            id: "m1".into(),
            product: "app".into(),
            name: "베타".into(),
            status: "planned".into(),
            date: "2026-10-01".into(),
            ..Default::default()
        }];
        let s = rule_signals(&[p], &changes, &ms, today);
        let keys: Vec<&str> = s.iter().filter_map(|x| x["key"].as_str()).collect();
        for want in [
            "test-ads:app",
            "pending:app:106",
            "rev-drop:app",
            "crash:app",
            "reviews:app:2026-10-27",
            "stale:c1",
            "ship-wait:c3",
            "overdue:m1",
        ] {
            assert!(keys.contains(&want), "{want} 없음: {keys:?}");
        }
        assert!(!keys.iter().any(|k| k.starts_with("anr:")), "기준 아래");
        assert!(!keys.contains(&"stale:c2"));
        assert_eq!(s[0]["severity"], "high", "심각한 것부터");
        let advice = from_signals(&s);
        let kinds: Vec<&str> = advice.iter().filter_map(|a| a["kind"].as_str()).collect();
        assert!(
            kinds.contains(&"revenue")
                && kinds.contains(&"error")
                && kinds.contains(&"release")
                && kinds.contains(&"feature")
        );
    }

    #[test]
    fn growth_signals_find_the_bottleneck() {
        let today = dates::days_from_civil(2026, 10, 28);
        let keys = |extra: Value| -> Vec<String> {
            rule_signals(&[product(extra)], &[], &[], today)
                .iter()
                .map(|s| s["key"].as_str().unwrap().to_string())
                .collect()
        };
        // 방문이 거의 없으면 광고 노출 0 대신 유입 문제로 알린다
        let quiet = json!({"revenue": {"impressions14": 0}, "acquisition": {"visitors28": 4, "conversion": 0.5}});
        assert_eq!(keys(quiet), ["no-traffic:app"]);
        // 유입 기록이 없으면(모름) 전처럼 노출 0
        assert_eq!(keys(json!({"revenue": {"impressions14": 0}})), ["no-impr:app"]);
        assert_eq!(keys(json!({"acquisition": {"visitors28": 200, "conversion": 0.08}})), ["low-conv:app"]);
        assert!(keys(json!({"acquisition": {"visitors28": 200, "conversion": 0.3}})).is_empty());
        assert_eq!(keys(json!({"orders": {"d7": 0, "prev7": 4}})), ["orders-drop:app"]);
        assert!(keys(json!({"orders": {"d7": 0, "prev7": 1}})).is_empty(), "한두 건은 우연");
        assert_eq!(kind_of("no-traffic:app"), "marketing");
        // 조언 AI 가 앱별 판매와 유입을 본다
        let f = product_facts(&product(json!({"orders": {"d30": 11}, "acquisition": {"visitors28": 9}})), false);
        assert_eq!((f["orders"]["d30"].as_i64(), f["store_traffic"]["visitors28"].as_i64()), (Some(11), Some(9)));
    }

    #[test]
    fn docs_only_builds_are_not_pending() {
        let today = dates::days_from_civil(2026, 10, 28);
        let build = |user_facing: Value| {
            let p = product(json!({"local": {"version_code": 106}, "store": {"tracks": {"production": 104}},
                "unreleased": {"builds_ahead": 2, "user_facing": user_facing}}));
            rule_signals(&[p], &[], &[], today).len()
        };
        assert_eq!(build(json!(0)), 0, "문서만 바뀐 빌드");
        assert_eq!(build(json!(1)), 1);
        assert_eq!(build(Value::Null), 1, "모르면 전처럼 알린다");
    }

    #[test]
    fn archived_and_test_ads_suppress_noise() {
        let today = dates::days_from_civil(2026, 10, 28);
        let gone = product(json!({"archived": true, "test_ads": true}));
        assert!(rule_signals(&[gone], &[], &[], today).is_empty());
        let test = product(json!({"test_ads": true, "revenue": {"impressions14": 0}}));
        let keys: Vec<String> = rule_signals(&[test], &[], &[], today).iter().map(|s| s["key"].to_string()).collect();
        assert!(!keys.iter().any(|k| k.contains("no-impr")), "테스트 광고면 노출 0 은 따로 알리지 않는다");
    }

    #[test]
    fn missing_assets_signal_only_for_live_android() {
        let today = dates::days_from_civil(2026, 10, 28);
        let assets = |p: Value| -> Vec<Value> {
            rule_signals(&[p], &[], &[], today)
                .into_iter()
                .filter(|s| s["key"].as_str().is_some_and(|k| k.starts_with("assets:")))
                .collect()
        };
        let found = assets(product(json!({"missing_assets": ["개인정보처리방침", "피처 그래픽"]})));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["severity"], "low");
        assert!(found[0]["title"].as_str().unwrap().contains("개인정보처리방침, 피처 그래픽"));
        let advice = from_signals(&found);
        assert_eq!(advice[0]["kind"], "release");
        assert!(advice[0]["action"].as_str().unwrap().contains("스토어"));
        assert!(assets(product(json!({"missing_assets": []}))).is_empty());
        assert!(assets(product(json!({}))).is_empty(), "옛 수집 값에는 필드가 없다");
        assert!(assets(product(json!({"missing_assets": ["피처 그래픽"], "status": "DEVELOPMENT"}))).is_empty());
        assert!(assets(product(json!({"missing_assets": ["피처 그래픽"], "app_type": "WEB"}))).is_empty());
    }

    #[test]
    fn agent_stall_and_closed_issue_signals() {
        let today = dates::days_from_civil(2026, 10, 28);
        let row = |id: &str, status: &str, date: &str, agent: bool, closed: bool| WorkRow {
            id: id.into(),
            product: "app".into(),
            name: id.into(),
            status: status.into(),
            date: date.into(),
            agent,
            issue_closed: closed.then(|| ("https://github.com/o/r/issues/1".to_string(), "closed".to_string())),
        };
        let changes = vec![
            row("a-3d", "BUILD", "2026-10-25", true, false),
            row("a-4d", "BUILD", "2026-10-24", true, false),
            row("a-14d", "BUILD", "2026-10-14", true, false),
            row("a-20d", "BUILD", "2026-10-08", true, false),
            row("h-5d", "BUILD", "2026-10-23", false, false),
            row("a-review", "REVIEW", "2026-10-01", true, false),
            row("i-plan", "PLAN", "2026-10-27", false, true),
            row("i-review", "REVIEW", "2026-10-27", false, true),
            row("i-open", "BUILD", "2026-10-27", false, false),
        ];
        let s = rule_signals(&[], &changes, &[], today);
        let keys: Vec<&str> = s.iter().filter_map(|x| x["key"].as_str()).collect();
        assert!(keys.contains(&"agent-stall:a-4d") && keys.contains(&"agent-stall:a-14d"), "{keys:?}");
        assert!(!keys.contains(&"agent-stall:a-3d"), "3일까지는 조용");
        assert!(!keys.contains(&"agent-stall:a-20d") && keys.contains(&"stale:a-20d"), "14일 넘으면 stale 만");
        assert!(!keys.contains(&"agent-stall:h-5d"), "사람이 시작한 일은 제외");
        assert!(!keys.contains(&"agent-stall:a-review"), "BUILD 만");
        assert!(keys.contains(&"issue-closed:i-plan"), "{keys:?}");
        assert!(!keys.contains(&"issue-closed:i-review"), "검토 단계는 이슈가 먼저 닫혀도 된다");
        assert!(!keys.iter().any(|k| k.ends_with(":i-open")));
        let advice = from_signals(&s);
        assert!(advice.iter().all(|a| a["kind"] == "work"));
        assert!(advice.iter().any(|a| a["action"] == "할 일 마치기 또는 취소"));
        assert!(
            rule_signals(&[], &[row("x", "BUILD", "2026-10-27", false, false)], &[], today).is_empty(),
            "평소엔 그대로"
        );
    }

    #[test]
    fn parses_ai_json_inside_fences_and_validates() {
        let text = "```json\n{\"advice\":[{\"title\":\"광고 위치 바꾸기\",\"why\":\"노출 감소\",\"action\":\"배너를 하단으로\",\"impact\":\"huge\",\"kind\":\"revenue\",\"product\":\"app\"},{\"title\":\"\"},{\"title\":\"모르는 제품\",\"product\":\"x\",\"kind\":\"??\"}]}\n```";
        let known = vec!["app".to_string()];
        let a = parse_ai(text, &known, None, 8);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0]["impact"], "medium", "모르는 값은 medium");
        assert_eq!(a[0]["product"], "app");
        assert_eq!(a[1]["product"], Value::Null);
        assert_eq!(a[1]["kind"], "work");
        let forced = parse_ai(text, &known, Some("app"), 1);
        assert_eq!(forced.len(), 1);
        assert!(parse_ai("모델이 거절함", &known, None, 8).is_empty());
    }

    #[test]
    fn visible_reads_legacy_reports_and_hides_dismissed() {
        let root = std::env::temp_dir().join(format!("xita-adv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let legacy = json!({"at": "2026-10-20T00:00:00Z", "source": "rule", "signals": [{"key": "k", "project": "app", "severity": "low", "title": "t", "detail": "d", "action": {"label": "x"}}],
            "advice": [{"id": "aaa", "project": "app", "impact": "low", "title": "t1", "why": "w", "action": "a"}, {"id": "bbb", "project": null, "impact": "high", "title": "t2", "why": "", "action": ""}]});
        save_report(&root, &legacy).unwrap();
        save_state(&root, &json!({"dismissed": {"bbb": "2026-10-20"}})).unwrap();
        let v = visible(&root).unwrap();
        assert_eq!(v["advice"].as_array().unwrap().len(), 1);
        assert_eq!(v["advice"][0]["product"], "app");
        assert_eq!(v["advice"][0]["kind"], "work");
        assert_eq!(v["signals"][0]["product"], "app");
        assert!(v["signals"][0].get("project").is_none());
        assert!(root.join("monitor/2026-10-20.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
