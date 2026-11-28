//! Loopback transport for additional entries in the official desktop picker.
//! Native model IDs pass through unchanged. The upstream credential stays in the manager.
use http_body_util::{BodyExt, Limited};
use hyper::{body::Incoming, header, Request, Response, StatusCode};
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    net::TcpListener,
    sync::{Arc, Mutex},
};

pub(super) const DIRECT: &str = "https://404token.xyz";
pub(super) const ROUTES: [(&str, &str, &str); 3] = [
    (
        "gemini-4-neon",
        "local-extra/claude-sonnet-5-5",
        "Gemini 4 Neon",
    ),
    (
        "glm-5.3-flash",
        "local-extra/claude-opus-5-5",
        "GLM 5.3 Flash",
    ),
    (
        "gpt-6.2-astra",
        "local-extra/claude-haiku-5-5",
        "GPT 6.2 Astra",
    ),
];

// Claude Desktop recognizes the family suffix. The namespace identifies the
// exact upstream ID, including case and vendor prefixes, across restarts.
pub(super) fn wire_for_target(id: &str) -> String {
    if let Some(route) = ROUTES.iter().find(|route| route.0 == id) {
        return route.1.to_owned();
    }
    let encoded: String = id.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("local-extra-{encoded}/claude-sonnet-5-5")
}

pub(super) fn target_for_wire(wire: &str) -> Option<String> {
    if let Some(route) = ROUTES.iter().find(|route| route.1 == wire) {
        return Some(route.0.to_owned());
    }
    let encoded = wire.strip_prefix("local-extra-")?.strip_suffix("/claude-sonnet-5-5")?;
    if encoded.is_empty() || encoded.len() % 2 != 0 || !encoded.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return None;
    }
    let bytes = (0..encoded.len()).step_by(2)
        .map(|i| u8::from_str_radix(&encoded[i..i+2], 16).ok()).collect::<Option<Vec<_>>>()?;
    String::from_utf8(bytes).ok()
}

pub(super) fn port(url: &str) -> Option<u16> {
    let suffix = url.strip_prefix("http://127.0.0.1:")?;
    let n: u16 = suffix.parse().ok()?;
    (n >= 1024 && n.to_string() == suffix).then_some(n)
}

pub(in crate::app) fn is_managed_gateway(url: &str) -> bool {
    url == DIRECT || port(url).is_some()
}

struct Lease {
    identity: String,
    token: String,
}
type Account = fn() -> Option<(String, String)>;
struct Gateway {
    client: reqwest::Client,
    upstream: String,
    lease: Arc<Mutex<Option<Lease>>>,
    account: Account,
}
struct Listener {
    port: u16,
    lease: Arc<Mutex<Option<Lease>>>,
    _stop: tokio::sync::oneshot::Sender<()>,
}
static LISTENER: Mutex<Option<Listener>> = Mutex::new(None);

fn account() -> Option<(String, String)> {
    crate::app::usb_guard::claude_account()
        .ok()
        .map(|(_, owner, key)| (owner, key))
}

// A saved profile can reopen on its original port. A busy port is never trusted.
fn start(requested: u16, upstream: &str, account: Account) -> Result<Listener, String> {
    let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, requested))
        .map_err(|_| "Claude 本地模型端口被占用。")?;
    let port = socket
        .local_addr()
        .map_err(|_| "无法读取 Claude 本地端口。")?
        .port();
    socket
        .set_nonblocking(true)
        .map_err(|_| "无法启动 Claude 本地模型连接。")?;
    let lease = Arc::new(Mutex::new(None));
    let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    #[cfg(test)]
    let builder = if upstream.starts_with("http://127.0.0.1:") {
        builder.no_proxy()
    } else {
        builder
    };
    let client = builder.build().map_err(|_| "无法创建 Claude 网关连接。")?;
    let gateway = Arc::new(Gateway {
        client,
        upstream: upstream.into(),
        lease: lease.clone(),
        account,
    });
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    tauri::async_runtime::spawn(async move {
        let Ok(socket) = tokio::net::TcpListener::from_std(socket) else {
            return;
        };
        loop {
            let accepted =
                tokio::select! { _ = &mut stopped => break, next = socket.accept() => next };
            let Ok((stream, _)) = accepted else { break };
            let gateway = gateway.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let gw = gateway.clone();
                    async move { Ok::<_, Infallible>(forward(&gw, req).await.unwrap_or_else(rejected)) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(Listener {
        port,
        lease,
        _stop: stop,
    })
}

fn ensure(requested: Option<u16>, identity: &str) -> Result<(String, String), String> {
    let mut slot = LISTENER.lock().map_err(|_| "Claude 本地模型连接不可用。")?;
    if !slot
        .as_ref()
        .is_some_and(|v| requested.is_none_or(|p| v.port == p))
    {
        let new = start(requested.unwrap_or(0), DIRECT, account)?;
        if let Some(old) = slot.as_ref() {
            *old.lease.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        *slot = Some(new);
    }
    let listener = slot.as_ref().unwrap();
    let mut lease = listener.lease.lock().unwrap_or_else(|e| e.into_inner());
    if !lease.as_ref().is_some_and(|l| l.identity == identity) {
        *lease = Some(Lease {
            identity: identity.into(),
            token: uuid::Uuid::new_v4().simple().to_string(),
        });
    }
    Ok((
        format!("http://127.0.0.1:{}", listener.port),
        lease.as_ref().unwrap().token.clone(),
    ))
}

pub(super) fn endpoint(current: &str, identity: &str) -> Result<String, String> {
    let requested = if current == DIRECT {
        None
    } else {
        Some(port(current).ok_or("未知的 Claude 网关。")?)
    };
    ensure(requested, identity).map(|v| v.0)
}

pub(crate) fn helper_token(url: &str, identity: &str) -> Result<String, String> {
    ensure(Some(port(url).ok_or("无效的 Claude 本地端口。")?), identity).map(|v| v.1)
}

fn rejected(status: StatusCode) -> Response<reqwest::Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(reqwest::Body::from(
            json!({"type":"error","error":{"type":"api_error","message":
            status.canonical_reason().unwrap_or("Gateway error")}})
            .to_string(),
        ))
        .unwrap()
}

async fn forward(
    gw: &Gateway,
    req: Request<Incoming>,
) -> Result<Response<reqwest::Body>, StatusCode> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    let messages = parts.method == hyper::Method::POST
        && matches!(path, "/v1/messages" | "/v1/messages/count_tokens");
    let catalog = parts.method == hyper::Method::GET && path == "/v1/models";
    if !messages && !catalog {
        return Err(StatusCode::NOT_FOUND);
    }
    let bearer = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let api_header = parts.headers.get("x-api-key").and_then(|v| v.to_str().ok());
    let owner = gw
        .lease
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .as_ref()
        .filter(|l| bearer.or(api_header) == Some(l.token.as_str()))
        .map(|l| l.identity.clone())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let account = gw.account;
    let (identity, key) = tokio::task::spawn_blocking(account)
        .await
        .ok()
        .flatten()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if identity != owner {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if catalog {
        let query = parts.uri.query().map(str::to_owned);
        let rows =
            tokio::task::spawn_blocking(move || super::models::local_catalog(query.as_deref()))
                .await
                .ok()
                .flatten()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        return Ok(Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(reqwest::Body::from(rows.to_string()))
            .unwrap());
    }
    let dest = format!(
        "{}{}",
        gw.upstream,
        parts
            .uri
            .path_and_query()
            .ok_or(StatusCode::BAD_REQUEST)?
            .as_str()
    );
    let mut outgoing = gw.client.request(parts.method, dest);
    for (name, val) in &parts.headers {
        if matches!(
            name.as_str(),
            "accept" | "content-type" | "user-agent" | "x-request-id" | "request-id"
        ) || name.as_str().starts_with("anthropic-")
            || name.as_str().starts_with("x-stainless-")
        {
            outgoing = outgoing.header(name, val);
        }
    }
    outgoing = if bearer.is_some() {
        outgoing.bearer_auth(key)
    } else {
        outgoing.header("x-api-key", key)
    };
    let target_model;
    {
        let raw = Limited::new(body, 32 * 1024 * 1024)
            .collect()
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?
            .to_bytes();
        let mut payload: Value =
            serde_json::from_slice(&raw).map_err(|_| StatusCode::BAD_REQUEST)?;
        let id = payload["model"].as_str().ok_or(StatusCode::BAD_REQUEST)?;
        target_model = target_for_wire(id).unwrap_or_else(|| id.to_owned());
        outgoing = if target_model != id {
            payload["model"] = json!(target_model);
            outgoing.body(serde_json::to_vec(&payload).map_err(|_| StatusCode::BAD_REQUEST)?)
        } else {
            outgoing.body(raw)
        };
    }
    let reply = outgoing.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !reply.status().is_success() {
        use crate::app::model_diagnostics::safe_identifier;
        let request = ["x-request-id", "request-id"].iter().find_map(|name|
            reply.headers().get(*name)?.to_str().ok().filter(|id| safe_identifier(id)));
        log::warn!("Claude desktop gateway path={} model={} http={} request_id={}",
            path, if safe_identifier(&target_model) { &target_model } else { "<redacted>" },
            reply.status().as_u16(), request.unwrap_or("<unavailable>"));
    }
    let mut response: Response<reqwest::Body> = reply.into();
    for header in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "transfer-encoding",
        "upgrade",
        "trailer",
        "te",
        "set-cookie",
    ] {
        response.headers_mut().remove(header);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::time::Duration;

    #[test]
    fn authenticated_messages_route_by_exact_wire_id_and_preserve_upstream_reply() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", upstream.local_addr().unwrap());
        let relay = start(0, &url, || Some(("fixture".into(), "upstream-key".into()))).unwrap();
        *relay.lease.lock().unwrap() = Some(Lease {
            identity: "fixture".into(),
            token: "local-token".into(),
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        let route = format!("http://127.0.0.1:{}/v1/messages", relay.port);
        assert_eq!(
            client
                .post(&route)
                .bearer_auth("wrong")
                .send()
                .unwrap()
                .status(),
            401
        );
        let deepseek = wire_for_target("deepseek-v3.2");
        let kimi = wire_for_target("Moonshot/Kimi-K2.5");
        let cases = [
            ("claude-sonnet-5-5", "claude-sonnet-5-5"),
            (ROUTES[0].1, ROUTES[0].0),
            (ROUTES[1].1, ROUTES[1].0),
            (ROUTES[2].1, ROUTES[2].0),
            (&deepseek, "deepseek-v3.2"),
            (&kimi, "Moonshot/Kimi-K2.5"),
        ];
        let expected_targets = cases.map(|(_, target)| target);
        let server = std::thread::spawn(move || {
            for target in expected_targets {
                let (mut socket, _) = upstream.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(8)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                let lower = headers.to_ascii_lowercase();
                assert!(lower.contains("authorization: bearer upstream-key"));
                assert!(!lower.contains("local-token"));
                let n: usize = lower
                    .lines()
                    .find_map(|s| s.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; n];
                reader.read_exact(&mut body).unwrap();
                let doc: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(doc["model"], target);
                assert_eq!(doc["messages"][0]["content"], "constant prompt");
                assert_eq!(doc["stream"], true);
                let message = format!("data: {target}\n\n");
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nRequest-Id: test-{target}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}", message.len()).unwrap();
            }
        });
        for (wire, target) in cases {
            let reply = client.post(&route).bearer_auth("local-token").header("content-type","application/json")
                .body(json!({"model":wire,"stream":true,"messages":[{"role":"user","content":"constant prompt"}]}).to_string()).send().unwrap();
            assert_eq!(reply.status(), 200);
            assert_eq!(
                reply.headers()["request-id"].to_str().unwrap(),
                format!("test-{target}")
            );
            assert_eq!(reply.text().unwrap(), format!("data: {target}\n\n"));
        }
        server.join().unwrap();
        let failed_upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let failed_url = format!("http://{}", failed_upstream.local_addr().unwrap());
        let failed_relay = start(0, &failed_url, || Some(("fixture".into(), "upstream-key".into()))).unwrap();
        *failed_relay.lease.lock().unwrap() = Some(Lease {identity:"fixture".into(),token:"local-token".into()});
        let error_body = r#"{"error":{"message":"HTTP 429 RESOURCE_EXHAUSTED","type":"invalid_request_error"}}"#;
        let sample = json!({"model":ROUTES[0].1,"stream":true,"messages":[{"role":"user","content":"hello"}],
            "output_config":{"effort":"high"},"system":[{"type":"text","text":"local fixture"}],
            "tools":[{"name":"read","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}]});
        let mut expected = sample.clone();
        expected["model"] = json!("gemini-4-neon");
        let rejected = std::thread::spawn(move || {
            let (mut socket, _) = failed_upstream.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
            }
            let size = headers.to_ascii_lowercase().lines()
                .find_map(|line| line.strip_prefix("content-length: ").and_then(|s| s.parse::<usize>().ok())).unwrap();
            let mut body = vec![0; size];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
            write!(socket,"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nX-Request-Id: qa-neon-rejected\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error_body}",error_body.len()).unwrap();
        });
        let reply = client.post(format!("http://127.0.0.1:{}/v1/messages", failed_relay.port))
            .bearer_auth("local-token").json(&sample).send().unwrap();
        assert_eq!(reply.status(), 400);
        assert_eq!(reply.headers()["x-request-id"], "qa-neon-rejected");
        assert_eq!(reply.text().unwrap(), error_body);
        rejected.join().unwrap();
        relay.lease.lock().unwrap().as_mut().unwrap().identity = "different-usb".into();
        assert_eq!(
            client
                .post(route)
                .bearer_auth("local-token")
                .send()
                .unwrap()
                .status(),
            401
        );
    }
}
