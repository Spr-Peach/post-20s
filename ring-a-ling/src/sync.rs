use crate::adapters::spawn_instance_adapter;
use crate::state::{AppState, InstanceConfig, InstanceRuntime};
use futures_util::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub async fn start_instance_workers(app: &Arc<AppState>, inst_id: &str) {
    let (cancel_tx, cancel_rx) = watch::channel(false);
    {
        let mut guard = app.inner.write().await;
        if guard.shutting_down {
            return;
        }
        if let Some(old_tx) = guard.cancels.insert(inst_id.to_string(), cancel_tx) {
            let _ = old_tx.send(true);
        }
        guard
            .runtimes
            .entry(inst_id.to_string())
            .or_insert_with(InstanceRuntime::default);
    }

    spawn_sse_worker(app.clone(), inst_id.to_string(), cancel_rx.clone());
    spawn_heartbeat_worker(app.clone(), inst_id.to_string(), cancel_rx.clone());
    spawn_instance_adapter(app.clone(), inst_id.to_string(), cancel_rx);
}

pub async fn stop_instance_locally(app: &Arc<AppState>, inst_id: &str) {
    let cancel = {
        let mut guard = app.inner.write().await;
        guard.instances.retain(|i| i.id != inst_id);
        guard.runtimes.remove(inst_id);
        guard.notifies.remove(inst_id);
        guard.cancels.remove(inst_id)
    };
    if let Some(tx) = cancel {
        let _ = tx.send(true);
    }
}

pub async fn disconnect_and_stop_instance(app: &Arc<AppState>, inst_id: &str) {
    let inst = {
        let guard = app.inner.read().await;
        guard.instances.iter().find(|i| i.id == inst_id).cloned()
    };
    if let Some(ic) = inst {
        let url = format!(
            "{}/api/b/{}/ral/disconnect",
            ic.business_address.trim_end_matches('/'),
            ic.business_slug
        );
        let _ = app
            .http
            .post(&url)
            .header("X-Character", &ic.character)
            .header("X-Global-Key", &ic.global_key)
            .header("X-Business-Key", &ic.business_key)
            .header("X-Instance-Id", &ic.id)
            .timeout(Duration::from_secs(3))
            .send()
            .await;
    }
    stop_instance_locally(app, inst_id).await;
}

pub async fn stop_all_instances_for_quit(app: &Arc<AppState>) {
    let ids_and_configs: Vec<InstanceConfig> = {
        let mut guard = app.inner.write().await;
        guard.shutting_down = true;
        for (_, tx) in guard.cancels.drain() {
            let _ = tx.send(true);
        }
        guard.runtimes.clear();
        guard.notifies.clear();
        std::mem::take(&mut guard.instances)
    };
    for ic in ids_and_configs {
        let url = format!(
            "{}/api/b/{}/ral/disconnect",
            ic.business_address.trim_end_matches('/'),
            ic.business_slug
        );
        let _ = app
            .http
            .post(&url)
            .header("X-Character", &ic.character)
            .header("X-Global-Key", &ic.global_key)
            .header("X-Business-Key", &ic.business_key)
            .header("X-Instance-Id", &ic.id)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
    }
}

pub async fn push_status_to_board(app: &Arc<AppState>, inst_id: &str) {
    let (inst, in_led, out_led, working, status_text) = {
        let guard = app.inner.read().await;
        if guard.shutting_down {
            return;
        }
        let Some(ic) = guard.instances.iter().find(|i| i.id == inst_id) else {
            return;
        };
        let Some(rt) = guard.runtimes.get(inst_id) else {
            return;
        };
        (
            ic.clone(),
            rt.in_led.clone(),
            rt.out_led.clone(),
            rt.active_turn,
            rt.status_text.clone(),
        )
    };
    let url = format!(
        "{}/api/b/{}/ral/status",
        inst.business_address.trim_end_matches('/'),
        inst.business_slug
    );
    let Ok(resp) = app
        .http
        .post(&url)
        .header("X-Character", &inst.character)
        .header("X-Global-Key", &inst.global_key)
        .header("X-Business-Key", &inst.business_key)
        .header("X-Instance-Id", &inst.id)
        .json(&serde_json::json!({
            "in_led": in_led,
            "out_led": out_led,
            "working": working,
            "status_text": status_text,
        }))
        .timeout(Duration::from_secs(4))
        .send()
        .await
    else {
        return;
    };

    let status = resp.status().as_u16();
    if status == 200 {
        return;
    }
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    let code = val.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if status == 401 || status == 403 || (status == 409 && code == "takeover") {
        stop_instance_locally(app, inst_id).await;
        return;
    }
    if status == 409 && code == "missing" {
        let reconn_url = format!(
            "{}/api/b/{}/ral/connect",
            inst.business_address.trim_end_matches('/'),
            inst.business_slug
        );
        if let Ok(r2) = app
            .http
            .post(&reconn_url)
            .header("X-Character", &inst.character)
            .header("X-Global-Key", &inst.global_key)
            .header("X-Business-Key", &inst.business_key)
            .header("X-Instance-Id", &inst.id)
            .json(&serde_json::json!({
                "client_type": inst.client_type,
                "reconnect": true,
            }))
            .timeout(Duration::from_secs(4))
            .send()
            .await
        {
            let s2 = r2.status().as_u16();
            if s2 == 401 || s2 == 403 || s2 == 409 {
                stop_instance_locally(app, inst_id).await;
            } else if r2.status().is_success() {
                let mut guard = app.inner.write().await;
                if let Some(rt) = guard.runtimes.get_mut(inst_id) {
                    rt.push_log("info", "服务端实例记录丢失，已自动重新注册");
                }
            }
        }
    }
}

fn spawn_heartbeat_worker(
    app: Arc<AppState>,
    inst_id: String,
    mut cancel_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_rx.changed() => { if *cancel_rx.borrow() { break; } }
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
            if *cancel_rx.borrow() {
                break;
            }
            push_status_to_board(&app, &inst_id).await;
        }
    });
}

fn spawn_sse_worker(
    app: Arc<AppState>,
    inst_id: String,
    mut cancel_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut backoff_secs = 2u64;

        loop {
            if *cancel_rx.borrow() {
                break;
            }
            let Some(inst) = ({
                let guard = app.inner.read().await;
                if guard.shutting_down {
                    break;
                }
                guard.instances.iter().find(|i| i.id == inst_id).cloned()
            }) else {
                break;
            };

            let url = format!(
                "{}/api/b/{}/events",
                inst.business_address.trim_end_matches('/'),
                inst.business_slug
            );
            let req = app
                .http
                .get(&url)
                .header("Accept", "text/event-stream")
                .header("X-Character", &inst.character)
                .header("X-Global-Key", &inst.global_key)
                .header("X-Business-Key", &inst.business_key)
                .header("X-Instance-Id", &inst.id);

            let resp = tokio::select! {
                _ = cancel_rx.changed() => { break; }
                r = req.send() => r,
            };

            match resp {
                Ok(r) if r.status().is_success() => {
                    backoff_secs = 2;
                    {
                        let mut guard = app.inner.write().await;
                        if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                            rt.in_led = "green".to_string();
                            rt.push_log("info", format!("SSE 已连接 {}/b/{}", inst.business_address, inst.business_slug));
                        }
                    }
                    push_status_to_board(&app, &inst_id).await;

                    let mut stream = r.bytes_stream();
                    let mut buf = String::new();
                    let mut cur_event = String::new();
                    let mut cur_data = String::new();
                    let mut fatal_stop = false;

                    loop {
                        tokio::select! {
                            _ = cancel_rx.changed() => {
                                if *cancel_rx.borrow() {
                                    fatal_stop = true;
                                    break;
                                }
                            }
                            chunk = tokio::time::timeout(Duration::from_secs(45), stream.next()) => {
                                match chunk {
                                    Err(_) => {
                                        {
                                            let mut guard = app.inner.write().await;
                                            if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                                                rt.in_led = "amber".to_string();
                                                rt.push_log("warn", "SSE 读超时（45秒无保活/事件），准备重连");
                                            }
                                        }
                                        push_status_to_board(&app, &inst_id).await;
                                        break;
                                    }
                                    Ok(Some(Ok(bytes))) => {
                                        buf.push_str(&String::from_utf8_lossy(&bytes));
                                        while let Some(pos) = buf.find('\n') {
                                            let line = buf[..pos].trim_end_matches('\r').to_string();
                                            buf.drain(..=pos);
                                            if line.is_empty() {
                                                if !cur_data.is_empty() {
                                                    let ev_name = if cur_event.is_empty() { "message" } else { &cur_event };
                                                    let stop = handle_sse_event(&app, &inst_id, ev_name, &cur_data).await;
                                                    if stop {
                                                        fatal_stop = true;
                                                        break;
                                                    }
                                                }
                                                cur_event.clear();
                                                cur_data.clear();
                                            } else if let Some(rest) = line.strip_prefix("event:") {
                                                cur_event = rest.trim().to_string();
                                            } else if let Some(rest) = line.strip_prefix("data:") {
                                                if !cur_data.is_empty() {
                                                    cur_data.push('\n');
                                                }
                                                cur_data.push_str(rest.trim_start());
                                            }
                                        }
                                        if fatal_stop {
                                            break;
                                        }
                                    }
                                    Ok(Some(Err(e))) => {
                                        {
                                            let mut guard = app.inner.write().await;
                                            if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                                                rt.in_led = "amber".to_string();
                                                rt.push_log("warn", format!("SSE 流断开: {e}"));
                                            }
                                        }
                                        push_status_to_board(&app, &inst_id).await;
                                        break;
                                    }
                                    Ok(None) => break,
                                }
                            }
                        }
                    }

                    if fatal_stop {
                        break;
                    }
                }
                Ok(r) => {
                    let code = r.status().as_u16();
                    let txt = r.text().await.unwrap_or_default();
                    let mut guard = app.inner.write().await;
                    if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                        rt.in_led = "red".to_string();
                        rt.push_log("error", format!("SSE 鉴权/连接失败 ({code}): {txt}"));
                    }
                    if code == 401 || code == 403 {
                        drop(guard);
                        stop_instance_locally(&app, &inst_id).await;
                        break;
                    }
                }
                Err(e) => {
                    {
                        let mut guard = app.inner.write().await;
                        if let Some(rt) = guard.runtimes.get_mut(&inst_id) {
                            rt.in_led = "amber".to_string();
                            rt.push_log("warn", format!("连接版面失败: {e}"));
                        }
                    }
                    push_status_to_board(&app, &inst_id).await;
                }
            }

            tokio::select! {
                _ = cancel_rx.changed() => { break; }
                _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
            }
            backoff_secs = (backoff_secs * 2).min(30);
        }
    });
}

async fn handle_sse_event(app: &Arc<AppState>, inst_id: &str, event: &str, data: &str) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
        return false;
    };
    match event {
        "snapshot" => {
            let mut added = false;
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(inst_id) {
                if let Some(arr) = val.get("pending").and_then(|v| v.as_array()) {
                    for p in arr {
                        let line = p.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
                        let kind = p.get("kind").and_then(|v| v.as_str()).unwrap_or("mention");
                        let author = p.get("author").and_then(|v| v.as_str()).unwrap_or("");
                        let created_at = p.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        if line > 0 && rt.enqueue_ring(line, kind, author, created_at) {
                            added = true;
                        }
                    }
                }
            }
            drop(guard);
            if added {
                app.notify_instance(inst_id).await;
            }
            false
        }
        "ring" => {
            let line = val.get("line").and_then(|v| v.as_u64()).unwrap_or(0);
            let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("mention");
            let author = val.get("author").and_then(|v| v.as_str()).unwrap_or("");
            let created_at = val.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if line > 0 {
                let mut guard = app.inner.write().await;
                if let Some(rt) = guard.runtimes.get_mut(inst_id) {
                    if rt.enqueue_ring(line, kind, author, created_at) {
                        drop(guard);
                        app.notify_instance(inst_id).await;
                    }
                }
            }
            false
        }
        "proof_synced" => {
            let ch = val.get("character").and_then(|v| v.as_str()).unwrap_or("");
            let lines: Vec<u64> = val
                .get("marked")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_u64()).collect())
                .unwrap_or_default();
            if !lines.is_empty() {
                let mut guard = app.inner.write().await;
                let my_char = guard
                    .instances
                    .iter()
                    .find(|i| i.id == inst_id)
                    .map(|i| i.character.clone())
                    .unwrap_or_default();
                if ch.eq_ignore_ascii_case(&my_char) {
                    if let Some(rt) = guard.runtimes.get_mut(inst_id) {
                        rt.confirm_proof(&lines);
                    }
                }
            }
            false
        }
        "member_removed" => {
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(inst_id) {
                rt.push_log("warn", "已被 Owner 移出该 Business，停止该实例");
            }
            drop(guard);
            stop_instance_locally(app, inst_id).await;
            true
        }
        "takeover" => {
            let reason = val
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("已被同 Character 新连接接管");
            let mut guard = app.inner.write().await;
            if let Some(rt) = guard.runtimes.get_mut(inst_id) {
                rt.push_log("warn", reason);
            }
            drop(guard);
            stop_instance_locally(app, inst_id).await;
            true
        }
        _ => false,
    }
}
