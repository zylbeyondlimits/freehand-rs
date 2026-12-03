use anyhow::Result;
use base64::Engine;
use serde_json::Value;
use std::process::Stdio;

pub async fn copy_text(text: &str) -> Result<()> {
    use std::io::Write as _;
    fn osc52(text: &str) -> Result<()> {
        if text.len() <= 100_000 {
            let b64 = base64::engine::general_purpose::STANDARD.encode(text);
            print!("\x1b]52;c;{b64}\x07");
            let _ = std::io::stdout().flush();
        }
        Ok(())
    }
    let spawned = tokio::process::Command::new("pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        // Without pbcopy (Linux, stripped macOS images) the terminal's own OSC 52
        // clipboard is the only remaining channel.
        Err(_) => return osc52(text),
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(text.as_bytes()).await?;
    }
    let status = child.wait().await?;
    if !status.success() {
        // OSC52 fallback, capped because many terminals enforce small paste buffers.
        if text.len() <= 100_000 {
            let b64 = base64::engine::general_purpose::STANDARD.encode(text);
            print!("\x1b]52;c;{b64}\x07");
        }
    }
    Ok(())
}

pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn read_capped(path: &std::path::Path, max_bytes: usize) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() as usize > max_bytes {
        return None;
    }
    std::fs::read(path).ok()
}

/// Read a macOS clipboard image as PNG/JPEG bytes without exposing the bytes to shell expansion. Finder file URLs
/// are accepted when they name an existing image; TIFF is converted through sips and sips must succeed.
pub fn paste_image(max_bytes: usize) -> Result<Option<(String, Vec<u8>)>> {
    if std::env::consts::OS != "macos" {
        return Ok(None);
    }
    let tmp = tempfile::tempdir()?;
    for (class, name) in [
        ("PNGf", "clip.png"),
        ("JPEG", "clip.jpg"),
        ("TIFF", "clip.tiff"),
    ] {
        let path = tmp.path().join(name);
        let escaped = path
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!(
            "set f to (open for access POSIX file \"{}\" with write permission)\ntry\nwrite (the clipboard as «class {}») to f\nend try\nclose access f",
            escaped, class
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let mut read_path = path.clone();
        if class == "TIFF" && path.exists() {
            let png = tmp.path().join("converted.png");
            let status = std::process::Command::new("sips")
                .args(["-s", "format", "png"])
                .arg(&path)
                .arg("--out")
                .arg(&png)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            if !status.success() {
                continue;
            }
            read_path = png;
        }
        if let Some(bytes) = read_capped(&read_path, max_bytes)
            && let Some(mime) = image_mime(&bytes)
        {
            return Ok(Some((mime.to_string(), bytes)));
        }
    }
    // Finder copies expose a file URL rather than image data.
    let script = r#"try
set f to the clipboard as «class furl»
return POSIX path of f
on error
return ""
end try"#;
    let out = std::process::Command::new("osascript")
        .args(["-e", script])
        .output()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !name.is_empty() {
        let path = std::path::PathBuf::from(name);
        let lower = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ["png", "jpg", "jpeg", "gif", "webp"].contains(&lower.as_str())
            && let Some(bytes) = read_capped(&path, max_bytes)
            && let Some(mime) = image_mime(&bytes)
        {
            return Ok(Some((mime.to_string(), bytes)));
        }
    }
    Ok(None)
}

pub fn image_part(mime: &str, bytes: &[u8]) -> Value {
    serde_json::json!({"type":"input_image","image_url":format!("data:{};base64,{}",mime,base64::engine::general_purpose::STANDARD.encode(bytes))})
}
