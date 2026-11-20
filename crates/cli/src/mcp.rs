//! MCP（Model Context Protocol）服务端的协议层：JSON-RPC 2.0 over stdio，协议版本 2024-11-05。
//! 后端抽成 trait，协议逻辑用假后端就能测。
//!
//! 为什么单独测：AI 客户端靠 tools/list 的 schema 决定怎么调用；返回格式错一个字段客户端就会静默忽略工具。
//! 权限失败必须以 isError 的工具结果返回（让模型看见原因），而不是 JSON-RPC 协议错误。

use serde_json::{Value as J, json};

pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub struct ConnInfo {
    pub name: String,
    pub engine: String,
    pub access: String,
}

pub trait Backend {
    fn connections(&self) -> Vec<ConnInfo>;
    /// 返回 JSON 结果或错误文本
    fn query(&mut self, connection: &str, sql: &str, limit: usize) -> Result<J, String>;
    fn schema(&mut self, connection: &str, path: Vec<String>) -> Result<J, String>;
}

fn tool_list() -> J {
    json!({"tools": [
        {
            "name": "list_connections",
            "description": "列出可用的数据库连接（名称、类型、访问模式）。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        },
        {
            "name": "describe_schema",
            "description": "浏览结构。path 为空时列出顶层（库/schema），逐级加路径展开：[库] → 表，[库, 表] → 列与索引。",
            "inputSchema": {"type": "object", "properties": {
                "connection": {"type": "string", "description": "连接名称"},
                "path": {"type": "array", "items": {"type": "string"}, "description": "从顶层开始的名字路径"}
            }, "required": ["connection"], "additionalProperties": false}
        },
        {
            "name": "run_query",
            "description": "执行 SQL（Redis 为命令，每行一条）。权限取服务器模式与连接自身访问模式中更严的那个。",
            "inputSchema": {"type": "object", "properties": {
                "connection": {"type": "string", "description": "连接名称"},
                "sql": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 10000, "description": "最多返回的行数，默认 200"}
            }, "required": ["connection", "sql"], "additionalProperties": false}
        }
    ]})
}

fn text_result(value: &J, is_error: bool) -> J {
    json!({"content": [{"type": "text", "text": if is_error { value.as_str().unwrap_or("").to_string() } else { serde_json::to_string_pretty(value).unwrap_or_default() }}], "isError": is_error})
}

fn rpc_error(id: &J, code: i64, msg: &str) -> J {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

/// 处理一条请求；通知（没有 id）返回 None。
pub fn handle(line: &str, backend: &mut dyn Backend) -> Option<J> {
    let req: J = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => return Some(rpc_error(&J::Null, -32700, &format!("无法解析 JSON：{e}"))),
    };
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let Some(id) = req.get("id").cloned() else { return None }; // 通知：notifications/initialized 等
    let params = req.get("params").cloned().unwrap_or(J::Null);
    let ok = |result: J| Some(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    match method {
        "initialize" => ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "db_boy", "version": env!("CARGO_PKG_VERSION")}
        })),
        "ping" => ok(json!({})),
        "tools/list" => ok(tool_list()),
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(J::Null);
            let s = |k: &str| args.get(k).and_then(|v| v.as_str()).map(str::to_string);
            let result = match name {
                "list_connections" => {
                    let v: Vec<J> = backend.connections().into_iter().map(|c| json!({"name": c.name, "engine": c.engine, "access": c.access})).collect();
                    text_result(&json!(v), false)
                }
                "describe_schema" => {
                    let Some(conn) = s("connection") else { return Some(rpc_error(&id, -32602, "缺少参数 connection")) };
                    let path: Vec<String> = args.get("path").and_then(|p| p.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    match backend.schema(&conn, path) {
                        Ok(v) => text_result(&v, false),
                        Err(e) => text_result(&json!(sqlkit::errcode::plain(&e)), true),
                    }
                }
                "run_query" => {
                    let (Some(conn), Some(sql)) = (s("connection"), s("sql")) else { return Some(rpc_error(&id, -32602, "缺少参数 connection 或 sql")) };
                    let limit = args.get("limit").and_then(|l| l.as_u64()).unwrap_or(200).clamp(1, 10_000) as usize;
                    match backend.query(&conn, &sql, limit) {
                        Ok(v) => text_result(&v, false),
                        Err(e) => text_result(&json!(sqlkit::errcode::plain(&e)), true),
                    }
                }
                other => return Some(rpc_error(&id, -32602, &format!("未知工具：{other}"))),
            };
            ok(result)
        }
        other => Some(rpc_error(&id, -32601, &format!("不支持的方法：{other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        last_limit: usize,
    }
    impl Backend for Fake {
        fn connections(&self) -> Vec<ConnInfo> {
            vec![ConnInfo { name: "prod".into(), engine: "PostgreSQL".into(), access: "ReadOnly".into() }]
        }
        fn query(&mut self, c: &str, sql: &str, limit: usize) -> Result<J, String> {
            self.last_limit = limit;
            if sql.contains("delete") { Err("已拦截".into()) } else { Ok(json!({"connection": c, "row_count": 1})) }
        }
        fn schema(&mut self, _c: &str, path: Vec<String>) -> Result<J, String> {
            Ok(json!({"path": path}))
        }
    }

    fn call(line: &str) -> Option<J> {
        handle(line, &mut Fake { last_limit: 0 })
    }

    #[test]
    fn initialize_returns_protocol_version_and_tools_capability() {
        let r = call(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}"#).unwrap();
        assert_eq!(r["id"], 1);
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert!(r["result"]["capabilities"]["tools"].is_object());
        assert_eq!(r["result"]["serverInfo"]["name"], "db_boy");
    }

    #[test]
    fn notifications_get_no_response() {
        assert!(call(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    #[test]
    fn tools_list_describes_three_tools_with_required_fields() {
        let r = call(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["list_connections", "describe_schema", "run_query"]);
        let rq = &tools[2]["inputSchema"];
        assert_eq!(rq["required"], json!(["connection", "sql"]));
        assert_eq!(rq["type"], "object");
    }

    #[test]
    fn run_query_success_is_text_content() {
        let r = call(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"run_query","arguments":{"connection":"prod","sql":"select 1"}}}"#).unwrap();
        assert_eq!(r["result"]["isError"], false);
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(serde_json::from_str::<J>(text).unwrap()["row_count"] == 1);
    }

    #[test]
    fn permission_failures_are_tool_errors_not_protocol_errors() {
        let r = call(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"run_query","arguments":{"connection":"prod","sql":"delete from t"}}}"#).unwrap();
        assert!(r.get("error").is_none(), "不能是 JSON-RPC 错误，模型才看得到原因");
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(r["result"]["content"][0]["text"], "已拦截");
    }

    #[test]
    fn limit_is_clamped() {
        let mut f = Fake { last_limit: 0 };
        handle(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_query","arguments":{"connection":"p","sql":"select 1","limit":99999999}}}"#, &mut f);
        assert_eq!(f.last_limit, 10_000);
        handle(r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"run_query","arguments":{"connection":"p","sql":"select 1"}}}"#, &mut f);
        assert_eq!(f.last_limit, 200);
    }

    #[test]
    fn bad_requests_get_proper_json_rpc_errors() {
        assert_eq!(call("not json").unwrap()["error"]["code"], -32700);
        assert_eq!(call(r#"{"jsonrpc":"2.0","id":7,"method":"nope"}"#).unwrap()["error"]["code"], -32601);
        assert_eq!(call(r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"run_query","arguments":{"connection":"p"}}}"#).unwrap()["error"]["code"], -32602);
        assert_eq!(call(r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"drop_everything","arguments":{}}}"#).unwrap()["error"]["code"], -32602);
    }

    #[test]
    fn list_connections_does_not_leak_secrets() {
        let r = call(r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"list_connections","arguments":{}}}"#).unwrap();
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("prod") && text.contains("ReadOnly"));
        assert!(!text.to_lowercase().contains("password"));
    }

    #[test]
    fn describe_schema_passes_the_path_through() {
        let r = call(r#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"describe_schema","arguments":{"connection":"prod","path":["public","users"]}}}"#).unwrap();
        assert!(r["result"]["content"][0]["text"].as_str().unwrap().contains("users"));
    }
}
