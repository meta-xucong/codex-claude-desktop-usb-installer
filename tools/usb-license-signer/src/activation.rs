//! Public signed-proof registration with the USB license service.
//!
//! The server accepts only the Ed25519-signed registration envelope already
//! verified locally by the signer. No Sub2API/admin credential is sent here.

use std::error::Error as StdError;
use std::io::{self, Read};
use std::time::{Duration, Instant};

use codex_usb_license::RevocationRegistrationEnvelope;
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const REGISTRATION_ENDPOINT: &str = "https://license.404token.xyz/v1/licenses/register";
const USER_AGENT: &str = "codex-usb-license-signer/1";
const MAX_RESPONSE_BYTES: u64 = 4096;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ActivationError {
    #[error("{stage}失败（{reason}，第 {attempt} 次，累计 {elapsed_ms} 毫秒）")]
    Network {
        stage: &'static str,
        reason: &'static str,
        attempt: u8,
        elapsed_ms: u128,
    },
    #[error("VPS 已明确返回此 U 盘授权已作废；没有重新激活")]
    Revoked,
    #[error("安装编号与 VPS 中已有授权记录冲突；没有覆盖现有记录")]
    Conflict,
    #[error("VPS 响应无效；没有确认授权已激活")]
    InvalidResponse,
    #[error("VPS rejected registration (HTTP {status})")]
    Rejected { status: u16 },
}

#[derive(Serialize)]
struct RegistrationUpload<'a> {
    registration: &'a RevocationRegistrationEnvelope,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivationResponse {
    status: String,
    installation_id: String,
    state_version: i64,
}

#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: String,
}

pub fn activate_registration(
    registration: &RevocationRegistrationEnvelope,
    expected_installation_id: &str,
) -> Result<i64, ActivationError> {
    activate_registration_at(
        REGISTRATION_ENDPOINT,
        registration,
        expected_installation_id,
    )
}

fn activate_registration_at(
    endpoint: &str,
    registration: &RevocationRegistrationEnvelope,
    expected_installation_id: &str,
) -> Result<i64, ActivationError> {
    let started = Instant::now();
    let setup_error = |reason| ActivationError::Network {
        stage: "初始化 HTTPS 客户端",
        reason,
        attempt: 1,
        elapsed_ms: started.elapsed().as_millis(),
    };
    let _ = rustls::crypto::ring::default_provider().install_default();
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        return Err(setup_error("TLS 初始化失败"));
    }
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| setup_error("无法创建客户端"))?;
    send_registration(
        &client,
        endpoint,
        registration,
        expected_installation_id,
        started,
    )
}

fn send_registration(
    client: &Client,
    endpoint: &str,
    registration: &RevocationRegistrationEnvelope,
    expected_installation_id: &str,
    started: Instant,
) -> Result<i64, ActivationError> {
    let upload = RegistrationUpload { registration };
    let mut attempt = 1;
    loop {
        let (stage, error, can_resend): (&str, Box<dyn StdError>, bool) =
            match client.post(endpoint).json(&upload).send() {
                Err(error) => {
                    let stage = if error.is_connect() {
                        "建立 HTTPS 连接"
                    } else {
                        "发送登记或等待响应头"
                    };
                    (stage, Box::new(error), true)
                }
                Ok(response) => {
                    let status = response.status();
                    if !matches!(
                        status,
                        StatusCode::OK | StatusCode::CREATED | StatusCode::CONFLICT
                    ) {
                        return Err(ActivationError::Rejected {
                            status: status.as_u16(),
                        });
                    }
                    let mut body = Vec::new();
                    match response.take(MAX_RESPONSE_BYTES).read_to_end(&mut body) {
                        Ok(_) => return validate_response(status, &body, expected_installation_id),
                        Err(error) => (
                            "读取登记回执",
                            Box::new(error),
                            status != StatusCode::CONFLICT,
                        ),
                    }
                }
            };
        let (reason, transient) = transport_reason(error.as_ref());
        if attempt == 2 || !can_resend || !transient {
            return Err(ActivationError::Network {
                stage,
                reason,
                attempt,
                elapsed_ms: started.elapsed().as_millis(),
            });
        }
        // Only resend the original signed proof. Account creation, local signing,
        // and precharge are outside this function.
        attempt = 2;
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn transport_reason(mut cause: &(dyn StdError + 'static)) -> (&'static str, bool) {
    loop {
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            match io.kind() {
                io::ErrorKind::TimedOut => return ("超时", true),
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof => return ("连接中断", true),
                io::ErrorKind::ConnectionRefused => return ("连接被拒绝", false),
                _ => {}
            }
            if let Some(inner) = io.get_ref() {
                cause = inner;
                continue;
            }
        }
        if let Some(http) = cause.downcast_ref::<reqwest::Error>() {
            if http.is_timeout() {
                return ("超时", true);
            }
        }
        if let Some(http) = cause.downcast_ref::<hyper::Error>() {
            if http.is_incomplete_message() || http.is_closed() {
                return ("连接中断", true);
            }
            if http.is_timeout() {
                return ("超时", true);
            }
        }
        if cause.is::<rustls::Error>() {
            return ("TLS 错误", false);
        }
        match cause.source() {
            Some(inner) => cause = inner,
            None => return ("传输错误", false),
        }
    }
}

fn validate_response(
    status: StatusCode,
    body: &[u8],
    expected_installation_id: &str,
) -> Result<i64, ActivationError> {
    if status == StatusCode::CONFLICT {
        let error: ErrorResponse =
            serde_json::from_slice(body).map_err(|_| ActivationError::InvalidResponse)?;
        return match error.error.as_str() {
            "license_revoked" => Err(ActivationError::Revoked),
            "registration_conflict" => Err(ActivationError::Conflict),
            _ => Err(ActivationError::Rejected {
                status: status.as_u16(),
            }),
        };
    }
    if status != StatusCode::OK && status != StatusCode::CREATED {
        return Err(ActivationError::Rejected {
            status: status.as_u16(),
        });
    }
    let response: ActivationResponse =
        serde_json::from_slice(body).map_err(|_| ActivationError::InvalidResponse)?;
    if response.status != "active"
        || response.installation_id != expected_installation_id
        || response.state_version < 1
    {
        return Err(ActivationError::InvalidResponse);
    }
    Ok(response.state_version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    // Drop replies (including after a request was accepted) without changing
    // the proof or making network calls outside loopback.
    fn exercise_registration(
        replies: &[(&'static [u8], Duration)],
        timeout: Duration,
    ) -> (Result<i64, ActivationError>, Vec<Vec<u8>>) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .timeout(timeout)
            .build()
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/licenses/register",
            listener.local_addr().unwrap()
        );
        listener.set_nonblocking(true).unwrap();
        thread::scope(|s| {
            let (done, finished) = std::sync::mpsc::channel();
            let server = s.spawn(move || {
                let mut requests = Vec::new();
                loop {
                    let mut stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if !matches!(
                                finished.recv_timeout(Duration::from_millis(5)),
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                            ) {
                                break;
                            }
                            continue;
                        }
                        Err(e) => panic!("accept: {e}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = io::BufReader::new(&mut stream);
                    use std::io::BufRead;
                    let mut headers = String::new();
                    while !headers.ends_with("\r\n\r\n") {
                        assert!(reader.read_line(&mut headers).unwrap() > 0);
                    }
                    assert!(headers.starts_with("POST /v1/licenses/register "));
                    let len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).unwrap();
                    requests.push(body);
                    if let Some((bytes, delay)) = replies.get(requests.len() - 1) {
                        thread::sleep(*delay);
                        if !bytes.is_empty() {
                            stream.write_all(bytes).unwrap();
                        }
                    }
                }
                requests
            });
            let proof = RevocationRegistrationEnvelope {
                payload_b64: "same-payload".into(),
                signature_b64: "same-signature".into(),
            };
            let result = send_registration(&client, &endpoint, &proof, "test", Instant::now());
            done.send(()).unwrap();
            (result, server.join().unwrap())
        })
    }

    const ACTIVE: &[u8] = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"status\":\"active\",\"installationId\":\"test\",\"stateVersion\":3}";
    const PARTIAL: &[u8] =
        b"HTTP/1.1 201 Created\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{";

    #[test]
    fn dropped_headers_partial_receipt_and_timeout_each_retry_the_same_proof_once() {
        let immediate = Duration::ZERO;
        for first in [
            (&b""[..], immediate),
            (PARTIAL, immediate),
            (&b""[..], Duration::from_millis(400)),
        ] {
            let (result, bodies) =
                exercise_registration(&[first, (ACTIVE, immediate)], Duration::from_millis(300));
            assert_eq!(result, Ok(3));
            assert_eq!(bodies.len(), 2);
            assert_eq!(bodies[0], bodies[1]);
        }
    }

    #[test]
    fn two_incomplete_receipts_stop_with_safe_stage_attempt_and_elapsed() {
        let (result, bodies) =
            exercise_registration(&[(PARTIAL, Duration::ZERO); 2], Duration::from_secs(2));
        assert_eq!(bodies.len(), 2);
        assert!(matches!(
            result,
            Err(ActivationError::Network {
                stage: "读取登记回执",
                reason: "连接中断",
                attempt: 2,
                elapsed_ms: 1..,
            })
        ));
    }

    #[test]
    fn completed_or_definitively_rejected_requests_are_not_replayed() {
        for (response, expected) in [
            (ACTIVE, Ok(3)),
            (&b"HTTP/1.1 503 Unavailable\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"[..], Err(ActivationError::Rejected { status: 503 })),
            (&b"HTTP/1.1 409 Conflict\r\nConnection: close\r\n\r\n{\"error\":\"license_revoked\"}"[..], Err(ActivationError::Revoked)),
            (&b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}"[..], Err(ActivationError::InvalidResponse)),
        ] {
            let (result, bodies) = exercise_registration(&[(response,Duration::ZERO)], Duration::from_secs(2));
            assert_eq!(result, expected);
            assert_eq!(bodies.len(), 1);
        }
    }

    #[test]
    fn rejected_http_status_is_preserved_without_recording_response_body() {
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::PAYLOAD_TOO_LARGE,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(
                validate_response(status, b"opaque response body", "expected-installation"),
                Err(ActivationError::Rejected {
                    status: status.as_u16(),
                })
            );
        }
    }

    #[test]
    fn accepts_only_matching_active_registration_responses() {
        let body = br#"{"status":"active","installationId":"usb-install-001","stateVersion":1,"created":true}"#;
        assert_eq!(
            validate_response(StatusCode::CREATED, body, "usb-install-001"),
            Ok(1)
        );
        assert_eq!(
            validate_response(StatusCode::OK, body, "usb-install-001"),
            Ok(1)
        );
        assert_eq!(
            validate_response(StatusCode::OK, body, "usb-install-other"),
            Err(ActivationError::InvalidResponse)
        );
        let revoked = br#"{"error":"license_revoked"}"#;
        assert_eq!(
            validate_response(StatusCode::CONFLICT, revoked, "usb-install-001"),
            Err(ActivationError::Revoked)
        );
        let conflict = br#"{"error":"registration_conflict"}"#;
        assert_eq!(
            validate_response(StatusCode::CONFLICT, conflict, "usb-install-001"),
            Err(ActivationError::Conflict)
        );
    }

    #[test]
    fn posts_only_registration_proof_to_loopback_test_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let endpoint = format!(
            "http://{}/v1/licenses/register",
            listener.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept signer request");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut request = Vec::new();
            let mut chunk = [0_u8; 2048];
            let header_end;
            loop {
                let read = stream.read(&mut chunk).expect("read request headers");
                request.extend_from_slice(&chunk[..read]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    header_end = index + 4;
                    break;
                }
            }
            let headers = String::from_utf8_lossy(&request[..header_end]);
            assert!(headers.starts_with("POST /v1/licenses/register HTTP/1.1"));
            assert!(headers
                .to_ascii_lowercase()
                .contains("content-type: application/json"));
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .expect("content length");
            while request.len() < header_end + content_length {
                let read = stream.read(&mut chunk).expect("read request body");
                request.extend_from_slice(&chunk[..read]);
            }
            let body = &request[header_end..header_end + content_length];
            let body_text = String::from_utf8_lossy(body);
            assert!(body_text.contains("payloadB64"));
            assert!(body_text.contains("signatureB64"));
            assert!(!body_text.contains("accountBinding"));
            assert!(!body_text.contains("apiKey"));
            let response_body = br#"{"status":"active","installationId":"usb-install-001","stateVersion":1,"created":true}"#;
            let response_headers = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            );
            stream
                .write_all(response_headers.as_bytes())
                .and_then(|_| stream.write_all(response_body))
                .expect("write activation response");
        });

        let proof = RevocationRegistrationEnvelope {
            payload_b64: "signed-payload".to_string(),
            signature_b64: "signed-proof".to_string(),
        };
        assert_eq!(
            activate_registration_at(&endpoint, &proof, "usb-install-001"),
            Ok(1)
        );
        server.join().expect("local test server completed");
    }
}
