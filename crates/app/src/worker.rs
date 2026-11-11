//! 每个连接一个工作线程：阻塞的驱动调用都在这里，UI 线程只收事件。
//! 事件走一条全局 mpsc 通道，UI 每帧排空（TRD §3.3）。

use core_db::{CancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaNode, SchemaPath, Value};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

pub enum Cmd {
    Schema { path: SchemaPath },
    Execute { tab: u64, sql: String, limit: usize },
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

fn run(cfg: ConnectionConfig, rx: Receiver<Cmd>, events: Sender<Event>) {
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
            Cmd::Execute { tab, sql, limit } => {
                let started = Instant::now();
                let mut sent: usize = 0;
                let mut truncated = false;
                let ev = events.clone();
                let result = driver.execute(&sql, &mut |e| match e {
                    ExecEvent::Columns(columns) => ev.send(Event::Columns { tab, columns }).is_ok(),
                    ExecEvent::Rows(mut rows) => {
                        if sent + rows.len() > limit {
                            rows.truncate(limit - sent);
                            truncated = true;
                        }
                        sent += rows.len();
                        let ok = ev.send(Event::Rows { tab, rows }).is_ok();
                        ok && !truncated
                    }
                });
                let _ = events.send(Event::Done { tab, result, elapsed_ms: started.elapsed().as_millis() as u64, truncated });
            }
        }
    }
}
