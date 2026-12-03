use portable_pty::{CommandBuilder, NativePtySystem, PtySize, PtySystem};
use std::io::{Read, Write};

#[test]
fn interactive_tui_restores_terminal_on_ctrl_d() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let pty_system = NativePtySystem::default();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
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
        let mut tmp = [0u8; 4096];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match reader.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        let _ = tx.send(buf);
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    master.write_all(b"\x04").unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "status={status:?}");
    drop(master);
    let output = rx.recv_timeout(std::time::Duration::from_secs(6)).unwrap();
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("\u{1b}[?1049l")
            || text.contains("\u{1b}[?1047l")
            || text.contains("\u{1b}[?47l"),
        "missing leave-alternate-screen in {text:?}"
    );
    assert!(
        text.contains("\u{1b}[?1000l")
            || text.contains("\u{1b}[?1002l")
            || text.contains("\u{1b}[?1003l"),
        "missing mouse-disable in {text:?}"
    );
}
