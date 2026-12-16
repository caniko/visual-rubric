use std::fs::OpenOptions;
use std::io::{BufRead as _, BufReader, Write as _};

fn main() {
    let mode = std::env::var("FAKE_CODEX_ACP_MODE").unwrap_or_else(|_| "quota".to_string());
    if mode == "crash" {
        eprintln!("fake codex-acp crash requested");
        std::process::exit(2);
    }
    if let Ok(path) = std::env::var("FAKE_CODEX_ACP_SPAWN_LOG") {
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "spawn"));
    }
    if let Ok(path) = std::env::var("FAKE_CODEX_ACP_PID_LOG") {
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "{}", std::process::id()));
    }
    if let Ok(path) = std::env::var("FAKE_CODEX_ACP_ARG_LOG") {
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| {
                writeln!(file, "{}", std::env::args().collect::<Vec<_>>().join("\n"))
            });
    }
    if let Ok(path) = std::env::var("FAKE_CODEX_ACP_CWD_LOG") {
        if let Ok(cwd) = std::env::current_dir() {
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{}", cwd.display()));
        }
    }
    if let Ok(path) = std::env::var("FAKE_CODEX_ACP_ENV_LOG") {
        let value = std::env::var("FAKE_CODEX_ACP_LOG_ENV_KEY")
            .ok()
            .and_then(|key| std::env::var(key).ok())
            .or_else(|| std::env::var("FAKE_CODEX_ACP_CUSTOM_ENV").ok());
        if let Some(value) = value {
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| writeln!(file, "{value}"));
        }
    }

    let model_switch = matches!(
        mode.as_str(),
        "effort-added" | "effort-removed" | "effort-after-mode"
    );
    let model_options = |model, effort: &[&str]| {
        let mut options = vec![
            serde_json::json!({"id": "model", "name": "Model", "type": "select", "currentValue": model,
                "options": [{"value": "default", "name": "Default"}, {"value": "custom-model", "name": "Custom"}]}),
            serde_json::json!({"id": "mode", "name": "Mode", "type": "select", "currentValue": "plan",
                "options": [{"value": "plan", "name": "Plan"}]}),
        ];
        if let Some(current) = effort.first() {
            options.push(
                serde_json::json!({"id": "effort", "name": "Effort", "type": "select",
                "currentValue": current, "options": effort.iter().map(|value|
                    serde_json::json!({"value": value, "name": value})).collect::<Vec<_>>()}),
            );
        }
        options
    };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in BufReader::new(stdin.lock()).lines() {
        let Ok(line) = line else {
            return;
        };
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            return;
        };
        let id = msg["id"].clone();
        let method = msg["method"].as_str().unwrap_or_default();
        if mode == "loud_stderr_pass" {
            let mut stderr = std::io::stderr().lock();
            let chunk = [b'E'; 4096];
            for _ in 0..72 {
                let _ = stderr.write_all(&chunk);
            }
            let _ = stderr.flush();
        }
        if (mode == "hang_init" && method == "initialize")
            || (mode == "hang_prompt" && method == "session/prompt")
        {
            std::thread::sleep(std::time::Duration::from_secs(30));
            return;
        }
        let response = match method {
            "initialize" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }),
            "session/new" if model_switch => serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "result": {"sessionId": "fake-session", "configOptions": model_options(
                    "default", if mode == "effort-removed" { &["high"] } else { &[] }
                )}
            }),
            "session/new" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "sessionId": "fake-session",
                    "configOptions": [
                        {"id": "model", "name": "Model", "type": "select", "currentValue": "default", "options": []},
                        {"id": "reasoning_effort", "name": "Reasoning", "type": "select", "currentValue": "medium", "options": []},
                        {"id": "mode", "name": "Mode", "type": "select", "currentValue": "read-only", "options": []}
                    ]
                }
            }),
            "session/set_config_option" | "session/set_mode" => {
                if let Ok(path) = std::env::var("FAKE_CODEX_ACP_CONFIG_LOG") {
                    let _ = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .and_then(|mut file| {
                            writeln!(
                                file,
                                "{}",
                                serde_json::to_string(&msg["params"]).unwrap_or_default()
                            )
                        });
                }
                let config_id = msg["params"]["configId"].as_str();
                let value = msg["params"]["value"].as_str();
                let result = match (mode.as_str(), config_id, value) {
                    ("effort-added", Some("model"), Some("custom-model"))
                    | ("effort-after-mode", Some("mode"), Some("plan")) => serde_json::json!({
                        "configOptions": model_options("custom-model", &["low", "medium", "high"])
                    }),
                    (_, Some("model"), Some("custom-model")) if model_switch => serde_json::json!({
                        "configOptions": model_options("custom-model", &[])
                    }),
                    (_, Some("mode"), Some("plan")) if model_switch => {
                        serde_json::json!({"configOptions": []})
                    }
                    ("effort-added" | "effort-after-mode", Some("effort"), Some("high")) => {
                        serde_json::json!({})
                    }
                    _ if model_switch => serde_json::Value::Null,
                    _ => serde_json::json!({}),
                };
                if result.is_null() {
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32602, "message": "unexpected config option"
                    }})
                } else {
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
                }
            }
            "session/prompt" if mode == "prompt_crash" => {
                eprintln!("fake codex-acp prompt crash requested");
                std::process::exit(3);
            }
            "session/prompt"
                if model_switch
                    || mode == "pass"
                    || mode == "loud_stderr_pass"
                    || mode == "fail"
                    || mode == "chunks"
                    || mode == "malformed" =>
            {
                let session_id = msg["params"]["sessionId"]
                    .as_str()
                    .unwrap_or("fake-session");
                if let Ok(path) = std::env::var("FAKE_CODEX_ACP_PROMPT_LOG") {
                    if let Some(prompt) = msg["params"]["prompt"][0]["text"].as_str() {
                        let _ = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                            .and_then(|mut file| writeln!(file, "{prompt}"));
                    }
                }
                if let Ok(path) = std::env::var("FAKE_CODEX_ACP_PROMPT_KIND_LOG") {
                    let has_image = msg["params"]["prompt"]
                        .as_array()
                        .map(|items| items.iter().any(|item| item["type"] == "image"))
                        .unwrap_or(false);
                    let _ = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .and_then(|mut file| writeln!(file, "has_image={has_image}"));
                }
                let chunks: Vec<&str> = match mode.as_str() {
                    "fail" => vec![
                        "{\"verdict\":\"fail\",\"reason\":\"fake fail\",\"anomalies\":[\"bad\"]}",
                    ],
                    "chunks" => vec![
                        "{\"verdict\":\"pass\",",
                        "\"reason\":\"chunked\",",
                        "\"anomalies\":[]}",
                    ],
                    "malformed" => vec!["not json"],
                    _ => vec!["{\"verdict\":\"pass\",\"reason\":\"fake pass\",\"anomalies\":[]}"],
                };
                for chunk in chunks {
                    let update = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {
                                    "text": chunk
                                }
                            }
                        }
                    });
                    let _ = serde_json::to_writer(&mut stdout, &update);
                    let _ = stdout.write_all(b"\n");
                    let _ = stdout.flush();
                }
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {}
                })
            }
            "session/prompt" if mode == "rate_limit" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": "rate limit reached",
                        "retry_after": 3
                    }
                }
            ),
            "session/prompt" => serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": "usage limit reached"
                    }
                }
            ),
            _ => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("unknown method {method}")
                }
            }),
        };
        let _ = serde_json::to_writer(&mut stdout, &response);
        let _ = stdout.write_all(b"\n");
        let _ = stdout.flush();
    }
}
