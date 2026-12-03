use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn run_freehand_pty(actions: &[(u64, &[u8])]) -> (portable_pty::ExitStatus, String) {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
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
fn command_picker_filters_bracketed_paste_without_submitting() {
    let paste = b"\x1b[200~theme\x1b[201~";
    let (status, text) =
        run_freehand_pty(&[(800, b"/\r"), (250, paste), (350, b"\x1b"), (150, b"\x04")]);
    assert!(status.success(), "status={status:?}");
    assert!(
        text.contains("filter:"),
        "picker filter row missing: {text:?}"
    );
    assert!(
        text.contains("ose a color theme"),
        "bracketed paste did not filter to the theme row: {text:?}"
    );
}
