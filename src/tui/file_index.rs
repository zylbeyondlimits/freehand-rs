use std::path::PathBuf;

pub async fn index_files(root: PathBuf, limit: usize) -> Vec<PathBuf> {
    tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        // Prune heavy vendor/build directories during traversal; globbing **/* would
        // still walk every file inside them before filtering.
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if out.len() >= limit {
                break;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let path = e.path();
                let name = e.file_name();
                let Ok(meta) = e.metadata() else {
                    continue;
                };
                if meta.is_dir() {
                    if !matches!(
                        name.to_str(),
                        Some("target" | "node_modules" | ".git" | ".freehand" | "dist" | "build")
                    ) {
                        stack.push(path);
                    }
                } else if meta.is_file()
                    && let Ok(rel) = path.strip_prefix(&root)
                {
                    out.push(rel.to_path_buf());
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
        out.sort();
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
