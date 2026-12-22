//! 저장소 실측 (읽기 전용): gradle 버전·패키지명, 광고 ID, git 상태, 미배포 커밋, 앱 종류 추정.
//!
//! 옛 TS `portfolio/inspect.ts` 를 옮겼다. 폴더 내용을 읽기만 하고 `git` 은 조회 명령만 부른다.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// gradle `versionCode` 의 모양
#[derive(Debug, Clone, PartialEq)]
pub enum VersionCode {
    /// `versionCode = 104`
    Literal(u64),
    /// `versionCode = gitCommitCount() + 100` → 커밋 수 + 오프셋
    GitCount(u64),
}

/// `app/build.gradle(.kts)` 에서 읽은 값
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Gradle {
    pub package: Option<String>,
    pub version_name: Option<String>,
    pub version_code: Option<VersionCode>,
    /// versionCode 식을 못 읽었을 때 이름이 …VersionCode 인 숫자 상수 (표시용, 미배포 계산에는 안 쓴다)
    pub version_code_base: Option<u64>,
}

/* 변경 전 정책: Kotlin DSL(`name = <식>`)만 읽었다.
 * 변경 후 정책: Groovy(`name "값"`·`name 118`·`name '값'`)도 읽는다. 이름 바로 뒤는 공백이나 `=` 여야 한다.
 * 변경 이유: `app/build.gradle`(Groovy) 앱은 패키지명·버전을 못 찾아 스토어 정보가 비었다 (사용자 지적).
 * 영향 범위: 저장소 실측의 패키지명·버전. */
/// 한 줄 주석을 떼고 `name = <식>` (Kotlin) 또는 `name <식>` (Groovy) 이면 식을 돌려준다
/// (`versionCode를` 같은 주석 문장은 안 걸린다)
pub(crate) fn assigned<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let code = line.split("//").next().unwrap_or_default().trim();
    let rest = code.strip_prefix(name)?;
    if !rest.starts_with([' ', '\t', '=']) {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim();
    (!rest.is_empty()).then_some(rest)
}

fn quoted(expr: &str) -> Option<String> {
    let q = expr.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let s = &expr[1..];
    let end = s.find(q)?;
    Some(s[..end].to_string()).filter(|v| !v.is_empty())
}

/* 변경 전 정책: versionCode·versionName 이 글자 그대로(숫자·문자열·gitCommitCount())일 때만 읽었다.
 * 변경 후 정책: 변수 이름이면 같은 파일의 `val 이름 = 값` 을 따라간다. 그래도 모르면 이름에 VersionCode·VersionName 이
 *   들어간 상수(`val devBaseVersionCode = 88`)를 쓴다 — 보통 스토어에 낸 기준 버전이다.
 * 변경 이유: 앵커 계산처럼 자체 식을 쓰는 앱은 버전이 비어 보였다 (사용자 지적).
 * 영향 범위: 저장소 실측 버전 표시. 기준 상수로 읽은 versionCode 는 미배포 계산(version_code 매핑)에 쓰지 않는다. */
pub fn parse_gradle(text: &str) -> Gradle {
    let mut g = Gradle::default();
    let mut code_expr = None;
    let mut name_expr = None;
    for line in text.lines() {
        if g.package.is_none()
            && let Some(e) = assigned(line, "applicationId")
        {
            g.package = quoted(e);
        }
        if name_expr.is_none()
            && let Some(e) = assigned(line, "versionName")
        {
            name_expr = Some(e.to_string());
        }
        if code_expr.is_none()
            && let Some(e) = assigned(line, "versionCode")
        {
            code_expr = Some(e.to_string());
        }
    }
    let vals = gradle_vals(text);
    let follow = |e: &str| vals.get(e.trim()).cloned().unwrap_or_else(|| e.trim().to_string());
    g.version_name = name_expr.as_deref().map(follow).and_then(|e| quoted(&e));
    g.version_code = code_expr.as_deref().map(follow).and_then(|e| parse_version_code(&e));
    if g.version_name.is_none() {
        g.version_name = vals.iter().find(|(k, _)| k.ends_with("VersionName")).and_then(|(_, v)| quoted(v));
    }
    if g.version_code.is_none() {
        g.version_code_base = vals
            .iter()
            .find(|(k, _)| k.ends_with("VersionCode"))
            .and_then(|(_, v)| v.chars().all(|c| c.is_ascii_digit()).then(|| v.parse().ok()).flatten());
    }
    g
}

/// 파일 맨 위 수준의 `val 이름 = 값` (Kotlin) · `def 이름 = 값` (Groovy)
fn gradle_vals(text: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for line in text.lines() {
        let code = line.split("//").next().unwrap_or_default().trim();
        let Some(rest) = code.strip_prefix("val ").or_else(|| code.strip_prefix("def ")) else { continue };
        let Some((name, value)) = rest.split_once('=') else { continue };
        let name = name.split(':').next().unwrap_or("").trim();
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.entry(name.to_string()).or_insert_with(|| value.trim().to_string());
        }
    }
    out
}

/// 숫자 하나 또는 `gitCommitCount()` (+ N). 그 밖의 식(앵커 계산 등)은 모른다
fn parse_version_code(expr: &str) -> Option<VersionCode> {
    let e = expr.trim();
    if !e.is_empty() && e.chars().all(|c| c.is_ascii_digit()) {
        return e.parse().ok().map(VersionCode::Literal);
    }
    let rest = e.strip_prefix("gitCommitCount()")?.trim();
    if rest.is_empty() {
        return Some(VersionCode::GitCount(0));
    }
    let n = rest.strip_prefix('+')?.trim();
    n.chars().all(|c| c.is_ascii_digit()).then(|| n.parse().ok().map(VersionCode::GitCount)).flatten()
}

/// `AndroidManifest.xml` 의 AdMob APPLICATION_ID
pub fn manifest_admob_id(text: &str) -> Option<String> {
    let at = text.find("com.google.android.gms.ads.APPLICATION_ID")?;
    let rest = &text[at..];
    let v = rest.find("android:value=\"")?;
    let s = &rest[v + "android:value=\"".len()..];
    let end = s.find('"')?;
    Some(s[..end].to_string()).filter(|v| !v.is_empty())
}

/// Google 이 문서에 공개한 테스트 퍼블리셔
pub const TEST_PUBLISHER: &str = "ca-app-pub-3940256099942544";

/// 저장소 맨 위가 아닌 하위 폴더(모노레포의 구성)면 그 폴더 기록으로 한정한다 (`-- .`)
pub fn git_here(dir: &Path, args: &[&str]) -> Option<String> {
    let top = git(dir, &["rev-parse", "--show-toplevel"]).map(|t| PathBuf::from(t.trim()));
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let sub = top.is_some_and(|t| canon(&t) != canon(dir));
    let mut a = args.to_vec();
    if sub {
        a.extend(["--", "."]);
    }
    git(dir, &a)
}

pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

pub fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(p),
    }
}

/// 제품을 이루는 앱 하나 (모노레포면 여럿)
#[derive(Debug, Clone, PartialEq)]
pub struct Component {
    /// 폴더 이름 (모노레포 맨 위면 그 폴더 이름)
    pub name: String,
    pub dir: PathBuf,
    /// 맨 위 폴더에서의 상대 경로 (`.` = 맨 위)
    pub rel: String,
    pub app_type: &'static str,
}

const SKIP_DIRS: &[&str] = &[
    "build",
    "dist",
    "node_modules",
    "target",
    "docs",
    "downloads",
    "vendor",
    "Pods",
    "DerivedData",
    "out",
    "coverage",
    "artifacts",
    "scripts",
    "assets",
    "tmp",
];
const CONTAINER_DIRS: &[&str] = &["apps", "packages", "services", "clients", "platforms"];

fn type_rank(t: &str) -> u8 {
    match t {
        "ANDROID" | "IOS" => 0,
        "MACOS" => 1,
        "WEB" => 2,
        "SERVER" => 3,
        "CLI" => 4,
        "LIBRARY" => 5,
        _ => 6,
    }
}

/// 폴더 바로 아래(와 apps·packages 같은 묶음 폴더 한 단계 더)에서 앱 단위를 찾는다
pub fn scan_components(root: &Path) -> Vec<Component> {
    let mut found = Vec::new();
    let mut subdirs: Vec<PathBuf> =
        std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    subdirs.sort();
    for d in subdirs {
        let name = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        if CONTAINER_DIRS.contains(&name.as_str()) {
            found.extend(scan_components(&d).into_iter().map(|mut c| {
                c.rel = format!("{name}/{}", c.rel);
                c
            }));
            continue;
        }
        let t = detect_type(&d);
        if t != "OTHER" {
            found.push(Component { name: name.clone(), dir: d, rel: name, app_type: t });
        }
    }
    let root_type = detect_type(root);
    // 맨 위가 앱이면 넣는다. 다만 하위 앱이 있는 웹·CLI 맨 위는 작업공간 설정일 뿐이라 뺀다
    if root_type != "OTHER" && (found.is_empty() || ["ANDROID", "IOS", "MACOS"].contains(&root_type)) {
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        found.insert(0, Component { name, dir: root.to_path_buf(), rel: ".".into(), app_type: root_type });
    }
    found
}

/* 변경 전 정책: 제품 = 저장소 폴더 하나 = 앱 하나로 보고, 그 폴더만 실측했다.
 * 변경 후 정책: 제품 폴더(또는 그 폴더가 든 git 저장소의 맨 위에 앱이 둘 이상이면 그 맨 위)에서 앱 단위(구성)를 모두 찾는다.
 *   폴더가 저장소 여럿을 담은 묶음 폴더여도 된다 (예: core·desktop). 대표 구성은 제품 폴더 자신, 없으면 모바일 → macOS → 웹 → …
 * 변경 이유: 앱·모바일·웹·CLI 가 한 제품인 모노레포도 표시하기 위해 (사용자 요청).
 * 영향 범위: 현황의 components·대표 구성 값. 구성마다 git 기록은 그 폴더로 한정한다. */
/// (맨 위 폴더, 구성들). 대표 구성이 맨 앞
pub fn components(repo: &Path) -> (PathBuf, Vec<Component>) {
    // git 은 심볼릭 링크를 푼 경로를 돌려주므로 같은 기준으로 비교한다
    let canon = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let repo = canon.as_path();
    let mut root = repo.to_path_buf();
    let mut comps = scan_components(repo);
    // 위로 올라갈 후보: 이 폴더가 든 git 저장소의 맨 위, 또는 (이 폴더가 따로 된 저장소면) 부모 폴더가 든 저장소의 맨 위.
    // 부모가 git 저장소가 아니면(앱 여럿을 모아 둔 작업 폴더) 올라가지 않는다
    let top_of = |d: &Path| {
        git(d, &["rev-parse", "--show-toplevel"]).map(|t| {
            let t = PathBuf::from(t.trim());
            t.canonicalize().unwrap_or(t)
        })
    };
    let mut ups: Vec<PathBuf> = top_of(repo).into_iter().filter(|t| t != repo).collect();
    if let Some(parent) = repo.parent() {
        ups.extend(top_of(parent));
    }
    for top in ups {
        let up = scan_components(&top);
        if top.is_dir() && up.len() >= 2 && up.iter().any(|c| c.dir == repo) {
            root = top;
            comps = up;
            break;
        }
    }
    if comps.is_empty() {
        let name = repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        comps.push(Component { name, dir: repo.to_path_buf(), rel: ".".into(), app_type: detect_type(repo) });
    }
    comps.sort_by_key(|c| (c.dir != repo, type_rank(c.app_type), c.rel.clone()));
    (root, comps)
}

/// 저장소에서 앱 종류를 짐작한다 (제품에 `app_type` 이 없을 때)
pub fn detect_type(dir: &Path) -> &'static str {
    let has = |f: &str| dir.join(f).exists();
    if has("gradlew") && (has("app/build.gradle.kts") || has("app/build.gradle")) {
        return "ANDROID";
    }
    let xcode = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.ends_with(".xcodeproj") || n.ends_with(".xcworkspace")
            })
        })
        .unwrap_or(false);
    if has("Package.swift") || xcode {
        return "MACOS";
    }
    if has("package.json") {
        return "WEB";
    }
    if has("Cargo.toml") || has("go.mod") {
        return "CLI";
    }
    "OTHER"
}

/// Apple 앱의 bundle id 와 버전 (Info.plist 또는 Xcode 프로젝트)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Apple {
    pub bundle_id: Option<String>,
    pub version: Option<String>,
}

/// plist 에서 `<key>k</key>` 다음 `<string>` 값 (`$(…)` 변수는 버린다)
fn plist_value(text: &str, key: &str) -> Option<String> {
    let at = text.find(&format!("<key>{key}</key>"))?;
    let rest = &text[at..];
    let s = rest.find("<string>")? + "<string>".len();
    let e = rest[s..].find("</string>")?;
    let v = rest[s..s + e].trim();
    (!v.is_empty() && !v.contains("$(")).then(|| v.to_string())
}

/// pbxproj 의 `KEY = 값;` 중 첫 값 (테스트 타깃·변수는 건너뛴다)
fn pbx_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let v = l.trim().strip_prefix(key)?.trim_start().strip_prefix('=')?.trim().trim_end_matches(';').trim();
        let v = v.trim_matches('"');
        (!v.is_empty() && !v.contains("$(") && !v.to_lowercase().ends_with("tests")).then(|| v.to_string())
    })
}

pub fn apple(dir: &Path) -> Apple {
    // 흔한 자리부터: Resources·저장소 바로 아래·한 단계 아래 폴더의 Info.plist, 그다음 .xcodeproj
    let mut plists = vec![dir.join("Resources/Info.plist"), dir.join("Info.plist")];
    let mut projects = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".xcodeproj") {
            projects.push(p.join("project.pbxproj"));
        } else if p.is_dir() && !name.starts_with('.') && !["build", "Tests", "node_modules"].contains(&name.as_str()) {
            plists.push(p.join("Info.plist"));
        }
    }
    let mut out = Apple::default();
    for f in plists {
        if let Ok(t) = std::fs::read_to_string(&f) {
            out.bundle_id = out.bundle_id.or_else(|| plist_value(&t, "CFBundleIdentifier"));
            out.version = out.version.or_else(|| plist_value(&t, "CFBundleShortVersionString"));
        }
    }
    for f in projects {
        if let Ok(t) = std::fs::read_to_string(&f) {
            out.bundle_id = out.bundle_id.or_else(|| pbx_value(&t, "PRODUCT_BUNDLE_IDENTIFIER"));
            out.version = out.version.or_else(|| pbx_value(&t, "MARKETING_VERSION"));
        }
    }
    out
}

/// 앱 저장소의 gradle·매니페스트·광고 ID 파일 (Android 가 아니면 비어 있다)
#[derive(Debug, Clone, Default)]
pub struct Android {
    pub gradle: Gradle,
    pub admob_app_id: Option<String>,
    /// `ads/AdIds.kt` 가 있고 `REAL_*` 가 모두 비었다 (라이브인데 수익 0)
    pub test_ads: bool,
}

pub fn android(dir: &Path) -> Android {
    let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).ok();
    let gradle = read("app/build.gradle.kts").or_else(|| read("app/build.gradle")).map(|t| parse_gradle(&t));
    let Some(gradle) = gradle else { return Android::default() };
    let admob_app_id = read("app/src/main/AndroidManifest.xml").and_then(|t| manifest_admob_id(&t));
    let test_ads =
        ad_ids_file(dir).and_then(|f| std::fs::read_to_string(f).ok()).is_some_and(|src| real_units_empty(&src));
    Android { gradle, admob_app_id, test_ads }
}

/// `REAL_BANNER = ""` 처럼 실광고 상수가 하나도 채워지지 않았다
pub fn real_units_empty(src: &str) -> bool {
    let mut seen = false;
    for line in src.lines() {
        for name in ["REAL_BANNER", "REAL_INTERSTITIAL", "REAL_REWARDED", "REAL_NATIVE"] {
            if let Some(i) = line.find(name) {
                let rest = &line[i + name.len()..];
                if let Some(e) = rest.trim_start().strip_prefix('=') {
                    seen = true;
                    if quoted(e.trim()).is_some() {
                        return false;
                    }
                }
            }
        }
    }
    seen
}

fn ad_ids_file(dir: &Path) -> Option<PathBuf> {
    xita_domain::adids::find_file(dir)
}

/// 문서·이미지를 찾을 때 들어가지 않는 폴더 (소스·빌드 산출물)
const ASSET_SKIP: &[&str] = &["app", "build", "node_modules", "dist", "target", "gradle", "out"];

fn asset_names(dir: &Path, depth: u32, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_lowercase();
        if e.path().is_dir() {
            if !name.starts_with('.') && !ASSET_SKIP.contains(&name.as_str()) {
                asset_names(&e.path(), depth + 1, out);
            }
        } else {
            out.push(name);
        }
    }
}

/*
 * 변경 전 정책: 옛 TS 서버의 신호는 `docs/privacy-policy.html`, `docs/store-listing.md`, `docs/store/feature-graphic.png` 세 파일만 봤다. xitad 에는 이 신호가 없었다.
 * 변경 후 정책: 이름으로 찾는다. 개인정보처리방침은 `privacy` 가 든 html·md, 스토어 문구는 등록정보 기록·기본값 또는 `store-listing*`,
 *   피처 그래픽은 `feature-graphic*`. 앱 폴더 위에 제품과 이름이 같은 폴더가 있으면(SampleApp/AndroidApp) 거기도 본다.
 * 변경 이유: 새 앱에서 놓치기 쉬운 출시 준비물을 알린다 (소유자 지시, 포트폴리오 도구 이식 2026-11-06). 파일 위치가 앱마다 달라 옛 규칙은 잘못 울린다.
 * 영향 범위: `GET /v1/portfolio` 의 `missing_assets`, 규칙 신호 `assets:`. 저장소 파일만 본다 (웹에만 올린 방침은 없다고 나온다, 조언에서 숨길 수 있다).
 */
/// 출시 준비물 중 저장소에서 찾지 못한 것. `has_listing`: 등록정보 기록·기본값이 있다
pub fn missing_assets(dir: &Path, product: &str, has_listing: bool) -> Vec<&'static str> {
    let mut names = Vec::new();
    asset_names(dir, 0, &mut names);
    if let Some(up) = dir.parent()
        && up.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(product))
    {
        asset_names(up, 0, &mut names);
    }
    let mut out = Vec::new();
    if !names.iter().any(|n| n.contains("privacy") && (n.ends_with(".html") || n.ends_with(".md"))) {
        out.push("개인정보처리방침");
    }
    if !has_listing && !names.iter().any(|n| n.starts_with("store-listing")) {
        out.push("스토어 문구");
    }
    if !names.iter().any(|n| n.starts_with("feature-graphic") && n.ends_with(".png")) {
        out.push("피처 그래픽");
    }
    out
}

/// 로컬 versionCode (GitCount 면 커밋 수를 센다)
pub fn local_version_code(dir: &Path, vc: &VersionCode) -> Option<u64> {
    match vc {
        VersionCode::Literal(n) => Some(*n),
        VersionCode::GitCount(off) => {
            git(dir, &["rev-list", "--count", "HEAD"])?.trim().parse::<u64>().ok().map(|c| c + off)
        }
    }
}

/// `{version_name, version_code, branch, dirty, last_commit}` — git 저장소가 아니면 버전만
pub fn local_json(dir: &Path, a: &Android) -> Value {
    let code = a.gradle.version_code.as_ref().and_then(|vc| local_version_code(dir, vc)).or(a.gradle.version_code_base);
    let branch = git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let dirty = git_here(dir, &["status", "--porcelain"]).map(|s| s.lines().filter(|l| !l.trim().is_empty()).count());
    let last = git_here(dir, &["log", "-1", "--format=%h%x09%cs%x09%s"]).and_then(|l| commit_row(&l));
    json!({
        "version_name": a.gradle.version_name,
        "version_code": code,
        "branch": branch,
        "dirty": dirty.unwrap_or(0),
        "last_commit": last,
    })
}

/// git 한 번으로 읽은 저장소 머리 (맨 위·공용 git 폴더·HEAD·브랜치). 커밋이 없거나 git 저장소가 아니면 None
pub struct Head {
    top: PathBuf,
    common: PathBuf,
    sha: String,
    branch: String,
}

pub fn head(dir: &Path) -> Option<Head> {
    let out = git(dir, &["rev-parse", "--show-toplevel", "--git-common-dir", "HEAD", "--abbrev-ref", "HEAD"])?;
    let mut it = out.lines().map(str::trim);
    let (top, common, sha, branch) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if top.is_empty() || sha.is_empty() {
        return None;
    }
    // --git-common-dir 은 작업 폴더 기준 상대 경로로 올 수 있다
    let common = if Path::new(common).is_absolute() { PathBuf::from(common) } else { dir.join(common) };
    Some(Head { top: PathBuf::from(top), common, sha: sha.to_string(), branch: branch.to_string() })
}

/// 태그가 늘거나 줄었는지 보는 값 (git 을 띄우지 않는다): packed-refs·refs/tags 폴더의 수정 시각
fn refs_mark(common: &Path) -> String {
    let at = |p: PathBuf| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos())
    };
    format!("{}-{}", at(common.join("packed-refs")), at(common.join("refs/tags")))
}

/// HEAD 에만 매인 실측값 (versionCode·마지막 커밋·미배포)
#[derive(Clone)]
struct Measured {
    code: Option<u64>,
    last: Option<Value>,
    unreleased: Value,
}

/* 저장소 실측 재사용 (새, 2026-12-11)
 * 변경 전 정책: 현황(GET /v1/portfolio)을 부를 때마다 구성마다 git 을 13번쯤 새로 띄웠다 (구성 23개면 약 300번, 2초 넘게).
 * 변경 후 정책: git 한 번(`rev-parse`)으로 맨 위·HEAD·브랜치를 읽고, HEAD 에만 매인 값(versionCode 커밋 수·마지막 커밋·미배포 계산)은
 *   HEAD·태그·계산 입력(gradle versionCode·스토어 production·출시일·커밋 수 상한)이 같으면 지난 값을 쓴다.
 *   작업 중 바뀐 파일 수(dirty)는 HEAD 와 상관없이 바뀌므로 매번 센다. 커밋이 없는 저장소·git 이 아닌 폴더는 전처럼 매번 센다.
 * 변경 이유: 웹 새로고침 첫 화면이 2초 넘게 걸렸다 (사용자 2026-12-11, 실측 /v1/portfolio 2.07초).
 * 영향 범위: 현황 components[].local·unreleased 를 만드는 경로. 값의 모양·계산 규칙은 그대로다.
 *   데몬이 떠 있는 동안 구성 폴더마다 값 하나를 메모리에 둔다. */
/// (local, unreleased) — `local_json` + `unreleased` 와 같은 값
pub fn measure(
    dir: &Path,
    a: &Android,
    production: Option<u64>,
    released_at: Option<&str>,
    max: usize,
) -> (Value, Value) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (String, Measured)>>> = OnceLock::new();

    let Some(h) = head(dir) else {
        let local = local_json(dir, a);
        let code = local["version_code"].as_u64();
        return (local, unreleased(dir, a, code, production, released_at, max));
    };
    let key = format!(
        "{}|{}|{:?}|{:?}|{production:?}|{released_at:?}|{max}",
        h.sha,
        refs_mark(&h.common),
        a.gradle.version_code,
        a.gradle.version_code_base
    );
    let cache = CACHE.get_or_init(Default::default);
    let hit = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(dir)
        .filter(|(k, _)| *k == key)
        .map(|(_, m)| m.clone());
    let m = hit.unwrap_or_else(|| {
        let code =
            a.gradle.version_code.as_ref().and_then(|vc| local_version_code(dir, vc)).or(a.gradle.version_code_base);
        let last = git_here(dir, &["log", "-1", "--format=%h%x09%cs%x09%s"]).and_then(|l| commit_row(&l));
        let m = Measured { code, last, unreleased: unreleased(dir, a, code, production, released_at, max) };
        cache.lock().unwrap_or_else(PoisonError::into_inner).insert(dir.to_path_buf(), (key, m.clone()));
        m
    });
    // dirty 는 매번 센다. 맨 위를 이미 알므로 git_here 처럼 다시 묻지 않는다
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let mut args = vec!["status", "--porcelain"];
    if canon(&h.top) != canon(dir) {
        args.extend(["--", "."]);
    }
    let dirty = git(dir, &args).map(|s| s.lines().filter(|l| !l.trim().is_empty()).count());
    let local = json!({
        "version_name": a.gradle.version_name,
        "version_code": m.code,
        "branch": h.branch,
        "dirty": dirty.unwrap_or(0),
        "last_commit": m.last,
    });
    (local, m.unreleased)
}

fn commit_row(line: &str) -> Option<Value> {
    let mut it = line.splitn(3, '\t');
    let hash = it.next()?.trim();
    if hash.is_empty() {
        return None;
    }
    Some(json!({"hash": hash, "date": it.next().unwrap_or_default(), "title": it.next().unwrap_or_default()}))
}

/// 미배포 커밋을 무엇 이후로 셀지 (계약의 basis 순서)
#[derive(Debug, Clone, PartialEq)]
pub enum Basis {
    /// versionCode = 커밋 수 + N 이라 production 코드와의 차이가 곧 커밋 수
    VersionCode {
        production: u64,
        ahead: u64,
    },
    /// 스토어 versionCode 를 정한 커밋 (기준 상수 `…VersionCode = N` 이 스토어 값과 같을 때)
    Commit(String),
    /// 마지막으로 나간 출시 (`released_at` 날짜)
    Release(String),
    /// 최근 tag
    Tag(String),
    None,
}

/// 순수 판단: versionCode 매핑이 되면 그것, 아니면 출시일, 아니면 tag
pub fn choose_basis(
    vc: Option<&VersionCode>,
    local: Option<u64>,
    production: Option<u64>,
    released_at: Option<&str>,
    tag: Option<&str>,
) -> Basis {
    // production 이 오프셋보다 작으면 커밋 수 방식 이전에 올린 빌드라 커밋과 맞출 수 없다
    if let (Some(VersionCode::GitCount(off)), Some(l), Some(p)) = (vc, local, production)
        && p >= *off
    {
        return Basis::VersionCode { production: p, ahead: l.saturating_sub(p) };
    }
    if let Some(d) = released_at.filter(|d| !d.is_empty()) {
        return Basis::Release(d.to_string());
    }
    if let Some(t) = tag.filter(|t| !t.is_empty()) {
        return Basis::Tag(t.to_string());
    }
    Basis::None
}

/// 바뀐 줄까지 읽는 최대 커밋 수
const DEEP_COMMITS: usize = 10;

/// 커밋 하나의 patch 가 사용자에게 닿는가: 앱에 들어가는 파일에서 주석·빈 줄이 아닌 줄이 바뀌었거나 이진 파일이 바뀌었다
fn patch_reaches_users(patch: &str) -> bool {
    let mut inside = false;
    for l in patch.lines() {
        if let Some(names) = l.strip_prefix("diff --git ") {
            inside = names.rsplit_once(" b/").is_some_and(|(_, p)| user_facing_path(p));
            continue;
        }
        if !inside || l.starts_with("+++ ") || l.starts_with("--- ") {
            continue;
        }
        if l.starts_with("Binary files ") {
            return true;
        }
        if let Some(code) = l.strip_prefix(['+', '-']) {
            let code = code.trim();
            let comment = ["//", "/*", "*", "<!--"].iter().any(|c| code.starts_with(c));
            if !code.is_empty() && !comment {
                return true;
            }
        }
    }
    false
}

/// 앱 사용자에게 닿을 수 있는 파일인가. 문서·테스트·빌드 설정·스크립트·스토어 자료는 아니다 (`src/main` 안은 모두 닿는다)
pub fn user_facing_path(path: &str) -> bool {
    let p = path.trim().trim_matches('"').to_lowercase();
    if p.is_empty() {
        return false;
    }
    if p.starts_with("src/main/") || p.contains("/src/main/") {
        return true;
    }
    const DIRS: &[&str] = &[
        "docs",
        "doc",
        ".github",
        ".agents",
        ".claude",
        "test",
        "tests",
        "androidtest",
        "fastlane",
        "scripts",
        "tools",
        "store",
        "gradle",
    ];
    const EXTS: &[&str] = &[
        "md",
        "txt",
        "kts",
        "gradle",
        "properties",
        "toml",
        "lock",
        "yml",
        "yaml",
        "gitignore",
        "gitattributes",
        "sh",
    ];
    let mut parts: Vec<&str> = p.split('/').collect();
    let file = parts.pop().unwrap_or_default();
    !parts.iter().any(|d| DIRS.contains(d))
        && !file.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e))
        && !matches!(file, "license" | "notice" | "gradlew" | "readme")
}

/// `{user_facing, builds_ahead, basis, since, commits, count}` (ready_changes 는 부르는 쪽이 붙인다)
pub fn unreleased(
    dir: &Path,
    a: &Android,
    local: Option<u64>,
    production: Option<u64>,
    released_at: Option<&str>,
    max: usize,
) -> Value {
    let tag = git(dir, &["describe", "--tags", "--abbrev=0"]);
    /* 변경 전 정책: versionCode 식을 못 읽는 앱은 출시일·최근 tag 이후 커밋을 미배포로 셌다 (예: 오래된 tag 이후 141개).
     * 변경 후 정책: 기준 상수(`…VersionCode = N`)가 스토어 production 과 같으면, 그 값을 넣은 커밋(`git log -S`) 이후를 센다.
     *   이 경우 빌드 차이(builds_ahead)는 알 수 없어 비운다.
     * 변경 이유: 자체 계산식으로 버전을 올리는 앱의 미배포 수가 크게 틀렸다 (사용자 화면에서 확인).
     * 영향 범위: 그런 앱의 미배포 기준·개수. */
    //   versionCode 가 숫자 그대로이고 스토어 값과 같을 때도 그 숫자를 넣은 커밋 이후를 센다.
    let store_code = match (a.gradle.version_code.as_ref(), a.gradle.version_code_base, production) {
        (None, Some(b), Some(p)) if b == p => Some(p),
        (Some(VersionCode::Literal(l)), _, Some(p)) if *l == p => Some(p),
        _ => None,
    };
    let release_commit = store_code.and_then(|c| {
        [format!("VersionCode = {c}"), format!("versionCode = {c}"), format!("versionCode {c}")].iter().find_map(
            |needle| {
                git(dir, &["log", "-1", "--format=%h", "-S", needle, "--", "app/build.gradle.kts", "app/build.gradle"])
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
            },
        )
    });
    let basis = match &release_commit {
        Some(h) => Basis::Commit(h.clone()),
        None => choose_basis(a.gradle.version_code.as_ref(), local, production, released_at, tag.as_deref()),
    };
    // 커밋 수 방식 이전에 올린 빌드(production < 오프셋)는 빌드 차이가 뜻이 없다
    let pre_gitcount =
        matches!((a.gradle.version_code.as_ref(), production), (Some(VersionCode::GitCount(off)), Some(p)) if p < *off);
    let builds_ahead = match (local, production) {
        (Some(l), Some(p)) if release_commit.is_none() && a.gradle.version_code.is_some() && !pre_gitcount => {
            Some(l as i64 - p as i64)
        }
        _ => None,
    };
    let n = max.to_string();
    let (name, since, count, log): (&str, Option<String>, usize, Option<String>) = match &basis {
        Basis::VersionCode { production, ahead } => {
            let log = if *ahead > 0 {
                git(dir, &["log", &format!("-{}", (*ahead as usize).min(max)), "--format=%h%x09%cs%x09%s"])
            } else {
                None
            };
            ("version_code", Some(production.to_string()), *ahead as usize, log)
        }
        Basis::Commit(h) => {
            let range = format!("{h}..HEAD");
            let count =
                git_here(dir, &["rev-list", "--count", &range]).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            let log = git_here(dir, &["log", "-n", &n, &range, "--format=%h%x09%cs%x09%s"]);
            ("commit", Some(h.clone()), count, log)
        }
        Basis::Release(d) => {
            let since = format!("--since={d}");
            let count = git_here(dir, &["rev-list", "--count", &since, "HEAD"])
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            let log = git_here(dir, &["log", "-n", &n, &since, "--format=%h%x09%cs%x09%s"]);
            ("release", Some(d.chars().take(10).collect()), count, log)
        }
        Basis::Tag(t) => {
            let range = format!("{t}..HEAD");
            let count =
                git_here(dir, &["rev-list", "--count", &range]).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            let log = git_here(dir, &["log", "-n", &n, &range, "--format=%h%x09%cs%x09%s"]);
            ("tag", Some(t.clone()), count, log)
        }
        Basis::None => ("none", None, 0, None),
    };
    /* 사용자에게 닿는 미배포 커밋 수 (새, 2026-12-22)
     * 변경 전 정책: 미배포는 커밋 수·빌드 번호 차이만 셌다. versionCode 가 커밋 수라 문서만 커밋해도 '새 빌드'가 됐다.
     * 변경 후 정책: 기준 이후 커밋 중 앱에 들어가는 파일(user_facing_path)을 고친 커밋 수를 `user_facing` 으로 함께 준다.
     *   git 이 답하지 않으면 null (모름).
     * 변경 이유: 배포할 것이 없는데 배포하라는 제안이 되풀이됐다 (사용자 요청 2026-12-22).
     * 영향 범위: 현황 components[].unreleased 의 새 칸. 배포 신호(advice)와 미배포 제품 수가 이 값을 본다. */
    let range: Option<Vec<String>> = match &basis {
        Basis::VersionCode { ahead, .. } => Some(vec![format!("-{ahead}")]),
        Basis::Commit(x) | Basis::Tag(x) => Some(vec![format!("{x}..HEAD")]),
        Basis::Release(d) => Some(vec![format!("--since={d}")]),
        Basis::None => None,
    };
    let user_facing = match range {
        Some(_) if count == 0 => Some(0),
        Some(r) => {
            // 커밋이 적으면 바뀐 줄까지 봐서 주석만 고친 것을 거른다. 많으면 파일 이름만 본다 (큰 diff 를 읽지 않게)
            let deep = count <= DEEP_COMMITS;
            let mut args = if deep {
                vec!["log", "-p", "-U0", "--no-color", "--no-ext-diff", "--format=%x01"]
            } else {
                vec!["log", "--name-only", "--format=%x01"]
            };
            args.extend(r.iter().map(String::as_str));
            // VersionCode 기준의 count 는 저장소 전체 커밋 수라 폴더로 좁히지 않는다 (위 log 와 같다)
            let out = if matches!(basis, Basis::VersionCode { .. }) { git(dir, &args) } else { git_here(dir, &args) };
            let reaches = |c: &&str| if deep { patch_reaches_users(c) } else { c.lines().any(user_facing_path) };
            out.map(|t| t.split('\u{1}').filter(reaches).count())
        }
        None => None,
    };
    let commits: Vec<Value> = log.unwrap_or_default().lines().filter_map(commit_row).collect();
    json!({
        "user_facing": user_facing,
        "builds_ahead": builds_ahead,
        "basis": name,
        "since": since,
        "commits": commits,
        "count": count.max(commits.len()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRADLE: &str = r#"
// versionCode를 커밋 개수 기반으로 자동 증가
android {
    defaultConfig {
        applicationId = "com.example.batteryhealth"
        versionCode = gitCommitCount() + 100
        versionName = "1.0.4"
    }
}
"#;

    #[test]
    fn only_changes_that_reach_users_count() {
        for p in ["app/src/main/res/raw/readme.md", "src/main/java/A.kt", "Sources/App/View.swift", "web/app.js"] {
            assert!(user_facing_path(p), "{p}");
        }
        for p in [
            "docs/SPEC.md",
            "app/build.gradle.kts",
            "app/src/test/java/ATest.kt",
            "README.md",
            ".github/workflows/ci.yml",
            "",
        ] {
            assert!(!user_facing_path(p), "{p}");
        }
        let patch = |file: &str, line: &str| {
            format!("\ndiff --git a/{file} b/{file}\n--- a/{file}\n+++ b/{file}\n@@ -1 +1 @@\n{line}\n")
        };
        let kt = "app/src/main/java/A.kt";
        assert!(patch_reaches_users(&patch(kt, "+val x = 1")));
        assert!(!patch_reaches_users(&patch(kt, "-// 옛 경로\n+// 새 경로\n+")), "주석만");
        assert!(!patch_reaches_users(&patch("app/build.gradle.kts", "+val x = 1")), "빌드 설정");
        assert!(patch_reaches_users(
            "diff --git a/app/src/main/res/i.png b/app/src/main/res/i.png\nBinary files a/x and b/x differ\n"
        ));
    }

    #[test]
    fn parses_git_count_gradle_and_ignores_comment_lines() {
        let g = parse_gradle(GRADLE);
        assert_eq!(g.package.as_deref(), Some("com.example.batteryhealth"));
        assert_eq!(g.version_name.as_deref(), Some("1.0.4"));
        assert_eq!(g.version_code, Some(VersionCode::GitCount(100)));
    }

    #[test]
    fn finds_components_in_monorepo_and_nested_repo() {
        let root = std::env::temp_dir().join(format!("xita-mono-{}", super::super::dates::now_secs()));
        let touch = |rel: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        };
        touch("AndroidApp/gradlew");
        touch("AndroidApp/app/build.gradle.kts");
        touch("MacApp/Package.swift");
        touch("Homepage/package.json");
        touch("docs/notes.md");
        touch("apps/admin/package.json");
        git(&root, &["init", "-q"]).unwrap();
        git(&root.join("AndroidApp"), &["init", "-q"]).unwrap(); // 안에 따로 된 저장소
        let (top, cs) = components(&root.join("AndroidApp"));
        assert_eq!(top, root.canonicalize().unwrap());
        let rels: Vec<&str> = cs.iter().map(|c| c.rel.as_str()).collect();
        assert_eq!(rels, ["AndroidApp", "MacApp", "Homepage", "apps/admin"], "제품 폴더 자신이 먼저, 그다음 종류 순");
        assert_eq!(cs[1].app_type, "MACOS");
        let (_, alone) = components(&root.join("MacApp"));
        assert_eq!(alone.len(), 4, "어느 구성에서 열어도 같은 묶음");
        assert_eq!(alone[0].rel, "MacApp");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_groovy_gradle() {
        let g = parse_gradle(
            "    defaultConfig {\n        applicationId \"com.example.sample\"\n        versionCode 118\n        versionName '1.1.8'\n    }\n",
        );
        assert_eq!(g.package.as_deref(), Some("com.example.sample"));
        assert_eq!(g.version_code, Some(VersionCode::Literal(118)));
        assert_eq!(g.version_name.as_deref(), Some("1.1.8"));
        assert_eq!(parse_gradle("applicationIdSuffix \".debug\"").package, None, "이름이 이어지는 다른 설정은 아니다");
    }

    #[test]
    fn reads_apple_bundle_id_from_plist_and_pbxproj() {
        let dir = std::env::temp_dir().join(format!("xita-apple-{}", super::super::dates::now_secs()));
        std::fs::create_dir_all(dir.join("Resources")).unwrap();
        std::fs::write(dir.join("Resources/Info.plist"), "<dict>\n<key>CFBundleIdentifier</key>\n<string>com.example.desktop</string>\n<key>CFBundleShortVersionString</key><string>1.2.0</string></dict>").unwrap();
        assert_eq!(apple(&dir), Apple { bundle_id: Some("com.example.desktop".into()), version: Some("1.2.0".into()) });
        std::fs::remove_file(dir.join("Resources/Info.plist")).unwrap();
        std::fs::create_dir_all(dir.join("My.xcodeproj")).unwrap();
        std::fs::write(dir.join("My.xcodeproj/project.pbxproj"), "PRODUCT_BUNDLE_IDENTIFIER = \"$(X)\";\nPRODUCT_BUNDLE_IDENTIFIER = com.x.myTests;\nPRODUCT_BUNDLE_IDENTIFIER = com.x.my;\nMARKETING_VERSION = 2.0;\n").unwrap();
        assert_eq!(apple(&dir), Apple { bundle_id: Some("com.x.my".into()), version: Some("2.0".into()) });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn follows_variables_and_base_constants() {
        let g = parse_gradle("val vc = 42\nval vn = \"2.1\"\nandroid {\n  versionCode = vc\n  versionName = vn\n}");
        assert_eq!(g.version_code, Some(VersionCode::Literal(42)));
        assert_eq!(g.version_name.as_deref(), Some("2.1"));
        let g = parse_gradle(
            "val devBaseVersionCode = 88\nval devBaseVersionName = \"0.12.0-beta.16\"\nval devVersionCode = devBaseVersionCode + devPatch\n  versionCode = devVersionCode\n  versionName = devVersionName\n",
        );
        assert_eq!(g.version_code, None, "계산식은 모른다");
        assert_eq!(g.version_code_base, Some(88));
        assert_eq!(g.version_name.as_deref(), Some("0.12.0-beta.16"));
    }

    #[test]
    fn parses_literal_and_rejects_other_expressions() {
        assert_eq!(parse_gradle("versionCode = 42 // x").version_code, Some(VersionCode::Literal(42)));
        assert_eq!(parse_gradle("versionCode = gitCommitCount()").version_code, Some(VersionCode::GitCount(0)));
        assert_eq!(parse_gradle("versionCode = devVersionCode").version_code, None);
        assert_eq!(parse_gradle("versionCode = base * 10").version_code, None);
    }

    #[test]
    fn missing_assets_finds_files_wherever_the_app_keeps_them() {
        let root = std::env::temp_dir().join(format!("xita-assets-{}", xita_domain::store::uniq_suffix()));
        let app = root.join("SampleApp/AndroidApp");
        std::fs::create_dir_all(app.join("docs/store")).unwrap();
        // 소스·빌드 폴더의 같은 이름은 세지 않는다
        std::fs::create_dir_all(app.join("app/src/main/assets")).unwrap();
        std::fs::write(app.join("app/src/main/assets/privacy.html"), "x").unwrap();
        assert_eq!(missing_assets(&app, "sampleapp", false), ["개인정보처리방침", "스토어 문구", "피처 그래픽"]);
        assert_eq!(
            missing_assets(&app, "sampleapp", true),
            ["개인정보처리방침", "피처 그래픽"],
            "등록정보 기록이 있으면 문구는 있다"
        );
        std::fs::write(app.join("docs/store/feature-graphic-ko.png"), "x").unwrap();
        std::fs::write(app.join("docs/store/store-listing.md"), "x").unwrap();
        assert_eq!(missing_assets(&app, "sampleapp", false), ["개인정보처리방침"]);
        // 위 폴더는 이름이 제품과 같을 때만 본다
        std::fs::create_dir_all(root.join("SampleApp/Homepage/public")).unwrap();
        std::fs::write(root.join("SampleApp/Homepage/public/privacy.html"), "x").unwrap();
        assert_eq!(missing_assets(&app, "sampleapp", false), Vec::<&str>::new());
        assert_eq!(missing_assets(&app, "other", false), ["개인정보처리방침"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reads_admob_app_id_from_manifest() {
        let mf = r#"<meta-data
            android:name="com.google.android.gms.ads.APPLICATION_ID"
            android:value="ca-app-pub-1~2" />"#;
        assert_eq!(manifest_admob_id(mf).as_deref(), Some("ca-app-pub-1~2"));
        assert_eq!(manifest_admob_id("<manifest/>"), None);
    }

    #[test]
    fn detects_test_ad_constants() {
        assert!(real_units_empty("const val REAL_BANNER = \"\"\nconst val REAL_REWARDED = \"\""));
        assert!(!real_units_empty("const val REAL_BANNER = \"ca-app-pub-1/2\""));
        assert!(!real_units_empty("object AdIds {}"), "상수가 없으면 판단하지 않는다");
    }

    #[test]
    fn basis_prefers_version_code_then_release_then_tag() {
        let gc = VersionCode::GitCount(100);
        assert_eq!(
            choose_basis(Some(&gc), Some(107), Some(104), Some("2026-10-01"), Some("v1")),
            Basis::VersionCode { production: 104, ahead: 3 }
        );
        let lit = VersionCode::Literal(5);
        assert_eq!(
            choose_basis(Some(&lit), Some(5), Some(4), Some("2026-10-01"), Some("v1")),
            Basis::Release("2026-10-01".into())
        );
        assert_eq!(choose_basis(None, None, None, None, Some("v1.2.0")), Basis::Tag("v1.2.0".into()));
        assert_eq!(
            choose_basis(Some(&gc), Some(5), None, None, None),
            Basis::None,
            "production 을 모르면 매핑 못 한다"
        );
        assert_eq!(
            choose_basis(Some(&gc), Some(105), Some(5), None, Some("v1")),
            Basis::Tag("v1".into()),
            "커밋 수 방식 이전 빌드는 tag 로"
        );
    }

    #[test]
    fn unreleased_counts_commits_in_a_real_repo() {
        let dir = std::env::temp_dir().join(format!("xita-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "one",
        ]);
        run(&["tag", "v1"]);
        run(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "two",
        ]);
        run(&[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "three",
        ]);
        let a = Android {
            gradle: Gradle { version_code: Some(VersionCode::GitCount(100)), ..Default::default() },
            ..Default::default()
        };
        let local = local_version_code(&dir, a.gradle.version_code.as_ref().unwrap());
        assert_eq!(local, Some(103));
        let v = unreleased(&dir, &a, local, Some(101), None, 30);
        assert_eq!(v["basis"], "version_code");
        assert_eq!(v["builds_ahead"], 2);
        assert_eq!(v["commits"].as_array().unwrap().len(), 2);
        assert_eq!(v["commits"][0]["title"], "three", "최근 것 먼저");
        let v = unreleased(&dir, &Android::default(), None, None, None, 30);
        assert_eq!(v["basis"], "tag");
        assert_eq!(v["since"], "v1");
        assert_eq!(v["count"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 재사용한 값은 매번 센 값과 같고, 커밋·태그가 바뀌면 다시 세며, dirty 는 커밋 없이도 바로 바뀐다
    #[test]
    fn measure_matches_fresh_values_and_follows_commits_tags_and_edits() {
        let dir = std::env::temp_dir().join(format!("xita-measure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap().status.success();
            assert!(ok, "git {args:?}");
        };
        let commit = |m: &str| {
            run(&[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                m,
            ])
        };
        let a = Android::default();
        let fresh = || {
            let local = local_json(&dir, &a);
            let code = local["version_code"].as_u64();
            (local, unreleased(&dir, &a, code, None, None, 30))
        };

        run(&["init", "-q"]);
        assert!(head(&dir).is_none(), "커밋이 없으면 머리를 못 읽는다");
        assert_eq!(measure(&dir, &a, None, None, 30), fresh(), "커밋이 없으면 전처럼 매번 센다");

        commit("one");
        run(&["tag", "v1"]);
        commit("two");
        let first = measure(&dir, &a, None, None, 30);
        assert_eq!(first, fresh());
        assert_eq!(first.1["since"], "v1");
        assert_eq!(first.1["count"], 1);
        assert_eq!(first.0["dirty"], 0);
        assert_eq!(measure(&dir, &a, None, None, 30), first, "그대로면 같은 값");

        // 커밋 없이 파일만 바꿔도 dirty 는 바로 바뀐다 (HEAD 값은 그대로)
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        let edited = measure(&dir, &a, None, None, 30);
        assert_eq!(edited.0["dirty"], 1);
        assert_eq!(edited.1, first.1);
        assert_eq!(edited, fresh());

        // 새 커밋이면 다시 센다
        commit("three");
        let after = measure(&dir, &a, None, None, 30);
        assert_eq!(after.1["count"], 2);
        assert_eq!(after.0["last_commit"]["title"], "three");
        assert_eq!(after, fresh());

        // 태그만 늘어도 다시 센다
        run(&["tag", "v2"]);
        let tagged = measure(&dir, &a, None, None, 30);
        assert_eq!(tagged.1["since"], "v2");
        assert_eq!(tagged.1["count"], 0);
        assert_eq!(tagged, fresh());

        // 계산 입력(스토어 production)이 바뀌어도 다시 센다
        let vc = Android {
            gradle: Gradle { version_code: Some(VersionCode::GitCount(100)), ..Default::default() },
            ..Default::default()
        };
        let v101 = measure(&dir, &vc, Some(101), None, 30);
        let v102 = measure(&dir, &vc, Some(102), None, 30);
        assert_eq!(v101.1["builds_ahead"], 2);
        assert_eq!(v102.1["builds_ahead"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
