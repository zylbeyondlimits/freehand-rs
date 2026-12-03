use freehand::{bash, compaction, config, fs_util, transcript::Transcript};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;

#[test]
fn atomic_json_roundtrip_preserves_exact_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let value = json!({"known":1,"unknown":{"x":[1,2,3]}});
    let raw = fs_util::atomic_write_json(&path, &value).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), raw);
    let read: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(read, value);
}

#[test]
fn malformed_edit_restores_valid_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let mut t = Transcript::new(dir.path());
    t.items.push(json!({"role":"user","content":"hello"}));
    t.save(true).unwrap();
    std::fs::write(&t.path, b"not json").unwrap();
    let edit = t.load_if_edited().unwrap().unwrap();
    assert!(edit.error.is_some());
    let raw = std::fs::read(&t.path).unwrap();
    assert!(Transcript::parse_items(&raw).is_ok());
    assert_eq!(t.items.len(), 1);
}

#[test]
fn bare_array_and_missing_last_good_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("transcript.json"),
        r#"[{"role":"user","content":"x"}]"#,
    )
    .unwrap();
    let mut t = Transcript::new(dir.path());
    assert!(t.load_initial().unwrap());
    assert_eq!(t.items.len(), 1);
    assert!(t.last_good_items().is_none());
}

#[test]
fn cjk_aware_estimate_is_larger_for_cjk() {
    let ascii = compaction::estimate(&json!("abcd"));
    let cjk = compaction::estimate(&json!(
        "\u{4f60}\u{597d}\u{4e16}\u{754c}\u{6d4b}\u{8bd5}\u{5b57}\u{7b26}"
    ));
    assert_eq!(ascii, 1);
    assert!(cjk >= 6);
}

#[test]
fn strict_timeout_type_rejects_bool() {
    let cfg = json!({"bash_timeout_s":120});
    let root = tempfile::tempdir().unwrap();
    let agent_cfg = config::merge_defaults(&cfg);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let agent = freehand::agent::Agent::new(
            root.path(),
            agent_cfg,
            false,
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap();
        let call = json!({"arguments":r#"{"command":"true","timeout_s":true}"#});
        assert!(agent.validate_call_for_test(&call).is_err());
    });
}

#[test]
fn bash_does_not_hang_on_background_child() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let started = std::time::Instant::now();
    let r = bash::execute(
        "(sleep 30 >/dev/null 2>&1 &) ; echo done",
        5,
        dir.path(),
        &out,
        HashMap::new(),
        None,
    )
    .unwrap();
    assert_eq!(r.exit_code, 0);
    assert!(r.output.contains("done"));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn bash_timeout_kills_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let out = dir.path().join("out.txt");
    let cmd = format!(
        "bash -c 'trap \"\" TERM; echo $$ > {}; sleep 30' & sleep 30",
        marker.display()
    );
    let r = bash::execute(&cmd, 1, dir.path(), &out, HashMap::new(), None).unwrap();
    assert!(r.killed);
    std::thread::sleep(Duration::from_millis(1200));
    // The process group is dead, so a child that survived only because of a TERM trap cannot keep running.
    assert!(marker.exists());
    let pid = std::fs::read_to_string(&marker).unwrap().trim().to_string();
    let status = std::process::Command::new("kill")
        .args(["-0", &pid])
        .status()
        .unwrap();
    assert!(!status.success());
}

#[test]
fn missing_workdir_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    assert!(
        bash::execute(
            "true",
            1,
            &dir.path().join("missing"),
            &out,
            HashMap::new(),
            None
        )
        .is_err()
    );
}

#[serial_test::serial]
#[test]
#[serial_test::serial]
fn snapshots_exclude_build_directories_and_reuse_unchanged_commit() {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let session = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(work.path().join("target")).unwrap();
    std::fs::write(work.path().join("target/generated.o"), b"binary").unwrap();
    std::fs::write(work.path().join("src.txt"), b"source").unwrap();
    std::fs::write(work.path().join("large.bin"), vec![0u8; 1024 * 1024 + 1]).unwrap();
    std::fs::create_dir_all(work.path().join("node_modules")).unwrap();
    std::fs::write(work.path().join("node_modules/lib.js"), b"x").unwrap();
    let snap = freehand::snapshots::Snapshots::new(session.path(), work.path()).unwrap();
    let first = snap.snapshot("test").unwrap().unwrap();
    let diff = snap.diff().unwrap();
    assert!(!diff.contains("generated.o"), "{diff}");
    let second = snap.snapshot("test2").unwrap().unwrap();
    assert_eq!(first, second);
    let tree = std::process::Command::new("git")
        .args([
            "--git-dir",
            snap.repo.to_str().unwrap(),
            "ls-tree",
            "-r",
            "--name-only",
            "HEAD",
        ])
        .output()
        .unwrap();
    let names = String::from_utf8_lossy(&tree.stdout);
    assert!(names.contains("src.txt"));
    assert!(!names.contains("large.bin"));
    assert!(!names.contains("node_modules/lib.js"));
}

#[test]
fn bash_caps_unbounded_output_file() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let env = std::env::vars().collect();
    let result =
        freehand::bash::execute("yes x | tr -d '\\n'", 30, dir.path(), &out, env, None).unwrap();
    assert!(result.killed);
    assert!(
        std::fs::metadata(&out).unwrap().len()
            <= freehand::bash::MAX_CAPTURE_BYTES as u64 + 1024 * 1024
    );
}

#[test]
fn default_environment_filter_removes_key_secret_token() {
    let env = std::collections::HashMap::from([
        ("OPENAI_API_KEY".to_string(), "x".to_string()),
        ("NORMAL_VAR".to_string(), "y".to_string()),
    ]);
    let filtered = freehand::bash::filter_env(&env, Some(&serde_json::json!({"inherit":"all"})));
    assert!(!filtered.contains_key("OPENAI_API_KEY"));
    assert_eq!(filtered.get("NORMAL_VAR").map(String::as_str), Some("y"));
}

#[test]
fn completed_edited_turn_becomes_last_good() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".state")).unwrap();
    let mut t = freehand::transcript::Transcript::new(root.path());
    t.items
        .push(serde_json::json!({"role":"user","content":"accepted"}));
    t.save(true).unwrap();
    t.edited_pending = true;
    t.items
        .push(serde_json::json!({"role":"assistant","content":"done"}));
    // While an edit is unvalidated, even a good save must not overwrite the rollback baseline.
    t.save(true).unwrap();
    assert_eq!(t.last_good_items().unwrap().len(), 1);
    assert!(t.edited_pending);
    // Once the API accepts the turn the pending flag clears and the next save becomes last_good.
    t.edited_pending = false;
    t.save(true).unwrap();
    let good = t.last_good_items().unwrap();
    assert_eq!(good.len(), 2);
}

#[test]
fn hooks_capture_large_output_without_deadlock_and_pre_bash_blocks() {
    let work = tempfile::tempdir().unwrap();
    let cfg = serde_json::json!({"hooks":{"pre_bash":[{"command":"python3 -c 'import sys; sys.stdout.write(\"x\"*2000000); sys.exit(3)'","timeout_s":5}],"post_bash":["echo ok"]}});
    let hooks = freehand::hooks::HookRunner::from_config(&cfg, work.path().to_path_buf());
    let result = hooks.run("pre_bash", serde_json::json!({"command":"true"}), None);
    assert!(result.blocked);
    let post = hooks.run("post_bash", serde_json::json!({"command":"true"}), None);
    assert!(!post.blocked);
    assert!(post.outputs.iter().any(|o| o.contains("ok")));
}

#[tokio::test]
async fn at_file_index_is_bounded_and_completes_paths() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("src")).unwrap();
    std::fs::write(root.path().join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::create_dir_all(root.path().join("node_modules")).unwrap();
    std::fs::write(root.path().join("node_modules/x.js"), "x").unwrap();
    let files = freehand::tui::file_index::index_files(root.path().to_path_buf(), 100).await;
    assert!(files.iter().any(|p| p.ends_with("src/main.rs")));
    assert!(!files.iter().any(|p| p.ends_with("node_modules/x.js")));
    let matches = freehand::tui::file_index::complete_at("look at @main", &files);
    assert!(!matches.is_empty());
}

#[test]
fn custom_commands_expand_unicode_whitespace_arguments() {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(cwd.path().join(".freehand/commands")).unwrap();
    std::fs::write(
        cwd.path().join(".freehand/commands/review.md"),
        "description: review\n---\nReview $ARGUMENTS carefully",
    )
    .unwrap();
    let expanded =
        freehand::commands::expand_custom("/review\t src/main.rs\n第二行", cwd.path()).unwrap();
    assert!(expanded.contains("Review src/main.rs\n第二行 carefully"));
    let (name, args) = freehand::commands::split_unicode("/copy  code\u{3000}2");
    assert_eq!(name, "/copy");
    assert_eq!(args, "code\u{3000}2");
}

#[test]
fn export_preserves_provider_native_images_and_stores_capped_files() {
    let root = tempfile::tempdir().unwrap();
    let png = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        b"\x89PNG\r\n\x1a\nabc",
    );
    let items = vec![
        serde_json::json!({"type":"message","role":"user","content":[{"type":"input_text","text":"look"},{"type":"input_image","image_url":format!("data:image/png;base64,{png}")}]}),
    ];
    let html = freehand::export::html(&items, "t");
    assert!(html.contains("data:image/png;base64,"));
    let stored = freehand::export::store_image(root.path(), "image/png", b"abc").unwrap();
    assert_eq!(std::fs::read(stored).unwrap(), b"abc");
}

#[serial_test::serial]
#[test]
#[serial_test::serial]
fn undo_restores_modified_and_added_files_and_drops_checkpoint() {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let session = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("file.txt"), "before").unwrap();
    let snap = freehand::snapshots::Snapshots::new(session.path(), work.path()).unwrap();
    snap.snapshot("before turn").unwrap();
    std::fs::write(work.path().join("file.txt"), "after").unwrap();
    std::fs::write(work.path().join("added.txt"), "new").unwrap();
    snap.finish(None).unwrap();
    assert!(snap.undo().unwrap());
    assert_eq!(
        std::fs::read_to_string(work.path().join("file.txt")).unwrap(),
        "before"
    );
    assert!(!work.path().join("added.txt").exists());
    let entries = freehand::fs_util::read_json(&session.path().join("snapshots.json"))
        .unwrap()
        .unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 0);
}

#[test]
fn calltrace_memoizes_exact_serialized_item_hashes_across_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("session");
    std::fs::create_dir_all(&root).unwrap();
    let mut trace = freehand::calltrace::CallTrace::new(&root).unwrap().unwrap();
    let large = "x".repeat(1024 * 1024);
    let body = json!({"model":"test","input":[{"role":"user","content":large}],"stream":true});
    trace.record_request(&body, "input", 1, None).unwrap();
    let first = trace.hash_computations();
    assert_eq!(
        first, 2,
        "one item plus the request frame are hashed initially"
    );
    trace.record_request(&body, "input", 1, None).unwrap();
    assert_eq!(
        trace.hash_computations(),
        first,
        "unchanged prefix items must not be hashed again"
    );
}

#[test]
fn calltrace_startup_ignores_truncated_json_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("session");
    std::fs::create_dir_all(&root).unwrap();
    let trace_dir = root.parent().unwrap().join(".session.trace");
    std::fs::create_dir_all(&trace_dir).unwrap();
    std::fs::write(
        trace_dir.join("requests.jsonl"),
        "{\"kind\":\"request\",\"n\":1\n{\"kind\":\"note\"}\n",
    )
    .unwrap();
    std::fs::write(trace_dir.join("blobs.jsonl"), "{\"h\":\"abc\",\"v\":1\n").unwrap();
    let trace = freehand::calltrace::CallTrace::new(&root).unwrap().unwrap();
    assert_eq!(
        trace.request_n, 0,
        "truncated request lines are not trusted as complete requests"
    );
}

#[test]
fn compaction_estimates_cjk_text_more_densely_than_ascii() {
    let ascii = json!("a".repeat(400));
    let cjk = json!("\u{4e2d}".repeat(400));
    let ascii_tokens = freehand::compaction::estimate(&ascii);
    let cjk_tokens = freehand::compaction::estimate(&cjk);
    assert_eq!(ascii_tokens, 100);
    assert!(
        (250..=290).contains(&cjk_tokens),
        "cjk estimate was {cjk_tokens}"
    );
}

#[test]
fn compaction_handles_missing_and_null_tool_call_ids() {
    let items = vec![
        json!({"type":"function_call","name":"bash","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":null,"output":"done"}),
        json!({"role":"user","content":"next"}),
    ];
    let (calls, results) = freehand::compaction::calls_and_results(&items[0]);
    assert!(calls.is_empty() && results.is_empty());
    assert_eq!(freehand::compaction::choose_split(&items, 1000), 2);
}

#[test]
fn bash_tail_reader_reads_only_bounded_suffix_losslessly() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("out.txt");
    let mut expected = String::from("$ printf x\n");
    expected.push_str(&"a".repeat(100_000));
    expected.push_str("tail-end");
    std::fs::write(&path, &expected).unwrap();
    let tail = freehand::bash::read_tail_bounded(&path, 64 * 1024).unwrap();
    assert!(tail.len() <= 64 * 1024 + 8);
    assert!(tail.ends_with("tail-end"));
    assert!(!tail.starts_with("$ printf"));
    assert!(freehand::bash::read_tail_bounded(&tmp.path().join("missing"), 1024).is_err());
}

#[test]
fn export_reads_full_output_files_with_a_hard_size_cap() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("t001_c1.txt");
    let mut output = String::from("$ seq 1 100000\n");
    output.push_str(&"x".repeat(200_000));
    output.push_str("final-output-line");
    std::fs::write(&path, output).unwrap();
    let item = json!({"type":"function_call_output","output":format!("prefix …[1 chars truncated; full output: {}]… suffix", path.display())});
    let messages = freehand::export::collect(&[item]);
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0].text.len() < 70_000,
        "export read {} bytes",
        messages[0].text.len()
    );
    assert!(messages[0].text.ends_with("final-output-line"));
    assert!(freehand::export::bash_output_capped(&tmp.path().join("missing")).is_err());
}

#[test]
fn scrollback_virtualizes_and_caches_wrapping_by_block_and_width() {
    let mut scroll = freehand::tui::scrollback::Scrollback::new(200);
    for i in 0..100 {
        scroll.push_text(format!("block {i} {}", "word ".repeat(40)));
    }
    let first = scroll.visible_lines(40, 6);
    assert!(!first.is_empty());
    let initial = scroll.render_computations();
    assert!(
        initial < 8,
        "viewport rendered {initial} blocks instead of only visible blocks"
    );
    let before = scroll.render_computations();
    let _ = scroll.visible_lines(40, 6);
    assert_eq!(
        scroll.render_computations(),
        before,
        "same block+width must be cached"
    );
    let _ = scroll.visible_lines(79, 6);
    let after_resize = scroll.render_computations();
    assert!(
        after_resize - before < 8,
        "resize reflowed {} blocks rather than only visible ones",
        after_resize - before
    );
    assert!(scroll.cache_entries() <= 768);
}

#[test]
fn scrollback_is_memory_bounded_and_copy_preserves_indentation() {
    let mut scroll = freehand::tui::scrollback::Scrollback::new(3);
    scroll.push_text("  indented first");
    for i in 0..8 {
        scroll.push_text(format!("line {i}"));
    }
    assert_eq!(scroll.block_count(), 3);
    assert!(!scroll.copy_text().contains("indented first"));
    let mut one = freehand::tui::scrollback::Scrollback::new(10);
    one.push_text("  indented\n\tTabbed");
    assert_eq!(one.copy_text(), "  indented\n\tTabbed");
}

#[test]
fn picker_filters_navigates_and_accepts_pasted_queries() {
    let mut picker = freehand::tui::picker::Picker::new(
        "Test",
        vec![
            ("alpha".to_string(), "first".to_string()),
            ("beta".to_string(), "second".to_string()),
            ("alphabet".to_string(), "third".to_string()),
        ],
    );
    picker.move_down();
    assert_eq!(picker.choose().as_deref(), Some("beta"));
    picker.insert_query("alpha");
    assert_eq!(picker.filtered().len(), 2);
    assert_eq!(picker.choose().as_deref(), Some("alpha"));
    picker.move_down();
    assert_eq!(picker.choose().as_deref(), Some("alphabet"));
    picker.backspace();
    picker.insert_query("beta\npasted");
    assert!(
        picker.filtered().is_empty(),
        "pasted text is treated as filter input without submitting"
    );
}

fn flattened(lines: &[ratatui::text::Line<'static>]) -> String {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn markdown_preserves_nested_fences_tables_and_multiparagraph_lists() {
    let md = "before\n\n````rust\nfn outer() {\n```\ninner fence stays literal\n```\n}\n````\n\n| Name | Value |\n|-----|------:|\n| alpha | 1 |\n\n- first paragraph\n\n  second paragraph\n\n  - nested item\n";
    let lines = freehand::tui::markdown::render_markdown(md, 100);
    let flat = flattened(&lines);
    assert!(flat.contains("fn outer() {"), "{flat}");
    assert!(
        flat.contains("```\ninner fence stays literal\n```"),
        "nested fence was not preserved: {flat}"
    );
    assert!(
        flat.contains("Name") && flat.contains("alpha") && flat.contains('|'),
        "table missing: {flat}"
    );
    assert!(flat.contains("• first paragraph"), "list missing: {flat}");
    assert!(
        flat.contains("  second paragraph"),
        "multi-paragraph list indentation missing: {flat}"
    );
    assert!(flat.contains("nested item"), "nested list missing: {flat}");
    let code_line = lines
        .iter()
        .find(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .contains("fn outer")
        })
        .unwrap();
    assert!(
        code_line.spans.len() > 1,
        "syntect did not produce highlighted spans"
    );
}

#[test]
fn rewind_conversation_uses_stable_item_hash_not_message_position() {
    let root = tempfile::tempdir().unwrap();
    let first = json!({"role":"user","content":[{"type":"input_text","text":"first"}]});
    let second = json!({"role":"user","content":[{"type":"input_text","text":"second"}]});
    let mut transcript = freehand::transcript::Transcript::new(root.path());
    transcript.items = vec![
        first.clone(),
        second.clone(),
        json!({"role":"assistant","content":"answer"}),
    ];
    transcript.save(true).unwrap();
    let second_sha =
        freehand::fs_util::sha256_hex(serde_json::to_string(&second).unwrap().as_bytes());
    freehand::session::append_message(root.path(), json!({"kind":"user","text":"first","items":0}))
        .unwrap();
    let id = freehand::session::append_message(
        root.path(),
        json!({"kind":"user","text":"second","items":99,"item_sha":second_sha}),
    )
    .unwrap();
    let text = freehand::session::rewind_conversation(root.path(), &id).unwrap();
    assert_eq!(text, "second");
    assert_eq!(
        transcript.items.len(),
        3,
        "test setup keeps original in-memory transcript"
    );
    let disk = freehand::transcript::Transcript::parse_items(
        &std::fs::read(root.path().join("transcript.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        disk.len(),
        1,
        "stable item hash must override the stale positional items value"
    );
    let messages: Value =
        serde_json::from_slice(&std::fs::read(root.path().join("messages.json")).unwrap()).unwrap();
    assert_eq!(messages.as_array().unwrap().len(), 1);
}

#[serial_test::serial]
#[test]
fn snapshot_rewind_restores_owned_turn_files_and_refuses_conflicts() {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let work = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("a.txt"), "base").unwrap();
    let snaps = freehand::snapshots::Snapshots::new(root.path(), work.path()).unwrap();
    let c1 = snaps.snapshot("before turn 1").unwrap().unwrap();
    std::fs::write(work.path().join("a.txt"), "turn one").unwrap();
    std::fs::write(work.path().join("b.txt"), "turn one").unwrap();
    snaps.finish(None).unwrap();
    let c2 = snaps.snapshot("before turn 2").unwrap().unwrap();
    std::fs::write(work.path().join("b.txt"), "turn two").unwrap();
    snaps.finish(None).unwrap();

    let restored = snaps.rewind_to(&c1).unwrap();
    assert!(restored.contains(&"a.txt".to_string()));
    assert!(restored.contains(&"b.txt".to_string()));
    assert_eq!(
        std::fs::read_to_string(work.path().join("a.txt")).unwrap(),
        "base"
    );
    assert!(!work.path().join("b.txt").exists());
    assert!(freehand::snapshots::entries(root.path()).is_empty());
    drop(c2);
}

#[serial_test::serial]
#[test]
#[serial_test::serial]
fn snapshot_rewind_refuses_external_conflicts_without_restoring() {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let work = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("a.txt"), "base").unwrap();
    let snaps = freehand::snapshots::Snapshots::new(root.path(), work.path()).unwrap();
    let c1 = snaps.snapshot("before turn 1").unwrap().unwrap();
    std::fs::write(work.path().join("a.txt"), "turn one").unwrap();
    snaps.finish(None).unwrap();
    std::fs::write(work.path().join("a.txt"), "external edit").unwrap();
    let err = snaps.rewind_to(&c1).unwrap_err().to_string();
    assert!(err.contains("changed outside"), "{err}");
    assert_eq!(
        std::fs::read_to_string(work.path().join("a.txt")).unwrap(),
        "external edit"
    );
}

#[test]
fn export_assigns_stable_incrementing_image_numbers_across_messages() {
    let image = json!({"type":"input_image","image_url":"data:image/png;base64,AAAA"});
    let items = vec![
        json!({"role":"user","content":[image.clone()]}),
        json!({"role":"assistant","content":"one"}),
        json!({"role":"user","content":[image]}),
    ];
    let md = freehand::export::markdown(&items, "images");
    assert!(md.contains("[Image #1]"), "{md}");
    assert!(md.contains("[Image #2]"), "{md}");
}

#[test]
fn python_json_dumps_matches_cpython_byte_for_byte() {
    let v = json!({"model":"claude-opus-5-5","input":[{"role":"user","content":"héllo ☃ \"x\"\nemoji"}],"stream":true,"max_tokens":1024,"temperature":0.7});
    let ours = freehand::calltrace::python_json_dumps(&v);
    let py = String::from_utf8(
        std::process::Command::new("python3")
            .arg("-c")
            .arg("import json,sys; sys.stdout.write(json.dumps(json.loads(sys.stdin.read())))")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin
                    .as_mut()
                    .unwrap()
                    .write_all(serde_json::to_string(&v).unwrap().as_bytes())
                    .unwrap();
                c.wait_with_output()
            })
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(ours, py);
}

#[test]
fn verify_accepts_python_format_trace() {
    let dir = tempfile::tempdir().unwrap();
    // Build a Python 0.1.0-format trace with json.dumps-default hashing via python3 itself.
    let script = r#"
import json, hashlib, sys, os
d = sys.argv[1]
def sha(t): return hashlib.sha256(t.encode()).hexdigest()
def cj(v): return json.dumps(v, ensure_ascii=False, separators=(",", ":"))
items = [{"role":"user","content":"héllo ☃"}]
body = {"model":"gpt","input":items,"stream":True}
blobs = {}
def put(v):
    h = sha(cj(v))
    blobs[h] = v
    return h
hs = [put(i) for i in items]
frame = put({k: ("<items>" if k == "input" else v) for k, v in body.items()})
raw = json.dumps(body)
rec = {"n":1,"kind":"request","ts":1.0,"turn":1,"frame":frame,"key":"input","keep":0,"add":hs,"items":1,"sha":sha(raw),"bytes":len(raw.encode())}
with open(os.path.join(d,"blobs.jsonl"),"w") as f:
    for h,v in blobs.items():
        f.write(json.dumps({"h":h,"v":v}, ensure_ascii=False, separators=(",",":"))+"\n")
with open(os.path.join(d,"requests.jsonl"),"w") as f:
    f.write(json.dumps(rec, ensure_ascii=False, separators=(",",":"))+"\n")
"#;
    let status = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    let result = freehand::calltrace::verify(dir.path()).unwrap();
    assert_eq!((result.total, result.exact), (1, 1), "bad={:?}", result.bad);
    let body = freehand::calltrace::rebuild_request(dir.path(), 1).unwrap();
    assert_eq!(
        body.pointer("/input/0/content").and_then(Value::as_str),
        Some("héllo ☃")
    );
}

#[test]
#[serial_test::serial]
fn stats_reads_python_journal_model_calls() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join(".freehand/sessions");
    let sdir = sessions.join("s1");
    std::fs::create_dir_all(sdir.join("log")).unwrap();
    std::fs::write(sdir.join("config.json"), r#"{"model":"gpt-5"}"#).unwrap();
    std::fs::write(
        sdir.join("session.json"),
        r#"{"id":"s1","created":"2020-01-01T00:00:00Z","updated":"2999-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let journal = format!(
        "{}\n{}\n",
        serde_json::json!({"ts":now,"turn":1,"kind":"model_call","model":"gpt-5","input_tokens":1000,"cached_tokens":400,"cache_write_tokens":0,"output_tokens":50,"cost_usd":0.001}),
        serde_json::json!({"ts":now,"turn":2,"kind":"model_call","model":"gpt-5","input_tokens":2000,"cached_tokens":800,"cache_write_tokens":100,"output_tokens":80,"cost_usd":null}),
    );
    std::fs::write(sdir.join("log/journal.jsonl"), journal).unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let report = freehand::stats::filtered_report(30.0, false);
    unsafe {
        std::env::remove_var("FREEHAND_HOME");
    }
    let group = report
        .get("groups")
        .and_then(|g| g.get("Freehand"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    assert_eq!(group.get("calls").and_then(Value::as_u64), Some(2));
    assert_eq!(
        group.get("input_tokens").and_then(Value::as_u64),
        Some(3000)
    );
    assert_eq!(
        group.get("output_tokens").and_then(Value::as_u64),
        Some(130)
    );
    // The null-cost entry is recomputed from the price table or counted unpriced, never silently zero.
    let cost = group.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
    let unpriced = group
        .get("unpriced_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    assert!(
        cost > 0.0 || unpriced == 2000,
        "cost={cost} unpriced={unpriced}"
    );
}

#[test]
fn shell_quote_embeds_single_quotes_safely() {
    assert_eq!(freehand::bash::shell_quote("a'b"), "'a'\\''b'");
    assert_eq!(freehand::bash::shell_quote(""), "''");
    assert_eq!(freehand::bash::shell_quote("plain"), "'plain'");
}

#[test]
fn scrollback_scrolls_up_inside_multiline_blocks() {
    let mut sb = freehand::tui::scrollback::Scrollback::new(1000);
    sb.push_text("line1\nline2\nline3\nline4\nline5");
    sb.push_text("tail1\ntail2");
    // Height 2 at scroll 0 shows the bottom two lines.
    let bottom: Vec<String> = sb
        .visible_lines(80, 2)
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(bottom, vec!["tail1".to_string(), "tail2".to_string()]);
    // Scrolling up one line must reveal tail1's predecessor, not duplicate the bottom.
    sb.scroll = 1;
    let up: Vec<String> = sb
        .visible_lines(80, 2)
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(up, vec!["line5".to_string(), "tail1".to_string()]);
    // Deep into the multi-line block: lines 3-4 of the first block.
    sb.scroll = 3;
    let deep: Vec<String> = sb
        .visible_lines(80, 2)
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(deep, vec!["line3".to_string(), "line4".to_string()]);
}

#[test]
fn compaction_truncates_cjk_tool_output_without_panicking() {
    let heavy = "\\u{4e2d}".repeat(1500);
    let items = vec![json!({"type":"function_call_output","output":heavy})];
    let text = freehand::compaction::serialize(&items);
    assert!(text.contains("more characters truncated"));
}

#[test]
fn compaction_never_splits_inside_a_tool_pair_when_no_user_boundary() {
    let items = vec![
        json!({"type":"function_call","name":"bash","arguments":"{}"}),
        json!({"type":"function_call_output","output":"x"}),
    ];
    assert_eq!(freehand::compaction::choose_split(&items, 10), 0);
}

#[test]
fn base_model_normalizes_dots_hyphens_dates_and_vendor_prefixes() {
    assert_eq!(
        freehand::config::base_model("vendor/claude-opus-5.5"),
        "claude-opus-5-5"
    );
    assert_eq!(
        freehand::config::base_model("claude-sonnet-4-5-20250514"),
        "claude-sonnet-4-5"
    );
    assert_eq!(
        freehand::config::base_model("claude-opus-4-1-2025-08-05"),
        "claude-opus-4-1"
    );
}

#[test]
fn gateway_route_assigns_provider_families() {
    let gw = json!({"api_base":"http://gw.example/v1"});
    let route = |m: &str| {
        freehand::config::gateway_route(m, &gw)
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    assert_eq!(route("claude-opus-5-5"), "anthropic");
    for m in [
        "glm-5",
        "minimax-m2",
        "mistral-large",
        "grok-4",
        "deepseek-v4",
        "qwen3",
        "kimi-k3",
        "gemini-3-pro",
        "llama-4",
    ] {
        assert_eq!(route(m), "openai-chat", "{m}");
    }
    for m in ["gpt-5", "o1", "o3-mini", "o4-mini", "codex-mini"] {
        assert_eq!(route(m), "openai-responses", "{m}");
    }
}

#[test]
fn scrollback_stream_updates_single_block_in_place() {
    let mut sb = freehand::tui::scrollback::Scrollback::new(1000);
    sb.set_stream("he", true);
    sb.set_stream("hello", true);
    sb.set_stream("hello world", true);
    assert_eq!(sb.block_count(), 1);
    sb.end_stream();
    assert!(!sb.streaming());
    sb.set_stream("next", true);
    assert_eq!(sb.block_count(), 2);
    let text = sb.copy_text();
    assert!(text.contains("hello world"), "{text}");
}

#[test]
#[serial_test::serial]
fn logout_does_not_deadlock_and_clears_state() {
    let home = tempfile::tempdir().unwrap();
    let fh = home.path().join(".freehand");
    std::fs::create_dir_all(&fh).unwrap();
    std::fs::write(
        fh.join("auth.json"),
        serde_json::to_string(&json!({"active":"a","accounts":{"a":{"access_token":"x","refresh_token":"y","client_id":"c","exp":1}},"api_keys":{"OPENAI_API_KEY":"sk-test"}})).unwrap(),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["logout"])
        .env("FREEHAND_HOME", &fh)
        .env("HOME", home.path())
        .output()
        .unwrap();
    // The command completing at all proves there is no flock self-deadlock.
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(fh.join("auth.json")).unwrap()).unwrap();
    assert!(
        auth.get("accounts")
            .and_then(Value::as_object)
            .unwrap()
            .is_empty()
    );
    assert!(auth["api_keys"].get("OPENAI_API_KEY").is_none());
}

#[test]
#[serial_test::serial]
fn logout_service_clears_its_own_env_key() {
    let home = tempfile::tempdir().unwrap();
    let fh = home.path().join(".freehand");
    std::fs::create_dir_all(&fh).unwrap();
    std::fs::write(
        fh.join("auth.json"),
        serde_json::to_string(&json!({"accounts":{},"api_keys":{"ANTHROPIC_API_KEY":"sk-ant","OPENAI_API_KEY":"sk-oai"}})).unwrap(),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["logout", "anthropic"])
        .env("FREEHAND_HOME", &fh)
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let auth: Value =
        serde_json::from_str(&std::fs::read_to_string(fh.join("auth.json")).unwrap()).unwrap();
    assert!(
        auth["api_keys"].get("ANTHROPIC_API_KEY").is_none(),
        "anthropic key removed"
    );
    assert_eq!(
        auth["api_keys"]
            .get("OPENAI_API_KEY")
            .and_then(Value::as_str),
        Some("sk-oai"),
        "unrelated keys survive"
    );
}

#[test]
#[serial_test::serial]
fn credentials_problem_preserves_resumed_sessions() {
    // Resuming with `-c` and a broken/missing credential must never delete the existing session.
    let home = tempfile::tempdir().unwrap();
    let fh = home.path().join(".freehand");
    std::fs::create_dir_all(&fh).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // First create a session normally.
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args([
            "-p",
            "hi",
            "--json",
            "--provider",
            "openai-responses",
            "--api-base",
            "http://127.0.0.1:1/v1",
            "--model",
            "gpt-5",
        ])
        .current_dir(cwd.path())
        .env("FREEHAND_HOME", &fh)
        .env("HOME", home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let root = stdout
        .lines()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v.get("path").and_then(Value::as_str).map(str::to_string))
        .expect("session created");
    assert!(std::path::Path::new(&root).exists());
    // Resume it with auth auto and no credentials anywhere: the error must not delete the session.
    let out2 = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["-c", "-p", "again", "--json"])
        .current_dir(cwd.path())
        .env("FREEHAND_HOME", &fh)
        .env("HOME", home.path())
        .env_remove("OPENAI_API_KEY")
        .output()
        .unwrap();
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("credentials") || stdout2.contains("error") || !out2.status.success(),
        "missing credentials surface an error: {stdout2}"
    );
    assert!(
        std::path::Path::new(&root).exists(),
        "resumed session must survive credentials errors"
    );
}

#[test]
#[serial_test::serial]
fn model_switch_across_protocols_converts_transcript_and_preserves_effort() {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    std::fs::create_dir_all(home.path().join(".freehand")).unwrap();
    // Multi-family gateway: claude -> anthropic protocol, gpt -> responses protocol.
    std::fs::write(
        home.path().join(".freehand/config.json"),
        serde_json::to_string(&json!({"gateway":{"api_base":"http://gw.example/v1"}})).unwrap(),
    )
    .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let root =
        freehand::session::create(cwd.path(), "switch test", false, &json!({"model":"gpt-5"}))
            .unwrap();
    // Seed a responses-format transcript with a tool call/result pair and a reasoning item.
    let items = json!({"items":[
        {"role":"user","content":"hello"},
        {"type":"reasoning","summary":[]},
        {"type":"function_call","name":"bash","call_id":"c1","arguments":"{}"},
        {"type":"function_call_output","call_id":"c1","output":"done"}
    ]});
    freehand::fs_util::atomic_write_json(&root.join("transcript.json"), &items).unwrap();
    freehand::fs_util::atomic_write_json(&root.join("transcript.last_good.json"), &items).unwrap();
    // User explicitly chose low effort (the gpt-5 default here is high).
    let mut raw: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
    raw["reasoning_effort"] = json!("low");
    freehand::fs_util::atomic_write_json(&root.join("config.json"), &raw).unwrap();

    let summary = freehand::session::apply_model_switch(&root, "claude-opus-5.5").unwrap();
    assert!(summary.contains("converted"), "{summary}");

    let cfg: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("config.json")).unwrap()).unwrap();
    assert_eq!(
        cfg.get("provider").and_then(Value::as_str),
        Some("anthropic")
    );
    // effort survives the switch because low is meaningful on every protocol
    assert_eq!(
        cfg.get("reasoning_effort").and_then(Value::as_str),
        Some("low")
    );

    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("transcript.json")).unwrap())
            .unwrap();
    let arr = doc.get("items").and_then(Value::as_array).unwrap();
    // reasoning item dropped; tool pair converted to anthropic tool_use/tool_result shape
    assert!(
        !serde_json::to_string(arr)
            .unwrap()
            .contains("\"reasoning\""),
        "reasoning dropped"
    );
    assert!(
        arr.iter()
            .any(|it| serde_json::to_string(it).unwrap().contains("tool_use")),
        "tool_use present: {}",
        serde_json::to_string(arr).unwrap()
    );
    assert!(
        arr.iter()
            .any(|it| serde_json::to_string(it).unwrap().contains("tool_result")),
        "tool_result present"
    );
    assert!(
        serde_json::to_string(arr)
            .unwrap()
            .contains("switched the model"),
        "harness note appended"
    );
    // last_good matches the converted transcript so a later rejection cannot resurrect the old format
    let good = std::fs::read_to_string(root.join("transcript.last_good.json")).unwrap();
    assert!(good.contains("tool_use"));

    // Switching back to a responses model re-converts without error.
    let summary2 = freehand::session::apply_model_switch(&root, "gpt-5").unwrap();
    assert!(
        summary2.contains("anthropic -> openai-responses"),
        "{summary2}"
    );
}
