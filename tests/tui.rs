use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn run_freehand_pty(actions: &[(u64, &[u8])]) -> (portable_pty::ExitStatus, String) {
    run_freehand_pty_seeded(actions, None)
}

fn run_freehand_pty_seeded(
    actions: &[(u64, &[u8])],
    settings: Option<serde_json::Value>,
) -> (portable_pty::ExitStatus, String) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    if let Some(settings) = settings {
        std::fs::create_dir_all(home.path().join(".freehand")).unwrap();
        std::fs::write(
            home.path().join(".freehand/config.json"),
            serde_json::to_string(&settings).unwrap(),
        )
        .unwrap();
    }
    let pty_system = NativePtySystem::default();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let exe = env!("CARGO_BIN_EXE_freehand");
    let mut cmd = CommandBuilder::new(exe);
    cmd.cwd(cwd.path());
    cmd.env("FREEHAND_HOME", home.path().join(".freehand"));
    cmd.env("HOME", home.path());
    cmd.env("TERM", "xterm-256color");
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    let mut master = pair.master.take_writer().unwrap();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        let _ = tx.send(buf);
    });
    for (delay, bytes) in actions {
        std::thread::sleep(Duration::from_millis(*delay));
        master.write_all(bytes).unwrap();
        master.flush().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("freehand did not exit cleanly in the PTY");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    drop(master);
    let output = rx
        .recv_timeout(Duration::from_secs(8))
        .expect("PTY reader did not finish");
    (status, String::from_utf8_lossy(&output).to_string())
}

/// Strip CSI/OSC escape sequences so rendered text can be asserted contiguously.
fn strip_ansi(text: &str) -> String {
    let mut stripped = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() || c2 == '~' {
                        break;
                    }
                }
                continue;
            }
            if chars.peek() == Some(&']') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2 == '\u{7}' {
                        break;
                    }
                }
                continue;
            }
            continue;
        }
        stripped.push(c);
    }
    stripped
}

#[test]
fn interactive_tui_restores_terminal_on_ctrl_d() {
    let (status, text) = run_freehand_pty(&[(800, b"\x04")]);
    assert!(status.success(), "status={status:?}");
    for seq in [
        "\u{1b}[?1000l",
        "\u{1b}[?1002l",
        "\u{1b}[?1003l",
        "\u{1b}[?1006l",
    ] {
        assert!(
            text.contains(seq),
            "missing mouse disable {seq:?} in {text:?}"
        );
    }
    assert!(
        text.contains("\u{1b}[?2004l"),
        "missing bracketed-paste disable"
    );
    assert!(text.contains("\u{1b}[?25h"), "missing cursor show");
    assert!(
        text.contains("\u{1b}[?1049l")
            || text.contains("\u{1b}[?1047l")
            || text.contains("\u{1b}[?47l"),
        "missing leave-alternate-screen"
    );
    assert!(
        !text.contains("\u{1b}]11;"),
        "late OSC 11 reply leaked into the terminal"
    );
    let tail = text.rsplit("\u{1b}[?25h").next().unwrap_or("");
    assert!(
        tail.chars().all(|c| c.is_control() || c.is_whitespace()),
        "printable escape garbage after teardown: {tail:?}"
    );
}

#[test]
fn interactive_tui_accepts_slash_command_and_exits_cleanly() {
    let (status, text) = run_freehand_pty(&[(800, b"/help\r"), (500, b"\x04")]);
    assert!(status.success(), "status={status:?}");
    assert!(
        text.contains("/diff"),
        "slash help did not render: {text:?}"
    );
    assert!(text.contains("/undo"), "slash help incomplete: {text:?}");
}

#[test]
fn inline_slash_menu_filters_bracketed_paste_without_submitting() {
    let paste = b"\x1b[200~theme\x1b[201~";
    let (status, text) =
        run_freehand_pty(&[(800, b"/"), (250, paste), (400, b"\x1b"), (200, b"\x03")]);
    assert!(status.success(), "status={status:?}");
    // inline menu rows render with the ❯ accent mark right below the input rules
    assert!(
        text.contains(" ❯ ") || text.contains("\u{276f}"),
        "inline menu accent mark missing: {text:?}"
    );
    assert!(
        text.contains("ose a color theme"),
        "bracketed paste did not filter inline menu to /theme: {text:?}"
    );
    assert!(
        !text.contains("unknown command"),
        "the paste must never submit the line: {text:?}"
    );
    assert!(
        !text.contains("//"),
        "inline menu must never double the slash: {text:?}"
    );
}

#[test]
fn slash_menu_renders_single_slash_labels_and_tab_completes() {
    // type `/`, verify `/diff` rows, Tab-complete the selection, confirm one slash in input
    let (status, text) =
        run_freehand_pty(&[(800, b"/"), (400, b"\t"), (300, b"\x1b"), (200, b"\x03")]);
    assert!(status.success(), "status={status:?}");
    let stripped = strip_ansi(&text);
    assert!(
        stripped.contains("/copy") || stripped.contains("/diff"),
        "slash rows missing: {stripped:?}"
    );
    assert!(
        !text.contains("//"),
        "double slash must never render: {text:?}"
    );
}

#[test]
fn welcome_banner_and_borderless_layout_render() {
    let (status, text) = run_freehand_pty(&[(900, b"\x04")]);
    assert!(status.success(), "status={status:?}");
    // braille f logo rows + wordmark + slogan (words repaint with cursor positioning
    // between them, so assert on the escape-stripped text)
    assert!(text.contains("⢰⠋⢳"), "braille logo missing: {text:?}");
    let stripped = strip_ansi(&text);
    let squashed: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(stripped.contains("Freehand"), "wordmark missing");
    assert!(
        squashed.contains("Givethemodelafreehand!"),
        "slogan missing: {stripped:?}"
    );
    // borderless layout: hairline rules and the ❯ prompt, no boxy message border
    assert!(text.contains("─"), "hairline rule missing: {text:?}");
    assert!(text.contains("❯"), "input prompt missing: {text:?}");
    assert!(
        !text.contains("\u{250c}") && !text.contains("\u{2510}"),
        "old box-drawing input border must be gone: {text:?}"
    );
    // footer carries the model name and the context hint
    assert!(
        stripped.contains("? for shortcuts"),
        "footer hint missing: {stripped:?}"
    );
}

#[test]
fn question_mark_toggles_shortcut_cheatsheet() {
    let (status, text) = run_freehand_pty(&[(800, b"?"), (300, b"\x1b"), (150, b"\x03")]);
    assert!(status.success(), "status={status:?}");
    assert!(
        text.contains("switch model"),
        "cheatsheet missing: {text:?}"
    );
}

#[test]
fn vi_insert_types_hl0x_and_alt_p_opens_model_picker() {
    // In ViInsert the navigation keys are plain text: h, l, 0, $, x must all reach the input.
    let settings = serde_json::json!({"editor_mode":"vim"});
    let (status, text) = run_freehand_pty_seeded(
        &[
            (900, b"hl0$x"),
            (400, b"\x1bp"), // Alt-P opens the model picker even with text in the input
            (400, b"\x1b"),  // close the picker
            (150, b"\x03"),
        ],
        Some(settings),
    );
    assert!(status.success(), "status={status:?}");
    // Each keystroke is drawn with cursor positioning between the characters; stripping the
    // CSI sequences must reveal the five keys contiguously, in order, exactly as typed.
    let mut stripped = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() || c2 == '~' {
                        break;
                    }
                }
                continue;
            }
            continue;
        }
        stripped.push(c);
    }
    let squashed: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        squashed.contains("hl0$x"),
        "vi-insert typed all five keys literally: {stripped:?}"
    );
    assert!(
        stripped.contains("type to filter"),
        "Alt-P opened the model picker: {stripped:?}"
    );
}

#[test]
fn vi_normal_x_deletes_instead_of_typing() {
    let settings = serde_json::json!({"editor_mode":"vim"});
    let (status, text) = run_freehand_pty_seeded(
        &[
            (900, b"ab"),
            (200, b"\x1b"), // ViNormal
            (200, b"0"),    // cursor to start
            (200, b"x"),    // delete the 'a'
            (300, b"\x03"),
        ],
        Some(settings),
    );
    assert!(status.success(), "status={status:?}");
    // the input must shrink to just b — if x had been inserted the text would end in x
    assert!(
        !text.contains("abx") && !text.contains("xab"),
        "x in normal mode deletes, never types: {text:?}"
    );
}

/// A mock `/v1/models` gateway: one lightweight TCP listener answering a fixed JSON body.
fn spawn_models_mock(models: &[&str]) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let data: Vec<serde_json::Value> = models
        .iter()
        .map(|m| serde_json::json!({"id": m}))
        .collect();
    let body = serde_json::json!({"data": data}).to_string();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            use std::io::{Read, Write};
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    port
}

#[test]
fn model_picker_fetches_live_gateway_models() {
    let port = spawn_models_mock(&["mock-alpha-live", "mock-beta-live"]);
    let settings = serde_json::json!({
        "provider": "openai-chat",
        "api_base": format!("http://127.0.0.1:{port}/v1"),
        "api_key_env": "FREEHAND_TEST_NO_KEY",
    });
    // Alt-P opens the picker; the background fetch merges the live rows in, and typing
    // a filter query narrows to them (they append after the cached rows).
    let (status, text) = run_freehand_pty_seeded(
        &[
            (900, b"\x1bp"),
            (1200, b"mock"),
            (800, b"\x1b"),
            (250, b"\x03"),
        ],
        Some(settings),
    );
    assert!(status.success(), "status={status:?}");
    let stripped = strip_ansi(&text);
    assert!(
        stripped.contains("mock-alpha-live"),
        "live /v1/models rows missing from the picker: {stripped:?}"
    );
    assert!(
        stripped.contains("mock-beta-live"),
        "second live model missing: {stripped:?}"
    );
}
