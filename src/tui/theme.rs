use ratatui::style::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub kind: ThemeKind,
    pub foreground: Color,
    pub background: Color,
    pub accent: Color,
    pub muted: Color,
}

pub fn detect_nonblocking() -> Theme {
    // Never block on OSC replies: COLORFGBG and macOS Terminal defaults are enough for a first paint. A UI may
    // asynchronously refine this later, but keystrokes are never consumed while probing.
    let dark = std::env::var("COLORFGBG")
        .ok()
        .and_then(|v| v.rsplit(';').next().map(str::to_string))
        .and_then(|v| v.parse::<u8>().ok())
        .map(|bg| bg < 8)
        .or_else(|| {
            if std::env::consts::OS != "macos" {
                return None;
            }
            std::process::Command::new("defaults")
                .args(["read", "-g", "AppleInterfaceStyle"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .eq_ignore_ascii_case("dark")
                })
        })
        .unwrap_or(true);
    if dark {
        Theme {
            kind: ThemeKind::Dark,
            foreground: Color::White,
            background: Color::Black,
            accent: Color::Cyan,
            muted: Color::DarkGray,
        }
    } else {
        Theme {
            kind: ThemeKind::Light,
            foreground: Color::Black,
            background: Color::White,
            accent: Color::Blue,
            muted: Color::Gray,
        }
    }
}
