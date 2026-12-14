//! 사용자 입력에 붙이는 것: 그림(파일·클립보드)과 `@경로` 언급.
//!
//! - `@src/main.rs` → 파일 내용을 메시지 끝에 `<file>` 로 붙인다 (100KB 까지, 넘으면 read_file 로 읽으라고 적는다).
//! - `@docs/` → 폴더 목록. `@shot.png` → 그림으로 붙인다.
//! - 그림은 긴 변이 2000px 를 넘거나 3.5MB 를 넘으면 줄여 JPEG 로 보낸다 (provider 한도 안으로).
//!   macOS 는 `sips`, 리눅스는 ImageMagick(`magick`, 없으면 `convert`).
//!
//! ## Model Experience
//! - What the model sees: 사용자 메시지 + 붙인 파일 내용 + 그림 블록.
//! - Token effect: 붙인 만큼. 그림 하나는 대략 1,500 토큰.
//! - KV Cache effect: 사용자 메시지에만 들어가 앞부분 캐시에는 영향 없다.

use std::path::{Path, PathBuf};

use base64::Engine;
use xita_llm::Image;

/// 그림 한 장 최대 크기 (넘으면 줄인다)
const IMAGE_BYTES: usize = 3_500_000;
const IMAGE_EDGE: u32 = 2000;
/// `@파일` 로 붙이는 최대 크기
const FILE_BYTES: usize = 100 * 1024;
const LIST_ENTRIES: usize = 200;

/// 앞부분 바이트로 그림 형식을 알아낸다
pub fn media_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

fn is_image_path(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "tiff" | "bmp")
    )
}

/* 그림 줄이기 도구 (변경, 2026-11-15)
 * 변경 전 정책: 크거나 모르는 형식의 그림은 macOS `sips` 로만 줄였다. 다른 OS 에서는 늘 실패했다.
 * 변경 후 정책: macOS 는 그대로 `sips`. 그 밖(리눅스)은 ImageMagick 7 `magick`, 없으면 6 `convert` 로 긴 변 2000px·JPEG 품질 80
 *   (첫 장만). 하나도 없으면 None — 부르는 쪽이 무엇이 필요한지 알린다.
 * 변경 이유: 리눅스에서도 클립보드 그림(대개 2000px 를 넘는 스크린샷)을 붙이게 (소유자 2026-11-15).
 * 영향 범위: 줄여야 하는 그림(3.5MB·2000px 초과, 모르는 형식). 작은 PNG·JPEG·GIF·WebP 는 전처럼 그대로 보낸다. */
fn shrink_commands(src: &Path, dst: &Path) -> Vec<(&'static str, Vec<std::ffi::OsString>)> {
    let edge = IMAGE_EDGE.to_string();
    if cfg!(target_os = "macos") {
        let args = ["-Z", edge.as_str(), "-s", "format", "jpeg", "-s", "formatOptions", "80"];
        let mut v: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        v.extend([src.into(), "--out".into(), dst.into()]);
        return vec![("sips", v)];
    }
    let mut first = src.as_os_str().to_os_string();
    first.push("[0]");
    let mut out = std::ffi::OsString::from("jpeg:");
    out.push(dst);
    let args: Vec<std::ffi::OsString> =
        vec![first, "-resize".into(), format!("{edge}x{edge}>").into(), "-quality".into(), "80".into(), out];
    vec![("magick", args.clone()), ("convert", args)]
}

/// 긴 변을 줄이고 JPEG 로 ([`shrink_commands`]). 실패하면 None.
fn shrink(bytes: &[u8]) -> Option<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!("xita-img-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    let (src, dst) = (dir.join(format!("{n}.in")), dir.join(format!("{n}.jpg")));
    std::fs::write(&src, bytes).ok()?;
    let ok = shrink_commands(&src, &dst).into_iter().any(|(cmd, args)| {
        std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success())
    });
    let out = if ok { std::fs::read(&dst).ok() } else { None };
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
    out
}

/// 긴 변 (sips 로 읽는다. 모르면 None)
fn longest_edge(bytes: &[u8]) -> Option<u32> {
    // PNG 는 머리에서 바로 읽는다
    if let [
        0x89,
        b'P',
        b'N',
        b'G',
        _,
        _,
        _,
        _,
        _,
        _,
        _,
        _,
        b'I',
        b'H',
        b'D',
        b'R',
        w0,
        w1,
        w2,
        w3,
        h0,
        h1,
        h2,
        h3,
        ..,
    ] = bytes
    {
        let w = u32::from_be_bytes([*w0, *w1, *w2, *w3]);
        let h = u32::from_be_bytes([*h0, *h1, *h2, *h3]);
        return Some(w.max(h));
    }
    None
}

/*
 * 변경 전 정책: 사용자 메시지는 글뿐이었다.
 * 변경 후 정책: 그림(PNG·JPEG·GIF·WebP, 그 밖의 형식은 sips 로 JPEG 변환)을 붙인다. 3.5MB 를 넘거나 긴 변이 2000px 를
 *   넘는 PNG 는 sips 로 줄인다. 형식을 모르거나 줄이지 못하면 오류.
 * 변경 이유: 화면·오류 캡처를 보여 주며 묻게 (사용자 요청 — 클립보드 그림 포함).
 * 영향 범위: 그림을 붙인 사용자 메시지 (세션 로그에 base64 로 남는다).
 */
pub fn image_from_bytes(bytes: Vec<u8>) -> Result<Image, String> {
    let known = media_type(&bytes);
    let too_big = bytes.len() > IMAGE_BYTES || longest_edge(&bytes).is_some_and(|e| e > IMAGE_EDGE);
    let (bytes, mt) = match known {
        Some(mt) if !too_big => (bytes, mt),
        _ => {
            let small = shrink(&bytes).ok_or(if cfg!(target_os = "macos") {
                "unsupported or unreadable image (sips could not convert it)"
            } else {
                "the image is too large or in an unknown format, and shrinking it needs ImageMagick (magick or convert)"
            })?;
            (small, "image/jpeg")
        }
    };
    if bytes.len() > IMAGE_BYTES * 2 {
        return Err(format!("image is still too large after shrinking ({} bytes)", bytes.len()));
    }
    Ok(Image { media_type: mt.into(), data: base64::engine::general_purpose::STANDARD.encode(&bytes) })
}

/// 화면이 보낸 그림을 한도 안으로 (작고 아는 형식이면 그대로)
pub fn normalize(img: Image) -> Result<Image, String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(&img.data).map_err(|e| format!("image: {e}"))?;
    if media_type(&bytes).is_some()
        && bytes.len() <= IMAGE_BYTES
        && longest_edge(&bytes).is_none_or(|e| e <= IMAGE_EDGE)
    {
        return Ok(img);
    }
    image_from_bytes(bytes)
}

pub fn image_from_file(path: &Path) -> Result<Image, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    image_from_bytes(bytes)
}

fn expand_home(s: &str) -> String {
    match s.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
        None => s.to_string(),
    }
}

/// 붙여 넣은 글이 파일 경로 하나면 그 경로 (Finder 에서 끌어 놓기: 따옴표·`\ ` 이스케이프)
fn dropped_path(pasted: &str) -> Option<PathBuf> {
    let t = pasted.trim();
    if t.contains('\n') {
        return None;
    }
    let t = t.trim_matches(|c| c == '\'' || c == '"').replace("\\ ", " ");
    let p = PathBuf::from(expand_home(&t));
    (p.is_absolute() && p.is_file()).then_some(p)
}

/// 붙여 넣은 글이 그림 파일 경로 하나면 그 경로
pub fn dropped_image_path(pasted: &str) -> Option<PathBuf> {
    dropped_path(pasted).filter(|p| is_image_path(p))
}

/*
 * 변경 전 정책: Finder 끌어 놓기는 그림 파일만 알아봤고, 그 밖의 파일은 경로가 글자로 입력창에 쏟아졌다.
 * 변경 후 정책: 그림이 아닌 파일 경로도 찾아 내 `[File]` 첨부로 쓴다.
 * 변경 이유: 어떤 파일이든 끌어 놓기로 한 번에 붙이게 (CLI 입력 첨부 UX 작업).
 * 영향 범위: TUI 붙여넣기에서 그림이 아닌 파일 경로 하나를 붙인 경우만.
 */
/// 붙여 넣은 글이 그림이 아닌 파일 경로 하나면 그 경로
pub fn dropped_file_path(pasted: &str) -> Option<PathBuf> {
    dropped_path(pasted).filter(|p| !is_image_path(p))
}

/// 파일 하나를 `<file>` 블록으로. binary 표시·100KB 한도 정책은 `@경로` 첨부와 같다.
pub fn file_block(path: &Path, label: &str) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let body = if bytes[..bytes.len().min(8192)].contains(&0) {
        format!("(binary file, {} bytes)", bytes.len())
    } else if bytes.len() > FILE_BYTES {
        format!("(file is {} bytes; too large to attach. Read the parts you need with read_file)", bytes.len())
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    format!("<file path=\"{label}\">\n{body}\n</file>")
}

/// 입력 속 `@경로` 를 찾아 붙인다. (글 끝에 붙일 내용, 그림, 붙인 경로들)
/*
 * 변경 전 정책: 파일을 보여 주려면 모델이 read_file 로 읽게 말로 시켜야 했다.
 * 변경 후 정책: 입력의 `@경로`(작업 폴더 기준, `~/`·절대 경로 허용)가 있는 파일이면 내용을 메시지 끝에 붙이고,
 *   폴더면 목록을, 그림이면 그림으로 붙인다. 없는 경로·이메일 같은 글은 그대로 둔다.
 * 변경 이유: `@파일` 문법으로 한 번에 맥락을 주게 (사용자 요청).
 * 영향 범위: 모든 화면의 사용자 입력 (Runner::turn 에서 처리). 붙인 내용은 세션 로그에 남는다.
 */
pub fn expand_mentions(input: &str, cwd: &Path) -> (String, Vec<Image>, Vec<String>) {
    let mut extra = Vec::new();
    let mut images = Vec::new();
    let mut used = Vec::new();
    for word in input.split_whitespace() {
        let Some(raw) = word.strip_prefix('@') else { continue };
        let raw = raw.trim_end_matches([',', '.', ')', ';', ':', '?', '!']);
        if raw.is_empty() || used.iter().any(|u| u == raw) {
            continue;
        }
        let expanded = expand_home(raw);
        let path = if Path::new(&expanded).is_absolute() { PathBuf::from(&expanded) } else { cwd.join(&expanded) };
        if path.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .map(|it| {
                    it.filter_map(|e| e.ok())
                        .map(|e| {
                            let n = e.file_name().to_string_lossy().into_owned();
                            if e.path().is_dir() { format!("{n}/") } else { n }
                        })
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            let more = names.len().saturating_sub(LIST_ENTRIES);
            names.truncate(LIST_ENTRIES);
            let tail = if more > 0 { format!("\n… {more} more") } else { String::new() };
            extra.push(format!("<directory path=\"{raw}\">\n{}{tail}\n</directory>", names.join("\n")));
            used.push(raw.to_string());
        } else if path.is_file() && is_image_path(&path) {
            match image_from_file(&path) {
                Ok(img) => images.push(img),
                Err(e) => extra.push(format!("<file path=\"{raw}\">(could not attach image: {e})</file>")),
            }
            used.push(raw.to_string());
        } else if path.is_file() {
            extra.push(file_block(&path, raw));
            used.push(raw.to_string());
        }
    }
    let text = if extra.is_empty() { input.to_string() } else { format!("{input}\n\n{}", extra.join("\n\n")) };
    (text, images, used)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        v.extend(w.to_be_bytes());
        v.extend(h.to_be_bytes());
        v.extend([8, 2, 0, 0, 0]);
        v
    }

    #[test]
    fn detects_formats_and_keeps_small_png() {
        assert_eq!(media_type(&png(10, 10)), Some("image/png"));
        assert_eq!(media_type(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(media_type(b"hello"), None);
        assert_eq!(longest_edge(&png(3000, 20)), Some(3000));
        let img = image_from_bytes(png(10, 10)).unwrap();
        assert_eq!(img.media_type, "image/png");
        assert!(image_from_bytes(b"not an image".to_vec()).is_err());
    }

    #[test]
    fn mentions_attach_files_dirs_and_images() {
        let d = std::env::temp_dir().join(format!("xita-attach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("src/a.rs"), "fn a() {}").unwrap();
        std::fs::write(d.join("shot.png"), png(4, 4)).unwrap();
        let (text, images, used) = expand_mentions("look at @src/a.rs and @src/, @shot.png. mail me@x.com", &d);
        assert!(text.contains("<file path=\"src/a.rs\">\nfn a() {}\n</file>"), "{text}");
        assert!(text.contains("<directory path=\"src/\">\na.rs\n</directory>"), "{text}");
        assert_eq!(images.len(), 1);
        assert_eq!(used, ["src/a.rs", "src/", "shot.png"]);
        assert!(text.starts_with("look at @src/a.rs"), "원문은 그대로");
        let (plain, none, _) = expand_mentions("no mentions @nothing-here", &d);
        assert_eq!((plain.as_str(), none.len()), ("no mentions @nothing-here", 0));
        assert_eq!(dropped_image_path(&format!("'{}'", d.join("shot.png").display())), Some(d.join("shot.png")));
        assert_eq!(dropped_image_path(&format!("'{}'", d.join("src/a.rs").display())), None);
        assert_eq!(dropped_file_path(&format!("'{}'", d.join("src/a.rs").display())), Some(d.join("src/a.rs")));
        assert_eq!(dropped_file_path("hello"), None);
        assert!(file_block(&d.join("src/a.rs"), "src/a.rs").contains("fn a() {}"), "파일 내용이 블록으로");
    }
}

/*
 * 변경 전 정책: (그림 첨부가 없었다)
 * 변경 후 정책: 그림을 실은 요청이 BadRequest 로 거절되면 그림을 빼고 "[그림 생략: 이 모델은 그림을 받지 않는다]" 를
 *   적어 한 번 더 보낸다. 그 모델은 기억해 두고 이후 요청에서는 처음부터 그림을 뺀다 (이 Runner 동안).
 * 변경 이유: 글만 받는 모델(z.ai glm-5.3 실측: 1210 content.type invalid)에서 턴 전체가 실패하지 않고,
 *   모델이 그림을 못 본다고 사용자에게 말하게.
 * 영향 범위: 그림이 든 요청만. 세션 로그의 그림은 그대로 남아 그림을 받는 모델로 바꾸면 다시 보인다.
 */
pub struct ImageFallback {
    pub inner: std::sync::Arc<dyn xita_llm::Provider>,
    text_only: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl ImageFallback {
    pub fn new(inner: std::sync::Arc<dyn xita_llm::Provider>) -> Self {
        Self { inner, text_only: Default::default() }
    }
}

fn without_images(req: &xita_llm::Request) -> xita_llm::Request {
    let mut r = req.clone();
    for m in &mut r.messages {
        if !m.images.is_empty() {
            m.content.push_str(&format!("\n[{} image(s) omitted: this model does not accept images]", m.images.len()));
            m.images.clear();
        }
    }
    r
}

impl xita_llm::Provider for ImageFallback {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn api(&self) -> &'static str {
        self.inner.api()
    }
    fn source(&self) -> String {
        self.inner.source()
    }
    fn complete<'a>(
        &'a self,
        req: &'a xita_llm::Request,
        sink: xita_llm::StreamSink<'a>,
    ) -> xita_llm::BoxFuture<'a, Result<xita_llm::Completion, xita_llm::LlmFailure>> {
        Box::pin(async move {
            let has_images = req.messages.iter().any(|m| !m.images.is_empty());
            if !has_images {
                return self.inner.complete(req, sink).await;
            }
            if self.text_only.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(&req.model) {
                return self.inner.complete(&without_images(req), sink).await;
            }
            match self.inner.complete(req, sink).await {
                Err(f) if f.code == xita_llm::FailureCode::BadRequest => {
                    self.text_only.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(req.model.clone());
                    self.inner.complete(&without_images(req), sink).await
                }
                other => other,
            }
        })
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xita_llm::{Completion, FailureCode, LlmFailure, Message, Provider, Request};

    /// 그림이 있으면 BadRequest
    struct TextOnly(AtomicUsize);

    impl Provider for TextOnly {
        fn id(&self) -> &str {
            "t"
        }
        fn api(&self) -> &'static str {
            "test"
        }
        fn complete<'a>(
            &'a self,
            req: &'a Request,
            _sink: xita_llm::StreamSink<'a>,
        ) -> xita_llm::BoxFuture<'a, Result<Completion, LlmFailure>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let images = req.messages.iter().any(|m| !m.images.is_empty());
            let last = req.messages.last().map(|m| m.content.clone()).unwrap_or_default();
            Box::pin(async move {
                if images {
                    Err(LlmFailure::new(FailureCode::BadRequest, "content.type invalid"))
                } else {
                    Ok(Completion { text: last, ..Default::default() })
                }
            })
        }
    }

    #[tokio::test]
    async fn retries_without_images_and_remembers() {
        let inner = Arc::new(TextOnly(AtomicUsize::new(0)));
        let p = ImageFallback::new(inner.clone());
        let img = Image { media_type: "image/png".into(), data: "AA==".into() };
        let req = Request::new("m", vec![Message::user("look").with_images(vec![img])]);
        let c = p.complete(&req, &|_| {}).await.unwrap();
        assert!(c.text.contains("1 image(s) omitted"), "{}", c.text);
        assert_eq!(inner.0.load(Ordering::SeqCst), 2);
        p.complete(&req, &|_| {}).await.unwrap();
        assert_eq!(inner.0.load(Ordering::SeqCst), 3, "두 번째부터는 바로 뺀다");
    }
}

#[cfg(test)]
mod shrink_tests {
    use super::*;

    #[test]
    fn shrinks_with_sips_on_macos_and_imagemagick_elsewhere() {
        let cmds = shrink_commands(Path::new("/t/a.in"), Path::new("/t/a.jpg"));
        let names: Vec<&str> = cmds.iter().map(|(c, _)| *c).collect();
        let args = |i: usize| cmds[i].1.iter().map(|s| s.to_string_lossy().into_owned()).collect::<Vec<_>>();
        if cfg!(target_os = "macos") {
            assert_eq!(names, ["sips"]);
            assert_eq!(args(0)[..2], ["-Z", "2000"]);
        } else {
            assert_eq!(names, ["magick", "convert"], "ImageMagick 7, 없으면 6");
            assert_eq!(args(0), ["/t/a.in[0]", "-resize", "2000x2000>", "-quality", "80", "jpeg:/t/a.jpg"]);
            assert_eq!(args(0), args(1));
        }
    }

    /// 실제 줄이기 (리눅스 컨테이너에서 ImageMagick 을 깔고 `--ignored` 로 돌린다)
    #[test]
    #[ignore = "needs ImageMagick (run in the Linux test container)"]
    fn shrinks_a_large_png_with_imagemagick() {
        let out = std::process::Command::new("magick")
            .args(["-size", "3000x1200", "xc:steelblue", "png:-"])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("magick");
        assert!(out.status.success() && longest_edge(&out.stdout) == Some(3000));
        let img = image_from_bytes(out.stdout).unwrap();
        assert_eq!(img.media_type, "image/jpeg", "2000px 를 넘어 JPEG 로 줄였다");
        let bytes = base64::engine::general_purpose::STANDARD.decode(img.data).unwrap();
        assert_eq!(media_type(&bytes), Some("image/jpeg"));
    }
}
