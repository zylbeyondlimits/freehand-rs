use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::sync::CancellationToken;

#[derive(Parser, Debug)]
#[command(name = "freehand", version, about = "A minimal, native agent harness")]
pub struct Cli {
    /// First interactive message
    pub message: Option<String>,
    /// Continue the most recent session in this directory
    #[arg(short = 'c', long)]
    pub continue_session: bool,
    /// Resume a session, optionally by id
    #[arg(long,num_args=0..=1,default_missing_value="")]
    pub resume: Option<String>,
    /// Fork the selected session before continuing
    #[arg(long)]
    pub fork: bool,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long,value_parser=["none","off","low","medium","high","xhigh","max"])]
    pub effort: Option<String>,
    #[arg(long,value_parser=["openai-responses","anthropic","openai-chat"])]
    pub provider: Option<String>,
    #[arg(long)]
    pub api_base: Option<String>,
    #[arg(long)]
    pub api_key_env: Option<String>,
    /// Run headlessly with this task; use '-' to read stdin
    #[arg(short = 'p', long = "print")]
    pub print_task: Option<String>,
    /// Emit JSON schema v1 events in headless mode
    #[arg(long)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    Login {
        service: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        new_account: bool,
    },
    Logout {
        service: Option<String>,
    },
    Status,
    Models {
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        sync: bool,
    },
    Sessions {
        #[command(subcommand)]
        command: SessionsCmd,
    },
    Trace {
        #[arg(long)]
        request: Option<usize>,
        #[arg(long)]
        verify: bool,
        session: Option<String>,
    },
    Skills,
    Mcp {
        #[command(subcommand)]
        command: McpCmd,
    },
    Stats {
        #[arg(long)]
        json: bool,
    },
    Doctor,
    Gc,
    Check,
    Version,
}

#[derive(Subcommand, Debug)]
pub enum SessionsCmd {
    List,
    Export {
        session: Option<String>,
        #[arg(long)]
        format: Option<String>,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    Rm {
        session: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum McpCmd {
    List,
    Add {
        name: String,
        command_or_url: String,
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    Remove {
        name: String,
    },
    Tools {
        server: String,
        tool: Option<String>,
    },
    Call {
        server: String,
        tool: String,
        arguments: String,
    },
    #[command(name = "_daemon", hide = true)]
    Daemon {
        name: String,
    },
}

fn overrides(cli: &Cli) -> Value {
    let mut m = serde_json::Map::new();
    if let Some(v) = &cli.model {
        m.insert("model".into(), json!(v));
    }
    if let Some(v) = &cli.effort {
        m.insert("reasoning_effort".into(), json!(v));
    }
    if let Some(v) = &cli.provider {
        m.insert("provider".into(), json!(v));
    }
    if let Some(v) = &cli.api_base {
        m.insert("api_base".into(), json!(v));
    }
    if let Some(v) = &cli.api_key_env {
        m.insert("api_key_env".into(), json!(v));
    }
    Value::Object(m)
}

fn validate_overrides(cli: &Cli) -> Result<()> {
    if let Some(p) = &cli.provider
        && p == crate::config::CHAT
        && cli.api_base.is_none()
    {
        // A provider switch may inherit the current configured api_base/model. It is only an error when neither
        // the user settings nor the command line provide one.
        let settings = crate::config::load_settings();
        if settings.get("api_base").and_then(Value::as_str).is_none() {
            bail!("--provider openai-chat requires --api-base or a configured api_base")
        }
    }
    if let Some(base) = &cli.api_base {
        let u = url::Url::parse(base).context("--api-base is not a URL")?;
        if u.scheme() != "https" && u.scheme() != "http" {
            bail!("--api-base must use http or https")
        }
        if u.scheme() == "http" {
            let host = u.host_str().unwrap_or("");
            let local = host == "localhost"
                || host == "127.0.0.1"
                || host == "::1"
                || host.starts_with("192.168.")
                || host.starts_with("10.")
                || host.ends_with(".local");
            if !local {
                bail!("http --api-base endpoints are only allowed on LAN/local hosts")
            }
        }
    }
    Ok(())
}

async fn select_session(cli: &Cli, task: &str, headless: bool) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let mut root = if cli.resume.is_some() || cli.continue_session {
        let q = cli.resume.as_deref().filter(|s| !s.is_empty());
        crate::session::find(q, &cwd)?
    } else {
        crate::session::create(&cwd, task, !headless, &overrides(cli))?
    };
    if cli.fork {
        root = crate::session::fork(&root)?;
    }
    Ok(root)
}

pub async fn run_print(cli: &Cli) -> Result<i32> {
    validate_overrides(cli)?;
    let mut task = cli.print_task.clone().unwrap_or_default();
    if task == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        task = s
    }
    if task.trim().is_empty() {
        if cli.json {
            println!(
                "{}",
                json!({"type":"result","status":"error","summary":"empty task"})
            )
        }
        eprintln!("empty task");
        return Ok(2);
    }
    let root = match select_session(cli, &task, true).await {
        Ok(r) => r,
        Err(e) => {
            if cli.json {
                println!(
                    "{}",
                    json!({"type":"result","status":"error","summary":e.to_string()})
                )
            }
            eprintln!("{e}");
            return Ok(2);
        }
    };
    let resumed = cli.resume.is_some() || cli.continue_session;
    let id = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    if cli.json {
        println!(
            "{}",
            json!({"type":"session","schema":crate::JSON_SCHEMA,"id":id,"path":root,"version":crate::VERSION,"resumed":resumed})
        )
    }
    let cfg = crate::session::load_config(&root)?;
    if let Some(problem) = crate::config::credentials_problem(&cfg) {
        let _ = std::fs::remove_dir_all(&root);
        if cli.json {
            println!(
                "{}",
                json!({"type":"result","status":"error","summary":problem})
            )
        }
        eprintln!("{problem}");
        return Ok(2);
    }
    let _lock = crate::session::lock(&root)?;
    let (tx, mut rx) = unbounded_channel::<Value>();
    let cancel = CancellationToken::new();
    let cancel2 = cancel.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        cancel2.cancel();
    });
    let mut agent = crate::agent::Agent::new(
        &root,
        cfg,
        false,
        if cli.json { Some(tx) } else { None },
        cancel,
    )?;
    if resumed {
        agent.append_user(&task);
        agent.transcript.save(false)?;
    }
    let output_done = cli.json;
    let printer = tokio::spawn(async move {
        while output_done && let Some(v) = rx.recv().await {
            println!(
                "{}",
                serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())
            );
            let _ = std::io::stdout().flush();
        }
    });
    let result = agent.run(None).await;
    let snapshot_result = crate::snapshots::finish_for(&root);
    let meta_result = crate::session::update_meta(&root, &agent);
    drop(agent);
    let _ = printer.await;
    if let Err(e) = snapshot_result {
        eprintln!("snapshot finish failed: {e}")
    }
    if let Err(e) = meta_result {
        eprintln!("meta update failed: {e}")
    }
    match result {
        Ok(summary) => {
            if cli.json {
                println!(
                    "{}",
                    json!({"type":"result","status":"completed","summary":summary,"session":root,"model":crate::session::load_config(&root).ok().and_then(|c|c.get("model").and_then(Value::as_str).map(str::to_string)).unwrap_or_default(),"usage":crate::fs_util::read_json(&root.join(".state/meta.json")).ok().flatten().unwrap_or_else(||json!({}))})
                )
            } else {
                println!("{summary}")
            }
            Ok(0)
        }
        Err(e) => {
            let msg = e.to_string();
            if cli.json {
                println!(
                    "{}",
                    json!({"type":"result","status":"error","summary":msg,"session":root})
                )
            } else {
                eprintln!("{msg}")
            }
            Ok(if msg == "cancelled" { 130 } else { 1 })
        }
    }
}

async fn run_interactive(cli: &Cli) -> Result<i32> {
    validate_overrides(cli)?;
    let task = cli.message.clone().unwrap_or_default();
    let root = select_session(cli, &task, false).await?;
    let mouse = crate::config::load_settings()
        .get("mouse")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    crate::tui::run_interactive(&root, mouse).await?;
    Ok(0)
}

async fn cmd_login(service: Option<String>, key: Option<String>, new_account: bool) -> Result<i32> {
    let service = service.unwrap_or_else(|| "openai".into());
    if let Some(key) = key {
        let env = match service.as_str() {
            "anthropic" => "ANTHROPIC_API_KEY",
            "openai" => "OPENAI_API_KEY",
            s => match s {
                "openrouter" => "OPENROUTER_API_KEY",
                "gemini" => "GEMINI_API_KEY",
                "deepseek" => "DEEPSEEK_API_KEY",
                "kimi" | "kimi-cn" => "MOONSHOT_API_KEY",
                "qwen" | "qwen-cn" => "DASHSCOPE_API_KEY",
                "zai" => "ZAI_API_KEY",
                "zhipu" => "ZHIPU_API_KEY",
                "minimax" | "minimax-cn" => "MINIMAX_API_KEY",
                "xai" => "XAI_API_KEY",
                "groq" => "GROQ_API_KEY",
                "mistral" => "MISTRAL_API_KEY",
                _ => "OPENAI_API_KEY",
            },
        };
        crate::auth::Store::default().save_api_key(env, &key)?;
        println!("saved API key for {service} in ~/.freehand/auth.json (mode 0600)");
        return Ok(0);
    }
    if service == "openai" {
        return match crate::auth::login(
            new_account,
            crate::auth::DEFAULT_PORT,
            true,
            std::time::Duration::from_secs(600),
        )
        .await
        {
            Ok((acct, first)) => {
                let email = acct
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or("ChatGPT account");
                println!(
                    "signed in as {email}{}",
                    if first { "" } else { " (updated sign-in)" }
                );
                Ok(0)
            }
            Err(e) => {
                eprintln!("{e}");
                Ok(1)
            }
        };
    }
    println!("provide --key to save an API key");
    Ok(2)
}

async fn cmd_logout(service: Option<String>) -> Result<i32> {
    let store = crate::auth::Store::default();
    if service.is_none() {
        let _lock = store.lock()?;
        let revoked = crate::auth::logout().await.unwrap_or(false);
        store.write(&json!({"active":null,"accounts":{},"api_keys":{}}))?;
        println!(
            "removed Freehand credentials{}",
            if revoked {
                ""
            } else {
                " (server revocation unconfirmed)"
            }
        );
        return Ok(0);
    }
    let s = service.unwrap();
    let env = if s == "anthropic" {
        "ANTHROPIC_API_KEY"
    } else {
        "OPENAI_API_KEY"
    };
    store.remove_api_key(env)?;
    println!("removed API key for {s}");
    Ok(0)
}

fn cmd_doctor() -> Result<i32> {
    let mut bad = false;
    println!("freehand {}", crate::VERSION);
    println!("shell: {}", crate::bash::modern_bash());
    match std::process::Command::new("git").arg("--version").output() {
        Ok(o) => println!("git: {}", String::from_utf8_lossy(&o.stdout).trim()),
        Err(_) => {
            println!("git: missing");
            bad = true
        }
    }
    let home = crate::fs_util::freehand_home();
    println!("home: {}", home.display());
    if home.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            println!(
                "home mode: {:o}",
                std::fs::metadata(&home)?.permissions().mode() & 0o777
            )
        }
        let auth = home.join("auth.json");
        if auth.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&auth)?.permissions().mode() & 0o777;
                println!(
                    "auth mode: {:o}{}",
                    mode,
                    if mode == 0o600 {
                        ""
                    } else {
                        " (should be 600)"
                    }
                );
                if mode != 0o600 {
                    bad = true
                }
            }
        }
    }
    for env in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY"] {
        println!(
            "{env}: {}",
            if std::env::var(env).is_ok() {
                "set"
            } else {
                "not set"
            }
        )
    }
    if std::env::var("http_proxy").is_ok() || std::env::var("HTTPS_PROXY").is_ok() {
        println!("proxy: configured")
    }
    let space = std::fs::metadata(&home)
        .map(|_| "ok")
        .unwrap_or("unavailable");
    println!("disk: {space}");
    Ok(if bad { 1 } else { 0 })
}

fn cmd_check() -> Result<i32> {
    let settings = crate::config::read_settings()?;
    crate::compaction::validate(settings.get("compaction"))?;
    let home = crate::fs_util::freehand_home();
    if let Some(auth) = crate::fs_util::read_json(&home.join("auth.json"))?
        && !auth.is_object()
    {
        bail!("auth.json must contain an object")
    }
    println!("ok");
    Ok(0)
}

async fn cmd_mcp(cmd: McpCmd) -> Result<i32> {
    match cmd {
        McpCmd::List => {
            let servers = crate::mcp::servers();
            if servers.is_empty() {
                println!("no MCP servers configured")
            }
            for (name, cfg) in servers {
                let kind = if cfg.get("url").is_some() {
                    "http"
                } else {
                    "stdio"
                };
                println!("{name}\t{kind}");
            }
        }
        McpCmd::Add {
            name,
            command_or_url,
            args,
        } => {
            let mut settings = crate::config::read_settings()?;
            let entry = if command_or_url.starts_with("http://")
                || command_or_url.starts_with("https://")
            {
                json!({"url":command_or_url})
            } else {
                json!({"command":command_or_url,"args":args})
            };
            settings
                .as_object_mut()
                .unwrap()
                .entry("mcp_servers")
                .or_insert_with(|| json!({}));
            settings["mcp_servers"][&name] = entry;
            crate::config::write_settings(&settings)?;
            println!("added MCP server {name}");
        }
        McpCmd::Remove { name } => {
            let mut settings = crate::config::read_settings()?;
            if let Some(map) = settings
                .get_mut("mcp_servers")
                .and_then(Value::as_object_mut)
            {
                map.remove(&name);
            }
            crate::config::write_settings(&settings)?;
            println!("removed MCP server {name}");
        }
        McpCmd::Tools { server, tool } => {
            let tools = crate::mcp::tools(&server, tool.as_deref()).await?;
            println!("{}", serde_json::to_string_pretty(&tools)?);
        }
        McpCmd::Call {
            server,
            tool,
            arguments,
        } => {
            let args: Value = serde_json::from_str(&arguments).context("arguments must be JSON")?;
            println!("{}", crate::mcp::call(&server, &tool, args).await?);
        }
        McpCmd::Daemon { .. } => {
            eprintln!("the persistent MCP daemon is managed automatically");
            return Ok(2);
        }
    }
    Ok(0)
}

async fn cmd_trace(request: Option<usize>, verify: bool, session: Option<String>) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let dir = if let Some(id) = session {
        crate::session::find(Some(&id), &cwd)
            .ok()
            .and_then(|root| {
                let name = root.file_name()?.to_str()?;
                let t = crate::fs_util::freehand_home().join("trace").join(name);
                t.join("requests.jsonl").exists().then_some(t)
            })
            .or_else(|| crate::calltrace::latest_trace(&cwd))
            .context("session has no call trace")?
    } else {
        crate::calltrace::latest_trace(&cwd).context("no session here has a call trace")?
    };
    let mut records = Vec::new();
    let file = std::fs::File::open(dir.join("requests.jsonl"))?;
    for line in std::io::BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(&line)?;
        if v.get("kind").and_then(Value::as_str) == Some("request") {
            records.push(v);
        }
    }
    if records.is_empty() {
        eprintln!("{} has no call trace", dir.display());
        return Ok(1);
    }
    if let Some(n) = request {
        let Some(rec) = records
            .iter()
            .find(|r| r.get("n").and_then(Value::as_u64) == Some(n as u64))
        else {
            eprintln!(
                "No request {n}; this session has 1 to {}.",
                records
                    .iter()
                    .filter_map(|r| r.get("n").and_then(Value::as_u64))
                    .max()
                    .unwrap_or(0)
            );
            return Ok(1);
        };
        println!(
            "{}",
            serde_json::to_string_pretty(rec.get("raw").unwrap_or(&Value::Null))?
        );
        return Ok(0);
    }
    if verify {
        let result = crate::calltrace::verify(&dir)?;
        if result.bad.is_empty() {
            println!(
                "{} of {} requests rebuild exactly as sent",
                result.exact, result.total
            );
        } else {
            println!(
                "{} of {} requests rebuild exactly as sent; these do not: {}",
                result.exact,
                result.total,
                result
                    .bad
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        return Ok(if result.bad.is_empty() { 0 } else { 1 });
    }
    println!(
        "{} · {} requests",
        dir.file_name().and_then(|n| n.to_str()).unwrap_or("trace"),
        records.len()
    );
    println!("{:>4}  {:>4}  {:>5}  bytes", "#", "turn", "items");
    for rec in records {
        println!(
            "{:>4}  {:>4}  {:>5}  {}",
            rec.get("n").and_then(Value::as_u64).unwrap_or(0),
            rec.get("turn").and_then(Value::as_u64).unwrap_or(0),
            rec.get("items")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0),
            rec.get("bytes").and_then(Value::as_u64).unwrap_or(0)
        );
    }
    println!(
        "freehand trace ID --request N prints a request exactly as sent; --verify checks them all."
    );
    Ok(0)
}

pub async fn run() -> Result<i32> {
    let cli = Cli::parse();
    if let Some(cmd) = cli.command {
        return match cmd {
            Commands::Login {
                service,
                key,
                new_account,
            } => cmd_login(service, key, new_account).await,
            Commands::Logout { service } => cmd_logout(service).await,
            Commands::Status => {
                let cwd = std::env::current_dir()?;
                match crate::session::find(None, &cwd) {
                    Ok(root) => {
                        println!("session: {}", root.display());
                        if let Ok(cfg) = crate::session::load_config(&root) {
                            println!(
                                "model: {}",
                                cfg.get("model").and_then(Value::as_str).unwrap_or("")
                            );
                            println!(
                                "provider: {}",
                                cfg.get("provider").and_then(Value::as_str).unwrap_or("")
                            )
                        }
                        Ok(0)
                    }
                    Err(e) => {
                        eprintln!("{e}");
                        Ok(1)
                    }
                }
            }
            Commands::Models { provider, sync } => {
                if sync {
                    println!(
                        "model catalog sync is not implemented yet; using built-in pricing/context table"
                    )
                }
                let provider_name = provider.unwrap_or_else(|| "all".into());
                for k in crate::meter::pricing_keys() {
                    println!("{k}")
                }
                eprintln!("provider filter: {provider_name}");
                Ok(0)
            }
            Commands::Sessions { command } => match command {
                SessionsCmd::List => {
                    for s in crate::session::list_fast() {
                        println!(
                            "{}\t{}\t{}\t{}",
                            s.get("id").and_then(Value::as_str).unwrap_or(""),
                            s.get("created").and_then(Value::as_str).unwrap_or(""),
                            s.get("title")
                                .or_else(|| s.get("preview"))
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                            s.get("cwd").and_then(Value::as_str).unwrap_or("")
                        );
                    }
                    Ok(0)
                }
                SessionsCmd::Export {
                    session,
                    format,
                    output,
                } => {
                    let root = crate::session::find(session.as_deref(), &std::env::current_dir()?)?;
                    let path =
                        crate::export::export(&root, format.as_deref().unwrap_or("md"), output)?;
                    println!("{}", path.display());
                    Ok(0)
                }
                SessionsCmd::Rm { session } => {
                    let root = crate::session::find(Some(&session), &std::env::current_dir()?)?;
                    let dest = crate::session::trash(&root)?;
                    println!("moved to {}", dest.display());
                    Ok(0)
                }
            },
            Commands::Trace {
                request,
                verify,
                session,
            } => cmd_trace(request, verify, session).await,
            Commands::Skills => {
                for (name, desc, path) in crate::commands::skills_list(&std::env::current_dir()?) {
                    println!("{name}\t{desc}\t{}", path.display())
                }
                Ok(0)
            }
            Commands::Mcp { command } => cmd_mcp(command).await,
            Commands::Stats { json } => {
                let r = crate::stats::report();
                if json {
                    println!("{}", serde_json::to_string_pretty(&r)?)
                } else {
                    print!("{}", crate::stats::format_report(&r))
                }
                Ok(0)
            }
            Commands::Doctor => cmd_doctor(),
            Commands::Gc => {
                let trash = crate::fs_util::freehand_home().join("trash");
                let cutoff =
                    std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
                let mut removed = 0;
                if let Ok(rd) = std::fs::read_dir(&trash) {
                    for e in rd.flatten() {
                        if e.metadata()
                            .and_then(|m| m.modified())
                            .is_ok_and(|t| t < cutoff)
                        {
                            let _ = std::fs::remove_dir_all(e.path());
                            removed += 1
                        }
                    }
                }
                println!("removed {removed} old trash entries");
                Ok(0)
            }
            Commands::Check => cmd_check(),
            Commands::Version => {
                println!("freehand {}", crate::VERSION);
                Ok(0)
            }
        };
    }
    if cli.print_task.is_some() {
        run_print(&cli).await
    } else {
        run_interactive(&cli).await
    }
}
