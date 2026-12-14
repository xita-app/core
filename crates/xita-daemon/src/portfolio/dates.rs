//! 날짜 계산 (이 컴퓨터 시간대 기준, 1970-01-01 부터의 일 수). 외부 crate 없이 civil 변환만 한다.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/*
 * 변경 전 정책: 오늘 = UTC 날짜.
 * 변경 후 정책: 오늘 = 이 컴퓨터 시간대 날짜 (`date +%z` 로 한 번 읽은 UTC 오프셋을 더한다. 못 읽으면 UTC).
 * 변경 이유: 한국 시간 오전(UTC 전날)에 '오늘' 수익·최근 N일 구간이 하루 밀려 보였다.
 * 영향 범위: 수익 기간 계산·미배포 날짜·바이탈 조회 구간. AdMob 날짜는 계정 시간대 그대로다.
 */
pub fn today() -> i64 {
    (now_secs() as i64 + local_offset_secs()).div_euclid(86_400)
}

fn local_offset_secs() -> i64 {
    static OFFSET: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFFSET.get_or_init(|| {
        std::process::Command::new("date")
            .arg("+%z")
            .output()
            .ok()
            .and_then(|o| parse_offset(String::from_utf8_lossy(&o.stdout).trim()))
            .unwrap_or(0)
    })
}

/// `+0900` / `-0430` → 초
fn parse_offset(s: &str) -> Option<i64> {
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if rest.len() != 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: i64 = rest[..2].parse().ok()?;
    let m: i64 = rest[2..].parse().ok()?;
    Some(sign * (h * 3600 + m * 60))
}

/// 일 수 → (년, 월, 일)
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn ymd(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn ymd_from_secs(secs: u64) -> String {
    ymd((secs / 86_400) as i64)
}

/// `2026-10-28` 또는 `2026-10-28T…` → 일 수
pub fn parse_day(s: &str) -> Option<i64> {
    let s = s.trim();
    let mut it = s.get(..10)?.split('-');
    let y = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let d = it.next()?.parse().ok()?;
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| days_from_civil(y, m, d))
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_utc_offsets() {
        assert_eq!(super::parse_offset("+0900"), Some(32_400));
        assert_eq!(super::parse_offset("-0430"), Some(-16_200));
        assert_eq!(super::parse_offset("Z"), None);
    }

    use super::*;

    #[test]
    fn civil_roundtrip() {
        for d in [0, 59, 60, 365, 19_000, 20_754] {
            let (y, m, dd) = civil(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        assert_eq!(ymd(0), "1970-01-01");
        assert_eq!(parse_day("2026-10-28T09:00:00Z").map(ymd).as_deref(), Some("2026-10-28"));
        assert_eq!(parse_day("nope"), None);
    }
}
