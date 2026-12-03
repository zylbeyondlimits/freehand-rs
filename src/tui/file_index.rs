use std::path::PathBuf;

pub async fn index_files(root: PathBuf, limit: usize) -> Vec<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for p in glob::glob(&root.join("**/*").to_string_lossy())
            .into_iter()
            .flatten()
            .flatten()
        {
            if out.len() >= limit {
                break;
            }
            if p.is_file()
                && !p.components().any(|c| {
                    matches!(
                        c.as_os_str().to_str(),
                        Some("target" | "node_modules" | ".git")
                    )
                })
            {
                out.push(p)
            }
        }
        out
    })
    .await
    .unwrap_or_default()
}

pub fn complete_at(input: &str, files: &[PathBuf]) -> Vec<String> {
    let Some(pos) = input.rfind('@') else {
        return Vec::new();
    };
    let q = &input[pos + 1..];
    if q.contains(char::is_whitespace) {
        return Vec::new();
    }
    files
        .iter()
        .filter_map(|p| p.to_str())
        .filter(|p| p.contains(q))
        .take(20)
        .map(str::to_string)
        .collect()
}
