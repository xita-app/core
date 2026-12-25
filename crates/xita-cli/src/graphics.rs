//! 대화 영역의 그림: kitty graphics protocol 지원 감지, ```svg → PNG, 유니코드 자리표시 줄, 전송 APC.
//!
//! 그림은 유니코드 자리표시(U+10EEEE + 행·열 결합 문자, 이미지 id 는 전경색 24bit)로 그린다. 자리표시는 평범한
//! 글자라 ratatui 버퍼 diff·스크롤·다시 그리기를 그대로 따라간다. 이미지 자체(PNG)는 그리기 전에 한 번만
//! 터미널로 보내고(가상 배치 `a=T,U=1,q=2`), 같은 그림은 다시 보내지 않는다.
//! 실패하면 어느 단계에서든 None — 부르는 쪽은 원문 코드 블록을 그대로 그린다.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use base64::Engine;
use ratatui::style::{Color, Style};
use resvg::{tiny_skia, usvg};

use crate::render::Cells;

/// 자리표시 글자 (Private Use)
const PLACEHOLDER: char = '\u{10EEEE}';

/// 행·열 번호 결합 문자 — kitty `gen/rowcolumn-diacritics.txt` 순서 그대로 (i 번째 = 숫자 i)
#[rustfmt::skip]
const DIACRITICS: [char; 297] = [
    '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}', '\u{033F}',
    '\u{0346}', '\u{034A}', '\u{034B}', '\u{034C}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035B}', '\u{0363}', '\u{0364}', '\u{0365}', '\u{0366}', '\u{0367}', '\u{0368}', '\u{0369}',
    '\u{036A}', '\u{036B}', '\u{036C}', '\u{036D}', '\u{036E}', '\u{036F}', '\u{0483}', '\u{0484}',
    '\u{0485}', '\u{0486}', '\u{0487}', '\u{0592}', '\u{0593}', '\u{0594}', '\u{0595}', '\u{0597}',
    '\u{0598}', '\u{0599}', '\u{059C}', '\u{059D}', '\u{059E}', '\u{059F}', '\u{05A0}', '\u{05A1}',
    '\u{05A8}', '\u{05A9}', '\u{05AB}', '\u{05AC}', '\u{05AF}', '\u{05C4}', '\u{0610}', '\u{0611}',
    '\u{0612}', '\u{0613}', '\u{0614}', '\u{0615}', '\u{0616}', '\u{0617}', '\u{0657}', '\u{0658}',
    '\u{0659}', '\u{065A}', '\u{065B}', '\u{065D}', '\u{065E}', '\u{06D6}', '\u{06D7}', '\u{06D8}',
    '\u{06D9}', '\u{06DA}', '\u{06DB}', '\u{06DC}', '\u{06DF}', '\u{06E0}', '\u{06E1}', '\u{06E2}',
    '\u{06E4}', '\u{06E7}', '\u{06E8}', '\u{06EB}', '\u{06EC}', '\u{0730}', '\u{0732}', '\u{0733}',
    '\u{0735}', '\u{0736}', '\u{073A}', '\u{073D}', '\u{073F}', '\u{0740}', '\u{0741}', '\u{0743}',
    '\u{0745}', '\u{0747}', '\u{0749}', '\u{074A}', '\u{07EB}', '\u{07EC}', '\u{07ED}', '\u{07EE}',
    '\u{07EF}', '\u{07F0}', '\u{07F1}', '\u{07F3}', '\u{0816}', '\u{0817}', '\u{0818}', '\u{0819}',
    '\u{081B}', '\u{081C}', '\u{081D}', '\u{081E}', '\u{081F}', '\u{0820}', '\u{0821}', '\u{0822}',
    '\u{0823}', '\u{0825}', '\u{0826}', '\u{0827}', '\u{0829}', '\u{082A}', '\u{082B}', '\u{082C}',
    '\u{082D}', '\u{0951}', '\u{0953}', '\u{0954}', '\u{0F82}', '\u{0F83}', '\u{0F86}', '\u{0F87}',
    '\u{135D}', '\u{135E}', '\u{135F}', '\u{17DD}', '\u{193A}', '\u{1A17}', '\u{1A75}', '\u{1A76}',
    '\u{1A77}', '\u{1A78}', '\u{1A79}', '\u{1A7A}', '\u{1A7B}', '\u{1A7C}', '\u{1B6B}', '\u{1B6D}',
    '\u{1B6E}', '\u{1B6F}', '\u{1B70}', '\u{1B71}', '\u{1B72}', '\u{1B73}', '\u{1CD0}', '\u{1CD1}',
    '\u{1CD2}', '\u{1CDA}', '\u{1CDB}', '\u{1CE0}', '\u{1DC0}', '\u{1DC1}', '\u{1DC3}', '\u{1DC4}',
    '\u{1DC5}', '\u{1DC6}', '\u{1DC7}', '\u{1DC8}', '\u{1DC9}', '\u{1DCB}', '\u{1DCC}', '\u{1DD1}',
    '\u{1DD2}', '\u{1DD3}', '\u{1DD4}', '\u{1DD5}', '\u{1DD6}', '\u{1DD7}', '\u{1DD8}', '\u{1DD9}',
    '\u{1DDA}', '\u{1DDB}', '\u{1DDC}', '\u{1DDD}', '\u{1DDE}', '\u{1DDF}', '\u{1DE0}', '\u{1DE1}',
    '\u{1DE2}', '\u{1DE3}', '\u{1DE4}', '\u{1DE5}', '\u{1DE6}', '\u{1DFE}', '\u{20D0}', '\u{20D1}',
    '\u{20D4}', '\u{20D5}', '\u{20D6}', '\u{20D7}', '\u{20DB}', '\u{20DC}', '\u{20E1}', '\u{20E7}',
    '\u{20E9}', '\u{20F0}', '\u{2CEF}', '\u{2CF0}', '\u{2CF1}', '\u{2DE0}', '\u{2DE1}', '\u{2DE2}',
    '\u{2DE3}', '\u{2DE4}', '\u{2DE5}', '\u{2DE6}', '\u{2DE7}', '\u{2DE8}', '\u{2DE9}', '\u{2DEA}',
    '\u{2DEB}', '\u{2DEC}', '\u{2DED}', '\u{2DEE}', '\u{2DEF}', '\u{2DF0}', '\u{2DF1}', '\u{2DF2}',
    '\u{2DF3}', '\u{2DF4}', '\u{2DF5}', '\u{2DF6}', '\u{2DF7}', '\u{2DF8}', '\u{2DF9}', '\u{2DFA}',
    '\u{2DFB}', '\u{2DFC}', '\u{2DFD}', '\u{2DFE}', '\u{2DFF}', '\u{A66F}', '\u{A67C}', '\u{A67D}',
    '\u{A6F0}', '\u{A6F1}', '\u{A8E0}', '\u{A8E1}', '\u{A8E2}', '\u{A8E3}', '\u{A8E4}', '\u{A8E5}',
    '\u{A8E6}', '\u{A8E7}', '\u{A8E8}', '\u{A8E9}', '\u{A8EA}', '\u{A8EB}', '\u{A8EC}', '\u{A8ED}',
    '\u{A8EE}', '\u{A8EF}', '\u{A8F0}', '\u{A8F1}', '\u{AAB0}', '\u{AAB2}', '\u{AAB3}', '\u{AAB7}',
    '\u{AAB8}', '\u{AABE}', '\u{AABF}', '\u{AAC1}', '\u{FE20}', '\u{FE21}', '\u{FE22}', '\u{FE23}',
    '\u{FE24}', '\u{FE25}', '\u{FE26}', '\u{10A0F}', '\u{10A38}', '\u{1D185}', '\u{1D186}',
    '\u{1D187}', '\u{1D188}', '\u{1D189}', '\u{1D1AA}', '\u{1D1AB}', '\u{1D1AC}', '\u{1D1AD}',
    '\u{1D242}', '\u{1D243}', '\u{1D244}',
];

/// 그림 한 장이 차지하는 최대 행 수 (긴 세로 그림이 대화를 다 덮지 않게)
pub const MAX_ROWS: usize = 30;
/// 보내는 PNG 의 긴 변 상한 (픽셀). 넘으면 줄여 보내고, 터미널이 칸 크기에 맞춰 늘린다
const MAX_PX: f32 = 2048.0;
/// 이 길이를 넘는 svg 원문은 그리지 않는다 (해석 시간·메모리)
const MAX_SRC: usize = 1 << 20;
/// 로컬 이미지 파일 크기 상한 (10 MiB)
const MAX_IMG_FILE: u64 = 10 * 1024 * 1024;
/// 줄이려고 풀어 볼 PNG 의 최대 화소 수 (풀면 256 MiB). 넘으면 원본을 그대로 보낸다
const MAX_SHRINK_PIXELS: u64 = 64 * 1024 * 1024;
/// base64 청크 크기 (kitty 규격: 4096 이하, 마지막 말고는 4의 배수)
const CHUNK: usize = 4096;
/// 셀 픽셀 크기를 모를 때 가정하는 값
const DEFAULT_CELL: (u32, u32) = (8, 16);

/// 터미널에 보낸(또는 보낼) 그림 한 장
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    pub id: u32,
    pub cols: usize,
    pub rows: usize,
}

#[derive(Default)]
struct State {
    /// (원문·칸 수·셀 크기) 해시 → 그림 (None = 실패했으니 다시 시도하지 않는다)
    cache: HashMap<u64, Option<Image>>,
    used: HashSet<u32>,
    /// 아직 터미널에 쓰지 않은 전송 APC
    pending: Vec<u8>,
}

static ON: AtomicBool = AtomicBool::new(false);
static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();

/// 잠금이 독(poison)돼도 TUI 를 죽이지 않는다 — 안의 값을 그대로 쓴다
fn state() -> MutexGuard<'static, State> {
    STATE.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

/* kitty graphics 지원 감지 (새, 2026-12-08 / muxy 추가, 2026-12-08)
 * 변경 전 정책: `TERM_PROGRAM` 화이트리스트에 `kitty`, `ghostty`, `BeamLink`만 있어 Muxy 데스크탑에서는 `XITA_GRAPHICS=1`을 직접 켜야 했다.
 * 변경 후 정책: 환경 변수 표준 신호로 판단한다. `XITA_GRAPHICS=0/off` 면 끄고 `1/on` 이면 켠다(수동 우선).
 *   tmux·screen 안이면 끈다(자리표시·APC 가 그대로 통과하지 않는다). `TERM=xterm-kitty|xterm-ghostty`,
 *   `KITTY_WINDOW_ID`, `TERM_PROGRAM=kitty|ghostty|BeamLink|muxy` 이면 켠다. 나머지는 끈다.
 *   WezTerm 은 kitty 그래픽은 일부 되지만 유니코드 자리표시를 지원하지 않아(wezterm#986) 넣지 않는다 —
 *   넣으면 자리표시 글자가 깨진 글자로 찍힌다.
 * 변경 이유: Muxy 데스크탑도 libghostty-vt 기반으로 kitty graphics + 유니코드 자리표시를 지원하며 `TERM_PROGRAM=muxy`로 셸을 띄운다 (소유자 요청 2026-12-08).
 * 영향 범위: TUI 시작 때 한 번. 꺼져 있으면 ```svg 는 원문 코드 블록, ```mermaid 는 박스/골격으로 나온다. */
pub fn supported(var: impl Fn(&str) -> Option<String>) -> bool {
    let get = |k: &str| var(k).map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
    match get("XITA_GRAPHICS").as_deref() {
        Some("0" | "off" | "no" | "false") => return false,
        Some("1" | "on" | "yes" | "true") => return true,
        _ => {}
    }
    let term = get("TERM").unwrap_or_default();
    if get("TMUX").is_some() || get("STY").is_some() || term.starts_with("screen") || term.starts_with("tmux") {
        return false;
    }
    if matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty") || get("KITTY_WINDOW_ID").is_some() {
        return true;
    }
    matches!(get("TERM_PROGRAM").as_deref(), Some("kitty" | "ghostty" | "beamlink" | "muxy"))
}

/// 터미널 외관이 어두운지 (그림 색 고르기). 판정 전 기본은 어두움
static DARK: AtomicBool = AtomicBool::new(true);

/// 지금 그림을 어두운 터미널용으로 그릴지
pub fn dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

/* 터미널 외관(라이트/다크) 판정 (새, 2026-12-09)
 * 변경 전 정책: 외관을 보지 않았다. Mermaid 그림은 늘 흰 바탕이었다.
 * 변경 후 정책: 기다리는 질의 없이 판정한다. 순서: `XITA_APPEARANCE=light|dark`(수동) → `COLORFGBG` 의 배경 번호
 *   (7·9~15 밝음, 0~6·8 어두움) → macOS 시스템 외관(`defaults read -g AppleInterfaceStyle` 이 Dark 면 어두움,
 *   macOS 인데 값이 없으면 밝음) → 모두 모르면 어두움. OSC 11 배경색 질의는 하지 않는다 — TUI 는 응답을 기다리는
 *   질의를 하지 않는 정책이고(xitad PTY 실행에는 답할 터미널이 없고, 늦게 온 응답은 입력창에 글자로 샌다).
 * 변경 이유: 다크 터미널에서 Mermaid 흰 판이 튀었다 — 외관에 맞춰 그린다 (소유자 요청 2026-12-09).
 * 영향 범위: TUI 시작과 창 포커스가 돌아올 때. 그림 색만 바뀌고 글자 색(터미널 색)은 그대로. */
pub fn appearance(var: impl Fn(&str) -> Option<String>, system_dark: impl FnOnce() -> Option<bool>) -> bool {
    let get = |k: &str| var(k).map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
    match get("XITA_APPEARANCE").as_deref() {
        Some("dark") => return true,
        Some("light") => return false,
        _ => {}
    }
    if let Some(bg) = get("COLORFGBG").and_then(|v| v.rsplit(';').next().and_then(|b| b.parse::<u8>().ok())) {
        return !(bg == 7 || bg >= 9);
    }
    system_dark().unwrap_or(true)
}

/// macOS 시스템 외관. macOS 가 아니거나 읽지 못하면 None
fn macos_dark() -> Option<bool> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    // 밝은 외관에서는 키가 없어 실패로 끝난다
    Some(out.status.success() && String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("dark"))
}

/// 외관을 다시 판정한다. 바뀌었으면 true (부르는 쪽이 그린 줄 캐시를 비운다)
pub fn refresh_appearance() -> bool {
    if !ON.load(Ordering::Relaxed) {
        return false;
    }
    let now = appearance(|k| std::env::var(k).ok(), macos_dark);
    DARK.swap(now, Ordering::Relaxed) != now
}

/// TUI 시작: 지원하는 터미널이면 그림을 켜고 외관을 판정한다
pub fn start() {
    let on = supported(|k| std::env::var(k).ok());
    ON.store(on, Ordering::Relaxed);
    if on {
        refresh_appearance();
    }
}

/// TUI 끝: 끄고 기억을 비운다. 대체 화면을 나오면 터미널도 그림을 버리므로, 다시 들어오면 새로 보내야 한다
pub fn stop() {
    ON.store(false, Ordering::Relaxed);
    let mut s = state();
    s.cache.clear();
    s.used.clear();
    s.pending.clear();
}

/// 셀 하나의 픽셀 크기. 터미널이 창 픽셀을 알려 주지 않으면(원격 등) 8×16 으로 가정한다
fn cell_px() -> (u32, u32) {
    let Ok(ws) = ratatui::crossterm::terminal::window_size() else { return DEFAULT_CELL };
    if ws.width == 0 || ws.height == 0 || ws.columns == 0 || ws.rows == 0 {
        return DEFAULT_CELL;
    }
    let (w, h) = (u32::from(ws.width / ws.columns), u32::from(ws.height / ws.rows));
    if (2..=200).contains(&w) && (2..=400).contains(&h) { (w, h) } else { DEFAULT_CELL }
}

/// 닫힌 ```svg 블록 본문을 `cols` 칸 안의 그림으로. 그림이 꺼져 있거나 실패하면 None (원문 유지).
pub fn svg(src: &str, cols: usize) -> Option<Image> {
    if !ON.load(Ordering::Relaxed) {
        return None;
    }
    picture(src, cols, cell_px())
}

/// 마크다운 `![alt](path)` 로컬 이미지 파일(PNG·SVG)을 `cols` 칸 안의 그림으로. 꺼져 있거나 실패하면 None.
pub fn image_file(src: &str, cols: usize) -> Option<Image> {
    if !ON.load(Ordering::Relaxed) {
        return None;
    }
    image_file_at(src, cols, cell_px())
}

/// 로컬 PNG/SVG 파일을 읽어 kitty 그림으로. 절대 경로·`~/`·`file://`만 허용한다.
pub(crate) fn image_file_at(src: &str, cols: usize, cell: (u32, u32)) -> Option<Image> {
    let raw = src.trim();
    if raw.starts_with("http://") || raw.starts_with("https://") || raw.is_empty() {
        return None;
    }
    let path_str = if let Some(rest) = raw.strip_prefix("file://") {
        rest.to_string()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").ok()?;
        format!("{home}/{rest}")
    } else {
        raw.to_string()
    };
    let path = std::path::Path::new(&path_str);
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMG_FILE {
        return None;
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "svg" => {
            let text = std::fs::read_to_string(path).ok()?;
            picture(&text, cols, cell)
        }
        "png" => {
            let bytes = std::fs::read(path).ok()?;
            png_picture(&bytes, cols, cell)
        }
        _ => None,
    }
}

/// PNG 바이트를 캐시하고 전송 APC 를 쌓는다. 헤더(IHDR)에서 폭·높이를 읽어 `cols`·`MAX_ROWS` 안에 맞춘다.
fn png_picture(png: &[u8], cols: usize, cell: (u32, u32)) -> Option<Image> {
    let cols = cols.min(DIACRITICS.len());
    if cols == 0 || png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" || &png[12..16] != b"IHDR" {
        return None;
    }
    let sw = u32::from_be_bytes([png[16], png[17], png[18], png[19]]) as f32;
    let sh = u32::from_be_bytes([png[20], png[21], png[22], png[23]]) as f32;
    if !(sw.is_finite() && sh.is_finite() && sw > 0.0 && sh > 0.0) {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (b"png", png, cols, cell).hash(&mut h);
    let key = h.finish();
    if let Some(hit) = state().cache.get(&key) {
        return *hit;
    }
    let (cw, ch) = (cell.0 as f32, cell.1 as f32);
    let mut scale = cols as f32 * cw / sw;
    if sh * scale > MAX_ROWS as f32 * ch {
        scale = MAX_ROWS as f32 * ch / sh;
    }
    let used_cols = ((sw * scale / cw).ceil() as usize).clamp(1, cols);
    let rows = ((sh * scale / ch).ceil() as usize).clamp(1, MAX_ROWS);
    // 셀 픽셀을 모르면(기본값) 실제 화면이 더 촘촘할 수 있어 두 배 여유를 둔다
    let density = if cell == DEFAULT_CELL { 2.0 } else { 1.0 };
    let small = shrink_png(png, (sw as u32, sh as u32), sw * scale * density);
    let mut s = state();
    let mut id = (key as u32) & 0x00FF_FFFF;
    while id == 0 || s.used.contains(&id) {
        id = (id + 1) & 0x00FF_FFFF;
    }
    s.used.insert(id);
    let apc = transmit(id, used_cols, rows, small.as_deref().unwrap_or(png));
    s.pending.extend(apc);
    let img = Image { id, cols: used_cols, rows };
    s.cache.insert(key, Some(img));
    Some(img)
}

/* 큰 PNG 를 표시 크기에 맞춰 줄이기
 * 변경 전 정책: 로컬 PNG 를 원본 화소 그대로 보냈다. 파일은 작아도 터미널은 풀어 놓은 크기로 들고 있어
 *   (2240×3882 = 33 MB) 몇 장이면 터미널의 그림 저장 한도를 넘고, 밀려난 그림은 다시 보내지 않아 빈칸이 됐다.
 * 변경 후 정책: 원본 폭이 보이는 폭(`shown` 픽셀)의 2배 이상이면 정수 배로 평균해 줄여 보낸다. 보이는 폭보다
 *   작아지지는 않는다. 해독하지 못하거나 화소가 [`MAX_SHRINK_PIXELS`] 를 넘으면 None — 원본을 그대로 보낸다.
 * 변경 이유: 보이지 않는 화소가 전송·터미널 메모리·그리기 시간을 쓰지 않게.
 * 영향 범위: 대화에 나온 로컬 PNG. 칸·행 수(자리)와 svg·Mermaid 그림은 그대로. */
fn shrink_png(png: &[u8], (width, height): (u32, u32), shown: f32) -> Option<Vec<u8>> {
    let factor = (width as f32 / shown.max(1.0)) as u32;
    if factor < 2 || u64::from(width) * u64::from(height) > MAX_SHRINK_PIXELS {
        return None;
    }
    // 해독기가 어떤 입력에 패닉해도 TUI 는 원본을 보낼 뿐이다
    std::panic::catch_unwind(|| {
        let big = tiny_skia::Pixmap::decode_png(png).ok()?;
        let mut small = tiny_skia::Pixmap::new(big.width().div_ceil(factor), big.height().div_ceil(factor))?;
        let (bw, bh) = (big.width() as usize, big.height() as usize);
        let (sw, f) = (small.width() as usize, factor as usize);
        // 두 Pixmap 모두 투명도가 곱해진 값이라 그냥 평균하면 된다
        for (i, out) in small.data_mut().chunks_exact_mut(4).enumerate() {
            let (x0, y0) = (i % sw * f, i / sw * f);
            let (x1, y1) = ((x0 + f).min(bw), (y0 + f).min(bh));
            let mut sum = [0u32; 4];
            for y in y0..y1 {
                for px in big.data()[(y * bw + x0) * 4..(y * bw + x1) * 4].chunks_exact(4) {
                    sum.iter_mut().zip(px).for_each(|(s, v)| *s += u32::from(*v));
                }
            }
            let n = ((x1 - x0) * (y1 - y0)) as u32;
            out.iter_mut().zip(sum).for_each(|(o, s)| *o = ((s + n / 2) / n) as u8);
        }
        small.encode_png().ok()
    })
    .ok()
    .flatten()
}

/// 캐시를 보고, 없으면 PNG 로 그려 전송 APC 를 쌓아 둔다 ([`flush`] 가 그리기 전에 보낸다)
pub(crate) fn picture(src: &str, cols: usize, cell: (u32, u32)) -> Option<Image> {
    let cols = cols.min(DIACRITICS.len());
    if cols == 0 || src.len() > MAX_SRC {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (src, cols, cell).hash(&mut h);
    let key = h.finish();
    if let Some(hit) = state().cache.get(&key) {
        return *hit;
    }
    // 그리기는 잠금 밖에서. svg 해석기가 어떤 입력에 패닉해도 TUI 는 원문으로 돌아갈 뿐이다
    let made = std::panic::catch_unwind(|| rasterize(src, cols, cell)).ok().flatten();
    let mut s = state();
    let img = made.map(|(png, cols, rows)| {
        // id 는 전경색 24bit 에 담는다. 0 과 이미 쓴 id 는 피한다
        let mut id = (key as u32) & 0x00FF_FFFF;
        while id == 0 || s.used.contains(&id) {
            id = (id + 1) & 0x00FF_FFFF;
        }
        s.used.insert(id);
        let apc = transmit(id, cols, rows, &png);
        s.pending.extend(apc);
        Image { id, cols, rows }
    });
    s.cache.insert(key, img);
    img
}

fn fonts() -> Arc<usvg::fontdb::Database> {
    FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone()
}

/// svg → (PNG, 칸, 행). 폭은 `cols` 칸에 맞추고 높이는 비율대로, [`MAX_ROWS`] 를 넘으면 행에 맞춰 줄인다.
fn rasterize(src: &str, cols: usize, cell: (u32, u32)) -> Option<(Vec<u8>, usize, usize)> {
    let opt = usvg::Options {
        fontdb: fonts(),
        // 대화에 온 svg 가 로컬 파일(`<image href="/…">`)을 읽지 않게 한다. data: URI 만 받는다
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_str(src, &opt).ok()?;
    let (sw, sh) = (tree.size().width(), tree.size().height());
    if !(sw.is_finite() && sh.is_finite() && sw > 0.0 && sh > 0.0) {
        return None;
    }
    let (cw, ch) = (cell.0 as f32, cell.1 as f32);
    let mut scale = cols as f32 * cw / sw;
    if sh * scale > MAX_ROWS as f32 * ch {
        scale = MAX_ROWS as f32 * ch / sh;
    }
    let (pw, ph) = (sw * scale, sh * scale);
    let used_cols = ((pw / cw).ceil() as usize).clamp(1, cols);
    let rows = ((ph / ch).ceil() as usize).clamp(1, MAX_ROWS);
    let shrink = (MAX_PX / pw.max(ph)).min(1.0);
    let (w, h) = ((pw * shrink).round().max(1.0) as u32, (ph * shrink).round().max(1.0) as u32);
    let mut pix = tiny_skia::Pixmap::new(w, h)?;
    // 배경이 없는 svg 가 대부분이라 흰 바탕에 그린다 (어두운 테마에서 검은 선이 사라지지 않게).
    // 어두운 터미널용 Mermaid 그림(투명 표시)만 바탕 없이 그려 터미널 배경이 비치게 한다
    if !src.contains(crate::mermaid_svg::TRANSPARENT_MARK) {
        pix.fill(tiny_skia::Color::WHITE);
    }
    let s = scale * shrink;
    resvg::render(&tree, tiny_skia::Transform::from_scale(s, s), &mut pix.as_mut());
    let png = pix.encode_png().ok()?;
    Some((png, used_cols, rows))
}

/// PNG 를 보내고 가상 배치(유니코드 자리표시용)를 만드는 APC. base64 를 [`CHUNK`] 바이트씩 나눈다.
/// 첫 조각만 키를 다 싣고, 이어지는 조각은 `m` 만 싣는다. `q=2` 라 터미널은 아무 답도 하지 않는다.
fn transmit(id: u32, cols: usize, rows: usize, png: &[u8]) -> Vec<u8> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(CHUNK).collect();
    let mut out = Vec::with_capacity(b64.len() + chunks.len() * 16 + 64);
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            out.extend(format!("\x1b_Ga=T,U=1,q=2,f=100,t=d,i={id},c={cols},r={rows},m={more};").as_bytes());
        } else {
            out.extend(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// 쌓인 전송 APC 를 터미널에 쓴다. ratatui 그리기 전에 부른다. 쓰기 실패는 무시한다 (그림이 비어 보일 뿐)
pub fn flush(out: &mut impl Write) {
    let buf = std::mem::take(&mut state().pending);
    if !buf.is_empty() {
        let _ = out.write_all(&buf);
        let _ = out.flush();
    }
}

/// 그림 자리 줄들. 칸마다 자리표시 + 행 결합 문자 + 열 결합 문자, 전경색 = 이미지 id.
/// 결합 문자는 폭이 0 이라 한 줄의 폭은 정확히 `cols` 칸이다.
pub fn rows(img: Image, base: Style) -> Vec<Cells> {
    let [_, r, g, b] = img.id.to_be_bytes();
    let st = base.fg(Color::Rgb(r, g, b));
    DIACRITICS
        .iter()
        .take(img.rows)
        .map(|&row| {
            let mut c = Cells::with_capacity(img.cols * 3);
            for &col in DIACRITICS.iter().take(img.cols) {
                c.push((PLACEHOLDER, st));
                c.push((row, st));
                c.push((col, st));
            }
            c
        })
        .collect()
}

/// 글에서 그림 자리표시(U+10EEEE 와 바로 뒤따르는 결합 문자)를 지운다. 없으면 None (그대로 쓰면 된다).
/// 평범한 글의 결합 문자(히브리어·아랍어 부호 등)는 자리표시 뒤가 아니면 남긴다.
pub fn strip_placeholders(text: &str) -> Option<String> {
    if !text.contains(PLACEHOLDER) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut in_cell = false;
    for ch in text.chars() {
        if ch == PLACEHOLDER {
            in_cell = true;
        } else if !(in_cell && DIACRITICS.contains(&ch)) {
            in_cell = false;
            out.push(ch);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn detects_graphics_terminals_from_standard_signals() {
        assert!(supported(env(&[("TERM", "xterm-kitty")])));
        assert!(supported(env(&[("TERM", "xterm-ghostty")])));
        assert!(supported(env(&[("TERM", "xterm-256color"), ("KITTY_WINDOW_ID", "3")])));
        assert!(supported(env(&[("TERM_PROGRAM", "ghostty")])));
        assert!(supported(env(&[("TERM_PROGRAM", "BeamLink")])));
        assert!(supported(env(&[("TERM_PROGRAM", "muxy")])));
        assert!(supported(env(&[("TERM_PROGRAM", "Muxy")])));
        // 모르는 터미널·자리표시 미지원·아무 신호 없음
        assert!(!supported(env(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "Apple_Terminal")])));
        assert!(!supported(env(&[("TERM_PROGRAM", "WezTerm")])));
        assert!(!supported(env(&[])));
        // 다중화기 안은 끈다
        assert!(!supported(env(&[("TERM_PROGRAM", "ghostty"), ("TMUX", "/tmp/tmux-1/default,1,0")])));
        assert!(!supported(env(&[("TERM", "screen-256color"), ("KITTY_WINDOW_ID", "1")])));
        // 수동 설정이 이긴다
        assert!(!supported(env(&[("TERM", "xterm-kitty"), ("XITA_GRAPHICS", "off")])));
        assert!(supported(env(&[("TERM", "dumb"), ("XITA_GRAPHICS", "1")])));
    }

    #[test]
    fn appearance_follows_override_then_colorfgbg_then_system() {
        let never = || -> Option<bool> { panic!("앞 신호가 있으면 시스템 외관을 묻지 않는다") };
        assert!(appearance(env(&[("XITA_APPEARANCE", "dark"), ("COLORFGBG", "0;15")]), never));
        assert!(!appearance(env(&[("XITA_APPEARANCE", "Light")]), never));
        assert!(!appearance(env(&[("COLORFGBG", "0;15")]), never), "흰 배경");
        assert!(!appearance(env(&[("COLORFGBG", "0;default;7")]), never), "세 칸 형식, 밝은 회색 배경");
        assert!(appearance(env(&[("COLORFGBG", "15;0")]), never), "검은 배경");
        assert!(appearance(env(&[("COLORFGBG", "15;8")]), never));
        // 숫자가 아니면 다음 신호로
        assert!(!appearance(env(&[("COLORFGBG", "default;default")]), || Some(false)));
        assert!(!appearance(env(&[]), || Some(false)), "macOS 밝은 외관");
        assert!(appearance(env(&[]), || Some(true)), "macOS 어두운 외관");
        assert!(appearance(env(&[("XITA_APPEARANCE", "auto")]), || None), "모르면 어두움");
    }

    #[test]
    fn dark_mermaid_rasterizes_on_a_transparent_background() {
        let src = "flowchart LR\n  A[시작] --> B[끝]";
        let pixel = |svg: &str| {
            let (png, _, _) = rasterize(svg, 40, (8, 16)).expect("그린다");
            let pix = tiny_skia::Pixmap::decode_png(&png).expect("png");
            pix.pixel(0, 0).expect("모서리").alpha()
        };
        let dark = crate::mermaid_svg::to_svg_themed(src, true).unwrap();
        assert_eq!(pixel(&dark), 0, "다크: 모서리가 투명");
        let light = crate::mermaid_svg::to_svg_themed(src, false).unwrap();
        assert_eq!(pixel(&light), 255, "라이트: 흰 바탕");
        // 표시 없는 보통 svg 는 전처럼 흰 바탕
        assert_eq!(pixel(r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"/>"#), 255);
    }

    #[test]
    fn diacritics_are_zero_width_and_unique() {
        let mut seen = HashSet::new();
        for d in DIACRITICS {
            assert_eq!(d.width(), Some(0), "{:X}", d as u32);
            assert!(seen.insert(d), "중복 {:X}", d as u32);
        }
        assert_eq!(PLACEHOLDER.width(), Some(1));
    }

    #[test]
    fn placeholder_rows_encode_id_row_and_column() {
        let img = Image { id: 0x12_34_56, cols: 3, rows: 2 };
        let rs = rows(img, Style::default());
        assert_eq!(rs.len(), 2);
        for (r, row) in rs.iter().enumerate() {
            let s: String = row.iter().map(|(c, _)| *c).collect();
            assert_eq!(s.width(), 3, "결합 문자는 칸을 차지하지 않는다");
            assert!(row.iter().all(|(_, st)| st.fg == Some(Color::Rgb(0x12, 0x34, 0x56))));
            let cells: Vec<&[(char, Style)]> = row.chunks(3).collect();
            for (col, cell) in cells.iter().enumerate() {
                assert_eq!(cell[0].0, PLACEHOLDER);
                assert_eq!(cell[1].0, DIACRITICS[r]);
                assert_eq!(cell[2].0, DIACRITICS[col]);
            }
        }
    }

    #[test]
    fn transmit_splits_base64_into_4096_byte_chunks() {
        // 10000 바이트 → base64 13336 바이트 → 4096·4096·4096·1048
        let png = vec![7u8; 10_000];
        let out = String::from_utf8(transmit(42, 10, 5, &png)).unwrap();
        let parts: Vec<&str> = out.split("\x1b\\").filter(|p| !p.is_empty()).collect();
        assert_eq!(parts.len(), 4);
        assert!(parts[0].starts_with("\x1b_Ga=T,U=1,q=2,f=100,t=d,i=42,c=10,r=5,m=1;"));
        assert!(parts[1].starts_with("\x1b_Gm=1;") && parts[2].starts_with("\x1b_Gm=1;"));
        assert!(parts[3].starts_with("\x1b_Gm=0;"));
        let payload: Vec<&str> = parts.iter().map(|p| p.split_once(';').unwrap().1).collect();
        assert!(payload[..3].iter().all(|p| p.len() == 4096));
        assert_eq!(payload.concat(), base64::engine::general_purpose::STANDARD.encode(&png));
        // 작은 그림은 한 조각, m=0
        let one = String::from_utf8(transmit(1, 1, 1, &[1, 2, 3])).unwrap();
        assert!(one.starts_with("\x1b_Ga=T,U=1,q=2,f=100,t=d,i=1,c=1,r=1,m=0;") && one.ends_with("\x1b\\"));
    }

    #[test]
    fn rasterizes_within_width_and_row_cap_and_caches() {
        let wide = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"><rect width="200" height="100" fill="red"/><text x="10" y="50">hi</text></svg>"#;
        let img = picture(wide, 40, (8, 16)).expect("그린다");
        assert_eq!((img.cols, img.rows), (40, 10), "폭에 맞추고 높이는 비율대로");
        // 같은 원문·폭은 캐시 — 같은 id, 다시 보내지 않는다
        assert_eq!(picture(wide, 40, (8, 16)), Some(img));
        let tall = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="1000"><rect width="10" height="1000"/></svg>"#;
        let t = picture(tall, 60, (8, 16)).expect("그린다");
        assert_eq!(t.rows, MAX_ROWS);
        assert!(t.cols <= 60);
        // 깨진 svg 는 None (원문 유지)
        assert_eq!(picture("<svg", 40, (8, 16)), None);
        assert_eq!(picture("not svg at all", 40, (8, 16)), None);
    }

    /// ratatui 버퍼에서 자리표시 한 칸 = 자리표시 + 행·열 결합 문자 한 grapheme, 전경색 = id
    #[test]
    fn placeholder_cells_survive_the_ratatui_buffer() {
        let img = Image { id: 0x01_02_03, cols: 3, rows: 2 };
        let lines: Vec<ratatui::text::Line> = rows(img, Style::default())
            .into_iter()
            .map(|r| crate::render::to_line(ratatui::text::Span::raw("  "), r))
            .collect();
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(8, 3)).unwrap();
        t.draw(|f| f.render_widget(ratatui::widgets::Paragraph::new(lines), f.area())).unwrap();
        let buf = t.backend().buffer();
        for row in 0..2u16 {
            for col in 0..3u16 {
                let cell = &buf[(2 + col, row)];
                let want: String =
                    [PLACEHOLDER, DIACRITICS[row as usize], DIACRITICS[col as usize]].into_iter().collect();
                assert_eq!(cell.symbol(), want, "({row},{col})");
                assert_eq!(cell.fg, Color::Rgb(1, 2, 3));
            }
            assert_eq!(buf[(5, row)].symbol(), " ", "그림 오른쪽은 비어 있다");
        }
    }

    #[test]
    fn strips_placeholders_but_keeps_ordinary_marks() {
        let img = Image { id: 7, cols: 4, rows: 1 };
        let row: String = rows(img, Style::default())[0].iter().map(|(c, _)| *c).collect();
        assert_eq!(strip_placeholders(&format!("  {row}  ")).as_deref(), Some("    "));
        assert_eq!(strip_placeholders(&format!("a{row}b")).as_deref(), Some("ab"));
        // 자리표시가 없으면 None, 자리표시 뒤가 아닌 결합 문자(U+0305)는 남긴다
        assert_eq!(strip_placeholders("x\u{0305} y"), None);
        assert_eq!(strip_placeholders(&format!("{row} x\u{0305}")).as_deref(), Some(" x\u{0305}"));
    }

    #[test]
    fn loads_local_png_and_svg_files() {
        let dir = std::env::temp_dir().join(format!("xita-gfx-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // 최소 유효 PNG 헤더(IHDR 160x80) 생성
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&160u32.to_be_bytes());
        png.extend_from_slice(&80u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        let png_path = dir.join("sample.png");
        std::fs::write(&png_path, &png).unwrap();
        let img = image_file_at(png_path.to_str().unwrap(), 40, (8, 16)).expect("png");
        assert_eq!((img.cols, img.rows), (40, 10));
        let file_url = format!("file://{}", png_path.display());
        assert_eq!(image_file_at(&file_url, 40, (8, 16)), Some(img));
        // 원격 URL·없는 파일은 None
        assert_eq!(image_file_at("https://example.com/a.png", 40, (8, 16)), None);
        assert_eq!(image_file_at(dir.join("missing.png").to_str().unwrap(), 40, (8, 16)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_png_shrinks_to_the_shown_size() {
        // 왼쪽 절반 빨강, 오른쪽 절반 투명한 1001×400
        let mut pix = tiny_skia::Pixmap::new(1001, 400).unwrap();
        for (i, px) in pix.data_mut().chunks_exact_mut(4).enumerate() {
            if i % 1001 < 500 {
                px.copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        let png = pix.encode_png().unwrap();
        // 보이는 폭 250 → 4로 나눈다 (나머지 화소도 버리지 않는다)
        let small = tiny_skia::Pixmap::decode_png(&shrink_png(&png, (1001, 400), 250.0).unwrap()).unwrap();
        assert_eq!((small.width(), small.height()), (251, 100));
        let px = |x: u32| {
            let c = small.pixel(x, 50).unwrap();
            (c.red(), c.green(), c.blue(), c.alpha())
        };
        assert_eq!(px(0), (255, 0, 0, 255));
        assert_eq!(px(250), (0, 0, 0, 0));
        // 2배가 안 되면, 또는 해독할 수 없으면 원본을 쓴다
        assert!(shrink_png(&png, (1001, 400), 501.0).is_none());
        assert!(shrink_png(&png[..40], (1001, 400), 100.0).is_none());
    }

    #[test]
    fn off_by_default_so_svg_is_not_drawn() {
        // 시험은 start() 를 부르지 않는다 — 감지 전에는 그림이 없다
        assert!(!ON.load(Ordering::Relaxed));
        assert_eq!(svg(r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#, 20), None);
    }
}
