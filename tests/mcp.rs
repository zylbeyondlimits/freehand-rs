use std::process::Command;

fn write_server(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("fake_mcp.py");
    std::fs::write(&path, r#"#!/usr/bin/env python3
import json,sys
for line in sys.stdin:
    try: v=json.loads(line)
    except Exception: continue
    if 'id' not in v: continue
    method=v.get('method')
    if method=='initialize': result={'protocolVersion':'2025-06-18','capabilities':{},'serverInfo':{'name':'fake','version':'1'}}
    elif method=='tools/list': result={'tools':[{'name':'echo','description':'echo arguments','inputSchema':{'type':'object'}}]}
    elif method=='tools/call': result={'content':[{'type':'text','text':json.dumps(v.get('params',{}).get('arguments',{}),sort_keys=True)}]}
    else: result={}
    sys.stdout.write(json.dumps({'jsonrpc':'2.0','id':v['id'],'result':result})+'\n'); sys.stdout.flush()
"#).unwrap();
    path
}

fn cli(home: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(args)
        .current_dir(cwd)
        .env("FREEHAND_HOME", home.join(".freehand"))
        .env("HOME", home)
        .output()
        .unwrap()
}

#[test]
fn stdio_mcp_tools_and_call_roundtrip() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = write_server(cwd.path());
    let add = cli(
        home.path(),
        cwd.path(),
        &[
            "mcp",
            "add",
            "fake",
            "--",
            "python3",
            server.to_str().unwrap(),
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let tools = cli(
        home.path(),
        cwd.path(),
        &["mcp", "tools", "fake", "echo", "--timeout", "2"],
    );
    assert!(
        tools.status.success(),
        "{}",
        String::from_utf8_lossy(&tools.stderr)
    );
    assert!(String::from_utf8_lossy(&tools.stdout).contains("echo"));
    let call = cli(
        home.path(),
        cwd.path(),
        &[
            "mcp",
            "call",
            "fake",
            "echo",
            r#"{"x":1}"#,
            "--timeout",
            "2",
        ],
    );
    assert!(
        call.status.success(),
        "{}",
        String::from_utf8_lossy(&call.stderr)
    );
    assert!(
        String::from_utf8_lossy(&call.stdout).contains(r#"{"x": 1}"#),
        "{}",
        String::from_utf8_lossy(&call.stdout)
    );
}

#[test]
fn persistent_mcp_call_uses_unix_daemon() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = write_server(cwd.path());
    let add = cli(
        home.path(),
        cwd.path(),
        &[
            "mcp",
            "add",
            "fakep",
            "--persistent",
            "--",
            "python3",
            server.to_str().unwrap(),
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let call = cli(
        home.path(),
        cwd.path(),
        &[
            "mcp",
            "call",
            "fakep",
            "echo",
            r#"{"persistent":true}"#,
            "--timeout",
            "4",
        ],
    );
    assert!(
        call.status.success(),
        "{}",
        String::from_utf8_lossy(&call.stderr)
    );
    assert!(String::from_utf8_lossy(&call.stdout).contains("persistent"));
}

fn write_slow_server(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("slow_mcp.py");
    std::fs::write(&path, r#"#!/usr/bin/env python3
import json,sys,time
for line in sys.stdin:
    try: v=json.loads(line)
    except Exception: continue
    if 'id' not in v: continue
    method=v.get('method')
    if method=='initialize': result={'protocolVersion':'2025-06-18','capabilities':{},'serverInfo':{'name':'slow','version':'1'}}
    elif method=='tools/list': result={'tools':[{'name':'slow','description':'sleeps','inputSchema':{'type':'object'}}]}
    elif method=='tools/call': time.sleep(10); result={'content':[{'type':'text','text':'late'}]}
    else: result={}
    sys.stdout.write(json.dumps({'jsonrpc':'2.0','id':v['id'],'result':result})+'\n'); sys.stdout.flush()
"#).unwrap();
    path
}

#[test]
fn persistent_daemon_honors_caller_timeout() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = write_slow_server(cwd.path());
    let add = cli(
        home.path(),
        cwd.path(),
        &[
            "mcp",
            "add",
            "slowp",
            "--persistent",
            "--",
            "python3",
            server.to_str().unwrap(),
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let start = std::time::Instant::now();
    let call = cli(
        home.path(),
        cwd.path(),
        &["mcp", "call", "slowp", "slow", r"{}", "--timeout", "1"],
    );
    let elapsed = start.elapsed();
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&call.stdout),
        String::from_utf8_lossy(&call.stderr)
    );
    // The daemon's own upstream timeout (not the hardcoded 30s, not a bare socket error)
    // must surface well before the child server's 10s sleep finishes.
    assert!(
        elapsed < std::time::Duration::from_secs(8),
        "finished in {elapsed:?}"
    );
    assert!(
        out.contains("timed out") || out.contains("timeout"),
        "clean timeout error, not the late result: {out}"
    );
    assert!(
        !out.contains("late"),
        "the slow response never arrives: {out}"
    );
}
