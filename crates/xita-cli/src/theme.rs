//! TUI 색. 터미널 자체 색(ANSI)을 그대로 따른다.
//!
/* 변경 전 정책: /theme 로 Catppuccin·Tokyo Night 등 테마를 골라 배경까지 칠했고 settings.toml `theme` 에 저장했다.
 * 변경 후 정책: 테마 선택을 없애고 늘 터미널 색을 쓴다 (배경을 칠하지 않는다). 저장돼 있던 `theme` 값은 읽지 않는다.
 * 변경 이유: 터미널 배경·창 테두리까지는 제어할 수 없어 칠한 배경이 터미널과 어울리지 않았다 (사용자 요청).
 * 영향 범위: TUI 색 전부, `/theme` 명령 제거. */

use ratatui::style::Color;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    /// None 이면 터미널 배경 그대로
    pub bg: Option<Color>,
    pub fg: Color,
    /// 흐린 글 (설명·테두리)
    pub muted: Color,
    /// 강조 (제목·커서·사용자 입력 표시)
    pub accent: Color,
    /// 선택된 줄의 글자색 (배경은 accent)
    pub sel_fg: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub orange: Color,
    pub blue: Color,
    pub magenta: Color,
    pub cyan: Color,
    /// 대화 기록에서 사용자 메시지 줄 배경 (배경을 글자색 쪽으로 조금 섞은 색)
    pub user_bg: Color,
}

pub const DEFAULT: Theme = Theme {
    bg: None,
    fg: Color::Reset,
    muted: Color::DarkGray,
    accent: Color::Cyan,
    sel_fg: Color::Black,
    red: Color::Red,
    green: Color::Green,
    yellow: Color::Yellow,
    orange: Color::LightRed,
    blue: Color::LightBlue,
    magenta: Color::Magenta,
    cyan: Color::Cyan,
    // 터미널 배경을 모르니 256색 회색. 사용자 글은 accent 색이라 밝은·어두운 터미널 모두 읽힌다
    user_bg: Color::Indexed(236),
};

/// 지금 색 (늘 터미널 색)
pub fn th() -> Theme {
    DEFAULT
}

/// effort 단계별 색 (낮을수록 차분, 높을수록 뜨겁게). 흐린 회색은 쓰지 않는다.
pub fn effort_color(t: &Theme, effort: &str) -> Color {
    match effort {
        "none" => t.blue,
        "low" => t.green,
        "medium" => t.yellow,
        "high" => t.orange,
        "xhigh" | "max" => t.red,
        "ultra" => t.magenta,
        _ => t.cyan,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_colors_are_never_muted() {
        let t = th();
        for e in ["none", "low", "medium", "high", "xhigh", "max", "ultra", "default"] {
            assert_ne!(effort_color(&t, e), t.muted, "{e}");
        }
    }
}
