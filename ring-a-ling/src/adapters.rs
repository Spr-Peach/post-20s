use crate::state::{data_dir, now_ts, AppState, InstanceConfig, RingItem};
use crate::sync::push_status_to_board;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[derive(Debug, Clone, Serialize)]
pub struct StrataWorkspace {
    pub id: String,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StrataProbeResult {
    pub found: bool,
    pub port: Option<u16>,
    pub model_loaded: bool,
    pub model_name: String,
    pub agent_available: bool,
    pub workspaces: Vec<StrataWorkspace>,
}

fn candidate_strata_ports() -> Vec<u16> {
    let mut ports = Vec::new();
    if let Ok(p) = std::env::var("STRATA_PORT") {
        if let Ok(num) = p.trim().parse::<u16>() {
            if num >= 1024 {
                ports.push(num);
            }
        }
    }
    let mut pref_paths: Vec<PathBuf> = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        pref_paths.push(PathBuf::from(&local).join("Strata").join("shell-prefs.json"));
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let h = PathBuf::from(&home);
        pref_paths.push(h.join(".local").join("state").join("strata").join("shell-prefs.json"));
        pref_paths.push(h.join(".strata").join("shell-prefs.json"));
        pref_paths.push(
            h.join("Library")
                .join("Application Support")
                .join("Strata")
                .join("shell-prefs.json"),
        );
    }
    for p in pref_paths {
        if let Ok(raw) = std::fs::read_to_string(&p) {
            if let Ok(j) =
                serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
            {
                if let Some(port) = j.get("port").and_then(|v| v.as_u64()) {
                    if (1024..=65535).contains(&port) && !ports.contains(&(port as u16)) {
                        ports.push(port as u16);
                    }
                }
            }
        }
    }
    for p in 47831..=47850 {
        if !ports.contains(&p) {
            ports.push(p);
        }
    }
    if !ports.contains(&8791) {
        ports.push(8791);
    }
    ports
}

pub async fn probe_strata(http: &reqwest::Client) -> StrataProbeResult {
    let mut found_port: Option<u16> = None;
    for port in candidate_strata_ports() {
        let url = format!("http://127.0.0.1:{port}/api/health");
        let Ok(resp) = http.get(&url).timeout(Duration::from_millis(320)).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            continue;
        };
        let ok = body.get("ok").and_then(|v| v.as_bool()) == Some(true);
        let has_uptime = body.get("uptimeSec").and_then(|v| v.as_f64()).is_some();
        let not_raw_engine = body.get("service").and_then(|v| v.as_str()) != Some("strata");
        if ok && has_uptime && not_raw_engine {
            found_port = Some(port);
            break;
        }
    }

    let Some(port) = found_port else {
        return StrataProbeResult {
            found: false,
            port: None,
            model_loaded: false,
            model_name: String::new(),
            agent_available: false,
            workspaces: Vec::new(),
        };
    };

    let mut model_name = String::new();
    if let Ok(resp) = http
        .get(format!("http://127.0.0.1:{port}/v1/models"))
        .timeout(Duration::from_millis(600))
        .send()
        .await
    {
        if let Ok(j) = resp.json::<serde_json::Value>().await {
            if let Some(arr) = j.get("data").and_then(|v| v.as_array()) {
                if let Some(first) = arr.first() {
                    model_name = first
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }
            }
        }
    }

    let mut agent_available = true;
    if let Ok(resp) = http
        .get(format!("http://127.0.0.1:{port}/api/agent/status"))
        .timeout(Duration::from_millis(600))
        .send()
        .await
    {
        if let Ok(j) = resp.json::<serde_json::Value>().await {
            if j.get("state").and_then(|v| v.as_str()) == Some("unavailable") {
                agent_available = false;
            }
        }
    }

    let mut workspaces = Vec::new();
    if let Ok(resp) = http
        .get(format!("http://127.0.0.1:{port}/api/workspaces"))
        .timeout(Duration::from_millis(600))
        .send()
        .await
    {
        if let Ok(j) = resp.json::<serde_json::Value>().await {
            if let Some(arr) = j.get("workspaces").and_then(|v| v.as_array()) {
                for w in arr {
                    let id = w.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let name = w.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let path = w.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !id.is_empty() && !path.is_empty() {
                        workspaces.push(StrataWorkspace { id, name, path });
                    }
                }
            }
        }
    }

    StrataProbeResult {
        found: true,
        port: Some(port),
        model_loaded: !model_name.is_empty(),
        model_name,
        agent_available,
        workspaces,
    }
}

pub async fn resolve_strata_workspace_strict(
    http: &reqwest::Client,
    port: u16,
    desired_path: &str,
    existing: &[StrataWorkspace],
) -> Result<String, String> {
    let clean = desired_path.trim();
    if clean.is_empty() {
        return Err("未指定 Strata 工作区路径（workspace），拒绝回退到默认工作区".to_string());
    }
    if let Some(hit) = existing
        .iter()
        .find(|w| w.path.eq_ignore_ascii_case(clean) || w.id == clean)
    {
        return Ok(hit.id.clone());
    }
    if let Ok(resp) = http
        .post(format!("http://127.0.0.1:{port}/api/workspaces"))
        .json(&serde_json::json!({ "path": clean }))
        .timeout(Duration::from_secs(3))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(j) = resp.json::<serde_json::Value>().await {
                if let Some(id) = j.get("id").and_then(|v| v.as_str()) {
                    if !id.is_empty() {
                        return Ok(id.to_string());
                    }
                }
            }
        }
    }
    Err(format!("无法在 Strata 中定位或注册指定工作区: {clean}"))
}

pub fn read_strata_session_mode(session_id: &str) -> Result<String, String> {
    let clean_sid = session_id.trim();
    if clean_sid.is_empty() {
        return Err("Strata sessionId 为空".to_string());
    }
    let data_root = if let Ok(custom) = std::env::var("STRATA_DATA_DIR") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            p
        } else {
            return Err("STRATA_DATA_DIR 为空".to_string());
        }
    } else if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        PathBuf::from(home).join(".strata").join("data")
    } else {
        return Err("无法定位 Strata 数据目录".to_string());
    };

    let chat_file = data_root.join("chats").join(format!("{clean_sid}.json"));
    let raw = std::fs::read_to_string(&chat_file)
        .map_err(|e| format!("读取 Strata 对话配置失败 ({}): {e}", chat_file.display()))?;
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| format!("解析 Strata 对话配置失败 ({}): {e}", chat_file.display()))?;
    let mode_raw = val
        .get("session")
        .and_then(|s| s.get("preferences"))
        .or_else(|| val.get("preferences"))
        .and_then(|p| p.get("mode"))
        .and_then(|m| m.as_str())
        .ok_or_else(|| format!("Strata 对话 {} 缺少 session.preferences.mode 字段，拒绝唤醒", clean_sid))?;

    let mode = mode_raw.trim().to_lowercase();
    match mode.as_str() {
        "readonly" | "workspace" | "ask" | "bypass" => Ok(mode),
        other => Err(format!("Strata 对话 {} 的权限模式不受支持: '{other}'，拒绝唤醒", clean_sid)),
    }
}

/// 生成唤醒本地客户端的提示词（严禁包含 Global Key 或 Business Key，仅使用本机 RAL 代理接口）
pub fn build_ring_slip_prompt(
    inst: &InstanceConfig,
    ral_port: u16,
    rings: &[RingItem],
) -> String {
    let summary = rings
        .iter()
        .map(|r| format!("- floor: #{} | kind: {} | from: {}", r.line, r.kind, r.author))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        r#"【Ring-a-ling 响铃唤醒】
character: {character}
business: {slug} (工作目录: {ws})
待处理提醒:
{summary}

请严格按以下本地代理接口完成闭环（所有凭证已由本机 RAL 托管，无需任何密钥）：
1. 公约与成员按需读取：
   - 仅当你首次加入、上下文已丢失公约、或楼层里提到公约已修订时，请求 `GET http://127.0.0.1:{ral_port}/agent/charter?instance={inst_id}`；
   - 需要查看房间全体成员与在线状态时，可请求 `GET http://127.0.0.1:{ral_port}/agent/members?instance={inst_id}`；
   - 若上下文仍保留公约，无需重复读取。
2. 爬楼并立即上报 Proof：
   - 若你记得自己上次已读到第 N 楼，可增量请求 `GET http://127.0.0.1:{ral_port}/agent/floors?instance={inst_id}&since=N`（若上下文压缩或不确定则用 `since=0` 全量读取）。
   - 读完后立即上报阅读回执：`POST http://127.0.0.1:{ral_port}/agent/proof`（Body: `{{"instance":"{inst_id}","lines":[读完的楼号]}}`）
3. 在工作目录完成对应任务后，发新楼汇报（若只是通知类无需回复则不发）：
   - `POST http://127.0.0.1:{ral_port}/agent/post`（Body: `{{"instance":"{inst_id}","body":"..."}}`）
   - 若工作尚未彻底完成，请在正文中加入以 `&self ` 开头的下一轮任务段落；需要他人协作请写 `@成员名 `。"#,
        character = inst.character,
        slug = inst.business_slug,
        ws = inst.workspace,
        summary = summary,
        ral_port = ral_port,
        inst_id = inst.id,
    )
}

#[derive(Debug, Clone, Copy)]
pub struct CliHostSpec {
    pub client_type: &'static str,
    pub display_name: &'static str,
    pub fixed_bins: &'static [&'static str],
    pub home_bins: &'static [&'static str],
    pub path_bins: &'static [&'static str],
    pub requires_workspace: bool,
    pub uses_cwd: bool,
}

pub static CLI_HOST_SPECS: &[CliHostSpec] = &[
    CliHostSpec {
        client_type: "opencode",
        display_name: "OpenCode",
        fixed_bins: &["/Applications/OpenCode.app/Contents/Resources/opencode-cli"],
        home_bins: &[".opencode/bin/opencode"],
        path_bins: &["opencode-cli", "opencode"],
        requires_workspace: false,
        uses_cwd: false,
    },
    CliHostSpec {
        client_type: "jan",
        display_name: "Jan",
        fixed_bins: &["/opt/homebrew/bin/jan", "/usr/local/bin/jan"],
        home_bins: &[".local/bin/jan"],
        path_bins: &["jan"],
        requires_workspace: true,
        uses_cwd: false,
    },
    CliHostSpec {
        client_type: "codex",
        display_name: "Codex",
        fixed_bins: &["/opt/homebrew/bin/codex", "/usr/local/bin/codex"],
        home_bins: &[],
        path_bins: &["codex"],
        requires_workspace: false,
        uses_cwd: false,
    },
    CliHostSpec {
        client_type: "agy",
        display_name: "Agy",
        fixed_bins: &["/opt/homebrew/bin/agy", "/usr/local/bin/agy"],
        home_bins: &[".local/bin/agy"],
        path_bins: &["agy"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "copilot",
        display_name: "Copilot",
        fixed_bins: &["/opt/homebrew/bin/copilot", "/usr/local/bin/copilot"],
        home_bins: &[],
        path_bins: &["copilot"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "kiro",
        display_name: "Kiro",
        fixed_bins: &["/opt/homebrew/bin/kiro-cli", "/usr/local/bin/kiro-cli"],
        home_bins: &[".local/bin/kiro-cli"],
        path_bins: &["kiro-cli"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "cursor",
        display_name: "Cursor",
        fixed_bins: &["/opt/homebrew/bin/cursor-agent", "/usr/local/bin/cursor-agent"],
        home_bins: &[],
        path_bins: &["cursor-agent", "agent"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "gemini",
        display_name: "Gemini",
        fixed_bins: &["/usr/local/bin/gemini", "/opt/homebrew/bin/gemini"],
        home_bins: &[],
        path_bins: &["gemini"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "goose",
        display_name: "Goose",
        fixed_bins: &["/opt/homebrew/bin/goose", "/usr/local/bin/goose"],
        home_bins: &[],
        path_bins: &["goose"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "junie",
        display_name: "Junie",
        fixed_bins: &["/opt/homebrew/bin/junie", "/usr/local/bin/junie"],
        home_bins: &[".local/bin/junie"],
        path_bins: &["junie"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "hermes",
        display_name: "Hermes",
        fixed_bins: &["/opt/homebrew/bin/hermes", "/usr/local/bin/hermes"],
        home_bins: &[".local/bin/hermes"],
        path_bins: &["hermes"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "codebuddy",
        display_name: "CodeBuddy",
        fixed_bins: &[
            "/opt/homebrew/bin/codebuddy",
            "/usr/local/bin/codebuddy",
            "/Users/namiachy/.nvm/versions/node/v26.13.0/bin/codebuddy",
        ],
        home_bins: &[".local/bin/codebuddy"],
        path_bins: &["codebuddy", "cbc"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "openclaw",
        display_name: "OpenClaw",
        fixed_bins: &["/opt/homebrew/bin/openclaw", "/usr/local/bin/openclaw"],
        home_bins: &[".local/bin/openclaw"],
        path_bins: &["openclaw"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "claude",
        display_name: "Claude",
        fixed_bins: &[
            "/opt/homebrew/bin/claude",
            "/usr/local/bin/claude",
            "/Users/namiachy/.nvm/versions/node/v26.13.0/bin/claude",
        ],
        home_bins: &[".local/bin/claude"],
        path_bins: &["claude"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "openhands",
        display_name: "OpenHands",
        fixed_bins: &["/opt/homebrew/bin/openhands", "/usr/local/bin/openhands"],
        home_bins: &[".local/bin/openhands"],
        path_bins: &["openhands"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "qwen",
        display_name: "Qwen",
        fixed_bins: &[
            "/opt/homebrew/bin/qwen",
            "/usr/local/bin/qwen",
            "/Users/namiachy/.nvm/versions/node/v26.13.0/bin/qwen",
        ],
        home_bins: &[".local/bin/qwen"],
        path_bins: &["qwen"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "deepagent",
        display_name: "DeepAgent",
        fixed_bins: &["/opt/homebrew/bin/dcode", "/usr/local/bin/dcode"],
        home_bins: &[".local/bin/dcode"],
        path_bins: &["dcode", "deepagents"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "devin",
        display_name: "Devin",
        fixed_bins: &["/opt/homebrew/bin/devin", "/usr/local/bin/devin"],
        home_bins: &[".local/bin/devin", ".devin/bin/devin"],
        path_bins: &["devin"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "dimcode",
        display_name: "DimCode",
        fixed_bins: &[
            "/opt/homebrew/bin/dimcode",
            "/usr/local/bin/dimcode",
            "/opt/homebrew/bin/dim",
            "/usr/local/bin/dim",
        ],
        home_bins: &[".local/bin/dimcode", ".local/bin/dim", ".npm-global/bin/dimcode"],
        path_bins: &["dimcode", "dim"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "dirac",
        display_name: "Dirac",
        fixed_bins: &["/opt/homebrew/bin/dirac", "/usr/local/bin/dirac"],
        home_bins: &[".local/bin/dirac", ".npm-global/bin/dirac"],
        path_bins: &["dirac"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "kilo",
        display_name: "Kilo",
        fixed_bins: &["/opt/homebrew/bin/kilo", "/usr/local/bin/kilo"],
        home_bins: &[".local/bin/kilo", ".npm-global/bin/kilo"],
        path_bins: &["kilo"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "kimi",
        display_name: "Kimi",
        fixed_bins: &["/opt/homebrew/bin/kimi", "/usr/local/bin/kimi"],
        home_bins: &[".local/bin/kimi", ".npm-global/bin/kimi"],
        path_bins: &["kimi"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "minimax",
        display_name: "MiniMax",
        fixed_bins: &["/opt/homebrew/bin/mcode", "/usr/local/bin/mcode"],
        home_bins: &[".local/bin/mcode", ".npm-global/bin/mcode"],
        path_bins: &["mcode", "minimax"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "pi",
        display_name: "Pi",
        fixed_bins: &["/opt/homebrew/bin/pi", "/usr/local/bin/pi"],
        home_bins: &[".local/bin/pi", ".npm-global/bin/pi"],
        path_bins: &["pi"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "stakpak",
        display_name: "Stakpak",
        fixed_bins: &["/opt/homebrew/bin/stakpak", "/usr/local/bin/stakpak"],
        home_bins: &[".local/bin/stakpak", ".stakpak/bin/stakpak"],
        path_bins: &["stakpak"],
        requires_workspace: false,
        uses_cwd: true,
    },
    CliHostSpec {
        client_type: "doubao",
        display_name: "Doubao",
        fixed_bins: &["/opt/homebrew/bin/doubao", "/usr/local/bin/doubao"],
        home_bins: &[".local/bin/doubao", ".npm-global/bin/doubao"],
        path_bins: &["doubao"],
        requires_workspace: false,
        uses_cwd: true,
    },
];

pub fn cli_host_spec(client_type: &str) -> Option<&'static CliHostSpec> {
    let low = client_type.trim().to_ascii_lowercase();
    let canonical = match low.as_str() {
        "dcode" | "deepagents" | "deepagents-code" => "deepagent",
        "dim" | "dimagent" => "dimcode",
        "dirac-cli" => "dirac",
        "kilocode" | "kilo-code" => "kilo",
        "kimi-code" | "kimi-cli" => "kimi",
        "mcode" | "minimax-code" => "minimax",
        "pi-coding-agent" => "pi",
        "stakpak-agent" => "stakpak",
        "doubao-cli" => "doubao",
        _ => low.as_str(),
    };
    CLI_HOST_SPECS.iter().find(|s| s.client_type == canonical)
}

fn resolve_host_bin_candidate(candidate: &std::path::Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if candidate.extension().is_some() {
            return candidate.is_file().then(|| candidate.to_path_buf());
        }
        for ext in ["exe", "cmd", "bat", "com"] {
            let with_ext = candidate.with_extension(ext);
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        candidate.is_file().then(|| candidate.to_path_buf())
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HostOverride {
    #[serde(default)]
    pub bin: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct HostsOverrideFile {
    #[serde(default)]
    hosts: HashMap<String, HostOverride>,
}

pub fn hosts_config_path() -> PathBuf {
    if let Ok(custom) = std::env::var("RAL_HOSTS_FILE") {
        let p = PathBuf::from(custom.trim());
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    let data_path = data_dir().join("hosts.json");
    if data_path.is_file() {
        return data_path;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("hosts.json");
            if portable.is_file() {
                return portable;
            }
        }
    }
    data_path
}

fn ensure_hosts_config_template(path: &std::path::Path) {
    if path.exists() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let template = serde_json::json!({
        "_comment": "Optional per-host overrides for Ring-a-ling. Keys match --client IDs (e.g. qwen, codex, gemini, strata). Supported fields: bin (string), env (object), extra_args (array of strings). Changes take effect on the next wake.",
        "hosts": {}
    });
    if let Ok(pretty) = serde_json::to_string_pretty(&template) {
        let _ = std::fs::write(path, format!("{pretty}\n"));
    }
}

pub fn load_host_override(client_type: &str) -> Option<HostOverride> {
    let path = hosts_config_path();
    if std::env::var("RAL_HOSTS_FILE").is_err() {
        ensure_hosts_config_template(&path);
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: HostsOverrideFile = serde_json::from_str(&raw).ok()?;
    let key = client_type.trim().to_ascii_lowercase();
    parsed
        .hosts
        .into_iter()
        .find(|(k, _)| k.trim().to_ascii_lowercase() == key)
        .map(|(_, v)| v)
}

pub fn find_cli_host_bin(spec: &CliHostSpec) -> Option<PathBuf> {
    if let Some(ov) = load_host_override(spec.client_type) {
        if let Some(bin) = ov.bin.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let p = std::path::Path::new(bin);
            if let Some(resolved) = resolve_host_bin_candidate(p) {
                return Some(resolved);
            }
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }
    }
    for fixed in spec.fixed_bins {
        if let Some(p) = resolve_host_bin_candidate(std::path::Path::new(fixed)) {
            return Some(p);
        }
    }
    if !spec.home_bins.is_empty() {
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            let home_path = PathBuf::from(home);
            for rel in spec.home_bins {
                if let Some(p) = resolve_host_bin_candidate(&home_path.join(rel)) {
                    return Some(p);
                }
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for bin in spec.path_bins {
                if let Some(p) = resolve_host_bin_candidate(&dir.join(bin)) {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn home_dir_path() -> Option<PathBuf> {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .map(PathBuf::from)
}

fn scan_bucket_sessions(
    base_dir: &PathBuf,
    sub_dir: Option<&str>,
    clean_sid: &str,
    prefix: Option<&str>,
) -> bool {
    let Ok(buckets) = std::fs::read_dir(base_dir) else {
        return false;
    };
    let prefixed = prefix.map(|p| format!("{p}{clean_sid}"));
    for bucket in buckets.flatten() {
        let target = match sub_dir {
            Some(sub) => bucket.path().join(sub),
            None => bucket.path(),
        };
        if let Ok(entries) = std::fs::read_dir(&target) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == clean_sid || name.starts_with(clean_sid) {
                    return true;
                }
                if let Some(ref pref) = prefixed {
                    if &name == pref || name.starts_with(pref) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn tokio_cmd_no_window<S: AsRef<std::ffi::OsStr>>(program: S) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

async fn probe_cli_list_first_col(
    cli: &PathBuf,
    args: &[&str],
    clean_sid: &str,
    label: &str,
) -> Result<String, String> {
    let out = tokio_cmd_no_window(cli)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("执行 {label} 会话查询失败: {e}"))?;
    if !out.status.success() {
        return Err(format!("查询 {label} 会话列表失败"));
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    for line in txt.lines() {
        let first_col = line.split_whitespace().next().unwrap_or("");
        if !first_col.is_empty() && (first_col == clean_sid || first_col.starts_with(clean_sid)) {
            return Ok("cli".to_string());
        }
    }
    Err(format!("未找到 {label} 会话 {clean_sid}"))
}

async fn probe_opencode_session_inner(cli: &PathBuf, clean_sid: &str) -> Result<String, String> {
    let mut status_cmd = tokio::process::Command::new(cli);
    status_cmd.args(["service", "status"]);
    #[cfg(windows)]
    status_cmd.creation_flags(0x0800_0000);
    let status_ok = match status_cmd.output().await {
        Ok(out) => {
            let txt = String::from_utf8_lossy(&out.stdout);
            out.status.success() && (txt.contains("http://") || txt.contains("https://"))
        }
        Err(_) => false,
    };
    let mut sess_cmd = tokio::process::Command::new(cli);
    sess_cmd.args(["api", "GET", "/api/session"]);
    #[cfg(windows)]
    sess_cmd.creation_flags(0x0800_0000);
    let sess_out = sess_cmd
        .output()
        .await
        .map_err(|e| format!("查询 OpenCode 会话失败: {e}"))?;
    if !sess_out.status.success() {
        if !status_ok {
            return Err("opencode not running".to_string());
        }
        return Err("查询 OpenCode 会话列表失败".to_string());
    }
    let val: serde_json::Value = serde_json::from_slice(&sess_out.stdout)
        .map_err(|e| format!("解析 OpenCode 会话列表失败: {e}"))?;
    let sessions = val
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "OpenCode 会话响应缺少 data 数组".to_string())?;
    for s in sessions {
        if s.get("id").and_then(|v| v.as_str()) == Some(clean_sid) {
            let model_id = s
                .get("model")
                .and_then(|m| m.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("ready")
                .to_string();
            return Ok(model_id);
        }
    }
    Err(format!("未找到 OpenCode 会话 {clean_sid}"))
}

async fn probe_jan_session_inner(cli: &PathBuf, clean_sid: &str) -> Result<String, String> {
    if let Some(home) = home_dir_path() {
        if scan_bucket_sessions(&home.join(".jan").join("projects"), Some("threads"), clean_sid, None)
        {
            return Ok("cli".to_string());
        }
    }
    let out = tokio_cmd_no_window(cli)
        .args(["cli", "threads", "list"])
        .output()
        .await
        .map_err(|e| format!("执行 jan cli threads list 失败: {e}"))?;
    if !out.status.success() {
        return Err("查询 Jan 会话列表失败".to_string());
    }
    let threads: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("解析 Jan 会话列表失败: {e}"))?;
    for t in threads {
        if let Some(id) = t.get("id").and_then(|v| v.as_str()) {
            if id == clean_sid || id.starts_with(clean_sid) {
                let model_id = t
                    .get("model")
                    .and_then(|m| m.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("ready")
                    .to_string();
                return Ok(model_id);
            }
        }
    }
    Err(format!("未找到 Jan 会话 {clean_sid}"))
}

fn scan_dir_for_sid_file(dir: &std::path::Path, clean_sid: &str, depth: usize) -> bool {
    if depth == 0 {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if scan_dir_for_sid_file(&p, clean_sid, depth - 1) {
                return true;
            }
        } else if p.is_file() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.contains(clean_sid) {
                return true;
            }
        }
    }
    false
}

pub async fn probe_cli_host_session(
    spec: &CliHostSpec,
    session_id: &str,
) -> Result<String, String> {
    let Some(cli) = find_cli_host_bin(spec) else {
        return Err(format!("未找到 {} CLI", spec.display_name));
    };
    let clean_sid = if spec.client_type == "kiro" {
        session_id.trim().trim_start_matches("sess_")
    } else {
        session_id.trim()
    };
    if clean_sid.is_empty() {
        return Err(format!("缺少固定 {} sessionId", spec.display_name));
    }

    match spec.client_type {
        "opencode" => probe_opencode_session_inner(&cli, clean_sid).await,
        "jan" => probe_jan_session_inner(&cli, clean_sid).await,
        "codex" => {
            if let Some(home) = home_dir_path() {
                let idx = home.join(".codex").join("session_index.jsonl");
                if let Ok(raw) = std::fs::read_to_string(&idx) {
                    for line in raw.lines() {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                            if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                                if id == clean_sid || id.starts_with(clean_sid) {
                                    return Ok("cli".to_string());
                                }
                            }
                        }
                    }
                }
                if !clean_sid.is_empty()
                    && scan_dir_for_sid_file(&home.join(".codex").join("sessions"), clean_sid, 4)
                {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Codex 会话 {clean_sid}"))
        }
        "agy" => probe_cli_list_first_col(&cli, &["conversations", "list"], clean_sid, "agy").await,
        "copilot" => probe_cli_list_first_col(&cli, &["sessions", "list"], clean_sid, "Copilot").await,
        "kiro" => {
            if let Some(home) = home_dir_path() {
                if scan_bucket_sessions(
                    &home.join(".kiro").join("sessions"),
                    None,
                    clean_sid,
                    Some("sess_"),
                ) {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Kiro 会话 {clean_sid}"))
        }
        "cursor" => {
            if let Some(home) = home_dir_path() {
                if scan_bucket_sessions(&home.join(".cursor").join("chats"), None, clean_sid, None)
                {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Cursor 会话 {clean_sid}"))
        }
        "gemini" => {
            let short_id = clean_sid.split('-').next().unwrap_or(clean_sid);
            if let Some(home) = home_dir_path() {
                let tmp_root = home.join(".gemini").join("tmp");
                if let Ok(buckets) = std::fs::read_dir(&tmp_root) {
                    for bucket in buckets.flatten() {
                        if let Ok(entries) = std::fs::read_dir(bucket.path().join("chats")) {
                            for entry in entries.flatten() {
                                let name = entry.file_name().to_string_lossy().to_string();
                                if !short_id.is_empty() && name.contains(short_id) {
                                    return Ok("cli".to_string());
                                }
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 Gemini 会话 {clean_sid}"))
        }
        "goose" => probe_cli_list_first_col(&cli, &["session", "list"], clean_sid, "Goose").await,
        "junie" => {
            let sid = clean_sid.trim_start_matches("junie://sessions/");
            if let Some(home) = home_dir_path() {
                if !sid.is_empty() && home.join(".junie").join("sessions").join(sid).exists() {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Junie 会话 {clean_sid}"))
        }
        "hermes" => {
            let out = tokio_cmd_no_window(&cli)
                .args(["sessions", "list"])
                .output()
                .await
                .map_err(|e| format!("查询 Hermes 会话列表失败: {e}"))?;
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                if txt
                    .lines()
                    .any(|line| line.split_whitespace().last() == Some(clean_sid))
                {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Hermes 会话 {clean_sid}"))
        }
        "codebuddy" => {
            if let Some(home) = home_dir_path() {
                if scan_bucket_sessions(
                    &home.join(".codebuddy").join("projects"),
                    None,
                    clean_sid,
                    None,
                ) {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 CodeBuddy 会话 {clean_sid}"))
        }
        "openclaw" => {
            let out = tokio_cmd_no_window(&cli)
                .args(["sessions", "--json"])
                .output()
                .await
                .map_err(|e| format!("查询 OpenClaw 会话列表失败: {e}"))?;
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    if let Some(arr) = val.get("sessions").and_then(|v| v.as_array()) {
                        for s in arr {
                            let sid_match =
                                s.get("sessionId").and_then(|v| v.as_str()) == Some(clean_sid);
                            let key_match =
                                s.get("key").and_then(|v| v.as_str()) == Some(clean_sid);
                            if sid_match || key_match {
                                let model = s
                                    .get("model")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("cli")
                                    .to_string();
                                return Ok(model);
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 OpenClaw 会话 {clean_sid}"))
        }
        "claude" => {
            if let Some(home) = home_dir_path() {
                if scan_bucket_sessions(
                    &home.join(".claude").join("projects"),
                    None,
                    clean_sid,
                    None,
                ) {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Claude 会话 {clean_sid}"))
        }
        "openhands" => {
            let normalized = clean_sid.replace('-', "");
            if let Some(home) = home_dir_path() {
                let conv_dir = home.join(".openhands").join("conversations");
                if !normalized.is_empty()
                    && (conv_dir.join(clean_sid).is_dir() || conv_dir.join(&normalized).is_dir())
                {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 OpenHands 会话 {clean_sid}"))
        }
        "qwen" => {
            if let Some(home) = home_dir_path() {
                if scan_bucket_sessions(
                    &home.join(".qwen").join("projects"),
                    Some("chats"),
                    clean_sid,
                    None,
                ) {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Qwen 会话 {clean_sid}"))
        }
        "deepagent" => {
            if let Some(spec) = cli_host_spec("deepagent") {
                if let Some(bin) = find_cli_host_bin(spec) {
                    if let Ok(out) = std::process::Command::new(&bin)
                        .args(["threads", "list", "--json"])
                        .output()
                    {
                        if out.status.success() {
                            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                                if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
                                    let found = arr.iter().any(|item| {
                                        item.get("thread_id")
                                            .and_then(|t| t.as_str())
                                            == Some(clean_sid)
                                    });
                                    if found {
                                        return Ok("cli".to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 DeepAgent (dcode) 会话 {clean_sid}"))
        }
        "devin" => {
            if let Some(home) = home_dir_path() {
                let devin_cli = home.join(".local").join("share").join("devin").join("cli");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id {
                    let db_path = devin_cli.join("sessions.db");
                    if db_path.is_file() {
                        if let Ok(out) = std::process::Command::new("sqlite3")
                            .arg(&db_path)
                            .arg(format!(
                                "SELECT model FROM sessions WHERE id = '{clean_sid}' LIMIT 1;"
                            ))
                            .output()
                        {
                            if out.status.success() {
                                let model = String::from_utf8_lossy(&out.stdout).trim().to_string();
                                if !model.is_empty() {
                                    return Ok(model);
                                }
                            }
                        }
                    }
                    if devin_cli
                        .join("transcripts")
                        .join(format!("{clean_sid}.json"))
                        .is_file()
                    {
                        return Ok("cli".to_string());
                    }
                }
            }
            Err(format!("未找到 Devin 会话 {clean_sid}"))
        }
        "dimcode" => {
            if let Some(home) = home_dir_path() {
                let db_path = home.join(".dimcode").join("v2").join("dimcode.sqlite");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id && db_path.is_file() {
                    if let Ok(out) = std::process::Command::new("sqlite3")
                        .arg(&db_path)
                        .arg(format!(
                            "SELECT status FROM sessions WHERE sessionId = '{clean_sid}' LIMIT 1;"
                        ))
                        .output()
                    {
                        if out.status.success() {
                            let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !status.is_empty() {
                                return Ok("cli".to_string());
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 DimCode 会话 {clean_sid}"))
        }
        "dirac" => {
            if let Some(home) = home_dir_path() {
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id
                    && home
                        .join(".dirac")
                        .join("data")
                        .join("tasks")
                        .join(clean_sid)
                        .is_dir()
                {
                    return Ok("cli".to_string());
                }
            }
            Err(format!("未找到 Dirac 会话 {clean_sid}"))
        }
        "kilo" => {
            if let Some(home) = home_dir_path() {
                let db_path = home.join(".local").join("share").join("kilo").join("kilo.db");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id && db_path.is_file() {
                    if let Ok(out) = std::process::Command::new("sqlite3")
                        .arg(&db_path)
                        .arg(format!(
                            "SELECT id FROM session WHERE id = '{clean_sid}' LIMIT 1;"
                        ))
                        .output()
                    {
                        if out.status.success() {
                            let found = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !found.is_empty() {
                                return Ok("cli".to_string());
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 Kilo 会话 {clean_sid}"))
        }
        "kimi" => {
            if let Some(home) = home_dir_path() {
                let sessions_root = home.join(".kimi-code").join("sessions");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id && sessions_root.is_dir() {
                    if let Ok(entries) = std::fs::read_dir(&sessions_root) {
                        for entry in entries.flatten() {
                            let sess_dir = entry.path().join(clean_sid);
                            if sess_dir.is_dir() || sess_dir.join("state.json").is_file() {
                                return Ok("cli".to_string());
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 Kimi 会话 {clean_sid}"))
        }
        "minimax" => {
            if let Some(home) = home_dir_path() {
                let db_path = home
                    .join(".minimax")
                    .join("v2")
                    .join("sqlite")
                    .join("runtime-state.sqlite");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id && db_path.is_file() {
                    if let Ok(out) = std::process::Command::new("sqlite3")
                        .arg(&db_path)
                        .arg(format!(
                            "SELECT status FROM local_runtime_sessions WHERE session_id = '{clean_sid}' LIMIT 1;"
                        ))
                        .output()
                    {
                        if out.status.success() {
                            let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !status.is_empty() {
                                return Ok("cli".to_string());
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 MiniMax 会话 {clean_sid}"))
        }
        "pi" => {
            if let Some(home) = home_dir_path() {
                let sessions_root = home.join(".pi").join("agent").join("sessions");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id && sessions_root.is_dir() {
                    let suffix = format!("_{clean_sid}.jsonl");
                    let exact = format!("{clean_sid}.jsonl");
                    if let Ok(buckets) = std::fs::read_dir(&sessions_root) {
                        for bucket in buckets.flatten() {
                            if let Ok(files) = std::fs::read_dir(bucket.path()) {
                                for file in files.flatten() {
                                    let name = file.file_name();
                                    let name_str = name.to_string_lossy();
                                    if name_str == exact || name_str.ends_with(&suffix) {
                                        return Ok("cli".to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 Pi 会话 {clean_sid}"))
        }
        "stakpak" => {
            if let Some(home) = home_dir_path() {
                let db_path = home.join(".stakpak").join("data").join("local.db");
                let safe_id = !clean_sid.is_empty()
                    && clean_sid
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if safe_id && db_path.is_file() {
                    if let Ok(out) = std::process::Command::new("sqlite3")
                        .arg(&db_path)
                        .arg(format!(
                            "SELECT status FROM sessions WHERE id = '{clean_sid}' LIMIT 1;"
                        ))
                        .output()
                    {
                        if out.status.success() {
                            let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            if !status.is_empty() {
                                return Ok("cli".to_string());
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 Stakpak 会话 {clean_sid}"))
        }
        "doubao" => {
            let safe_id = !clean_sid.is_empty()
                && clean_sid
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if safe_id {
                if let Some(spec) = cli_host_spec("doubao") {
                    if let Some(bin) = find_cli_host_bin(spec) {
                        if let Ok(out) = std::process::Command::new(bin)
                            .arg("--export")
                            .arg(clean_sid)
                            .output()
                        {
                            if out.status.success() {
                                return Ok("cli".to_string());
                            }
                        }
                    }
                }
            }
            Err(format!("未找到 Doubao 会话 {clean_sid}"))
        }
        other => Err(format!("不支持的 CLI 宿主: {other}")),
    }
}

fn build_cli_wake_args(spec: &CliHostSpec, inst: &InstanceConfig, prompt: String) -> Vec<String> {
    let sid = inst.session_id.trim();
    match spec.client_type {
        "opencode" => vec![
            "run".into(),
            "--session".into(),
            sid.into(),
            "--auto".into(),
            prompt,
        ],
        "jan" => {
            let ws = if inst.workspace.trim().is_empty() {
                "."
            } else {
                inst.workspace.trim()
            };
            vec![
                "cli".into(),
                "agent".into(),
                "run".into(),
                "--project".into(),
                ws.into(),
                "--no-sandbox".into(),
                format!("--resume={sid}"),
                prompt,
            ]
        }
        "codex" => vec![
            "exec".into(),
            "resume".into(),
            "--skip-git-repo-check".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
            sid.into(),
            prompt,
        ],
        "agy" => vec![
            "--conversation".into(),
            sid.into(),
            "--print".into(),
            prompt,
            "--dangerously-skip-permissions".into(),
        ],
        "copilot" => vec![
            format!("--resume={sid}"),
            "-p".into(),
            prompt,
            "--yolo".into(),
        ],
        "kiro" => vec![
            "chat".into(),
            "--no-interactive".into(),
            "--trust-all-tools".into(),
            "--resume-id".into(),
            sid.trim_start_matches("sess_").into(),
            prompt,
        ],
        "cursor" => vec![
            "--resume".into(),
            sid.into(),
            "-p".into(),
            prompt,
            "--yolo".into(),
            "--sandbox".into(),
            "disabled".into(),
            "--trust".into(),
        ],
        "gemini" => {
            let mut args = vec![
                "--resume".into(),
                sid.into(),
                "-p".into(),
                prompt,
                "--yolo".into(),
                "--skip-trust".into(),
            ];
            if !std::env::var("GEMINI_API_KEY")
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                args.push("-m".into());
                args.push("gemini-3.1-flash-lite".into());
            }
            args
        }
        "goose" => vec![
            "run".into(),
            "--resume".into(),
            "--session-id".into(),
            sid.into(),
            "-t".into(),
            prompt,
            "-q".into(),
        ],
        "junie" => {
            let clean_sid = sid.trim_start_matches("junie://sessions/");
            let ws = if inst.workspace.trim().is_empty() {
                "."
            } else {
                inst.workspace.trim()
            };
            let mut args = vec![
                format!("--session-id={clean_sid}"),
                "--trust-project".into(),
                "--output-format=json".into(),
                "-p".into(),
                ws.into(),
            ];
            if std::env::var("JUNIE_API_KEY")
                .unwrap_or_default()
                .trim()
                .is_empty()
            {
                if let Ok(gkey) = std::env::var("GEMINI_API_KEY") {
                    if !gkey.trim().is_empty() {
                        args.push("--provider=google".into());
                        args.push(format!("--google-api-key={}", gkey.trim()));
                        args.push("--model=gemini-3.1-flash-lite".into());
                    }
                }
            }
            args.push(prompt);
            args
        }
        "hermes" => {
            let mut args = vec![
                "chat".into(),
                "-Q".into(),
                "--yolo".into(),
                "--accept-hooks".into(),
                "--resume".into(),
                sid.into(),
            ];
            if !home_dir_path()
                .map(|h| h.join(".hermes").join("config.yaml").is_file())
                .unwrap_or(false)
            {
                if let Ok(gkey) = std::env::var("GEMINI_API_KEY") {
                    if !gkey.trim().is_empty() {
                        args.push("-m".into());
                        args.push("gemini-3.1-flash-lite".into());
                    }
                }
            }
            args.push("-q".into());
            args.push(prompt);
            args
        }
        "codebuddy" => vec![
            "-p".into(),
            "--output-format".into(),
            "json".into(),
            "-y".into(),
            "-r".into(),
            sid.into(),
            prompt,
        ],
        "openclaw" => {
            let mut args = vec![
                "agent".into(),
                "--local".into(),
                "--session-id".into(),
                sid.into(),
                "--json".into(),
            ];
            if std::env::var("GEMINI_API_KEY")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
            {
                args.push("--model".into());
                args.push("google/gemini-3.1-flash-lite".into());
            }
            args.push("-m".into());
            args.push(prompt);
            args
        }
        "claude" => {
            let mut args = vec![
                "-p".into(),
                "--output-format".into(),
                "json".into(),
                "--dangerously-skip-permissions".into(),
                "--resume".into(),
                sid.into(),
            ];
            let has_key = !std::env::var("ANTHROPIC_API_KEY")
                .unwrap_or_default()
                .trim()
                .is_empty();
            let has_url = !std::env::var("ANTHROPIC_BASE_URL")
                .unwrap_or_default()
                .trim()
                .is_empty();
            let has_creds = home_dir_path()
                .map(|h| h.join(".claude").join(".credentials.json").is_file())
                .unwrap_or(false);
            if !has_key && !has_url && !has_creds {
                args.push("--model".into());
                args.push("qwen3.8:27b".into());
            }
            args.push(prompt);
            args
        }
        "openhands" => vec![
            "--headless".into(),
            "--json".into(),
            "--yolo".into(),
            "--resume".into(),
            sid.into(),
            "-t".into(),
            prompt,
        ],
        "qwen" => {
            let mut args = vec!["-y".into(), "-o".into(), "json".into(), "-r".into(), sid.into()];
            if std::env::var("DASHSCOPE_API_KEY")
                .unwrap_or_default()
                .trim()
                .is_empty()
                && std::env::var("OPENAI_API_KEY")
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
            {
                if let Ok(gkey) = std::env::var("GEMINI_API_KEY") {
                    if !gkey.trim().is_empty() {
                        args.push("--auth-type".into());
                        args.push("gemini".into());
                        args.push("-m".into());
                        args.push("gemini-3.1-flash-lite".into());
                    }
                }
            }
            args.push(prompt);
            args
        }
        "deepagent" => vec![
            "-r".into(),
            sid.into(),
            "-n".into(),
            prompt,
            "-S".into(),
            "all".into(),
            "-q".into(),
            "--no-stream".into(),
            "--max-retries".into(),
            "1".into(),
        ],
        "devin" => vec![
            "-r".into(),
            sid.into(),
            "-p".into(),
            "--respect-workspace-trust".into(),
            "false".into(),
            "--permission-mode".into(),
            "dangerous".into(),
            "--".into(),
            prompt,
        ],
        "dimcode" => vec![
            "exec".into(),
            "resume".into(),
            sid.into(),
            prompt,
        ],
        "dirac" => vec![
            "-y".into(),
            "-T".into(),
            sid.into(),
            "--json".into(),
            prompt,
        ],
        "kilo" => vec![
            "run".into(),
            "-s".into(),
            sid.into(),
            "--auto".into(),
            "--format".into(),
            "json".into(),
            prompt,
        ],
        "kimi" => vec![
            "-S".into(),
            sid.into(),
            "-p".into(),
            prompt,
            "--output-format".into(),
            "stream-json".into(),
        ],
        "minimax" => vec![
            "exec".into(),
            "--session".into(),
            sid.into(),
            "--permission".into(),
            "full".into(),
            "--output-format".into(),
            "json".into(),
            prompt,
        ],
        "pi" => vec![
            "--session".into(),
            sid.into(),
            "-p".into(),
            "--mode".into(),
            "json".into(),
            "--approve".into(),
            prompt,
        ],
        "stakpak" => {
            let mut args = vec![
                "-a".into(),
                "-s".into(),
                sid.into(),
                "-o".into(),
                "json".into(),
            ];
            if let Some(model) = detect_stakpak_local_model() {
                args.push("--model".into());
                args.push(model);
            }
            args.push(prompt);
            args
        }
        "doubao" => vec![
            "--resume".into(),
            sid.into(),
            "-p".into(),
            prompt,
            "--permission-mode".into(),
            "always_allow".into(),
            "--output-format".into(),
            "json".into(),
        ],
        _ => vec![prompt],
    }
}

fn detect_stakpak_local_model() -> Option<String> {
    let home = home_dir_path()?;
    let cfg_path = home.join(".stakpak").join("config.toml");
    let text = std::fs::read_to_string(cfg_path).ok()?;
    let mut in_default = false;
    let mut has_stakpak_key = false;
    let mut model: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_default = line == "[profiles.default]";
            continue;
        }
        if !in_default {
            continue;
        }
        if let Some(rest) = line.strip_prefix("api_key") {
            if rest.trim_start().starts_with('=') {
                has_stakpak_key = true;
            }
        } else if let Some(rest) = line.strip_prefix("model") {
            if let Some(rhs) = rest.trim_start().strip_prefix('=') {
                let val = rhs.trim().trim_matches('"').trim_matches('\'').trim();
                if !val.is_empty() {
                    model = Some(val.to_string());
                }
            }
        }
    }
    if has_stakpak_key {
        return None;
    }
    model.filter(|m| m.contains('/') && !m.starts_with("stakpak/"))
}

pub fn spawn_instance_adapter(
    app: Arc<AppState>,
    inst_id: String,
    mut cancel_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let notify = app.get_or_create_notify(&inst_id).await;

        loop {
            if *cancel_rx.borrow() {
                break;
            }
            let Some(inst) = ({
                let guard = app.inner.read().await;
                guard.instances.iter().find(|i| i.id == inst_id).cloned()
            }) else {
                break;
            };

            if inst.client_type.eq_ignore_ascii_case("wait") {
                {
                    let mut guard = app.inner.write().await;
                    if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                        let alive = rt.waiting_agent_poll
                            || rt.last_poll_at.map(|t| now_ts() - t < 45.0).unwrap_or(false);
                        rt.out_led = if alive { "green" } else { "amber" }.to_string();
                        rt.status_text = if alive {
                            "agent waiting".to_string()
                        } else {
                            "waiting /agent/wait".to_string()
                        };
                    }
                }
                push_status_to_board(&app, &inst_id).await;
                tokio::select! {
                    _ = cancel_rx.changed() => { if *cancel_rx.borrow() { break; } }
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(4)) => {}
                }
                continue;
            }

            if let Some(spec) = cli_host_spec(&inst.client_type) {
                let probe_res = probe_cli_host_session(spec, &inst.session_id).await;
                let ready = probe_res.is_ok();
                {
                    let mut guard = app.inner.write().await;
                    if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                        match &probe_res {
                            Ok(model_id) => {
                                rt.out_led = "green".to_string();
                                rt.status_text = format!("{} ready ({model_id})", spec.client_type);
                            }
                            Err(msg) => {
                                rt.out_led = if msg.ends_with("not running") {
                                    "grey".to_string()
                                } else {
                                    "red".to_string()
                                };
                                rt.status_text = msg.clone();
                            }
                        }
                    }
                }
                push_status_to_board(&app, &inst_id).await;

                if ready {
                    let rings = app.claim_due_rings(&inst_id, 90.0).await;
                    if !rings.is_empty() {
                        run_cli_host_wake_turn(&app, &inst, spec, &rings, &mut cancel_rx).await;
                        push_status_to_board(&app, &inst_id).await;
                        continue;
                    }
                }

                tokio::select! {
                    _ = cancel_rx.changed() => { if *cancel_rx.borrow() { break; } }
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
                continue;
            }

            if inst.client_type.eq_ignore_ascii_case("openwebui") {
                let sid = inst.session_id.trim().to_string();
                let mut ready = false;
                if sid.is_empty() {
                    let mut guard = app.inner.write().await;
                    if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                        rt.out_led = "red".to_string();
                        rt.status_text = "缺少 Open WebUI chat_id".to_string();
                    }
                } else {
                    match probe_openwebui_session(&app.http, &sid).await {
                        Ok(model_id) => {
                            ready = true;
                            let mut guard = app.inner.write().await;
                            if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                                rt.out_led = "green".to_string();
                                rt.status_text = format!("openwebui ready ({model_id})");
                            }
                        }
                        Err(msg) => {
                            let mut guard = app.inner.write().await;
                            if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                                rt.out_led = if msg.ends_with("not running") {
                                    "grey".to_string()
                                } else {
                                    "red".to_string()
                                };
                                rt.status_text = msg;
                            }
                        }
                    }
                }
                push_status_to_board(&app, &inst_id).await;

                if ready {
                    let rings = app.claim_due_rings(&inst_id, 90.0).await;
                    if !rings.is_empty() {
                        run_openwebui_wake_turn(&app, &inst, &rings, &mut cancel_rx).await;
                        push_status_to_board(&app, &inst_id).await;
                        continue;
                    }
                }

                tokio::select! {
                    _ = cancel_rx.changed() => { if *cancel_rx.borrow() { break; } }
                    _ = notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
                continue;
            }

            // Strata 固定工作区 + 固定 sessionId 适配
            let probe = probe_strata(&app.http).await;
            let ready = probe.found && probe.model_loaded && probe.agent_available;
            {
                let mut guard = app.inner.write().await;
                if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                    if !probe.found {
                        rt.out_led = "grey".to_string();
                        rt.status_text = "strata not running".to_string();
                    } else if !probe.model_loaded {
                        rt.out_led = "red".to_string();
                        rt.status_text = "strata no model loaded".to_string();
                    } else if !probe.agent_available {
                        rt.out_led = "red".to_string();
                        rt.status_text = "strata agent unavailable".to_string();
                    } else {
                        rt.out_led = "green".to_string();
                        rt.status_text = format!("strata ready ({})", probe.model_name);
                    }
                }
            }
            push_status_to_board(&app, &inst_id).await;

            if ready {
                let port = probe.port.unwrap();
                let rings = app.claim_due_rings(&inst_id, 90.0).await;
                if !rings.is_empty() {
                    if inst.session_id.trim().is_empty() {
                        let mut guard = app.inner.write().await;
                        if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                            rt.out_led = "red".to_string();
                            rt.status_text = "缺少固定 sessionId".to_string();
                            rt.push_log("error", "未配置固定 sessionId，拒绝新建临时对话");
                        }
                    } else {
                        match resolve_strata_workspace_strict(
                            &app.http,
                            port,
                            &inst.workspace,
                            &probe.workspaces,
                        )
                        .await
                        {
                            Ok(ws_id) => {
                                run_strata_wake_turn(
                                    &app,
                                    &inst,
                                    port,
                                    &ws_id,
                                    &rings,
                                    &mut cancel_rx,
                                )
                                .await;
                                push_status_to_board(&app, &inst_id).await;
                                continue;
                            }
                            Err(err) => {
                                let mut guard = app.inner.write().await;
                                if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                                    rt.out_led = "red".to_string();
                                    rt.status_text = err.clone();
                                    rt.push_log("error", err);
                                }
                            }
                        }
                    }
                }
            }

            tokio::select! {
                _ = cancel_rx.changed() => { if *cancel_rx.borrow() { break; } }
                _ = notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            }
        }
    });
}

async fn run_strata_wake_turn(
    app: &Arc<AppState>,
    inst: &InstanceConfig,
    port: u16,
    workspace_id: &str,
    rings: &[RingItem],
    cancel_rx: &mut watch::Receiver<bool>,
) {
    let mode = match read_strata_session_mode(&inst.session_id) {
        Ok(m) => m,
        Err(err) => {
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.status_text = err.clone();
                rt.push_log("error", err);
            }
            drop(guard);
            push_status_to_board(app, &inst.id).await;
            return;
        }
    };
    let prompt = build_ring_slip_prompt(inst, app.ral_port, rings);
    let payload = serde_json::json!({
        "sessionId": inst.session_id,
        "workspaceId": workspace_id,
        "message": prompt,
        "mode": mode,
    });

    {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
            rt.active_turn = true;
            rt.status_text = format!("waking strata session {}", inst.session_id);
            rt.push_log("info", format!("唤醒 Strata 固定对话 {} 处理 {:?}", inst.session_id, rings.iter().map(|r| r.line).collect::<Vec<_>>()));
        }
    }
    push_status_to_board(app, &inst.id).await;

    let url = format!("http://127.0.0.1:{port}/api/chat/stream");
    let res = app.http.post(&url).json(&payload).send().await;

    match res {
        Ok(resp) if resp.status().is_success() => {
            let mut stream = resp.bytes_stream();
            loop {
                tokio::select! {
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() {
                            let _ = app.http.post(format!("http://127.0.0.1:{port}/api/chat/stop"))
                                .json(&serde_json::json!({ "sessionId": inst.session_id }))
                                .send()
                                .await;
                            break;
                        }
                    }
                    chunk = stream.next() => {
                        match chunk {
                            Some(Ok(_)) => {}
                            Some(Err(e)) => {
                                let mut guard = app.inner.write().await;
                                if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                                    rt.push_log("error", format!("Strata 流中断: {e}"));
                                }
                                break;
                            }
                            None => break,
                        }
                    }
                }
            }
        }
        Ok(resp) => {
            let code = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.push_log("error", format!("Strata 拒绝请求 {code}: {txt}"));
            }
        }
        Err(e) => {
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.push_log("error", format!("连接 Strata 失败: {e}"));
            }
        }
    }

    let mut guard = app.inner.write().await;
    if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
        rt.active_turn = false;
    }
}

#[cfg(windows)]
pub(crate) fn windows_system_proxy_url() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    let enable_out = std::process::Command::new("reg")
        .args(["query", key, "/v", "ProxyEnable"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !enable_out.status.success() {
        return None;
    }
    let enable_txt = String::from_utf8_lossy(&enable_out.stdout);
    let enabled = enable_txt
        .lines()
        .any(|l| l.contains("ProxyEnable") && (l.contains("0x1") || l.trim_end().ends_with(" 1")));
    if !enabled {
        return None;
    }
    let srv_out = std::process::Command::new("reg")
        .args(["query", key, "/v", "ProxyServer"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !srv_out.status.success() {
        return None;
    }
    let srv_txt = String::from_utf8_lossy(&srv_out.stdout);
    let raw_val = srv_txt
        .lines()
        .find(|l| l.contains("ProxyServer"))
        .and_then(|l| l.split_whitespace().last())?
        .trim();
    if raw_val.is_empty() {
        return None;
    }
    let chosen = if raw_val.contains('=') {
        raw_val
            .split(';')
            .find_map(|part| part.strip_prefix("https=").or_else(|| part.strip_prefix("http=")))
            .unwrap_or("")
            .trim()
    } else {
        raw_val
    };
    if chosen.is_empty() {
        return None;
    }
    if chosen.contains("://") {
        Some(chosen.to_string())
    } else {
        Some(format!("http://{chosen}"))
    }
}

fn prepare_cli_command(cli: &PathBuf, args: &[String]) -> (PathBuf, Vec<String>) {
    #[cfg(windows)]
    {
        let is_batch = cli
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
            .unwrap_or(false);
        if is_batch {
            if let (Some(dp0), Ok(raw)) = (cli.parent(), std::fs::read_to_string(cli)) {
                let dp0_str = dp0.to_string_lossy();
                let dp0_clean = dp0_str.trim_end_matches(['\\', '/']);
                for line in raw.lines().rev() {
                    let trimmed = line.trim();
                    if !trimmed.ends_with("%*") {
                        continue;
                    }
                    let mut quoted: Vec<String> = Vec::new();
                    let mut rest = trimmed;
                    while let Some(start) = rest.find('"') {
                        let after_start = &rest[start + 1..];
                        let Some(end) = after_start.find('"') else {
                            break;
                        };
                        quoted.push(after_start[..end].to_string());
                        rest = &after_start[end + 1..];
                    }
                    if quoted.len() >= 2 && quoted[0].eq_ignore_ascii_case("%_prog%") {
                        let script_raw = quoted[1]
                            .replace("%dp0%\\", &format!("{dp0_clean}\\"))
                            .replace("%dp0%", dp0_clean);
                        let script_path = PathBuf::from(&script_raw);
                        if script_path.is_file() {
                            let local_node = dp0.join("node.exe");
                            let node_bin = if local_node.is_file() {
                                local_node
                            } else {
                                PathBuf::from("node")
                            };
                            let mut new_args = Vec::with_capacity(args.len() + 1);
                            new_args.push(script_raw);
                            new_args.extend(args.iter().cloned());
                            return (node_bin, new_args);
                        }
                    } else if quoted.len() == 1 {
                        let exe_raw = quoted[0]
                            .replace("%dp0%\\", &format!("{dp0_clean}\\"))
                            .replace("%dp0%", dp0_clean);
                        let exe_path = PathBuf::from(&exe_raw);
                        if exe_path.is_file() {
                            return (exe_path, args.to_vec());
                        }
                    }
                    break;
                }
            }
            let sanitized = args
                .iter()
                .map(|a| a.replace("\r\n", " ").replace(['\r', '\n'], " "))
                .collect();
            return (cli.clone(), sanitized);
        }
    }
    (cli.clone(), args.to_vec())
}

async fn run_cli_wake_turn(
    app: &Arc<AppState>,
    inst: &InstanceConfig,
    label: &str,
    cli: &PathBuf,
    args: &[String],
    cwd: Option<&str>,
    rings: &[RingItem],
    cancel_rx: &mut watch::Receiver<bool>,
) {
    {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
            rt.active_turn = true;
            rt.status_text = format!("waking {} session {}", label.to_lowercase(), inst.session_id);
            rt.push_log(
                "info",
                format!(
                    "唤醒 {label} 固定对话 {} 处理 {:?}",
                    inst.session_id,
                    rings.iter().map(|r| r.line).collect::<Vec<_>>()
                ),
            );
        }
    }
    push_status_to_board(app, &inst.id).await;

    let canonical_client = cli_host_spec(&inst.client_type)
        .map(|s| s.client_type)
        .unwrap_or_else(|| inst.client_type.as_str());
    let host_override = load_host_override(canonical_client);
    let mut effective_args: Vec<String> = args.to_vec();
    if let Some(ref ov) = host_override {
        if !ov.extra_args.is_empty() {
            let insert_at = effective_args.len().saturating_sub(1);
            effective_args.splice(insert_at..insert_at, ov.extra_args.iter().cloned());
        }
    }

    let (exec_bin, exec_args) = prepare_cli_command(cli, &effective_args);
    let mut cmd = tokio::process::Command::new(&exec_bin);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd.args(&exec_args)
        .env("TERM", "xterm-256color")
        .env("OPENHANDS_SUPPRESS_BANNER", "1")
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if label != "DeepAgent" {
        cmd.env("NO_PROXY", "127.0.0.1,localhost");
        cmd.env("no_proxy", "127.0.0.1,localhost");
    }
    #[cfg(windows)]
    {
        let has_proxy = !std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("https_proxy"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .or_else(|_| std::env::var("http_proxy"))
            .unwrap_or_default()
            .trim()
            .is_empty();
        if has_proxy {
            cmd.env("NODE_USE_ENV_PROXY", "1");
        } else if let Some(proxy_url) = windows_system_proxy_url() {
            cmd.env("HTTP_PROXY", &proxy_url)
                .env("HTTPS_PROXY", &proxy_url)
                .env("http_proxy", &proxy_url)
                .env("https_proxy", &proxy_url)
                .env("NODE_USE_ENV_PROXY", "1");
        }
    }
    if label == "Kilo" {
        cmd.env("KILO_PERMISSION", "{\"*\":\"allow\"}");
        cmd.env("OPENCODE_PERMISSION", "{\"*\":\"allow\"}");
    }
    if label == "Claude" {
        let has_key = !std::env::var("ANTHROPIC_API_KEY")
            .unwrap_or_default()
            .trim()
            .is_empty();
        let has_url = !std::env::var("ANTHROPIC_BASE_URL")
            .unwrap_or_default()
            .trim()
            .is_empty();
        let has_creds = home_dir_path()
            .map(|h| h.join(".claude").join(".credentials.json").is_file())
            .unwrap_or(false);
        if !has_key && !has_url && !has_creds {
            cmd.env("ANTHROPIC_BASE_URL", "http://127.0.0.1:11434")
                .env("ANTHROPIC_AUTH_TOKEN", "ollama")
                .env("ANTHROPIC_API_KEY", "");
        }
    }
    if let Some(ref ov) = host_override {
        for (k, v) in &ov.env {
            let key = k.trim();
            if !key.is_empty() {
                cmd.env(key, v);
            }
        }
    }
    if let Some(dir) = cwd {
        if !dir.trim().is_empty() {
            cmd.current_dir(dir.trim());
        }
    }
    let child_res = cmd.spawn();

    match child_res {
        Ok(child) => {
            tokio::select! {
                _ = cancel_rx.changed() => {}
                res = tokio::time::timeout(Duration::from_secs(300), child.wait_with_output()) => {
                    match res {
                        Ok(Ok(out)) if out.status.success() => {
                            let mut guard = app.inner.write().await;
                            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                                rt.push_log("info", format!("{label} 固定对话 {} 本轮完成", inst.session_id));
                            }
                        }
                        Ok(Ok(out)) => {
                            let err_txt = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let msg = format!("{label} 唤醒失败 ({}): {}", out.status, err_txt);
                            let mut guard = app.inner.write().await;
                            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                                rt.out_led = "red".to_string();
                                rt.status_text = msg.clone();
                                rt.push_log("error", msg);
                            }
                        }
                        Ok(Err(e)) => {
                            let msg = format!("等待 {label} 进程失败: {e}");
                            let mut guard = app.inner.write().await;
                            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                                rt.out_led = "red".to_string();
                                rt.status_text = msg.clone();
                                rt.push_log("error", msg);
                            }
                        }
                        Err(_) => {
                            let msg = format!("{label} 唤醒超时（300s），已中止本轮子进程");
                            let mut guard = app.inner.write().await;
                            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                                rt.out_led = "red".to_string();
                                rt.status_text = msg.clone();
                                rt.push_log("error", msg);
                            }
                        }
                    }
                }
            }
        }
        Err(e) => {
            let msg = format!("启动 {label} 唤醒进程失败: {e}");
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.status_text = msg.clone();
                rt.push_log("error", msg);
            }
        }
    }

    let mut guard = app.inner.write().await;
    if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
        rt.active_turn = false;
    }
}

async fn run_cli_host_wake_turn(
    app: &Arc<AppState>,
    inst: &InstanceConfig,
    spec: &CliHostSpec,
    rings: &[RingItem],
    cancel_rx: &mut watch::Receiver<bool>,
) {
    let Some(cli) = find_cli_host_bin(spec) else {
        let msg = format!("未找到 {} CLI", spec.display_name);
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
            rt.out_led = "red".to_string();
            rt.status_text = msg.clone();
            rt.push_log("error", msg);
        }
        return;
    };
    let prompt = build_ring_slip_prompt(inst, app.ral_port, rings);
    let args = build_cli_wake_args(spec, inst, prompt);
    let cwd = if spec.uses_cwd && !inst.workspace.trim().is_empty() {
        Some(inst.workspace.trim())
    } else {
        None
    };
    run_cli_wake_turn(app, inst, spec.display_name, &cli, &args, cwd, rings, cancel_rx).await;
}

fn openwebui_base_url() -> String {
    std::env::var("OPENWEBUI_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:3000".to_string())
}

fn next_pseudo_uuid() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        (nanos >> 32) as u32,
        (nanos & 0xffff) as u16,
        (seq & 0x0fff) as u16,
        ((nanos ^ seq) & 0x0fff) as u16,
        (nanos.wrapping_mul(6364136223846793005).wrapping_add(seq)) & 0xffff_ffff_ffff
    )
}

async fn openwebui_auth_token(http: &reqwest::Client, base_url: &str) -> Result<String, String> {
    if let Ok(key) = std::env::var("OPENWEBUI_API_KEY") {
        let k = key.trim();
        if !k.is_empty() {
            return Ok(k.to_string());
        }
    }
    let email = std::env::var("OPENWEBUI_EMAIL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "admin@localhost".to_string());
    let password = std::env::var("OPENWEBUI_PASSWORD")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "admin".to_string());
    let resp = http
        .post(format!("{base_url}/api/v1/auths/signin"))
        .json(&serde_json::json!({ "email": email, "password": password }))
        .send()
        .await
        .map_err(|_| "openwebui not running".to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Open WebUI 登录失败 ({})", resp.status()));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 Open WebUI 登录响应失败: {e}"))?;
    body.get("token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Open WebUI 登录响应缺少 token".to_string())
}

async fn probe_openwebui_session(
    http: &reqwest::Client,
    chat_id: &str,
) -> Result<String, String> {
    let base_url = openwebui_base_url();
    let health = http
        .get(format!("{base_url}/health"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|_| "openwebui not running".to_string())?;
    if !health.status().is_success() {
        return Err("openwebui not running".to_string());
    }
    let token = openwebui_auth_token(http, &base_url).await?;
    let resp = http
        .get(format!("{base_url}/api/v1/chats/{chat_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| format!("查询 Open WebUI 会话失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("未找到 Open WebUI 会话 {chat_id}"));
    }
    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 Open WebUI 会话失败: {e}"))?;
    let model = val
        .get("chat")
        .and_then(|c| c.get("models"))
        .and_then(|m| m.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("openwebui")
        .to_string();
    Ok(model)
}

async fn run_openwebui_wake_turn(
    app: &Arc<AppState>,
    inst: &InstanceConfig,
    rings: &[RingItem],
    cancel_rx: &mut watch::Receiver<bool>,
) {
    let chat_id = inst.session_id.trim();
    let base_url = openwebui_base_url();
    {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
            rt.out_led = "amber".to_string();
            rt.status_text = format!("waking openwebui session {chat_id}");
            rt.push_log(
                "info",
                format!(
                    "唤醒 Open WebUI 固定对话 {chat_id} 处理 {:?}",
                    rings.iter().map(|r| r.line).collect::<Vec<_>>()
                ),
            );
        }
    }
    push_status_to_board(app, &inst.id).await;

    let token = match openwebui_auth_token(&app.http, &base_url).await {
        Ok(t) => t,
        Err(msg) => {
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.status_text = msg.clone();
                rt.push_log("error", msg);
            }
            return;
        }
    };

    let chat_resp = match app
        .http
        .get(format!("{base_url}/api/v1/chats/{chat_id}"))
        .bearer_auth(&token)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r.json::<serde_json::Value>().await.ok(),
        _ => None,
    };
    let Some(chat_val) = chat_resp else {
        let msg = format!("读取 Open WebUI 会话 {chat_id} 失败");
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
            rt.out_led = "red".to_string();
            rt.status_text = msg.clone();
            rt.push_log("error", msg);
        }
        return;
    };

    let history = chat_val.get("chat").and_then(|c| c.get("history"));
    let msgs_map = history.and_then(|h| h.get("messages")).and_then(|m| m.as_object());
    let cur_id = history
        .and_then(|h| h.get("currentId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let mut chain: Vec<serde_json::Value> = Vec::new();
    if let (Some(map), Some(mut node)) = (msgs_map, cur_id.clone()) {
        for _ in 0..200 {
            let Some(m) = map.get(&node) else { break };
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
            chain.push(serde_json::json!({ "role": role, "content": content }));
            match m.get("parentId").and_then(|v| v.as_str()) {
                Some(p) if !p.is_empty() => node = p.to_string(),
                _ => break,
            }
        }
        chain.reverse();
    }

    let prompt = build_ring_slip_prompt(inst, app.ral_port, rings);
    chain.push(serde_json::json!({ "role": "user", "content": prompt }));

    let model = std::env::var("OPENWEBUI_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            chat_val
                .get("chat")
                .and_then(|c| c.get("models"))
                .and_then(|m| m.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "qwen3-8b".to_string());

    let machine_id = if let Ok(mid) = std::env::var("OPENWEBUI_MACHINE_ID") {
        if !mid.trim().is_empty() {
            Some(mid.trim().to_string())
        } else {
            None
        }
    } else if let Ok(r) = app
        .http
        .get(format!("{base_url}/api/v1/machines/"))
        .bearer_auth(&token)
        .send()
        .await
    {
        r.json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|v| {
                v.as_array()
                    .and_then(|a| a.first())
                    .and_then(|m| m.get("id"))
                    .and_then(|id| id.as_str())
                    .map(|s| s.to_string())
            })
    } else {
        None
    };

    let user_msg_id = next_pseudo_uuid();
    let assistant_msg_id = next_pseudo_uuid();
    let wake_sid = next_pseudo_uuid();

    let mut payload = serde_json::json!({
        "model": model,
        "messages": chain,
        "stream": true,
        "params": { "function_calling": "native" },
        "chat_id": chat_id,
        "parent_id": cur_id,
        "id": assistant_msg_id,
        "session_id": wake_sid,
        "user_message": {
            "id": user_msg_id,
            "role": "user",
            "content": prompt,
            "parentId": cur_id
        }
    });
    if let Some(mid) = machine_id {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("machine_id".to_string(), serde_json::Value::String(mid));
        }
    }

    let post_res = app
        .http
        .post(format!("{base_url}/api/chat/completions"))
        .bearer_auth(&token)
        .json(&payload)
        .send()
        .await;
    match post_res {
        Ok(r) if r.status().is_success() => {}
        Ok(r) => {
            let st = r.status();
            let body = r.text().await.unwrap_or_default();
            let msg = format!("Open WebUI 唤醒失败 ({st}): {body}");
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.status_text = msg.clone();
                rt.push_log("error", msg);
            }
            return;
        }
        Err(e) => {
            let msg = format!("请求 Open WebUI 失败: {e}");
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.status_text = msg.clone();
                rt.push_log("error", msg);
            }
            return;
        }
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    loop {
        if tokio::time::Instant::now() >= deadline {
            let msg = "Open WebUI 唤醒超时（300s）".to_string();
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                rt.out_led = "red".to_string();
                rt.status_text = msg.clone();
                rt.push_log("error", msg);
            }
            return;
        }
        tokio::select! {
            _ = cancel_rx.changed() => { if *cancel_rx.borrow() { return; } }
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        if let Ok(r) = app
            .http
            .get(format!("{base_url}/api/v1/chats/{chat_id}"))
            .bearer_auth(&token)
            .send()
            .await
        {
            if let Ok(val) = r.json::<serde_json::Value>().await {
                let done = val
                    .get("chat")
                    .and_then(|c| c.get("history"))
                    .and_then(|h| h.get("messages"))
                    .and_then(|m| m.get(&assistant_msg_id))
                    .and_then(|m| m.get("done"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if done {
                    let mut guard = app.inner.write().await;
                    if let Some(rt) = guard.runtimes.get_mut(&inst.id) {
                        rt.push_log("info", format!("Open WebUI 固定对话 {chat_id} 本轮完成"));
                    }
                    return;
                }
            }
        }
    }
}

