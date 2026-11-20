//! dbboy：命令行与 MCP 服务。
//!
//! ```text
//! dbboy connections [--json]
//! dbboy query <连接名> "<SQL>" [--limit N] [--mode readonly|readwrite|full]
//! dbboy mcp [--mode readonly|readwrite|full] [--connections a,b]
//! ```
//! 默认 `--mode readonly`：脚本和 AI 代理默认只读，要写必须显式放开，且仍受连接自身访问模式限制。

use core_db::{AccessMode, ConnectionConfig, Driver, SchemaKind};
use dbboy_cli::{exec, mcp};
use serde_json::{Value as J, json};
use std::io::{BufRead, Write};

fn parse_mode(s: &str) -> Result<AccessMode, String> {
    match s {
        "readonly" | "read-only" => Ok(AccessMode::ReadOnly),
        "readwrite" | "read-write" => Ok(AccessMode::ReadWrite),
        "full" => Ok(AccessMode::Full),
        o => Err(format!("不认识的模式：{o}（可选 readonly / readwrite / full）")),
    }
}

fn open_store() -> Result<store::Store, String> {
    let dir = store::data_dir();
    store::Store::open(dir.join("db_boy.db").to_str().ok_or("数据目录路径不合法")?, Box::new(store::Keychain))
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn find<'a>(conns: &'a [ConnectionConfig], key: &str) -> Result<&'a ConnectionConfig, String> {
    conns.iter().find(|c| c.name == key || c.id == key).ok_or_else(|| format!("找不到连接「{key}」；用 `dbboy connections` 查看可用连接"))
}

struct RealBackend {
    conns: Vec<ConnectionConfig>,
    cap: AccessMode,
}

impl mcp::Backend for RealBackend {
    fn connections(&self) -> Vec<mcp::ConnInfo> {
        self.conns.iter().map(|c| mcp::ConnInfo { name: c.name.clone(), engine: c.engine.label().into(), access: format!("{:?}", c.access.stricter(self.cap)) }).collect()
    }

    fn query(&mut self, connection: &str, sql: &str, limit: usize) -> Result<J, String> {
        let cfg = find(&self.conns, connection)?;
        Ok(exec::run_query(cfg, sql, limit, self.cap)?.to_json())
    }

    fn schema(&mut self, connection: &str, path: Vec<String>) -> Result<J, String> {
        let cfg = find(&self.conns, connection)?;
        let mut d = drivers::open(cfg)?;
        let nodes = d.schema(&path)?;
        Ok(json!(nodes.iter().map(|n| json!({
            "name": n.name,
            "kind": match n.kind { SchemaKind::Database => "database", SchemaKind::Schema => "schema", SchemaKind::Table => "table", SchemaKind::View => "view", SchemaKind::Column => "column", SchemaKind::Index => "index", SchemaKind::ForeignKey => "foreign_key" },
            "detail": n.detail,
            "primary_key": n.primary_key,
        })).collect::<Vec<_>>()))
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    match cmd {
        "connections" => {
            let conns = open_store()?.list_connections()?;
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&conns.iter().map(|c| json!({"name": c.name, "engine": c.engine.label(), "access": format!("{:?}", c.access), "group": c.group})).collect::<Vec<_>>()).unwrap());
            } else {
                for c in conns {
                    println!("{:<24} {:<12} {:?}", c.name, c.engine.label(), c.access);
                }
            }
            Ok(())
        }
        "query" => {
            let (Some(conn), Some(sql)) = (args.get(1), args.get(2)) else { return Err("用法：dbboy query <连接名> \"<SQL>\" [--limit N] [--mode readonly|readwrite|full]".into()) };
            let cap = parse_mode(&flag(&args, "--mode").unwrap_or_else(|| "readonly".into()))?;
            let limit = flag(&args, "--limit").and_then(|l| l.parse().ok()).unwrap_or(1000);
            let conns = open_store()?.list_connections()?;
            let out = exec::run_query(find(&conns, conn)?, sql, limit, cap)?;
            println!("{}", serde_json::to_string_pretty(&out.to_json()).unwrap());
            Ok(())
        }
        "mcp" => {
            let cap = parse_mode(&flag(&args, "--mode").unwrap_or_else(|| "readonly".into()))?;
            let mut conns = open_store()?.list_connections()?;
            if let Some(allow) = flag(&args, "--connections") {
                let allow: Vec<&str> = allow.split(',').map(str::trim).collect();
                conns.retain(|c| allow.contains(&c.name.as_str()) || allow.contains(&c.id.as_str()));
            }
            let mut backend = RealBackend { conns, cap };
            eprintln!("db_boy MCP 服务已启动（stdio，模式 {cap:?}，{} 个连接）", backend.conns.len());
            let stdin = std::io::stdin();
            let mut out = std::io::stdout();
            for line in stdin.lock().lines() {
                let line = line.map_err(|e| e.to_string())?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(resp) = mcp::handle(&line, &mut backend) {
                    writeln!(out, "{resp}").map_err(|e| e.to_string())?;
                    out.flush().map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        }
        _ => {
            println!("dbboy connections [--json]\ndbboy query <连接名> \"<SQL>\" [--limit N] [--mode readonly|readwrite|full]\ndbboy mcp [--mode readonly|readwrite|full] [--connections a,b]\n\n默认只读；权限 = 所选模式与连接自身访问模式中更严的那个。");
            Ok(())
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("错误：{}", sqlkit::errcode::plain(&e));
        std::process::exit(1);
    }
}
