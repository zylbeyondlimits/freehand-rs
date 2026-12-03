use super::palette::{self, Palette};

/// Never block on OSC replies: COLORFGBG and the macOS appearance default are enough for a
/// first paint. `/theme auto|dark|light` repaints live from the same entry points.
pub fn detect_nonblocking() -> Palette {
    let setting = crate::config::load_settings()
        .get("theme")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    forza(&setting)
}

pub fn forza(setting: &Option<String>) -> Palette {
    match setting.as_deref() {
        Some("light") => return palette::light(),
        Some("dark") => return palette::dark(),
        _ => {}
    }
    if detect_dark() {
        palette::dark()
    } else {
        palette::light()
    }
}

fn detect_dark() -> bool {
    std::env::var("COLORFGBG")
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
        .unwrap_or(true)
}
