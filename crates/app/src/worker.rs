//! 每个连接一个工作线程：阻塞的驱动调用都在这里，UI 线程只收事件。
//! 事件走一条全局 mpsc 通道，UI 每帧排空（TRD §3.3）。

use core_db::{CancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaNode, SchemaPath, Value};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

/// 传输批次的特殊标签：中间批次只关心错误，结尾的空批次表示目标库已执行完
pub const TRANSFER_BATCH: u64 = u64::MAX - 1;
pub const TRANSFER_DONE: u64 = u64::MAX;
/// 数据比对两侧查询用的特殊标签（不对应任何标签页）
pub const CMP_SRC: u64 = u64::MAX - 2;
pub const CMP_DST: u64 = u64::MAX - 3;

pub fn is_cmp(tab: u64) -> bool {
    tab == CMP_SRC || tab == CMP_DST
}

pub enum DumpTarget {
    File(std::path::PathBuf),
    Conn(Sender<Cmd>),
}

pub enum Cmd {
    Schema { path: SchemaPath },
    Execute { tab: u64, sql: String, limit: usize },
    /// 依次执行多条语句（导入等），任何一条失败即停止
    Batch { tab: u64, statements: Vec<String> },
    TableDefs { token: u64, schema: String },
    Dump { schema: String, target: DumpTarget },
    Close,
}

pub enum Event {
    Connected { conn: String, cancel: CancelHandle },
    ConnectFailed { conn: String, error: String },
    Schema { conn: String, path: SchemaPath, result: Result<Vec<SchemaNode>, String> },
    Columns { tab: u64, columns: Vec<Column> },
    Rows { tab: u64, rows: Vec<Vec<Value>> },
    Done { tab: u64, result: Result<ExecSummary, String>, elapsed_ms: u64, truncated: bool },
    TestResult { ok: Result<(), String> },
    /// 表头点击排序：0 = 取消，1 = 升序，2 = 降序
    Sort { tab: u64, col: usize, dir: u8 },
    BatchDone { tab: u64, result: Result<usize, String> },
    TableDefs { token: u64, result: Result<Vec<sqlkit::diff::TableDef>, String> },
    Ai(Result<String, String>),
    Reconnected,
    Dump { file: Option<std::path::PathBuf>, result: Result<drivers::dump::DumpStats, String> },
}

pub struct Worker {
    pub tx: Sender<Cmd>,
    pub cancel: Option<CancelHandle>,
}

pub fn spawn(cfg: ConnectionConfig, events: Sender<Event>) -> Worker {
    let (tx, rx) = channel::<Cmd>();
    std::thread::Builder::new()
        .name(format!("db-{}", cfg.name))
        .spawn(move || run(cfg, rx, events))
        .expect("spawn worker");
    Worker { tx, cancel: None }
}

/// 只测试连通性，不保留连接
pub fn test(cfg: ConnectionConfig, events: Sender<Event>) {
    std::thread::spawn(move || {
        let r = drivers::open(&cfg).and_then(|mut d| d.ping());
        let _ = events.send(Event::TestResult { ok: r });
    });
}

fn run(mut cfg: ConnectionConfig, rx: Receiver<Cmd>, events: Sender<Event>) {
    // SSH 隧道：连接目标改写成本地转发端口；隧道对象在本线程结束时 Drop（杀 ssh 进程）
    let _tunnel = match cfg.ssh.clone() {
        Some(ssh) if !cfg.engine.is_file() => match core_db::Tunnel::start(&ssh, &cfg.host, cfg.port.unwrap_or_else(|| cfg.engine.default_port().unwrap_or(0))) {
            Ok(t) => {
                cfg.tls_host = cfg.host.clone(); // TLS 证书主机名仍按原主机校验
                cfg.host = "127.0.0.1".into();
                cfg.port = Some(t.local_port);
                Some(t)
            }
            Err(error) => {
                let _ = events.send(Event::ConnectFailed { conn: cfg.id.clone(), error });
                return;
            }
        },
        _ => None,
    };
    let mut driver: Box<dyn Driver> = match drivers::open(&cfg) {
        Ok(d) => d,
        Err(error) => {
            let _ = events.send(Event::ConnectFailed { conn: cfg.id.clone(), error });
            return;
        }
    };
    let _ = events.send(Event::Connected { conn: cfg.id.clone(), cancel: driver.cancel_handle() });
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Close => break,
            Cmd::Schema { path } => {
                let result = driver.schema(&path);
                let _ = events.send(Event::Schema { conn: cfg.id.clone(), path, result });
            }
            Cmd::Dump { schema, target } => {
                let dialect = driver.dialect();
                let (file, result) = match target {
                    DumpTarget::File(path) => {
                        let r = std::fs::File::create(&path).map(std::io::BufWriter::new).map_err(|e| e.to_string()).and_then(|mut w| {
                            use std::io::Write;
                            let stats = drivers::dump::dump(driver.as_mut(), &schema, dialect, 500, &mut |stmts| {
                                for s in stmts {
                                    writeln!(w, "{s}").map_err(|e| e.to_string())?;
                                }
                                Ok(())
                            })?;
                            w.flush().map_err(|e| e.to_string())?;
                            Ok(stats)
                        });
                        (Some(path), r)
                    }
                    DumpTarget::Conn(tx) => {
                        let r = drivers::dump::dump(driver.as_mut(), &schema, dialect, 500, &mut |statements| tx.send(Cmd::Batch { tab: TRANSFER_BATCH, statements }).map_err(|_| "目标连接已断开".to_string()));
                        let _ = tx.send(Cmd::Batch { tab: TRANSFER_DONE, statements: vec![] });
                        (None, r)
                    }
                };
                let _ = events.send(Event::Dump { file, result });
            }
            Cmd::TableDefs { token, schema } => {
                let result = driver.table_defs(&schema);
                let _ = events.send(Event::TableDefs { token, result });
            }
            Cmd::Batch { tab, statements } => {
                let mut done = 0usize;
                let mut result = Ok(0);
                // 一批放进一个事务：快（只 fsync 一次），且中途失败整批回滚，不留半截数据
                let tx = !statements.is_empty() && matches!(cfg.engine, core_db::Engine::Sqlite | core_db::Engine::DuckDb | core_db::Engine::Postgres | core_db::Engine::Mysql);
                if tx {
                    let _ = driver.execute("BEGIN", &mut |_| true);
                }
                for sql in &statements {
                    match driver.execute(sql, &mut |_| true) {
                        Ok(_) => done += 1,
                        Err(e) => {
                            result = Err(format!("{e}（本批已成功 {done} 条，已回滚）"));
                            break;
                        }
                    }
                }
                if tx {
                    let _ = driver.execute(if result.is_ok() { "COMMIT" } else { "ROLLBACK" }, &mut |_| true);
                }
                if result.is_ok() {
                    result = Ok(done);
                }
                let _ = events.send(Event::BatchDone { tab, result });
            }
            Cmd::Execute { tab, sql, limit } => {
                let started = Instant::now();
                let mut sent: usize = 0;
                let mut truncated = false;
                let ev = events.clone();
                let mut run_once = |driver: &mut Box<dyn Driver>, sent: &mut usize, truncated: &mut bool| {
                    driver.execute(&sql, &mut |e| match e {
                    ExecEvent::Columns(columns) => ev.send(Event::Columns { tab, columns }).is_ok(),
                    ExecEvent::Rows(mut rows) => {
                        if *sent + rows.len() > limit {
                            rows.truncate(limit - *sent);
                            *truncated = true;
                        }
                        *sent += rows.len();
                        let ok = ev.send(Event::Rows { tab, rows }).is_ok();
                        ok && !*truncated
                    }
                    })
                };
                let mut result = run_once(&mut driver, &mut sent, &mut truncated);
                // 断线：只对读语句、且还没有返回过任何行时，重连并重试一次（写语句重试可能造成重复数据）
                if let Err(e) = &result {
                    let kind = if cfg.engine == core_db::Engine::Redis { core_db::redis_cmd::redis_kind(&sql) } else { sqlkit::classify::classify(&sql) };
                    if core_db::reconnect::is_connection_lost(e) && core_db::reconnect::safe_to_retry(kind) && sent == 0 {
                        if let Ok(mut d) = drivers::open(&cfg) {
                            let _ = events.send(Event::Connected { conn: cfg.id.clone(), cancel: d.cancel_handle() });
                            let _ = events.send(Event::Reconnected);
                            result = run_once(&mut d, &mut sent, &mut truncated);
                            driver = d;
                        }
                    }
                }
                let _ = events.send(Event::Done { tab, result, elapsed_ms: started.elapsed().as_millis() as u64, truncated });
            }
        }
    }
}
