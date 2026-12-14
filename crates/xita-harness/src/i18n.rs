//! 화면 언어 (한국어·영어). 프로세스 하나에 하나: 데몬·CLI 모두 `$XITA_HOME/settings.toml` 의 `language` 를 따른다.
//!
//! 문장은 쓰는 곳에 두 언어를 나란히 적는다 (`tr!("한국어 {x}", "English {x}")`). 번역 표를 따로 두지 않아
//! 문장과 인자가 어긋날 일이 없다.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static EN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Ko,
    En,
}

pub const LANGS: &[(Lang, &str, &str)] = &[(Lang::Ko, "ko", "한국어"), (Lang::En, "en", "English")];

impl Lang {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "ko" | "kr" | "korean" | "한국어" | "한글" => Some(Self::Ko),
            "en" | "english" | "영어" => Some(Self::En),
            _ => None,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Ko => "ko",
            Self::En => "en",
        }
    }
}

pub fn current() -> Lang {
    if EN.load(Ordering::Relaxed) { Lang::En } else { Lang::Ko }
}

pub fn en() -> bool {
    EN.load(Ordering::Relaxed)
}

pub fn set(lang: Lang) {
    EN.store(lang == Lang::En, Ordering::Relaxed);
}

/// settings.toml 에서 다시 읽는다 (없으면 한국어)
pub fn load(home: &Path) -> Lang {
    let lang = crate::settings::load(home).language.as_deref().and_then(Lang::parse).unwrap_or(Lang::Ko);
    set(lang);
    lang
}

/// `tr!("한국어 {x}", "English {x}")` → 지금 언어의 `String`
#[macro_export]
macro_rules! tr {
    ($ko:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::i18n::en() { format!($en $(, $arg)*) } else { format!($ko $(, $arg)*) }
    };
}

/// 인자 없는 짧은 문구 (`&'static str`)
pub fn t(ko: &'static str, en: &'static str) -> &'static str {
    if self::en() { en } else { ko }
}

/// 천 단위 콤마: 1234567 → `1,234,567` (화면에 보이는 개수·토큰 수는 모두 이걸로)
pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod commas_tests {
    #[test]
    fn groups_by_thousands() {
        assert_eq!(super::commas(0), "0");
        assert_eq!(super::commas(999), "999");
        assert_eq!(super::commas(1_000), "1,000");
        assert_eq!(super::commas(17_612), "17,612");
        assert_eq!(super::commas(1_234_567), "1,234,567");
    }
}
