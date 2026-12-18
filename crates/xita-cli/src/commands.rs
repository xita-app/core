//! CLI 전용 명령 (`xita models --remote`, `xita efforts`). 슬래시 명령은 `xita_harness::commands`.

use std::path::Path;

use serde_json::{Value, json};
use xita_harness::commands::{models_lines, report_lines};
use xita_harness::config::Config;
use xita_harness::effort::{self, EffortCache, ProbeResult, Support};
use xita_harness::{Selection, build_provider, opencode_free, provider_section, remote_models, secrets, tr};
use xita_llm::Effort;

/// `remote` 면 목록을 다시 받아(캐시 갱신) 반영한 설정과 갱신 보고 줄을 돌려준다.
async fn refresh(cfg: &Config, home: &Path, remote: bool) -> (Config, Vec<String>) {
    let mut cfg = cfg.clone();
    let mut lines = Vec::new();
    if remote {
        if let Some(r) = opencode_free::refresh_if_needed(&cfg, home, true).await {
            opencode_free::apply(&mut cfg, home);
            lines.extend(report_lines(&r));
        }
        lines.extend(remote_models::refresh(&cfg, home).await);
        remote_models::apply(&mut cfg, home);
    }
    (cfg, lines)
}

/// `remote` 면 목록을 다시 받아(캐시 갱신) 반영한 뒤 보여 준다.
pub async fn models_text(cfg: &Config, home: &Path, remote: bool) -> String {
    let (cfg, mut lines) = refresh(cfg, home, remote).await;
    lines.extend(models_lines(&cfg, None));
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/* 모델·effort 조회 (새)
 * 변경 전 정책: CLI 로는 모델 목록을 사람용 텍스트(`xita models`)로만 볼 수 있었고, 추론 강도는
 *   TUI `/effort` 에서만 볼 수 있었다. 다른 앱·스크립트가 xita 의 지원 모델·지원 effort 를 읽을 길이 없었다.
 * 변경 후 정책: `xita models --json` 이 provider·모델·창 크기·모델별로 알아낸 effort 지원을 내보내고,
 *   `xita efforts` 가 강도 단계와 지금 모델의 지원 기록(받음·거부·모름)을 보여 준다. `--probe` 는 강도마다
 *   짧은 요청을 보내 직접 확인하고 캐시에 남긴다. 둘 다 `--json` 으로 기계 판독 결과를 낸다.
 * 변경 이유: xita 를 에이전트로 띄우는 다른 앱이 모델·effort 를 지정·조회할 수 있어야 한다 (소유자 요청 2026-11-20).
 * 영향 범위: CLI 명령 둘. 실행 시 모델·effort 지정(`-p`·`-m`·`-e`)과 협상 규칙은 그대로다.
 *   지원 기록은 기존 `$XITA_HOME/cache/effort.json` 을 읽기만 하고, --probe 만 그 캐시를 갱신한다. */
/// `xita models --json`: 다른 앱·스크립트가 읽는 목록 (모델별 알아낸 effort 지원 포함)
pub async fn models_json(cfg: &Config, home: &Path, remote: bool) -> Value {
    let (cfg, lines) = refresh(cfg, home, remote).await;
    let cache = EffortCache::load(home.join("cache").join("effort.json"));
    let providers: Vec<Value> = cfg
        .providers
        .iter()
        .map(|p| {
            let key = match p.api_key_env.as_deref() {
                None => "none",
                Some(env) if secrets::lookup(home, env).is_some() => "set",
                Some(_) => "missing",
            };
            let models: Vec<Value> = p
                .models
                .iter()
                .map(|m| {
                    let s = cache.get(&format!("{}/{}/{m}", p.id, p.api));
                    json!({"id": m, "context_window": p.window_for(m), "efforts": support_json(&s)})
                })
                .collect();
            json!({"id": p.id, "api": p.api, "base_url": p.base_url, "key": key, "models": models})
        })
        .collect();
    json!({
        "ok": true,
        "refresh": lines,
        "default": {"provider": cfg.default_provider, "model": default_model(&cfg)},
        "effort_levels": levels(),
        "providers": providers,
    })
}

/// `xita efforts`: 강도 단계와 지금 모델에서 알아낸 지원 기록. `probed` 는 방금 확인한 결과.
pub fn efforts_lines(
    cfg: &Config,
    home: &Path,
    sel: &Selection,
    probed: Option<&[(Effort, ProbeResult)]>,
) -> Vec<String> {
    let mut out = vec![tr!("강도 단계: {} (약한 것부터)", "effort levels: {} (weakest first)", levels().join(" · "))];
    if sel.provider.is_empty() || sel.model.is_empty() {
        out.push(tr!(
            "고른 모델 없음 — `xita models` 로 목록을 보고 `-p <provider> -m <model>` 로 고른다",
            "no model selected — see `xita models`, then pick with `-p <provider> -m <model>`"
        ));
        return out;
    }
    out.push(tr!(
        "지금: {} / {} · effort {}",
        "now: {} / {} · effort {}",
        sel.provider,
        sel.model,
        sel.effort.map_or_else(|| tr!("provider 기본값", "provider default"), |e| e.as_str().to_string())
    ));
    let s = support_of(cfg, home, sel);
    out.push(tr!(
        "이 모델에서 확인됨 — 받음: {} · 거부: {} · 아직 모름: {}",
        "known for this model — accepted: {} · rejected: {} · not tried: {}",
        names(&s.accepted),
        names(&s.rejected),
        names(&untried(&s))
    ));
    if let Some(results) = probed {
        for (e, r) in results {
            let what = match r {
                ProbeResult::Supported => tr!("지원", "supported"),
                ProbeResult::Rejected => tr!("거부", "rejected"),
                ProbeResult::Unknown(m) => tr!("확인 못 함 ({m})", "unknown ({m})"),
            };
            out.push(format!("  {} · {what}", e.as_str()));
        }
    }
    out.push(tr!(
        "지원 여부는 요청 때 provider 응답으로 판단한다 (거부되면 한 단계씩 낮춰 보낸다)",
        "support is decided from the provider response at request time (steps down when rejected)"
    ));
    out.push(tr!(
        "지정: xita -m {}/{} -e <level> · 다시 확인: xita efforts --probe",
        "set: xita -m {}/{} -e <level> · recheck: xita efforts --probe",
        sel.provider,
        sel.model
    ));
    out
}

/// `xita efforts --json`
pub fn efforts_json(cfg: &Config, home: &Path, sel: &Selection, probed: Option<&[(Effort, ProbeResult)]>) -> Value {
    let s = support_of(cfg, home, sel);
    let api = provider_section(cfg, &sel.provider).map(|p| p.api.clone()).unwrap_or_default();
    let mut v = json!({
        "ok": true,
        "levels": levels(),
        "selection": {"provider": sel.provider, "model": sel.model, "api": api, "effort": sel.effort},
        "default_effort": cfg.effort.as_deref().and_then(Effort::parse),
        "support": support_json(&s),
    });
    if let Some(results) = probed {
        v["probe"] = Value::Array(
            results
                .iter()
                .map(|(e, r)| match r {
                    ProbeResult::Supported => json!({"effort": e, "result": "supported"}),
                    ProbeResult::Rejected => json!({"effort": e, "result": "rejected"}),
                    ProbeResult::Unknown(m) => json!({"effort": e, "result": "unknown", "message": m}),
                })
                .collect(),
        );
    }
    v
}

/// 강도마다 짧은 요청을 보내 지원 여부를 확인하고 캐시에 남긴다 (`xita efforts --probe`)
pub async fn efforts_probe(
    cfg: &Config,
    home: &Path,
    sel: &Selection,
) -> Result<Vec<(Effort, ProbeResult)>, xita_harness::Error> {
    if sel.provider.is_empty() || sel.model.is_empty() {
        return Err(tr!(
            "고른 모델이 없다. `xita models` 로 목록을 보고 `-p <provider> -m <model>` 로 고른다",
            "no model selected. See `xita models`, then pick with `-p <provider> -m <model>`"
        )
        .into());
    }
    let section = provider_section(cfg, &sel.provider)?;
    let provider = build_provider(section, home)?;
    let cache = EffortCache::load(home.join("cache").join("effort.json"));
    Ok(effort::probe(provider.as_ref(), &sel.model, &cache).await)
}

fn levels() -> Vec<&'static str> {
    Effort::ALL.iter().map(|e| e.as_str()).collect()
}

fn names(set: &std::collections::BTreeSet<Effort>) -> String {
    if set.is_empty() { "-".into() } else { set.iter().map(|e| e.as_str()).collect::<Vec<_>>().join(", ") }
}

/// 아직 확인하지 않은 강도
fn untried(s: &Support) -> std::collections::BTreeSet<Effort> {
    Effort::ALL.into_iter().filter(|e| !s.accepted.contains(e) && !s.rejected.contains(e)).collect()
}

fn support_json(s: &Support) -> Value {
    json!({"accepted": s.accepted, "rejected": s.rejected, "untried": untried(s)})
}

fn support_of(cfg: &Config, home: &Path, sel: &Selection) -> Support {
    let Ok(p) = provider_section(cfg, &sel.provider) else { return Support::default() };
    let cache = EffortCache::load(home.join("cache").join("effort.json"));
    cache.get(&format!("{}/{}/{}", p.id, p.api, sel.model))
}

/// 설정이 가리키는 기본 모델 (없으면 그 provider 의 첫 모델)
fn default_model(cfg: &Config) -> Option<String> {
    if cfg.default_provider.is_empty() {
        return None;
    }
    cfg.default_model.clone().or_else(|| {
        provider_section(cfg, &cfg.default_provider).ok().and_then(|p| p.default_model().map(str::to_string))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xita_harness::config::{self, Layers};

    /// provider 둘(lite·ollama)과 effort 캐시가 든 임시 home
    fn home(tag: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!("xita-cli-catalog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("cache")).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[[providers]]\nid = \"lite\"\nbase_url = \"http://lite:4000/v1\"\nmodels = [\"q\"]\ntimeout_secs = 180\n\
             [[providers]]\nid = \"ollama\"\nbase_url = \"http://127.0.0.1:11434/v1\"\nmodels = [\"qwen3\"]\ntimeout_secs = 180\n",
        )
        .unwrap();
        std::fs::write(
            home.join("cache").join("effort.json"),
            r#"{"ollama/openai-chat/qwen3":{"accepted":["low","max"],"rejected":["medium"]}}"#,
        )
        .unwrap();
        home
    }

    fn cfg(home: &Path) -> Config {
        config::load(&Layers { home: home.to_path_buf(), profile: None, patches: vec![] }).unwrap()
    }

    #[tokio::test]
    async fn models_json_carries_models_and_known_efforts() {
        let h = home("models");
        let v = models_json(&cfg(&h), &h, false).await;
        assert_eq!(v["ok"], json!(true));
        assert_eq!(v["effort_levels"], json!(["none", "low", "medium", "high", "xhigh", "max", "ultra"]));
        let ollama = v["providers"].as_array().unwrap().iter().find(|p| p["id"] == json!("ollama")).unwrap();
        let m = &ollama["models"][0];
        assert_eq!(m["id"], json!("qwen3"));
        assert_eq!(m["efforts"]["accepted"], json!(["low", "max"]), "캐시에 남긴 지원 기록");
        assert_eq!(m["efforts"]["rejected"], json!(["medium"]));
        assert_eq!(m["efforts"]["untried"], json!(["none", "high", "xhigh", "ultra"]));
        assert!(m["context_window"].as_u64().unwrap() > 0);
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn efforts_json_reports_selection_and_support() {
        let h = home("efforts");
        let c = cfg(&h);
        let sel = xita_harness::select(&c, None, Some("ollama/qwen3"), Some(Effort::Max)).unwrap();
        let v = efforts_json(&c, &h, &sel, None);
        assert_eq!(v["selection"]["provider"], json!("ollama"));
        assert_eq!(v["selection"]["model"], json!("qwen3"));
        assert_eq!(v["selection"]["effort"], json!("max"));
        assert_eq!(v["support"]["accepted"], json!(["low", "max"]));
        assert!(v.get("probe").is_none(), "--probe 없이는 확인 결과를 넣지 않는다");
        let lines = efforts_lines(&c, &h, &sel, None);
        assert!(lines.iter().any(|l| l.contains("ollama / qwen3")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("low, max")), "{lines:?}");
        let _ = std::fs::remove_dir_all(&h);
    }

    #[test]
    fn efforts_without_a_model_still_lists_levels() {
        let h = home("empty");
        let c = cfg(&h);
        let sel = xita_harness::select(&c, None, None, None).unwrap();
        let lines = efforts_lines(&c, &h, &sel, None);
        assert!(lines[0].contains("none") && lines[0].contains("ultra"), "{lines:?}");
        assert_eq!(efforts_json(&c, &h, &sel, None)["support"]["accepted"], json!([]));
        let _ = std::fs::remove_dir_all(&h);
    }
}
