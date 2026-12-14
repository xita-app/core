//! Mermaid 다이어그램(`flowchart`/`graph`, `sequenceDiagram`, `stateDiagram`)을 순수 Rust 로 SVG 로 바꾼다.
//!
//! 외부 JS 런타임 없이 `resvg` → PNG → kitty graphics 파이프라인에 바로 넘길 수 있는 self-contained SVG 를 만든다.
//! 지원하는 문법이 아니거나 비어 있으면 `None` — 부르는 쪽은 기존 텍스트 박스·골격으로 돌아간다.

use std::collections::{HashMap, VecDeque};

use unicode_width::UnicodeWidthStr;

const FONT: &str = "Apple SD Gothic Neo, Noto Sans KR, -apple-system, BlinkMacSystemFont, Helvetica, Arial, sans-serif";
const MAX_NODES: usize = 60;

/// 그림 색 한 벌. 값은 SVG 색 문자열(`none`·`rgba(...)` 포함)
struct Palette {
    /// None 이면 배경을 깔지 않는다(투명 — 터미널 배경이 비친다)
    bg: Option<&'static str>,
    text: &'static str,
    sg_fill: &'static str,
    sg_stroke: &'static str,
    sg_title: &'static str,
    edge_solid: &'static str,
    edge_dotted: &'static str,
    edge_thick: &'static str,
    edge_line: &'static str,
    label_fill: &'static str,
    label_stroke: &'static str,
    label_text: &'static str,
    dot: &'static str,
    end_ring_fill: &'static str,
    circle: (&'static str, &'static str),
    diamond: (&'static str, &'static str),
    stadium: (&'static str, &'static str),
    round: (&'static str, &'static str),
    rect: (&'static str, &'static str),
    lifeline: &'static str,
    frame_stroke: &'static str,
    frame_tag_fill: &'static str,
    frame_tag_text: &'static str,
    frame_label: &'static str,
    msg_solid: &'static str,
    msg_dashed: &'static str,
    msg_label_fill: &'static str,
    note: (&'static str, &'static str),
    note_text: &'static str,
}

/// 밝은 터미널: 흰 바탕·연한 채움·짙은 글자 (전과 같은 색)
const LIGHT: Palette = Palette {
    bg: Some("#ffffff"),
    text: "#0f172a",
    sg_fill: "#f1f5f9",
    sg_stroke: "#94a3b8",
    sg_title: "#475569",
    edge_solid: "#475569",
    edge_dotted: "#64748b",
    edge_thick: "#1e293b",
    edge_line: "#64748b",
    label_fill: "#ffffff",
    label_stroke: "#e2e8f0",
    label_text: "#334155",
    dot: "#1e293b",
    end_ring_fill: "#ffffff",
    circle: ("#eff6ff", "#3b82f6"),
    diamond: ("#fefce8", "#ca8a04"),
    stadium: ("#f0fdf4", "#16a34a"),
    round: ("#f8fafc", "#3b82f6"),
    rect: ("#f8fafc", "#475569"),
    lifeline: "#cbd5e1",
    frame_stroke: "#94a3b8",
    frame_tag_fill: "#e2e8f0",
    frame_tag_text: "#334155",
    frame_label: "#475569",
    msg_solid: "#1e293b",
    msg_dashed: "#64748b",
    msg_label_fill: "#ffffff",
    note: ("#fef9c3", "#eab308"),
    note_text: "#713f12",
};

/// 어두운 터미널: 투명 배경·채움 없는 흰 테두리 상자·흰 글자. 선 위 라벨은 반투명 검은 판으로 선을 가린다
const DARK: Palette = Palette {
    bg: None,
    text: "#f8fafc",
    sg_fill: "rgba(255,255,255,0.04)",
    sg_stroke: "#64748b",
    sg_title: "#cbd5e1",
    edge_solid: "#cbd5e1",
    edge_dotted: "#94a3b8",
    edge_thick: "#f8fafc",
    edge_line: "#94a3b8",
    label_fill: "rgba(0,0,0,0.75)",
    label_stroke: "#475569",
    label_text: "#e2e8f0",
    dot: "#f8fafc",
    end_ring_fill: "none",
    circle: ("none", "#f8fafc"),
    diamond: ("none", "#f8fafc"),
    stadium: ("none", "#f8fafc"),
    round: ("none", "#f8fafc"),
    rect: ("none", "#f8fafc"),
    lifeline: "#64748b",
    frame_stroke: "#64748b",
    frame_tag_fill: "#334155",
    frame_tag_text: "#f1f5f9",
    frame_label: "#cbd5e1",
    msg_solid: "#e2e8f0",
    msg_dashed: "#94a3b8",
    msg_label_fill: "rgba(0,0,0,0.75)",
    note: ("none", "#eab308"),
    note_text: "#fde68a",
};

/// 투명 배경 그림 표시. [`crate::graphics`] 는 이 표시가 있으면 흰 바탕을 깔지 않는다
pub const TRANSPARENT_MARK: &str = r#"data-xita-bg="transparent""#;

/// SVG 머리. 배경이 있으면 판을 깔고, 없으면 투명 표시를 단다
fn svg_open(p: &Palette, w: f32, h: f32) -> String {
    match p.bg {
        Some(bg) => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w:.0}" height="{h:.0}" viewBox="0 0 {w:.0} {h:.0}"><rect width="{w:.0}" height="{h:.0}" fill="{bg}"/>"##
        ),
        None => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" {TRANSPARENT_MARK} width="{w:.0}" height="{h:.0}" viewBox="0 0 {w:.0} {h:.0}">"##
        ),
    }
}

/* Mermaid 그림 색 (2026-12-09)
 * 변경 전 정책: 흰 바탕(#ffffff)·연한 채움·짙은 글자 한 벌로만 그렸다. 어두운 터미널에서도 흰 판이 그대로 떴다.
 * 변경 후 정책: 터미널 외관([`crate::graphics::dark`])에 맞춰 두 벌 중 하나로 그린다. 밝으면 전과 같은 색,
 *   어두우면 배경 없음(투명)·채움 없는 흰 테두리 상자·흰 글자. 투명 그림에는 [`TRANSPARENT_MARK`] 를 달아
 *   래스터화 때 흰 바탕을 깔지 않게 한다.
 * 변경 이유: 다크 터미널에서 흰 판이 튀어 보였다 (소유자 요청 2026-12-09, 다크는 투명 배경).
 * 영향 범위: xita CLI TUI 의 ```mermaid 그림(kitty graphics 켠 터미널). 박스 드로잉·텍스트 골격 대체 경로는 그대로. */
/// Mermaid 본문(펜스 제외) → self-contained SVG. 지원하지 않거나 비어 있으면 `None`.
pub fn to_svg(src: &str) -> Option<String> {
    to_svg_themed(src, crate::graphics::dark())
}

/// [`to_svg`] 와 같되 외관을 직접 고른다 (`dark` = 어두운 터미널용 투명 그림)
pub fn to_svg_themed(src: &str, dark: bool) -> Option<String> {
    let p = if dark { &DARK } else { &LIGHT };
    let body: Vec<&str> =
        src.lines().map(|l| l.split("%%").next().unwrap_or("").trim()).filter(|l| !l.is_empty()).collect();
    let head = *body.first()?;
    let kind = head.split_whitespace().next().unwrap_or("");
    match kind {
        "flowchart" | "graph" => flowchart_svg(&body, p),
        "sequenceDiagram" => sequence_svg(&body, p),
        "stateDiagram" | "stateDiagram-v2" => state_svg(&body, p),
        _ => None,
    }
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// 화면 글자 폭(한글 2, 영문 1) 기준 픽셀 근사치
fn text_px(s: &str, font_size: f32) -> f32 {
    let cols = s.width() as f32;
    (cols * font_size * 0.62).max(font_size)
}

/// 화살촉 삼각형 SVG (end 점에서 dir 방향으로 뾰족하게)
fn arrow_head(x2: f32, y2: f32, dx: f32, dy: f32, color: &str) -> String {
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.001 {
        return String::new();
    }
    let (ux, uy) = (dx / len, dy / len);
    let (px, py) = (-uy, ux);
    let size = 8.0;
    let half = 4.2;
    let bx = x2 - ux * size;
    let by = y2 - uy * size;
    format!(
        r##"<polygon points="{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}" fill="{color}"/>"##,
        x2,
        y2,
        bx + px * half,
        by + py * half,
        bx - px * half,
        by - py * half,
    )
}

// ---------------------------------------------------------------------------
// Flowchart / Graph / StateDiagram
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    Td,
    Bt,
    Lr,
    Rl,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Rect,
    Round,
    Stadium,
    Diamond,
    Circle,
    StartDot,
    EndDot,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeStyle {
    Solid,
    Dotted,
    Thick,
    Line,
}

struct FNode {
    label: String,
    shape: Shape,
}

struct FEdge {
    from: usize,
    to: usize,
    style: EdgeStyle,
    label: String,
}

struct Subgraph {
    title: String,
    nodes: Vec<usize>,
}

struct FlowGraph {
    dir: Dir,
    nodes: Vec<FNode>,
    index: HashMap<String, usize>,
    edges: Vec<FEdge>,
    subgraphs: Vec<Subgraph>,
}

impl FlowGraph {
    fn new(dir: Dir) -> Self {
        Self { dir, nodes: Vec::new(), index: HashMap::new(), edges: Vec::new(), subgraphs: Vec::new() }
    }

    fn ensure_node(&mut self, id: &str, label: Option<&str>, shape: Option<Shape>, active_sg: &[usize]) -> usize {
        let idx = if let Some(&i) = self.index.get(id) {
            if let Some(l) = label
                && !l.is_empty()
            {
                self.nodes[i].label = l.to_string();
            }
            if let Some(sh) = shape {
                self.nodes[i].shape = sh;
            }
            i
        } else {
            let i = self.nodes.len();
            self.nodes.push(FNode {
                label: label.filter(|l| !l.is_empty()).unwrap_or(id).to_string(),
                shape: shape.unwrap_or(Shape::Rect),
            });
            self.index.insert(id.to_string(), i);
            i
        };
        for &sg in active_sg {
            if !self.subgraphs[sg].nodes.contains(&idx) {
                self.subgraphs[sg].nodes.push(idx);
            }
        }
        idx
    }
}

fn parse_flow_node(token: &str) -> Option<(String, Option<String>, Option<Shape>)> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    // 스타일 접미사 `:::cls` 제거
    let t = t.split(":::").next().unwrap_or(t).trim();
    let cut = t.find(['[', '(', '{', '>']).unwrap_or(t.len());
    let id = t[..cut].trim().trim_matches('"').to_string();
    if id.is_empty() {
        return None;
    }
    let rest = t[cut..].trim();
    if rest.is_empty() {
        return Some((id, None, None));
    }
    let (shape, inner) = if let Some(s) = rest.strip_prefix("((").and_then(|s| s.strip_suffix("))")) {
        (Shape::Circle, s)
    } else if let Some(s) = rest.strip_prefix("([").and_then(|s| s.strip_suffix("])")) {
        (Shape::Stadium, s)
    } else if let Some(s) = rest.strip_prefix("[(").and_then(|s| s.strip_suffix(")]")) {
        (Shape::Stadium, s)
    } else if let Some(s) = rest.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
        (Shape::Rect, s)
    } else if let Some(s) = rest.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
        (Shape::Diamond, s.trim_matches('{').trim_matches('}'))
    } else if let Some(s) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        (Shape::Round, s)
    } else if let Some(s) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        (Shape::Rect, s)
    } else if let Some(s) = rest.strip_prefix('>').and_then(|s| s.strip_suffix(']')) {
        (Shape::Round, s)
    } else {
        (Shape::Rect, rest.trim_matches(['[', ']', '(', ')', '{', '}', '>']))
    };
    let label = inner.trim().trim_matches('"').replace("<br/>", " ").replace("<br>", " ");
    Some((id, Some(label), Some(shape)))
}

fn is_flow_meta(line: &str) -> bool {
    let first = line.split_whitespace().next().unwrap_or("");
    matches!(first, "style" | "classDef" | "class" | "linkStyle" | "click" | "accTitle:" | "accDescr:")
}

fn flowchart_svg(body: &[&str], p: &Palette) -> Option<String> {
    let dir = match body[0].split_whitespace().nth(1).unwrap_or("TD") {
        "LR" => Dir::Lr,
        "RL" => Dir::Rl,
        "BT" => Dir::Bt,
        _ => Dir::Td,
    };
    let mut g = FlowGraph::new(dir);
    let mut sg_stack: Vec<usize> = Vec::new();

    const ARROWS: &[(&str, EdgeStyle)] = &[
        ("-.->", EdgeStyle::Dotted),
        ("==>", EdgeStyle::Thick),
        ("-->", EdgeStyle::Solid),
        ("-.- ", EdgeStyle::Dotted),
        ("-.-|", EdgeStyle::Dotted),
        ("---", EdgeStyle::Line),
        ("-.- ", EdgeStyle::Dotted),
    ];
    let find_arrow = |s: &str| {
        ARROWS
            .iter()
            .filter_map(|(pat, st)| {
                let p = pat.trim_end_matches([' ', '|']);
                s.find(p).map(|at| (at, p, *st))
            })
            .min_by_key(|(at, p, _)| (*at, std::cmp::Reverse(p.len())))
    };

    for &raw in body.iter().skip(1) {
        let line = raw.trim_end_matches(';').trim();
        if line.is_empty() || is_flow_meta(line) {
            continue;
        }
        if let Some(rest) = line.strip_prefix("subgraph ") {
            let rest = rest.trim();
            let title = if let Some(p) = rest.find('[') {
                rest[p + 1..].trim_end_matches(']').trim().trim_matches('"')
            } else {
                rest.trim_matches('"')
            };
            let idx = g.subgraphs.len();
            g.subgraphs.push(Subgraph { title: title.to_string(), nodes: Vec::new() });
            sg_stack.push(idx);
            continue;
        }
        if line == "end" {
            sg_stack.pop();
            continue;
        }
        if let Some(rest) = line.strip_prefix("direction ") {
            if sg_stack.is_empty() {
                g.dir = match rest.trim() {
                    "LR" => Dir::Lr,
                    "RL" => Dir::Rl,
                    "BT" => Dir::Bt,
                    _ => Dir::Td,
                };
            }
            continue;
        }

        let mut rest = line;
        let mut prev: Option<usize> = None;
        let mut matched_edge = false;
        while let Some((at, pat, style)) = find_arrow(rest) {
            matched_edge = true;
            let mut left = rest[..at].trim();
            let mut label = String::new();
            if let Some(p) = left.rfind(" -- ") {
                label = left[p + 4..].trim().trim_matches('"').to_string();
                left = left[..p].trim();
            }
            let from = if left.is_empty() {
                prev?
            } else {
                let (id, lbl, sh) = parse_flow_node(left)?;
                g.ensure_node(&id, lbl.as_deref(), sh, &sg_stack)
            };
            let mut tail = rest[at + pat.len()..].trim_start();
            if let Some(r) = tail.strip_prefix('|')
                && let Some(end) = r.find('|')
            {
                label = r[..end].trim().trim_matches('"').to_string();
                tail = r[end + 1..].trim_start();
            }
            let next = find_arrow(tail).map(|(a, _, _)| a).unwrap_or(tail.len());
            let right = tail[..next].trim();
            let (id, lbl, sh) = parse_flow_node(right)?;
            let to = g.ensure_node(&id, lbl.as_deref(), sh, &sg_stack);
            g.edges.push(FEdge { from, to, style, label });
            prev = Some(to);
            rest = tail[next..].trim();
        }
        if !matched_edge && let Some((id, lbl, sh)) = parse_flow_node(rest) {
            g.ensure_node(&id, lbl.as_deref(), sh, &sg_stack);
        }
    }
    if g.nodes.is_empty() || g.nodes.len() > MAX_NODES {
        return None;
    }
    Some(render_flow_svg(&g, p))
}

fn state_svg(body: &[&str], p: &Palette) -> Option<String> {
    let mut g = FlowGraph::new(Dir::Td);
    let mut start_count = 0usize;
    let mut end_count = 0usize;
    for &raw in body.iter().skip(1) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("note ") || line.starts_with("direction ") {
            if let Some(d) = line.strip_prefix("direction ") {
                g.dir = match d.trim() {
                    "LR" => Dir::Lr,
                    "RL" => Dir::Rl,
                    "BT" => Dir::Bt,
                    _ => Dir::Td,
                };
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("state ")
            && let Some((lhs, rhs)) = rest.split_once(" as ")
        {
            let id = rhs.trim();
            let lbl = lhs.trim().trim_matches('"');
            g.ensure_node(id, Some(lbl), Some(Shape::Round), &[]);
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once("-->") {
            let lhs = lhs.trim();
            let (rhs_node, label) = match rhs.split_once(':') {
                Some((n, l)) => (n.trim(), l.trim().to_string()),
                None => (rhs.trim(), String::new()),
            };
            let from = if lhs == "[*]" {
                start_count += 1;
                g.ensure_node(&format!("__start_{start_count}"), Some(""), Some(Shape::StartDot), &[])
            } else {
                g.ensure_node(lhs, None, Some(Shape::Round), &[])
            };
            let to = if rhs_node == "[*]" {
                end_count += 1;
                g.ensure_node(&format!("__end_{end_count}"), Some(""), Some(Shape::EndDot), &[])
            } else {
                g.ensure_node(rhs_node, None, Some(Shape::Round), &[])
            };
            g.edges.push(FEdge { from, to, style: EdgeStyle::Solid, label });
        } else if let Some((id, desc)) = line.split_once(':') {
            let id = id.trim();
            let desc = desc.trim();
            if !id.is_empty() && !id.contains(' ') {
                g.ensure_node(id, Some(desc), Some(Shape::Round), &[]);
            }
        }
    }
    if g.nodes.is_empty() || g.nodes.len() > MAX_NODES {
        return None;
    }
    Some(render_flow_svg(&g, p))
}

fn render_flow_svg(g: &FlowGraph, p: &Palette) -> String {
    let n = g.nodes.len();
    let font_size = 13.0_f32;
    let node_h_default = 38.0_f32;

    // 1. 각 노드의 (w, h) 계산
    let sizes: Vec<(f32, f32)> = g
        .nodes
        .iter()
        .map(|node| match node.shape {
            Shape::StartDot | Shape::EndDot => (24.0, 24.0),
            Shape::Circle => {
                let tw = text_px(&node.label, font_size);
                let d = (tw + 24.0).max(46.0);
                (d, d)
            }
            Shape::Diamond => {
                let tw = text_px(&node.label, font_size);
                ((tw + 44.0).max(76.0), 52.0)
            }
            Shape::Rect | Shape::Round | Shape::Stadium => {
                let tw = text_px(&node.label, font_size);
                ((tw + 32.0).max(68.0), node_h_default)
            }
        })
        .collect();

    // 2. 순환 안전한 rank(층) 배정 — Kahn 위상정렬 + 남은 순환 노드는 BFS 깊이
    let mut indeg = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in &g.edges {
        if e.from != e.to {
            adj[e.from].push(e.to);
            indeg[e.to] += 1;
        }
    }
    let mut rank = vec![0usize; n];
    let mut visited = vec![false; n];
    let mut q: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    if q.is_empty() && n > 0 {
        q.push_back(0);
    }
    let mut indeg_work = indeg.clone();
    while let Some(u) = q.pop_front() {
        if visited[u] {
            continue;
        }
        visited[u] = true;
        for &v in &adj[u] {
            if !visited[v] {
                rank[v] = rank[v].max(rank[u] + 1);
            }
            if indeg_work[v] > 0 {
                indeg_work[v] -= 1;
                if indeg_work[v] == 0 {
                    q.push_back(v);
                }
            }
        }
        if q.is_empty()
            && let Some(next) = (0..n).find(|&i| !visited[i])
        {
            q.push_back(next);
        }
    }
    let max_rank = rank.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_rank + 1];
    for (i, &r) in rank.iter().enumerate() {
        layers[r].push(i);
    }
    if matches!(g.dir, Dir::Bt | Dir::Rl) {
        layers.reverse();
    }

    let horizontal = matches!(g.dir, Dir::Lr | Dir::Rl);
    let layer_gap = if horizontal { 64.0_f32 } else { 52.0_f32 };
    let item_gap = 28.0_f32;
    let pad = 28.0_f32;

    // 3. 각 층 크기와 노드 중심 좌표 계산
    let layer_main: Vec<f32> = layers
        .iter()
        .map(|l| l.iter().map(|&i| if horizontal { sizes[i].0 } else { sizes[i].1 }).fold(0.0_f32, f32::max))
        .collect();
    let layer_cross: Vec<f32> = layers
        .iter()
        .map(|l| {
            let sum: f32 = l.iter().map(|&i| if horizontal { sizes[i].1 } else { sizes[i].0 }).sum();
            sum + item_gap * l.len().saturating_sub(1) as f32
        })
        .collect();
    let max_cross = layer_cross.iter().copied().fold(0.0_f32, f32::max);

    let mut pos = vec![(0.0_f32, 0.0_f32); n];
    let mut cursor = pad;
    for (li, layer) in layers.iter().enumerate() {
        let main_sz = layer_main[li];
        let mut cross = pad + (max_cross - layer_cross[li]) * 0.5;
        for &i in layer {
            let (w, h) = sizes[i];
            if horizontal {
                pos[i] = (cursor + main_sz * 0.5, cross + h * 0.5);
                cross += h + item_gap;
            } else {
                pos[i] = (cross + w * 0.5, cursor + main_sz * 0.5);
                cross += w + item_gap;
            }
        }
        cursor += main_sz + layer_gap;
    }
    let total_main = (cursor - layer_gap + pad).max(160.0);
    let total_cross = (max_cross + pad * 2.0).max(100.0);
    let (svg_w, svg_h) = if horizontal { (total_main, total_cross) } else { (total_cross, total_main) };

    // 4. SVG 조립
    let mut out = svg_open(p, svg_w, svg_h);

    // 4a. Subgraph 배경 박스
    for sg in &g.subgraphs {
        if sg.nodes.is_empty() {
            continue;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &i in &sg.nodes {
            let (cx, cy) = pos[i];
            let (w, h) = sizes[i];
            x0 = x0.min(cx - w * 0.5);
            y0 = y0.min(cy - h * 0.5);
            x1 = x1.max(cx + w * 0.5);
            y1 = y1.max(cy + h * 0.5);
        }
        let (bx, by, bw, bh) = (x0 - 14.0, y0 - 24.0, (x1 - x0) + 28.0, (y1 - y0) + 38.0);
        out.push_str(&format!(
            r##"<rect x="{bx:.1}" y="{by:.1}" width="{bw:.1}" height="{bh:.1}" rx="8" fill="{}" stroke="{}" stroke-width="1.2" stroke-dasharray="5,3"/>"##,
            p.sg_fill, p.sg_stroke
        ));
        if !sg.title.is_empty() {
            out.push_str(&format!(
                r##"<text x="{:.1}" y="{:.1}" font-family="{FONT}" font-size="11" font-weight="600" fill="{}">{}</text>"##,
                bx + 10.0,
                by + 15.0,
                p.sg_title,
                esc(&sg.title)
            ));
        }
    }

    // 4b. 엣지
    for e in &g.edges {
        let (x1, y1) = pos[e.from];
        let (x2, y2) = pos[e.to];
        let (w1, h1) = sizes[e.from];
        let (w2, h2) = sizes[e.to];
        let (stroke_w, dash, color) = match e.style {
            EdgeStyle::Solid => ("1.6", "", p.edge_solid),
            EdgeStyle::Dotted => ("1.5", r#" stroke-dasharray="5,4""#, p.edge_dotted),
            EdgeStyle::Thick => ("2.8", "", p.edge_thick),
            EdgeStyle::Line => ("1.5", "", p.edge_line),
        };
        let has_arrow = e.style != EdgeStyle::Line;
        let (lx, ly) = if e.from == e.to {
            // 자기 순환 고리
            let sx = x1 + w1 * 0.5;
            let sy = y1 - 6.0;
            let ex = x1 + w1 * 0.5;
            let ey = y1 + 6.0;
            out.push_str(&format!(
                r##"<path d="M {sx:.1} {sy:.1} C {:.1} {:.1}, {:.1} {:.1}, {ex:.1} {ey:.1}" fill="none" stroke="{color}" stroke-width="{stroke_w}"{dash}/>"##,
                sx + 34.0,
                sy - 20.0,
                ex + 34.0,
                ey + 20.0,
            ));
            if has_arrow {
                out.push_str(&arrow_head(ex, ey, -1.0, 0.0, color));
            }
            (sx + 32.0, y1)
        } else {
            let (sx, sy, ex, ey, mx, my, adx, ady) = if horizontal {
                let forward = x2 >= x1;
                let sx = if forward { x1 + w1 * 0.5 } else { x1 - w1 * 0.5 };
                let ex = if forward { x2 - w2 * 0.5 } else { x2 + w2 * 0.5 };
                let (sy, ey) = (y1, y2);
                if !forward {
                    // 역방향(순환)은 위로 호를 그려 겹침 방지
                    let arch_y = y1.min(y2) - h1.max(h2) * 0.5 - 22.0;
                    let cx = (sx + ex) * 0.5;
                    out.push_str(&format!(
                        r##"<path d="M {sx:.1} {sy:.1} Q {cx:.1} {arch_y:.1} {ex:.1} {ey:.1}" fill="none" stroke="{color}" stroke-width="{stroke_w}"{dash}/>"##
                    ));
                    (sx, sy, ex, ey, cx, (arch_y + (sy + ey) * 0.5) * 0.5, ex - cx, ey - arch_y)
                } else {
                    let cx = (sx + ex) * 0.5;
                    out.push_str(&format!(
                        r##"<path d="M {sx:.1} {sy:.1} C {cx:.1} {sy:.1}, {cx:.1} {ey:.1}, {ex:.1} {ey:.1}" fill="none" stroke="{color}" stroke-width="{stroke_w}"{dash}/>"##
                    ));
                    (sx, sy, ex, ey, cx, (sy + ey) * 0.5, (ex - cx).max(1.0), 0.0)
                }
            } else {
                let forward = y2 >= y1;
                let sy = if forward { y1 + h1 * 0.5 } else { y1 - h1 * 0.5 };
                let ey = if forward { y2 - h2 * 0.5 } else { y2 + h2 * 0.5 };
                let (sx, ex) = (x1, x2);
                if !forward {
                    let arch_x = x1.max(x2) + w1.max(w2) * 0.5 + 24.0;
                    let cy = (sy + ey) * 0.5;
                    out.push_str(&format!(
                        r##"<path d="M {sx:.1} {sy:.1} Q {arch_x:.1} {cy:.1} {ex:.1} {ey:.1}" fill="none" stroke="{color}" stroke-width="{stroke_w}"{dash}/>"##
                    ));
                    (sx, sy, ex, ey, (arch_x + (sx + ex) * 0.5) * 0.5, cy, ex - arch_x, ey - cy)
                } else {
                    let cy = (sy + ey) * 0.5;
                    out.push_str(&format!(
                        r##"<path d="M {sx:.1} {sy:.1} C {sx:.1} {cy:.1}, {ex:.1} {cy:.1}, {ex:.1} {ey:.1}" fill="none" stroke="{color}" stroke-width="{stroke_w}"{dash}/>"##
                    ));
                    (sx, sy, ex, ey, (sx + ex) * 0.5, cy, 0.0, (ey - cy).max(1.0))
                }
            };
            let _ = (sx, sy);
            if has_arrow {
                out.push_str(&arrow_head(ex, ey, adx, ady, color));
            }
            (mx, my)
        };
        if !e.label.is_empty() {
            let lw = text_px(&e.label, 11.0) + 10.0;
            out.push_str(&format!(
                r##"<rect x="{:.1}" y="{:.1}" width="{lw:.1}" height="18" rx="4" fill="{}" stroke="{}" stroke-width="1"/>"##,
                lx - lw * 0.5,
                ly - 9.0,
                p.label_fill,
                p.label_stroke,
            ));
            out.push_str(&format!(
                r##"<text x="{lx:.1}" y="{:.1}" text-anchor="middle" font-family="{FONT}" font-size="11" fill="{}">{}</text>"##,
                ly + 4.0,
                p.label_text,
                esc(&e.label),
            ));
        }
    }

    // 4c. 노드
    for (i, node) in g.nodes.iter().enumerate() {
        let (cx, cy) = pos[i];
        let (w, h) = sizes[i];
        let (x, y) = (cx - w * 0.5, cy - h * 0.5);
        match node.shape {
            Shape::StartDot => {
                let dot = p.dot;
                out.push_str(&format!(r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="9" fill="{dot}"/>"##));
            }
            Shape::EndDot => {
                let (dot, ring) = (p.dot, p.end_ring_fill);
                out.push_str(&format!(
                    r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="11" fill="{ring}" stroke="{dot}" stroke-width="2"/><circle cx="{cx:.1}" cy="{cy:.1}" r="6" fill="{dot}"/>"##
                ));
            }
            Shape::Circle => {
                let r = w * 0.5;
                let (fill, stroke) = p.circle;
                out.push_str(&format!(
                    r##"<circle cx="{cx:.1}" cy="{cy:.1}" r="{r:.1}" fill="{fill}" stroke="{stroke}" stroke-width="1.6"/>"##
                ));
            }
            Shape::Diamond => {
                let (fill, stroke) = p.diamond;
                out.push_str(&format!(
                    r##"<polygon points="{cx:.1},{y:.1} {:.1},{cy:.1} {cx:.1},{:.1} {x:.1},{cy:.1}" fill="{fill}" stroke="{stroke}" stroke-width="1.6"/>"##,
                    x + w,
                    y + h
                ));
            }
            Shape::Stadium => {
                let rx = h * 0.5;
                let (fill, stroke) = p.stadium;
                out.push_str(&format!(
                    r##"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="{rx:.1}" fill="{fill}" stroke="{stroke}" stroke-width="1.6"/>"##
                ));
            }
            Shape::Round => {
                let (fill, stroke) = p.round;
                out.push_str(&format!(
                    r##"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="10" fill="{fill}" stroke="{stroke}" stroke-width="1.6"/>"##
                ));
            }
            Shape::Rect => {
                let (fill, stroke) = p.rect;
                out.push_str(&format!(
                    r##"<rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}" rx="5" fill="{fill}" stroke="{stroke}" stroke-width="1.6"/>"##
                ));
            }
        }
        if !node.label.is_empty() {
            out.push_str(&format!(
                r##"<text x="{cx:.1}" y="{:.1}" text-anchor="middle" font-family="{FONT}" font-size="{font_size}" font-weight="500" fill="{}">{}</text>"##,
                cy + 4.5,
                p.text,
                esc(&node.label)
            ));
        }
    }
    out.push_str("</svg>");
    out
}

// ---------------------------------------------------------------------------
// SequenceDiagram
// ---------------------------------------------------------------------------

enum SeqItem {
    Msg { from: usize, to: usize, dashed: bool, label: String },
    Note { left: usize, right: usize, text: String },
    FrameStart { kind: String, label: String },
    FrameDivider { label: String },
    FrameEnd,
}

fn sequence_svg(body: &[&str], p: &Palette) -> Option<String> {
    let mut order: Vec<String> = Vec::new();
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut items: Vec<SeqItem> = Vec::new();
    let mut autonumber = false;
    let mut msg_no = 0usize;

    let ensure_part = |id: &str, order: &mut Vec<String>| -> usize {
        if let Some(i) = order.iter().position(|p| p == id) {
            i
        } else {
            order.push(id.to_string());
            order.len() - 1
        }
    };

    const ARROWS: &[(&str, bool)] = &[
        ("-->>", true),
        ("->>", false),
        ("-->", true),
        ("->", false),
        ("--)", true),
        ("-)", false),
        ("--x", true),
        ("-x", false),
    ];

    for &raw in body.iter().skip(1) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line == "autonumber" {
            autonumber = true;
            continue;
        }
        if line.starts_with("activate ") || line.starts_with("deactivate ") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("participant ").or_else(|| line.strip_prefix("actor ")) {
            let (id, alias) = match rest.split_once(" as ") {
                Some((a, b)) => (a.trim(), b.trim()),
                None => (rest.trim(), rest.trim()),
            };
            ensure_part(id, &mut order);
            aliases.insert(id.to_string(), alias.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("Note ") {
            let (target, text) = rest.split_once(':').unwrap_or((rest, ""));
            let target = target.trim();
            let ids: Vec<&str> = target
                .strip_prefix("over ")
                .or_else(|| target.strip_prefix("left of "))
                .or_else(|| target.strip_prefix("right of "))
                .unwrap_or(target)
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(&first) = ids.first() {
                let a = ensure_part(first, &mut order);
                let b = ids.last().map(|l| ensure_part(l, &mut order)).unwrap_or(a);
                items.push(SeqItem::Note { left: a.min(b), right: a.max(b), text: text.trim().to_string() });
            }
            continue;
        }
        let first_word = line.split_whitespace().next().unwrap_or("");
        if matches!(first_word, "loop" | "alt" | "opt" | "par" | "critical" | "rect") {
            let lbl = line[first_word.len()..].trim().to_string();
            items.push(SeqItem::FrameStart { kind: first_word.to_string(), label: lbl });
            continue;
        }
        if matches!(first_word, "else" | "and") {
            let lbl = line[first_word.len()..].trim().to_string();
            items.push(SeqItem::FrameDivider { label: lbl });
            continue;
        }
        if line == "end" {
            items.push(SeqItem::FrameEnd);
            continue;
        }
        if let Some((at, pat, dashed)) = ARROWS
            .iter()
            .filter_map(|(p, d)| line.find(p).map(|a| (a, *p, *d)))
            .min_by_key(|(a, p, _)| (*a, std::cmp::Reverse(p.len())))
        {
            let from_id = line[..at].trim();
            let tail = &line[at + pat.len()..];
            let (to_raw, msg) = tail.split_once(':').unwrap_or((tail, ""));
            let to_id = to_raw.trim().trim_start_matches(['+', '-']);
            if !from_id.is_empty() && !to_id.is_empty() {
                let from = ensure_part(from_id, &mut order);
                let to = ensure_part(to_id, &mut order);
                let mut label = msg.trim().to_string();
                if autonumber {
                    msg_no += 1;
                    label = format!("{msg_no}. {label}");
                }
                items.push(SeqItem::Msg { from, to, dashed, label });
            }
        }
    }
    if order.is_empty() || order.len() > MAX_NODES || items.is_empty() {
        return None;
    }

    let labels: Vec<&str> = order.iter().map(|id| aliases.get(id).map(String::as_str).unwrap_or(id)).collect();
    let box_w: Vec<f32> = labels.iter().map(|l| (text_px(l, 13.0) + 28.0).max(80.0)).collect();
    let box_h = 34.0_f32;
    let n = order.len();
    let mut gaps = vec![44.0_f32; n.saturating_sub(1)];
    let mut right_extra = 0.0_f32;

    // 메시지 라벨이 겹치지 않게 인접 기둥 간격 확장
    for item in &items {
        if let SeqItem::Msg { from, to, label, .. } = item {
            let lw = text_px(label, 12.0) + 28.0;
            if from == to {
                if *from + 1 < n {
                    let have = (box_w[*from] + box_w[*from + 1]) * 0.5;
                    gaps[*from] = gaps[*from].max(lw + 32.0 - have);
                } else {
                    right_extra = right_extra.max(lw + 40.0);
                }
            } else {
                let (lo, hi) = (*from.min(to), *from.max(to));
                let span: f32 = (lo..hi).map(|k| (box_w[k] + box_w[k + 1]) * 0.5 + gaps[k]).sum();
                if span < lw {
                    gaps[hi - 1] += lw - span;
                }
            }
        }
    }

    let pad = 24.0_f32;
    let mut cx = vec![0.0_f32; n];
    cx[0] = pad + box_w[0] * 0.5;
    for i in 1..n {
        cx[i] = cx[i - 1] + (box_w[i - 1] + box_w[i]) * 0.5 + gaps[i - 1];
    }
    let svg_w = (cx[n - 1] + box_w[n - 1] * 0.5 + right_extra + pad).max(200.0);

    // y 좌표 미리 계산
    let top_y = pad;
    let mut y = top_y + box_h + 24.0;
    let mut ys = Vec::with_capacity(items.len());
    for item in &items {
        ys.push(y);
        y += match item {
            SeqItem::Msg { from, to, .. } if from == to => 52.0,
            SeqItem::Msg { .. } => 42.0,
            SeqItem::Note { .. } => 38.0,
            SeqItem::FrameStart { .. } => 26.0,
            SeqItem::FrameDivider { .. } => 22.0,
            SeqItem::FrameEnd => 14.0,
        };
    }
    let bot_y = y + 10.0;
    let svg_h = bot_y + box_h + pad;

    let mut out = svg_open(p, svg_w, svg_h);

    // 기둥 (lifeline)
    for &x in &cx {
        out.push_str(&format!(
            r##"<line x1="{x:.1}" y1="{:.1}" x2="{x:.1}" y2="{bot_y:.1}" stroke="{}" stroke-width="1.4" stroke-dasharray="5,4"/>"##,
            top_y + box_h,
            p.lifeline
        ));
    }

    // 블록 프레임(loop/alt/opt) 먼저 그리기
    struct OpenFrame {
        start_idx: usize,
        kind: String,
        label: String,
        divs: Vec<(f32, String)>,
    }
    let mut open_frames: Vec<OpenFrame> = Vec::new();
    let fx0 = pad * 0.6;
    let fx1 = svg_w - pad * 0.6;
    for (idx, item) in items.iter().enumerate() {
        match item {
            SeqItem::FrameStart { kind, label } => {
                open_frames.push(OpenFrame {
                    start_idx: idx,
                    kind: kind.clone(),
                    label: label.clone(),
                    divs: Vec::new(),
                });
            }
            SeqItem::FrameDivider { label } => {
                if let Some(top) = open_frames.last_mut() {
                    top.divs.push((ys[idx], label.clone()));
                }
            }
            SeqItem::FrameEnd => {
                if let Some(OpenFrame { start_idx, kind, label, divs }) = open_frames.pop() {
                    let fy0 = ys[start_idx] - 10.0;
                    let fy1 = ys[idx];
                    let fw = fx1 - fx0;
                    let fh = (fy1 - fy0).max(24.0);
                    let (fstroke, tag_fill, tag_text, flabel) =
                        (p.frame_stroke, p.frame_tag_fill, p.frame_tag_text, p.frame_label);
                    out.push_str(&format!(
                        r##"<rect x="{fx0:.1}" y="{fy0:.1}" width="{fw:.1}" height="{fh:.1}" rx="4" fill="none" stroke="{fstroke}" stroke-width="1.2" stroke-dasharray="4,3"/>"##
                    ));
                    let tag_w = text_px(&kind, 11.0) + 14.0;
                    out.push_str(&format!(
                        r##"<rect x="{fx0:.1}" y="{fy0:.1}" width="{tag_w:.1}" height="18" rx="3" fill="{tag_fill}"/>"##
                    ));
                    out.push_str(&format!(
                        r##"<text x="{:.1}" y="{:.1}" text-anchor="middle" font-family="{FONT}" font-size="11" font-weight="600" fill="{tag_text}">{}</text>"##,
                        fx0 + tag_w * 0.5,
                        fy0 + 13.0,
                        esc(&kind)
                    ));
                    if !label.is_empty() {
                        out.push_str(&format!(
                            r##"<text x="{:.1}" y="{:.1}" font-family="{FONT}" font-size="11" fill="{flabel}">[{}]</text>"##,
                            fx0 + tag_w + 8.0,
                            fy0 + 13.0,
                            esc(&label)
                        ));
                    }
                    for (dy, dl) in divs {
                        out.push_str(&format!(
                            r##"<line x1="{fx0:.1}" y1="{dy:.1}" x2="{fx1:.1}" y2="{dy:.1}" stroke="{fstroke}" stroke-width="1" stroke-dasharray="3,3"/>"##
                        ));
                        if !dl.is_empty() {
                            out.push_str(&format!(
                                r##"<text x="{:.1}" y="{:.1}" font-family="{FONT}" font-size="11" fill="{flabel}">[{}]</text>"##,
                                fx0 + 8.0,
                                dy + 13.0,
                                esc(&dl)
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // 상단·하단 참가자 박스
    for &by in &[top_y, bot_y] {
        for i in 0..n {
            let x = cx[i] - box_w[i] * 0.5;
            let (fill, stroke) = p.rect;
            out.push_str(&format!(
                r##"<rect x="{x:.1}" y="{by:.1}" width="{:.1}" height="{box_h:.1}" rx="6" fill="{fill}" stroke="{stroke}" stroke-width="1.5"/>"##,
                box_w[i]
            ));
            out.push_str(&format!(
                r##"<text x="{:.1}" y="{:.1}" text-anchor="middle" font-family="{FONT}" font-size="13" font-weight="600" fill="{}">{}</text>"##,
                cx[i],
                by + 21.5,
                p.text,
                esc(labels[i])
            ));
        }
    }

    // 메시지·Note
    for (idx, item) in items.iter().enumerate() {
        let my = ys[idx];
        match item {
            SeqItem::Msg { from, to, dashed, label } => {
                let dash = if *dashed { r#" stroke-dasharray="5,4""# } else { "" };
                let color = if *dashed { p.msg_dashed } else { p.msg_solid };
                let text = p.text;
                if from == to {
                    let x = cx[*from];
                    let y1 = my + 10.0;
                    let y2 = my + 32.0;
                    out.push_str(&format!(
                        r##"<path d="M {x:.1} {y1:.1} L {:.1} {y1:.1} L {:.1} {y2:.1} L {x:.1} {y2:.1}" fill="none" stroke="{color}" stroke-width="1.5"{dash}/>"##,
                        x + 28.0,
                        x + 28.0
                    ));
                    out.push_str(&arrow_head(x, y2, -1.0, 0.0, color));
                    if !label.is_empty() {
                        out.push_str(&format!(
                            r##"<text x="{:.1}" y="{:.1}" font-family="{FONT}" font-size="12" fill="{text}">{}</text>"##,
                            x + 34.0,
                            (y1 + y2) * 0.5 + 4.0,
                            esc(label)
                        ));
                    }
                } else {
                    let (x1, x2) = (cx[*from], cx[*to]);
                    let ay = my + 16.0;
                    out.push_str(&format!(
                        r##"<line x1="{x1:.1}" y1="{ay:.1}" x2="{x2:.1}" y2="{ay:.1}" stroke="{color}" stroke-width="1.5"{dash}/>"##
                    ));
                    out.push_str(&arrow_head(x2, ay, x2 - x1, 0.0, color));
                    if !label.is_empty() {
                        let mx = (x1 + x2) * 0.5;
                        let lw = text_px(label, 12.0) + 10.0;
                        let lfill = p.msg_label_fill;
                        out.push_str(&format!(
                            r##"<rect x="{:.1}" y="{:.1}" width="{lw:.1}" height="16" rx="3" fill="{lfill}"/>"##,
                            mx - lw * 0.5,
                            ay - 19.0
                        ));
                        out.push_str(&format!(
                            r##"<text x="{mx:.1}" y="{:.1}" text-anchor="middle" font-family="{FONT}" font-size="12" fill="{text}">{}</text>"##,
                            ay - 6.0,
                            esc(label)
                        ));
                    }
                }
            }
            SeqItem::Note { left, right, text } => {
                let nx = (cx[*left] + cx[*right]) * 0.5;
                let nw = (text_px(text, 11.5) + 20.0).max(if left == right {
                    90.0
                } else {
                    (cx[*right] - cx[*left]) + 40.0
                });
                let nh = 26.0;
                let ((nfill, nstroke), ntext) = (p.note, p.note_text);
                out.push_str(&format!(
                    r##"<rect x="{:.1}" y="{my:.1}" width="{nw:.1}" height="{nh:.1}" rx="4" fill="{nfill}" stroke="{nstroke}" stroke-width="1.2"/>"##,
                    nx - nw * 0.5
                ));
                out.push_str(&format!(
                    r##"<text x="{nx:.1}" y="{:.1}" text-anchor="middle" font-family="{FONT}" font-size="11.5" fill="{ntext}">{}</text>"##,
                    my + 17.0,
                    esc(text)
                ));
            }
            _ => {}
        }
    }
    out.push_str("</svg>");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_flowchart_dag_cycle_and_subgraph_to_valid_svg() {
        let src = r#"
flowchart LR
  A[시작] --> B{조건}
  B -->|예| C[실행]
  B -- 아니오 --> D((끝))
  A --> C
  C -.-> A
  subgraph 묶음
    C
  end
"#;
        let svg = to_svg(src).expect("flowchart svg");
        assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
        assert!(svg.contains("시작") && svg.contains("조건") && svg.contains("묶음"));
        // resvg 로 실제로 그려지는지 검증
        assert!(crate::graphics::picture(&svg, 60, (8, 16)).is_some());
    }

    #[test]
    fn renders_sequence_diagram_with_frames_and_notes() {
        let src = r#"
sequenceDiagram
  autonumber
  participant U as 사용자
  participant S as 서버
  U->>S: 요청
  alt 성공
    S-->>U: 응답
  else 실패
    S-->>U: 오류
  end
  U->>U: 재시도
  Note over U,S: 참고
"#;
        let svg = to_svg(src).expect("sequence svg");
        assert!(svg.contains("사용자") && svg.contains("서버") && svg.contains("1. 요청") && svg.contains("alt"));
        assert!(crate::graphics::picture(&svg, 60, (8, 16)).is_some());
    }

    #[test]
    fn renders_state_diagram_to_svg() {
        let src = "stateDiagram-v2\n  [*] --> 대기\n  대기 --> 실행 : 시작\n  실행 --> [*]";
        let svg = to_svg(src).expect("state svg");
        assert!(svg.contains("대기") && svg.contains("실행"));
        assert!(crate::graphics::picture(&svg, 60, (8, 16)).is_some());
    }

    #[test]
    fn dark_theme_is_transparent_with_white_outlines_and_text() {
        let flow = "flowchart TD\n  A[시작] -->|예| B(다음)\n  B --> C{조건}";
        let seq = "sequenceDiagram\n  A->>B: 요청\n  Note over A: 메모";
        for src in [flow, seq] {
            let dark = to_svg_themed(src, true).unwrap();
            assert!(dark.contains(TRANSPARENT_MARK), "투명 표시");
            assert!(!dark.contains(r##"fill="#ffffff""##), "흰 판 없음: {dark}");
            assert!(dark.contains(r##"fill="#f8fafc""##), "흰 글자");
            assert!(dark.contains(r##"stroke="#f8fafc""##), "흰 테두리");
            assert!(crate::graphics::picture(&dark, 60, (8, 16)).is_some(), "resvg 로 그려진다");
            let light = to_svg_themed(src, false).unwrap();
            assert!(!light.contains(TRANSPARENT_MARK) && light.contains(r##"fill="#ffffff""##), "라이트는 흰 바탕");
        }
    }

    #[test]
    fn returns_none_for_unsupported_or_empty_diagrams() {
        assert_eq!(to_svg("gantt\n  title 일정"), None);
        assert_eq!(to_svg("flowchart TD\n"), None);
        assert_eq!(to_svg(""), None);
    }
}
