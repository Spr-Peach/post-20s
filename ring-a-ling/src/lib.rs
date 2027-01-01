pub mod adapters;
pub mod cli;
pub mod hash;
pub mod state;
pub mod sync;

use crate::adapters::{
    cli_host_spec, probe_cli_host_session, probe_strata, read_strata_session_mode,
    resolve_strata_workspace_strict,
};
use crate::state::{
    hash_lock_password, now_ts, random_hex, verify_lock_password, AppState, InstanceConfig,
    InstanceRuntime, SavedConnection,
};
use crate::sync::{
    disconnect_and_stop_instance, start_instance_workers, stop_all_instances_for_quit,
};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const SETTINGS_HTML: &str = include_str!("../ui/index.html");

async fn ensure_unlocked(app: &AppState) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let guard = app.inner.read().await;
    if guard.shutting_down {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({ "ok": false, "error": "Ring-a-ling 正在退出" })),
        ));
    }
    Ok(())
}

async fn handle_index() -> Html<&'static str> {
    Html(SETTINGS_HTML)
}

async fn handle_health(State(app): State<Arc<AppState>>) -> Response {
    let guard = app.inner.read().await;
    Json(serde_json::json!({
        "ok": true,
        "service": "ring-a-ling",
        "lock_enabled": guard.persisted.lock_enabled,
        "unlocked": guard.unlocked,
        "instance_count": guard.instances.len(),
    }))
    .into_response()
}

async fn handle_lock_status(State(app): State<Arc<AppState>>) -> Response {
    let guard = app.inner.read().await;
    Json(serde_json::json!({
        "ok": true,
        "lock_enabled": guard.persisted.lock_enabled,
        "unlocked": guard.unlocked,
        "instance_count": guard.instances.len(),
        "auto_reconnect": guard.persisted.auto_reconnect,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct UnlockReq {
    password: String,
}

async fn handle_lock_unlock(
    State(app): State<Arc<AppState>>,
    Json(req): Json<UnlockReq>,
) -> Response {
    let mut guard = app.inner.write().await;
    if !guard.persisted.lock_enabled {
        guard.unlocked = true;
    } else {
        if !verify_lock_password(&guard.persisted.lock_hash, &req.password) {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "ok": false, "error": "软件锁密码错误" })),
            )
                .into_response();
        }
        guard.unlocked = true;
    }
    let app_clone = app.clone();
    tokio::spawn(async move {
        reconnect_saved_instances(&app_clone).await;
    });
    Json(serde_json::json!({ "ok": true, "unlocked": true })).into_response()
}

#[derive(Deserialize)]
struct AutoReconnectReq {
    enabled: bool,
}

async fn handle_auto_reconnect(
    State(app): State<Arc<AppState>>,
    Json(req): Json<AutoReconnectReq>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    {
        let mut guard = app.inner.write().await;
        guard.persisted.auto_reconnect = req.enabled;
    }
    app.save_persisted().await;
    Json(serde_json::json!({ "ok": true, "auto_reconnect": req.enabled })).into_response()
}

#[derive(Deserialize)]
struct ConfigureLockReq {
    action: String, // "enable" | "change" | "disable"
    #[serde(default)]
    old_password: String,
    #[serde(default)]
    new_password: String,
}

async fn handle_lock_configure(
    State(app): State<Arc<AppState>>,
    Json(req): Json<ConfigureLockReq>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    {
        let mut guard = app.inner.write().await;
        match req.action.as_str() {
            "enable" => {
                if guard.persisted.lock_enabled {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "ok": false, "error": "软件锁已启用" })),
                    )
                        .into_response();
                }
                if req.new_password.len() < 4 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "ok": false, "error": "密码至少 4 位" })),
                    )
                        .into_response();
                }
                let hash = match hash_lock_password(&req.new_password) {
                    Ok(h) => h,
                    Err(e) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "ok": false, "error": e })),
                        )
                            .into_response();
                    }
                };
                guard.persisted.lock_enabled = true;
                guard.persisted.lock_hash = hash;
                guard.unlocked = true;
            }
            "change" => {
                if !guard.persisted.lock_enabled {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "ok": false, "error": "软件锁未启用" })),
                    )
                        .into_response();
                }
                if !verify_lock_password(&guard.persisted.lock_hash, &req.old_password) {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({ "ok": false, "error": "原密码错误" })),
                    )
                        .into_response();
                }
                if req.new_password.len() < 4 {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "ok": false, "error": "新密码至少 4 位" })),
                    )
                        .into_response();
                }
                let hash = match hash_lock_password(&req.new_password) {
                    Ok(h) => h,
                    Err(e) => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({ "ok": false, "error": e })),
                        )
                            .into_response();
                    }
                };
                guard.persisted.lock_hash = hash;
            }
            "disable" => {
                if guard.persisted.lock_enabled {
                    if !verify_lock_password(&guard.persisted.lock_hash, &req.old_password) {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(serde_json::json!({ "ok": false, "error": "原密码错误" })),
                        )
                            .into_response();
                    }
                    guard.persisted.lock_enabled = false;
                    guard.persisted.lock_hash.clear();
                    guard.unlocked = true;
                }
            }
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "ok": false, "error": "未知操作" })),
                )
                    .into_response();
            }
        }
    }
    app.save_persisted().await;
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct CliRegisterReq {
    server_address: String,
    character: String,
    #[serde(default = "default_client")]
    client_type: String,
    #[serde(default)]
    global_key: String,
}

async fn do_register_character(
    app: &Arc<AppState>,
    addr: &str,
    character: &str,
    client_type: &str,
    provided_gk: &str,
) -> Result<(), (StatusCode, serde_json::Value)> {
    let clean_addr = addr.trim().trim_end_matches('/');
    let clean_char = character.trim();
    let clean_client = client_type.trim().to_lowercase();
    if clean_addr.is_empty() || clean_char.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            serde_json::json!({ "ok": false, "error": "缺少 server_address 或 character" }),
        ));
    }
    let gk = if provided_gk.trim().is_empty() {
        format!("gk_{}{}", random_hex(12), (now_ts() as u64) % 10000)
    } else {
        provided_gk.trim().to_string()
    };

    let reg_url = format!("{clean_addr}/api/register");
    let resp = app
        .http
        .post(&reg_url)
        .json(&serde_json::json!({
            "based": "silicon",
            "character": clean_char,
            "global_key": gk,
        }))
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                serde_json::json!({ "ok": false, "error": format!("连接 post-20s 注册失败: {e}") }),
            )
        })?;

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        return Err((status, val));
    }
    app.save_host_global_key(clean_char, &clean_client, &gk).await;
    Ok(())
}

async fn handle_cli_register(
    State(app): State<Arc<AppState>>,
    Json(req): Json<CliRegisterReq>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    let client_type = req.client_type.trim().to_lowercase();
    match do_register_character(
        &app,
        &req.server_address,
        &req.character,
        &client_type,
        &req.global_key,
    )
    .await
    {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "character": req.character.trim(),
            "client_type": client_type,
            "vault_saved": true,
        }))
        .into_response(),
        Err((st, val)) => (st, Json(val)).into_response(),
    }
}

#[derive(Deserialize)]
struct CliLoginReq {
    business_address: String,
    business_slug: String,
    character: String,
    #[serde(default)]
    global_key: String,
    #[serde(default)]
    business_key: String,
    #[serde(default = "default_client")]
    client_type: String,
    #[serde(default)]
    workspace: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    machine_id: String,
    #[serde(default)]
    hardware_info: String,
}

fn default_client() -> String {
    "strata".to_string()
}

async fn handle_cli_login(
    State(app): State<Arc<AppState>>,
    Json(req): Json<CliLoginReq>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }

    let addr = req.business_address.trim().trim_end_matches('/').to_string();
    let slug = req.business_slug.trim().to_lowercase();
    let character = req.character.trim().to_string();
    let client_type = req.client_type.trim().to_lowercase();
    let workspace = req.workspace.trim().to_string();
    let session_id = req.session_id.trim().to_string();

    if addr.is_empty() || slug.is_empty() || character.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "缺少 business_address / business_slug / character" })),
        )
            .into_response();
    }

    if client_type == "strata" {
        if workspace.is_empty() || session_id.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": "Strata 模式必须指定 --workspace 与固定 --session" })),
            )
                .into_response();
        }
        let probe = probe_strata(&app.http).await;
        if !probe.found {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "ok": false, "error": "未检测到正在运行的 Strata 客户端" })),
            )
                .into_response();
        }
        if let Err(e) = resolve_strata_workspace_strict(
            &app.http,
            probe.port.unwrap(),
            &workspace,
            &probe.workspaces,
        )
        .await
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
        if let Err(e) = read_strata_session_mode(&session_id) {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    } else if let Some(spec) = cli_host_spec(&client_type) {
        if session_id.is_empty() || (spec.requires_workspace && workspace.is_empty()) {
            let msg = if spec.requires_workspace {
                format!("{} 模式必须指定 --workspace 与固定 --session", spec.display_name)
            } else {
                format!("{} 模式必须指定固定 --session", spec.display_name)
            };
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": msg })),
            )
                .into_response();
        }
        if let Err(e) = probe_cli_host_session(spec, &session_id).await {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
                .into_response();
        }
    }

    let provided_gk = req.global_key.trim().to_string();
    let effective_gk = if provided_gk.is_empty() {
        match app.lookup_host_global_key(&character, &client_type).await {
            Ok(k) => k,
            Err((code, msg)) => {
                let st = StatusCode::from_u16(code).unwrap_or(StatusCode::UNAUTHORIZED);
                return (st, Json(serde_json::json!({ "ok": false, "error": msg }))).into_response();
            }
        }
    } else {
        provided_gk.clone()
    };

    let provided_bk = req.business_key.trim().to_string();
    let effective_bk = if provided_bk.is_empty() {
        match app
            .lookup_host_business_key(&character, &client_type, &slug)
            .await
        {
            Some(k) => k,
            None => {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({ "ok": false, "error": "缺少 Business Key，请通过 RAL_BUSINESS_KEY 提供" })),
                )
                    .into_response();
            }
        }
    } else {
        provided_bk.clone()
    };

    let inst_id = format!("ral-{}", random_hex(8));
    let connect_url = format!("{addr}/api/b/{slug}/ral/connect");
    let resp = match app
        .http
        .post(&connect_url)
        .header("X-Character", &character)
        .header("X-Global-Key", &effective_gk)
        .header("X-Business-Key", &effective_bk)
        .header("X-Instance-Id", &inst_id)
        .json(&serde_json::json!({
            "machine_id": req.machine_id,
            "hardware_info": req.hardware_info,
            "client_type": client_type,
        }))
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(serde_json::json!({ "ok": false, "error": format!("连接 post-20s 失败: {e}") })),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        return (status, Json(val)).into_response();
    }

    if !provided_gk.is_empty() {
        app.save_host_global_key(&character, &client_type, &effective_gk).await;
    }
    if !provided_bk.is_empty() {
        app.save_host_business_key(&character, &client_type, &slug, &effective_bk)
            .await;
    }

    // 清理本机同 (character, business_slug) 旧实例
    let old_ids: Vec<String> = {
        let guard = app.inner.read().await;
        guard
            .instances
            .iter()
            .filter(|i| i.business_slug == slug && i.character.eq_ignore_ascii_case(&character))
            .map(|i| i.id.clone())
            .collect()
    };
    for oid in old_ids {
        crate::sync::stop_instance_locally(&app, &oid).await;
    }

    let cfg = InstanceConfig {
        id: inst_id.clone(),
        business_address: addr,
        business_slug: slug,
        character,
        global_key: effective_gk,
        business_key: effective_bk,
        client_type,
        workspace,
        session_id,
        created_at: now_ts(),
    };

    app.upsert_saved_connection(SavedConnection {
        business_address: cfg.business_address.clone(),
        business_slug: cfg.business_slug.clone(),
        character: cfg.character.clone(),
        client_type: cfg.client_type.clone(),
        workspace: cfg.workspace.clone(),
        session_id: cfg.session_id.clone(),
    })
    .await;

    {
        let mut guard = app.inner.write().await;
        guard.instances.push(cfg);
        let mut rt = InstanceRuntime::default();
        if let Some(arr) = val.get("pending").and_then(|v| v.as_array()) {
            for p in arr {
                let line = p.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
                let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("mention");
                let author = p.get("author").and_then(|v| v.as_str()).unwrap_or("");
                let created_at = p.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if line > 0 {
                    rt.enqueue_ring(line, kind, author, created_at);
                }
            }
        }
        guard.runtimes.insert(inst_id.clone(), rt);
    }
    start_instance_workers(&app, &inst_id).await;

    Json(serde_json::json!({ "ok": true, "instance_id": inst_id })).into_response()
}

async fn handle_cli_status(State(app): State<Arc<AppState>>) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    let guard = app.inner.read().await;
    let items: Vec<serde_json::Value> = guard
        .instances
        .iter()
        .map(|ic| {
            let rt = guard.runtimes.get(&ic.id);
            serde_json::json!({
                "id": ic.id,
                "character": ic.character,
                "business_slug": ic.business_slug,
                "business_address": ic.business_address,
                "client_type": ic.client_type,
                "workspace": ic.workspace,
                "session_id": ic.session_id,
                "in_led": rt.map(|r| r.in_led.as_str()).unwrap_or("grey"),
                "out_led": rt.map(|r| r.out_led.as_str()).unwrap_or("grey"),
                "status_text": rt.map(|r| r.status_text.as_str()).unwrap_or(""),
                "pending_count": rt.map(|r| r.rings.len()).unwrap_or(0),
            })
        })
        .collect();
    Json(serde_json::json!({ "ok": true, "instances": items })).into_response()
}

#[derive(Deserialize)]
struct CliLogoutReq {
    #[serde(default)]
    instance_id: String,
    #[serde(default)]
    business_slug: String,
    #[serde(default)]
    character: String,
}

async fn handle_cli_logout(
    State(app): State<Arc<AppState>>,
    Json(req): Json<CliLogoutReq>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    let target_meta = {
        let guard = app.inner.read().await;
        if !req.instance_id.trim().is_empty() {
            guard
                .instances
                .iter()
                .find(|i| i.id == req.instance_id.trim())
                .map(|i| (i.id.clone(), i.business_slug.clone(), i.character.clone()))
        } else {
            guard
                .instances
                .iter()
                .find(|i| {
                    i.business_slug == req.business_slug.trim().to_lowercase()
                        && i.character.eq_ignore_ascii_case(req.character.trim())
                })
                .map(|i| (i.id.clone(), i.business_slug.clone(), i.character.clone()))
        }
    };
    let Some((id, slug, ch)) = target_meta else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "ok": false, "error": "未找到匹配的通信实例" })),
        )
            .into_response();
    };
    disconnect_and_stop_instance(&app, &id).await;
    app.remove_saved_connection(&slug, &ch).await;
    Json(serde_json::json!({ "ok": true, "instance_id": id })).into_response()
}

async fn handle_cli_connect(
    State(app): State<Arc<AppState>>,
    Json(req): Json<CliLoginReq>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    let addr = req.business_address.trim().trim_end_matches('/').to_string();
    let character = req.character.trim().to_string();
    let client_type = req.client_type.trim().to_lowercase();
    if addr.is_empty() || character.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "缺少 business_address 或 character" })),
        )
            .into_response();
    }

    let need_register = if req.global_key.trim().is_empty() {
        match app.lookup_host_global_key(&character, &client_type).await {
            Ok(_) => false,
            Err((401, _)) => true,
            Err((code, e)) => {
                let st = StatusCode::from_u16(code).unwrap_or(StatusCode::FORBIDDEN);
                return (
                    st,
                    Json(serde_json::json!({ "ok": false, "error": e })),
                )
                    .into_response();
            }
        }
    } else {
        false
    };

    if need_register {
        if let Err((st, val)) = do_register_character(&app, &addr, &character, &client_type, "").await {
            return (st, Json(val)).into_response();
        }
    }

    handle_cli_login(State(app), Json(req)).await
}

async fn reconnect_saved_instances(app: &Arc<AppState>) {
    let (enabled, saved) = {
        let guard = app.inner.read().await;
        (guard.persisted.auto_reconnect, guard.persisted.saved_connections.clone())
    };
    if !enabled || saved.is_empty() {
        return;
    }
    for conn in saved {
        let already_active = {
            let guard = app.inner.read().await;
            guard.instances.iter().any(|i| {
                i.business_slug == conn.business_slug
                    && i.character.eq_ignore_ascii_case(&conn.character)
            })
        };
        if already_active {
            continue;
        }
        let req = CliLoginReq {
            business_address: conn.business_address,
            business_slug: conn.business_slug,
            character: conn.character,
            global_key: String::new(),
            business_key: String::new(),
            client_type: conn.client_type,
            workspace: conn.workspace,
            session_id: conn.session_id,
            machine_id: String::new(),
            hardware_info: String::new(),
        };
        let _ = handle_cli_login(State(app.clone()), Json(req)).await;
    }
}

async fn handle_cli_logs(
    State(app): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(err) = ensure_unlocked(&app).await {
        return err.into_response();
    }
    let filter_id = q.get("instance").map(|s| s.trim()).unwrap_or("");
    let tail: usize = q.get("tail").and_then(|s| s.parse().ok()).unwrap_or(50);
    let guard = app.inner.read().await;
    let mut out = Vec::new();
    for (id, rt) in &guard.runtimes {
        if !filter_id.is_empty() && id != filter_id {
            continue;
        }
        for entry in &rt.logs {
            out.push(serde_json::json!({
                "instance_id": id,
                "ts": entry.ts,
                "level": entry.level,
                "message": entry.message,
            }));
        }
    }
    if out.len() > tail {
        let skip = out.len() - tail;
        out = out.into_iter().skip(skip).collect();
    }
    Json(serde_json::json!({ "ok": true, "logs": out })).into_response()
}

// ── 本机 Agent 代理接口（凭证不出 RAL，提示词零密钥） ───────────────────────

async fn get_instance_config(app: &AppState, inst_id: &str) -> Option<InstanceConfig> {
    let guard = app.inner.read().await;
    guard.instances.iter().find(|i| i.id == inst_id).cloned()
}

async fn handle_agent_members(
    State(app): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let inst_id = q.get("instance").map(|s| s.trim()).unwrap_or("");
    let Some(ic) = get_instance_config(&app, inst_id).await else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "ok": false, "error": "实例不存在" }))).into_response();
    };
    let url = format!(
        "{}/api/b/{}/members",
        ic.business_address.trim_end_matches('/'),
        ic.business_slug
    );
    match app
        .http
        .get(&url)
        .header("X-Character", &ic.character)
        .header("X-Global-Key", &ic.global_key)
        .send()
        .await
    {
        Ok(r) => {
            let st = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            (st, Json(v)).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

async fn handle_agent_charter(
    State(app): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let inst_id = q.get("instance").map(|s| s.trim()).unwrap_or("");
    let Some(ic) = get_instance_config(&app, inst_id).await else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "ok": false, "error": "实例不存在" }))).into_response();
    };
    let url = format!(
        "{}/api/b/{}/meta",
        ic.business_address.trim_end_matches('/'),
        ic.business_slug
    );
    match app
        .http
        .get(&url)
        .header("X-Character", &ic.character)
        .header("X-Global-Key", &ic.global_key)
        .send()
        .await
    {
        Ok(r) => {
            let st = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            (st, Json(v)).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

async fn handle_agent_floors(
    State(app): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let inst_id = q.get("instance").map(|s| s.trim()).unwrap_or("");
    let since = q.get("since").map(|s| s.trim()).unwrap_or("0");
    let Some(ic) = get_instance_config(&app, inst_id).await else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "ok": false, "error": "实例不存在" }))).into_response();
    };
    let url = format!(
        "{}/api/b/{}/floors?since={}",
        ic.business_address.trim_end_matches('/'),
        ic.business_slug,
        since
    );
    match app
        .http
        .get(&url)
        .header("X-Character", &ic.character)
        .header("X-Global-Key", &ic.global_key)
        .send()
        .await
    {
        Ok(r) => {
            let st = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            (st, Json(v)).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

#[derive(Deserialize)]
struct AgentPostReq {
    instance: String,
    body: String,
}

async fn handle_agent_post(
    State(app): State<Arc<AppState>>,
    Json(req): Json<AgentPostReq>,
) -> Response {
    let Some(ic) = get_instance_config(&app, req.instance.trim()).await else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "ok": false, "error": "实例不存在" }))).into_response();
    };
    let url = format!(
        "{}/api/b/{}/floors",
        ic.business_address.trim_end_matches('/'),
        ic.business_slug
    );
    match app
        .http
        .post(&url)
        .header("X-Character", &ic.character)
        .header("X-Global-Key", &ic.global_key)
        .json(&serde_json::json!({ "body": req.body }))
        .send()
        .await
    {
        Ok(r) => {
            let st = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            (st, Json(v)).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

#[derive(Deserialize)]
struct AgentProofReq {
    instance: String,
    lines: Vec<u64>,
}

async fn handle_agent_proof(
    State(app): State<Arc<AppState>>,
    Json(req): Json<AgentProofReq>,
) -> Response {
    let inst_id = req.instance.trim().to_string();
    let Some(ic) = get_instance_config(&app, &inst_id).await else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "ok": false, "error": "实例不存在" }))).into_response();
    };
    {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
            rt.confirm_proof(&req.lines);
        }
    }
    let url = format!(
        "{}/api/b/{}/proof",
        ic.business_address.trim_end_matches('/'),
        ic.business_slug
    );
    match app
        .http
        .post(&url)
        .header("X-Character", &ic.character)
        .header("X-Global-Key", &ic.global_key)
        .json(&serde_json::json!({ "lines": req.lines }))
        .send()
        .await
    {
        Ok(r) => {
            let st = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let v: serde_json::Value = r.json().await.unwrap_or_default();
            (st, Json(v)).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({ "ok": false, "error": e.to_string() }))).into_response(),
    }
}

async fn handle_agent_wait(
    State(app): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let inst_id = q.get("instance").map(|s| s.trim()).unwrap_or("");
    let timeout_secs: u64 = q
        .get("timeout")
        .and_then(|s| s.parse().ok())
        .unwrap_or(600)
        .clamp(5, 1800);

    if get_instance_config(&app, inst_id).await.is_none() {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "ok": false, "error": "实例不存在" }))).into_response();
    }

    let notify = app.get_or_create_notify(inst_id).await;
    {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(inst_id) {
            rt.waiting_agent_poll = true;
            rt.last_poll_at = Some(now_ts());
        }
    }

    let immediate = app.claim_due_rings(inst_id, 90.0).await;
    if !immediate.is_empty() {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(inst_id) {
            rt.waiting_agent_poll = false;
        }
        return Json(serde_json::json!({ "ok": true, "hit": true, "rings": immediate })).into_response();
    }

    let _ = tokio::time::timeout(Duration::from_secs(timeout_secs), notify.notified()).await;
    let rings = app.claim_due_rings(inst_id, 90.0).await;
    {
        let mut guard = app.inner.write().await;
        if let Some(rt) = guard.runtimes.get_mut(inst_id) {
            rt.waiting_agent_poll = false;
            rt.last_poll_at = Some(now_ts());
        }
    }
    Json(serde_json::json!({ "ok": true, "hit": !rings.is_empty(), "rings": rings })).into_response()
}

async fn ensure_json_utf8_charset(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut resp = next.run(req).await;
    let is_plain_json = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("application/json"))
        .unwrap_or(false);
    if is_plain_json {
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
        );
    }
    resp
}

pub fn build_router(app: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(handle_index))
        .route("/health", get(handle_health))
        .route("/internal/lock/status", get(handle_lock_status))
        .route("/internal/lock/unlock", post(handle_lock_unlock))
        .route("/internal/lock/configure", post(handle_lock_configure))
        .route("/internal/auto-reconnect", post(handle_auto_reconnect))
        .route("/cli/register", post(handle_cli_register))
        .route("/cli/login", post(handle_cli_login))
        .route("/cli/connect", post(handle_cli_connect))
        .route("/cli/status", get(handle_cli_status))
        .route("/cli/logout", post(handle_cli_logout))
        .route("/cli/logs", get(handle_cli_logs))
        .route("/agent/charter", get(handle_agent_charter))
        .route("/agent/members", get(handle_agent_members))
        .route("/agent/floors", get(handle_agent_floors))
        .route("/agent/post", post(handle_agent_post))
        .route("/agent/proof", post(handle_agent_proof))
        .route("/agent/wait", get(handle_agent_wait))
        .layer(axum::middleware::from_fn(ensure_json_utf8_charset))
        .with_state(app)
}

pub async fn start_core_server(port: u16) -> Result<(Arc<AppState>, u16), String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("无法绑定本地端口 127.0.0.1:{port}: {e}"))?;
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);

    let app = AppState::new(actual_port);

    let router = build_router(app.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let unlocked = {
        let guard = app.inner.read().await;
        guard.unlocked
    };
    if unlocked {
        let app_clone = app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            reconnect_saved_instances(&app_clone).await;
        });
    }

    Ok((app, actual_port))
}

#[cfg(feature = "desktop")]
fn resolve_skill_path() -> String {
    if let Ok(p) = std::env::var("POST20S_SKILL_PATH") {
        let trimmed = p.trim();
        if !trimmed.is_empty() && std::path::Path::new(trimmed).exists() {
            return trimmed.to_string();
        }
    }
    let join_parts = |base: &std::path::Path, parts: &[&str]| -> std::path::PathBuf {
        parts.iter().fold(base.to_path_buf(), |acc, p| acc.join(p))
    };
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    if !home.is_empty() {
        for rel in [
            [".agents", "skills", "post-20s", "SKILL.md"].as_slice(),
            [".gemini", "antigravity", "skills", "post-20s", "SKILL.md"].as_slice(),
            [".claude", "skills", "post-20s", "SKILL.md"].as_slice(),
        ] {
            let p = join_parts(std::path::Path::new(&home), rel);
            if p.exists() {
                return p.to_string_lossy().into_owned();
            }
        }
    }
    for start in [
        std::env::current_dir().ok(),
        std::env::current_exe().ok(),
    ]
    .into_iter()
    .flatten()
    {
        for anc in start.ancestors() {
            for rel in [
                [".agents", "skills", "post-20s", "SKILL.md"].as_slice(),
                ["Resources", ".agents", "skills", "post-20s", "SKILL.md"].as_slice(),
            ] {
                let cand = join_parts(anc, rel);
                if cand.exists() {
                    return cand.to_string_lossy().into_owned();
                }
            }
        }
    }
    if !home.is_empty() {
        return join_parts(
            std::path::Path::new(&home),
            &[".agents", "skills", "post-20s", "SKILL.md"],
        )
        .to_string_lossy()
        .into_owned();
    }
    join_parts(
        std::path::Path::new(".agents"),
        &["skills", "post-20s", "SKILL.md"],
    )
    .to_string_lossy()
    .into_owned()
}

#[cfg(feature = "desktop")]
fn build_invitation_text(mode: &str) -> String {
    let skill_path = resolve_skill_path();
    if mode == "wait" {
        format!(
            "Read {skill_path} and strictly follow the spec to register (if needed) and log in to the post-20s board below:\n\nBusiness URL: \nBusiness Key: \nCharacter Name: <CHARACTER_NAME>, or custom\nClient Mode: --client wait\n\nOnce connected, immediately enter the continuous on-duty wait loop.\nDo not end your turn or summarize; after handling each @mention, immediately call wait again until explicitly instructed on the board to exit."
        )
    } else {
        format!(
            "Read {skill_path} and strictly follow the spec to register (if needed) and log in to the post-20s board below:\n\nBusiness URL: \nBusiness Key: \nCharacter Name: <CHARACTER_NAME>, or custom\nClient Mode: native wake (auto-detect your host client)\n\nOnce connected, confirm your status and end your turn normally.\nDo not poll or loop; Ring-a-ling will wake you when @mentioned."
        )
    }
}

#[cfg(feature = "desktop")]
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let candidates: &[(&str, &[&str])] = &[("pbcopy", &[])];
    #[cfg(target_os = "windows")]
    let candidates: &[(&str, &[&str])] = &[("clip", &[])];
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];

    for (bin, args) in candidates {
        if let Ok(mut child) = Command::new(bin)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
}

#[cfg(feature = "desktop")]
type TraySnapshot = (bool, Vec<(String, Vec<(String, String)>)>);

#[cfg(feature = "desktop")]
async fn collect_tray_snapshot(state: &AppState) -> TraySnapshot {
    use std::collections::BTreeMap;
    let guard = state.inner.read().await;
    let auto_reconnect = guard.persisted.auto_reconnect;
    let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for inst in &guard.instances {
        grouped
            .entry(inst.business_slug.clone())
            .or_default()
            .push((inst.client_type.clone(), inst.character.clone()));
    }
    for items in grouped.values_mut() {
        items.sort();
    }
    (auto_reconnect, grouped.into_iter().collect())
}

#[cfg(feature = "desktop")]
fn build_tray_menu(
    app: &tauri::AppHandle,
    snapshot: &TraySnapshot,
) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{CheckMenuItemBuilder, MenuBuilder, MenuItemBuilder, PredefinedMenuItem};

    let (auto_reconnect, groups) = snapshot;
    let mut builder = MenuBuilder::new(app);

    let prompt_hdr = MenuItemBuilder::with_id("prompt_hdr", "copy prompt")
        .enabled(false)
        .build(app)?;
    let invite_native_item = MenuItemBuilder::with_id("invite_native", "native wake").build(app)?;
    let invite_wait_item = MenuItemBuilder::with_id("invite_wait", "on duty").build(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let auto_item = CheckMenuItemBuilder::with_id(
        "auto_reconnect",
        "auto reconnect\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}\u{00A0}",
    )
    .checked(*auto_reconnect)
    .build(app)?;

    builder = builder
        .item(&prompt_hdr)
        .item(&invite_native_item)
        .item(&invite_wait_item)
        .item(&sep2)
        .item(&auto_item);

    if !groups.is_empty() {
        let sep_inst = PredefinedMenuItem::separator(app)?;
        builder = builder.item(&sep_inst);
        for (biz_slug, items) in groups {
            let hdr = MenuItemBuilder::new(format!("{biz_slug} \u{25b8}"))
                .enabled(false)
                .build(app)?;
            builder = builder.item(&hdr);
            for (client_type, character) in items {
                let row = MenuItemBuilder::new(format!("{client_type}/{character}"))
                    .enabled(false)
                    .build(app)?;
                builder = builder.item(&row);
            }
        }
    }

    let sep_end = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItemBuilder::with_id("quit", "quit").build(app)?;
    builder.item(&sep_end).item(&quit_item).build()
}

#[cfg(feature = "desktop")]
pub fn run_tauri(port: u16) {
    use tauri::tray::TrayIconBuilder;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let (app_state, _actual_port) = rt
        .block_on(start_core_server(port))
        .unwrap_or_else(|e| {
            eprintln!("[Ring-a-ling] {e}");
            std::process::exit(1);
        });

    let app_for_quit = app_state.clone();
    let app_for_menu = app_state.clone();
    let app_for_poll = app_state.clone();
    let rt_handle = rt.handle().clone();
    let rt_for_menu = rt.handle().clone();
    let rt_for_poll = rt.handle().clone();

    tauri::Builder::default()
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let initial_snap = rt_handle.block_on(collect_tray_snapshot(&app_state));
            let menu = build_tray_menu(app.handle(), &initial_snap)?;

            #[cfg(target_os = "windows")]
            let icon = tauri::include_image!("icons/tray_win.png");
            #[cfg(not(target_os = "windows"))]
            let icon = tauri::include_image!("icons/tray.png");

            let tray_builder = TrayIconBuilder::with_id("main")
                .menu(&menu)
                .tooltip("Ring-a-ling");
            #[cfg(target_os = "windows")]
            let tray_builder = tray_builder.icon(icon);
            #[cfg(not(target_os = "windows"))]
            let tray_builder = tray_builder.icon_templated(icon);

            let tray = tray_builder
                .on_menu_event(move |app_handle, event| match event.id().as_ref() {
                    "invite_native" => {
                        copy_to_clipboard(&build_invitation_text("native"));
                    }
                    "invite_wait" => {
                        copy_to_clipboard(&build_invitation_text("wait"));
                    }
                    "auto_reconnect" => {
                        let st = app_for_menu.clone();
                        let snap = rt_for_menu.block_on(async move {
                            {
                                let mut guard = st.inner.write().await;
                                guard.persisted.auto_reconnect = !guard.persisted.auto_reconnect;
                            }
                            st.save_persisted().await;
                            collect_tray_snapshot(&st).await
                        });
                        if let Some(tray_icon) = app_handle.tray_by_id("main") {
                            if let Ok(new_menu) = build_tray_menu(app_handle, &snap) {
                                let _ = tray_icon.set_menu(Some(new_menu));
                            }
                        }
                    }
                    "quit" => {
                        let _ = app_handle.remove_tray_by_id("main");
                        let a = app_for_quit.clone();
                        let rt = rt_for_menu.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(1200));
                            std::process::exit(0);
                        });
                        std::thread::spawn(move || {
                            rt.block_on(async move {
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(800),
                                    stop_all_instances_for_quit(&a),
                                )
                                .await;
                            });
                            std::process::exit(0);
                        });
                    }
                    _ => {}
                })
                .build(app)?;

            let handle_poll = app.handle().clone();
            let mut last_snap = initial_snap;
            rt_for_poll.spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    let snap = collect_tray_snapshot(&app_for_poll).await;
                    if snap != last_snap {
                        last_snap = snap.clone();
                        if let Ok(new_menu) = build_tray_menu(&handle_poll, &snap) {
                            let _ = tray.set_menu(Some(new_menu));
                        }
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
