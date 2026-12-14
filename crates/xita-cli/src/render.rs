//! 대화 영역 글 그리기: 가벼운 마크다운(제목·목록·인용·**굵게**·`코드`·코드 블록·표·mermaid 그림)과 단어 단위 줄바꿈 (한글 2칸).

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::theme::th;

/// 글자 하나와 그 스타일
pub type Cells = Vec<(char, Style)>;

/// 코드 블록·인라인 코드 색 (테마를 따른다)
fn code() -> Color {
    th().yellow
}

fn inline_code() -> Color {
    th().cyan
}

/// 마크다운 한 덩어리를 논리 줄로 (줄바꿈 전). 두 번째 값은 줄이 넘칠 때 이어지는 줄의 들여쓰기.
/// `width` 는 이 줄들이 놓일 칸 수 — 표만 이 폭에 맞춰 미리 배치한다 (표는 단어 줄바꿈을 타면 깨진다).
/// `live` 는 이 답이 아직 스트리밍 중인지 — 자라는 중인 표는 레이아웃을 확정하지 않는다.
pub fn markdown(text: &str, base: Style, width: usize, live: bool) -> Vec<(Cells, usize)> {
    markdown_with(text, base, width, live, &crate::graphics::svg)
}

/// [`markdown`] 본체. `picture` 는 닫힌 ```svg 본문과 칸 수를 받아 그림을 돌려준다 (시험은 터미널 감지 없이 주입한다).
fn markdown_with(
    text: &str,
    base: Style,
    width: usize,
    live: bool,
    picture: &dyn Fn(&str, usize) -> Option<crate::graphics::Image>,
) -> Vec<(Cells, usize)> {
    let mut out = Vec::new();
    let mut in_code = false;
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") {
            /* mermaid (새, 2026-11-18 / 그림, 2026-12-01 / kitty SVG 렌더, 2026-12-08)
             * 변경 전 정책: 닫힌 ```mermaid 블록은 박스 드로잉 그림이나 텍스트 골격(`A → B`)으로만 바꿨다.
             * 변경 후 정책: 터미널이 kitty graphics(유니코드 자리표시)를 지원하고 블록이 닫혔으면 먼저 순수 Rust
             *   변환기(`mermaid_svg::to_svg`)로 SVG 를 만들어 PNG 자리표시 줄로 그린다(여러 부모·순환·subgraph·
             *   stateDiagram·loop/alt 프레임까지 그림). 미지원 터미널이거나 변환·그리기가 실패하면 기존처럼
             *   박스 드로잉 그림 → 텍스트 골격 → 원문 코드 블록 순서로 내려간다.
             * 변경 이유: kitty 지원 터미널(Kitty·Ghostty·BeamLink·Muxy)에서 mermaid 도 웹·데스크탑처럼 그래픽으로
             *   자동 렌더링되게 (소유자 요청 2026-12-08).
             * 영향 범위: TUI 대화 영역의 mermaid 블록만. 세션 기록·복사·파이프 출력은 원문 그대로다. */
            let lang = trimmed.trim_start_matches('`').split_whitespace().next().unwrap_or("").to_ascii_lowercase();
            if !in_code && lang == "mermaid" {
                let mut j = i + 1;
                while j < lines.len() && !lines[j].trim_start().starts_with("```") {
                    j += 1;
                }
                // 아직 닫히지 않았으면(오는 중) 지금처럼 원문 — 닫힌 뒤 한 번만 바꾼다
                if j < lines.len() {
                    if let Some(svg) = crate::mermaid_svg::to_svg(&lines[i + 1..j].join("\n"))
                        && let Some(img) = picture(&svg, width)
                    {
                        out.push((cells(raw, base.fg(th().muted)), 0));
                        out.extend(crate::graphics::rows(img, base).into_iter().map(|r| (r, 0)));
                        out.push((cells(lines[j], base.fg(th().muted)), 0));
                        i = j + 1;
                        continue;
                    }
                    if let Some(rows) = mermaid_picture(&lines[i + 1..j], width, base)
                        .or_else(|| mermaid_outline(&lines[i + 1..j], base))
                    {
                        out.push((cells(raw, base.fg(th().muted)), 0));
                        out.extend(rows);
                        out.push((cells(lines[j], base.fg(th().muted)), 0));
                        i = j + 1;
                        continue;
                    }
                }
            }
            /* svg 그림 (새, 2026-12-08)
             * 변경 전 정책: ```svg 블록은 다른 코드 블록처럼 원문 그대로 나왔다.
             * 변경 후 정책: 터미널이 kitty graphics(유니코드 자리표시)를 지원하고 블록이 닫혔으면, svg 를 이 폭에 맞춘
             *   PNG 로 그려 자리표시 줄(칸마다 U+10EEEE + 행·열 결합 문자)로 바꾼다. 높이는 비율대로, 최대 30행.
             *   스트리밍 중(닫는 펜스 전)·미지원 터미널·해석/그리기 실패는 지금처럼 원문 코드 블록이다.
             * 변경 이유: 웹·데스크탑처럼 CLI 에서도 svg 를 그림으로 보게 (소유자 요청 2026-12-08).
             * 영향 범위: TUI 대화 영역의 svg 블록만. 세션 기록·파이프 출력(`xita run`)은 원문 그대로이고,
             *   드래그 복사는 그림 줄(자리표시)을 빼고 복사한다. */
            if !in_code && lang == "svg" {
                let mut j = i + 1;
                while j < lines.len() && !lines[j].trim_start().starts_with("```") {
                    j += 1;
                }
                if j < lines.len()
                    && let Some(img) = picture(&lines[i + 1..j].join("\n"), width)
                {
                    out.push((cells(raw, base.fg(th().muted)), 0));
                    out.extend(crate::graphics::rows(img, base).into_iter().map(|r| (r, 0)));
                    out.push((cells(lines[j], base.fg(th().muted)), 0));
                    i = j + 1;
                    continue;
                }
            }
            in_code = !in_code;
            out.push((cells(raw, base.fg(th().muted)), 0));
            i += 1;
            continue;
        }
        if in_code {
            out.push((cells(raw, base.fg(code())), 0));
            i += 1;
            continue;
        }
        /* 표 (새, 2026-11-18)
         * 변경 전 정책: 표 줄이 일반 문단으로 떨어져 `| a | b |` 원문이 그대로 화면에 나왔다.
         * 변경 후 정책: 헤더 줄에 `|` 가 있고 다음 줄이 구분선이면 표로 읽는다 (웹 app.js mdBlocks·데스크탑
         *   MarkdownView 와 같은 규칙). 폭이 맞으면 격자 표, 좁으면 열을 줄여 셀 안에서 접고,
         *   열마다 최소 칸도 못 주면 행마다 `라벨: 값` 세로 배치로 바꾼다 — 어느 폭에서도 잘리거나 깨지지 않는다.
         * 변경 이유: CLI에서 표를 읽을 수 없고, 모바일 원격 터미널에서는 더 좁다 (소유자 지적 2026-11-18).
         * 영향 범위: TUI 대화 영역의 마크다운 출력만. 세션 기록·파이프 출력(`xita run`)은 원문 그대로 둔다. */
        if raw.contains('|') && i + 1 < lines.len() && table_sep(lines[i + 1]) {
            let head = split_row(raw);
            let align: Vec<Align> = split_row(lines[i + 1]).iter().map(|c| align_of(c)).collect();
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut j = i + 2;
            while j < lines.len() && lines[j].contains('|') && !lines[j].trim().is_empty() {
                rows.push(split_row(lines[j]));
                j += 1;
            }
            /* 스트리밍 중 표의 깜빡임 (변경, 2026-11-18)
             * 변경 전 정책: 스트리밍 중에도 매번 격자로 그렸다. 행이 늘 때마다 열 폭이 바뀌어 표 전체가 다시
             *   배치되고, 긴 경로가 도착하면 격자↔세로 배치가 뒤집혀 화면이 계속 출렁였다.
             * 변경 후 정책: 답이 아직 오는 중이고 이 표가 텍스트의 마지막 블록이면(=자라는 중) 세로 배치로 고정한다.
             *   세로 배치는 열 폭이 없어 행이 늘어도 앞 줄이 그대로다. 뒤에 다른 내용이 오거나 답이 끝나면
             *   그때 한 번만 폭에 맞는 격자로 확정한다 (웹의 stable-block 과 같은 발상).
             * 변경 이유: 표가 스트리밍 내내 다시 그려져 읽기 어렵다 (소유자 지적 2026-11-18).
             * 영향 범위: 스트리밍 중 마지막 표만. 이미 닫힌 표와 끝난 답은 지금과 같다. */
            let growing = live && lines[j..].iter().all(|l| l.trim().is_empty());
            out.extend(table(&head, &align, &rows, width, base, growing));
            i = j;
            continue;
        }
        let indent = raw.len() - trimmed.len();
        let lead = &raw[..indent];
        if let Some(rest) = heading(trimmed) {
            out.push((inline(rest, base.add_modifier(Modifier::BOLD)), 0));
        } else if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
            let mut c = cells(lead, base);
            c.extend(cells("• ", base.fg(th().muted)));
            c.extend(inline(rest, base));
            out.push((c, indent + 2));
        } else if let Some(n) = ordered(trimmed) {
            let mut c = cells(lead, base);
            c.extend(cells(&trimmed[..n], base.fg(th().muted)));
            c.extend(inline(&trimmed[n..], base));
            out.push((c, indent + n));
        } else if let Some(rest) = trimmed.strip_prefix("> ") {
            let mut c = cells("│ ", base.fg(th().muted));
            c.extend(inline(rest, base.add_modifier(Modifier::ITALIC)));
            out.push((c, 2));
        } else if let Some((_, src)) = image_line(trimmed)
            && let Some(img) = crate::graphics::image_file(src, width)
        {
            out.extend(crate::graphics::rows(img, base).into_iter().map(|r| (r, 0)));
        } else {
            out.push((inline(raw, base), indent));
        }
        i += 1;
    }
    out
}

/// 단독 줄 마크다운 이미지(`![alt](src)`) 파싱
fn image_line(trimmed: &str) -> Option<(&str, &str)> {
    let rest = trimmed.strip_prefix("![")?.strip_suffix(')')?;
    let (alt, src) = rest.split_once("](")?;
    if src.is_empty() || src.contains(')') {
        return None;
    }
    Some((alt, src))
}

/// 주석(`%%`)과 빈 줄을 뺀 본문 줄 — 그림과 골격이 같은 본문 규칙을 쓴다
fn mermaid_body<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    lines.iter().map(|l| l.split("%%").next().unwrap_or("").trim()).filter(|l| !l.is_empty()).collect()
}

/// mermaid 블록을 텍스트 골격으로. 아는 문법(flowchart·sequenceDiagram)만 바꾸고, 모르면 None(원문 유지).
fn mermaid_outline(lines: &[&str], base: Style) -> Option<Vec<(Cells, usize)>> {
    let body = mermaid_body(lines);
    let head = body.first().copied().unwrap_or("");
    let kind = head.split_whitespace().next().unwrap_or("");
    let (flow, seq) = (matches!(kind, "flowchart" | "graph"), kind == "sequenceDiagram");
    if !flow && !seq {
        return None;
    }
    let dim = base.fg(th().muted);
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut out: Vec<(Cells, usize)> = Vec::new();
    for line in body.iter().skip(1) {
        // 구조 줄은 접는다: 묶음 이름만 남기고 end·direction 은 감춘다 (흐름에 정보가 없다)
        if flow {
            if let Some(rest) = line.strip_prefix("subgraph ") {
                let name = rest.trim().trim_matches('"');
                out.push((cells(&format!("▸ {name}"), dim.add_modifier(Modifier::BOLD)), 0));
                continue;
            }
            if *line == "end" || line.starts_with("direction ") {
                continue;
            }
        }
        let parsed = if flow { flow_line(line, &mut names) } else { seq_line(line, &mut names) };
        match parsed {
            Some(rows) => {
                for (from, arrow, to, note) in rows {
                    // 파서는 id로 잇고, 보여줄 때는 라벨로 바꾼다
                    let from = names.get(&from).cloned().unwrap_or(from);
                    let to = names.get(&to).cloned().unwrap_or(to);
                    let mut c = cells("  ", base);
                    if from.is_empty() {
                        // 주석처럼 출발이 없는 줄은 화살표만 붙인다
                        c.extend(cells(&format!("{arrow} "), dim));
                    } else {
                        c.extend(inline(&from, base));
                        c.extend(cells(&format!(" {arrow} "), dim));
                    }
                    c.extend(inline(&to, base));
                    if !note.is_empty() {
                        c.extend(cells(": ", dim));
                        c.extend(inline(&note, base));
                    }
                    out.push((c, 2));
                }
            }
            // 모르는 줄은 감추지 않고 그대로 둔다 (읽는 사람이 원문을 볼 수 있게)
            None => out.push((cells(&format!("  {line}"), dim), 2)),
        }
    }
    Some(out)
}

/// 노드 토큰에서 id를 꺼내고 id→라벨을 적어 둔다 (`A[시작]`·`B{조건}`·`C((원))`·그냥 `D`).
/// 그래프는 id로 잇는다 — 라벨이 같은 두 노드가 하나로 섞이지 않게. 보여줄 때만 라벨로 바꾼다.
fn node_id(token: &str, names: &mut std::collections::HashMap<String, String>) -> String {
    let t = token.trim().trim_matches('"');
    let cut = t.find(['[', '(', '{', '>']).unwrap_or(t.len());
    let id = t[..cut].trim().to_string();
    let label = t[cut..].trim().trim_matches(['[', ']', '(', ')', '{', '}', '>']).trim_matches('"').trim();
    if !label.is_empty() {
        names.insert(id.clone(), label.to_string());
    }
    id
}

/// 화살표 한 칸: (출발, 화살표 글, 도착, 붙는 말)
type Edge = (String, &'static str, String, String);

/// flowchart 한 줄. 연쇄(`A --> B --> C`)도 푼다. 모르는 줄은 None.
fn flow_line(line: &str, names: &mut std::collections::HashMap<String, String>) -> Option<Vec<Edge>> {
    const ARROWS: &[(&str, &str)] = &[("-.->", "⇢"), ("==>", "⇒"), ("-->", "→"), ("---", "—"), ("-.-", "⇢")];
    let arrow_at = |s: &str| {
        ARROWS
            .iter()
            .filter_map(|(pat, glyph)| s.find(pat).map(|at| (at, *pat, *glyph)))
            .min_by_key(|(at, pat, _)| (*at, std::cmp::Reverse(pat.len())))
    };
    let mut rest = line.trim();
    let mut out: Vec<Edge> = Vec::new();
    let mut prev: Option<String> = None;
    while let Some((at, pat, glyph)) = arrow_at(rest) {
        let mut left = rest[..at].trim();
        let mut note = String::new();
        // `A -- 조건 --> B` 꼴이면 조건을 떼 낸다
        if let Some(p) = left.rfind(" -- ") {
            note = left[p + 4..].trim().to_string();
            left = left[..p].trim();
        }
        // 연쇄의 두 번째 칸부터는 앞 칸의 도착이 출발이다
        let from = if left.is_empty() { prev.clone().unwrap_or_default() } else { node_id(left, names) };
        let mut tail = rest[at + pat.len()..].trim_start();
        // `-->|조건| B` 꼴
        if let Some(r) = tail.strip_prefix('|')
            && let Some(end) = r.find('|')
        {
            note = r[..end].trim().to_string();
            tail = r[end + 1..].trim_start();
        }
        let next = arrow_at(tail).map(|(a, _, _)| a).unwrap_or(tail.len());
        let to = node_id(&tail[..next], names);
        out.push((from, glyph, to.clone(), note));
        prev = Some(to);
        rest = tail[next..].trim();
    }
    // 화살표가 없는 줄: 노드 선언만 있으면 그 이름을 보여준다
    if out.is_empty() {
        let name = node_id(rest, names);
        if !name.is_empty() {
            out.push((name, "", String::new(), String::new()));
        }
    }
    (!out.is_empty()).then_some(out)
}

/// sequenceDiagram 한 줄. 참가자 별칭과 메시지를 읽는다. 모르는 줄은 None.
fn seq_line(line: &str, names: &mut std::collections::HashMap<String, String>) -> Option<Vec<Edge>> {
    // 주석은 메시지 자리에 붙여 보여준다 (Note over A,B: 글)
    if line.starts_with("Note ") {
        let msg = line.split_once(':').map(|(_, m)| m.trim()).unwrap_or("");
        return Some(vec![(String::new(), "※", msg.to_string(), String::new())]);
    }
    if let Some((id, alias)) = seq_participant(line) {
        names.insert(id.to_string(), alias.to_string());
        return Some(Vec::new());
    }
    const ARROWS: &[(&str, &str)] =
        &[("-->>", "⇢"), ("->>", "→"), ("--)", "⇢"), ("-)", "→"), ("--x", "⇢"), ("-x", "→")];
    let (at, pat, glyph) = ARROWS
        .iter()
        .filter_map(|(p, g)| line.find(p).map(|a| (a, *p, *g)))
        .min_by_key(|(a, p, _)| (*a, std::cmp::Reverse(p.len())))?;
    let from = node_id(&line[..at], names);
    let tail = &line[at + pat.len()..];
    let (to, msg) = tail.split_once(':').unwrap_or((tail, ""));
    Some(vec![(from, glyph, node_id(to, names), msg.trim().to_string())])
}

/// 참가자 선언 한 줄: (id, 별칭)
fn seq_participant(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("participant ").or_else(|| line.strip_prefix("actor "))?;
    Some(match rest.split_once(" as ") {
        Some((a, b)) => (a.trim(), b.trim()),
        None => (rest.trim(), rest.trim()),
    })
}

/// 그림이 너무 길어지면 골격보다 읽기 나쁘다 — 이 노드 수를 넘으면 골격으로 돌린다
const MAX_PIC_NODES: usize = 24;

/// 그림 한 조각: 폭 w(디스플레이 칸)로 채워진 줄들과 연결선이 매달리는 중심 칸
struct Pic {
    w: usize,
    center: usize,
    rows: Vec<Cells>,
}

/// 빈 칸 (디스플레이 칸 수만큼)
fn blank(w: usize) -> Cells {
    vec![(' ', Style::default()); w]
}

/// (칸 위치, 글) 조각들을 한 줄로 — 위치는 디스플레이 칸 기준. 조각이 겹치거나 폭을 넘으면 None.
fn row_of(w: usize, parts: &[(usize, Cells)]) -> Option<Cells> {
    let mut row = Cells::new();
    let mut at = 0;
    for (x, p) in parts {
        if *x < at {
            return None;
        }
        row.extend(blank(x - at));
        row.extend(p.iter().copied());
        at = x + width_of(p);
    }
    if at > w {
        return None;
    }
    row.extend(blank(w - at));
    Some(row)
}

/// 조각들을 x 자리에 겹치지 않게 놓은 줄들 (높이는 가장 큰 조각). 각 조각의 줄은 자기 폭으로 이미 채워져 있다.
fn place(parts: &[(usize, &Pic)], w: usize) -> Vec<Cells> {
    let h = parts.iter().map(|(_, p)| p.rows.len()).max().unwrap_or(0);
    (0..h)
        .map(|y| {
            let mut row = Cells::new();
            for (x, p) in parts {
                row.extend(blank(x.saturating_sub(width_of(&row))));
                let empty = blank(p.w);
                row.extend(p.rows.get(y).unwrap_or(&empty).iter().copied());
            }
            row.extend(blank(w.saturating_sub(width_of(&row))));
            row
        })
        .collect()
}

/// 조각의 줄들을 dx 칸으로 옮기고 폭 w로 채운다
fn shifted(rows: &[Cells], dx: usize, w: usize) -> Vec<Cells> {
    rows.iter()
        .map(|r| {
            let mut row = blank(dx);
            row.extend(r.iter().copied());
            row.extend(blank(w.saturating_sub(dx + width_of(r))));
            row
        })
        .collect()
}

/// 노드 상자 (`│ 라벨 │`). stem 이면 아랫변 가운데에 ┬ 를 낸다.
fn node_box(label: &Cells, base: Style, stem: bool) -> Pic {
    let dim = base.fg(th().muted);
    let lw = width_of(label);
    let w = lw + 4;
    let top = cells(&format!("┌{}┐", "─".repeat(lw + 2)), dim);
    let mut mid = cells("│ ", dim);
    mid.extend(label.iter().copied());
    mid.extend(cells(" │", dim));
    let mut bottom = cells(&format!("└{}┘", "─".repeat(lw + 2)), dim);
    if stem {
        bottom[w / 2] = ('┬', dim);
    }
    Pic { w, center: w / 2, rows: vec![top, mid, bottom] }
}

/// 화살표 종류에 따른 세로선과 촉 (점선 ┆, 굵은 선 ┃, 실선 │)
fn stroke(arrow: &str) -> (char, char) {
    match arrow {
        "⇢" => ('┆', '▼'),
        "⇒" => ('┃', '▼'),
        _ => ('│', '▼'),
    }
}

/// 자식 연결: (자식 id, 화살표 글, 라벨)
type Link = (String, &'static str, String);

/// mermaid 블록을 박스 드로잉 그림으로. 못 그리면 None — 부르는 쪽이 텍스트 골격으로 돌린다.
fn mermaid_picture(lines: &[&str], width: usize, base: Style) -> Option<Vec<(Cells, usize)>> {
    let body = mermaid_body(lines);
    let kind = body.first().copied().unwrap_or("").split_whitespace().next().unwrap_or("");
    let pic = match kind {
        "flowchart" | "graph" => flow_picture(&body, base)?,
        "sequenceDiagram" => seq_picture(&body, base)?,
        _ => return None,
    };
    if pic.w > width {
        return None;
    }
    Some(
        pic.rows
            .into_iter()
            .map(|mut r| {
                while r.last().is_some_and(|(c, _)| *c == ' ') {
                    r.pop();
                }
                (r, 0)
            })
            .collect(),
    )
}

/// flowchart 그림: 노드마다 부모가 하나뿐인 나무(숲)만 세로로 그린다. 방향(TD/LR)은 무시한다 — 터미널은 세로가 읽기 좋다.
/// 여러 부모·순환·subgraph·모르는 줄은 None(골격).
fn flow_picture(body: &[&str], base: Style) -> Option<Pic> {
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut kids: std::collections::HashMap<String, Vec<Link>> = std::collections::HashMap::new();
    let mut indeg: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for line in body.iter().skip(1) {
        if line.starts_with("subgraph ") || *line == "end" || line.starts_with("direction ") {
            return None; // 묶음은 못 그린다 — 골격이 낫다
        }
        for (from, arrow, to, note) in flow_line(line, &mut names)? {
            if !order.contains(&from) {
                order.push(from.clone());
            }
            if arrow.is_empty() {
                continue; // 선언만 있는 줄
            }
            if from.is_empty() || from == to {
                return None; // 출발을 모르거나 자기 자신으로 가는 선
            }
            if !order.contains(&to) {
                order.push(to.clone());
            }
            let d = indeg.entry(to.clone()).or_insert(0);
            *d += 1;
            if *d > 1 {
                return None; // 여러 부모는 나무가 아니다
            }
            kids.entry(from.clone()).or_default().push((to, arrow, note));
        }
    }
    if order.is_empty() || order.len() > MAX_PIC_NODES {
        return None;
    }
    let roots: Vec<String> = order.iter().filter(|id| indeg.get(*id).copied().unwrap_or(0) == 0).cloned().collect();
    // 순환 검사: 뿌리에서 닿지 않는 노드가 있으면 순환이다
    let mut reached: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack = roots.clone();
    while let Some(id) = stack.pop() {
        if reached.insert(id.clone())
            && let Some(ks) = kids.get(&id)
        {
            stack.extend(ks.iter().map(|(t, _, _)| t.clone()));
        }
    }
    if reached.len() != order.len() {
        return None;
    }
    let pics: Vec<Pic> = roots.iter().map(|id| draw_node(id, &names, &kids, base)).collect::<Option<Vec<_>>>()?;
    // 뿌리들은 가로로, 사이 3칸
    let mut xs = vec![0usize];
    for i in 1..pics.len() {
        xs.push(xs[i - 1] + pics[i - 1].w + 3);
    }
    let w = xs.last().copied().unwrap_or(0) + pics.last().map(|p| p.w).unwrap_or(0);
    let parts: Vec<(usize, &Pic)> = xs.iter().copied().zip(pics.iter()).collect();
    Some(Pic { w, center: 0, rows: place(&parts, w) })
}

/// 노드 하나와 그 아래 subtree를 그린다. 부모와의 연결선은 center 칸에 매달린다.
fn draw_node(
    id: &str,
    names: &std::collections::HashMap<String, String>,
    kids: &std::collections::HashMap<String, Vec<Link>>,
    base: Style,
) -> Option<Pic> {
    let label = inline(names.get(id).map(String::as_str).unwrap_or(id), base);
    let ks = kids.get(id).map(Vec::as_slice).unwrap_or(&[]);
    let boxp = node_box(&label, base, !ks.is_empty());
    if ks.is_empty() {
        return Some(boxp);
    }
    let dim = base.fg(th().muted);
    if ks.len() == 1 {
        let (to, arrow, note) = &ks[0];
        let sub = draw_node(to, names, kids, base)?;
        let nw = width_of(&cells(note, base));
        // 부모 상자와 자식 subtree의 중심을 맞춘다. 라벨은 선 오른쪽에 놓인다.
        let center = boxp.center.max(sub.center);
        let w = (center + boxp.w - boxp.center).max(center + sub.w - sub.center).max(center + nw + 3);
        let (vl, hd) = stroke(arrow);
        let mut line = blank(center);
        line.push((vl, dim));
        if !note.is_empty() {
            line.push((' ', dim));
            line.extend(inline(note, base));
        }
        line.extend(blank(w.saturating_sub(width_of(&line))));
        let mut rows = shifted(&boxp.rows, center - boxp.center, w);
        rows.push(line);
        let mut head = blank(center);
        head.push((hd, dim));
        head.extend(blank(w - center - 1));
        rows.push(head);
        rows.extend(shifted(&sub.rows, center - sub.center, w));
        return Some(Pic { w, center, rows });
    }
    // 여러 자식: subtree를 가로로 놓고 부모 중심에서 ┌─┴─┐ 로 갈라진다
    let subs: Vec<(Pic, &Link)> =
        ks.iter().map(|k| draw_node(&k.0, names, kids, base).map(|p| (p, k))).collect::<Option<Vec<_>>>()?;
    let mut xs = vec![0usize];
    for i in 1..subs.len() {
        let (prev, pk) = &subs[i - 1];
        let (cur, _) = &subs[i];
        let nw = width_of(&cells(&pk.2, base));
        // 왼쪽 자식의 선 라벨이 오른쪽 자식의 선을 침범하지 않게 — 중심 사이 최소 거리 nw + 4
        let have = prev.w - prev.center + cur.center;
        let gap = (nw + 4).saturating_sub(have).max(3);
        xs.push(xs[i - 1] + prev.w + gap);
    }
    let last = subs.len() - 1;
    let total = xs[last] + subs[last].0.w;
    let c_first = xs[0] + subs[0].0.center;
    let c_last = xs[last] + subs[last].0.center;
    let pc = (c_first + c_last) / 2;
    // 상자가 첫째 자식보다 왼쪽으로 삐져나오면 전부 오른쪽으로 민다
    let dx = (boxp.w / 2).saturating_sub(pc);
    let centers: Vec<usize> = xs.iter().zip(&subs).map(|(x, (p, _))| x + dx + p.center).collect();
    let center = pc + dx;
    let nw_last = width_of(&cells(&subs[last].1.2, base));
    let w = (total + dx).max(center + boxp.w - boxp.w / 2).max(centers[last] + nw_last + 3);
    let mut rows = shifted(&boxp.rows, center - boxp.w / 2, w);
    let mut stem = blank(center);
    stem.push(('│', dim));
    stem.extend(blank(w - center - 1));
    rows.push(stem);
    // 가지 줄: 첫째/막내 자식에서 꺾이고, 부모 줄기에서 ┴ 로 갈라진다
    let mut branch = blank(w);
    for slot in branch.iter_mut().take(centers[last] + 1).skip(centers[0]) {
        *slot = ('─', dim);
    }
    for (i, &c) in centers.iter().enumerate() {
        let ch = if i == 0 {
            '┌'
        } else if i == last {
            '┐'
        } else {
            '┬'
        };
        branch[c] = (ch, dim);
    }
    branch[center] = (
        if center == centers[0] {
            '├'
        } else if center == centers[last] {
            '┤'
        } else if centers.contains(&center) {
            '┼'
        } else {
            '┴'
        },
        dim,
    );
    rows.push(branch);
    // 자식마다 세로선+라벨, 그리고 촉
    let mut drop: Vec<(usize, Cells)> = Vec::new();
    let mut heads = blank(w);
    for (&c, (_, k)) in centers.iter().zip(&subs) {
        let (vl, hd) = stroke(k.1);
        drop.push((c, cells(&vl.to_string(), dim)));
        heads[c] = (hd, dim);
        if !k.2.is_empty() {
            drop.push((c + 2, inline(&k.2, base)));
        }
    }
    rows.push(row_of(w, &drop)?);
    rows.push(heads);
    let parts: Vec<(usize, &Pic)> = xs.iter().zip(&subs).map(|(x, (p, _))| (x + dx, p)).collect();
    rows.extend(place(&parts, w));
    Some(Pic { w, center, rows })
}

/// sequenceDiagram 그림: 참가자 기둥(lifeline)과 가로 화살표. 모르는 줄(loop·alt 등)은 None(골격).
fn seq_picture(body: &[&str], base: Style) -> Option<Pic> {
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for line in body.iter().skip(1) {
        if let Some((id, _)) = seq_participant(line)
            && !order.iter().any(|p| p == id)
        {
            order.push(id.to_string());
        }
    }
    let mut msgs: Vec<Edge> = Vec::new();
    for line in body.iter().skip(1) {
        for (from, arrow, to, note) in seq_line(line, &mut names)? {
            if !from.is_empty() {
                for id in [&from, &to] {
                    if !order.contains(id) {
                        order.push(id.clone());
                    }
                }
            }
            msgs.push((from, arrow, to, note));
        }
    }
    if order.is_empty() || order.len() > MAX_PIC_NODES || msgs.is_empty() {
        return None;
    }
    let dim = base.fg(th().muted);
    let heads: Vec<Cells> = order
        .iter()
        .map(|id| inline(names.get(id).map(String::as_str).unwrap_or(id), base.add_modifier(Modifier::BOLD)))
        .collect();
    let colw: Vec<usize> = heads.iter().map(|h| width_of(h) + 2).collect();
    let n = order.len();
    let mut gaps = vec![3usize; n - 1];
    let mut trailing = 0usize; // 마지막 기둥 오른쪽 여유 (자기 메시지 라벨)
    let pos = |id: &str| order.iter().position(|p| p == id);
    let centers_of = |gaps: &[usize], trailing: usize| -> (Vec<usize>, usize) {
        let mut xs = vec![0usize];
        for i in 1..n {
            xs.push(xs[i - 1] + colw[i - 1] + gaps[i - 1]);
        }
        let cs: Vec<usize> = xs.iter().zip(&colw).map(|(x, cw)| x + cw / 2).collect();
        let w = (xs[n - 1] + colw[n - 1]).max(cs[n - 1] + trailing);
        (cs, w)
    };
    // 메시지 라벨이 기둥 사이에 들어가도록 간격을 벌린다
    for (from, _, to, note) in &msgs {
        if from.is_empty() {
            continue; // 주석은 한 줄로 따로 놓는다
        }
        let (i, j) = (pos(from)?, pos(to)?);
        let nw = width_of(&cells(note, base));
        if i == j {
            if i + 1 < n {
                let have = colw[i] - colw[i] / 2 + colw[i + 1] / 2;
                gaps[i] = gaps[i].max((nw + 4).saturating_sub(have));
            } else {
                trailing = trailing.max(nw + 3);
            }
            continue;
        }
        let (lo, hi) = (i.min(j), i.max(j));
        let (cs, _) = centers_of(&gaps, trailing);
        let need = nw + 2;
        if cs[hi] - cs[lo] < need {
            gaps[hi - 1] += need - (cs[hi] - cs[lo]);
        }
    }
    let (cs, w) = centers_of(&gaps, trailing);
    let mut rows: Vec<Cells> = Vec::new();
    // 머리: 기둥 중심 위에 이름
    let hp: Vec<(usize, Cells)> = cs.iter().zip(&heads).map(|(c, h)| (c - width_of(h) / 2, h.clone())).collect();
    rows.push(row_of(w, &hp)?);
    let life = |rows: &mut Vec<Cells>, ch: char| -> Option<()> {
        let parts: Vec<(usize, Cells)> = cs.iter().map(|c| (*c, cells(&ch.to_string(), dim))).collect();
        rows.push(row_of(w, &parts)?);
        Some(())
    };
    life(&mut rows, '│')?;
    for (from, arrow, to, note) in &msgs {
        if from.is_empty() {
            // 주석: 기둥을 잠시 멈추고 한 줄로 (주석 본문은 to 자리에 실려 온다)
            let mut r = cells("※ ", dim);
            r.extend(inline(to, base));
            if width_of(&r) > w {
                return None;
            }
            rows.push(r);
            continue;
        }
        let (i, j) = (pos(from)?, pos(to)?);
        let ln = if *arrow == "⇢" { '┄' } else { '─' };
        let label = inline(note, base);
        let nw = width_of(&label);
        if i == j {
            // 자기 메시지: 기둥 오른쪽 작은 고리
            if !note.is_empty() {
                rows.push(row_of(w, &[(cs[i] + 2, label)])?);
            }
            rows.push(row_of(w, &[(cs[i], cells("│", dim)), (cs[i] + 1, cells(&format!("{ln}┐"), dim))])?);
            rows.push(row_of(w, &[(cs[i], cells("│", dim)), (cs[i] + 1, cells("◀┘", dim))])?);
            life(&mut rows, '│')?;
            continue;
        }
        let (lo, hi) = (i.min(j), i.max(j));
        let span = cs[hi] - cs[lo];
        if !note.is_empty() {
            rows.push(row_of(w, &[(cs[lo] + (span - nw) / 2, label)])?);
        }
        // 화살표 줄: 구간 밖 기둥은 │, 구간 안 기둥은 ┼ 로 교차
        let mut parts: Vec<(usize, Cells)> =
            cs.iter().enumerate().filter(|(k, _)| *k <= lo || *k >= hi).map(|(_, c)| (*c, cells("│", dim))).collect();
        let mut line = Cells::new();
        for k in 1..span {
            let col = cs[lo] + k;
            let ch = if cs[lo + 1..hi].contains(&col) {
                '┼'
            } else if i < j && k == span - 1 {
                '▶'
            } else if i > j && k == 1 {
                '◀'
            } else {
                ln
            };
            line.push((ch, dim));
        }
        parts.push((cs[lo] + 1, line));
        parts.sort_by_key(|(x, _)| *x);
        rows.push(row_of(w, &parts)?);
        life(&mut rows, '│')?;
    }
    life(&mut rows, '┴')?;
    Some(Pic { w, center: 0, rows })
}

/// 셀 정렬 (구분선의 `:` 자리로 정한다 — 웹·데스크탑과 같다)
#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

fn align_of(sep: &str) -> Align {
    match (sep.starts_with(':'), sep.ends_with(':')) {
        (true, true) => Align::Center,
        (false, true) => Align::Right,
        _ => Align::Left,
    }
}

/// `| --- | :--: |` 같은 구분선인가 (`|:- ` 만 있고 `-` 가 둘 이상)
fn table_sep(line: &str) -> bool {
    let t = line.trim();
    t.contains('-') && t.chars().all(|c| "|:- ".contains(c)) && t.chars().filter(|&c| c == '-').count() >= 2
}

/// 표 한 줄을 셀로. 앞뒤 `|` 는 벗기고 `\|` 는 글자 그대로 둔다.
fn split_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').filter(|_| !t.ends_with("\\|")).unwrap_or(t);
    let mut out = vec![String::new()];
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                out.last_mut().expect("cell").push('|');
                chars.next();
            }
            '|' => out.push(String::new()),
            _ => out.last_mut().expect("cell").push(c),
        }
    }
    out.iter().map(|c| c.trim().to_string()).collect()
}

/// 글 칸 수 (한글 2칸)
fn width_of(line: &Cells) -> usize {
    line.iter().map(|(c, _)| c.width().unwrap_or(0)).sum()
}

/// 공백 없이 붙은 영문 토큰 중 가장 넓은 것의 칸 수. 한글은 글자 단위로 접어도 읽히므로 세지 않는다.
fn ascii_word(line: &Cells) -> usize {
    let mut best = 0;
    let mut cur = 0;
    for &(c, _) in line {
        if c == ' ' || !c.is_ascii() {
            best = best.max(cur);
            cur = 0;
        } else {
            cur += c.width().unwrap_or(0);
        }
    }
    best.max(cur)
}

/// 열 하나에 줄 최소 칸. 이보다 좁으면 격자 대신 세로 배치가 낫다 (한글 5자).
const MIN_COL: usize = 10;

/// 표를 화면 폭에 맞는 줄들로. 좁으면 세로 배치로 바꾼다. `growing` 은 아직 행이 늘어날 수 있는 표.
fn table(
    head: &[String],
    align: &[Align],
    rows: &[Vec<String>],
    width: usize,
    base: Style,
    growing: bool,
) -> Vec<(Cells, usize)> {
    let n = head.len();
    if n == 0 {
        return Vec::new();
    }
    let dim = base.fg(th().muted);
    let head_style = base.add_modifier(Modifier::BOLD);
    // 셀은 인라인 마크다운을 푼 뒤 폭을 잰다
    let heads: Vec<Cells> = head.iter().map(|h| inline(h, head_style)).collect();
    let body: Vec<Vec<Cells>> = rows
        .iter()
        .map(|r| (0..n).map(|k| inline(r.get(k).map(String::as_str).unwrap_or(""), base)).collect())
        .collect();
    if growing {
        // 행이 아직 없으면 열 이름만 한 줄로 (첫 행이 오면 세로 배치로 넘어간다)
        if body.is_empty() {
            let mut c = Cells::new();
            for (k, h) in heads.iter().enumerate() {
                if k > 0 {
                    c.extend(cells(" · ", dim));
                }
                c.extend(h.iter().copied());
            }
            return vec![(c, 0)];
        }
        return stacked(head, &body, base);
    }
    let natural: Vec<usize> =
        (0..n).map(|k| width_of(&heads[k]).max(body.iter().map(|r| width_of(&r[k])).max().unwrap_or(0))).collect();
    // 격자 틀: 열마다 `│ ` + 칸 + ` `, 끝에 `│` 하나
    let frame = 3 * n + 1;
    let avail = width.saturating_sub(frame);
    if avail < n * MIN_COL {
        return stacked(head, &body, base);
    }
    let cols = columns(&natural, avail);
    // 경로·식별자처럼 붙어 있는 영문 토큰이 열보다 넓으면 가운데서 잘라 읽기 나빠진다 — 세로 배치가 낫다
    let longest = |k: usize| ascii_word(&heads[k]).max(body.iter().map(|r| ascii_word(&r[k])).max().unwrap_or(0));
    if (0..n).any(|k| longest(k) > cols[k]) {
        return stacked(head, &body, base);
    }
    let rule = |l: &str, m: &str, r: &str| {
        let mut s = String::from(l);
        for (k, w) in cols.iter().enumerate() {
            if k > 0 {
                s.push_str(m);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(r);
        cells(&s, dim)
    };
    // 한 행을 (셀별 접힌 줄들)로 — 행 높이는 가장 긴 셀
    let laid =
        |row: &[Cells]| -> Vec<Vec<Cells>> { row.iter().enumerate().map(|(k, c)| wrap(c, cols[k], 0)).collect() };
    let mut out = vec![(rule("┌", "┬", "┐"), 0)];
    let paint = |row: &[Cells], out: &mut Vec<(Cells, usize)>| {
        let wrapped = laid(row);
        let h = wrapped.iter().map(Vec::len).max().unwrap_or(1);
        for line in 0..h {
            let mut c = Cells::new();
            for k in 0..n {
                c.extend(cells("│ ", dim));
                let empty = Cells::new();
                let part = wrapped[k].get(line).unwrap_or(&empty);
                c.extend(pad(part, cols[k], align.get(k).copied().unwrap_or(Align::Left)));
                c.push((' ', dim));
            }
            c.extend(cells("│", dim));
            out.push((c, 0));
        }
    };
    paint(&heads, &mut out);
    out.push((rule("├", "┼", "┤"), 0));
    for r in &body {
        paint(r, &mut out);
    }
    out.push((rule("└", "┴", "┘"), 0));
    out
}

/// 열 폭 배분. 자리가 남으면 자연 폭 그대로, 모자라면 좁은 열부터 채우고 넓은 열이 나머지를 나눈다.
fn columns(natural: &[usize], avail: usize) -> Vec<usize> {
    if natural.iter().sum::<usize>() <= avail {
        return natural.to_vec();
    }
    let n = natural.len();
    let mut out = vec![0; n];
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&k| natural[k]);
    let mut left = avail;
    for (pos, &k) in order.iter().enumerate() {
        let share = left / (n - pos);
        let floor = MIN_COL.min(natural[k]);
        let take = natural[k].min(share).max(floor);
        out[k] = take;
        left = left.saturating_sub(take);
    }
    out
}

/// 셀을 열 칸에 맞춰 정렬하고 빈칸을 채운다
fn pad(part: &Cells, w: usize, align: Align) -> Cells {
    let fill = w.saturating_sub(width_of(part));
    let (before, after) = match align {
        Align::Left => (0, fill),
        Align::Right => (fill, 0),
        Align::Center => (fill / 2, fill - fill / 2),
    };
    let mut c: Cells = vec![(' ', Style::default()); before];
    c.extend(part.iter().copied());
    c.extend(vec![(' ', Style::default()); after]);
    c
}

/// 좁은 화면(모바일 원격 터미널): 행마다 `라벨: 값` 을 세로로 쌓는다. 잘라내지 않고 접어서 전부 보인다.
fn stacked(head: &[String], body: &[Vec<Cells>], base: Style) -> Vec<(Cells, usize)> {
    let label = base.fg(th().muted).add_modifier(Modifier::BOLD);
    let mut out = Vec::new();
    for row in body {
        let mut first = true;
        for (k, value) in row.iter().enumerate() {
            if value.is_empty() {
                continue;
            }
            let name = head.get(k).map(String::as_str).unwrap_or("");
            let lead = if first { "▪ " } else { "  " };
            let mut c = cells(lead, base.fg(th().muted));
            // 헤더가 비면 라벨 없이 값만 (": 값" 처럼 보이지 않게)
            let hang = if name.is_empty() {
                2
            } else {
                c.extend(cells(name, label));
                c.extend(cells(": ", base.fg(th().muted)));
                2 + width_of(&cells(name, label)) + 2
            };
            c.extend(value.iter().copied());
            out.push((c, hang));
            first = false;
        }
    }
    out
}

/// `# 제목` 이면 제목 글
fn heading(s: &str) -> Option<&str> {
    let n = s.chars().take_while(|&c| c == '#').count();
    (1..=6).contains(&n).then(|| s[n..].strip_prefix(' ')).flatten()
}

/// `12. ` 처럼 번호 목록이면 머리 길이(바이트)
fn ordered(s: &str) -> Option<usize> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && digits < 4 && s[digits..].starts_with(". ")).then_some(digits + 2)
}

pub fn cells(s: &str, style: Style) -> Cells {
    s.chars().map(|c| (c, style)).collect()
}

/// `**굵게**` 와 `` `코드` `` 만 푼다. 짝이 없으면 글자 그대로 둔다.
fn inline(s: &str, base: Style) -> Cells {
    let mut out = Cells::new();
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('`')
            && let Some(end) = r.find('`')
        {
            out.extend(cells(&r[..end], base.fg(inline_code())));
            rest = &r[end + 1..];
            continue;
        }
        if let Some(r) = rest.strip_prefix("**")
            && let Some(end) = r.find("**")
            && end > 0
        {
            out.extend(inline(&r[..end], base.add_modifier(Modifier::BOLD)));
            rest = &r[end + 2..];
            continue;
        }
        let c = rest.chars().next().expect("non-empty");
        out.push((c, base));
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// 단어 단위 줄바꿈. 단어 하나가 폭보다 길면 글자 단위로 자른다. 이어지는 줄은 `hang` 칸 들여쓴다.
pub fn wrap(line: &Cells, width: usize, hang: usize) -> Vec<Cells> {
    let width = width.max(4);
    let hang = if hang * 2 > width { 0 } else { hang };
    let mut rows: Vec<Cells> = vec![Vec::new()];
    let mut w = 0;
    // 지금 줄에서 마지막 공백 다음 위치 (거기서 끊는다)
    let mut brk: Option<usize> = None;
    for &(c, st) in line {
        let cw = c.width().unwrap_or(0);
        /* 이어지는 줄 (변경, 2026-11-18)
         * 변경 전 정책: 폭을 넘으면 한 번만 줄을 끊고 지금 글자를 새 줄에 붙였다. 들여쓰기를 무조건 hang 칸 줘서
         *   hang + 넘겨받은 단어가 폭을 넘거나, 새 줄이 이미 꽉 찬 경우 그 줄이 화면 밖으로 나갔다.
         * 변경 후 정책: 자리가 날 때까지 줄을 끊는다(반복). 들여쓰기는 `폭 - 넘겨받은 단어 칸` 이하로 줄인다.
         * 변경 이유: 좁은 터미널(모바일 원격)에서 줄이 화면 밖으로 나가면 읽을 수 없다 (소유자 지적 2026-11-18).
         * 영향 범위: 줄바꿈이 일어나는 줄만. 자리가 충분하면 지금과 같은 결과다. */
        let mut drop_space = false;
        while w + cw > width {
            let row = rows.last_mut().expect("row");
            // 넘치는 글자가 공백이면 바로 거기서 끊는다. 아니면 마지막 공백 뒤 단어를 다음 줄로 넘긴다.
            let carry: Cells = match brk {
                _ if c == ' ' => Vec::new(),
                Some(i) if i < row.len() => row.split_off(i),
                _ => Vec::new(),
            };
            while row.last().is_some_and(|(c, _)| *c == ' ') {
                row.pop();
            }
            let carry_w: usize = carry.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
            let ind = hang.min(width.saturating_sub(carry_w));
            let mut next: Cells = (0..ind).map(|_| (' ', Style::default())).collect();
            next.extend(carry);
            w = next.iter().map(|(c, _)| c.width().unwrap_or(0)).sum();
            rows.push(next);
            brk = None;
            if c == ' ' && w == ind {
                drop_space = true;
                break;
            }
        }
        if drop_space {
            continue;
        }
        rows.last_mut().expect("row").push((c, st));
        w += cw;
        if c == ' ' {
            brk = Some(rows.last().expect("row").len());
        }
    }
    rows
}

/// 같은 스타일끼리 묶어 한 줄로
pub fn to_line(prefix: Span<'static>, row: Cells) -> Line<'static> {
    let mut spans = vec![prefix];
    let mut cur = String::new();
    let mut cur_style: Option<Style> = None;
    for (c, st) in row {
        if cur_style != Some(st) && !cur.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut cur), cur_style.unwrap_or_default()));
        }
        cur_style = Some(st);
        cur.push(c);
    }
    if !cur.is_empty() {
        spans.push(Span::styled(cur, cur_style.unwrap_or_default()));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(rows: &[Cells]) -> Vec<String> {
        rows.iter().map(|r| r.iter().map(|(c, _)| *c).collect()).collect()
    }

    #[test]
    fn wraps_words_with_hanging_indent() {
        let c = cells("• alpha beta gamma", Style::default());
        assert_eq!(text(&wrap(&c, 12, 2)), ["• alpha beta", "  gamma"]);
        let long = cells("abcdefghij", Style::default());
        assert_eq!(text(&wrap(&long, 4, 0)), ["abcd", "efgh", "ij"], "긴 단어는 글자 단위");
        let ko = cells("가나 다라마", Style::default());
        assert_eq!(text(&wrap(&ko, 6, 0)), ["가나", "다라마"], "한글은 2칸");
    }

    /// 자리가 넉넉하면 격자 표로 그린다 (원문 `| a | b |` 를 그대로 내보내지 않는다)
    #[test]
    fn a_table_becomes_a_grid() {
        let md = "| file | role |\n|---|---|\n| a.rs | reads |\n| b.rs | writes |";
        let t = text(&markdown(md, Style::default(), 40, false).into_iter().map(|(c, _)| c).collect::<Vec<_>>());
        assert_eq!(
            t,
            [
                "┌──────┬────────┐",
                "│ file │ role   │",
                "├──────┼────────┤",
                "│ a.rs │ reads  │",
                "│ b.rs │ writes │",
                "└──────┴────────┘",
            ]
        );
    }

    /// 셀이 열보다 길면 셀 안에서 접고, 격자는 그대로 유지한다
    #[test]
    fn long_cells_fold_inside_their_column() {
        let md = "| 항목 | 설명 |\n|---|---|\n| 상태 | 데몬이 응답 전에 연결을 끊었다 |";
        let rows = markdown(md, Style::default(), 34, false);
        let t = text(&rows.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>());
        assert!(t.iter().any(|l| l.contains("데몬이 응답 전에")), "{t:?}");
        assert!(t.iter().any(|l| l.contains("끊었다")), "넘치는 말은 다음 줄로");
        for l in &t {
            assert!(width_of(&cells(l, Style::default())) <= 34, "폭을 넘지 않는다: {l}");
        }
        assert_eq!(t.first().unwrap().chars().next(), Some('┌'));
        assert_eq!(t.last().unwrap().chars().next(), Some('└'));
        assert!(t.iter().all(|l| l.starts_with(['┌', '├', '└', '│'])), "격자가 끊기지 않는다");
    }

    /// 좁은 화면(모바일): 행마다 라벨: 값 으로 쌓아 잘라내지 않고 전부 보인다
    #[test]
    fn a_narrow_screen_stacks_rows() {
        let md = "| 파일 | 하는 일 | 상태 |\n|---|---|---|\n| a.rs | 실행 기록을 남긴다 | 완료 |\n| b.rs | 숫자를 더한다 | 진행 |";
        let rows = markdown(md, Style::default(), 30, false);
        let mut t = Vec::new();
        for (c, hang) in &rows {
            t.extend(text(&wrap(c, 30, *hang)));
        }
        assert!(t.iter().any(|l| l.starts_with("▪ 파일: a.rs")), "{t:?}");
        assert!(t.iter().any(|l| l.starts_with("▪ 파일: b.rs")), "행마다 시작 표시");
        assert!(t.iter().any(|l| l.contains("하는 일:")), "열 이름이 라벨로 남는다");
        assert!(t.iter().any(|l| l.contains("완료")) && t.iter().any(|l| l.contains("진행")));
        assert!(!t.iter().any(|l| l.contains('|')), "원문 파이프는 남지 않는다");
        for l in &t {
            assert!(width_of(&cells(l, Style::default())) <= 30, "모바일 폭을 넘지 않는다: {l}");
        }
    }

    /// 경로처럼 붙은 영문 토큰을 열이 못 품으면 가운데서 자르지 않고 세로로 쌓는다
    #[test]
    fn a_path_too_wide_for_its_column_switches_to_stacked() {
        let md = "| 파일 | 하는 일 |\n|---|---|\n| portfolio/mod.rs | 보고함 숫자를 센다 |";
        let rows = markdown(md, Style::default(), 30, false);
        let mut t = Vec::new();
        for (c, hang) in &rows {
            t.extend(text(&wrap(c, 30, *hang)));
        }
        assert!(t.iter().any(|l| l.contains("portfolio/mod.rs")), "경로가 잘리지 않는다: {t:?}");
    }

    /// 구분선의 `:` 자리로 정렬한다 (웹·데스크탑과 같은 규칙)
    #[test]
    fn alignment_follows_the_separator() {
        let md = "| left | center | right |\n|:--|:--:|--:|\n| a | b | c |";
        let t = text(&markdown(md, Style::default(), 40, false).into_iter().map(|(c, _)| c).collect::<Vec<_>>());
        assert_eq!(t[3], "│ a    │   b    │     c │", "{t:?}");
    }

    /// 스트리밍 중 구분선이 아직 안 왔으면 원문 그대로 둔다 (왔다 싶으면 표로 바뀐다)
    #[test]
    fn an_unfinished_table_stays_raw() {
        let base = Style::default();
        let head_only = markdown("| a | b |", base, 40, false);
        assert_eq!(text(&[head_only[0].0.clone()]), ["| a | b |"]);
        let with_sep = markdown("| a | b |\n|---|---|", base, 40, false);
        assert!(text(&[with_sep[0].0.clone()])[0].starts_with('┌'), "구분선이 오면 표가 된다");
    }

    /// 코드 블록 안의 파이프는 표로 보지 않는다
    #[test]
    fn a_table_inside_a_code_fence_is_left_alone() {
        let md = "```\n| a | b |\n|---|---|\n| 1 | 2 |\n```";
        let t = text(&markdown(md, Style::default(), 40, false).into_iter().map(|(c, _)| c).collect::<Vec<_>>());
        assert_eq!(t, ["```", "| a | b |", "|---|---|", "| 1 | 2 |", "```"]);
    }

    /// 행의 셀이 모자라면 빈칸, 넘치면 헤더까지만 (웹·데스크탑과 같다). `\|` 는 글자 그대로.
    #[test]
    fn rows_match_the_header_and_escaped_pipes_stay() {
        let md = "| a | b |\n|---|---|\n| 1 |\n| 1 | 2 | 3 |\n| x\\|y | 2 |";
        let t = text(&markdown(md, Style::default(), 40, false).into_iter().map(|(c, _)| c).collect::<Vec<_>>());
        assert_eq!(t[3], "│ 1   │   │", "모자라면 빈칸: {t:?}");
        assert_eq!(t[4], "│ 1   │ 2 │", "넘치는 셀은 버린다");
        assert_eq!(t[5], "│ x|y │ 2 │", "이스케이프한 파이프는 셀 글자");
    }

    /// 들여쓰기가 깊어도 이어지는 줄은 화면을 넘지 않는다 (넘겨받은 단어가 길면 들여쓰기를 줄인다)
    #[test]
    fn a_deep_hang_never_pushes_a_line_off_screen() {
        let c = cells("▪ 파일: portfolio/mod.rs", Style::default());
        for w in 8..=40 {
            for row in wrap(&c, w, 8) {
                assert!(width_of(&row) <= w, "폭 {w}: {}", row.iter().map(|(ch, _)| *ch).collect::<String>());
            }
        }
        // 자리가 넉넉하면 들여쓰기는 그대로다
        assert!(text(&wrap(&cells("▪ 값: 가나 다라마 바사아", Style::default()), 20, 6))[1].starts_with("      "));
    }

    /// 어느 폭에서도 화면을 넘지 않는다 — 모바일 원격 터미널 보장
    #[test]
    fn no_table_line_ever_exceeds_the_width() {
        let md = "| 파일 | 하는 일 | 상태 |\n|---|---|:--:|\n| `runs.rs` | 실행이 끝난 사실을 할 일에 적는다 | 완료 |\n| portfolio/mod.rs | 보고함 숫자에 확인 필요를 더한다 | 진행 |";
        for w in 12..=120 {
            for (c, hang) in markdown(md, Style::default(), w, false) {
                for row in wrap(&c, w, hang) {
                    assert!(
                        width_of(&row) <= w,
                        "폭 {w} 에서 넘친다: {}",
                        row.iter().map(|(ch, _)| *ch).collect::<String>()
                    );
                }
            }
        }
    }

    /// 스트리밍 중에는 표가 출렁이지 않는다 — 자라는 동안 세로 배치, 끝나면 한 번만 격자로 확정
    #[test]
    fn a_growing_table_keeps_its_layout_until_the_answer_ends() {
        let base = Style::default();
        let head = "| 파일 | 하는 일 |\n|---|---|\n";
        let row1 = "| a.rs | 기록을 남긴다 |\n";
        let row2 = "| portfolio/mod.rs | 숫자를 센다 |";
        let flat = |md: &str, live: bool| -> Vec<String> {
            let mut t = Vec::new();
            // 화면과 같은 경로: 끝 빈 줄은 잘라내고 그린다 (entry_lines 가 하는 일)
            for (c, hang) in markdown(md.trim_end(), base, 60, live) {
                t.extend(text(&wrap(&c, 60, hang)));
            }
            t
        };
        // 헤더만 왔을 때: 열 이름 한 줄 (격자를 그렸다 지우지 않는다)
        assert_eq!(flat(head, true), ["파일 · 하는 일"]);
        // 첫 행이 온 뒤 앞 줄은 그대로다 — 행이 늘어도 다시 배치되지 않는다
        let one = flat(&format!("{head}{row1}"), true);
        let two = flat(&format!("{head}{row1}{row2}"), true);
        assert!(one.iter().all(|l| !l.contains('┌')), "자라는 중에는 격자를 그리지 않는다: {one:?}");
        assert_eq!(&two[..one.len()], &one[..], "앞 줄이 그대로 유지된다");
        assert!(two.iter().any(|l| l.contains("portfolio/mod.rs")));
        // 답이 끝나면 같은 자료가 격자로 확정된다
        let done = flat(&format!("{head}{row1}{row2}"), false);
        assert!(done[0].starts_with('┌'), "끝나면 격자: {done:?}");
        // 뒤에 다른 내용이 오면 그 표는 이미 닫힌 것 — 오는 중이어도 격자다
        let closed = flat(&format!("{head}{row1}{row2}\n\n다음 문단"), true);
        assert!(closed[0].starts_with('┌'), "닫힌 표는 바로 확정: {closed:?}");
    }

    /// 못 그리는 mermaid는 텍스트 골격으로 돌아간다 — 여러 부모·순환·좁은 폭. 모르는 문법은 원문.
    #[test]
    fn mermaid_falls_back_to_an_outline() {
        let flat = |md: &str, w: usize| -> Vec<String> {
            let mut t = Vec::new();
            for (c, hang) in markdown(md, Style::default(), w, false) {
                t.extend(text(&wrap(&c, w, hang)));
            }
            t
        };
        // 여러 부모(C가 A·B 둘에게서 받는다)에 subgraph 까지 — 나무가 아니므로 골격
        let flow = "```mermaid\nflowchart LR\n  A[시작] --> B{조건}\n  B -->|예| C[실행]\n  B -- 아니오 --> D[끝]\n  C -.-> E((완료))\n  A --> C --> E\n  subgraph 묶음\n  C\n  end\n```";
        let t = flat(flow, 60);
        assert!(t.contains(&"  시작 → 조건".to_string()), "{t:?}");
        assert!(t.contains(&"  조건 → 실행: 예".to_string()), "화살표 라벨");
        assert!(t.contains(&"  조건 → 끝: 아니오".to_string()), "-- 라벨 --> 꼴");
        assert!(t.contains(&"  실행 ⇢ 완료".to_string()), "점선은 다른 화살표");
        assert!(t.contains(&"  시작 → 실행".to_string()) && t.contains(&"  실행 → 완료".to_string()), "연쇄");
        assert!(t.contains(&"▸ 묶음".to_string()), "묶음은 이름만");
        assert!(!t.iter().any(|l| l.trim() == "end"), "end 는 감춘다");

        // subgraph 없이 여러 부모만 있어도 골격
        let shared = "```mermaid\nflowchart TD\n  A[시작] --> C[합류]\n  B[다른길] --> C\n```";
        assert!(flat(shared, 60).contains(&"  시작 → 합류".to_string()), "여러 부모는 골격");

        // 순환도 골격
        let cycle = "```mermaid\nflowchart TD\n  A --> B\n  B --> A\n```";
        assert!(flat(cycle, 60).contains(&"  A → B".to_string()), "순환은 골격");

        // 좁은 폭: 그림이 못 들어가면 sequenceDiagram 도 골격 (줄바꿈 전 논리 줄로 확인)
        let seq = "```mermaid\nsequenceDiagram\n  participant U as 사용자\n  participant S as 서버\n  U->>S: 요청\n  S-->>U: 응답\n  Note over U,S: 참고\n```";
        let s = text(&markdown(seq, Style::default(), 14, false).into_iter().map(|(c, _)| c).collect::<Vec<_>>());
        assert!(s.contains(&"  사용자 → 서버: 요청".to_string()), "별칭을 쓴다: {s:?}");
        assert!(s.contains(&"  서버 ⇢ 사용자: 응답".to_string()), "응답은 점선");
        assert!(s.contains(&"  ※ 참고".to_string()), "주석도 남긴다");

        // 모르는 줄(loop·end)이 섞이면 골격 — 지원한다고 거짓말하지 않는다
        let framed = "```mermaid\nsequenceDiagram\n  U->>S: 요청\n  loop 반복\n  S-->>U: 응답\n  end\n```";
        assert!(flat(framed, 60).contains(&"  U → S: 요청".to_string()), "모르는 줄은 골격");

        // 모르는 다이어그램은 원문 그대로
        let gantt = "```mermaid\ngantt\n  title 일정\n```";
        assert_eq!(flat(gantt, 60), ["```mermaid", "gantt", "  title 일정", "```"]);

        // 아직 닫히지 않은 블록은 오는 동안 원문
        let open = "```mermaid\nflowchart LR\n  A[시작] --> B[끝]";
        assert!(flat(open, 60).iter().any(|l| l.contains("A[시작] --> B[끝]")), "닫히기 전에는 원문");

        // 다른 언어 코드 블록은 그대로
        let rust = "```rust\nlet x = 1;\n```";
        assert_eq!(flat(rust, 60), ["```rust", "let x = 1;", "```"]);

        // 골격도 어느 폭에서든 화면을 넘지 않는다 (모바일 원격 터미널)
        for w in 12..=100 {
            for (c, hang) in markdown(flow, Style::default(), w, false) {
                for row in wrap(&c, w, hang) {
                    assert!(width_of(&row) <= w, "폭 {w}: {}", row.iter().map(|(ch, _)| *ch).collect::<String>());
                }
            }
        }
    }

    /// 부모가 하나뿐인 flowchart는 상자+연결선 그림으로 그려진다
    #[test]
    fn a_flowchart_becomes_boxes() {
        let flat = |md: &str, w: usize| -> Vec<String> {
            let mut t = Vec::new();
            for (c, hang) in markdown(md, Style::default(), w, false) {
                t.extend(text(&wrap(&c, w, hang)));
            }
            t
        };
        let chain = "```mermaid\nflowchart TD\n  A[시작] --> B[끝]\n```";
        assert_eq!(
            flat(chain, 60),
            [
                "```mermaid",
                "┌──────┐",
                "│ 시작 │",
                "└───┬──┘",
                "    │",
                "    ▼",
                " ┌────┐",
                " │ 끝 │",
                " └────┘",
                "```",
            ]
        );

        // 갈림길: 부모 줄기에서 ┌─┴─┐ 로 갈라지고 라벨이 선 옆에 붙는다
        let branch =
            "```mermaid\nflowchart TD\n  A[시작] --> B{조건}\n  B -->|예| C[실행]\n  B -- 아니오 --> D[끝]\n```";
        let t = flat(branch, 60);
        assert!(t.iter().any(|l| l.contains('┌') && l.contains('┴') && l.contains('┐')), "가지 줄: {t:?}");
        assert!(t.iter().any(|l| l.contains('│') && l.contains("예")), "왼쪽 라벨");
        assert!(t.iter().any(|l| l.contains("아니오")), "오른쪽 라벨");
        assert_eq!(t.iter().map(|l| l.matches('▼').count()).sum::<usize>(), 3, "화살표 셋");
        assert!(t.iter().any(|l| l.contains("│ 실행 │")) && t.iter().any(|l| l.contains("│ 끝 │")), "자식 상자");
        assert!(!t.iter().any(|l| l.contains("-->")), "원문 화살표는 남지 않는다");

        // 점선·굵은 선은 다른 세로선
        let styled = "```mermaid\nflowchart TD\n  A -.-> B\n  B ==> C\n```";
        let s = flat(styled, 60);
        assert!(s.iter().any(|l| l.contains('┆')), "점선은 ┆: {s:?}");
        assert!(s.iter().any(|l| l.contains('┃')), "굵은 선은 ┃");

        // 닫힌 블록은 답이 오는 중에도 그림이다 (골격↔그림 출렁임 없음)
        let live: Vec<String> = markdown(chain, Style::default(), 60, true)
            .into_iter()
            .flat_map(|(c, hang)| text(&wrap(&c, 60, hang)))
            .collect();
        assert_eq!(live, flat(chain, 60));
    }

    /// sequenceDiagram은 참가자 기둥(lifeline)과 가로 화살표로 그려진다
    #[test]
    fn a_sequence_diagram_gets_lifelines() {
        let seq = "```mermaid\nsequenceDiagram\n  participant U as 사용자\n  participant S as 서버\n  U->>S: 요청\n  S-->>U: 응답\n  U->>U: 검증\n  Note over U,S: 참고\n```";
        let mut t = Vec::new();
        for (c, hang) in markdown(seq, Style::default(), 60, false) {
            t.extend(text(&wrap(&c, 60, hang)));
        }
        assert!(t.iter().any(|l| l.contains("사용자") && l.contains("서버")), "머리 이름: {t:?}");
        assert!(t.iter().any(|l| l.contains('▶') && l.contains('│')), "실선 화살표");
        assert!(t.iter().any(|l| l.contains('◀') && l.contains('┄')), "점선 응답");
        assert!(t.iter().any(|l| l.contains("요청")) && t.iter().any(|l| l.contains("응답")), "메시지 라벨");
        assert!(t.iter().any(|l| l.contains('┐')) && t.iter().any(|l| l.contains('┘')), "자기 메시지 고리");
        assert!(t.iter().any(|l| l.contains("검증")), "자기 메시지 라벨");
        assert!(t.iter().any(|l| l.contains("※ 참고")), "주석: {t:?}");
        assert!(t.iter().any(|l| l.matches('┴').count() == 2), "기둥은 ┴ 로 끝난다");
        assert!(!t.iter().any(|l| l.contains("->>")), "원문 화살표는 남지 않는다");
    }

    /// 그림도 어느 폭에서든 화면을 넘지 않는다 — 자리가 모자라면 골격으로 (모바일 원격 터미널)
    #[test]
    fn mermaid_picture_never_exceeds_the_width() {
        let samples = [
            "```mermaid\nflowchart TD\n  A[시작] --> B[끝]\n```",
            "```mermaid\nflowchart TD\n  A[시작] --> B{조건}\n  B -->|예| C[실행]\n  B -- 아니오 --> D[끝]\n```",
            "```mermaid\nsequenceDiagram\n  participant U as 사용자\n  participant S as 서버\n  U->>S: 요청\n  S-->>U: 응답\n  U->>U: 검증\n  Note over U,S: 참고\n```",
            // 선언만 있는 노드와 뿌리 여러 개
            "```mermaid\nflowchart TD\n  A[혼자]\n  B[시작] --> C[끝]\n```",
        ];
        for md in samples {
            for w in 12..=100 {
                for (c, hang) in markdown(md, Style::default(), w, false) {
                    for row in wrap(&c, w, hang) {
                        assert!(
                            width_of(&row) <= w,
                            "폭 {w} 에서 넘친다: {}",
                            row.iter().map(|(ch, _)| *ch).collect::<String>()
                        );
                    }
                }
            }
        }
        // 넓은 화면은 그림, 좁은 화면은 골격
        let wide: Vec<String> = markdown(samples[1], Style::default(), 60, false)
            .into_iter()
            .flat_map(|(c, hang)| text(&wrap(&c, 60, hang)))
            .collect();
        assert!(wide.iter().any(|l| l.contains('┌')), "넓으면 그림: {wide:?}");
        let narrow: Vec<String> = markdown(samples[1], Style::default(), 12, false)
            .into_iter()
            .flat_map(|(c, hang)| text(&wrap(&c, 12, hang)))
            .collect();
        assert!(narrow.iter().any(|l| l.contains('→')), "좁으면 골격: {narrow:?}");
    }

    const SVG: &str = "```svg\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"120\" height=\"60\">\n  <rect x=\"4\" y=\"4\" width=\"112\" height=\"52\" fill=\"none\" stroke=\"black\"/>\n</svg>\n```";

    fn raw_lines(md: &str, picture: &dyn Fn(&str, usize) -> Option<crate::graphics::Image>) -> Vec<String> {
        text(&markdown_with(md, Style::default(), 60, true, picture).into_iter().map(|(c, _)| c).collect::<Vec<_>>())
    }

    /// 그림을 못 그리는 경우(미지원 터미널·스트리밍 중·실패)는 지금처럼 원문 코드 블록이다
    #[test]
    fn svg_stays_raw_unless_closed_and_drawable() {
        let source: Vec<String> = SVG.split('\n').map(str::to_string).collect();
        // 미지원 터미널: 시험은 감지를 켜지 않는다
        let t = text(&markdown(SVG, Style::default(), 60, false).into_iter().map(|(c, _)| c).collect::<Vec<_>>());
        assert_eq!(t, source);
        // 그리기 실패
        assert_eq!(raw_lines(SVG, &|_, _| None), source);
        // 스트리밍 중(닫는 펜스 전)은 그릴 수 있어도 원문
        let open = SVG.trim_end_matches("```");
        let draw = |s: &str, c: usize| crate::graphics::picture(s, c, (8, 16));
        assert_eq!(raw_lines(open, &draw), open.split('\n').map(str::to_string).collect::<Vec<_>>());
        // 닫히면 펜스 사이가 자리표시 줄로 바뀐다
        let drawn = raw_lines(SVG, &draw);
        assert_eq!(drawn.first().map(String::as_str), Some("```svg"));
        assert_eq!(drawn.last().map(String::as_str), Some("```"));
        assert!(drawn[1..drawn.len() - 1].iter().all(|l| l.starts_with('\u{10EEEE}')), "{drawn:?}");
        assert!(!drawn.iter().any(|l| l.contains("<rect")), "원문 줄은 남지 않는다");
        // 다른 코드 블록 안의 ```svg 글자는 건드리지 않는다
        let nested = "```md\n```svg\n```";
        assert_eq!(raw_lines(nested, &draw), ["```md", "```svg", "```"]);
    }

    /// 그림 줄도 어느 폭에서든 화면을 넘지 않고, 줄바꿈으로 쪼개지지 않는다 (모바일 원격 터미널)
    #[test]
    fn svg_picture_never_exceeds_the_width() {
        let draw = |s: &str, c: usize| crate::graphics::picture(s, c, (8, 16));
        for w in 12..=100 {
            let rows = markdown_with(SVG, Style::default(), w, false, &draw);
            let pics = rows.len() - 2;
            assert!(pics >= 1, "폭 {w}: 그림이 없다");
            let mut wrapped = 0;
            for (c, hang) in &rows {
                for row in wrap(c, w, *hang) {
                    assert!(width_of(&row) <= w, "폭 {w} 에서 넘친다");
                    wrapped += 1;
                }
            }
            assert_eq!(wrapped, rows.len(), "폭 {w}: 그림 줄이 쪼개졌다");
        }
    }

    /// kitty graphics 를 지원하는 터미널에서는 mermaid 도 자리표시 그림으로 렌더링된다
    #[test]
    fn mermaid_renders_as_kitty_picture_when_supported() {
        let draw = |s: &str, c: usize| crate::graphics::picture(s, c, (8, 16));
        let md = "```mermaid\nflowchart LR\n  A[시작] --> C[합류]\n  B[다른길] --> C\n```";
        let drawn = raw_lines(md, &draw);
        assert_eq!(drawn.first().map(String::as_str), Some("```mermaid"));
        assert_eq!(drawn.last().map(String::as_str), Some("```"));
        assert!(drawn[1..drawn.len() - 1].iter().all(|l| l.starts_with('\u{10EEEE}')), "{drawn:?}");
        // 그림을 못 그리는 터미널이면 기존 텍스트 골격으로 돌아간다
        let fallback = raw_lines(md, &|_, _| None);
        assert!(fallback.iter().any(|l| l.contains("시작 → 합류")), "{fallback:?}");
        // 모르는 다이어그램은 지원 터미널이어도 원문 유지
        let gantt = "```mermaid\ngantt\n  title 일정\n```";
        assert_eq!(raw_lines(gantt, &draw), ["```mermaid", "gantt", "  title 일정", "```"]);
    }

    #[test]
    fn markdown_lite() {
        let base = Style::default();
        let lines =
            markdown("# Title\n- **bold** and `code`\n1. one\n```rust\nlet x = 1;\n```\n> quote", base, 80, false);
        let t: Vec<String> = lines.iter().map(|(c, _)| c.iter().map(|(ch, _)| *ch).collect()).collect();
        assert_eq!(t, ["Title", "• bold and code", "1. one", "```rust", "let x = 1;", "```", "│ quote"]);
        assert_eq!(lines[1].1, 2, "목록 이어지는 줄 들여쓰기");
        let bold = lines[1].0.iter().find(|(c, _)| *c == 'b').unwrap().1;
        assert!(bold.add_modifier.contains(Modifier::BOLD));
        assert_eq!(lines[4].0[0].1.fg, Some(code()));
        let unmatched = markdown("a ** b `c", base, 80, false);
        assert_eq!(unmatched[0].0.iter().map(|(c, _)| *c).collect::<String>(), "a ** b `c", "짝 없으면 그대로");
    }
}
