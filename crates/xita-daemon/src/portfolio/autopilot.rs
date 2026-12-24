//! 자가 관리 (autopilot) — 수집이 끝날 때마다 데몬이 스스로 기록을 최신으로 맞추고 할 일을 제안한다.
//!
//! /* 자가 관리 (새)
//!  * 변경 전 정책: 출시·할 일 상태는 사람이 (또는 승인 뒤) 직접 바꿨다. 스토어에 이미 나간 빌드도 출시 기록은 PLANNED 로,
//!  *   할 일은 REVIEW·SHIP_READY 로 남아 "미출시"로 보였다. 리뷰·수익 신호는 조언으로만 보이고 할 일이 되려면 사람이 눌러야 했다.
//!  * 변경 후 정책: 수집(`refresh_hours`, "지금 수집") 뒤 한 바퀴:
//!  *   1. 출시 동기화 — Play production 빌드(versionCode)가 출시의 대상 빌드 이상이면 RELEASED, 제품 버전을 스토어와 같은 로컬 버전으로.
//!  *      출시에 넣은 할 일은 SHIPPED.
//!  *   2. 할 일 정리 — 열린 할 일을 최근 커밋·스토어 상태·메모와 함께 AI 에게 보여 완료·불필요를 판정하고, 확신(기본 0.8) 이상만 옮긴다
//!  *      (완료: 스토어에 나갔거나 에이전트 기록이면 SHIPPED, 소유자 할 일이 미출시면 SHIP_READY / 불필요: CANCELLED). 하루에 한 번, 할 일이 바뀌었을 때만 묻는다.
//!  *      (2026-12-09~) AI 판정은 IDEA·PLAN·BUILD 만. 작업 결과(review) 문서가 있는 REVIEW·SHIP_READY 는 매 바퀴 규칙으로 SHIPPED.
//!  *   3. 리뷰 — 별점 3 이하 새 리뷰를 할 일(IDEA, source autopilot:review)로 제안한다.
//!  *   4. 조언 — 효과 큰 수익·오류·기능 조언을 할 일(IDEA, source autopilot:advice)로 올린다. 같은 조언은 한 번만.
//!  *   5. 품질 — Play 바이탈의 크래시·ANR 이슈와, 새 커밋 변경분을 AI 가 코드 리뷰해 찾은 결함(높음·중간)을 할 일(source autopilot:quality)로.
//!  *   6. 경쟁 제품 — 제품마다 주 1회(한 바퀴에 3개까지). 제품 문서로 성격·플랫폼·기능 검색어를 정리한 뒤 Google Play·App Store·
//!  *      Mac App Store 를 찾고, Aside 가 켜져 있으면 웹까지 실제 페이지를 조사한다. 같은 일을 하는 것만 남겨 비교하고
//!  *      가져올 만한 것을 할 일(source autopilot:competitor)로, 조사 내용은 인사이트(다른 곳에서 얻은 자료)로 남긴다.
//!  *   7. 새 제품 — 주 1회 GitHub 주간 트렌딩·Hacker News Show HN·App Store 한국 차트·Aside 웹 신호·경쟁 조사 기록을 보고, 소유자
//!  *      포트폴리오에 맞는 새 제품 아이디어(최대 3개)를 메모함에 "제품 아이디어"(kind product-idea)로 담는다. 메모의 "기획 시작"이 기획 위저드로 잇는다.
//!  *   AI 일마다 섹션별 모델(`[portfolio.models]`, `models.rs`)을 쓸 수 있다.
//!  *   2~7 은 조사원으로 동시에 돌고 결과만 돌려준다. 정리 담당(`run_inner`·`triage`)이 겹치는 제안을 합치고 한 번에 쓴다.
//!  *   모든 쓰기는 journal 에 남아 `POST /v1/portfolio/autopilot/undo {op_id}` 로 되돌릴 수 있고, `monitor/autopilot.jsonl` 에 근거와 함께 쌓인다.
//!  *   증거로 하는 출시·SHIPPED 는 정책표(`work.ship`·`release.complete` 승인)를 거치지 않는다 — 사람 대신 사실(스토어 빌드·AI 판정)을 근거로 한다.
//!  * 변경 이유: XITA 는 소유자의 분신으로 혼자 기록을 최신으로 유지하고 개선을 제안해야 한다 (소유자 요청 2026-11-03).
//!  * 영향 범위: workspace 의 release·change·product 문서. 설정 `[autopilot] enabled = false` 면 돌지 않는다. */

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use xita_domain::Workspace;
use xita_domain::doc::Doc;

use super::{advice, models, snapshot};
use crate::Shared;

/// 한 바퀴에서 AI 판정으로 옮기는 할 일 상한 (규칙 정리 `close_finished` 도 같은 상한)
const MAX_MOVES: usize = 20;
/// 출처별 새 할 일 상한 (한 바퀴)
const CAP_REVIEWS: usize = 4;
const CAP_CRASH: usize = 4;
const CAP_DEFECTS: usize = 6;
const CAP_COMPETITOR: usize = 8;
const CAP_ADVICE: usize = 4;
const CAP_ISSUES: usize = 6;
const CAP_GROWTH: usize = 6;
/// 할 일 정리를 다시 묻는 간격
const JUDGE_HOURS: u64 = 24;

const JUDGE_SYSTEM: &str = "You maintain the owner's product task list. For each open task decide from the evidence whether it is already done (the work is in the recent commits or the shipped build), obsolete (no longer relevant / duplicated / superseded), or should be kept. Be conservative: only say done or obsolete when the evidence is clear. If the facts carry owner_instruction, follow it for this round while staying conservative and citing evidence. Reply with JSON only: {\"verdicts\":[{\"id\":\"<task id>\",\"verdict\":\"done|obsolete|keep\",\"confidence\":0.0-1.0,\"evidence\":\"<one short Korean sentence citing the commit or fact>\"}]}";

const CODE_REVIEW_SYSTEM: &str = "You are a senior engineer reviewing the latest changes of the owner's app. Find real defects only: crashes, wrong logic, data loss, security problems, resource leaks, broken edge cases, missing error handling that users will hit. Ignore style and naming. Reply with JSON only: {\"defects\":[{\"title\":\"<short Korean title>\",\"severity\":\"high|medium|low\",\"file\":\"<path>\",\"line\":<number or null>,\"problem\":\"<Korean: what goes wrong and when>\",\"fix\":\"<Korean: how to fix>\"}]} — empty list if none. At most 5.";

const DISCOVER_SYSTEM: &str = "You scout new product opportunities for a solo developer who ships small mobile and web apps (portfolio given with types, status and revenue). From the sources (GitHub trending repos, Show HN posts, App Store Korea paid/free charts, web signals gathered by a browsing agent, competitor research notes) pick ideas that this owner can realistically build and monetize, preferably reusing their strengths. Avoid copying an existing product 1:1; explain the angle. Reply with JSON only: {\"ideas\":[{\"name\":\"<Korean working title>\",\"problem\":\"<Korean: who has what problem>\",\"angle\":\"<Korean: what we do differently>\",\"platform\":\"ANDROID|IOS|WEB|MACOS|CLI\",\"monetization\":\"<Korean>\",\"effort\":\"S|M|L\",\"sources\":[\"<url or name>\"],\"why_now\":\"<Korean: the signal from the sources>\"}]} — at most 3 ideas.";

const REVIEW_SYSTEM: &str = "You turn low-star app store reviews into concrete improvement tasks for the developer. Group reviews that ask for the same thing. Reply with JSON only: {\"tasks\":[{\"title\":\"<short Korean task title>\",\"why\":\"<Korean: what users said, quote briefly>\",\"action\":\"<Korean: what to change>\"}]} — at most 3 tasks; skip praise, spam and things that are not actionable.";

pub fn log_path(root: &Path) -> PathBuf {
    root.join("monitor").join("autopilot.jsonl")
}

/* 기록 로그 잠금·삭제 (새, 2026-11-20)
 * 변경 전 정책: 기록은 덧붙이기만 했고 지우는 길이 없었다. 보고함 '확인'은 목록에서 숨기는 표시라 기록 자체는 로그에 남았다.
 * 변경 후 정책: 보고함 우클릭 삭제가 로그에서 그 줄을 실제로 지운다. 덧붙이기와 같은 잠금을 써서
 *   자가 관리가 기록을 쓰는 도중의 다시 쓰기로 줄이 사라지지 않게 한다.
 * 변경 이유: 자동정리 기록 삭제 API 추가 (사용자 처리메모 4, 2026-11-20). 앱·웹 같이 적용.
 * 영향 범위: monitor/autopilot.jsonl 뿐. 되돌리기 저널(agent-ops.jsonl)·제안 카드는 건드리지 않는다(xita_undo 는 계속 된다). */
static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn log(root: &Path, entry: Value) {
    use std::io::Write;
    let _g = LOG_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let p = log_path(root);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let mut e = entry;
        e["at"] = json!(xita_domain::store::now_iso());
        let _ = writeln!(f, "{e}");
    }
}

/// 기록 로그에서 `keep` 이 거짓인 줄을 지운다. 지운 줄 수. 읽지 못하는 줄은 지우지 않고 남긴다
pub fn delete_log_entries(root: &Path, keep: impl Fn(&Value) -> bool) -> Result<usize, String> {
    let _g = LOG_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let p = log_path(root);
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("기록을 읽지 못했습니다: {e}")),
    };
    let mut kept = String::new();
    let mut removed = 0;
    for line in text.lines() {
        match serde_json::from_str::<Value>(line) {
            Ok(v) if !keep(&v) => removed += 1,
            _ => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    if removed > 0 {
        xita_domain::store::atomic_write(&p, &kept).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

/// 최근 기록 (새것부터)
pub fn recent(root: &Path, n: usize) -> Vec<Value> {
    let text = std::fs::read_to_string(log_path(root)).unwrap_or_default();
    let mut v: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    v.reverse();
    v.truncate(n);
    v
}

/// journal 을 남기고 쓴다 (되돌리기용 op_id)
fn write(ws: &Workspace, kind: &str, id: &str, doc: Doc, summary: &str) -> Result<String, String> {
    let op = ws.journal(kind, id, summary).map_err(|e| e.to_string())?;
    ws.upsert(kind, id, doc).map_err(|e| e.to_string())?;
    Ok(op.op_id)
}

fn stage(status: &str) -> &'static str {
    match status {
        "IDEA" => "idea",
        "PLAN" => "plan",
        "BUILD" | "REVIEW" => "build",
        _ => "ship",
    }
}

/// 할 일을 옮긴다 (SHIPPED 포함, 근거를 last_note 에)
fn move_task(ws: &Workspace, root: &Path, id: &str, to: &str, why: &str, by: &str) -> Option<String> {
    let mut d = ws.read("change", id).ok()??;
    let from = d.get_str("status").unwrap_or("IDEA").to_ascii_uppercase();
    if from == to || ["SHIPPED", "CANCELLED"].contains(&from.as_str()) {
        return None;
    }
    let name = d.get_str("name").unwrap_or(id).to_string();
    let product = d.get_str("product").map(str::to_string);
    d.set("status", to);
    d.set("stage", stage(to));
    d.set("last_note", format!("[자동 정리] {why}"));
    if to == "SHIPPED" {
        d.set("shipped_at", xita_domain::store::now_iso());
    }
    let op = write(ws, "change", id, d, &format!("자동 정리 {from}→{to}: {name}")).ok()?;
    let _ = ws.record_event(
        "CHANGE_MOVED",
        product.as_deref(),
        Some(id),
        &format!("{name}: {from} → {to} (자동)"),
        Some(why),
    );
    log(
        root,
        json!({"kind": "move", "product": product, "target": id, "name": name, "from": from, "to": to, "reason": why, "by": by, "op_id": op}),
    );
    Some(op)
}

fn num(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// 출시 문서의 대상 빌드: `version_code` 필드 → notes 의 "versionCode N"
fn release_target(d: &Doc) -> Option<u64> {
    if let Some(n) = d.get_u64("version_code") {
        return Some(n);
    }
    let notes = d.get_str("notes").unwrap_or_default();
    let i = notes.find("versionCode")?;
    notes[i + "versionCode".len()..]
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|n| n.parse().ok())
}

fn label_matches(label: &str, local_name: &str) -> bool {
    let l = label.trim().trim_start_matches(['v', 'V']);
    !l.is_empty() && l == local_name.trim().trim_start_matches(['v', 'V'])
}

/// 1. 스토어 기준 출시·제품 버전·출시에 넣은 할 일
fn sync_releases(ws: &Workspace, root: &Path, products: &[Value]) -> usize {
    let mut n = 0;
    let releases = ws.list("release").unwrap_or_default();
    for p in products {
        let Some(pid) = p["id"].as_str() else { continue };
        let Some(prod) = num(&p["store"]["tracks"]["production"]) else { continue };
        let local = num(&p["local"]["version_code"]);
        let local_name = p["local"]["version_name"].as_str().unwrap_or_default();
        for r in
            releases.iter().filter(|r| r.get_str("product") == Some(pid) && r.get_str("status") != Some("RELEASED"))
        {
            let label = r.get_str("version_label").or(r.get_str("name")).unwrap_or_default();
            let shipped = match release_target(r) {
                Some(t) => prod >= t,
                // 대상 빌드를 모르면: 이름이 지금 로컬 버전이고 스토어가 로컬 빌드를 따라잡았을 때
                None => local.is_some_and(|l| prod >= l) && label_matches(label, local_name),
            };
            if !shipped {
                continue;
            }
            let rid = r.id().to_string();
            match xita_domain::records::complete_release(ws, &rid) {
                Ok(w) => {
                    n += 1;
                    let why = format!("Play production 빌드 {prod} 가 이 출시를 포함합니다");
                    log(
                        root,
                        json!({"kind": "release", "product": pid, "target": rid, "name": label, "to": "RELEASED", "reason": why, "by": "store", "op_id": w.op.op_id}),
                    );
                    for cid in
                        r.get_str("change_ids").unwrap_or_default().split(';').filter(|c| !c.is_empty() && *c != "null")
                    {
                        if move_task(ws, root, cid, "SHIPPED", &format!("출시 {label} 에 넣은 할 일 — {why}"), "store")
                            .is_some()
                        {
                            n += 1;
                        }
                    }
                }
                Err(e) => eprintln!("xitad autopilot: release {rid}: {e}"),
            }
        }
        // 제품 버전: 스토어가 로컬 빌드를 따라잡았으면 로컬 버전 이름
        if local.is_some_and(|l| l > 0 && prod >= l)
            && !local_name.is_empty()
            && let Ok(Some(mut d)) = ws.read("product", pid)
            && d.get_str("version") != Some(local_name)
        {
            let before = d.get_str("version").unwrap_or("없음").to_string();
            d.set("version", local_name);
            if let Ok(op) = write(ws, "product", pid, d, &format!("제품 버전 {local_name} (스토어 기준): {pid}"))
            {
                n += 1;
                log(
                    root,
                    json!({"kind": "version", "product": pid, "target": pid, "from": before, "to": local_name,
                    "reason": format!("Play production 빌드 {prod} = 로컬 빌드"), "by": "store", "op_id": op}),
                );
            }
        }
    }
    n
}

fn git_log(dir: &Path) -> Vec<String> {
    std::process::Command::new("git")
        .args([
            "-C",
            &dir.display().to_string(),
            "log",
            "--since=90.days",
            "-n",
            "80",
            "--date=short",
            "--pretty=%h %ad %s",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn extract_json(text: &str) -> Option<Value> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    serde_json::from_str(&text[start..=end]).ok()
}

const OPEN: &[&str] = &["IDEA", "PLAN", "BUILD", "REVIEW", "SHIP_READY", "PAUSED"];
/// AI 끝남·불필요 판정에 넣는 단계. REVIEW·SHIP_READY 는 규칙(`close_finished`)이 맡는다
const JUDGE_STATUSES: &[&str] = &["IDEA", "PLAN", "BUILD"];

/// review 문서가 가리키는 할 일 id: `change` 필드, 없으면 id `{할 일}-r{n}` 에서 떼어 낸다
fn review_change(r: &Doc) -> Option<String> {
    if let Some(c) = r.get_str("change").map(str::trim).filter(|c| !c.is_empty()) {
        return Some(c.to_string());
    }
    let (change, n) = r.id().rsplit_once("-r")?;
    (!change.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| change.to_string())
}

/// review 번호 (`…-r{n}`). 번호가 없으면 0
fn review_seq(id: &str) -> u64 {
    id.rsplit_once("-r").and_then(|(_, n)| n.parse().ok()).unwrap_or(0)
}

/// 작업 결과(review) 문서가 있는 할 일 → 가장 최근 review id. 규칙 정리와 사람 큐 숫자(`build`)가 같은 규칙을 쓴다
pub(super) fn review_index(reviews: &[Doc]) -> std::collections::BTreeMap<String, String> {
    let mut latest: std::collections::BTreeMap<String, (u64, String)> = Default::default();
    for r in reviews {
        let Some(ch) = review_change(r) else { continue };
        let n = review_seq(r.id());
        let e = latest.entry(ch).or_insert((n, r.id().to_string()));
        if n > e.0 {
            *e = (n, r.id().to_string());
        }
    }
    latest.into_iter().map(|(k, (_, id))| (k, id)).collect()
}

/* 에이전트가 마친 할 일은 규칙으로 닫는다 (새, 2026-12-09)
 * 변경 전 정책: REVIEW·SHIP_READY 할 일도 AI 판정(judge_tasks)에 들어갔다. 소유자 할 일(origin=owner)은 끝남 판정이 나도
 *   SHIP_READY 에 머물렀고, 이미 SHIP_READY 면 건너뛰어 에이전트가 xita_work_finish 로 마친 일이 사람 목록에 계속 쌓였다
 *   (2026-12-09 기준 소유자 REVIEW·SHIP_READY 24건 중 22건이 작업 결과(review) 문서가 있는 일).
 * 변경 후 정책: 작업 결과 문서(`{할 일 id}-r{n}`, 필드 change)가 있고 상태가 REVIEW·SHIP_READY 인 할 일은 origin 과 상관없이
 *   SHIPPED 로 닫는다. 모델 판정 없음. 근거(last_note·기록)에 가장 최근 review id 를 담고, by 는 "rule".
 *   같은 move_task 라 저널(되돌리기)·CHANGE_MOVED·monitor/autopilot.jsonl 기록이 그대로 남는다. 한 번에 MAX_MOVES 까지,
 *   남은 것은 다음 정리·바퀴가 닫는다. `only` 가 있으면 그 제품만.
 * 변경 이유: 끝난 작업을 사람이 하나씩 닫지 않게 — 자동 정리 버튼과 자가 관리 매 바퀴가 규칙으로 먼저 닫는다 (사용자 결정 2026-12-09).
 * 영향 범위: REVIEW·SHIP_READY 이면서 review 문서가 있는 change 문서. review 없는 REVIEW·SHIP_READY, 그 밖의 단계는 건드리지 않는다.
 *   부르는 곳: tidy_inner(버튼, AI 판정 앞), run_inner(자가 관리 매 바퀴, 하루 제한과 무관 — 설정으로 꺼 두면 돌지 않는다). */
fn close_finished(ws: &Workspace, root: &Path, only: Option<&str>) -> usize {
    let latest = review_index(&ws.list("review").unwrap_or_default());
    if latest.is_empty() {
        return 0;
    }
    let mut changes = ws.list("change").unwrap_or_default();
    changes.sort_by(|a, b| a.id().cmp(b.id()));
    let mut closed = 0;
    for c in &changes {
        if closed >= MAX_MOVES {
            break;
        }
        if only.is_some_and(|p| c.get_str("product") != Some(p)) {
            continue;
        }
        let status = c.get_str("status").unwrap_or_default().to_ascii_uppercase();
        if status != "REVIEW" && status != "SHIP_READY" {
            continue;
        }
        let Some(rid) = latest.get(c.id()) else { continue };
        let why = format!("에이전트가 마친 작업 결과({rid})가 있어 규칙으로 닫았습니다");
        if move_task(ws, root, c.id(), "SHIPPED", &why, "rule").is_some() {
            closed += 1;
        }
    }
    closed
}

/* 보고함 자동 정리 (새, 2026-11-27 · 함수로 뺌 2026-12-09) — 연결된 할일이 끝났으면(SHIPPED·CANCELLED) 그 보고를 확인(done) 처리한다.
 * 변경 전 정책: tidy 는 할일만 옮기고 보고함은 안 건드려, 처리가 끝나도 보고가 사람 확인을 기다리며 영원히 남았다.
 *   (2026-12-09 전) 이 정리는 수동 정리(tidy)에서만 돌았다.
 * 변경 후 정책: 할일 종료 → 보고 확인은 규칙으로 자동 처리(AI 판정 없음). 수동 정리와 자가 관리 매 바퀴 둘 다 할 일을 옮긴 뒤 부른다.
 * 변경 이유: 이미 적용·처리·종료된 것은 알아서 보고함에서 빼야 제품이 알아서 고도화된다 (소유자 2026-11-27).
 *   규칙 정리(close_finished)가 매 바퀴 할 일을 닫으므로 그 보고도 같은 바퀴에 따라 닫는다 (2026-12-09).
 * 영향 범위: reported 이면서 연결 할일이 끝난 엔트리만. 실패 보고·할일 없는 보고는 건드리지 않는다(보수적). */
fn settle_desk(ws: &Workspace, root: &Path) -> usize {
    let mut desk_done = 0;
    let _ = crate::desk::update(root, |d| {
        let at = xita_domain::store::now_iso();
        let ids: Vec<String> = d
            .advice
            .iter()
            .filter(|(_, e)| e.status == "reported")
            .filter_map(|(id, e)| {
                let ch = e.change.as_deref()?;
                let finished = ws
                    .read("change", ch)
                    .ok()
                    .flatten()
                    .map(|c| matches!(c.get_str("status"), Some("SHIPPED") | Some("CANCELLED")))
                    .unwrap_or(false);
                finished.then(|| id.clone())
            })
            .collect();
        for id in ids {
            if crate::desk::apply(d, &id, None, crate::desk::Step::Done, "autopilot", &at).is_ok() {
                desk_done += 1;
            }
        }
        Ok(())
    });
    desk_done
}

/* 할 일 판정 옵션 (새, 2026-11-19)
 * 변경 전 정책: 판정은 하루에 한 번(같은 목록이면 건너뜀) 정해진 섹션 모델로만 돌았다.
 * 변경 후 정책: 수동 정리는 force 로 그 제한을 건너뛰고, 고른 모델·effort 와 추가 지시를 판정에 싣는다.
 * 변경 이유: 자동정리를 누르면 모델·effort 를 고르고 추가 지시를 줄 수 있게 (사용자 처리메모 1, 2026-11-19).
 * 영향 범위: judge_tasks 를 부르는 두 곳(자동 한 바퀴는 기본값, 수동 정리만 값을 준다). */
#[derive(Default)]
struct JudgeOpts {
    /// 하루 제한·같은 목록 건너뛰기를 무시한다 (수동 정리)
    force: bool,
    provider: String,
    model: String,
    effort: String,
    /// 소유자가 이번 정리에만 더한 지시
    instruction: String,
}

/// 2. AI 판정으로 끝난·불필요한 할 일 정리 (제품마다, 할 일 목록이 바뀌었거나 하루가 지났을 때만)
/* AI 판정 대상 단계 (변경, 2026-12-09)
 * 변경 전 정책: 열린 할 일 전부(IDEA·PLAN·BUILD·REVIEW·SHIP_READY·PAUSED)를 AI 에게 보였다. 소유자 할 일은 끝남이어도
 *   SHIP_READY 로만 옮겼고, 이미 SHIP_READY 면 건너뛰었다.
 * 변경 후 정책: IDEA·PLAN·BUILD 만 판정한다. REVIEW·SHIP_READY 는 규칙(close_finished)이 작업 결과 문서로 닫고,
 *   PAUSED 는 사람이 멈춘 것이라 판정하지 않는다.
 * 변경 이유: 마친 일은 모델 판정 없이 규칙으로, 모델은 진행 전 단계에만 (사용자 결정 2026-12-09).
 * 영향 범위: 자동 한 바퀴·수동 정리의 AI 판정 목록과 그 지문(state.judged). 끝남 판정 대상 단계(done_target)는 그대로. */
async fn judge_tasks(
    st: &Shared,
    products: &[Value],
    min_conf: f64,
    state: &mut Value,
    out: &mut Outbox,
    opts: &JudgeOpts,
) -> (usize, Vec<String>) {
    let ws = &st.ws;
    let root = ws.root().to_path_buf();
    let changes = ws.list("change").unwrap_or_default();
    let (mut moved, mut errors) = (0, Vec::new());
    for p in products.iter().filter(|p| p["archived"] != true) {
        let Some(pid) = p["id"].as_str() else { continue };
        let open: Vec<&Doc> = changes
            .iter()
            .filter(|c| c.get_str("product") == Some(pid))
            .filter(|c| JUDGE_STATUSES.contains(&c.get_str("status").unwrap_or("IDEA").to_ascii_uppercase().as_str()))
            .take(25)
            .collect();
        if open.is_empty() {
            continue;
        }
        let key: String =
            open.iter().map(|c| format!("{}:{};", c.id(), c.get_str("status").unwrap_or_default())).collect();
        let hash = advice::advice_id(Some(pid), &key);
        let last = &state["judged"][pid];
        let recent =
            last["at"].as_u64().is_some_and(|t| super::dates::now_secs().saturating_sub(t) < JUDGE_HOURS * 3600);
        if !opts.force && recent && last["hash"] == hash.as_str() {
            continue;
        }
        let dir = p["repo_path"].as_str().map(PathBuf::from).filter(|d| d.is_dir());
        let commits = dir.as_deref().map(git_log).unwrap_or_default();
        let prod = num(&p["store"]["tracks"]["production"]);
        let local = num(&p["local"]["version_code"]);
        let tasks: Vec<Value> = open
            .iter()
            .map(|c| {
                json!({
                    "id": c.id(), "name": c.get_str("name"), "status": c.get_str("status"),
                    "intent": c.get_str("intent"), "goal": c.get_str("goal"), "acceptance": c.get_str("acceptance"),
                    "last_note": c.get_str("last_note"), "updated_at": c.get_str("updated_at"),
                    "note": xita_domain::work::note(&c.body),
                })
            })
            .collect();
        let facts = json!({
            "product": p["name"], "store_production_build": prod, "local_build": local,
            "local_version": p["local"]["version_name"], "shipped_up_to_local": prod.zip(local).is_some_and(|(a, b)| a >= b),
            "recent_commits": commits, "tasks": tasks,
            "owner_instruction": opts.instruction,
        });
        let reply = match models::ask_section_with(
            &st.home,
            "judge",
            JUDGE_SYSTEM,
            facts.to_string(),
            &opts.provider,
            &opts.model,
            &opts.effort,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{pid}: {e}"));
                // 모델이 없으면 다음 바퀴에 다시 (하루 기다리지 않는다)
                continue;
            }
        };
        let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
        state["judged"][pid] = json!({"at": super::dates::now_secs(), "hash": hash, "by": src});
        let Some(v) = extract_json(body) else {
            errors.push(format!("{pid}: 판정 답을 읽지 못했습니다"));
            continue;
        };
        let ids: BTreeSet<&str> = open.iter().map(|c| c.id()).collect();
        let count = |w: &str| v["verdicts"].as_array().into_iter().flatten().filter(|x| x["verdict"] == w).count();
        log(
            &root,
            json!({"kind": "judge", "product": pid, "target": pid, "to": "", "by": src,
            "reason": format!("할 일 {}개 판정: 끝남 {} · 불필요 {} · 유지 {}", open.len(), count("done"), count("obsolete"), count("keep"))}),
        );
        let shipped = prod.zip(local).is_some_and(|(a, b)| a >= b);
        for vd in v["verdicts"].as_array().into_iter().flatten() {
            if moved >= MAX_MOVES {
                break;
            }
            let (Some(id), Some(verdict)) = (vd["id"].as_str(), vd["verdict"].as_str()) else { continue };
            let conf = vd["confidence"].as_f64().unwrap_or(0.0);
            if !ids.contains(id) || conf < min_conf {
                continue;
            }
            let evidence = vd["evidence"].as_str().unwrap_or("근거 없음");
            let origin = open.iter().find(|c| c.id() == id).and_then(|c| c.get_str("origin"));
            let to = match verdict {
                "done" if shipped => "SHIPPED",
                "done" => done_target(origin),
                "obsolete" if conf >= (min_conf + 0.05).min(0.99) => "CANCELLED",
                _ => continue,
            };
            let why = format!("{evidence} (확신 {:.0}%, {src})", conf * 100.0);
            if out.mv(id, to, &why, "ai") {
                moved += 1;
            }
        }
    }
    (moved, errors)
}

/* 에이전트 기록은 정리도 스스로 닫는다 (변경, 2026-11-28)
 * 변경 전 정책: 끝남 판정은 스토어에 나갔으면 SHIPPED, 아니면 SHIP_READY 로 남겨 사람이 출시를 확인했다.
 * 변경 후 정책: origin 이 owner 가 아닌 할 일(에이전트 자기 기록)은 끝남 판정에서 바로 SHIPPED 로 닫는다.
 *   소유자가 만든 할 일(origin=owner)은 전처럼 SHIP_READY 로 남겨 출시 확인을 맡긴다.
 * 변경 이유: 에이전트 작업이 사람 검토 큐에 쌓이는 것은 무의미 — 앱에는 사람이 직접 진행할 것만 보여야 한다 (소유자 2026-11-28).
 * 영향 범위: 자동정리·수동정리의 끝남 판정 대상 단계. 스토어 출시 근거가 있으면 출처와 무관하게 SHIPPED(전과 같다). */
fn done_target(origin: Option<&str>) -> &'static str {
    if origin == Some("owner") { "SHIP_READY" } else { "SHIPPED" }
}

fn short(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n { format!("{t}…") } else { t }
}

/// 이미 같은 출처로 만든 할 일이 있나
fn has_source(changes: &[Doc], source_key: &str) -> bool {
    changes.iter().any(|c| c.get_str("source_key") == Some(source_key))
}

/// 자동으로 만드는 할 일
struct Proposal<'a> {
    product: &'a str,
    title: &'a str,
    intent: &'a str,
    goal: &'a str,
    source: &'a str,
    key: &'a str,
    /// 외부 이슈에서 온 할 일이면 그 주소 (`source_url`, 가져오기 화면이 '가져옴'으로 본다)
    url: &'a str,
}

/// 할 일을 만들고 그 id 를 돌려준다 (못 만들면 None)
fn new_task(ws: &Workspace, root: &Path, t: Proposal<'_>) -> Option<String> {
    let w = match xita_domain::work::create_change(
        ws,
        xita_domain::work::NewChange {
            product: t.product,
            title: t.title,
            status: None,
            priority: None,
            note: None,
            milestone: None,
            origin: Some("agent"),
        },
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("xitad autopilot: new task: {e}");
            return None;
        }
    };
    let id = w.doc.id().to_string();
    if let Ok(Some(mut d)) = ws.read("change", &id) {
        d.set("intent", t.intent);
        d.set("goal", t.goal);
        d.set("source", t.source);
        d.set("source_key", t.key);
        if !t.url.is_empty() {
            d.set("source_url", t.url);
        }
        let _ = ws.upsert("change", &id, d);
    }
    log(
        root,
        json!({"kind": "new", "product": t.product, "target": id, "name": t.title, "to": "IDEA", "reason": t.intent, "by": t.source, "op_id": w.op.op_id}),
    );
    Some(id)
}

/// 조사원이 돌려주는 결과. 조사원은 workspace 에 쓰지 않고 여기에 담기만 한다 — 정리 담당(`run_inner`)이 모아 한 번에 쓴다
#[derive(Default)]
struct Outbox {
    tasks: Vec<NewTask>,
    moves: Vec<(String, String, String, String)>,
    docs: Vec<(String, String, Doc, String, Value)>,
    errors: Vec<String>,
}

/// 제안된 새 할 일 (소유)
#[derive(Debug, Clone)]
struct NewTask {
    product: String,
    title: String,
    intent: String,
    goal: String,
    source: String,
    key: String,
    url: String,
    extra: Extra,
}

/// 매출 제안에 붙는 것: 종류·영향·예상 효과·볼 지표 (비면 적지 않는다)
#[derive(Debug, Clone, Default)]
struct Extra {
    kind: String,
    impact: String,
    expected: String,
    metric: String,
}

impl Extra {
    /// 모델 답의 한 항목에서. 모르는 종류·영향은 버린다
    fn from_reply(t: &Value) -> Self {
        let s = |k: &str| t[k].as_str().unwrap_or_default().trim().to_string();
        let one_of =
            |k: &str, allowed: &[&str]| Some(s(k)).filter(|v| allowed.contains(&v.as_str())).unwrap_or_default();
        Self {
            kind: one_of("kind", advice::KINDS),
            impact: one_of("impact", &["high", "medium", "low"]),
            expected: s("expected"),
            metric: s("metric"),
        }
    }

    /// 만든 할 일에 적는다 (보고함 카드와 성적표가 읽는다)
    fn write(&self, ws: &Workspace, id: &str) {
        let fields = [
            ("proposal_kind", &self.kind),
            ("proposal_impact", &self.impact),
            ("expected", &self.expected),
            ("metric", &self.metric),
        ];
        if fields.iter().all(|(_, v)| v.is_empty()) {
            return;
        }
        if let Ok(Some(mut d)) = ws.read("change", id) {
            for (k, v) in fields.into_iter().filter(|(_, v)| !v.is_empty()) {
                d.set(k, v.as_str());
            }
            if let Err(e) = ws.upsert("change", id, d) {
                eprintln!("xitad autopilot: {id}: {e}");
            }
        }
    }
}

impl Outbox {
    /// 새 할 일 제안 (언제나 담긴다 — 걸러 내기는 정리 담당이)
    fn task(&mut self, t: Proposal<'_>) -> bool {
        self.task_with(t, Extra::default())
    }

    fn task_with(&mut self, t: Proposal<'_>, extra: Extra) -> bool {
        self.tasks.push(NewTask {
            extra,
            product: t.product.into(),
            title: t.title.into(),
            intent: t.intent.into(),
            goal: t.goal.into(),
            source: t.source.into(),
            key: t.key.into(),
            url: t.url.into(),
        });
        true
    }

    /// 할 일 옮기기 제안 (id, 단계, 근거, 누가)
    fn mv(&mut self, id: &str, to: &str, why: &str, by: &str) -> bool {
        self.moves.push((id.into(), to.into(), why.into(), by.into()));
        true
    }

    /// 문서 쓰기 제안 (종류, id, 문서, journal 요약, 쓴 뒤 남길 기록 — op_id 는 쓸 때 붙는다)
    fn doc(&mut self, kind: &str, id: &str, d: Doc, summary: &str, entry: Value) {
        self.docs.push((kind.into(), id.into(), d, summary.into(), entry));
    }
}

/// 3. 별점 3 이하 새 리뷰 → 할 일 제안
async fn review_tasks(
    st: &Shared,
    products: &[Value],
    state: &mut Value,
    budget: &mut usize,
    out: &mut Outbox,
) -> Vec<String> {
    let ws = &st.ws;
    let mut errors = Vec::new();
    for p in products.iter().filter(|p| p["archived"] != true) {
        let Some(pid) = p["id"].as_str() else { continue };
        let fresh: Vec<&Value> = p["reviews"]["recent"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["stars"].as_u64().is_some_and(|s| s <= 3))
            .filter(|r| r["text"].as_str().is_some_and(|t| t.trim().chars().count() >= 8))
            .filter(|r| {
                let k = advice::advice_id(Some(pid), &format!("{}{}", r["date"], r["text"]));
                state["seen_reviews"][&k].is_null()
            })
            .collect();
        if fresh.is_empty() || *budget == 0 {
            continue;
        }
        for r in &fresh {
            let k = advice::advice_id(Some(pid), &format!("{}{}", r["date"], r["text"]));
            state["seen_reviews"][&k] = json!(true);
        }
        let changes = ws.list("change").unwrap_or_default();
        let facts = json!({"product": p["name"], "reviews": fresh});
        let tasks = match models::ask_section(&st.home, "reviews", REVIEW_SYSTEM, facts.to_string()).await {
            Ok(reply) => {
                let body = reply.split_once('\n').map_or(reply.as_str(), |(_, b)| b).to_string();
                extract_json(&body).and_then(|v| v["tasks"].as_array().cloned()).unwrap_or_default()
            }
            Err(e) => {
                errors.push(format!("{pid} 리뷰: {e}"));
                // 모델이 없으면 리뷰 하나를 그대로 할 일로
                fresh
                    .iter()
                    .take(1)
                    .map(|r| {
                        let t = r["text"].as_str().unwrap_or_default();
                        json!({"title": format!("리뷰 대응: {}", short(t, 40)), "why": format!("★{} {}", r["stars"], short(t, 300)), "action": "리뷰 내용을 확인하고 고칠 점을 정한다"})
                    })
                    .collect()
            }
        };
        for t in tasks.iter().take(3) {
            if *budget == 0 {
                break;
            }
            let Some(title) = t["title"].as_str().filter(|s| !s.trim().is_empty()) else { continue };
            let key = format!("review:{}", advice::advice_id(Some(pid), title));
            if has_source(&changes, &key) {
                continue;
            }
            if out.task(Proposal {
                product: pid,
                title,
                intent: t["why"].as_str().unwrap_or_default(),
                goal: t["action"].as_str().unwrap_or_default(),
                source: "autopilot:review",
                key: &key,
                url: "",
            }) {
                *budget -= 1;
            }
        }
    }
    errors
}

/* 4. 효과 큰 조언 → 할 일 (조언마다 한 번, 숨긴 조언은 빼고)
 * 변경 전 정책: 숨긴(`dismissed`) 조언만 뺐다. 만든 뒤에도 조언이 보여 화면에서 다시 '할 일로' 하면 같은 할 일이 두 번 생길 수 있었다.
 * 변경 후 정책: 후보는 `advice::visible` 이라 보고함에서 삭제·할 일·처리 줄·보고·확인·기한 전 '나중에' 인 조언도 빠진다.
 *   만든 할 일은 `run_inner` 가 보고함에 todo(change=할 일 id)로 남긴다 (`desk::record_auto_todo`).
 * 변경 이유: 보고함과 자가 관리가 같은 조언으로 할 일을 두 번 만들지 않게 (소유자 2026-11-13).
 * 영향 범위: 자가 관리의 조언→할 일 후보와 desk.json.
 */
fn advice_tasks(ws: &Workspace, state: &Value, budget: &mut usize, out: &mut Outbox) -> usize {
    let root = ws.root().to_path_buf();
    let Some(report) = advice::visible(&root) else { return 0 };
    let changes = ws.list("change").unwrap_or_default();
    let known: BTreeSet<String> = ws.list("product").unwrap_or_default().iter().map(|p| p.id().to_string()).collect();
    let mut n = 0;
    for a in report["advice"].as_array().into_iter().flatten() {
        if *budget == 0 {
            break;
        }
        let (Some(id), Some(pid), Some(title)) = (a["id"].as_str(), a["product"].as_str(), a["title"].as_str()) else {
            continue;
        };
        if a["impact"] != "high" || !known.contains(pid) || !state["dismissed"][id].is_null() {
            continue;
        }
        if a["kind"] == "work" || !advice::KINDS.contains(&a["kind"].as_str().unwrap_or_default()) {
            continue;
        }
        let key = format!("advice:{id}");
        if has_source(&changes, &key) {
            continue;
        }
        if out.task(Proposal {
            product: pid,
            title,
            intent: a["why"].as_str().unwrap_or_default(),
            goal: a["action"].as_str().unwrap_or_default(),
            source: "autopilot:advice",
            key: &key,
            url: "",
        }) {
            *budget -= 1;
            n += 1;
        }
    }
    n
}

// ---- 품질 · 경쟁 앱 ---------------------------------------------------------------

/// 경쟁 앱 조사 간격
const RESEARCH_DAYS: u64 = 7;
/// 코드 리뷰에 보내는 변경분 상한 (글자)
const DIFF_CHARS: usize = 24_000;

fn days_since(v: &Value) -> Option<u64> {
    v.as_u64().map(|t| super::dates::now_secs().saturating_sub(t) / 86_400)
}

/// 5a. Play 바이탈의 크래시·ANR 이슈 → 할 일 (이슈마다 한 번)
fn crash_tasks(ws: &Workspace, products: &[Value], budget: &mut usize, out: &mut Outbox) -> usize {
    let changes = ws.list("change").unwrap_or_default();
    let mut n = 0;
    for p in products.iter().filter(|p| p["archived"] != true) {
        let Some(pid) = p["id"].as_str() else { continue };
        let mut issues: Vec<&Value> = p["vitals"]["issues"].as_array().into_iter().flatten().collect();
        issues.sort_by_key(|i| std::cmp::Reverse(i["reports"].as_u64().unwrap_or(0)));
        for i in issues.into_iter().take(2) {
            if *budget == 0 {
                return n;
            }
            let cause = i["cause"].as_str().unwrap_or("알 수 없는 오류");
            let location = i["location"].as_str().unwrap_or_default();
            let key = format!("quality:crash:{}", advice::advice_id(Some(pid), &format!("{cause}{location}")));
            if has_source(&changes, &key) {
                continue;
            }
            let title = format!("크래시 수정: {}", short(cause, 50));
            let intent = format!(
                "Play 바이탈 보고 {}건 · 사용자 {}명{}",
                i["reports"].as_u64().unwrap_or(0),
                i["users"].as_u64().unwrap_or(0),
                if location.is_empty() { String::new() } else { format!(" · 위치 {location}") }
            );
            let goal = "원인을 찾아 고치고, 다음 배포 뒤 바이탈에서 이 이슈가 줄었는지 확인한다";
            if out.task(Proposal {
                product: pid,
                title: &title,
                intent: &intent,
                goal,
                source: "autopilot:quality",
                key: &key,
                url: "",
            }) {
                *budget -= 1;
                n += 1;
            }
        }
    }
    n
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// 리뷰할 변경분: 지난번 리뷰한 커밋부터(없으면 최근 14일), 잠금 파일·바이너리·빌드 산출물은 뺀다
fn review_diff(dir: &Path, since: Option<&str>) -> Option<(String, String)> {
    let head = git(dir, &["rev-parse", "--short", "HEAD"])?.trim().to_string();
    let excludes = [
        ":(exclude)*.lock",
        ":(exclude)*lock.json",
        ":(exclude)*.png",
        ":(exclude)*.jpg",
        ":(exclude)*.svg",
        ":(exclude)**/build/**",
        ":(exclude)**/dist/**",
    ];
    let mut args: Vec<String> = match since.filter(|s| git(dir, &["cat-file", "-e", s]).is_some()) {
        Some(base) => vec!["diff".into(), format!("{base}..HEAD")],
        None => {
            let base = git(dir, &["rev-list", "-1", "--before=14.days", "HEAD"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())?;
            vec!["diff".into(), format!("{base}..HEAD")]
        }
    };
    args.extend(["--unified=3".to_string(), "--".to_string(), ".".to_string()]);
    args.extend(excludes.iter().map(|s| s.to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let diff = git(dir, &refs)?;
    if diff.trim().is_empty() {
        return None;
    }
    let diff: String = diff.chars().take(DIFF_CHARS).collect();
    Some((head, diff))
}

/// 5b. 새 커밋이 있으면 변경분을 AI 가 코드 리뷰 → 결함(높음·중간) 할 일
async fn code_review(
    st: &Shared,
    products: &[Value],
    state: &mut Value,
    budget: &mut usize,
    out: &mut Outbox,
) -> (usize, Vec<String>) {
    let ws = &st.ws;
    let root = ws.root().to_path_buf();
    let (mut n, mut errors) = (0, Vec::new());
    for p in products.iter().filter(|p| p["archived"] != true) {
        if *budget == 0 {
            break;
        }
        let Some(pid) = p["id"].as_str() else { continue };
        // 앱 폴더가 큰 저장소의 하위 폴더일 수 있다 (git 에 묻는다)
        let Some(dir) = p["repo_path"]
            .as_str()
            .map(PathBuf::from)
            .filter(|d| d.is_dir() && git(d, &["rev-parse", "--git-dir"]).is_some())
        else {
            continue;
        };
        let last = state["reviewed"][pid].clone();
        if days_since(&last["at"]).is_some_and(|d| d < 1) {
            continue;
        }
        let Some(head) = git(&dir, &["rev-parse", "--short", "HEAD"]).map(|h| h.trim().to_string()) else { continue };
        if last["head"] == head.as_str() {
            continue;
        }
        let since = last["head"].as_str().map(str::to_string);
        let d2 = dir.clone();
        let Ok(Some((head, diff))) = tokio::task::spawn_blocking(move || review_diff(&d2, since.as_deref())).await
        else {
            state["reviewed"][pid] = json!({"at": super::dates::now_secs(), "head": head});
            continue;
        };
        let facts = json!({"product": p["name"], "app_type": p["app_type"], "diff": diff});
        let reply = match models::ask_section(&st.home, "code_review", CODE_REVIEW_SYSTEM, facts.to_string()).await {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{pid} 코드 리뷰: {e}"));
                continue;
            }
        };
        state["reviewed"][pid] = json!({"at": super::dates::now_secs(), "head": head});
        let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
        let defects: Vec<Value> = extract_json(body).and_then(|v| v["defects"].as_array().cloned()).unwrap_or_default();
        let count = |sev: &str| defects.iter().filter(|d| d["severity"] == sev).count();
        log(
            &root,
            json!({"kind": "review", "product": pid, "target": head, "to": "", "by": src,
            "reason": format!("코드 리뷰 ({}까지): 결함 높음 {} · 중간 {} · 낮음 {}", head, count("high"), count("medium"), count("low"))}),
        );
        let changes = ws.list("change").unwrap_or_default();
        for d in defects.iter().filter(|d| d["severity"] == "high" || d["severity"] == "medium").take(3) {
            if *budget == 0 {
                break;
            }
            let Some(title) = d["title"].as_str().filter(|t| !t.trim().is_empty()) else { continue };
            let file = d["file"].as_str().unwrap_or_default();
            let key = format!("quality:review:{}", advice::advice_id(Some(pid), &format!("{title}{file}")));
            if has_source(&changes, &key) {
                continue;
            }
            let at = match d["line"].as_u64() {
                Some(l) => format!("{file}:{l}"),
                None => file.to_string(),
            };
            let intent = format!(
                "[{}] {} — {at} (커밋 {head} 리뷰)",
                d["severity"].as_str().unwrap_or(""),
                d["problem"].as_str().unwrap_or_default()
            );
            if out.task(Proposal {
                product: pid,
                title: &format!("결함: {title}"),
                intent: &intent,
                goal: d["fix"].as_str().unwrap_or_default(),
                source: "autopilot:quality",
                key: &key,
                url: "",
            }) {
                *budget -= 1;
                n += 1;
            }
        }
    }
    (n, errors)
}

/* 이슈 정리 (새)
 * 변경 전 정책: GitHub·Linear 이슈는 제품 화면에서 직접 골라 할 일로 가져오기만 했다. 자가 관리는 이슈를 보지 않았다.
 * 변경 후 정책: 제품마다 연결된 GitHub 저장소(토큰 없으면 공개 저장소만)와 Linear 프로젝트의 열린 이슈를 읽는다.
 *   이슈 목록이 바뀌었고 마지막 정리 뒤 하루가 지났으면 AI(섹션 `issues`)가 중복 묶음·오래된 이슈·우선순위를 정리해 인사이트로 남기고,
 *   아직 할 일이 아닌 중요한 이슈를 할 일로 제안한다(이슈 주소를 `source_url` 로 달아 가져오기 화면에서 '가져옴'이 된다).
 *   GitHub·Linear 에는 아무것도 쓰지 않는다 (라벨·댓글·닫기 없음).
 * 변경 이유: 회사 프로젝트처럼 이슈가 많은 곳 대비 (소유자 요청 2026-11-03).
 * 영향 범위: 이슈가 있는 제품의 할 일 제안·인사이트, monitor/state.json `issues_seen` (제품 → 이슈 목록 지문·시각). */
const ISSUES_HOURS: u64 = 24;
const ISSUES_MAX: usize = 80;
const ISSUES_SYSTEM: &str = "You organize the open issues of the owner's product from its issue trackers (GitHub Issues, Linear). It may be a company project with many contributors. Group issues that report the same problem, flag stale issues (old, vague or likely obsolete), and rank what matters most for users and the business. Then pick at most 3 important issues that are not already tracked (existing tasks are given with their source urls) and turn them into concrete tasks. Never invent issues; refer to them only by their key. Reply with JSON only: {\"summary\":\"<Korean, 2-4 sentences>\",\"duplicates\":[{\"keys\":[\"#12\",\"ENG-3\"],\"reason\":\"<Korean>\"}],\"stale\":[{\"key\":\"#5\",\"reason\":\"<Korean>\"}],\"priorities\":[{\"key\":\"#7\",\"priority\":\"high|medium|low\",\"why\":\"<Korean>\"}],\"tasks\":[{\"key\":\"#7\",\"title\":\"<short Korean task title>\",\"why\":\"<Korean>\",\"action\":\"<Korean>\"}]}";

/// 이슈 목록 지문 (열쇠·제목·상태가 같으면 같다)
pub fn issues_hash(issues: &[Value]) -> String {
    let mut rows: Vec<String> = issues
        .iter()
        .map(|i| {
            format!(
                "{}|{}|{}",
                i["key"].as_str().unwrap_or_default(),
                i["title"].as_str().unwrap_or_default(),
                i["state"]
            )
        })
        .collect();
    rows.sort();
    docs_hash(&rows.join("\n"))
}

/// 인사이트 본문의 목록 한 칸 (이슈 열쇠 → 제목·주소)
fn issue_line(issues: &[Value], key: &str, note: &str) -> String {
    match issues.iter().find(|i| i["key"] == key) {
        Some(i) => format!(
            "- [{key}]({}) {} — {note}\n",
            i["url"].as_str().unwrap_or_default(),
            i["title"].as_str().unwrap_or_default()
        ),
        None => format!("- {key} — {note}\n"),
    }
}

async fn issue_tasks(
    st: &Shared,
    products: &[Value],
    state: &mut Value,
    budget: &mut usize,
    out: &mut Outbox,
) -> (usize, Vec<String>) {
    use super::integrations as ig;
    let http = &st.portfolio.http;
    let gh_token = ig::token(&st.home, "github").map(|(t, _)| t);
    let linear_key = ig::token(&st.home, "linear").map(|(t, _)| t);
    let mut linear_projects: Option<Vec<(String, String)>> = None;
    let (mut n, mut errors) = (0, Vec::new());
    for p in products.iter().filter(|p| p["archived"] != true) {
        if *budget == 0 {
            break;
        }
        let Some(pid) = p["id"].as_str() else { continue };
        let Ok(Some(doc)) = st.ws.read("product", pid) else { continue };
        let name = p["name"].as_str().unwrap_or(pid).to_string();
        let mut issues: Vec<Value> = Vec::new();
        let mut sources: Vec<String> = Vec::new();
        if let Some(slug) = ig::product_repo(&doc) {
            match ig::github_issues(http, gh_token.as_deref(), &slug).await {
                Ok(list) => {
                    if !list.is_empty() {
                        sources.push(format!("GitHub {slug}"));
                    }
                    issues.extend(list.into_iter().map(|mut i| {
                        i["tracker"] = json!("github");
                        i
                    }));
                }
                // 토큰이 없으면 비공개 저장소는 못 읽는 게 정상이라 조용히 넘긴다
                Err(e) if gh_token.is_some() => errors.push(format!("{pid} GitHub 이슈: {e}")),
                Err(_) => {}
            }
        }
        if let Some(key) = &linear_key {
            if linear_projects.is_none() {
                match ig::linear_projects(http, key).await {
                    Ok(ps) => linear_projects = Some(ps),
                    Err(e) => {
                        errors.push(format!("Linear 프로젝트: {e}"));
                        linear_projects = Some(Vec::new());
                    }
                }
            }
            let field = doc.get_str("linear_project").map(str::to_string);
            if let Some(proj) =
                ig::match_project(linear_projects.as_deref().unwrap_or_default(), field.as_deref(), &name)
            {
                match ig::linear_issues(http, key, &proj.0).await {
                    Ok(list) => {
                        if !list.is_empty() {
                            sources.push(format!("Linear {}", proj.1));
                        }
                        issues.extend(list.into_iter().map(|mut i| {
                            i["tracker"] = json!("linear");
                            i
                        }));
                    }
                    Err(e) => errors.push(format!("{pid} Linear 이슈: {e}")),
                }
            }
        }
        if issues.is_empty() {
            continue;
        }
        let hash = issues_hash(&issues);
        let last = state["issues_seen"][pid].clone();
        let recent =
            last["at"].as_u64().is_some_and(|t| super::dates::now_secs().saturating_sub(t) < ISSUES_HOURS * 3600);
        if last["hash"] == hash.as_str() || recent {
            continue;
        }
        let changes = st.ws.list("change").unwrap_or_default();
        let tracked: Vec<Value> = changes
            .iter()
            .filter(|c| c.get_str("product") == Some(pid))
            .filter(|c| OPEN.contains(&c.get_str("status").unwrap_or("IDEA").to_ascii_uppercase().as_str()))
            .map(|c| json!({"title": c.get_str("name"), "source_url": c.get_str("source_url")}))
            .collect();
        let shown: Vec<Value> = issues
            .iter()
            .take(ISSUES_MAX)
            .map(|i| {
                json!({"key": i["key"], "tracker": i["tracker"], "title": i["title"], "labels": i["labels"],
                       "created_at": i["created_at"], "state": i["state"], "url": i["url"],
                       "body": i["body"].as_str().map(|b| short(b, 300))})
            })
            .collect();
        let facts = json!({"product": name, "open_issues": issues.len(), "issues": shown, "existing_tasks": tracked});
        let reply = match models::ask_section(&st.home, "issues", ISSUES_SYSTEM, facts.to_string()).await {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{pid} 이슈 정리: {e}"));
                continue;
            }
        };
        state["issues_seen"][pid] = json!({"hash": hash, "at": super::dates::now_secs()});
        let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
        let Some(v) = extract_json(body) else {
            errors.push(format!("{pid} 이슈 정리: 답을 읽지 못했습니다"));
            continue;
        };
        let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        let dups: String = list("duplicates")
            .iter()
            .map(|d| {
                let keys: Vec<&str> = d["keys"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                format!("- {} — {}\n", keys.join(", "), d["reason"].as_str().unwrap_or_default())
            })
            .collect();
        let stale: String = list("stale")
            .iter()
            .map(|d| {
                issue_line(&issues, d["key"].as_str().unwrap_or_default(), d["reason"].as_str().unwrap_or_default())
            })
            .collect();
        let prio: String = list("priorities")
            .iter()
            .map(|d| {
                let note =
                    format!("[{}] {}", d["priority"].as_str().unwrap_or("?"), d["why"].as_str().unwrap_or_default());
                issue_line(&issues, d["key"].as_str().unwrap_or_default(), &note)
            })
            .collect();
        let section =
            |title: &str, body: &str| if body.is_empty() { String::new() } else { format!("\n\n## {title}\n\n{body}") };
        let date = xita_domain::store::now_iso().chars().take(10).collect::<String>();
        let iid = format!("{pid}-i-issues-{date}");
        let mut d = Doc::default();
        d.set("product", pid);
        d.set("name", format!("이슈 정리 {date}"));
        d.set("kind", "SECONDARY");
        d.set("status", "OPEN");
        d.set("source", "autopilot:issues");
        d.body = format!(
            "# 이슈 정리 {date}\n\n{summary}\n\n열린 이슈 {count}개 ({srcs}){prio}{dups}{stale}\n분석: {src} · 이슈에는 아무것도 쓰지 않았습니다\n",
            summary = v["summary"].as_str().unwrap_or_default(),
            count = issues.len(),
            srcs = sources.join(", "),
            prio = section("우선순위", &prio),
            dups = section("중복으로 보이는 것", &dups),
            stale = section("오래됐거나 정리할 것", &stale),
        );
        out.doc(
            "insight",
            &iid,
            d,
            &format!("이슈 정리: {pid}"),
            json!({"kind": "issues", "product": pid, "target": iid,
            "name": format!("열린 이슈 {}개 정리", issues.len()),
            "to": "", "by": src, "reason": short(v["summary"].as_str().unwrap_or_default(), 160)}),
        );
        for t in list("tasks").iter().take(3) {
            if *budget == 0 {
                break;
            }
            let Some(title) = t["title"].as_str().filter(|s| !s.trim().is_empty()) else { continue };
            let Some(issue) = issues.iter().find(|i| i["key"] == t["key"]) else { continue };
            let url = issue["url"].as_str().unwrap_or_default();
            if url.is_empty() || changes.iter().any(|c| c.get_str("source_url") == Some(url)) {
                continue;
            }
            let key = format!("issue:{url}");
            let why = format!(
                "{} ({} {})",
                t["why"].as_str().unwrap_or_default(),
                t["key"].as_str().unwrap_or_default(),
                url
            );
            if out.task(Proposal {
                product: pid,
                title,
                intent: &why,
                goal: t["action"].as_str().unwrap_or_default(),
                source: "autopilot:issues",
                key: &key,
                url,
            }) {
                *budget -= 1;
                n += 1;
            }
        }
    }
    (n, errors)
}

/// Play 상세 페이지에서 읽은 것
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Listing {
    pub package: String,
    pub title: String,
    pub description: String,
    pub rating: Option<f64>,
    pub reviews: Option<String>,
    pub downloads: Option<String>,
    pub ads: bool,
    pub in_app: bool,
}

fn between<'a>(t: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = t.find(start)? + start.len();
    let j = t[i..].find(end)? + i;
    Some(&t[i..j])
}

fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let text = out
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Play 상세 HTML → 목록 정보 (한국어 페이지 기준)
pub fn parse_listing(package: &str, html: &str) -> Option<Listing> {
    let title = between(html, "property=\"og:title\" content=\"", "\"")?
        .trim_end_matches(" - Google Play 앱")
        .trim()
        .to_string();
    let description = between(html, "data-g-id=\"description\"", "</div>")
        .map(|d| strip_tags(d.split_once('>').map_or(d, |(_, r)| r)))
        .or_else(|| between(html, "property=\"og:description\" content=\"", "\"").map(strip_tags))
        .unwrap_or_default();
    let rating = between(html, "만점에 ", "개").and_then(|r| r.trim().parse().ok());
    let reviews = between(html, "리뷰 ", "개").filter(|r| r.len() < 16).map(str::to_string);
    let downloads = html.find(">다운로드<").and_then(|i| {
        let head = &html[..i];
        let j = head.rfind("</div>")?;
        let k = head[..j].rfind('>')?;
        Some(head[k + 1..j].to_string()).filter(|s| s.len() < 16)
    });
    Some(Listing {
        package: package.to_string(),
        title,
        description: description.chars().take(1500).collect(),
        rating,
        reviews,
        downloads,
        ads: html.contains(">광고 포함<"),
        in_app: html.contains(">인앱 구매<"),
    })
}

/// 검색 결과의 앱 id (나온 순서, 겹침 제거)
pub fn parse_search(html: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in html.split("/store/apps/details?id=").skip(1) {
        let id: String = part.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_').collect();
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

async fn fetch(http: &reqwest::Client, url: &str) -> Option<String> {
    let r = http
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)")
        .header("Accept-Language", "ko-KR,ko;q=0.9")
        .send()
        .await
        .ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.text().await.ok()
}

async fn listing(http: &reqwest::Client, pkg: &str) -> Option<Listing> {
    let html = fetch(http, &format!("https://play.google.com/store/apps/details?id={pkg}&hl=ko&gl=KR")).await?;
    parse_listing(pkg, &html)
}

/// 같은 개발자 앱은 경쟁 앱이 아니다 (패키지 앞 두 조각이 같으면)
fn same_developer(a: &str, b: &str) -> bool {
    let head = |s: &str| s.split('.').take(2).collect::<Vec<_>>().join(".");
    head(a) == head(b)
}

/// 경쟁·새 제품 조사 방식 판 (2: 문서 기반 성격 + 여러 플랫폼 + Aside). 바뀌면 주 1회 간격과 상관없이 다시 조사한다
const SCOUT_VERSION: u64 = 2;
/// 경쟁 조사 한 바퀴에 보는 제품 수 (Aside 조사가 제품마다 몇 분 걸린다). 오래 안 본 제품부터
const RESEARCH_PER_RUN: usize = 3;
/// Aside 조사 한 번의 상한 (초)
const ASIDE_SECS: u64 = 900;
/// 제품 문서에서 읽는 양 (글자)
const DOC_CHARS: usize = 4_000;
const DOCS_TOTAL: usize = 14_000;

const PROFILE_SYSTEM: &str = "You read a product's own documents (README, specs, planning notes, store text) and describe what the product really is, so competitors can be found by what they do, not by their name. Reply with JSON only: {\"category\":\"<Korean, e.g. 화면 미러링 수신 앱>\",\"job\":\"<Korean: the job users hire it for>\",\"users\":\"<Korean: who>\",\"features\":[\"<Korean>\"],\"differentiators\":[\"<Korean>\"],\"platforms\":[\"android|ios|mac|web|windows\"],\"queries\":{\"android\":[\"...\"],\"ios\":[\"...\"],\"mac\":[\"...\"],\"web\":[\"...\"]},\"known_competitors\":[\"<names you are sure of>\"]}. platforms = every platform where people look for this kind of product (including ones we do not ship yet). queries = 2-3 store search terms per platform that describe the function (Korean for android/ios when the product targets Korea, English otherwise; e.g. 'screen mirroring receiver'), never our own brand name.";

const RESEARCH_SYSTEM: &str = "You are a product strategist. You get our product (profile from its documents, store text) and competitor candidates found on several platforms (Google Play, App Store, Mac App Store, the web via a browsing agent), each with a ref like \"c3\". First drop candidates that do not do the same job for the same users. Then compare: features users expect, pricing and monetization, store messaging, ratings and complaints, platforms we are missing. Propose only things that fit our product. Reply with JSON only: {\"summary\":\"<Korean, 3-6 sentences: how we compare across platforms>\",\"relevant\":[\"<refs of the candidates you kept, e.g. c1>\"],\"tasks\":[{\"title\":\"<short Korean task title>\",\"why\":\"<Korean: which competitor on which platform does what, numbers>\",\"action\":\"<Korean: what to build or change>\",\"from\":\"<competitor name (platform)>\",\"kind\":\"marketing|store|pricing|revenue|feature\",\"impact\":\"high|medium|low (effect on revenue for a solo developer, honest about effort)\",\"expected\":\"<Korean: which number should move and why>\",\"metric\":\"<Korean: the number to watch>\"}]} — at most 3 tasks, the ones most likely to earn money first. Prefer changes that fit the current app over new platforms.";

/// 한 파일 읽기 (상한까지)
fn read_doc(path: &Path) -> Option<String> {
    let t = std::fs::read_to_string(path).ok()?;
    (!t.trim().is_empty()).then(|| t.chars().take(DOC_CHARS).collect())
}

fn md_files(dir: &Path, limit: usize) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md") && p.is_file())
        .collect();
    v.sort();
    v.truncate(limit);
    v
}

/// workspace 에서 이 제품에 붙은 문서 (이름, 본문). 기획서·옮겨 온 스펙 등. 등록정보는 Play 설명을 따로 읽으므로 뺀다
/* 마케팅 콘텐츠 제외 (변경, 2026-12-24)
 * 변경 전 정책: 제품에 붙은 artifact 는 등록정보만 빼고 모두 경쟁 조사의 제품 프로필 입력이었다.
 * 변경 후 정책: 마케팅 콘텐츠(kind marketing)도 뺀다. 마케팅 브리프는 제품 설명이라 그대로 넣는다.
 * 변경 이유: 홍보 글은 제품이 무엇인지가 아니라 홍보 문장이고, 쌓이면 문서 예산(DOCS_TOTAL)을 차지한다.
 * 영향 범위: 경쟁 조사의 제품 프로필 입력 문서 목록. */
fn workspace_docs(ws: &Workspace, pid: &str) -> Vec<(String, String)> {
    let skipped = [xita_domain::listing::KIND, xita_domain::marketing::KIND];
    ws.list("artifact")
        .unwrap_or_default()
        .into_iter()
        .filter(|d| d.get_str("product") == Some(pid) && !d.get_str("kind").is_some_and(|k| skipped.contains(&k)))
        .map(|d| (d.get_str("name").unwrap_or(d.id()).to_string(), d.body.clone()))
        .collect()
}

/*
 * 변경 전 정책: 제품 기획서를 앱 폴더 위의 `planner/specs` 폴더에서 파일 이름으로 찾아 직접 읽었다.
 * 변경 후 정책: workspace 문서(artifact, `product` 가 이 제품)를 읽는다. 기획서는 2026-10-16 에 이미 workspace 로 옮겨졌다.
 * 변경 이유: planner 폴더를 없애도 제품 조사가 그대로 돌게 (포트폴리오 도구 이식, 2026-11-06).
 * 영향 범위: 경쟁 제품 조사의 제품 성격 정리. 문서 내용이 바뀌는 셈이라 제품 성격을 한 번 다시 정리할 수 있다.
 */
/// 제품의 성격을 알 수 있는 문서: workspace 제품 문서 · workspace 문서 · 저장소 README·docs · (이름이 같은) 위 폴더 README·docs
pub fn product_docs(ws_body: &str, ws_docs: &[(String, String)], p: &Value) -> String {
    let mut parts: Vec<(String, String)> = Vec::new();
    if !ws_body.trim().is_empty() {
        parts.push(("xita 제품 문서".into(), ws_body.chars().take(DOC_CHARS).collect()));
    }
    for (name, body) in ws_docs {
        if !body.trim().is_empty() {
            parts.push((format!("xita 문서: {name}"), body.chars().take(DOC_CHARS).collect()));
        }
    }
    let names: Vec<String> = [p["id"].as_str(), p["name"].as_str()]
        .into_iter()
        .flatten()
        .map(|s| s.to_lowercase().replace(' ', ""))
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(dir) = p["repo_path"].as_str().map(PathBuf::from).filter(|d| d.is_dir()) {
        let mut roots = vec![dir.clone()];
        // SampleApp/AndroidApp 처럼 앱 폴더 위에 제품 폴더가 있으면 거기 문서도
        if let Some(up) = dir.parent()
            && up.file_name().is_some_and(|n| names.contains(&n.to_string_lossy().to_lowercase().replace(' ', "")))
        {
            roots.push(up.to_path_buf());
        }
        for r in roots {
            for f in ["README.md", "readme.md", "README"] {
                if let Some(t) = read_doc(&r.join(f)) {
                    parts.push((r.join(f).display().to_string(), t));
                    break;
                }
            }
            for f in md_files(&r.join("docs"), 4) {
                if let Some(t) = read_doc(&f) {
                    parts.push((f.display().to_string(), t));
                }
            }
        }
    }
    let mut out = String::new();
    for (name, text) in parts {
        if out.len() >= DOCS_TOTAL {
            break;
        }
        out.push_str(&format!("=== {name}\n{text}\n\n"));
    }
    out.chars().take(DOCS_TOTAL).collect()
}

fn docs_hash(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    format!("{:x}", h.finish())
}

/// 우리 제품이 나가는 플랫폼 (구성 요소의 종류)
fn our_platforms(p: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let types =
        std::iter::once(&p["app_type"]).chain(p["components"].as_array().into_iter().flatten().map(|c| &c["app_type"]));
    for t in types.filter_map(Value::as_str) {
        let k = match t.to_uppercase().as_str() {
            "ANDROID" => "android",
            "IOS" => "ios",
            "MACOS" | "MAC" => "mac",
            "WEB" => "web",
            _ => continue,
        };
        if !out.iter().any(|x| x == k) {
            out.push(k.into());
        }
    }
    out
}

/// App Store 검색 한 줄 (iTunes Search API)
pub fn parse_itunes(v: &Value, platform: &str) -> Vec<Value> {
    v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            json!({"platform": platform, "source": "app_store", "name": r["trackName"], "id": r["bundleId"], "seller": r["sellerName"],
                "url": r["trackViewUrl"], "rating": r["averageUserRating"].as_f64().map(|x| (x * 10.0).round() / 10.0),
                "reviews": r["userRatingCount"], "price": r["formattedPrice"], "genre": r["primaryGenreName"],
                "description": short(r["description"].as_str().unwrap_or_default(), 1200)})
        })
        .collect()
}

async fn itunes(http: &reqwest::Client, term: &str, entity: &str) -> Vec<Value> {
    let url = format!("https://itunes.apple.com/search?term={}&entity={entity}&country=kr&limit=6", urlencode(term));
    let platform = if entity == "macSoftware" { "mac" } else { "ios" };
    match http.get(&url).send().await {
        Ok(r) => r.json::<Value>().await.map(|v| parse_itunes(&v, platform)).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// 문서 → 제품 성격 (문서가 바뀌었을 때만 다시 묻는다)
async fn profile(
    st: &Shared,
    pid: &str,
    docs: &str,
    ours: Option<&Listing>,
    state: &mut Value,
) -> Result<(Value, String), String> {
    let hash = docs_hash(docs);
    let cached = &state["profiles"][pid];
    if cached["hash"] == hash.as_str() && cached["profile"].is_object() {
        return Ok((cached["profile"].clone(), cached["by"].as_str().unwrap_or_default().to_string()));
    }
    let facts = json!({"documents": docs, "store_title": ours.map(|l| &l.title), "store_description": ours.map(|l| &l.description)});
    let reply = models::ask_section(&st.home, "research", PROFILE_SYSTEM, facts.to_string()).await?;
    let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
    let v = extract_json(body).filter(|v| v["category"].is_string()).ok_or("제품 성격을 읽지 못했습니다")?;
    state["profiles"][pid] = json!({"hash": hash, "profile": v, "by": src, "at": super::dates::now_secs()});
    Ok((v, src.to_string()))
}

fn queries(profile: &Value, platform: &str) -> Vec<String> {
    profile["queries"][platform]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| q.as_str().map(str::trim).filter(|q| !q.is_empty()).map(str::to_string))
        .take(2)
        .collect()
}

/// 플랫폼별 스토어 검색으로 후보를 모은다 (Play 상세 · App Store · Mac App Store)
async fn store_candidates(http: &reqwest::Client, p: &Value, profile: &Value, platforms: &[String]) -> Vec<Value> {
    let our_pkg = p["package"].as_str().unwrap_or_default();
    let our_bundle = p["bundle_id"].as_str().unwrap_or_default();
    let mut out: Vec<Value> = Vec::new();
    if platforms.iter().any(|x| x == "android") {
        let mut ids: Vec<String> = Vec::new();
        for q in queries(profile, "android") {
            let html =
                fetch(http, &format!("https://play.google.com/store/search?q={}&c=apps&hl=ko&gl=KR", urlencode(&q)))
                    .await
                    .unwrap_or_default();
            for id in parse_search(&html).into_iter().take(4) {
                if id != our_pkg && (our_pkg.is_empty() || !same_developer(&id, our_pkg)) && !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        for id in ids.into_iter().take(4) {
            if let Some(l) = listing(http, &id).await {
                out.push(json!({"platform": "android", "source": "play", "name": l.title, "id": l.package,
                    "url": format!("https://play.google.com/store/apps/details?id={}", l.package), "rating": l.rating,
                    "reviews": l.reviews, "downloads": l.downloads, "ads": l.ads, "in_app_purchases": l.in_app,
                    "description": l.description}));
            }
        }
    }
    for (platform, entity, take) in [("ios", "software", 4), ("mac", "macSoftware", 3)] {
        if !platforms.iter().any(|x| x == platform) {
            continue;
        }
        let mut found: Vec<Value> = Vec::new();
        for q in queries(profile, platform) {
            for c in itunes(http, &q, entity).await {
                let id = c["id"].as_str().unwrap_or_default();
                if id != our_bundle && !found.iter().any(|f| f["id"] == c["id"]) {
                    found.push(c);
                }
            }
        }
        // 평가 수가 많은 순 (검색 상위의 광고·신생 앱보다 시장을 대표한다)
        found.sort_by_key(|c| std::cmp::Reverse(c["reviews"].as_u64().unwrap_or(0)));
        out.extend(found.into_iter().take(take));
    }
    out
}

fn aside_task(p: &Value, profile: &Value, platforms: &[String], found: &[Value]) -> String {
    let seen: Vec<String> =
        found.iter().filter_map(|c| Some(format!("{} ({})", c["name"].as_str()?, c["platform"].as_str()?))).collect();
    format!(
        "Competitor research for a product (not ours to change, research only).\n\
         Product: {name}\nWhat it is: {cat} — {job}\nUsers: {users}\nFeatures: {features}\nDifferentiators: {diff}\n\
         Platforms to cover: {plats}\nAlready found in app stores: {seen}\n\n\
         Find the leading products that do the same job on each platform, including web apps/sites and desktop apps that \
         the app-store search would miss. Open their store pages or websites and read pricing, ratings, recent user reviews \
         and complaints, standout features and how they market themselves. Prefer 6-10 strong competitors over many weak ones.\n\
         Reply JSON: {{\"competitors\":[{{\"name\":\"\",\"platform\":\"android|ios|mac|web|windows\",\"url\":\"\",\"pricing\":\"\",\"rating\":\"\",\
         \"strengths\":[\"\"],\"complaints\":[\"\"],\"notes\":\"\"}}],\"market_notes\":\"<what the market looks like, gaps>\"}}",
        name = p["name"].as_str().unwrap_or_default(),
        cat = profile["category"].as_str().unwrap_or_default(),
        job = profile["job"].as_str().unwrap_or_default(),
        users = profile["users"].as_str().unwrap_or_default(),
        features = profile["features"],
        diff = profile["differentiators"],
        plats = platforms.join(", "),
        seen = if seen.is_empty() { "none".into() } else { seen.join(", ") },
    )
}

/// 같은 제품을 가리키는 열쇠: Play 패키지 · App Store id · 웹 주소(호스트+경로) · 이름
pub fn candidate_key(c: &Value) -> String {
    let url = c["url"].as_str().unwrap_or_default().to_lowercase();
    if let Some(id) =
        url.split("details?id=").nth(1).map(|s| s.split('&').next().unwrap_or(s)).filter(|s| !s.is_empty())
    {
        return format!("play:{id}");
    }
    if c["source"] == "play"
        && let Some(id) = c["id"].as_str()
    {
        return format!("play:{}", id.to_lowercase());
    }
    if url.contains("apps.apple.com")
        && let Some(id) =
            url.split("/id").nth(1).map(|s| s.chars().take_while(char::is_ascii_digit).collect::<String>())
        && !id.is_empty()
    {
        return format!("apple:{id}");
    }
    if let Some(rest) = url.split("://").nth(1).filter(|r| !r.is_empty()) {
        let rest = rest.split(['?', '#']).next().unwrap_or(rest).trim_end_matches('/');
        return format!("web:{}", rest.trim_start_matches("www."));
    }
    let name: String =
        c["name"].as_str().unwrap_or_default().to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    format!("name:{name}")
}

/// 스토어 후보와 Aside 후보를 합친다. 같은 제품이면 스토어 행에 Aside 의 가격·강점·불만을 더하고, 모두에 번호(ref c1…)를 붙인다
pub fn merge_candidates(found: Vec<Value>, web: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for c in found.into_iter().chain(web) {
        let key = candidate_key(&c);
        if let Some(prev) = out.iter_mut().find(|x| candidate_key(x) == key) {
            for k in ["pricing", "strengths", "complaints", "notes"] {
                if prev[k].is_null() && !c[k].is_null() {
                    prev[k] = c[k].clone();
                }
            }
            if prev["source"] != c["source"] {
                prev["also"] = c["source"].clone();
            }
            continue;
        }
        out.push(c);
    }
    for (i, c) in out.iter_mut().enumerate() {
        c["ref"] = json!(format!("c{}", i + 1));
    }
    out
}

/// 경쟁 조사 준비물 (제품 성격 · 플랫폼 · 스토어 후보)
struct Prep<'a> {
    p: &'a Value,
    pid: String,
    ours: Option<Listing>,
    prof: Value,
    prof_by: String,
    platforms: Vec<String>,
    found: Vec<Value>,
}

/// 6. 경쟁 제품 조사 (제품마다 주 1회, 여러 플랫폼)
///
/// /* 경쟁 앱 매칭 (변경)
///  * 변경 전 정책: Play 에 나간 Android 앱만, 우리 Play 이름의 첫 구간으로 검색한 상위 5개(다른 개발자)를 경쟁 앱으로 보고 비교했다.
///  * 변경 후 정책: 제품 문서(xita 제품 문서·workspace 문서·README·docs·스토어 설명)로 먼저 제품의 성격(무슨 일을 하는지, 누구를 위해,
///  *   어느 플랫폼에서 찾는지, 플랫폼별 기능 검색어)을 정리하고(문서가 바뀔 때만 다시), 그 검색어로 Google Play · App Store ·
///  *   Mac App Store 를 찾는다. Aside 가 켜져 있으면 웹·데스크톱까지 실제 페이지를 열어 가격·평점·불만·강점을 조사한다
///  *   (한 바퀴의 제품들을 동시에). 같은 제품은 Play 패키지·App Store id·주소로 하나로 합치고 번호(c1…)를 붙여, 분석 모델이
///  *   같은 일을 하지 않는 후보를 번호로 버린 뒤 비교한다. 한 바퀴에 오래 안 본 제품 3개까지.
///  * 변경 이유: 앱 이름으로 찾으면 엉뚱한 앱과 비교된다 (예: 기기 정보 앱 ↔ '내 폰 찾기'). iOS·웹·Android·Mac 을 함께 봐야 한다.
///  *   이름으로 관련 여부를 맞추면 같은 앱이 두 줄로 찍히고 판정이 엇갈린다 (소유자 요청 2026-11-03).
///  * 영향 범위: 경쟁 조사 인사이트와 할 일(source autopilot:competitor). 패키지가 없는 제품(웹·맥)도 문서가 있으면 조사한다. */
async fn research(
    st: &Shared,
    products: &[Value],
    state: &mut Value,
    budget: &mut usize,
    out: &mut Outbox,
) -> (usize, Vec<String>) {
    let ws = &st.ws;
    let http = super::google::client();
    let use_aside = models::aside_enabled(&st.home);
    let (mut n, mut errors) = (0, Vec::new());
    let mut due: Vec<&Value> = products
        .iter()
        .filter(|p| p["archived"] != true && p["id"].is_string())
        .filter(|p| {
            let pid = p["id"].as_str().unwrap_or_default();
            let r = &state["researched"][pid];
            // 조사 방식이 바뀌면(v) 지난 기록과 상관없이 다시
            r["v"] != SCOUT_VERSION || days_since(&r["at"]).is_none_or(|d| d >= RESEARCH_DAYS)
        })
        .collect();
    due.sort_by_key(|p| state["researched"][p["id"].as_str().unwrap_or_default()]["at"].as_u64().unwrap_or(0));
    // 1) 제품 성격과 스토어 후보 (차례로)
    let mut preps: Vec<Prep> = Vec::new();
    for p in due {
        if preps.len() >= RESEARCH_PER_RUN.min(*budget) {
            break;
        }
        let pid = p["id"].as_str().unwrap_or_default().to_string();
        let ws_body = ws.read("product", &pid).ok().flatten().map(|d| d.body).unwrap_or_default();
        let ours = match p["package"].as_str() {
            Some(pkg) => listing(&http, pkg).await,
            None => None,
        };
        let docs = product_docs(&ws_body, &workspace_docs(ws, &pid), p);
        if docs.trim().is_empty() && ours.is_none() {
            continue;
        }
        state["researched"][&pid] = json!({"at": super::dates::now_secs(), "v": SCOUT_VERSION});
        let (prof, prof_by) = match profile(st, &pid, &docs, ours.as_ref(), state).await {
            Ok(x) => x,
            Err(e) => {
                errors.push(format!("{pid} 경쟁 조사(제품 성격): {e}"));
                state["researched"][&pid] = Value::Null;
                continue;
            }
        };
        let mut platforms = our_platforms(p);
        for x in prof["platforms"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if ["android", "ios", "mac", "web", "windows"].contains(&x) && !platforms.iter().any(|y| y == x) {
                platforms.push(x.to_string());
            }
        }
        let found = store_candidates(&http, p, &prof, &platforms).await;
        preps.push(Prep { p, pid, ours, prof, prof_by, platforms, found });
    }
    // 2) Aside 웹 조사 (동시에 — 한 바퀴가 제품 수만큼 길어지지 않게)
    let browsed: Vec<Option<Result<(Value, String), String>>> = futures::future::join_all(preps.iter().map(|x| {
        let home = st.home.clone();
        let task = aside_task(x.p, &x.prof, &x.platforms, &x.found);
        async move { if use_aside { Some(models::browse(&home, &task, ASIDE_SECS).await) } else { None } }
    }))
    .await;
    // 3) 비교·기록 (차례로)
    for (x, b) in preps.into_iter().zip(browsed) {
        let Prep { p, pid, ours, prof, prof_by, platforms, found } = x;
        let (mut web_raw, mut session) = (Value::Null, String::new());
        match b {
            Some(Ok((v, s))) => {
                web_raw = v;
                session = s;
            }
            Some(Err(e)) => errors.push(format!("{pid} 웹 조사(Aside): {e}")),
            None => {}
        }
        let web: Vec<Value> = web_raw["competitors"]
            .as_array()
            .into_iter()
            .flatten()
            .take(10)
            .map(|c| {
                let mut c = c.clone();
                c["source"] = json!("aside");
                c
            })
            .collect();
        let candidates = merge_candidates(found, web);
        if candidates.is_empty() {
            errors.push(format!("{pid} 경쟁 조사: 후보를 찾지 못했습니다"));
            continue;
        }
        let ours_card = json!({"name": p["name"], "platforms": our_platforms(p), "profile": prof,
            "store_title": ours.as_ref().map(|l| &l.title), "store_description": ours.as_ref().map(|l| &l.description),
            "rating": ours.as_ref().and_then(|l| l.rating), "downloads": ours.as_ref().and_then(|l| l.downloads.clone()),
            "monetization": p["monetization"], "revenue_7d_usd": p["revenue"]["d7"], "sales_7d": p["sales"]["d7"]});
        let facts = json!({"ours": ours_card, "candidates": candidates, "market_notes": web_raw["market_notes"]});
        let reply = match models::ask_section(&st.home, "research", RESEARCH_SYSTEM, facts.to_string()).await {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{pid} 경쟁 조사: {e}"));
                state["researched"][&pid] = Value::Null;
                continue;
            }
        };
        let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
        let Some(v) = extract_json(body) else {
            errors.push(format!("{pid} 경쟁 조사: 답을 읽지 못했습니다"));
            continue;
        };
        let refs: Vec<&str> = v["relevant"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|r| r.len() > 1 && r.starts_with('c') && r[1..].chars().all(|c| c.is_ascii_digit()))
            .collect();
        // 번호로 고른다. 빈 목록이면 모두 관련 없음, 답에 번호가 없으면(옛 모양) 아무것도 빼지 않는다
        let strict = v["relevant"].as_array().is_some_and(|a| a.is_empty() || !refs.is_empty());
        let kept = |c: &Value| !strict || c["ref"].as_str().is_some_and(|r| refs.contains(&r));
        let kept_count = candidates.iter().filter(|c| kept(c)).count();
        // 조사 내용은 인사이트로 (다른 곳에서 얻은 자료)
        let date = xita_domain::store::now_iso().chars().take(10).collect::<String>();
        let iid = format!("{pid}-i-competitors-{date}");
        let row = |c: &Value| {
            let name = c["name"].as_str().unwrap_or("?");
            let mut bits: Vec<String> = Vec::new();
            for (k, label) in [("rating", "★"), ("reviews", "리뷰 "), ("downloads", ""), ("price", ""), ("pricing", "")]
            {
                match &c[k] {
                    Value::Null => {}
                    Value::String(s) if s.is_empty() => {}
                    Value::String(s) => bits.push(format!("{label}{s}")),
                    x => bits.push(format!("{label}{x}")),
                }
            }
            if c["ads"] == true {
                bits.push("광고".into());
            }
            if c["in_app_purchases"] == true {
                bits.push("인앱".into());
            }
            let link = c["url"].as_str().map(|u| format!(" — {u}")).unwrap_or_default();
            let mark = if kept(c) { "" } else { " _(관련 없음으로 제외)_" };
            format!("- **{name}** · {}{link}{mark}\n", bits.join(" · "))
        };
        let mut table = String::new();
        for plat in ["android", "ios", "mac", "web", "windows"] {
            // 관련 있는 것 먼저
            let (a, b): (Vec<&Value>, Vec<&Value>) =
                candidates.iter().filter(|c| c["platform"] == plat).partition(|c| kept(c));
            let rows: String = a.into_iter().chain(b).map(row).collect();
            if !rows.is_empty() {
                table.push_str(&format!("\n### {plat}\n\n{rows}"));
            }
        }
        let complaints: String = candidates
            .iter()
            .filter(|c| kept(c) && c["complaints"].as_array().is_some_and(|a| !a.is_empty()))
            .map(|c| {
                let list: Vec<&str> =
                    c["complaints"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                format!("- {}: {}\n", c["name"].as_str().unwrap_or("?"), list.join(" / "))
            })
            .collect();
        let mut d = Doc::default();
        d.set("product", pid.as_str());
        d.set("name", format!("경쟁 조사 {date}"));
        d.set("kind", "SECONDARY");
        d.set("status", "OPEN");
        d.set("source", "autopilot:competitor");
        d.body = format!(
            "# 경쟁 조사 {date}\n\n{summary}\n\n## 우리 제품 (문서로 파악)\n\n- 분류: {cat}\n- 하는 일: {job}\n- 차별점: {diff}\n- 조사한 플랫폼: {plats}\n\n## 찾은 경쟁 제품 (관련 {kept_count} / 후보 {total})\n{table}\n{complaints_block}{market}\n분석: {src} · 제품 성격: {prof_by}{aside}\n",
            summary = v["summary"].as_str().unwrap_or_default(),
            cat = prof["category"].as_str().unwrap_or_default(),
            job = prof["job"].as_str().unwrap_or_default(),
            diff = prof["differentiators"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
                .unwrap_or_default(),
            plats = platforms.join(", "),
            total = candidates.len(),
            complaints_block = if complaints.is_empty() {
                String::new()
            } else {
                format!("\n## 사용자 불만 (경쟁 제품)\n\n{complaints}")
            },
            market = web_raw["market_notes"].as_str().map(|m| format!("\n## 시장\n\n{m}\n")).unwrap_or_default(),
            aside = if session.is_empty() { String::new() } else { format!(" · 웹 조사: Aside 세션 {session}") },
        );
        out.doc(
            "insight",
            &iid,
            d,
            &format!("경쟁 조사: {pid}"),
            json!({"kind": "research", "product": pid, "target": iid,
            "name": format!("경쟁 제품 {kept_count}개 비교 ({})", platforms.join("·")),
            "to": "", "by": src, "reason": short(v["summary"].as_str().unwrap_or_default(), 160)}),
        );
        let changes = ws.list("change").unwrap_or_default();
        for t in v["tasks"].as_array().into_iter().flatten().take(2) {
            if *budget == 0 {
                break;
            }
            let Some(title) = t["title"].as_str().filter(|s| !s.trim().is_empty()) else { continue };
            let key = format!("competitor:{}", advice::advice_id(Some(&pid), title));
            if has_source(&changes, &key) {
                continue;
            }
            let why = format!(
                "{} (참고: {})",
                t["why"].as_str().unwrap_or_default(),
                t["from"].as_str().unwrap_or("경쟁 제품")
            );
            let p = Proposal {
                product: &pid,
                title,
                intent: &why,
                goal: t["action"].as_str().unwrap_or_default(),
                source: "autopilot:competitor",
                key: &key,
                url: "",
            };
            if out.task_with(p, Extra::from_reply(t)) {
                *budget -= 1;
                n += 1;
            }
        }
    }
    (n, errors)
}

// ---- 성장 담당 ----------------------------------------------------------------------

/// 제품마다 성장 진단 간격(일)과 한 바퀴에 보는 제품 수
const GROWTH_DAYS: u64 = 7;
const GROWTH_PER_RUN: usize = 3;
/// 입력에 싣는 경쟁 조사 글자 수, 지난 성적 수
const GROWTH_RESEARCH_CHARS: usize = 3_500;
const GROWTH_RESULTS: usize = 15;

const GROWTH_SYSTEM: &str = "You are the head of growth at a one-person app company. Your only goal is revenue. From the numbers given (store visitors, conversion, search terms, orders, ad revenue, reviews), the live store text, competitor research and the results of past actions, find the one bottleneck that limits revenue for this product: traffic (few store visitors), conversion (visitors do not install), monetization (users but no money), retention, or unknown. Then propose at most 3 actions that remove it. Rules: every action must be something we can do ourselves this week without buying ads; each needs ready-to-use material in draft (for store: the final title within 30 characters, short description within 80, and the full-description sentences that carry the keywords; Google Play forbids price, promotion, ranking or ad claims such as free, no ads, sale or #1 in the title, and forbids keyword lists anywhere; for marketing: the finished post and exactly where to publish it; for pricing: the exact price, what is free and what is paid). Use only numbers from the input and quote them in plain Korean words, never as input key names; when data is missing say so and lower the impact. The numbers are small, so never promise a precise uplift: expected describes which number should move and why. Repeat what got better in past_results and drop what got worse. Never propose checking, monitoring, tidying or merely deploying. When asking users for a store review, never ask first whether they like the app, never route unhappy users elsewhere, and never reward a review (Google Play rules). owner_decisions are final: never propose anything that contradicts them. Skip anything similar to open_tasks, declined or in_progress. If the product has no realistic upside, return no tasks. Reply with JSON only: {\"bottleneck\":\"traffic|conversion|monetization|retention|unknown\",\"diagnosis\":\"<Korean, 2-4 sentences with numbers>\",\"tasks\":[{\"title\":\"<short Korean>\",\"kind\":\"marketing|store|pricing|revenue|feature\",\"impact\":\"high|medium|low\",\"why\":\"<Korean with numbers>\",\"action\":\"<Korean: the steps>\",\"draft\":\"<ready-to-use text, Korean unless the target market needs another language>\",\"expected\":\"<Korean>\",\"metric\":\"<Korean>\"}]}";

/* 7. 성장 담당 (새, 2026-12-22)
 * 변경 전 정책: 자동 조사는 경쟁 제품·코드·리뷰·이슈·새 제품뿐이었다. 출시한 앱의 유입·스토어 문구·가격을 맡은 조사원이 없었다.
 * 변경 후 정책: 운영 중인 제품을 주 1회, 한 바퀴에 3개까지(팔리거나 방문이 많은 것부터) 진단한다. 병목 하나를 고르고,
 *   바로 쓸 초안·예상 효과·볼 지표가 붙은 제안을 최대 3개 낸다. 지난 제안의 성적표와 소유자의 지난 결정을 함께 본다.
 *   진단은 인사이트(`<id>-i-growth-<날짜>`)로 남긴다.
 * 변경 이유: 매출을 키우는 분석과 제안을 스스로 하게 (사용자 요청 2026-12-22).
 * 영향 범위: 새 할 일(source autopilot:growth)·인사이트·state.json 의 `grown`. 섹션 `growth` 로 끌 수 있다. */
async fn growth(
    st: &Shared,
    products: &[Value],
    state: &mut Value,
    budget: &mut usize,
    out: &mut Outbox,
) -> Vec<String> {
    let ws = &st.ws;
    let root = ws.root().to_path_buf();
    let http = super::google::client();
    let mut errors = Vec::new();
    let mut due: Vec<&Value> = products
        .iter()
        .filter(|p| p["archived"] != true && p["status"] == "PRODUCTION")
        .filter(|p| {
            let pid = p["id"].as_str().unwrap_or_default();
            !pid.is_empty() && days_since(&state["grown"][pid]).is_none_or(|d| d >= GROWTH_DAYS)
        })
        .collect();
    let traction =
        |p: &Value| (p["orders"]["d30"].as_i64().unwrap_or(0), p["acquisition"]["visitors28"].as_u64().unwrap_or(0));
    due.sort_by_key(|p| std::cmp::Reverse(traction(p)));
    if due.is_empty() {
        return errors;
    }
    let results: Vec<Value> =
        super::outcomes::view(&root, super::dates::today()).into_iter().take(GROWTH_RESULTS).collect();
    let insights = ws.list("insight").unwrap_or_default();
    let changes = ws.list("change").unwrap_or_default();
    let decisions = ws.list("decision").unwrap_or_default();
    for p in due.into_iter().take(GROWTH_PER_RUN) {
        if *budget == 0 {
            break;
        }
        let pid = p["id"].as_str().unwrap_or_default();
        let store = match p["package"].as_str() {
            Some(pkg) => listing(&http, pkg).await,
            None => None,
        };
        let prefix = format!("{pid}-i-competitors-");
        let research = insights.iter().filter(|d| d.id().starts_with(&prefix)).max_by(|a, b| a.id().cmp(b.id()));
        let open: Vec<&str> = changes
            .iter()
            .filter(|c| c.get_str("product") == Some(pid))
            .filter(|c| OPEN.contains(&c.get_str("status").unwrap_or("IDEA").to_ascii_uppercase().as_str()))
            .filter_map(|c| c.get_str("name"))
            .take(40)
            .collect();
        // 소유자가 이미 정한 것 (예: 유료 유지)을 거스르는 제안을 내지 않게
        let decided: Vec<Value> = decisions
            .iter()
            .filter(|d| d.get_str("product") == Some(pid) && d.get_str("status") != Some("SUPERSEDED"))
            .take(20)
            .map(|d| json!({"title": d.get_str("name"), "decision": d.get_str("decision").map(|t| short(t, 300))}))
            .collect();
        let facts = json!({
            "owner_decisions": decided,
            "product": advice::product_facts(p, true), "profile": state["profiles"][pid]["profile"],
            "store_title": store.as_ref().map(|l| &l.title), "store_description": store.as_ref().map(|l| &l.description),
            "store_rating": store.as_ref().and_then(|l| l.rating), "downloads": store.as_ref().and_then(|l| l.downloads.clone()),
            "competitor_research": research.map(|d| short(&d.body, GROWTH_RESEARCH_CHARS)),
            "past_results": results, "open_tasks": open,
            "declined": crate::desk::declined(&root, Some(pid)), "in_progress": crate::desk::in_progress(&root, Some(pid)),
        });
        // 빈 답·깨진 답이 가끔 온다: 한 번만 더 묻고, 그래도 안 되면 다음 바퀴에 다시 본다 (grown 을 적지 않는다)
        let mut why = String::new();
        for _ in 0..2 {
            match models::ask_section(&st.home, "growth", GROWTH_SYSTEM, facts.to_string()).await {
                Ok(reply) => {
                    let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
                    if let Some(v) = extract_json(body) {
                        state["grown"][pid] = json!(super::dates::now_secs());
                        growth_result(pid, &v, src, &changes, budget, out);
                        why.clear();
                        break;
                    }
                    why = "답을 읽지 못했습니다".into();
                }
                Err(e) => why = e,
            }
        }
        if !why.is_empty() {
            errors.push(format!("{pid} 성장 진단: {why}"));
        }
    }
    errors
}

/// 성장 담당의 답 → 진단 인사이트와 제안 (쓰지 않고 담기만)
fn growth_result(pid: &str, v: &Value, src: &str, changes: &[Doc], budget: &mut usize, out: &mut Outbox) {
    let diagnosis = v["diagnosis"].as_str().unwrap_or_default().trim();
    if !diagnosis.is_empty() {
        let date: String = xita_domain::store::now_iso().chars().take(10).collect();
        let iid = format!("{pid}-i-growth-{date}");
        let label = match v["bottleneck"].as_str().unwrap_or_default() {
            "traffic" => "유입",
            "conversion" => "설치 전환",
            "monetization" => "수익화",
            "retention" => "재사용",
            _ => "확인 필요",
        };
        let mut d = Doc::default();
        for (k, x) in [("product", pid), ("kind", "DERIVED"), ("status", "OPEN"), ("source", "autopilot:growth")] {
            d.set(k, x);
        }
        d.set("name", format!("성장 진단 {date}: {label}"));
        d.body = format!("# 성장 진단 {date}\n\n병목: {label}\n\n{diagnosis}\n\n분석: {src}\n");
        let entry = json!({"kind": "research", "product": pid, "target": iid, "name": format!("성장 진단: 병목은 {label}"),
            "to": "", "by": src, "reason": short(diagnosis, 160)});
        out.doc("insight", &iid, d, &format!("성장 진단: {pid}"), entry);
    }
    for t in v["tasks"].as_array().into_iter().flatten().take(3) {
        if *budget == 0 {
            return;
        }
        let s = |k: &str| t[k].as_str().unwrap_or_default().trim();
        // 바로 쓸 초안이 없는 제안은 아직 제안이 아니다
        if s("title").is_empty() || s("action").is_empty() || s("draft").is_empty() {
            continue;
        }
        let key = format!("growth:{}", advice::advice_id(Some(pid), s("title")));
        if has_source(changes, &key) {
            continue;
        }
        let goal = format!("{}\n\n초안:\n{}", s("action"), s("draft"));
        let p = Proposal {
            product: pid,
            title: s("title"),
            intent: s("why"),
            goal: &goal,
            source: "autopilot:growth",
            key: &key,
            url: "",
        };
        if out.task_with(p, Extra::from_reply(t)) {
            *budget -= 1;
        }
    }
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

// ---- 새 제품 발굴 ------------------------------------------------------------------

/// 새 제품 아이디어를 찾는 간격
const DISCOVER_DAYS: u64 = 7;

/// GitHub 주간 트렌딩 (저장소 이름 · 설명)
pub fn parse_github_trending(html: &str) -> Vec<Value> {
    html.split("<article class=\"Box-row\">")
        .skip(1)
        .take(15)
        .filter_map(|a| {
            let href = between(a, "<h2", "</h2>").and_then(|h| between(h, "href=\"/", "\""))?;
            let desc = between(a, "<p class=\"col-9", "</p>")
                .map(|d| strip_tags(d.split_once('>').map_or(d, |(_, r)| r)))
                .unwrap_or_default();
            Some(json!({"repo": href, "url": format!("https://github.com/{href}"), "description": short(&desc, 200)}))
        })
        .collect()
}

async fn trending(http: &reqwest::Client) -> (Vec<Value>, Vec<Value>) {
    let gh = fetch(http, "https://github.com/trending?since=weekly")
        .await
        .map(|h| parse_github_trending(&h))
        .unwrap_or_default();
    let week_ago = super::dates::now_secs().saturating_sub(7 * 86_400);
    let hn_url = format!(
        "https://hn.algolia.com/api/v1/search?tags=show_hn&numericFilters=created_at_i%3E{week_ago},points%3E40&hitsPerPage=15"
    );
    let hn = match http.get(&hn_url).send().await {
        Ok(r) => r.json::<Value>().await.ok().and_then(|v| v["hits"].as_array().cloned()).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
    .into_iter()
    .map(|h| json!({"title": h["title"], "points": h["points"], "url": h["url"].as_str().map(str::to_string).unwrap_or_else(|| format!("https://news.ycombinator.com/item?id={}", h["objectID"].as_str().unwrap_or_default()))}))
    .collect();
    (gh, hn)
}

/// App Store 한국 인기 차트 (유료·무료 상위) — 돈을 내는 수요 신호
pub fn parse_charts(v: &Value) -> Vec<Value> {
    v["feed"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| json!({"name": r["name"], "developer": r["artistName"], "genre": r["genres"][0]["name"], "url": r["url"]}))
        .collect()
}

async fn app_store_charts(http: &reqwest::Client) -> Value {
    let mut out = json!({});
    for kind in ["top-paid", "top-free"] {
        let url = format!("https://rss.marketingtools.apple.com/api/v2/kr/apps/{kind}/25/apps.json");
        if let Ok(r) = http.get(&url).send().await
            && let Ok(v) = r.json::<Value>().await
        {
            out[kind] = json!(parse_charts(&v));
        }
    }
    out
}

fn discover_task(portfolio: &[Value]) -> String {
    let names: Vec<String> = portfolio
        .iter()
        .filter_map(|p| Some(format!("{} ({})", p["name"].as_str()?, p["type"].as_str().unwrap_or("?"))))
        .collect();
    format!(
        "Scout new product opportunities for a solo developer in Korea who ships small Android, iOS, Mac and web apps. \
         Current portfolio: {}.\n\
         Look at this week's Product Hunt top launches, rising apps on Google Play and the App Store in Korea, and \
         people asking for tools on Reddit (r/SideProject, r/androidapps, r/macapps, r/iphone) or Korean communities. \
         Collect concrete signals: what is gaining users or money, and unmet requests.\n\
         Reply JSON: {{\"signals\":[{{\"title\":\"\",\"where\":\"\",\"url\":\"\",\"note\":\"<why it matters, numbers>\"}}]}} — 8-12 signals.",
        names.join(", ")
    )
}

/// 7. 새 제품 아이디어 → 메모함 (주 1회)
async fn discover(st: &Shared, products: &[Value], state: &mut Value, out: &mut Outbox) -> (usize, Vec<String>) {
    let ws = &st.ws;
    if state["discovered"]["v"] == SCOUT_VERSION
        && days_since(&state["discovered"]["at"]).is_some_and(|d| d < DISCOVER_DAYS)
    {
        return (0, Vec::new());
    }
    state["discovered"] = json!({"at": super::dates::now_secs(), "v": SCOUT_VERSION});
    let http = super::google::client();
    let (gh, hn) = trending(&http).await;
    // 최근 경쟁 앱 조사 요약 (인사이트)
    let notes: Vec<String> = ws
        .list("insight")
        .unwrap_or_default()
        .iter()
        .filter(|d| d.get_str("source") == Some("autopilot:competitor"))
        .map(|d| short(&d.body, 600))
        .take(6)
        .collect();
    let portfolio: Vec<Value> = products
        .iter()
        .filter(|p| p["archived"] != true)
        .map(|p| json!({"name": p["name"], "type": p["app_type"], "status": p["status"], "monetization": p["monetization"], "revenue_7d_usd": p["revenue"]["d7"], "sales_7d": p["sales"]["d7"]}))
        .collect();
    let existing: Vec<String> = ws
        .list("workbench")
        .unwrap_or_default()
        .iter()
        .filter(|w| w.get_str("kind") == Some("product-idea"))
        .filter_map(|w| w.get_str("name").map(str::to_string))
        .collect();
    let charts = app_store_charts(&http).await;
    // 웹 신호는 Aside 에게 (Product Hunt·스토어 급상승·커뮤니티 요청)
    let mut web = Value::Null;
    let mut errors = Vec::new();
    if models::aside_enabled(&st.home) {
        match models::browse(&st.home, &discover_task(&portfolio), ASIDE_SECS).await {
            Ok((v, _)) => web = v["signals"].clone(),
            Err(e) => errors.push(format!("새 제품 웹 조사(Aside): {e}")),
        }
    }
    if gh.is_empty() && hn.is_empty() && charts.as_object().is_none_or(|c| c.is_empty()) && !web.is_array() {
        errors.push("새 제품: 트렌드 출처를 읽지 못했습니다".into());
        return (0, errors);
    }
    let facts = json!({"portfolio": portfolio, "github_trending_weekly": gh, "show_hn_week": hn, "app_store_kr_charts": charts,
        "web_signals": web, "competitor_notes": notes, "already_proposed": existing});
    let reply = match models::ask_section(&st.home, "discover", DISCOVER_SYSTEM, facts.to_string()).await {
        Ok(r) => r,
        Err(e) => {
            state["discovered"] = Value::Null;
            errors.push(format!("새 제품: {e}"));
            return (0, errors);
        }
    };
    let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
    let Some(v) = extract_json(body) else {
        errors.push("새 제품: 답을 읽지 못했습니다".into());
        return (0, errors);
    };
    let mut n = 0;
    for idea in v["ideas"].as_array().into_iter().flatten().take(3) {
        let Some(name) = idea["name"].as_str().filter(|s| !s.trim().is_empty()) else { continue };
        if existing.iter().any(|e| e == name) {
            continue;
        }
        let id = format!("idea-{}", advice::advice_id(None, name));
        if ws.read("workbench", &id).ok().flatten().is_some() {
            continue;
        }
        let sources: Vec<String> = idea["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(|u| format!("- {u}")))
            .collect();
        let mut d = Doc::default();
        d.set("name", name);
        d.set("status", "captured");
        d.set("kind", "product-idea");
        d.set("source", "autopilot:idea");
        d.set("platform", idea["platform"].as_str().unwrap_or_default());
        d.set("effort", idea["effort"].as_str().unwrap_or_default());
        d.body = format!(
            "# {name}\n\n**문제**: {}\n\n**우리 각도**: {}\n\n**플랫폼**: {} · **수익**: {} · **크기**: {}\n\n**지금인 이유**: {}\n\n## 출처\n\n{}\n\n_자동 발굴 ({src}) — 메모의 '기획 시작'으로 기획 위저드를 연다_\n",
            idea["problem"].as_str().unwrap_or_default(),
            idea["angle"].as_str().unwrap_or_default(),
            idea["platform"].as_str().unwrap_or_default(),
            idea["monetization"].as_str().unwrap_or_default(),
            idea["effort"].as_str().unwrap_or_default(),
            idea["why_now"].as_str().unwrap_or_default(),
            sources.join("\n"),
        );
        n += 1;
        out.doc(
            "workbench",
            &id,
            d,
            &format!("제품 아이디어: {name}"),
            json!({"kind": "idea", "target": id, "name": name, "to": "", "by": src,
            "reason": short(idea["problem"].as_str().unwrap_or_default(), 160)}),
        );
    }
    (n, errors)
}

/// 자가 관리 설정 (`[autopilot]`)
pub struct Tunables {
    pub enabled: bool,
    pub min_confidence: f64,
}

static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 지금 한 바퀴 도는 중인가
pub fn running() -> bool {
    RUNNING.load(std::sync::atomic::Ordering::SeqCst)
}

/* 끝난 할 일 규칙 정리만 따로 (정책 변경, 2026-12-09)
 * 변경 전 정책: 규칙 정리(close_finished)는 자가 관리 한 바퀴(run_inner) 안에서만 돌았고, 한 바퀴는 수집 주기
 *   (refresh_hours, 기본 6시간) 뒤에만 돌아 작업을 마친 할 일이 최대 6시간 진행 중에 남았다.
 * 변경 후 정책: 데몬이 [portfolio] close_hours(기본 1시간)마다 이 함수로 규칙 정리와 보고함 연결 정리만 돌린다.
 *   AI·바깥 조회 없이 같은 advising 잠금 안에서 돈다. autopilot=false 면 돌지 않는다(run 과 같다).
 * 변경 이유: 6시간은 너무 느리다 — 1시간마다 (사용자 2026-12-09).
 * 영향 범위: change(REVIEW·SHIP_READY + review 문서) → SHIPPED, desk(reported + 끝난 할 일) → done. 기록·되돌리기는 기존과 같다. */
/// 규칙 정리만 한 번 (닫은 할 일 수, 확인한 보고 수)
pub async fn close_tick(st: &Shared, t: &Tunables) -> Result<(usize, usize), String> {
    if !t.enabled {
        return Ok((0, 0));
    }
    let _g = st.portfolio.advising.lock().await;
    let ws = st.ws.clone();
    let root = st.ws.root().to_path_buf();
    tokio::task::spawn_blocking(move || {
        // 한 번에 MAX_MOVES 까지라 남은 게 없을 때까지 (닫힌 것은 다시 대상이 아니라 끝난다)
        let mut closed = 0;
        loop {
            let n = close_finished(&ws, &root, None);
            closed += n;
            if n == 0 {
                break;
            }
        }
        let settled = if closed > 0 { settle_desk(&ws, &root) } else { 0 };
        (closed, settled)
    })
    .await
    .map_err(|e| e.to_string())
}

/// 한 바퀴. 결과 요약을 돌려준다 (이미 도는 중이면 건너뛴다)
pub async fn run(st: &Shared, t: &Tunables) -> Result<Value, String> {
    if !t.enabled {
        return Ok(json!({"enabled": false}));
    }
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Ok(json!({"enabled": true, "running": true}));
    }
    let out = run_inner(st, t).await;
    RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    if let Ok(v) = &out {
        let mut state = advice::load_state(st.ws.root());
        state["last_autopilot_result"] = v.clone();
        let _ = advice::save_state(st.ws.root(), &state);
    }
    out
}

/* 수동 할 일 정리 (새, 2026-11-19)
 * 변경 전 정책: '지금 정리'는 자가 관리 한 바퀴 전체(출시 동기화·리뷰·코드 리뷰·경쟁 조사·새 제품)를 돌렸다.
 *   할 일 판정은 하루에 한 번·같은 목록이면 건너뛰었고, 모델·effort·추가 지시를 줄 수 없었다.
 * 변경 후 정책: 할 일 정리만 따로 돌린다 — 수집·조사 없이 마지막 값으로 판정하되 하루 제한을 건너뛰고,
 *   고른 모델·effort 와 추가 지시를 싣는다. 제품 하나만 고를 수 있다. 이동은 같은 move_task 라
 *   저널·되돌리기·보고함 기록이 그대로 따라온다.
 * 변경 이유: 할일·보고함에 자동정리 기능 추가 — 클릭하면 모델·effort 를 묻고 추가 지시도 받는다 (사용자 처리메모 1, 2026-11-19).
 * 영향 범위: 새 연산 하나. 자동 한 바퀴와 같은 RUNNING 표시를 써서 둘이 겹치지 않는다. 설정 enabled 와 무관하게 돈다(사람이 누른 것).
 *
 * (변경, 2026-12-09) 규칙 정리 먼저
 * 변경 전 정책: 정리는 AI 판정 하나였다 — 열린 할 일 전부를 모델에 보이고, 소유자 할 일은 끝남이어도 SHIP_READY 에 머물렀다.
 * 변경 후 정책: AI 판정 전에 close_finished 로 작업 결과가 있는 REVIEW·SHIP_READY 를 SHIPPED 로 닫고(모델 없음),
 *   AI 판정은 IDEA·PLAN·BUILD 에만. 앱·웹 버튼은 입력 시트 없이 빈 본문으로 부른다(모델·지시는 비면 xita 기본값).
 *   모델이 없거나 실패해도 규칙 정리와 보고함 정리는 된다(판정 실패는 errors 로). 결과에 closed 를 더한다.
 * 변경 이유: 에이전트가 마친 할 일은 규칙으로 닫는다 (사용자 결정 2026-12-09).
 * 영향 범위: POST /v1/portfolio/tidy 의 할 일 이동·결과 JSON(closed 추가). 요청 본문 형식은 그대로. */
/// 수동 정리 요청 (빈 값 = xita 기본값)
#[derive(Debug, Default, Clone)]
pub struct TidyRequest {
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub instruction: String,
    /// 제품 하나만 (비면 전체)
    pub product: String,
}

/// 할 일 정리만 한 바퀴. 이미 정리·자가 관리가 돌고 있으면 건너뛴다
pub async fn tidy(st: &Shared, t: &Tunables, req: TidyRequest) -> Result<Value, String> {
    if RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Ok(json!({"running": true}));
    }
    let out = tidy_inner(st, t, &req).await;
    RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    out
}

async fn tidy_inner(st: &Shared, t: &Tunables, req: &TidyRequest) -> Result<Value, String> {
    let root = st.ws.root().to_path_buf();
    let (v, _) = snapshot(st).await?;
    let mut products: Vec<Value> = v["products"].as_array().cloned().unwrap_or_default();
    if !req.product.is_empty() {
        products.retain(|p| p["id"].as_str() == Some(req.product.as_str()));
        if products.is_empty() {
            return Err(format!("제품 {} 을(를) 찾을 수 없습니다", req.product));
        }
    }
    // 규칙 정리 먼저 (모델 없이 — 작업 결과가 있는 REVIEW·SHIP_READY 를 닫는다). AI 판정은 남은 IDEA·PLAN·BUILD 만
    let closed = {
        let _g = st.portfolio.advising.lock().await;
        let only = (!req.product.is_empty()).then_some(req.product.as_str());
        close_finished(&st.ws, &root, only)
    };
    let mut state = advice::load_state(&root);
    let mut out = Outbox::default();
    let opts = JudgeOpts {
        force: true,
        provider: req.provider.clone(),
        model: req.model.clone(),
        effort: req.effort.clone(),
        instruction: req.instruction.chars().take(2000).collect(),
    };
    let (proposed, errors) = judge_tasks(st, &products, t.min_confidence, &mut state, &mut out, &opts).await;
    // 한 번에 쓴다 (짧게 잠그고 최신 상태 위에 자기 칸만)
    let _g = st.portfolio.advising.lock().await;
    let mut moved = 0;
    for (id, to, why, by) in &out.moves {
        if move_task(&st.ws, &root, id, to, why, by).is_some() {
            moved += 1;
        }
    }
    // 보고함: 연결된 할 일이 끝났으면(규칙 정리·AI 판정 둘 다) 그 보고를 확인 처리 (settle_desk)
    let desk_done = settle_desk(&st.ws, &root);
    // 판정 지문을 남겨 자동 한 바퀴가 같은 목록을 곧바로 다시 묻지 않게 한다
    let mut fresh = advice::load_state(&root);
    fresh["judged"] = state["judged"].clone();
    fresh["last_tidy"] = json!(xita_domain::store::now_iso());
    advice::save_state(&root, &fresh)?;
    if closed > 0 || moved > 0 || desk_done > 0 {
        let _ = st.ws.record_event(
            "AUTOPILOT",
            None,
            None,
            &format!("할 일 정리: 마친 일 {closed}개 닫음 · {moved}개 옮김 · 보고 정리: {desk_done}개 확인"),
            None,
        );
    }
    Ok(
        json!({"ok": true, "closed": closed, "proposed": proposed, "moved": moved, "desk_done": desk_done, "errors": errors}),
    )
}

const TRIAGE_SYSTEM: &str = "You are the lead who reviews task proposals that several researchers made for the owner's products (low-star reviews, crashes, code review, issue trackers, AI advice, competitor research). Each proposal has a number n. Merge proposals for the same product that ask for the same change: keep the clearest one and list the others in merged. Drop a proposal when an existing open task of the same product already covers it (give that task id). Never drop distinct work and never merge across products. Reply with JSON only: {\"keep\":[{\"n\":1,\"merged\":[3]}],\"drop\":[{\"n\":2,\"existing\":\"<task id>\",\"reason\":\"<short Korean>\"}]} — proposals you do not mention are kept.";

/// 정리 담당의 판단: 합칠 것(살릴 n → 합쳐진 n 들)과 뺄 것(n → 이미 있는 할 일 id)
#[derive(Debug, Default, PartialEq)]
pub struct Triage {
    pub merged: Vec<(usize, Vec<usize>)>,
    pub dropped: Vec<(usize, String)>,
}

/// 정리 답 읽기. 번호가 없거나 겹치면 버린다 (살릴 것이 다른 것에 합쳐지거나 빠지면 그 지시는 무시)
pub fn parse_triage(v: &Value, count: usize) -> Triage {
    let ok = |n: u64| (n as usize) >= 1 && (n as usize) <= count;
    let mut used: BTreeSet<usize> = BTreeSet::new();
    let mut t = Triage::default();
    for k in v["keep"].as_array().into_iter().flatten() {
        let Some(n) = k["n"].as_u64().filter(|n| ok(*n)) else { continue };
        let mut others: Vec<usize> = k["merged"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .filter(|m| ok(*m) && *m != n)
            .map(|m| m as usize)
            .filter(|m| !used.contains(m))
            .collect();
        others.sort_unstable();
        others.dedup();
        if others.is_empty() || used.contains(&(n as usize)) {
            continue;
        }
        used.insert(n as usize);
        used.extend(others.iter().copied());
        t.merged.push((n as usize, others));
    }
    for d in v["drop"].as_array().into_iter().flatten() {
        let (Some(n), Some(id)) = (d["n"].as_u64().filter(|n| ok(*n)), d["existing"].as_str()) else { continue };
        if used.insert(n as usize) {
            t.dropped.push((n as usize, id.to_string()));
        }
    }
    t
}

/// 정리 담당: 출처를 넘어 겹치는 제안을 합치고, 이미 열린 할 일과 겹치는 제안을 뺀다. 출처별 상한을 지킨다
/// `ai` 가 거짓이면(정리 담당 섹션을 꺼 두면) AI 합치기·빼기 없이 같은 열쇠와 출처별 상한만 본다
async fn triage(
    st: &Shared,
    mut tasks: Vec<NewTask>,
    ai: bool,
    state: &mut Value,
    errors: &mut Vec<String>,
) -> Vec<NewTask> {
    let changes = st.ws.list("change").unwrap_or_default();
    tasks.retain(|t| !has_source(&changes, &t.key) && state["triaged"][&t.key].is_null());
    // 같은 열쇠는 한 번
    let mut seen = BTreeSet::new();
    tasks.retain(|t| seen.insert(t.key.clone()));
    if ai && (tasks.len() > 1 || (!tasks.is_empty() && !changes.is_empty())) {
        let products: BTreeSet<&str> = tasks.iter().map(|t| t.product.as_str()).collect();
        let existing: Vec<Value> = changes
            .iter()
            .filter(|c| c.get_str("product").is_some_and(|p| products.contains(p)))
            .filter(|c| OPEN.contains(&c.get_str("status").unwrap_or("IDEA").to_ascii_uppercase().as_str()))
            .map(|c| json!({"id": c.id(), "product": c.get_str("product"), "title": c.get_str("name"), "intent": c.get_str("intent").map(|s| short(s, 200))}))
            .collect();
        let props: Vec<Value> = tasks
            .iter()
            .enumerate()
            .map(|(i, t)| json!({"n": i + 1, "product": t.product, "source": t.source, "title": t.title, "why": short(&t.intent, 300)}))
            .collect();
        let facts = json!({"proposals": props, "existing_open_tasks": existing});
        match models::ask_section(&st.home, "triage", TRIAGE_SYSTEM, facts.to_string()).await {
            Ok(reply) => {
                let (src, body) = reply.split_once('\n').unwrap_or(("", &reply));
                match extract_json(body) {
                    Some(v) => {
                        let t = parse_triage(&v, tasks.len());
                        let mut gone: BTreeSet<usize> = BTreeSet::new();
                        for (keep, others) in &t.merged {
                            let extra: Vec<String> = others
                                .iter()
                                .map(|m| format!("- {} ({})", tasks[m - 1].title, tasks[m - 1].source))
                                .collect();
                            let keep_key = tasks[keep - 1].key.clone();
                            for m in others {
                                state["triaged"][&tasks[m - 1].key] = json!(format!("merged:{keep_key}"));
                                gone.insert(*m);
                            }
                            let k = &mut tasks[keep - 1];
                            k.intent = format!("{}\n\n함께 나온 제안:\n{}", k.intent, extra.join("\n"));
                        }
                        for (n, id) in &t.dropped {
                            state["triaged"][&tasks[n - 1].key] = json!(id);
                            gone.insert(*n);
                        }
                        if !gone.is_empty() {
                            log(
                                st.ws.root(),
                                json!({"kind": "triage", "target": "", "to": "", "by": src,
                                "reason": format!("제안 {}개 중 합침 {} · 이미 있는 할 일과 겹쳐 뺌 {}", tasks.len(),
                                    t.merged.iter().map(|(_, o)| o.len()).sum::<usize>(), t.dropped.len())}),
                            );
                        }
                        tasks = tasks
                            .into_iter()
                            .enumerate()
                            .filter(|(i, _)| !gone.contains(&(i + 1)))
                            .map(|(_, t)| t)
                            .collect();
                    }
                    None => errors.push("정리: 답을 읽지 못해 제안을 그대로 둡니다".into()),
                }
            }
            Err(e) => errors.push(format!("정리: {e} — 제안을 그대로 둡니다")),
        }
    }
    // 출처별 상한
    let cap = |source: &str, title: &str| match source {
        "autopilot:review" => CAP_REVIEWS,
        "autopilot:advice" => CAP_ADVICE,
        "autopilot:competitor" => CAP_COMPETITOR,
        "autopilot:issues" => CAP_ISSUES,
        "autopilot:growth" => CAP_GROWTH,
        _ if title.starts_with("크래시") => CAP_CRASH,
        _ => CAP_DEFECTS,
    };
    let mut used: std::collections::BTreeMap<String, usize> = Default::default();
    tasks.retain(|t| {
        let bucket = if t.title.starts_with("크래시") { "crash".to_string() } else { t.source.clone() };
        let n = used.entry(bucket).or_default();
        *n += 1;
        *n <= cap(&t.source, &t.title)
    });
    tasks
}

/* 자가 관리 = 조사원 여럿 + 정리 담당 하나 (변경)
 * 변경 전 정책: 단계(할 일 정리 → 리뷰 → 크래시 → 코드 리뷰 → 경쟁 조사 → 조언 → 새 제품)가 차례로 돌며 각자 할 일·인사이트를 바로 쓰고
 *   상태 파일을 고쳤다. 그래서 한 바퀴 내내 분석 잠금을 쥐어 "AI 분석"이 30분 넘게 기다렸고, 출처끼리(리뷰의 "충전 속도"와
 *   경쟁 조사의 "충전 속도 표시") 겹치는 할 일이 따로 생겼다.
 * 변경 후 정책: 출시 동기화(빠름, AI 없음)만 먼저 한다. 그다음 조사원(할 일 정리·리뷰·크래시·코드 리뷰·조언·경쟁 조사·새 제품)이
 *   동시에 돌며 결과만 돌려준다(쓰지 않는다, 상태는 각자 사본에). 정리 담당이 제안을 모아 이미 있는 할 일·서로와 겹치는 것을
 *   AI(섹션 `triage`)로 합치거나 빼고 출처별 상한을 지킨 뒤, 분석 잠금을 짧게 잡고 최신 상태를 다시 읽어 조사원마다 자기 칸만 덮어
 *   한 번에 쓴다. 정리 AI 가 실패하면 제안을 그대로 쓴다(같은 열쇠만 걸러).
 * 변경 이유: 각자 조사하고 한 명이 최종 정리 (소유자 요청 2026-11-03). 웹 조사가 길어도 AI 분석이 막히지 않게.
 *   (2026-11-03 추가) 조사원에 이슈 정리(`issues`)가 더해졌다. settings.toml `sections_off` 에 든 섹션은 빈 결과를 내고
 *   (정리 담당을 끄면 AI 합치기 없이 같은 열쇠·출처별 상한만), `auto_research = false` 면 섹션 전부와 크래시·조언 제안을 건너뛰고
 *   출시 동기화만 한다.
 * 영향 범위: 자가 관리가 만드는 할 일·이동·인사이트·아이디어와 monitor/state.json (`triaged`: 합쳐지거나 빠진 제안 열쇠 → 이유,
 *   `issues_seen`: 제품 → 이슈 목록 지문). 결과 JSON 에 `from_issues`·`auto_research`·`sections_off`.
 *
 * (변경, 2026-12-09) 매 바퀴 규칙 정리·보고함 정리
 * 변경 전 정책: 할 일 정리는 AI 판정(하루 한 번)뿐이었고, 보고함 연결 정리(끝난 할 일의 보고 확인)는 수동 정리에서만 돌았다.
 * 변경 후 정책: 출시 동기화와 같은 짧은 잠금 안에서 매 바퀴(하루 제한과 무관) close_finished 로 작업 결과가 있는
 *   REVIEW·SHIP_READY 를 SHIPPED 로 닫는다. 쓰기를 마친 뒤 settle_desk 로 끝난 할 일의 보고를 확인 처리한다.
 *   auto_research=false·섹션 끔과 무관하게 돈다(모델을 쓰지 않는다). 설정 enabled=false 면 run 이 돌지 않아 그대로 쉰다.
 * 변경 이유: 에이전트가 마친 할 일은 규칙으로 닫는다 (사용자 결정 2026-12-09).
 * 영향 범위: change(REVIEW·SHIP_READY + review 문서)·desk(reported + 끝난 할 일). 결과 JSON 에 closed·desk_done. */
async fn run_inner(st: &Shared, t: &Tunables) -> Result<Value, String> {
    let root = st.ws.root().to_path_buf();
    let (v, _) = snapshot(st).await?;
    let products: Vec<Value> = v["products"].as_array().cloned().unwrap_or_default();
    // 출시 동기화 + 규칙 정리(작업 결과가 있는 REVIEW·SHIP_READY → SHIPPED). 둘 다 AI 없이 빠르고, 하루 제한 없이 매 바퀴
    let (synced, closed) = {
        let _g = st.portfolio.advising.lock().await;
        let ws = st.ws.clone();
        let prods = products.clone();
        let root2 = root.clone();
        tokio::task::spawn_blocking(move || (sync_releases(&ws, &root2, &prods), close_finished(&ws, &root2, None)))
            .await
            .map_err(|e| e.to_string())?
    };
    // 조사원 (동시에, 각자 상태 사본과 결과함). 꺼 둔 섹션은 빈 결과
    let base = advice::load_state(&root);
    let ps = &products;
    let pset = xita_harness::settings::load(&st.home).portfolio;
    let on = |id: &str| models::section_on(&pset, id);
    let (judge, reviews, code, issues_w, scout, ideas_w, grow) = tokio::join!(
        async {
            let (mut s, mut o) = (base.clone(), Outbox::default());
            if !on("judge") {
                return (s, o, 0);
            }
            let (n, e) = judge_tasks(st, ps, t.min_confidence, &mut s, &mut o, &JudgeOpts::default()).await;
            o.errors.extend(e);
            (s, o, n)
        },
        async {
            let (mut s, mut o, mut b) = (base.clone(), Outbox::default(), CAP_REVIEWS);
            if on("reviews") {
                let e = review_tasks(st, ps, &mut s, &mut b, &mut o).await;
                o.errors.extend(e);
            }
            (s, o)
        },
        async {
            let (mut s, mut o, mut b) = (base.clone(), Outbox::default(), CAP_DEFECTS);
            if on("code_review") {
                let (_, e) = code_review(st, ps, &mut s, &mut b, &mut o).await;
                o.errors.extend(e);
            }
            (s, o)
        },
        async {
            let (mut s, mut o, mut b) = (base.clone(), Outbox::default(), CAP_ISSUES);
            if on("issues") {
                let (_, e) = issue_tasks(st, ps, &mut s, &mut b, &mut o).await;
                o.errors.extend(e);
            }
            (s, o)
        },
        async {
            let (mut s, mut o, mut b) = (base.clone(), Outbox::default(), CAP_COMPETITOR);
            if on("research") {
                let (_, e) = research(st, ps, &mut s, &mut b, &mut o).await;
                o.errors.extend(e);
            }
            (s, o)
        },
        async {
            let (mut s, mut o) = (base.clone(), Outbox::default());
            if !on("discover") {
                return (s, o, 0);
            }
            let (n, e) = discover(st, ps, &mut s, &mut o).await;
            o.errors.extend(e);
            (s, o, n)
        },
        async {
            let (mut s, mut o, mut b) = (base.clone(), Outbox::default(), CAP_GROWTH);
            if on("growth") {
                let e = growth(st, ps, &mut s, &mut b, &mut o).await;
                o.errors.extend(e);
            }
            (s, o)
        },
    );
    // 크래시·조언 제안은 AI 없이 빠르다 (자동 조사 전체를 끄면 같이 쉰다)
    let mut quick = Outbox::default();
    if pset.auto_research != Some(false) {
        let (mut b_crash, mut b_adv) = (CAP_CRASH, CAP_ADVICE);
        crash_tasks(&st.ws, &products, &mut b_crash, &mut quick);
        advice_tasks(&st.ws, &base, &mut b_adv, &mut quick);
    }
    let (judge_s, judge_o, _) = judge;
    let (ideas_s, ideas_o, ideas) = ideas_w;
    // 조사원마다 자기 상태 칸
    let patches: Vec<(&Value, &[&str])> = vec![
        (&judge_s, &["judged"]),
        (&reviews.0, &["seen_reviews"]),
        (&code.0, &["reviewed"]),
        (&issues_w.0, &["issues_seen"]),
        (&scout.0, &["researched", "profiles"]),
        (&ideas_s, &["discovered"]),
        (&grow.0, &["grown"]),
    ];
    let boxes = [judge_o, reviews.1, code.1, issues_w.1, scout.1, ideas_o, grow.1, quick];
    let mut errors: Vec<String> = Vec::new();
    let (mut tasks, mut moves, mut docs) = (Vec::new(), Vec::new(), Vec::new());
    for b in boxes {
        errors.extend(b.errors);
        tasks.extend(b.tasks);
        moves.extend(b.moves);
        docs.extend(b.docs);
    }
    // 정리 담당
    let mut triaged = json!({});
    triaged["triaged"] = base["triaged"].clone();
    let tasks = triage(st, tasks, on("triage"), &mut triaged, &mut errors).await;
    // 한 번에 쓴다 (짧게 잠그고 최신 상태 위에 자기 칸만)
    let _g = st.portfolio.advising.lock().await;
    let mut moved = 0;
    for (id, to, why, by) in &moves {
        if move_task(&st.ws, &root, id, to, why, by).is_some() {
            moved += 1;
        }
    }
    let count = |src: &str| tasks.iter().filter(|t| t.source == src).count();
    let (from_review, from_advice, from_comp, from_issues) = (
        count("autopilot:review"),
        count("autopilot:advice"),
        count("autopilot:competitor"),
        count("autopilot:issues"),
    );
    let crashes = tasks.iter().filter(|t| t.source == "autopilot:quality" && t.title.starts_with("크래시")).count();
    let defects = count("autopilot:quality") - crashes;
    let from_growth = count("autopilot:growth");
    let mut made = 0;
    for t in &tasks {
        let Some(cid) = new_task(
            &st.ws,
            &root,
            Proposal {
                product: &t.product,
                title: &t.title,
                intent: &t.intent,
                goal: &t.goal,
                source: &t.source,
                key: &t.key,
                url: &t.url,
            },
        ) else {
            continue;
        };
        made += 1;
        t.extra.write(&st.ws, &cid);
        // 조언으로 만든 할 일은 보고함에도 남긴다 (화면의 '할 일로'·다음 바퀴가 같은 할 일을 또 만들지 않게)
        if t.source == "autopilot:advice"
            && let Some(aid) = t.key.strip_prefix("advice:")
        {
            let fallback = json!({"id": aid, "product": t.product, "kind": "work", "impact": "high",
                "title": t.title, "why": t.intent, "action": t.goal});
            crate::desk::record_auto_todo(&root, aid, &cid, &fallback);
        }
    }
    for (kind, id, d, summary, mut entry) in docs {
        match write(&st.ws, &kind, &id, d, &summary) {
            Ok(op) => {
                entry["op_id"] = json!(op);
                log(&root, entry);
            }
            Err(e) => errors.push(format!("{kind} {id}: {e}")),
        }
    }
    // 보고함: 이번 바퀴에 끝난 할 일(규칙 정리·AI 판정)의 보고를 확인 처리 — 수동 정리와 같은 규칙
    let desk_done = settle_desk(&st.ws, &root);
    // 새로 나간 제안을 성적표에 올린다
    if let Err(e) = super::outcomes::sync(&st.ws, &products) {
        errors.push(format!("성적표: {e}"));
    }
    let mut state = advice::load_state(&root);
    for (s, keys) in patches {
        for k in keys {
            state[*k] = s[*k].clone();
        }
    }
    state["triaged"] = triaged["triaged"].clone();
    state["last_autopilot"] = json!(xita_domain::store::now_iso());
    advice::save_state(&root, &state)?;
    let out = json!({"enabled": true, "synced": synced, "closed": closed, "judged": moved, "desk_done": desk_done, "new_tasks": made,
        "from_advice": from_advice, "from_reviews": from_review, "crashes": crashes, "defects": defects,
        "from_competitors": from_comp, "from_growth": from_growth, "from_issues": from_issues, "product_ideas": ideas,
        "auto_research": pset.auto_research != Some(false), "sections_off": pset.sections_off, "errors": errors});
    if synced + closed + moved + desk_done + made + ideas > 0 {
        let _ = st.ws.record_event(
            "AUTOPILOT",
            None,
            None,
            &format!(
                "자동 정리: 출시·버전 {synced} · 마친 일 닫음 {closed} · 할 일 정리 {moved} · 보고 정리 {desk_done} · 새 제안 {made} · 제품 아이디어 {ideas}"
            ),
            None,
        );
    }
    Ok(out)
}

/// 자동으로 한 일 하나를 되돌린다 (journal)
pub fn undo(ws: &Workspace, op_id: &str) -> Result<(), String> {
    ws.undo(Some(op_id)).map_err(|e| e.to_string())?;
    log(ws.root(), json!({"kind": "undo", "op_id": op_id, "reason": "사람이 되돌림", "by": "owner"}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 끝남 판정의 대상 단계: 에이전트 기록은 바로 닫고, 소유자 할 일은 출시 확인을 남긴다 (소유자 2026-11-28)
    /// 2026-12-09 부터 AI 판정은 IDEA·PLAN·BUILD 에만 쓰이므로 이 규칙도 그 단계에만 적용된다.
    /// 마친 일(작업 결과가 있는 REVIEW·SHIP_READY)은 origin 과 상관없이 close_finished 가 SHIPPED 로 닫는다(아래 테스트).
    #[test]
    fn done_judgement_closes_agent_records_but_keeps_owner_tasks() {
        assert_eq!(done_target(Some("agent")), "SHIPPED");
        assert_eq!(done_target(None), "SHIPPED", "출처 없는 옛 기록도 에이전트 몫으로 닫는다");
        assert_eq!(done_target(Some("owner")), "SHIP_READY");
    }

    /// AI 판정은 IDEA·PLAN·BUILD 만 — 마친 일(REVIEW·SHIP_READY)은 규칙이, 멈춘 일은 사람이 (사용자 결정 2026-12-09)
    #[test]
    fn judge_only_sees_work_before_review() {
        assert_eq!(JUDGE_STATUSES, &["IDEA", "PLAN", "BUILD"]);
        for s in ["REVIEW", "SHIP_READY", "PAUSED", "SHIPPED", "CANCELLED"] {
            assert!(!JUDGE_STATUSES.contains(&s), "{s} 는 AI 판정에 넣지 않는다");
        }
    }

    #[test]
    fn review_doc_points_to_its_task() {
        let mut r = Doc::default();
        r.set("change", "13");
        assert_eq!(review_change(&r).as_deref(), Some("13"), "change 필드가 정본");
        let mut by_id = Doc::default();
        by_id.set("id", "app-c-x-r12");
        assert_eq!(by_id.id(), "app-c-x-r12");
        assert_eq!(review_change(&by_id).as_deref(), Some("app-c-x"), "필드가 없으면 id 접미사");
        let mut other = Doc::default();
        other.set("id", "color-review");
        assert_eq!(review_change(&other), None, "-r 뒤가 숫자가 아니면 review 가 아니다");
        let idx = review_index(&[by_id.clone(), {
            let mut d = Doc::default();
            d.set("id", "app-c-x-r3");
            d
        }]);
        assert_eq!(idx.get("app-c-x").map(String::as_str), Some("app-c-x-r12"), "가장 큰 번호가 최근 결과");
    }

    /// 작업 결과가 있는 REVIEW·SHIP_READY 는 origin 과 상관없이 규칙으로 SHIPPED — 기록·되돌리기·보고함 정리까지
    #[test]
    fn finished_tasks_close_by_rule_regardless_of_origin() {
        let ws = ws("rule");
        let root = ws.root().to_path_buf();
        let task = |id: &str, product: &str, status: &str, origin: &str| {
            let mut c = Doc::default();
            c.set("product", product);
            c.set("name", format!("할 일 {id}"));
            c.set("status", status);
            c.set("origin", origin);
            ws.upsert("change", id, c).unwrap();
        };
        let review = |id: &str, change: &str| {
            let mut r = Doc::default();
            r.set("type", "review");
            r.set("change", change);
            r.set("status", "ready_for_review");
            ws.upsert("review", id, r).unwrap();
        };
        task("own-rev", "app", "REVIEW", "owner");
        task("own-ready", "app", "SHIP_READY", "owner");
        task("agent-ready", "app", "SHIP_READY", "agent");
        task("no-review", "app", "REVIEW", "owner");
        task("building", "app", "BUILD", "owner");
        task("other-app", "other", "REVIEW", "owner");
        review("own-rev-r1", "own-rev");
        review("own-rev-r2", "own-rev");
        review("own-ready-r1", "own-ready");
        review("agent-ready-r1", "agent-ready");
        review("building-r1", "building");
        review("other-app-r1", "other-app");
        // 보고함: 닫힐 할 일에 연결된 보고, 닫히지 않을 할 일에 연결된 보고
        crate::desk::update(&root, |d| {
            let rep = |change: &str| crate::desk::Entry {
                status: "reported".into(),
                change: Some(change.into()),
                ..Default::default()
            };
            d.advice.insert("d-closed".into(), rep("own-rev"));
            d.advice.insert("d-open".into(), rep("no-review"));
            Ok(())
        })
        .unwrap();

        assert_eq!(close_finished(&ws, &root, Some("app")), 3, "app 제품만: 소유자 2 + 에이전트 1");
        let status = |id: &str| ws.read("change", id).unwrap().unwrap().get_str("status").map(str::to_string);
        for id in ["own-rev", "own-ready", "agent-ready"] {
            assert_eq!(status(id).as_deref(), Some("SHIPPED"), "{id} 는 규칙으로 닫힌다");
        }
        assert_eq!(status("no-review").as_deref(), Some("REVIEW"), "작업 결과가 없으면 그대로");
        assert_eq!(status("building").as_deref(), Some("BUILD"), "BUILD 는 결과가 있어도 손대지 않는다");
        assert_eq!(status("other-app").as_deref(), Some("REVIEW"), "고른 제품 밖은 그대로");
        let note = ws.read("change", "own-rev").unwrap().unwrap().get_str("last_note").unwrap_or_default().to_string();
        assert!(note.contains("own-rev-r2"), "근거에 가장 최근 review id: {note}");

        // 기록: by=rule, 근거에 review id, 되돌리기 op_id
        let log = recent(&root, 20);
        let moves: Vec<&Value> = log.iter().filter(|e| e["kind"] == "move").collect();
        assert_eq!(moves.len(), 3);
        assert!(moves.iter().all(|e| e["by"] == "rule" && e["to"] == "SHIPPED" && e["op_id"].is_string()));
        assert!(moves.iter().any(|e| e["target"] == "own-ready"
            && e["from"] == "SHIP_READY"
            && e["reason"].as_str().is_some_and(|r| r.contains("own-ready-r1"))));

        // 보고함 연결 정리가 이어받는다
        assert_eq!(settle_desk(&ws, &root), 1);
        let desk = crate::desk::load(&root);
        assert_eq!(desk.advice["d-closed"].status, "done", "닫힌 할 일의 보고는 확인 처리");
        assert_eq!(desk.advice["d-open"].status, "reported", "아직 열린 할 일의 보고는 그대로");

        // 전체 범위로 다시 돌면 남은 다른 제품 것만, 또 돌면 할 일 없음
        assert_eq!(close_finished(&ws, &root, None), 1);
        assert_eq!(close_finished(&ws, &root, None), 0, "이미 닫힌 것은 다시 옮기지 않는다");

        // 보고함에서 되돌리기 — 이전 상태로 돌아온다
        let op = moves.iter().find(|e| e["target"] == "own-ready").unwrap()["op_id"].as_str().unwrap().to_string();
        undo(&ws, &op).unwrap();
        assert_eq!(status("own-ready").as_deref(), Some("SHIP_READY"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn growth_reply_becomes_a_diagnosis_and_ready_to_use_proposals() {
        let ws = ws("growth");
        let v = json!({"bottleneck": "traffic", "diagnosis": "28일 방문 12명뿐입니다.", "tasks": [
            {"title": "검색 제목 바꾸기", "kind": "store", "impact": "high", "why": "방문 12명", "action": "제목 교체",
             "draft": "버스 도착 알림", "expected": "검색 방문 증가", "metric": "스토어 방문"},
            {"title": "초안 없는 말뿐인 제안", "kind": "marketing", "action": "홍보하기", "draft": " "},
        ]});
        let (mut out, mut budget) = (Outbox::default(), CAP_GROWTH);
        growth_result("app", &v, "m", &[], &mut budget, &mut out);
        assert_eq!((out.tasks.len(), out.docs.len(), budget), (1, 1, CAP_GROWTH - 1), "초안이 없으면 내지 않는다");
        assert!(out.docs[0].2.body.contains("병목: 유입"));
        let extra = out.tasks[0].extra.clone();
        apply_tasks(&ws, out);
        let c = ws.list("change").unwrap().remove(0);
        extra.write(&ws, c.id());
        let c = ws.read("change", c.id()).unwrap().unwrap();
        assert_eq!((c.get_str("proposal_kind"), c.get_str("metric")), (Some("store"), Some("스토어 방문")));
        assert!(c.get_str("goal").unwrap().ends_with("초안:\n버스 도착 알림"));
        // 같은 제안은 다시 내지 않는다
        let mut again = Outbox::default();
        growth_result("app", &v, "m", &[c], &mut budget, &mut again);
        assert!(again.tasks.is_empty());
        let bad = Extra::from_reply(&json!({"kind": "??", "impact": "huge"}));
        assert!(bad.kind.is_empty() && bad.impact.is_empty(), "모르는 값은 버린다");
        let _ = std::fs::remove_dir_all(ws.root());
    }

    fn apply_tasks(ws: &Workspace, out: Outbox) {
        for t in out.tasks {
            new_task(
                ws,
                ws.root(),
                Proposal {
                    product: &t.product,
                    title: &t.title,
                    intent: &t.intent,
                    goal: &t.goal,
                    source: &t.source,
                    key: &t.key,
                    url: "",
                },
            );
        }
    }

    #[test]
    fn issue_fingerprint_ignores_order_and_lines_link_issues() {
        let a =
            json!({"key": "#1", "title": "Crash on start", "state": "open", "url": "https://github.com/o/r/issues/1"});
        let b =
            json!({"key": "ENG-2", "title": "Dark mode", "state": "Todo", "url": "https://linear.app/t/issue/ENG-2"});
        assert_eq!(issues_hash(&[a.clone(), b.clone()]), issues_hash(&[b.clone(), a.clone()]), "순서는 상관없다");
        let mut b2 = b.clone();
        b2["state"] = json!("In Progress");
        assert_ne!(issues_hash(&[a.clone(), b.clone()]), issues_hash(&[a.clone(), b2]), "상태가 바뀌면 다시 정리");
        let list = [a, b];
        assert_eq!(
            issue_line(&list, "#1", "[high] 첫 화면"),
            "- [#1](https://github.com/o/r/issues/1) Crash on start — [high] 첫 화면\n"
        );
        assert_eq!(issue_line(&list, "#9", "없는 이슈"), "- #9 — 없는 이슈\n", "모르는 열쇠는 주소 없이");
    }

    #[test]
    fn triage_answer_merges_and_drops_safely() {
        let v = json!({"keep": [{"n": 1, "merged": [3, 3, 9, 1]}, {"n": 3, "merged": [2]}, {"n": 4, "merged": []}],
            "drop": [{"n": 2, "existing": "app-c-1"}, {"n": 3, "existing": "x"}, {"n": 5}]});
        let t = parse_triage(&v, 5);
        assert_eq!(
            t.merged,
            vec![(1, vec![3])],
            "겹친 번호·범위 밖·자기 자신은 빼고, 이미 합쳐진 3 은 다시 살리지 않는다"
        );
        assert_eq!(t.dropped, vec![(2, "app-c-1".to_string())], "합쳐진 3 은 다시 빼지 않고, id 없는 5 는 무시");
        assert_eq!(parse_triage(&json!({}), 3), Triage::default(), "답이 비면 모두 살린다");
    }

    fn ws(name: &str) -> Workspace {
        let root = std::env::temp_dir().join(format!("xita-autopilot-{name}-{}", xita_domain::store::uniq_suffix()));
        let ws = Workspace::open(&root);
        let mut p = Doc::default();
        p.set("name", "App");
        ws.upsert("product", "app", p).unwrap();
        ws
    }

    #[test]
    fn store_build_releases_planned_release_and_ships_its_tasks() {
        let ws = ws("rel");
        let root = ws.root().to_path_buf();
        for (id, st) in [("t1", "REVIEW"), ("t2", "SHIP_READY"), ("t3", "BUILD")] {
            let mut c = Doc::default();
            c.set("product", "app");
            c.set("name", id);
            c.set("status", st);
            ws.upsert("change", id, c).unwrap();
        }
        let mut r = Doc::default();
        r.set("product", "app");
        r.set("name", "1.2.0");
        r.set("version_label", "1.2.0");
        r.set("status", "PLANNED");
        r.set("notes", "Android AAB versionCode 91");
        r.set("change_ids", "t1;t2");
        ws.upsert("release", "app-1-2-0", r).unwrap();
        let mut r2 = Doc::default();
        r2.set("product", "app");
        r2.set("name", "1.3.0");
        r2.set("status", "PLANNED");
        ws.upsert("release", "app-1-3-0", r2).unwrap();
        let products = vec![
            json!({"id": "app", "store": {"tracks": {"production": 91}}, "local": {"version_code": 95, "version_name": "1.3.0"}}),
        ];
        let n = sync_releases(&ws, &root, &products);
        assert_eq!(n, 3, "release + 2 tasks; version not touched (store behind local)");
        assert_eq!(ws.read("release", "app-1-2-0").unwrap().unwrap().get_str("status"), Some("RELEASED"));
        assert_eq!(
            ws.read("release", "app-1-3-0").unwrap().unwrap().get_str("status"),
            Some("PLANNED"),
            "1.3.0 not in store yet"
        );
        assert_eq!(ws.read("change", "t1").unwrap().unwrap().get_str("status"), Some("SHIPPED"));
        assert_eq!(ws.read("change", "t3").unwrap().unwrap().get_str("status"), Some("BUILD"));
        // 스토어가 로컬을 따라잡으면 이름이 같은 출시와 제품 버전
        let caught = vec![
            json!({"id": "app", "store": {"tracks": {"production": 95}}, "local": {"version_code": 95, "version_name": "1.3.0"}}),
        ];
        assert_eq!(sync_releases(&ws, &root, &caught), 1, "the release sets the product version too");
        assert_eq!(ws.read("release", "app-1-3-0").unwrap().unwrap().get_str("status"), Some("RELEASED"));
        assert_eq!(ws.read("product", "app").unwrap().unwrap().get_str("version"), Some("1.3.0"));
        assert_eq!(sync_releases(&ws, &root, &caught), 0, "nothing left to do");
        let log = recent(&root, 10);
        assert!(log.iter().any(|e| e["kind"] == "release") && log.iter().all(|e| e["op_id"].is_string()));
        // 되돌리기
        let op = log.iter().find(|e| e["kind"] == "move").unwrap()["op_id"].as_str().unwrap().to_string();
        undo(&ws, &op).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn advice_becomes_a_task_once() {
        let ws = ws("adv");
        let root = ws.root().to_path_buf();
        let report = json!({"at": "x", "advice": [
            {"id": "a1", "product": "app", "kind": "revenue", "impact": "high", "title": "광고 위치 바꾸기", "why": "eCPM 하락", "action": "배너를 하단으로"},
            {"id": "a2", "product": "app", "kind": "revenue", "impact": "low", "title": "작은 것", "why": "", "action": ""},
            {"id": "a3", "product": "app", "kind": "feature", "impact": "high", "title": "숨긴 것", "why": "", "action": ""},
        ]});
        advice::save_report(&root, &report).unwrap();
        let state = json!({"dismissed": {"a3": "now"}});
        let mut budget = 6;
        let mut out = Outbox::default();
        assert_eq!(advice_tasks(&ws, &state, &mut budget, &mut out), 1);
        assert!(ws.list("change").unwrap().is_empty(), "조사원은 쓰지 않는다");
        apply_tasks(&ws, out);
        assert_eq!(advice_tasks(&ws, &state, &mut budget, &mut Outbox::default()), 0, "same advice is not added twice");
        let c = ws.list("change").unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].get_str("source"), Some("autopilot:advice"));
        assert_eq!(c[0].get_str("goal"), Some("배너를 하단으로"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn desk_decisions_block_advice_tasks_and_auto_tasks_are_recorded() {
        use crate::desk::{Step, apply, load, update};
        let ws = ws("desk");
        let root = ws.root().to_path_buf();
        let a = |id: &str| json!({"id": id, "product": "app", "kind": "revenue", "impact": "high", "title": format!("조언 {id}"), "why": "근거", "action": "할 일"});
        advice::save_report(&root, &json!({"at": "x", "advice": [a("h1"), a("h2"), a("h3"), a("h4")]})).unwrap();
        let at = "2026-11-13T00:00:00.000Z";
        update(&root, |d| {
            apply(d, "h1", Some(&a("h1")), Step::Todo { change: "app-x".into() }, "owner", at)?;
            apply(d, "h2", Some(&a("h2")), Step::Delete { reason: "wrong".into(), note: String::new() }, "owner", at)?;
            apply(d, "h3", Some(&a("h3")), Step::Queue, "owner", at)?;
            apply(d, "h3", None, Step::Processing, "xita", at)
        })
        .unwrap();
        let mut out = Outbox::default();
        assert_eq!(advice_tasks(&ws, &json!({}), &mut 6, &mut out), 1, "보고함에서 할 일·삭제·처리 중인 조언은 빼고");
        let t = out.tasks.pop().unwrap();
        assert_eq!(t.key, "advice:h4");
        let cid = new_task(
            &ws,
            &root,
            Proposal {
                product: &t.product,
                title: &t.title,
                intent: &t.intent,
                goal: &t.goal,
                source: &t.source,
                key: &t.key,
                url: "",
            },
        )
        .unwrap();
        crate::desk::record_auto_todo(&root, "h4", &cid, &json!({}));
        let e = load(&root).advice["h4"].clone();
        assert_eq!((e.status.as_str(), e.change.as_deref()), ("todo", Some(cid.as_str())));
        assert_eq!(e.item["title"], "조언 h4", "보고서에서 떠 둔다");
        assert_eq!(e.history.last().unwrap().by, "xita");
        assert_eq!(advice_tasks(&ws, &json!({}), &mut 6, &mut Outbox::default()), 0, "다시 만들지 않는다");
        // 처리 줄에 있는 조언은 자동 할 일이 덮지 않는다
        crate::desk::record_auto_todo(&root, "h3", "app-y", &json!({}));
        assert_eq!(load(&root).advice["h3"].status, "processing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn play_listing_and_search_parse() {
        let html = r#"<meta property="og:title" content="소음측정기 (Sound Meter) - Google Play 앱"><meta property="og:description" content="짧은 설명">
<div itemprop="starRating"><div class="TT9eCd" role="img" aria-label="별표 5개 만점에 4.7개를 받았습니다."></div></div><div class="g1rdde">리뷰 18.7만개</div>
<div class="ClM7O">1,000만+</div><div class="g1rdde">다운로드</div><span class="UIuSk">광고 포함</span><span class="UIuSk">인앱 구매</span>
<div data-g-id="description" class="x">소음을 <b>dB</b>로 표시&amp;기록</div>"#;
        let l = parse_listing("com.x.decibel", html).unwrap();
        assert_eq!(l.title, "소음측정기 (Sound Meter)");
        assert_eq!(l.rating, Some(4.7));
        assert_eq!(l.reviews.as_deref(), Some("18.7만"));
        assert_eq!(l.downloads.as_deref(), Some("1,000만+"));
        assert!(l.ads && l.in_app);
        assert_eq!(l.description, "소음을 dB 로 표시&기록");
        let ids = parse_search(
            r#"<a href="/store/apps/details?id=com.a.b">x</a><a href="/store/apps/details?id=com.a.b&x">y</a><a href="/store/apps/details?id=kr.c_d.e">"#,
        );
        assert_eq!(ids, vec!["com.a.b", "kr.c_d.e"]);
        assert!(
            same_developer("com.example.level", "com.example.noisemeter")
                && !same_developer("com.other.decibel", "com.example.noisemeter")
        );
        assert_eq!(urlencode("소음 측정"), "%EC%86%8C%EC%9D%8C%20%EC%B8%A1%EC%A0%95");
    }

    #[test]
    fn github_trending_rows() {
        let html = r#"<article class="Box-row"><h2 class="h3"><a href="/owner/repo" class="x">owner / repo</a></h2><p class="col-9 color-fg-muted my-1 pr-4">
  A <b>fast</b> tool
</p></article><article class="Box-row"><h2><a href="/a/b">a/b</a></h2></article>"#;
        let rows = parse_github_trending(html);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["repo"], "owner/repo");
        assert_eq!(rows[0]["description"], "A fast tool");
        assert_eq!(rows[1]["description"], "");
    }

    #[test]
    fn crash_issues_become_tasks_once() {
        let ws = ws("crash");
        let products = vec![json!({"id": "app", "vitals": {"issues": [
            {"cause": "NullPointerException", "location": "MainActivity.kt", "reports": 12, "users": 9},
            {"cause": "ANR in input", "location": "", "reports": 3, "users": 2},
            {"cause": "rare", "location": "", "reports": 1, "users": 1},
        ]}})];
        let mut budget = 12;
        let mut out = Outbox::default();
        assert_eq!(crash_tasks(&ws, &products, &mut budget, &mut out), 2, "top two by reports");
        apply_tasks(&ws, out);
        assert_eq!(crash_tasks(&ws, &products, &mut budget, &mut Outbox::default()), 0);
        let c = ws.list("change").unwrap();
        assert!(c.iter().any(|d| d.get_str("name") == Some("크래시 수정: NullPointerException")
            && d.get_str("source") == Some("autopilot:quality")));
        let _ = std::fs::remove_dir_all(ws.root());
    }

    #[test]
    fn release_target_reads_field_or_notes() {
        let mut d = Doc::default();
        d.set("notes", "Android AAB versionCode 91 · Mac DMG");
        assert_eq!(release_target(&d), Some(91));
        d.set("version_code", 120u64);
        assert_eq!(release_target(&d), Some(120));
        assert!(label_matches("v1.2.0", "1.2.0") && !label_matches("", "1.2.0"));
    }

    #[test]
    fn product_docs_follow_repo_parent_and_workspace_docs() {
        let root = std::env::temp_dir().join(format!("xita-ap-docs-{}", xita_domain::store::uniq_suffix()));
        let app = root.join("SampleApp/AndroidApp");
        std::fs::create_dir_all(app.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("SampleApp/docs")).unwrap();
        // 옛 planner 폴더가 있어도 더는 읽지 않는다
        std::fs::create_dir_all(root.join("planner/specs")).unwrap();
        std::fs::write(root.join("planner/specs/09-sample-app.md"), "옛 planner 기획서").unwrap();
        std::fs::write(app.join("README.md"), "앱 README").unwrap();
        std::fs::write(app.join("docs/arch.md"), "구조 문서").unwrap();
        std::fs::write(root.join("SampleApp/README.md"), "제품 README: 샘플 앱 설명").unwrap();

        let ws = Workspace::open(root.join("ws"));
        let doc = |product: &str, kind: &str, name: &str, body: &str| {
            let mut d = xita_domain::Doc::default();
            d.set("product", product);
            d.set("kind", kind);
            d.set("name", name);
            d.body = body.into();
            ws.upsert("artifact", &format!("{product}-{name}"), d).unwrap();
        };
        doc("sample-app", "spec", "spec", "workspace 기획서");
        doc("other-tool", "spec", "spec", "다른 제품");
        doc("sample-app", xita_domain::listing::KIND, "listing", "스토어 문구");

        let p = json!({"id": "sample-app", "name": "SampleApp", "repo_path": app.display().to_string()});
        let d = product_docs("xita 본문", &workspace_docs(&ws, "sample-app"), &p);
        for want in ["xita 본문", "앱 README", "구조 문서", "제품 README", "workspace 기획서"] {
            assert!(d.contains(want), "{want} 빠짐: {d}");
        }
        assert!(!d.contains("다른 제품"));
        assert!(!d.contains("옛 planner 기획서"), "planner 폴더에 기대지 않는다");
        assert!(!d.contains("스토어 문구"), "등록정보는 뺀다");
        let other = json!({"id": "x", "name": "X", "repo_path": app.display().to_string()});
        assert!(!product_docs("", &[], &other).contains("제품 README"), "위 폴더는 이름이 같을 때만");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn platforms_and_store_rows() {
        let p = json!({"app_type": "ANDROID", "components": [{"app_type": "MACOS"}, {"app_type": "ANDROID"}, {"app_type": "OTHER"}]});
        assert_eq!(our_platforms(&p), vec!["android", "mac"]);
        let v = json!({"results": [{"trackName": "Mirror", "bundleId": "a.b", "averageUserRating": 4.17408, "userRatingCount": 247,
            "formattedPrice": "무료", "trackViewUrl": "https://apps.apple.com/x", "description": "d"}]});
        let rows = parse_itunes(&v, "mac");
        assert_eq!((rows[0]["platform"].as_str(), rows[0]["rating"].as_f64()), (Some("mac"), Some(4.2)));
        let charts = json!({"feed": {"results": [{"name": "베리필름", "artistName": "K", "genres": [{"name": "사진"}], "url": "u"}]}});
        assert_eq!(parse_charts(&charts)[0]["genre"], "사진");
        let prof = json!({"queries": {"ios": ["화면 미러링", " ", "screen mirror", "x"]}});
        assert_eq!(queries(&prof, "ios"), vec!["화면 미러링", "screen mirror"]);
        assert!(queries(&prof, "web").is_empty());
    }

    #[test]
    fn same_product_from_store_and_aside_merges_once() {
        let found = vec![
            json!({"platform": "android", "source": "play", "name": "CPU X - 폰 및 시스템 정보", "id": "com.abs.cpu_z_advance",
                "url": "https://play.google.com/store/apps/details?id=com.abs.cpu_z_advance"}),
            json!({"platform": "ios", "source": "app_store", "name": "FoxPeek - 기기 사양 확인",
                "url": "https://apps.apple.com/kr/app/foxpeek/id6786934374?uo=4"}),
        ];
        let web = vec![
            json!({"platform": "android", "source": "aside", "name": "CPU X - Device & System info", "pricing": "무료",
                "complaints": ["광고"], "url": "https://play.google.com/store/apps/details?id=com.abs.cpu_z_advance&hl=en"}),
            json!({"platform": "ios", "source": "aside", "name": "FoxPeek: Device Specs", "url": "https://apps.apple.com/us/app/foxpeek-device-specs/id6786934374"}),
            json!({"platform": "web", "source": "aside", "name": "HWiNFO", "url": "https://www.hwinfo.com/"}),
            json!({"platform": "web", "source": "aside", "name": "HWiNFO site", "url": "https://hwinfo.com"}),
        ];
        let m = merge_candidates(found, web);
        assert_eq!(m.len(), 3, "{m:#?}");
        assert_eq!((m[0]["pricing"].as_str(), m[0]["also"].as_str()), (Some("무료"), Some("aside")));
        assert_eq!(m[0]["name"], "CPU X - 폰 및 시스템 정보", "스토어 행이 남는다");
        let refs: Vec<&str> = m.iter().filter_map(|c| c["ref"].as_str()).collect();
        assert_eq!(refs, vec!["c1", "c2", "c3"]);
        assert_eq!(candidate_key(&json!({"name": "A b!"})), "name:ab");
    }
}
