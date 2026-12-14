use crate::errors::AppError;
use super::model_relay;
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Mutex, time::{Duration, Instant}};

// Only the model panel populates this cache. A removable account owns its directory.
static DIRECTORY: Mutex<Option<(String, Vec<Value>)>> = Mutex::new(None);
pub(in crate::app) const PROFILE: &str = "00000000-0000-4000-8000-000000157210";

fn profile_library(local: &Path) -> std::path::PathBuf {
    local.join("CodexAppManager/claude-desktop/user-data/Local/Claude-3p/configLibrary")
}

pub(super) fn during_selection<T>(run: impl FnOnce() -> Result<T, AppError>) -> Result<T, AppError> {
    // manage() holds this same lock while it selects a wire ID and commits it.
    let _models = DIRECTORY.lock().unwrap_or_else(|e| e.into_inner());
    run()
}

fn error(reason: &str) -> AppError { AppError::Engine(reason.to_owned()) }

fn read(path: &Path) -> Result<Value, AppError> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(raw.strip_prefix(&[0xef,0xbb,0xbf]).unwrap_or(&raw))
            .map_err(|_| error("Claude 本机模型配置无法解析。")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(_) => Err(error("无法读取桌面用户的 Claude 模型配置。")),
    }
}

fn entry_id(value: &Value) -> Option<&str> {
    value.as_str().or_else(|| value.get("name")?.as_str())
}

fn native_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    !lower.starts_with("local-extra/") && !lower.starts_with("local-extra-")
        && (name.starts_with("claude-") || name.contains(".anthropic.claude-"))
        && name != "claude-sonnet-5-5-alchemy-structured"
}

fn extra_ids(profile: &Value) -> Result<Vec<String>, AppError> {
    let mut ids = Vec::new();
    if let Some(entries) = profile.get("inferenceModels").filter(|v| !v.is_null()) {
        for row in entries.as_array().ok_or_else(|| error("Claude 本机模型列表无法解析。"))? {
            let id = entry_id(row).ok_or_else(|| error("Claude 本机模型条目无法解析。"))?;
            if model_relay::target_for_wire(id).is_some() || !native_id(id) {
                ids.push(id.to_owned());
            }
        }
    }
    Ok(ids)
}

pub(super) fn picker_migration(local: &Path, identity: &str) -> Result<Value, AppError> {
    let profile = read(&profile_library(local).join(format!("{PROFILE}.json")))?;
    let mut entries = serde_json::Map::new();
    for id in extra_ids(&profile)? {
        if model_relay::target_for_wire(&id).is_none() {
            entries.insert(id.clone(), json!(model_relay::wire_for_target(&id)));
        }
    }
    let url = model_relay::endpoint(profile["inferenceGatewayBaseUrl"].as_str().unwrap_or(""), identity).map_err(AppError::Engine)?;
    Ok(json!({"operation":"migrate","entries":entries,"relayUrl":url}))
}
pub(super) fn local_catalog(query: Option<&str>) -> Option<Value> {
    let local = crate::app::usb_guard::local_data_paths().ok()?.local_app_data;
    let profile = read(&profile_library(&local).join(format!("{PROFILE}.json"))).ok()?;
    let entries = profile["inferenceModels"].as_array()?;
    let mut offset = 0;
    let mut count = entries.len();
    for (k,v) in url::form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "after_id" => offset = entries.iter().position(|e| entry_id(e) == Some(v.as_ref()))? + 1,
            "limit" => count = v.parse::<usize>().ok()?.clamp(1,200),
            _ => {}
        }
    }
    let rows: Vec<_> = entries.iter().skip(offset).take(count).filter_map(|e| {
        let id = entry_id(e)?;
        Some(json!({"id":id,"type":"model","display_name":e["labelOverride"].as_str().unwrap_or(id),
            "created_at":"1970-01-01T00:00:00Z"}))
    }).collect();
    Some(json!({"has_more":offset + rows.len() < entries.len(), "first_id":rows.first().map(|r| &r["id"]),
        "last_id":rows.last().map(|r| &r["id"]), "data":rows}))
}

fn picker_route(id: &str, mixed: bool, candidate: bool) -> Option<String> {
    (mixed && (candidate || model_relay::ROUTES.iter().any(|r| r.0 == id))).then(|| model_relay::wire_for_target(id))
}

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

// Desktop can express only a contiguous range via maxEffort.
fn probe_efforts(row: Option<&Value>, mut probe: impl FnMut(&str) -> Result<bool, String>)
    -> (Option<&'static str>, Option<String>) {
    if row.is_some_and(|r| r["effortDisabled"] == true) { return (None, None); }
    let limit = row.and_then(|r| r["maxEffort"].as_str());
    let mut confirmed = None;
    for level in EFFORTS {
        match probe(level) {
            Ok(true) => confirmed = Some(level),
            Ok(false) => break,
            Err(reason) => return (confirmed, Some(reason)),
        }
        if Some(level) == limit { break; }
    }
    (confirmed, None)
}

fn picker_options(wire: &str, cap: &str) -> Value {
    json!({"behavesAs":wire.rsplit('/').next(), "maxEffort":cap})
}

fn saved_id(id: &str, profile: &Value) -> String {
    if profile["inferenceGatewayBaseUrl"].as_str().and_then(model_relay::port).is_some() {
        if let Some(target) = model_relay::target_for_wire(id) { return target; }
    }
    id.to_owned()
}

// Claude Desktop's gateway validation rejects Gemini IDs even in the explicit
// inferenceModels list. This does not restrict Messages probes or the CLI.
fn desktop_rejects_model(id: &str) -> bool {
    id.to_ascii_lowercase().contains("gemini")
}

fn unavailable_in_picker(id: &str, classic: bool) -> bool {
    desktop_rejects_model(id) && !(classic && id == "gemini-4-neon")
}

fn check_desktop_model_action(operation: &str, model: Option<&str>, classic: bool) -> Result<(), AppError> {
    if matches!(operation, "add" | "default") && model.is_some_and(|id| unavailable_in_picker(id, classic)) {
        return Err(error("Claude Desktop 模型列表不支持此模型；Claude Messages 网关探测不受影响。"));
    }
    Ok(())
}

fn messages_transport_error(err: reqwest::Error) -> String {
    if err.is_timeout() {
        "Claude Messages 探测超时，请稍后重试。".into()
    } else if err.is_connect() {
        "无法连接 Claude Messages 网关，请检查网络后重试。".into()
    } else {
        "Claude Messages 网络传输失败，请稍后重试。".into()
    }
}

// Only the whitelisted category is returned to the UI or log. Upstream text may contain credentials.
fn messages_rejection(status: u16, envelope: &Value) -> (&'static str, &'static str) {
    let kind = envelope["error"]["type"].as_str();
    let code = envelope["code"].as_str().or_else(|| envelope["error"]["code"].as_str());
    let message = envelope["error"]["message"].as_str();
    match (status, code, kind, message) {
        (401, ..) | (403, Some("API_KEY_EXPIRED"), ..) => ("credential-rejected", "网关未接受当前 U 盘账号的凭据"),
        (403, Some("INSUFFICIENT_BALANCE" | "SUBSCRIPTION_NOT_FOUND" | "SUBSCRIPTION_INVALID"), ..)
            | (403, _, Some("billing_error" | "insufficient_quota"), _) => ("billing-restricted", "请检查当前账号的余额或订阅状态"),
        (403, Some("GROUP_NOT_ALLOWED"), ..) => ("group-denied", "当前账号无权使用这个网关分组"),
        (403, Some("ACCESS_DENIED"), ..) => ("source-denied", "网关限制了当前请求的来源"),
        (403, _, Some("permission_error"), Some("This group does not allow /v1/messages dispatch")) =>
            ("messages-dispatch-disabled", "当前网关分组未开放此模型线路的 Claude Messages 转发"),
        (403, ..) => ("messages-forbidden", "网关拒绝了这次 Claude Messages 探测，响应未说明具体限制"),
        (404, ..) => ("route-or-model-not-found", "网关未找到当前 Messages 路由或模型"),
        (429, ..) => ("upstream-rate-limited", "网关限流或额度受限，请稍后重试"),
        (500..=599, ..) => ("upstream-service-error", "网关或上游服务暂时出错，请稍后重试"),
        _ => ("messages-rejected", "网关未接受该模型的 Messages 请求"),
    }
}

// Claude Code reads Messages as SSE. Finish on message_stop even if the connection stays open.
fn check_messages_stream(mut reader: impl std::io::BufRead) -> Result<(), &'static str> {
    let mut started = false;
    let mut text_block = None;
    let mut saw_text = false;
    let mut line = String::new();
    let mut data = String::new();
    let mut name = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|_| "Messages 流读取失败")? == 0 {
            return Err("Messages 流在消息完成前中断");
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if !line.is_empty() {
            if let Some(part) = line.strip_prefix("data:") {
                data.push_str(part.strip_prefix(' ').unwrap_or(part));
                data.push('\n');
            } else if let Some(part) = line.strip_prefix("event:") {
                name = part.trim().to_owned();
            }
            continue;
        }
        if data.is_empty() { name.clear(); continue; }
        let event: Value = serde_json::from_str(&data).map_err(|_| "Messages 事件格式无效")?;
        data.clear();
        let kind = event["type"].as_str().ok_or("Messages 事件缺少类型")?;
        if !name.is_empty() && name != kind { return Err("Messages 事件类型不匹配"); }
        name.clear();
        match kind {
            "error" => return Err("网关在 Messages 流中返回错误"),
            "message_start" => {
                let msg = &event["message"];
                if started || msg["type"] != "message" || msg["role"] != "assistant" {
                    return Err("Messages 起始事件无效");
                }
                started = true;
            }
            "content_block_start" if started && event["content_block"]["type"] == "text" => {
                text_block = Some(event["index"].as_u64().ok_or("Messages 文本块缺少索引")?);
                saw_text |= event["content_block"]["text"].as_str().is_some_and(|s| !s.trim().is_empty());
            }
            "content_block_delta" if text_block.is_some() && text_block == event["index"].as_u64()
                && event["delta"]["type"] == "text_delta" => {
                saw_text |= event["delta"]["text"].as_str().is_some_and(|s| !s.trim().is_empty());
            }
            "content_block_stop" if text_block == event["index"].as_u64() => text_block = None,
            "message_stop" if started && text_block.is_none() && saw_text => return Ok(()),
            "message_stop" => return Err("本次 Messages 探测未取得完整的文本回复"),
            _ => {}
        }
    }
}

fn rejected_effort(status: u16, envelope: &Value) -> bool {
    if !matches!(status, 400 | 422) { return false; }
    let err = &envelope["error"];
    let param = err["param"].as_str().unwrap_or_default();
    let message = err["message"].as_str().unwrap_or_default().to_ascii_lowercase();
    let field = matches!(param, "output_config" | "output_config.effort" | "effort") ||
        ["output_config", "output config", "effort"].iter().any(|v| message.contains(v));
    field && (matches!(err["code"].as_str(), Some("unsupported_value" | "unsupported_parameter" | "invalid_value"))
        || ["not support", "unsupported", "not supported", "not permitted", "not allowed", "unknown",
            "unexpected", "invalid", "must be one of", "should be one of", "extra inputs"].iter().any(|v| message.contains(v)))
}

fn probe_messages_at(client: &reqwest::blocking::Client, endpoint: &str, api_key: &str, scheme: &Value,
                     model: &str, effort: Option<&str>) -> Result<Option<u16>, String> {
    use std::io::Read;

    let mut body = json!({"model":model,"stream":true,"max_tokens":16,"messages":[{"role":"user","content":"Reply briefly with OK."}]});
    if let Some(level) = effort {
        body["output_config"] = json!({"effort":level});
        body["max_tokens"] = json!(1024);
    }
    let req = client.post(endpoint)
        .header("user-agent", "Codex-App-Manager/local-capability-probe")
        .header("accept", "text/event-stream")
        .header("anthropic-version","2023-06-01")
        .header("content-type","application/json").body(body.to_string());
    let req = match scheme.as_str() {
        Some("x-api-key") => req.header("x-api-key",api_key),
        Some("bearer") | None => req.bearer_auth(api_key),
        _ => return Err("当前账号的鉴权方式无法用于 Claude Messages。".into()),
    };
    let response = req.send().map_err(messages_transport_error)?;
    let status = response.status().as_u16();
    let mut diag = crate::app::model_diagnostics::ProtocolDiagnostic::new("claude-messages", Some(model));
    diag.http(status, response.headers());
    if !response.status().is_success() {
        let mut body = Vec::new();
        let mut reader = response.take(16 * 1024 + 1);
        let envelope = if reader.read_to_end(&mut body).is_ok() && body.len() <= 16 * 1024 {
            serde_json::from_slice(&body).unwrap_or(Value::Null)
        } else { Value::Null };
        if effort.is_some() && rejected_effort(status, &envelope) {
            diag.error_code = Some("effort-unsupported");
            diag.record();
            return Ok(None);
        }
        let (category, reason) = messages_rejection(status, &envelope);
        diag.error_code = Some(category);
        diag.record();
        return Err(format!("{reason}（HTTP {status}）。"));
    }
    let is_stream = response.headers().get("content-type").and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next()).is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
    let result = if is_stream {
        check_messages_stream(std::io::BufReader::new(response.take(crate::app::model_probe::BODY_LIMIT as u64)))
    } else { Err("网关未返回 Claude Code 请求的 Messages 事件流") };
    if let Err(reason) = result {
        diag.error_code = Some("messages-stream-invalid");
        diag.record();
        return Err(format!("{reason}（HTTP {status}）。"));
    }
    Ok(Some(status))
}

fn probe_messages(client: &reqwest::blocking::Client, endpoint: &str, api_key: &str, scheme: &Value, model: &str) -> Result<u16, String> {
    probe_messages_at(client, endpoint, api_key, scheme, model, None)?
        .ok_or_else(|| "未收到 Claude Messages 探测结果。".to_owned())
}

pub(super) fn directory(api_key: &str, auth_scheme: &Value) -> Result<Vec<Value>, AppError> {
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none()).build().map_err(|_| error("无法打开 Claude 模型目录。"))?;
    read_directory(|cursor| {
        let mut url = reqwest::Url::parse("https://404token.xyz/v1/models").expect("fixed gateway URL");
        url.query_pairs_mut().append_pair("limit", "1000");
        if let Some(after) = cursor { url.query_pairs_mut().append_pair("after_id", after); }
        let req = client.get(url).header("anthropic-version", "2023-06-01");
        let req = match auth_scheme.as_str() {
            Some("x-api-key") => req.header("x-api-key", api_key),
            Some("bearer") | None => req.bearer_auth(api_key),
            _ => return Err(error("当前 Claude 网关鉴权方式无法用于目录查询。")),
        };
        let resp = req.send().and_then(|r| r.error_for_status()).map_err(|_| error("无法读取当前账号的 Claude 模型目录。"))?;
        serde_json::from_reader(resp).map_err(|_| error("Claude 目录响应不完整。"))
    })
}

fn messages_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder().timeout(Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::none()).build()
        .map_err(|_| "无法初始化 Claude Messages 网关连接。".to_owned())
}

const MESSAGES_URL: &str = "https://404token.xyz/v1/messages";

fn check_messages(client: &reqwest::blocking::Client, key: &str, scheme: &Value, model: &str) -> Result<(), String> {
    let started = Instant::now();
    let result = probe_messages(client, MESSAGES_URL, key, scheme, model);
    let id = if crate::app::model_diagnostics::safe_identifier(model) { model } else { "<redacted>" };
    match &result {
        Ok(status) => log::info!("Claude model probe model={id} http={status} elapsed_ms={}", started.elapsed().as_millis()),
        Err(reason) => log::warn!("Claude model probe model={id} elapsed_ms={} reason={reason}", started.elapsed().as_millis()),
    }
    result.map(|_| ())
}

fn read_directory(mut page_at: impl FnMut(Option<&str>) -> Result<Value, AppError>) -> Result<Vec<Value>, AppError> {
    let mut result = Vec::new();
    let mut cursor = None::<String>;
    let mut seen = std::collections::HashSet::new();
    loop {
        let page = page_at(cursor.as_deref())?;
        let rows = page["data"].as_array().ok_or_else(|| error("Claude 目录缺少模型列表。"))?;
        for row in rows {
            let id = row["id"].as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| error("目录含无效型号。"))?;
            if !seen.insert(id.to_owned()) { return Err(error("目录包含重复条目，请重新刷新。")); }
            if row["type"] != "model" && row["object"] != "model" {
                return Err(error("无法识别网关目录条目，已保留现有配置。"));
            }
            let tiers = ["sonnet", "opus", "haiku", "fable", "mythos"];
            let tier = row["anthropic_family_tier"].as_str().map(str::to_ascii_lowercase).filter(|t| tiers.contains(&t.as_str()));
            let route = id.to_ascii_lowercase();
            if model_relay::target_for_wire(id).is_some() { continue; }
            if !native_id(id) {
                let mut candidate = json!({"name":id,"_candidate":true});
                let effort = &row["capabilities"]["effort"];
                if effort["supported"] == false {
                    candidate["effortDisabled"] = json!(true);
                } else if let Some(cap) = row["max_effort_level"].as_str().filter(|s|
                    matches!(*s, "low"|"medium"|"high"|"xhigh"|"max")).or_else(||
                    ["max","xhigh","high","medium","low"].into_iter().find(|level| effort[*level]["supported"] == true)) {
                    candidate["maxEffort"] = json!(cap);
                }
                result.push(candidate);
                continue;
            }
            let mut entry = json!({"name":id});
            if let Some(label) = row["display_name"].as_str().filter(|s| !s.is_empty() && *s != id) {
                entry["labelOverride"] = json!(label);
            }
            if let Some(tier) = tier {
                entry["anthropicFamilyTier"] = json!(tier);
                if row["is_family_default"] == true { entry["isFamilyDefault"] = json!(true); }
            }
            // Desktop accepts the gateway spelling and normalizes paired [1m] rows itself.
            if route.ends_with("[1m]") || row["supports_1m"].as_bool().unwrap_or_else(|| row["max_input_tokens"].as_u64().is_some_and(|n| n >= 1_000_000)) {
                entry["supports1m"] = json!(true);
            }
            result.push(entry);
        }
        match page["has_more"].as_bool() {
            Some(false) => return Ok(result),
            Some(true) => {
                let last = page["last_id"].as_str().filter(|s| rows.last().and_then(|r| r["id"].as_str()) == Some(*s))
                    .ok_or_else(|| error("Claude 目录分页不完整。"))?;
                cursor = Some(last.to_owned());
            }
            None if page["object"] == "list" && rows.len() < 1000 && page.get("last_id").is_none()
                && page.get("has_more").is_none() => return Ok(result),
            None => return Err(error("无法确认 Claude 目录完整。")),
        }
    }
}

pub fn manage(operation: &str, model: Option<&str>, expected: Option<&str>, mut progress: impl FnMut(&'static str)) -> Result<Value, AppError> {
    use crate::app::{usb_guard, codex_entry_ipc};
    let (root, identity, key) = usb_guard::claude_account()?;
    if expected.is_some_and(|s| s != identity) { return Err(error("U 盘账号已切换，请重新打开模型页。")); }
    let local = usb_guard::local_data_paths()?.local_app_data;
    let base = local.join("CodexAppManager/claude-desktop");
    let lib = profile_library(&local);
    let profile_path = lib.join(format!("{PROFILE}.json"));
    let mut cache = DIRECTORY.lock().unwrap_or_else(|e| e.into_inner());
    let profile = read(&profile_path)?;
    let native_helper = base.join("Get-UsbClaudeCredential.exe");
    let version = fs::read_to_string(base.join("desktop-version")).unwrap_or_default();
    let picker = super::installed_picker(version.trim());
    let classic = picker == Some("raw-gemini")
        && profile["inferenceCredentialHelper"].as_str().is_some_and(|p| Path::new(p) == native_helper);
    let mixed = picker == Some("mixed");
    let supports_gemini = mixed || classic;
    if !mixed { check_desktop_model_action(operation, model, supports_gemini)?; }
    let binding = read(&base.join("connection.json"))?;
    let pipe = codex_entry_ipc::current_pipe_for(&root).map_err(AppError::Engine)?;
    let ready = binding["identity"] == identity.as_str() && binding["pipe"] == pipe.trim_start_matches(r"\\.\pipe\")
        && read(&lib.join("_meta.json"))?["appliedId"] == PROFILE
        && profile["inferenceProvider"] == "gateway" && profile["inferenceGatewayBaseUrl"].as_str()
            .is_some_and(model_relay::is_managed_gateway)
        && (classic || profile["inferenceCredentialHelper"].as_str().is_some_and(|p|
            Path::new(p) == base.join("Get-UsbClaudeCredential.ps1") ||
            profile["inferenceGatewayBaseUrl"].as_str().and_then(model_relay::port).is_some() && Path::new(p) == native_helper));
    if !ready { return Ok(json!({"ready":false,"binding":identity,"configured":[],"directory":[]})); }
    let mut current = profile;
    if operation == "refresh" {
        let rows = directory(&key, &current["inferenceGatewayAuthScheme"])?;
        let native = default_entries(&rows);
        let snapshot = read(&base.join("native-defaults.json"))?;
        let automatic = current["inferenceModels"].as_array().is_none_or(Vec::is_empty)
            && current["modelDiscoveryEnabled"] != false;
        let managed = snapshot["models"].as_array().is_some_and(|models|
            models.as_slice() == current["inferenceModels"].as_array().map(Vec::as_slice).unwrap_or_default())
            && current["modelDiscoveryEnabled"] == false;
        let needs_seed_refresh = automatic || managed && (snapshot["identity"] != identity.as_str()
            || native != snapshot["models"] || snapshot["offline"] == true);
        let legacy_seed = if !managed && current["inferenceModels"].as_array().is_some_and(|rows|
            rows.iter().filter_map(entry_id).any(|id| !native_id(id))) {
            let receipt = read(&base.join("shared/models.json"))?;
            let seed = if snapshot["identity"] == identity.as_str() { &snapshot["models"] } else { &Value::Null };
            inherited_candidates(&current, &receipt, seed)
        } else { false };
        // A user may switch back to exactly the old factory order.
        let explicit_first = needs_seed_refresh && managed && snapshot["identity"] == identity.as_str()
            && explicit_preference(&current, &read(&base.join("shared/models.json"))?);
        if (needs_seed_refresh && !explicit_first) || legacy_seed {
            super::worker_for("defaults", |_| {}, Some((&identity, native.to_string())))?;
            current = read(&profile_path)?;
        }
        *cache = Some((identity.clone(), rows));
    }
    let available = cache.as_ref().filter(|(owner, _)| owner == &identity).map(|(_, rows)| rows.as_slice()).unwrap_or(&[]);
    let candidate = model.is_some_and(|id| available.iter().any(|r| entry_id(r) == Some(id) && r["_candidate"] == true)
        || current["inferenceModels"].as_array().into_iter().flatten().filter_map(entry_id)
            .any(|wire| model_relay::target_for_wire(wire).as_deref() == Some(id) || wire == id && !native_id(id)));
    let mapped = model.and_then(|id| picker_route(id, mixed, candidate));
    let wire = mapped.as_deref().or(model);
    if operation == "test" {
        let id = model.ok_or_else(|| error("请选择模型。"))?;
        if expected != Some(identity.as_str()) || !available.iter().any(|row| entry_id(row) == Some(id)) {
            return Err(error("当前账号的模型目录已变化，请刷新后重试。"));
        }
        let result = messages_client().and_then(|client| check_messages(&client, &key, &current["inferenceGatewayAuthScheme"], id));
        return Ok(json!({"ready":true, "binding":identity, "probeError":result.err()}));
    }
    let mut effort_warning = None;
    if matches!(operation, "add" | "effort" | "default" | "reset") {
        if expected != Some(identity.as_str()) { return Err(error("请重新选择当前 U 盘的模型。")); }
        let configured = current["inferenceModels"].as_array();
        let mut request = json!({"operation":operation});
        if operation == "reset" {
            let mut rows = configured.into_iter().flatten().filter(|r| entry_id(r).is_some_and(native_id)).cloned().collect::<Vec<_>>();
            if let Value::Array(native) = default_entries(available) {
                for row in native {
                    if !rows.iter().any(|existing| entry_id(existing) == entry_id(&row)) { rows.push(row); }
                }
            }
            if rows.is_empty() { rows = ["claude-sonnet-5-5","claude-opus-5-5","claude-haiku-5-5"].map(|id| json!(id)).to_vec(); }
            prefer_sonnet(&mut rows);
            rows.truncate(200);
            request = json!({"operation":"nativeOnly","directory":rows});
        } else {
            let id = model.ok_or_else(|| error("请选择模型。"))?;
            let entry = available.iter().find(|row| entry_id(row) == Some(id));
            if candidate && !mixed && !(classic && id == "gemini-4-neon") {
                return Err(error("此桌面与 Code 配对尚未验证第三方模型菜单。"));
            }
            if mapped.is_some() && current["inferenceGatewayBaseUrl"] == model_relay::DIRECT
                && configured.into_iter().flatten().filter_map(entry_id).any(|n| model_relay::target_for_wire(n).is_some()) {
                return Err(error("当前配置已使用同名的自定义路由，无法追加模型。"));
            }
            if entry.is_none() && !configured.is_some_and(|rows| rows.iter().any(|r| entry_id(r).is_some_and(|n| saved_id(n, &current) == id))) {
                return Err(error("当前账号的 Claude 目录中未找到该模型。"));
            }
            let explicit = configured.is_some_and(|rows| rows.iter().any(|r| entry_id(r) == wire));
            let automatic = configured.is_none_or(|rows| rows.is_empty()) && current["modelDiscoveryEnabled"] != false;
            let auto_member = automatic && native_id(id) && entry.is_some();
            if operation == "add" && (explicit || auto_member) {
                return Ok(manager_view(&identity, &current, available, supports_gemini, mixed));
            }
            request["model"] = json!(wire);
            if let Some(alias) = &mapped {
                let label = model_relay::ROUTES.iter().find(|r| r.0 == id).map_or(id, |r| r.2);
                if operation == "default" && !explicit {return Err(error("请先添加该桌面模型。"));}
                request["entry"] = json!({"name":alias,"labelOverride":label});
                if configured.into_iter().flatten().any(|r| entry_id(r) == Some(id)) {
                    request["replaceLegacyId"] = json!(id);
                }
            } else if let Some(row) = entry {
                if row["_candidate"] == true {
                    request["entry"] = json!({"name":id});
                } else {
                    request["entry"] = row.clone();
                }
            }
            if configured.is_none_or(|rows| rows.is_empty()) {
                if available.is_empty() { return Err(error("请先刷新 Claude 原生目录。")); }
                request["directory"] = if automatic { default_entries(available) } else { json!([]) };
            }
            if matches!(operation, "add" | "effort") {
                if operation == "effort" && !(explicit && mapped.is_some()) {
                    return Err(error("请先添加该第三方模型。"));
                }
                progress("probing");
                let client = messages_client().map_err(|reason| error(&reason))?;
                let scheme = &current["inferenceGatewayAuthScheme"];
                if let Some(alias) = &mapped {
                    let (cap, warning) = probe_efforts(entry, |level|
                        probe_messages_at(&client, MESSAGES_URL, &key, scheme, id, Some(level)).map(|v| v.is_some()));
                    effort_warning = warning;
                    if operation == "effort" {
                        // An interrupted retest must not overwrite a previously working range.
                        if let Some(reason) = &effort_warning { return Err(error(reason)); }
                        request = json!({"operation":"pickerOptions","options":{(alias):cap.map(|level| picker_options(alias, level))}});
                    } else {
                        if let Some(level) = cap {
                            let fields = picker_options(alias, level);
                            request["entry"]["behavesAs"] = fields["behavesAs"].clone();
                            request["entry"]["maxEffort"] = fields["maxEffort"].clone();
                        } else {
                            // A completed effort probe already includes a normal text reply.
                            // Check plain chat only when no such reply was obtained.
                            check_messages(&client, &key, scheme, id).map_err(|reason| error(&reason))?;
                        }
                        let url = model_relay::endpoint(current["inferenceGatewayBaseUrl"].as_str().unwrap_or(""), &identity).map_err(AppError::Engine)?;
                        request["relayUrl"] = json!(url);
                    }
                } else if operation == "add" {
                    check_messages(&client, &key, scheme, id).map_err(|reason| error(&reason))?;
                }
            }
        }
        progress("saving");
        super::worker_for("models", |_| {}, Some((&identity, request.to_string())))?;
        current = read(&profile_path)?;
        if operation == "add" && !current["inferenceModels"].as_array()
            .is_some_and(|rows| rows.iter().any(|row| entry_id(row) == wire)) {
            return Err(error("保存后未在当前 Claude 配置中读到该模型，请刷新列表后重试。"));
        }
    } else if !matches!(operation, "state" | "refresh") { return Err(error("未知 Claude 模型操作。")); }
    let mut view = manager_view(&identity, &current, available, supports_gemini, mixed);
    if let Some(reason) = effort_warning { view["effortWarning"] = json!(reason); }
    view["directoryLoaded"] = json!(cache.as_ref().is_some_and(|(owner,_)| owner == &identity));
    Ok(view)
}

fn manager_view(identity: &str, current: &Value, available: &[Value], supports_gemini: bool, mixed: bool) -> Value {
    let mut view = view_for_picker(identity, current, available, supports_gemini);
    if mixed {
        view["desktopUnsupported"] = json!([]);
        if current["inferenceGatewayBaseUrl"].as_str().and_then(model_relay::port).is_some() {
            let caps: serde_json::Map<_,_> = current["inferenceModels"].as_array().into_iter().flatten().filter_map(|row|
                Some((model_relay::target_for_wire(entry_id(row)?)?, row["maxEffort"].clone()))).collect();
            view["effortCaps"] = Value::Object(caps);
        }
        let legacy: Vec<_> = current["inferenceModels"].as_array().into_iter().flatten().filter_map(entry_id)
            .filter(|id| model_relay::target_for_wire(id).is_none() && !native_id(id)).collect();
        if !legacy.is_empty() { view["needsPickerRepair"] = json!(legacy); }
    } else {
        let blocked: std::collections::BTreeSet<_> = available.iter().filter(|r| r["_candidate"] == true).filter_map(entry_id)
            .filter(|id| !(supports_gemini && *id == "gemini-4-neon"))
            .chain(view["desktopUnsupported"].as_array().into_iter().flatten().filter_map(Value::as_str)).collect();
        view["desktopUnsupported"] = json!(blocked);
    }
    view
}

// Desktop uses the first entry for new sessions. Do not reorder user-managed lists.
fn prefer_sonnet(rows: &mut [Value]) {
    if let Some(i) = rows.iter().position(|row| entry_id(row) == Some("claude-sonnet-5-5")) {
        rows[..=i].rotate_right(1);
    }
}

pub(super) fn default_entries(available: &[Value]) -> Value {
    let mut rows: Vec<_> = available.iter()
        .filter(|row| row["_candidate"] != true && entry_id(row).is_some_and(native_id))
        .cloned().collect();
    prefer_sonnet(&mut rows);
    rows.truncate(200);
    Value::Array(rows)
}

fn explicit_preference(profile: &Value, receipt: &Value) -> bool {
    receipt["pending"].is_null()
        && receipt["applied"]["inferenceModels"] == profile["inferenceModels"]
        && receipt["preferred"].as_str().is_some_and(|id| entry_id(&profile["inferenceModels"][0]) == Some(id))
}

fn inherited_candidates(profile: &Value, receipt: &Value, seed: &Value) -> bool {
    let original = &receipt["original"]["inferenceModels"];
    let original_is_seed = original.is_array() && original == seed;
    if receipt.is_null() || !receipt["pending"].is_null() || receipt["applied"]["inferenceModels"] != profile["inferenceModels"]
        || original.as_array().is_some_and(|rows| !rows.is_empty()) && !original_is_seed {
        return false;
    }
    let added = receipt["added"].as_array().map(Vec::as_slice).unwrap_or_default();
    profile["inferenceModels"].as_array().into_iter().flatten().enumerate().any(|(index,row)| entry_id(row).is_some_and(|id|
        (index != 0 || original_is_seed && entry_id(&original[0]) == Some(id)
            && receipt["preferred"].as_str() != Some(id))
            && !native_id(id) && !added.iter().any(|row| entry_id(row) == Some(id))))
}

#[cfg(test)]
fn view(identity: &str, current: &Value, available: &[Value]) -> Value {
    view_for_picker(identity, current, available, false)
}

fn view_for_picker(identity: &str, current: &Value, available: &[Value], classic: bool) -> Value {
    let configured: Vec<_> = current["inferenceModels"].as_array().into_iter().flatten().filter_map(entry_id)
        .map(|id| saved_id(id, current)).collect();
    let automatic = configured.is_empty() && current["modelDiscoveryEnabled"] != false;
    let defaults = if automatic { default_entries(available) } else { Value::Null };
    let native: Vec<_> = defaults.as_array().into_iter().flatten().filter_map(entry_id).collect();
    let directory: Vec<_> = available.iter().filter_map(entry_id).collect();
    let desktop_unsupported: std::collections::BTreeSet<_> = configured.iter().map(String::as_str).chain(directory.iter().copied())
        .filter(|id| unavailable_in_picker(id, classic)).collect();
    json!({"ready":true,"binding":identity,"configured":configured,"native":native,
        "directory":directory,"desktopUnsupported":desktop_unsupported})
}

#[cfg(test)]
mod tests {
    #[test]
    fn sonnet_first_only_for_native_seeds_or_explicit_reset() {
        let rows = vec![
            json!({"name":"claude-fable-5","isFamilyDefault":true}),
            json!({"name":"gemini-4-neon","_candidate":true}),
            json!("claude-opus-5-5"),
            json!({"name":"claude-sonnet-5-5","supports1m":true}),
        ];
        assert_eq!(default_entries(&rows), json!([rows[3], rows[0], rows[2]]));
        assert_eq!(default_entries(&rows[..3]), json!([rows[0], rows[2]]));
        assert_eq!(
            view("a", &json!({}), &rows)["native"][0],
            "claude-sonnet-5-5"
        );
        let custom = json!({"inferenceModels":[rows[0],rows[3]]});
        assert_eq!(view("a", &custom, &rows)["configured"][0], "claude-fable-5");
        assert!(explicit_preference(
            &custom,
            &json!({"applied":custom,"preferred":"claude-fable-5"})
        ));
        assert!(!explicit_preference(&custom, &Value::Null));
        let mut reset = vec![json!("claude-fable-5"), json!("claude-sonnet-5-5")];
        prefer_sonnet(&mut reset);
        assert_eq!(reset[0], "claude-sonnet-5-5");
    }

    use super::*;

    #[test]
    fn legacy_cleanup_requires_a_matching_receipt_and_preserves_chosen_models() {
        let profile = json!({"inferenceModels":["glm-preferred","claude-opus","gemini-4-neon","glm-manual"]});
        let mut receipt = json!({"applied":profile,"original":{},"added":[{"name":"glm-manual"}]});
        assert!(inherited_candidates(&profile, &receipt, &Value::Null));
        receipt["added"] = json!(["glm-manual","gemini-4-neon"]);
        assert!(!inherited_candidates(&profile, &receipt, &Value::Null));
        receipt["added"] = json!([]);
        receipt["original"] = profile.clone();
        assert!(!inherited_candidates(&profile, &receipt, &Value::Null));
        assert!(inherited_candidates(&profile, &receipt, &profile["inferenceModels"]));
        assert!(!inherited_candidates(&profile, &Value::Null, &Value::Null));
        assert!(!inherited_candidates(&json!({"inferenceModels":["local-change","other"]}), &receipt, &Value::Null));
    }

    #[test]
    fn picker_controls_belong_to_an_added_route_and_follow_declared_limits() {
        let id = "gemini-4-neon";
        let wire = model_relay::wire_for_target(id);
        assert_eq!(picker_options(&wire,"medium"),json!({"behavesAs":"claude-sonnet-5-5","maxEffort":"medium"}));
        assert_eq!(probe_efforts(Some(&json!({"effortDisabled":true})), |_| panic!("unexpected probe")), (None,None));
        let rows = read_directory(|_| Ok(json!({"has_more":false,"data":[
            {"type":"model","id":"other","capabilities":{"effort":{"supported":true,"medium":{"supported":true}}}},
            {"type":"model","id":"glm-5.3-flash","max_effort_level":"high"},
            {"type":"model","id":id,"is_family_default":true},{"type":"model","id":"claude-opus-5-5"}
        ]}))).unwrap();
        let mut calls = Vec::new();
        assert_eq!(probe_efforts(Some(&rows[0]), |level| {calls.push(level.to_owned()); Ok(true)}), (Some("medium"),None));
        assert_eq!(calls, ["low","medium"]);
        assert_eq!(probe_efforts(None, |level| Ok(level != "medium")), (Some("low"),None));
        assert_eq!(probe_efforts(None, |_| Ok(false)), (None,None));
        assert_eq!(probe_efforts(None, |level| if level == "medium" {Err("429".into())} else {Ok(true)}), (Some("low"),Some("429".into())));
        assert_eq!(default_entries(&rows),json!([{"name":"claude-opus-5-5"}]));
        assert_eq!(default_entries(&[json!({"name":wire}),json!({"name":"glm-5.3-flash"})]),json!([]));
    }

    #[test]
    fn mixed_picker_prefers_sonnet_and_can_append_arbitrary_messages_models() {
        let ids = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5",
            "gemini-4-neon", "glm-5.3-flash", "gpt-6.2-astra"];
        let directory = read_directory(|_| Ok(json!({"has_more":false,
            "data":ids.iter().map(|id|json!({"type":"model","id":id})).collect::<Vec<_>>()}))).unwrap();
        let mut entries = default_entries(&directory).as_array().unwrap().clone();
        let mut ids = ids;
        ids.swap(0, 1); // Fresh selection promotes Sonnet, preserving the rest of the directory.
        assert_eq!(entries.iter().filter_map(entry_id).collect::<Vec<_>>(), ids[..3]);
        for id in &ids[3..] {
            let wire = picker_route(id, true, true).unwrap();
            let label = id;
            entries.push(json!({"name":wire, "labelOverride":label}));
            assert!(picker_route(id, false, true).is_none());
        }
        let profile=json!({"inferenceModels":entries, "inferenceGatewayBaseUrl":"http://127.0.0.1:18443"});
        let view=manager_view("test",&profile,&directory,true,true);
        assert_eq!(view["configured"],json!(ids));
        assert_eq!(view["desktopUnsupported"],json!([]));
        assert!(view.get("needsPickerRepair").is_none());
        assert_eq!(manager_view("test",&json!({"inferenceModels":[ids[3]]}),&directory,true,true)["needsPickerRepair"],json!([ids[3]]));
        assert!(picker_route("gemini-unknown",true,true).is_some());
        for id in ["deepseek-v3.2","Moonshot/Kimi-K2.5","gemini-next","vendor/model:version"] {
            let row=json!({"name":id,"_candidate":true});
            let wire=picker_route(id,true,true).unwrap();
            let mut added=profile.clone();
            added["inferenceModels"].as_array_mut().unwrap().push(json!({"name":wire,"labelOverride":id}));
            let reopened=manager_view("test",&added,&[row],true,true);
            assert_eq!(reopened["desktopUnsupported"],json!([]));
            assert_eq!(reopened["configured"][0],ids[0]);
            assert_eq!(reopened["configured"][6],id);
        }
    }

    #[test]
    fn gemini_remains_probeable_but_cannot_be_added_or_set_as_desktop_default() {
        let gemini = "gemini-4-neon";
        let native = "claude-sonnet-5-5";
        for id in [gemini, "Gateway/GEMINI-4-NEON"] {
            for operation in ["add", "default"] {
                // Must fail before account lookup, a Messages call, or a profile write.
                let why = check_desktop_model_action(operation, Some(id), false).unwrap_err();
                assert!(why.to_string().contains("Claude Desktop 模型列表不支持"));
            }
            assert!(check_desktop_model_action("test", Some(id), false).is_ok());
        }
        assert!(check_desktop_model_action("add", Some(native), false).is_ok());
        let rows = read_directory(|_| Ok(json!({"has_more":false,"data":[
            {"type":"model","id":native,"anthropic_family_tier":"sonnet"},
            {"type":"model","id":gemini,"anthropic_family_tier":"sonnet","is_family_default":true}
        ]}))).unwrap();
        assert_eq!(default_entries(&rows), json!([{"name":native,"anthropicFamilyTier":"sonnet"}]));
        let legacy = json!({"inferenceModels":[gemini,native],"modelDiscoveryEnabled":false});
        let catalog = view("fixture",&legacy,&rows);
        assert_eq!(catalog["configured"], json!([gemini,native]));
        assert_eq!(catalog["directory"], json!([native,gemini]));
        assert_eq!(catalog["desktopUnsupported"], json!([gemini]));
        assert_eq!(view("fixture",&legacy,&[])["desktopUnsupported"], json!([gemini]));
        assert_eq!(view_for_picker("fixture",&legacy,&rows,true)["desktopUnsupported"], json!([]));
        for op in ["add","default","test"] {
            assert!(check_desktop_model_action(op, Some(gemini), true).is_ok());
        }
        assert!(check_desktop_model_action("add", Some("another-gemini"), true).is_err());
    }

    #[test]
    fn structured_alchemy_is_opt_in_even_if_the_gateway_marks_it_as_a_default() {
        let alias = "claude-sonnet-5-5-alchemy-structured";
        let rows = read_directory(|_| Ok(json!({"has_more":false,"data":[
            {"type":"model","id":alias,"anthropic_family_tier":"sonnet","is_family_default":true},
            {"type":"model","id":"claude-sonnet-5-5","anthropic_family_tier":"sonnet"},
            {"type":"model","id":"glm-5.3-flash"}]}))).unwrap();
        assert_eq!(default_entries(&rows), json!([{"name":"claude-sonnet-5-5","anthropicFamilyTier":"sonnet"}]));
        assert!(view("fixture",&json!({}),&rows)["directory"].as_array().unwrap().contains(&json!(alias)));
        assert_eq!(view("fixture",&json!({"inferenceModels":[alias]}),&rows)["configured"], json!([alias]));
    }

    #[test]
    #[ignore = "driven by tools/test-single-model-add.py using its loopback gateway"]
    fn single_target_claude_acceptance() {
        let root = std::path::PathBuf::from(std::env::var_os("USB_PAIR_TEST_ROOT").unwrap());
        assert!(root.join("disposable-test-root").is_file());
        let id = "glm-5.3-flash";
        let phase = std::env::var("USB_PAIR_TEST_PHASE").unwrap();
        if phase == "defaults" {
            let rows = read_directory(|_| Ok(json!({"has_more":false,"data":[
                {"id":"claude-sonnet-5-5-alchemy-structured","type":"model","anthropic_family_tier":"sonnet","is_family_default":true},
                {"id":"claude-sonnet-5-5","type":"model","anthropic_family_tier":"sonnet"},
                {"id":"claude-opus-5-5","type":"model","anthropic_family_tier":"opus"},
                {"id":id,"type":"model"}]}))).unwrap();
            fs::write(root.join("filtered-defaults.json"),default_entries(&rows).to_string()).unwrap();
        } else if phase == "probe" {
            let port: u16 = std::env::var("USB_PAIR_TEST_PORT").unwrap().parse().unwrap();
            let url = format!("http://127.0.0.1:{port}/v1/messages");
            let client = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap();
            assert_eq!(probe_messages(&client, &url, "fixture-only", &json!("bearer"), id), Ok(200));
        } else {
            let profile = read(&root.join("profile.json")).unwrap();
            let state = view("fixture",&profile,&[json!({"name": id,"_candidate":true})]);
            assert!(state["configured"].as_array().unwrap().contains(&json!(id)));
            fs::write(root.join("reopened-claude.json"), state.to_string()).unwrap();
        }
    }

    const STREAM_OK: &str = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"role\":\"assistant\"}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );

    #[test]
    fn messages_effort_range_uses_completed_text_and_stops_at_the_first_gap() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages",listener.local_addr().unwrap());
        let client = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(4)).build().unwrap();
        let server = std::thread::spawn(move || {
            for level in ["low","medium","high"] {
                let (mut conn,_) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut conn);
                let mut length = 0;
                for header in (&mut reader).lines() {
                    let header = header.unwrap().to_lowercase();
                    if header.is_empty() {break;}
                    if let Some(len) = header.strip_prefix("content-length:") {length = len.trim().parse().unwrap();}
                }
                let mut body = vec![0;length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["model"], "vendor/Reasoner");
                assert_eq!(request["output_config"]["effort"], level);
                let (status,mime,response) = if level == "high" {
                    (400,"application/json",r#"{"error":{"type":"invalid_request_error","message":"output_config.effort high is not supported"}}"#)
                } else {(200,"text/event-stream",STREAM_OK)};
                write!(conn,"HTTP/1.1 {status} QA\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
            }
        });
        let result = probe_efforts(None, |level| probe_messages_at(&client,&url,"fixture",&json!("bearer"),
            "vendor/Reasoner",Some(level)).map(|v| v.is_some()));
        server.join().unwrap();
        assert_eq!(result,(Some("medium"),None));
        let err = json!({"error":{"message":"effort is not supported"}});
        assert!(!rejected_effort(429,&err));
        assert!(!rejected_effort(400,&json!({"error":{"message":"invalid max_tokens"}})));
    }

    #[test]
    fn messages_stream_requires_visible_text_and_a_complete_reply() {
        assert!(check_messages_stream(STREAM_OK.replace('\n', "\r\n").as_bytes()).is_ok());
        for invalid in [STREAM_OK.replace("OK", "  "), STREAM_OK.replace("message_stop", "ping"),
                        STREAM_OK.replace("text_delta", "thinking_delta"),
                        STREAM_OK.replace("content_block_stop", "ping")] {
            assert!(check_messages_stream(invalid.as_bytes()).is_err());
        }
    }

    #[test]
    fn messages_probe_distinguishes_gateway_failures_without_exposing_the_body() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let client = reqwest::blocking::Client::builder().no_proxy()
            .timeout(Duration::from_secs(5)).build().unwrap();
        for (case, (status, body, expected)) in [
            (200, STREAM_OK, ""),
            (200, STREAM_OK, ""),
            (200, "data: {\"type\":\"error\"}\n\n", "流中返回错误"),
            (200, "data: {\"type\":\"message_stop\"}\n\n", "完整的文本回复"),
            (403, "private upstream error", "具体限制"),
            (403, r#"{"error":{"type":"permission_error","message":"This group does not allow /v1/messages dispatch"}}"#, "Messages 转发"),
            (403, r#"{"code":"INSUFFICIENT_BALANCE","message":"private upstream error"}"#, "余额"),
            (403, r#"{"error":{"type":"billing_error","message":"private upstream error"}}"#, "余额"),
            (403, r#"{"code":"API_KEY_EXPIRED"}"#, "凭据"),
            (401, "private upstream error", "凭据"),
            (429, "private upstream error", "限流"),
            (503, "private upstream error", "上游服务"),
            (400, "private upstream error", "未接受"),
            (200, "private upstream error", "未返回"),
            (200, r#"{"type":"message","role":"assistant","content":[]}"#, "未返回"),
        ].into_iter().enumerate() {
            let (scheme, auth) = if case == 1 { ("x-api-key", "x-api-key: fixture-key") }
                else { ("bearer", "Authorization: Bearer fixture-key") };
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("POST /v1/messages "));
                let mut length = 0;
                let mut authorized = false;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                    if line.trim_end().eq_ignore_ascii_case(auth) {
                        authorized = true;
                    }
                    if let Some(s) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = s.trim().parse().unwrap();
                    }
                }
                assert!(authorized, "probe must use the selected desktop authentication scheme");
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).unwrap();
                let payload = serde_json::from_slice::<Value>(&payload).unwrap();
                assert_eq!(payload["model"], "gemini-fixture");
                if case == 1 {assert_eq!(payload["output_config"],json!({"effort":"medium"}));}
                else {assert!(payload.get("output_config").is_none());}
                assert_eq!(payload["stream"], true);
                assert!(payload["max_tokens"].as_u64().unwrap() > 1);
                let mime = if body.starts_with("data:") { "text/event-stream; charset=utf-8" } else { "application/json" };
                write!(socket, "HTTP/1.1 {status} Fixture\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let result = if case == 1 {
                probe_messages_at(&client, &url, "fixture-key", &json!(scheme), "gemini-fixture", Some("medium")).map(Option::unwrap)
            } else {probe_messages(&client, &url, "fixture-key", &json!(scheme), "gemini-fixture")};
            server.join().unwrap();
            if expected.is_empty() {
                assert_eq!(result, Ok(200));
            } else {
                let message = result.unwrap_err();
                assert!(message.contains(expected) && message.contains(&format!("HTTP {status}")));
                assert!(!message.contains("private") && !message.contains("fixture-key"));
            }
        }
    }

    #[test]
    fn messages_probe_reports_timeout_separately_from_connection_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
        let client = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_millis(250)).build().unwrap();
        let probe = || probe_messages(&client, &url, "fixture-key", &json!("x-api-key"), "fixture");
        assert!(probe().unwrap_err().contains("超时"));
        drop(listener);
        // On Windows a refused TCP connection can take longer than the short timeout above.
        let client = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(10)).build().unwrap();
        assert!(probe_messages(&client, &url, "fixture-key", &json!("x-api-key"), "fixture").unwrap_err().contains("无法连接"));
    }

    #[test]
    fn complete_claude_directory_preserves_order_attributes_and_follows_cursor() {
        let mut calls = 0;
        let result = read_directory(|cursor| {
            calls += 1;
            Ok(match cursor {
                None => json!({"data":[{"type":"model","id":"gateway/claude-haiku-5","display_name":"First","supports_1m":true}],"has_more":true,"last_id":"gateway/claude-haiku-5"}),
                Some("gateway/claude-haiku-5") => json!({"data":[{"type":"model","id":"gpt-test"},{"type":"model","id":"b","anthropic_family_tier":"sonnet"}],"has_more":false}),
                _ => panic!("unexpected cursor")
            })
        }).unwrap();
        assert_eq!(calls,2);
        assert_eq!(result,vec![json!({"name":"gateway/claude-haiku-5","labelOverride":"First","supports1m":true}),json!({"name":"gpt-test","_candidate":true}),json!({"name":"b","_candidate":true})]);
    }

    #[test]
    fn openai_list_from_the_gateway_retains_routed_ids_and_native_attributes() {
        let rows = read_directory(|_| Ok(json!({"object":"list","data":[
            {"object":"model","id":"gpt-6.1-terra"},
            {"object":"model","id":"bedrock/us.anthropic.claude-opus-5","max_input_tokens":1000000,"supports_1m":false},
            {"object":"model","id":"team-route","anthropic_family_tier":"sonnet","is_family_default":true,"description":"A note"}
        ]}))).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], json!({"name":"gpt-6.1-terra","_candidate":true}));
        assert_eq!(rows[1], json!({"name":"bedrock/us.anthropic.claude-opus-5"}));
        assert_eq!(rows[2], json!({"name":"team-route","_candidate":true}));
    }

    #[test]
    fn context_variants_survive_conversion_to_a_managed_list() {
        let rows = read_directory(|_| Ok(json!({"object":"list","data":[
            {"object":"model","id":"claude-sonnet"},
            {"object":"model","id":"claude-sonnet[1m]","display_name":"Long context"},
            {"object":"model","id":"gpt-extra"}
        ]}))).unwrap();
        assert_eq!(rows[1], json!({"name":"claude-sonnet[1m]","labelOverride":"Long context","supports1m":true}));
        let automatic = view("account", &json!({}), &rows);
        assert_eq!(automatic["native"], json!(["claude-sonnet","claude-sonnet[1m]"]));
        assert_eq!(automatic["directory"][2], "gpt-extra");
    }

    #[test]
    fn partial_or_untyped_gateway_lists_cannot_replace_discovery() {
        for page in [json!({"data":[{"id":"a","type":"model"}]}),
                     json!({"data":[{"id":"a","type":"model"}],"has_more":true}),
                     json!({"data":[{"id":"a"}],"has_more":false})] {
            assert!(read_directory(|_| Ok(page.clone())).is_err());
        }
    }
}
