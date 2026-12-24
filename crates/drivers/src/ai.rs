//! OpenAI 兼容的 chat/completions 客户端（也适用于 Ollama、各类兼容网关）。同步调用，需在后台线程使用。

use std::time::Duration;

pub fn chat(endpoint: &str, api_key: &str, body: &serde_json::Value) -> Result<String, String> {
    let url = format!("{}/chat/completions", endpoint.trim_end_matches('/'));
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(120))).http_status_as_error(false).build().into();
    let mut req = agent.post(&url).header("Content-Type", "application/json");
    if !api_key.is_empty() {
        req = req.header("Authorization", &format!("Bearer {api_key}"));
    }
    let mut resp = req.send(body.to_string()).map_err(|e| sqlkit::errcode::coded(format!("请求失败：{e}"), "err.request_failed", &[&e.to_string()]))?;
    let status = resp.status();
    let text = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    // 非 2xx 也把响应体交给上层解析（里面通常有 error.message）；解析不了再报状态码
    if !status.is_success() && !text.contains("\"error\"") {
        return Err(format!("HTTP {}: {}", status.as_u16(), text.chars().take(200).collect::<String>()));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn serve_once(status: &str, body: &str) -> (u16, std::thread::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let resp = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let (mut buf, mut got) = (vec![0u8; 8192], String::new());
            loop {
                let n = s.read(&mut buf).unwrap();
                got.push_str(&String::from_utf8_lossy(&buf[..n]));
                if let Some(p) = got.find("\r\n\r\n") {
                    let len: usize = got[..p].lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                    if got.len() >= p + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            s.write_all(resp.as_bytes()).unwrap();
            got
        });
        (port, h)
    }

    /// 为什么测：密钥放错头（或发给了错误路径）会表现为一直 401；密钥不能出现在请求体里。
    #[test]
    fn posts_json_to_chat_completions_with_bearer_token() {
        let (port, srv) = serve_once("200 OK", r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        let out = chat(&format!("http://127.0.0.1:{port}/v1/"), "sk-test", &serde_json::json!({"model": "m"})).unwrap();
        assert!(out.contains("\"ok\""));
        let req = srv.join().unwrap();
        assert!(req.starts_with("POST /v1/chat/completions "), "{req}");
        let lower = req.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer sk-test") && lower.contains("content-type: application/json"), "{req}");
        assert!(req.ends_with("{\"model\":\"m\"}"));
        assert_eq!(req.matches("sk-test").count(), 1, "密钥只能出现在 Authorization 头里");
    }

    #[test]
    fn no_key_means_no_authorization_header() {
        let (port, srv) = serve_once("200 OK", "{}");
        chat(&format!("http://127.0.0.1:{port}/v1"), "", &serde_json::json!({})).unwrap();
        assert!(!srv.join().unwrap().to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn auth_errors_surface_the_servers_message_via_the_body() {
        let (port, _srv) = serve_once("401 Unauthorized", r#"{"error":{"message":"Invalid API key"}}"#);
        let body = chat(&format!("http://127.0.0.1:{port}/v1"), "bad", &serde_json::json!({})).unwrap();
        assert_eq!(sqlkit::ai::parse_response(&body).unwrap_err(), "Invalid API key");
    }

    #[test]
    fn non_json_error_pages_become_http_errors() {
        let (port, _srv) = serve_once("502 Bad Gateway", "<html>bad gateway</html>");
        let e = chat(&format!("http://127.0.0.1:{port}/v1"), "", &serde_json::json!({})).unwrap_err();
        assert!(e.contains("502"), "{e}");
    }
}
