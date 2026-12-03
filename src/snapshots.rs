use crate::fs_util;
use anyhow::Result;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Snapshots {
    pub root: PathBuf,
    pub repo: PathBuf,
    pub workdir: PathBuf,
    pub file: PathBuf,
}

pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

pub const EXCLUDES: &[&str] = &[
    ".git/",
    "target/",
    "node_modules/",
    "build/",
    "dist/",
    ".next/",
    "Pods/",
    "DerivedData/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".DS_Store",
];

impl Snapshots {
    pub fn new(session_root: &Path, workdir: &Path) -> Result<Self> {
        let workdir = workdir
            .canonicalize()
            .unwrap_or_else(|_| workdir.to_path_buf());
        if workdir == Path::new("/") || dirs::home_dir().is_some_and(|h| workdir == h) {
            anyhow::bail!(
                "snapshots are disabled when working directly in {}",
                workdir.display()
            );
        }
        let key = format!(
            "{}-{}",
            workdir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("workdir"),
            &fs_util::sha256_hex(workdir.to_string_lossy().as_bytes())[..16]
        );
        let repo = fs_util::freehand_home().join("snapshots").join(key);
        fs::create_dir_all(&repo)?;
        let file = session_root.join("snapshots.json");
        Ok(Self {
            root: session_root.to_path_buf(),
            repo,
            workdir,
            file,
        })
    }
    fn ensure(&self) -> Result<()> {
        if !self.repo.join("HEAD").exists() {
            for dir in ["objects/info", "objects/pack", "refs/heads", "refs/tags"] {
                fs::create_dir_all(self.repo.join(dir))?;
            }
            fs::write(
                self.repo.join("HEAD"),
                "ref: refs/heads/main
",
            )?;
            fs::write(
                self.repo.join("config"),
                "[core]
	bare = true
	fsmonitor = false
	quotePath = false
",
            )?;
        }
        Ok(())
    }
    fn large_file_excludes(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![self.workdir.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let path = entry.path();
                // symlink_metadata semantics: never descend through symlinked directories.
                let Ok(ftype) = entry.file_type() else {
                    continue;
                };
                let Ok(rel) = path.strip_prefix(&self.workdir) else {
                    continue;
                };
                let rels = rel.to_string_lossy().replace('\\', "/")
                    + if ftype.is_dir() { "/" } else { "" };
                if EXCLUDES.iter().any(|e| {
                    // Directory excludes match whole path components only, so build/
                    // never swallows build.rs or matching names at other depths.
                    (e.ends_with('/') && {
                        let name = e.trim_end_matches('/');
                        rel.components()
                            .any(|c| c.as_os_str().to_str() == Some(name))
                    }) || (!e.ends_with('/')
                        && glob::Pattern::new(e).ok().is_some_and(|p| p.matches(&rels)))
                }) {
                    continue;
                }
                if ftype.is_dir() {
                    stack.push(path);
                } else if entry
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() > MAX_FILE_BYTES)
                {
                    out.push(rels);
                }
            }
        }
        out
    }

    fn write_index(&self) -> Result<()> {
        let _guard = crate::fs_util::FileLock::lock(&self.repo.join("freehand.lock"))?;
        self.write_index_inner()
    }

    // The caller must hold freehand.lock; flock is per open-file-description, so a second
    // lock inside one process would deadlock against the caller's own.
    fn write_index_inner(&self) -> Result<()> {
        self.ensure()?;
        let mut args = vec![
            "--git-dir".into(),
            self.repo.to_string_lossy().into_owned(),
            "--work-tree".into(),
            self.workdir.to_string_lossy().into_owned(),
            "-c".into(),
            "core.fsmonitor=false".into(),
            "-c".into(),
            "core.quotePath=false".into(),
            "add".into(),
            "-A".into(),
            "--".into(),
            ".".into(),
        ];
        // git add has no --exclude option; exclusions are pathspecs and must follow `--`.
        for e in EXCLUDES {
            args.push(format!(":(exclude){e}"));
        }
        for e in self.large_file_excludes() {
            args.push(format!(":(exclude){e}"));
        }
        let out = Command::new("git")
            .args(&args)
            .current_dir(&self.workdir)
            .output()?;
        if !out.status.success() {
            anyhow::bail!(String::from_utf8_lossy(&out.stderr).to_string())
        }
        Ok(())
    }
    fn commit_current(&self, label: &str) -> Result<Option<String>> {
        let _guard = crate::fs_util::FileLock::lock(&self.repo.join("freehand.lock"))?;
        self.write_index_inner()?;
        let tree = Command::new("git")
            .args(["--git-dir", &self.repo.to_string_lossy(), "write-tree"])
            .output()?;
        if !tree.status.success() {
            return Ok(None);
        }
        let tree = String::from_utf8_lossy(&tree.stdout).trim().to_string();
        if tree.is_empty() {
            return Ok(None);
        }
        let head_tree = Command::new("git")
            .args([
                "--git-dir",
                &self.repo.to_string_lossy(),
                "rev-parse",
                "--verify",
                "HEAD^{tree}",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let parent_commit = Command::new("git")
            .args([
                "--git-dir",
                &self.repo.to_string_lossy(),
                "rev-parse",
                "--verify",
                "HEAD",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        if head_tree.as_deref() == Some(tree.as_str()) {
            return Ok(parent_commit);
        }
        let parent = Command::new("git")
            .args([
                "--git-dir",
                &self.repo.to_string_lossy(),
                "rev-parse",
                "--verify",
                "HEAD",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let mut args = vec![
            "--git-dir".into(),
            self.repo.to_string_lossy().into_owned(),
            "commit-tree".into(),
            tree,
        ];
        if let Some(p) = &parent {
            args.push("-p".into());
            args.push(p.clone())
        }
        args.extend(["-m".into(), label.into()]);
        let out = Command::new("git")
            .args(&args)
            .env("GIT_AUTHOR_NAME", "freehand")
            .env("GIT_AUTHOR_EMAIL", "freehand@localhost")
            .env("GIT_COMMITTER_NAME", "freehand")
            .env("GIT_COMMITTER_EMAIL", "freehand@localhost")
            .output()?;
        if !out.status.success() {
            return Ok(None);
        }
        let commit = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let _ = Command::new("git")
            .args([
                "--git-dir",
                &self.repo.to_string_lossy(),
                "update-ref",
                "HEAD",
                &commit,
            ])
            .output();
        Ok(Some(commit))
    }

    pub fn snapshot(&self, label: &str) -> Result<Option<String>> {
        let Some(commit) = self.commit_current(label)? else {
            return Ok(None);
        };
        let mut entries = fs_util::read_json(&self.file)?.unwrap_or_else(|| json!([]));
        if !entries.is_array() {
            entries = json!([])
        }
        let duplicate = entries
            .as_array()
            .and_then(|a| a.last())
            .and_then(|e| e.get("commit"))
            .and_then(Value::as_str)
            == Some(commit.as_str());
        if !duplicate {
            entries.as_array_mut().unwrap().push(json!({"commit":commit,"label":label,"time":chrono::Utc::now().to_rfc3339(),"owner":self.root.file_name().and_then(|n|n.to_str()).unwrap_or("")}));
            fs_util::atomic_write_json(&self.file, &entries)?;
        }
        Ok(Some(commit))
    }

    pub fn finish(&self, end: Option<String>) -> Result<()> {
        let end = match end {
            Some(e) => e,
            None => match self.commit_current("finish")? {
                Some(c) => c,
                None => return Ok(()),
            },
        };
        if let Some(mut entries) = fs_util::read_json(&self.file)?
            && let Some(last) = entries.as_array_mut().and_then(|a| a.last_mut())
        {
            last["end"] = json!(end);
            last["end_time"] = json!(chrono::Utc::now().to_rfc3339());
            fs_util::atomic_write_json(&self.file, &entries)?;
        }
        Ok(())
    }
    pub fn diff(&self) -> Result<String> {
        let entries = fs_util::read_json(&self.file)?.unwrap_or_else(|| json!([]));
        let Some(first) = entries
            .as_array()
            .and_then(|a| a.first())
            .and_then(|e| e.get("commit"))
            .and_then(Value::as_str)
        else {
            return Ok(String::new());
        };
        self.write_index()?;
        let out = Command::new("git")
            .args([
                "--git-dir",
                &self.repo.to_string_lossy(),
                "--work-tree",
                &self.workdir.to_string_lossy(),
                "diff",
                first,
                "--",
            ])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
    fn name_status(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
        let out = Command::new("git")
            .args([
                "--git-dir",
                &self.repo.to_string_lossy(),
                "diff",
                "--name-status",
                "--no-renames",
                "-z",
                from,
                to,
            ])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(String::from_utf8_lossy(&out.stderr).to_string());
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let parts: Vec<&str> = text.split('\0').filter(|p| !p.is_empty()).collect();
        Ok(parts
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| (c[0].to_string(), c[1].to_string()))
            .collect())
    }

    pub fn changes_since(&self, commit: &str) -> Result<Vec<(String, String)>> {
        let Some(now) = self.commit_current("now")? else {
            return Ok(Vec::new());
        };
        self.name_status(commit, &now)
    }

    fn restore_changes(&self, commit: &str, changes: &[(String, String)]) -> Result<()> {
        for (status, path) in changes {
            let target = self.workdir.join(path);
            if status == "A" {
                if target.is_dir() && !target.is_symlink() {
                    let _ = fs::remove_dir_all(&target);
                } else {
                    let _ = fs::remove_file(&target);
                }
                let mut parent = target.parent().map(Path::to_path_buf);
                while let Some(p) = parent {
                    if p == self.workdir
                        || !p.is_dir()
                        || fs::read_dir(&p).is_ok_and(|mut r| r.next().is_some())
                    {
                        break;
                    }
                    let _ = fs::remove_dir(&p);
                    parent = p.parent().map(Path::to_path_buf);
                }
            } else {
                let out = Command::new("git")
                    .args([
                        "--git-dir",
                        &self.repo.to_string_lossy(),
                        "--work-tree",
                        &self.workdir.to_string_lossy(),
                        "checkout",
                        commit,
                        "--",
                        path,
                    ])
                    .output()?;
                if !out.status.success() {
                    anyhow::bail!(String::from_utf8_lossy(&out.stderr).to_string());
                }
            }
        }
        Ok(())
    }

    pub fn changes_between(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
        self.name_status(from, to)
    }

    /// Restore files owned by the turns after `commit`, refusing to touch a file that was also changed outside
    /// those owned turn intervals. Entries up to the checkpoint are retained; the checkpoint and later entries are
    /// removed only after restoration succeeds.
    pub fn rewind_to(&self, commit: &str) -> Result<Vec<String>> {
        let entries = fs_util::read_json(&self.file)?.unwrap_or_else(|| json!([]));
        let Some(arr) = entries.as_array() else {
            anyhow::bail!("snapshots.json is not an array");
        };
        let Some(pos) = arr
            .iter()
            .position(|e| e.get("commit").and_then(Value::as_str) == Some(commit))
        else {
            anyhow::bail!("snapshot checkpoint is not recorded in this session");
        };
        let Some(now) = self.commit_current("before rewind")? else {
            return Ok(Vec::new());
        };
        let mut owned = std::collections::HashSet::new();
        let mut external = std::collections::HashSet::new();
        let mut previous_end: Option<String> = None;
        for entry in &arr[pos..] {
            let Some(start) = entry.get("commit").and_then(Value::as_str) else {
                continue;
            };
            if let Some(end) = entry.get("end").and_then(Value::as_str) {
                for (_, path) in self.name_status(start, end)? {
                    owned.insert(path);
                }
                if let Some(prev) = previous_end.take() {
                    for (_, path) in self.name_status(&prev, start)? {
                        external.insert(path);
                    }
                }
                previous_end = Some(end.to_string());
            } else {
                anyhow::bail!(
                    "a later checkpoint has no end boundary, so file ownership cannot be verified"
                );
            }
        }
        if let Some(prev) = previous_end {
            for (_, path) in self.name_status(&prev, &now)? {
                external.insert(path);
            }
        }
        let conflict: Vec<String> = owned.intersection(&external).cloned().collect();
        if !conflict.is_empty() {
            anyhow::bail!(
                "these files changed outside the rewound turns; nothing was restored: {}",
                conflict.join(", ")
            );
        }
        let mut changes = self.name_status(commit, &now)?;
        changes.retain(|(_, path)| owned.contains(path));
        self.restore_changes(commit, &changes)?;
        let mut entries = entries;
        if let Some(a) = entries.as_array_mut() {
            a.truncate(pos);
        }
        fs_util::atomic_write_json(&self.file, &entries)?;
        Ok(changes.into_iter().map(|(_, path)| path).collect())
    }

    pub fn undo(&self) -> Result<bool> {
        let entries = fs_util::read_json(&self.file)?.unwrap_or_else(|| json!([]));
        let Some(arr) = entries.as_array() else {
            return Ok(false);
        };
        let Some(last) = arr.last() else {
            return Ok(false);
        };
        let Some(commit) = last
            .get("commit")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Ok(false);
        };
        let Some(now) = self.commit_current("before undo")? else {
            return Ok(false);
        };
        let mut changes = self.name_status(&commit, &now)?;
        if let Some(end_commit) = last.get("end").and_then(Value::as_str) {
            let owned: std::collections::HashSet<String> = self
                .name_status(&commit, end_commit)?
                .into_iter()
                .map(|(_, p)| p)
                .collect();
            let after: std::collections::HashSet<String> = self
                .name_status(end_commit, &now)?
                .into_iter()
                .map(|(_, p)| p)
                .collect();
            let conflict: Vec<String> = owned.intersection(&after).cloned().collect();
            if !conflict.is_empty() {
                anyhow::bail!(
                    "these files changed after the turn ended; nothing was restored: {}",
                    conflict.join(", ")
                );
            }
            changes.retain(|(_, p)| owned.contains(p));
        }
        self.restore_changes(&commit, &changes)?;
        let mut entries = entries;
        if let Some(a) = entries.as_array_mut() {
            a.pop();
        }
        fs_util::atomic_write_json(&self.file, &entries)?;
        Ok(true)
    }
}

pub fn set_last_message_id(root: &Path, message_id: &str) -> Result<()> {
    let file = root.join("snapshots.json");
    if let Some(mut entries) = fs_util::read_json(&file)?
        && let Some(last) = entries.as_array_mut().and_then(|a| a.last_mut())
    {
        last["message_id"] = json!(message_id);
        fs_util::atomic_write_json(&file, &entries)?;
    }
    Ok(())
}

pub fn entries(root: &Path) -> Vec<Value> {
    fs_util::read_json(&root.join("snapshots.json"))
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

pub fn truncate_from(root: &Path, commit: &str) -> Result<()> {
    let file = root.join("snapshots.json");
    if let Some(mut entries) = fs_util::read_json(&file)?
        && let Some(arr) = entries.as_array_mut()
        && let Some(pos) = arr
            .iter()
            .position(|e| e.get("commit").and_then(Value::as_str) == Some(commit))
    {
        arr.truncate(pos);
        fs_util::atomic_write_json(&file, &entries)?;
    }
    Ok(())
}

pub fn finish_for(root: &Path) -> Result<()> {
    let cfg = crate::session::load_config(root)?;
    let workdir = cfg
        .get("workdir")
        .and_then(Value::as_str)
        .unwrap_or(".")
        .to_string();
    let snapshots = Snapshots::new(root, Path::new(&workdir))?;
    snapshots.finish(None)?;
    if let Some(last) = entries(root).last().cloned()
        && let (Some(end), Some(message_id)) = (
            last.get("end").and_then(Value::as_str),
            last.get("message_id").and_then(Value::as_str),
        )
    {
        let _ = crate::session::update_message(root, message_id, "end", json!(end));
    }
    Ok(())
}
