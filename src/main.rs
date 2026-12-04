use serde_json::{json, Value};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Config {
    token: String,
    admin: u64,
    gh_token: String,
    repo: String,
    run_id: String,
    git_ref: String,
    workflow: String,
    work: PathBuf,
    state: PathBuf,
    job_start: u64,
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

impl Config {
    fn from_env() -> Result<Self, String> {
        let token = env::var("TG_BOT_TOKEN").map_err(|_| "TG_BOT_TOKEN is not set".to_string())?;
        let admin: u64 = env::var("TG_ADMIN_ID")
            .map_err(|_| "TG_ADMIN_ID is not set".to_string())?
            .trim()
            .parse()
            .map_err(|_| "TG_ADMIN_ID must be a numeric Telegram user id".to_string())?;
        let work = PathBuf::from(env_or("RUNNER_TEMP", "/tmp")).join("state-work");
        Ok(Self {
            token,
            admin,
            gh_token: env_or("GH_TOKEN", ""),
            repo: env_or("GITHUB_REPOSITORY", ""),
            run_id: env_or("GITHUB_RUN_ID", ""),
            git_ref: env_or("GITHUB_REF_NAME", "main"),
            workflow: env_or("TG_WORKFLOW_FILE", "terminal.yml"),
            work,
            state: PathBuf::from(env_or("STATE_DIR", "/mnt/state")),
            job_start: env_or("JOB_START", "0").parse().unwrap_or(0),
        })
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn http_json(method: &str, url: &str, body: &Value, headers: &[(&str, String)]) -> Result<Value, String> {
    let mut req = ureq::request(method, url)
        .set("Content-Type", "application/json")
        .set("User-Agent", "terminal-tg-bot/0.1");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let result = req.send_string(&body.to_string());
    match result {
        Ok(resp) => {
            let text = resp.into_string().unwrap_or_default();
            if text.is_empty() {
                Ok(Value::Null)
            } else {
                serde_json::from_str(&text).map_err(|e| format!("invalid JSON: {e}"))
            }
        }
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {code}: {}", &text.chars().take(300).collect::<String>()))
        }
        Err(e) => Err(format!("network error: {e}")),
    }
}

fn tg(cfg: &Config, method: &str, body: &Value) -> Result<Value, String> {
    http_json(
        "POST",
        &format!("https://api.telegram.org/bot{}/{}", cfg.token, method),
        body,
        &[],
    )
}

fn gh(cfg: &Config, method: &str, path: &str, body: &Value) -> Result<Value, String> {
    if cfg.gh_token.is_empty() || cfg.repo.is_empty() {
        return Err("GitHub token or repository is missing".into());
    }
    http_json(
        method,
        &format!("https://api.github.com{}", path),
        body,
        &[
            ("Authorization", format!("Bearer {}", cfg.gh_token)),
            ("Accept", "application/vnd.github+json".into()),
            ("X-GitHub-Api-Version", "2022-11-28".into()),
        ],
    )
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn links_text(cfg: &Config) -> String {
    let fixed = read_trimmed(&cfg.work.join("public-url"));
    let quick = read_trimmed(&cfg.work.join("quick-url"));
    let mut out = String::new();
    match fixed {
        Some(u) => out.push_str(&format!("Fixed: {u}\n")),
        None => out.push_str("Fixed: unavailable\n"),
    }
    match quick {
        Some(u) => out.push_str(&format!("Fast: {u}\n")),
        None => {}
    }
    if out.is_empty() {
        out.push_str("No terminal URL found yet.");
    }
    out
}

fn status_text(cfg: &Config) -> String {
    let uptime = if cfg.job_start > 0 { now().saturating_sub(cfg.job_start) } else { 0 };
    let mut out = format!(
        "Repo: {}\nRun: {}\nRef: {}\nUptime: {}m {}s\n",
        cfg.repo,
        cfg.run_id,
        cfg.git_ref,
        uptime / 60,
        uptime % 60
    );
    out.push_str(&links_text(cfg));
    out
}

fn help_text() -> String {
    "Terminal bot commands:\n\
     /links - current terminal URLs\n\
     /status - run status and uptime\n\
     /save - request a state snapshot\n\
     /restart - start a fresh run and stop this one\n\
     /stop - stop the current run\n\
     /help - this message"
        .into()
}

fn keyboard() -> Value {
    json!({
        "inline_keyboard": [
            [{"text": "Links", "callback_data": "links"}, {"text": "Status", "callback_data": "status"}],
            [{"text": "Save", "callback_data": "save"}, {"text": "Restart", "callback_data": "restart"}, {"text": "Stop", "callback_data": "stop"}]
        ]
    })
}

fn send(cfg: &Config, text: &str, with_keyboard: bool) {
    let mut body = json!({"chat_id": cfg.admin, "text": text, "disable_web_page_preview": true});
    if with_keyboard {
        body["reply_markup"] = keyboard();
    }
    if let Err(e) = tg(cfg, "sendMessage", &body) {
        eprintln!("sendMessage failed: {e}");
    }
}

fn cancel_run(cfg: &Config) -> Result<String, String> {
    gh(
        cfg,
        "POST",
        &format!("/repos/{}/actions/runs/{}/cancel", cfg.repo, cfg.run_id),
        &json!({}),
    )?;
    Ok("Current run is being stopped; final save will run.".into())
}

fn restart_run(cfg: &Config) -> Result<String, String> {
    gh(
        cfg,
        "POST",
        &format!("/repos/{}/actions/workflows/{}/dispatches", cfg.repo, cfg.workflow),
        &json!({"ref": cfg.git_ref}),
    )?;
    let note = "A fresh run was dispatched. Stopping this run so it can take over.".to_string();
    let cancel = cancel_run(cfg);
    match cancel {
        Ok(_) => Ok(note),
        Err(e) => Ok(format!("{note}\n(but stopping this run failed: {e})")),
    }
}

fn handle_command(cfg: &Config, command: &str) {
    match command {
        "start" | "help" => send(cfg, &help_text(), true),
        "links" => send(cfg, &links_text(cfg), true),
        "status" => send(cfg, &status_text(cfg), true),
        "save" => {
            let marker = cfg.state.join("workspaces/.save-now");
            let result = fs::create_dir_all(marker.parent().unwrap())
                .and_then(|_| fs::write(&marker, b""))
                .map(|_| "Snapshot requested; autosave will pick it up.".to_string())
                .unwrap_or_else(|e| format!("Could not request a snapshot: {e}"));
            send(cfg, &result, false);
        }
        "stop" => {
            let text = cancel_run(cfg).unwrap_or_else(|e| format!("Stop failed: {e}"));
            send(cfg, &text, false);
        }
        "restart" => {
            let text = restart_run(cfg).unwrap_or_else(|e| format!("Restart failed: {e}"));
            send(cfg, &text, false);
        }
        _ => send(cfg, "Unknown command. Use /help.", false),
    }
}

fn handle_update(cfg: &Config, update: &Value) {
    if let Some(message) = update.get("message") {
        let from_admin = message.pointer("/from/id").and_then(Value::as_u64) == Some(cfg.admin);
        if !from_admin {
            return; // everyone else is ignored completely
        }
        if let Some(text) = message.get("text").and_then(Value::as_str) {
            let cmd = text.trim().trim_start_matches('/').split('@').next().unwrap_or("");
            let cmd = cmd.split_whitespace().next().unwrap_or("").to_lowercase();
            if !cmd.is_empty() {
                handle_command(cfg, &cmd);
            }
        }
        return;
    }
    if let Some(callback) = update.get("callback_query") {
        let from_admin = callback.pointer("/from/id").and_then(Value::as_u64) == Some(cfg.admin);
        if let Some(id) = callback.get("id").and_then(Value::as_str) {
            let _ = tg(cfg, "answerCallbackQuery", &json!({"callback_query_id": id}));
        }
        if !from_admin {
            return;
        }
        if let Some(data) = callback.get("data").and_then(Value::as_str) {
            handle_command(cfg, data);
        }
    }
}

fn main() {
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("terminal-tg-bot started for {} (admin {})", cfg.repo, cfg.admin);
    send(&cfg, &format!("Terminal is up.\n{}", links_text(&cfg)), true);

    let mut offset: i64 = 0;
    loop {
        let updates = tg(
            &cfg,
            "getUpdates",
            &json!({"offset": offset, "timeout": 50, "allowed_updates": ["message", "callback_query"]}),
        );
        match updates {
            Ok(value) => {
                if value.get("ok").and_then(Value::as_bool) != Some(true) {
                    eprintln!("getUpdates not ok: {value}");
                    thread::sleep(Duration::from_secs(3));
                    continue;
                }
                if let Some(list) = value.get("result").and_then(Value::as_array) {
                    for update in list {
                        if let Some(id) = update.get("update_id").and_then(Value::as_i64) {
                            offset = id + 1;
                        }
                        handle_update(&cfg, update);
                    }
                }
            }
            Err(e) => {
                eprintln!("getUpdates failed: {e}; retrying");
                thread::sleep(Duration::from_secs(3));
            }
        }
    }
}
