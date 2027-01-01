use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{watch, Notify, RwLock};

pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("RAL_DATA_DIR") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("org.post20s.ringaling");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("Ring-a-ling");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("ring-a-ling");
    }
    PathBuf::from(".ring-a-ling")
}

pub fn state_file_path() -> PathBuf {
    data_dir().join("ral_state.json")
}

pub fn uninstall_ral_data() -> Result<PathBuf, String> {
    let dir = data_dir();
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("清理 RAL 数据目录失败: {e}"))?;
    }
    Ok(dir)
}

pub fn random_hex(bytes_len: usize) -> String {
    use crate::hash::sha256_bytes;
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut input = Vec::new();
    input.extend_from_slice(&t.to_le_bytes());
    input.extend_from_slice(&std::process::id().to_le_bytes());
    let digest = sha256_bytes(&input);
    digest.iter().take(bytes_len).map(|b| format!("{b:02x}")).collect()
}

pub fn hash_lock_password(password: &str) -> Result<String, String> {
    use crate::hash::sha256_bytes;
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut seed = Vec::new();
    seed.extend_from_slice(&t.to_le_bytes());
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&(password.len() as u64).to_le_bytes());
    let digest = sha256_bytes(&seed);
    let salt = SaltString::encode_b64(&digest[..16])
        .map_err(|e| format!("生成软件锁盐值失败: {e}"))?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| format!("生成软件锁哈希失败: {e}"))
}

pub fn verify_lock_password(stored_hash: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// 磁盘仅持久化软件锁配置与按宿主绑定的密钥本（host_vault），绝不持久化运行实例。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HostCredential {
    pub character: String,
    pub client_type: String,
    pub global_key: String,
    #[serde(default)]
    pub business_keys: HashMap<String, String>,
    pub created_at: f64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedConnection {
    pub business_address: String,
    pub business_slug: String,
    pub character: String,
    pub client_type: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PersistedState {
    #[serde(default)]
    pub lock_enabled: bool,
    #[serde(default)]
    pub lock_hash: String,
    #[serde(default)]
    pub host_vault: Vec<HostCredential>,
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
    #[serde(default)]
    pub saved_connections: Vec<SavedConnection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceConfig {
    pub id: String,
    pub business_address: String,
    pub business_slug: String,
    pub character: String,
    pub global_key: String,
    pub business_key: String,
    pub client_type: String, // "strata" | "opencode" | "jan" | "codex" | "agy" | "copilot" | "kiro" | "cursor" | "gemini" | "goose" | "junie" | "hermes" | "codebuddy" | "openclaw" | "openwebui" | "claude" | "openhands" | "qwen" | "deepagent" | "devin" | "dimcode" | "dirac" | "kilo" | "kimi" | "minimax" | "pi" | "stakpak" | "doubao" | "wait"
    pub workspace: String,
    pub session_id: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RingItem {
    pub line: u64,
    pub kind: String, // "mention" | "self"
    pub author: String,
    pub created_at: f64,
    pub enqueued_at: f64,
    pub last_delivered_at: Option<f64>,
    pub retry_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub ts: f64,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceRuntime {
    pub in_led: String,
    pub out_led: String,
    pub status_text: String,
    pub active_turn: bool,
    pub waiting_agent_poll: bool,
    pub last_poll_at: Option<f64>,
    pub rings: Vec<RingItem>,
    pub logs: VecDeque<LogEntry>,
}

impl Default for InstanceRuntime {
    fn default() -> Self {
        Self {
            in_led: "grey".to_string(),
            out_led: "grey".to_string(),
            status_text: "initializing".to_string(),
            active_turn: false,
            waiting_agent_poll: false,
            last_poll_at: None,
            rings: Vec::new(),
            logs: VecDeque::with_capacity(200),
        }
    }
}

impl InstanceRuntime {
    pub fn push_log(&mut self, level: &str, msg: impl Into<String>) {
        if self.logs.len() >= 200 {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry {
            ts: now_ts(),
            level: level.to_string(),
            message: msg.into(),
        });
    }

    pub fn enqueue_ring(&mut self, line: u64, kind: &str, author: &str, created_at: f64) -> bool {
        if self.rings.iter().any(|r| r.line == line && r.kind == kind) {
            return false;
        }
        self.rings.push(RingItem {
            line,
            kind: kind.to_string(),
            author: author.to_string(),
            created_at,
            enqueued_at: now_ts(),
            last_delivered_at: None,
            retry_count: 0,
        });
        self.push_log("info", format!("收到提醒 #{line} ({kind}) from {author}"));
        true
    }

    pub fn confirm_proof(&mut self, lines: &[u64]) -> Vec<u64> {
        let mut confirmed = Vec::new();
        self.rings.retain(|r| {
            if lines.contains(&r.line) {
                confirmed.push(r.line);
                false
            } else {
                true
            }
        });
        if !confirmed.is_empty() {
            self.push_log("info", format!("已核销 Proof 楼层: {:?}", confirmed));
        }
        confirmed
    }
}

pub struct InnerState {
    pub persisted: PersistedState,
    /// 实例与密钥仅存在于内存，退出或重启立即清空。
    pub instances: Vec<InstanceConfig>,
    pub unlocked: bool,
    pub shutting_down: bool,
    pub runtimes: HashMap<String, InstanceRuntime>,
    pub cancels: HashMap<String, watch::Sender<bool>>,
    pub notifies: HashMap<String, Arc<Notify>>,
}

pub struct AppState {
    pub ral_port: u16,
    pub http: reqwest::Client,
    pub inner: RwLock<InnerState>,
}

fn resolve_remote_proxy_url() -> Option<reqwest::Url> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                if let Ok(u) = reqwest::Url::parse(trimmed) {
                    return Some(u);
                }
            }
        }
    }
    #[cfg(windows)]
    if let Some(sys) = crate::adapters::windows_system_proxy_url() {
        if let Ok(u) = reqwest::Url::parse(sys.trim()) {
            return Some(u);
        }
    }
    None
}

fn build_remote_http_client() -> reqwest::Client {
    let builder = reqwest::Client::builder();
    if let Some(proxy_url) = resolve_remote_proxy_url() {
        let proxy = reqwest::Proxy::custom(move |url| {
            let is_loopback = matches!(
                url.host_str(),
                Some("127.0.0.1") | Some("localhost") | Some("::1") | Some("[::1]")
            );
            if is_loopback {
                None
            } else {
                Some(proxy_url.clone())
            }
        });
        builder
            .proxy(proxy)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    } else {
        builder
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    }
}

impl AppState {
    pub fn new(ral_port: u16) -> Arc<Self> {
        let persisted = Self::load_and_scrub_persisted();
        let unlocked = true;
        let http = build_remote_http_client();
        Arc::new(Self {
            ral_port,
            http,
            inner: RwLock::new(InnerState {
                persisted,
                instances: Vec::new(),
                unlocked,
                shutting_down: false,
                runtimes: HashMap::new(),
                cancels: HashMap::new(),
                notifies: HashMap::new(),
            }),
        })
    }

    fn load_and_scrub_persisted() -> PersistedState {
        let path = state_file_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return PersistedState::default();
        };
        let has_legacy_instances = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| v.get("instances").cloned())
            .is_some();

        let p = serde_json::from_str::<PersistedState>(&raw).unwrap_or_default();
        // 升级清理：若旧文件曾落盘过 instances 或明文密钥，立即覆写清除
        if has_legacy_instances {
            if let Ok(clean_raw) = serde_json::to_string_pretty(&p) {
                let _ = std::fs::write(&path, clean_raw);
            }
        }
        p
    }

    pub async fn save_persisted(&self) {
        let p = {
            let guard = self.inner.read().await;
            guard.persisted.clone()
        };
        let path = state_file_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(raw) = serde_json::to_string_pretty(&p) {
            let _ = std::fs::write(&path, raw);
        }
    }

    pub async fn lookup_host_global_key(
        &self,
        character: &str,
        client_type: &str,
    ) -> Result<String, (u16, String)> {
        let guard = self.inner.read().await;
        let matches: Vec<&HostCredential> = guard
            .persisted
            .host_vault
            .iter()
            .filter(|c| c.character.eq_ignore_ascii_case(character))
            .collect();
        if matches.is_empty() {
            return Err((
                401,
                format!("本机 RAL 未托管 Character「{character}」的 Global Key，请先执行 `ring-a-ling register` 或通过 RAL_GLOBAL_KEY 首次登录"),
            ));
        }
        if let Some(hit) = matches
            .iter()
            .find(|c| c.client_type.eq_ignore_ascii_case(client_type))
        {
            return Ok(hit.global_key.clone());
        }
        let expected = matches[0].client_type.clone();
        Err((
            403,
            format!(
                "宿主不匹配：Character「{character}」在本机归属于宿主「{expected}」，拒绝由「{client_type}」冒领其 Global Key"
            ),
        ))
    }

    pub async fn save_host_global_key(
        &self,
        character: &str,
        client_type: &str,
        global_key: &str,
    ) {
        {
            let mut guard = self.inner.write().await;
            if let Some(existing) = guard
                .persisted
                .host_vault
                .iter_mut()
                .find(|c| {
                    c.character.eq_ignore_ascii_case(character)
                        && c.client_type.eq_ignore_ascii_case(client_type)
                })
            {
                existing.global_key = global_key.to_string();
            } else {
                guard.persisted.host_vault.push(HostCredential {
                    character: character.to_string(),
                    client_type: client_type.to_lowercase(),
                    global_key: global_key.to_string(),
                    business_keys: HashMap::new(),
                    created_at: now_ts(),
                });
            }
        }
        self.save_persisted().await;
    }

    pub async fn lookup_host_business_key(
        &self,
        character: &str,
        client_type: &str,
        business_slug: &str,
    ) -> Option<String> {
        let guard = self.inner.read().await;
        guard
            .persisted
            .host_vault
            .iter()
            .find(|c| {
                c.character.eq_ignore_ascii_case(character)
                    && c.client_type.eq_ignore_ascii_case(client_type)
            })
            .and_then(|c| c.business_keys.get(&business_slug.to_lowercase()).cloned())
    }

    pub async fn save_host_business_key(
        &self,
        character: &str,
        client_type: &str,
        business_slug: &str,
        business_key: &str,
    ) {
        {
            let mut guard = self.inner.write().await;
            if let Some(existing) = guard
                .persisted
                .host_vault
                .iter_mut()
                .find(|c| {
                    c.character.eq_ignore_ascii_case(character)
                        && c.client_type.eq_ignore_ascii_case(client_type)
                })
            {
                existing
                    .business_keys
                    .insert(business_slug.to_lowercase(), business_key.to_string());
            }
        }
        self.save_persisted().await;
    }

    pub async fn upsert_saved_connection(&self, conn: SavedConnection) {
        {
            let mut guard = self.inner.write().await;
            guard.persisted.saved_connections.retain(|c| {
                !(c.business_slug == conn.business_slug
                    && c.character.eq_ignore_ascii_case(&conn.character))
            });
            guard.persisted.saved_connections.push(conn);
        }
        self.save_persisted().await;
    }

    pub async fn remove_saved_connection(&self, business_slug: &str, character: &str) {
        let slug_low = business_slug.trim().to_lowercase();
        {
            let mut guard = self.inner.write().await;
            guard.persisted.saved_connections.retain(|c| {
                !(c.business_slug == slug_low && c.character.eq_ignore_ascii_case(character))
            });
        }
        self.save_persisted().await;
    }

    pub async fn get_or_create_notify(&self, id: &str) -> Arc<Notify> {
        let mut guard = self.inner.write().await;
        guard
            .notifies
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    pub async fn notify_instance(&self, id: &str) {
        let n = {
            let guard = self.inner.read().await;
            guard.notifies.get(id).cloned()
        };
        if let Some(notify) = n {
            notify.notify_one();
        }
    }

    pub async fn claim_due_rings(&self, id: &str, retry_after_secs: f64) -> Vec<RingItem> {
        let now = now_ts();
        let mut guard = self.inner.write().await;
        let Some(rt) = guard.runtimes.get_mut(id) else {
            return Vec::new();
        };
        let mut due = Vec::new();
        for r in &mut rt.rings {
            let should_deliver = match r.last_delivered_at {
                None => true,
                Some(ts) => (now - ts) >= retry_after_secs && r.retry_count < 10,
            };
            if should_deliver {
                r.last_delivered_at = Some(now);
                r.retry_count += 1;
                due.push(r.clone());
            }
        }
        due
    }
}
