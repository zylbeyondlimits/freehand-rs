use anyhow::Result;
use base64::Engine;
use serde_json::Value;
use std::process::Stdio;

pub async fn copy_text(text: &str) -> Result<()> {
    let mut child = tokio::process::Command::new("pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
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

pub fn paste_image(max_bytes: usize) -> Result<Option<(String, Vec<u8>)>> {
    if std::env::consts::OS != "macos" {
        return Ok(None);
    }
    let script = r#"set theTypes to {"public.png", "public.tiff", "public.jpeg"}
repeat with t in theTypes
  try
    set d to the clipboard as (t as class)
    return POSIX path of d
  end try
end repeat
return """#;
    let out = std::process::Command::new("osascript")
        .args(["-e", script])
        .output()?;
    if !out.status.success() {
        return Ok(None);
    }
    // The AppleScript clipboard-as-data path is not directly useful for binary content. Use pngpaste-like conversion
    // through sips only when a Finder file URL is exposed by common clipboard utilities.
    if let Ok(img) = std::process::Command::new("sh")
        .args([
            "-lc",
            "command -v pngpaste >/dev/null && pngpaste - 2>/dev/null || true",
        ])
        .output()
        && img.status.success()
        && !img.stdout.is_empty()
        && img.stdout.len() <= max_bytes
    {
        return Ok(Some(("image/png".into(), img.stdout)));
    }
    Ok(None)
}

pub fn image_part(mime: &str, bytes: &[u8]) -> Value {
    serde_json::json!({"type":"input_image","image_url":format!("data:{};base64,{}",mime,base64::engine::general_purpose::STANDARD.encode(bytes))})
}
