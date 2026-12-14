//! 앱 저장소의 AdMob ID: `AdIds.kt` 의 `REAL_*` 상수와 매니페스트의 APPLICATION_ID (옛 `writeAdIds`·planner `write_ad_ids` 이식).
//!
//! 광고 ID 는 APK 에 그대로 들어가는 공개 값이라 비밀이 아니다. 앱 저장소 파일만 고치고 커밋하지 않는다.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::store::{DomainError, Result, atomic_write};

const MANIFEST: &str = "app/src/main/AndroidManifest.xml";
const MANIFEST_NAME: &str = "com.google.android.gms.ads.APPLICATION_ID";
const MANIFEST_VALUE: &str = "android:value=\"";
/// Google 이 문서에 공개한 테스트 퍼블리셔
const TEST_PUBLISHER: &str = "ca-app-pub-3940256099942544";

/// 지금 값 (빈 값은 None: 앱이 테스트 ID 로 돈다)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AdIds {
    pub app_id: Option<String>,
    pub banner: Option<String>,
    pub interstitial: Option<String>,
    pub rewarded: Option<String>,
    /// 읽기만 한다 (옛 도구도 고치지 않았다)
    pub native: Option<String>,
}

/// 바꿀 칸. None 은 그대로, 광고 단위의 빈 문자열은 비우기(테스트 ID 로 돌아감). 앱 ID 는 비울 수 없다
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub app_id: Option<String>,
    pub banner: Option<String>,
    pub interstitial: Option<String>,
    pub rewarded: Option<String>,
}

/// `<앱 폴더>/app/src/main/java/**/ads/AdIds.kt`
pub fn find_file(dir: &Path) -> Option<PathBuf> {
    fn walk(d: &Path, depth: u32, out: &mut Option<PathBuf>) {
        if depth > 12 || out.is_some() {
            return;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            let p = e.path();
            if p.is_dir() {
                walk(&p, depth + 1, out);
            } else if p.file_name().is_some_and(|n| n == "AdIds.kt") && p.parent().is_some_and(|q| q.ends_with("ads")) {
                *out = Some(p);
                return;
            }
        }
    }
    let mut out = None;
    walk(&dir.join("app/src/main/java"), 0, &mut out);
    out
}

/// `NAME = "값"` 의 값 위치 (시작, 끝)
fn const_span(src: &str, name: &str) -> Option<(usize, usize)> {
    for (at, _) in src.match_indices(name) {
        let after = at + name.len();
        let rest = &src[after..];
        let trimmed = rest.trim_start();
        let Some(eq) = trimmed.strip_prefix('=') else { continue };
        let value = eq.trim_start();
        let Some(inner) = value.strip_prefix('"') else { continue };
        let start = after + (rest.len() - inner.len());
        return Some((start, start + inner.find('"')?));
    }
    None
}

fn const_value(src: &str, name: &str) -> Option<String> {
    let (a, b) = const_span(src, name)?;
    Some(src[a..b].to_string()).filter(|v| !v.is_empty())
}

fn manifest_span(text: &str) -> Option<(usize, usize)> {
    let at = text.find(MANIFEST_NAME)?;
    let v = text[at..].find(MANIFEST_VALUE)?;
    let start = at + v + MANIFEST_VALUE.len();
    Some((start, start + text[start..].find('"')?))
}

/// 지금 값. `AdIds.kt` 가 없으면 None
pub fn read(dir: &Path) -> Option<AdIds> {
    let src = std::fs::read_to_string(find_file(dir)?).ok()?;
    let app_id = std::fs::read_to_string(dir.join(MANIFEST)).ok().and_then(|t| {
        let (a, b) = manifest_span(&t)?;
        Some(t[a..b].to_string()).filter(|v| !v.is_empty())
    });
    Some(AdIds {
        app_id,
        banner: const_value(&src, "REAL_BANNER"),
        interstitial: const_value(&src, "REAL_INTERSTITIAL"),
        rewarded: const_value(&src, "REAL_REWARDED"),
        native: const_value(&src, "REAL_NATIVE"),
    })
}

/// `ca-app-pub-<숫자><구분자><숫자>` 이고 테스트 퍼블리셔가 아니다
fn check(label: &str, value: &str, sep: char) -> Result<()> {
    let parts = value.strip_prefix("ca-app-pub-").and_then(|r| r.split_once(sep));
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    if !parts.is_some_and(|(a, b)| digits(a) && digits(b)) {
        return Err(DomainError::Invalid(format!("{label}: ca-app-pub-숫자{sep}숫자 형식이어야 합니다 ({value:?})")));
    }
    if value.starts_with(TEST_PUBLISHER) {
        return Err(DomainError::Invalid(format!("{label}: 구글 테스트 ID 입니다. 실광고 ID 를 넣으세요")));
    }
    Ok(())
}

/*
 * 변경 전 정책: 옛 대시보드·TS 서버의 광고 ID 다이얼로그만 `AdIds.kt`·매니페스트를 고쳤다. 없는 상수나 매니페스트 항목은 조용히 넘어갔고,
 *   칸을 비워 보내면 그 광고 단위를 지웠다. xitad 는 테스트 ID 탐지만 했다.
 * 변경 후 정책: 데몬 API 와 에이전트 도구로 고친다. 준 칸만 바꾸고(없는 칸은 그대로, 광고 단위의 빈 문자열은 비우기), 형식이 틀렸거나 구글 테스트 ID 거나
 *   고칠 자리를 못 찾으면 어떤 파일도 쓰지 않고 오류를 낸다.
 * 변경 이유: 새 앱마다 필요한 절차가 xitad 에 없었다 (소유자 지시, 포트폴리오 도구 이식 2026-11-06).
 * 영향 범위: 앱 저장소의 `AdIds.kt`·`AndroidManifest.xml`. 커밋은 하지 않는다. 배포해야 스토어에 반영된다.
 */
/// 바꾼 파일 이름들을 돌려준다. 바뀐 값이 없으면 빈 목록
pub fn write(dir: &Path, patch: &Patch) -> Result<Vec<String>> {
    let file = find_file(dir).ok_or_else(|| DomainError::Invalid("AdIds.kt 를 찾지 못했습니다".into()))?;
    let io = |p: &Path, e: std::io::Error| DomainError::Io { path: p.display().to_string(), source: e };
    let mut src = std::fs::read_to_string(&file).map_err(|e| io(&file, e))?;
    let before = src.clone();
    for (label, name, value) in [
        ("배너", "REAL_BANNER", &patch.banner),
        ("전면", "REAL_INTERSTITIAL", &patch.interstitial),
        ("리워드", "REAL_REWARDED", &patch.rewarded),
    ] {
        let Some(value) = value.as_deref().map(str::trim) else { continue };
        if !value.is_empty() {
            check(label, value, '/')?;
        }
        let (a, b) = const_span(&src, name)
            .ok_or_else(|| DomainError::Invalid(format!("AdIds.kt 에 {name} 상수가 없습니다")))?;
        src.replace_range(a..b, value);
    }
    let manifest = dir.join(MANIFEST);
    let mut new_manifest = None;
    if let Some(app_id) = patch.app_id.as_deref().map(str::trim) {
        check("앱 ID", app_id, '~')?;
        let mut text = std::fs::read_to_string(&manifest).map_err(|e| io(&manifest, e))?;
        let (a, b) = manifest_span(&text)
            .ok_or_else(|| DomainError::Invalid("매니페스트에 AdMob APPLICATION_ID 항목이 없습니다".into()))?;
        if text[a..b] != *app_id {
            text.replace_range(a..b, app_id);
            new_manifest = Some(text);
        }
    }
    // 검사를 모두 통과한 뒤에만 쓴다
    let mut changed = Vec::new();
    if src != before {
        atomic_write(&file, &src)?;
        changed.push("AdIds.kt".to_string());
    }
    if let Some(text) = new_manifest {
        atomic_write(&manifest, &text)?;
        changed.push("AndroidManifest.xml".to_string());
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = r#"/** REAL_* 값을 채울 것 */
object AdIds {
    private const val REAL_BANNER = ""
    private const val REAL_INTERSTITIAL = "ca-app-pub-1111111111111111/2222222222"
    private const val REAL_REWARDED = ""
    private const val TEST_BANNER = "ca-app-pub-3940256099942544/6300978111"
    val banner: String get() = pick(REAL_BANNER, TEST_BANNER)
}
"#;
    const MF: &str = "<application>\n  <meta-data\n    android:name=\"com.google.android.gms.ads.APPLICATION_ID\"\n    android:value=\"ca-app-pub-3940256099942544~3347511713\" />\n</application>\n";
    const APP: &str = "ca-app-pub-9999999999999999~1234567890";
    const UNIT: &str = "ca-app-pub-9999999999999999/1234567890";

    fn app(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xita-adids-{tag}-{}", crate::store::uniq_suffix()));
        let ads = d.join("app/src/main/java/com/example/ads");
        std::fs::create_dir_all(&ads).unwrap();
        std::fs::write(ads.join("AdIds.kt"), SRC).unwrap();
        std::fs::write(d.join(MANIFEST), MF).unwrap();
        d
    }

    fn source(d: &Path) -> String {
        std::fs::read_to_string(find_file(d).unwrap()).unwrap()
    }

    #[test]
    fn reads_current_values() {
        let d = app("read");
        let v = read(&d).unwrap();
        assert_eq!(v.banner, None);
        assert_eq!(v.interstitial.as_deref(), Some("ca-app-pub-1111111111111111/2222222222"));
        assert_eq!(v.app_id.as_deref(), Some("ca-app-pub-3940256099942544~3347511713"));
        assert_eq!(read(&d.join("nope")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn writes_only_the_given_fields() {
        let d = app("write");
        let patch = Patch { banner: Some(UNIT.into()), app_id: Some(APP.into()), ..Default::default() };
        assert_eq!(write(&d, &patch).unwrap(), ["AdIds.kt", "AndroidManifest.xml"]);
        let v = read(&d).unwrap();
        assert_eq!(v.banner.as_deref(), Some(UNIT));
        assert_eq!(v.app_id.as_deref(), Some(APP));
        assert_eq!(v.interstitial.as_deref(), Some("ca-app-pub-1111111111111111/2222222222"), "안 준 칸은 그대로");
        let s = source(&d);
        assert!(
            s.contains("REAL_* 값을 채울 것") && s.contains("pick(REAL_BANNER, TEST_BANNER)"),
            "다른 줄은 그대로: {s}"
        );
        assert!(s.contains("TEST_BANNER = \"ca-app-pub-3940256099942544/6300978111\""), "테스트 상수는 그대로: {s}");
        assert!(std::fs::read_to_string(d.join(MANIFEST)).unwrap().contains("<meta-data"));
        // 같은 값이면 쓰지 않는다
        assert_eq!(write(&d, &patch).unwrap(), Vec::<String>::new());
        // 빈 문자열은 비우기
        let clear = Patch { interstitial: Some("  ".into()), ..Default::default() };
        assert_eq!(write(&d, &clear).unwrap(), ["AdIds.kt"]);
        assert_eq!(read(&d).unwrap().interstitial, None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn bad_input_writes_nothing() {
        let d = app("bad");
        let bad = |p: Patch| write(&d, &p).err().unwrap().to_string();
        // 앞 칸이 맞아도 뒤 칸이 틀리면 아무것도 쓰지 않는다
        let e = bad(Patch { banner: Some(UNIT.into()), rewarded: Some("nope".into()), ..Default::default() });
        assert!(e.contains("리워드"), "{e}");
        let e = bad(Patch { banner: Some(UNIT.into()), app_id: Some(UNIT.into()), ..Default::default() });
        assert!(e.contains("앱 ID"), "단위 ID 를 앱 ID 칸에: {e}");
        let e = bad(Patch { banner: Some("ca-app-pub-3940256099942544/6300978111".into()), ..Default::default() });
        assert!(e.contains("테스트"), "{e}");
        let e = bad(Patch { app_id: Some(String::new()), ..Default::default() });
        assert!(e.contains("앱 ID"), "앱 ID 는 비울 수 없다: {e}");
        assert_eq!(source(&d), SRC);
        assert_eq!(std::fs::read_to_string(d.join(MANIFEST)).unwrap(), MF);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_places_fail_loud() {
        let d = app("missing");
        std::fs::write(d.join(MANIFEST), "<application/>").unwrap();
        let e = write(&d, &Patch { banner: Some(UNIT.into()), app_id: Some(APP.into()), ..Default::default() });
        assert!(e.err().unwrap().to_string().contains("APPLICATION_ID"));
        assert_eq!(source(&d), SRC, "매니페스트를 못 고치면 AdIds.kt 도 안 쓴다");
        std::fs::write(find_file(&d).unwrap(), "object AdIds {}").unwrap();
        let e = write(&d, &Patch { banner: Some(UNIT.into()), ..Default::default() });
        assert!(e.err().unwrap().to_string().contains("REAL_BANNER"));
        let empty = std::env::temp_dir().join(format!("xita-adids-none-{}", crate::store::uniq_suffix()));
        assert!(write(&empty, &Patch::default()).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
