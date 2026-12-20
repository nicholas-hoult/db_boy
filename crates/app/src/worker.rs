//! 每个连接一个工作线程：阻塞的驱动调用都在这里，UI 线程只收事件。
//! 事件走一条全局 mpsc 通道，UI 每帧排空（TRD §3.3）。

use core_db::{CancelHandle, Column, ConnectionConfig, Driver, ExecEvent, ExecSummary, SchemaNode, SchemaPath, Value};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;
use core_db::query_cancel::QueryCancel;

/// 传输批次的特殊标签：中间批次只关心错误，结尾的空批次表示目标库已执行完
pub const TRANSFER_BATCH: u64 = u64::MAX - 1;
pub const TRANSFER_DONE: u64 = u64::MAX;
/// 数据比对两侧查询用的特殊标签（不对应任何标签页）
pub const CMP_SRC: u64 = u64::MAX - 2;
pub const CMP_DST: u64 = u64::MAX - 3;

/// 结构同步脚本执行结果的特殊标签
pub const SCHEMA_SYNC: u64 = u64::MAX - 4;

pub fn is_cmp(tab: u64) -> bool {
    tab == CMP_SRC || tab == CMP_DST
}

pub enum DumpTarget {
    File(std::path::PathBuf),
    Conn(Sender<Cmd>),
}

pub enum Cmd {
    Schema { path: SchemaPath },
    Execute { tab: u64, sql: String, limit: usize, cancel: QueryCancel },
    /// 依次执行多条语句（导入等），任何一条失败即停止
    Batch { tab: u64, statements: Vec<String> },
    /// 结构变更脚本：依次执行，失败即停。能回滚的引擎放进一个事务（要么全成要么不动），
    /// 不能回滚的（MySQL 的 DDL 会隐式提交）不开事务，并在错误里如实说明前几条已经生效
    Script { tab: u64, statements: Vec<String> },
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
    Done { tab: u64, cancel: QueryCancel, result: Result<ExecSummary, String>, elapsed_ms: u64, truncated: bool },
    Started { tab: u64, cancel: QueryCancel },
    CancelResult { tab: u64, cancel: QueryCancel, result: Result<(), String> },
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

/// 打开驱动的函数。生产用 `drivers::open`；测试换成假驱动，才能在不连真实库的情况下测工作线程。
type Opener = Box<dyn Fn(&ConnectionConfig) -> Result<Box<dyn Driver>, String> + Send>;

pub fn spawn(cfg: ConnectionConfig, events: Sender<Event>) -> Worker {
    spawn_with(cfg, events, Box::new(drivers::open))
}

fn spawn_with(cfg: ConnectionConfig, events: Sender<Event>, open: Opener) -> Worker {
    let (tx, rx) = channel::<Cmd>();
    std::thread::Builder::new()
        .name(format!("db-{}", cfg.name))
        .spawn(move || run(cfg, rx, events, open))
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

fn run(mut cfg: ConnectionConfig, rx: Receiver<Cmd>, events: Sender<Event>, open: Opener) {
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
    let mut driver: Box<dyn Driver> = match open(&cfg) {
        Ok(d) => d,
        Err(error) => {
            let _ = events.send(Event::ConnectFailed { conn: cfg.id.clone(), error });
            return;
        }
    };
    let _ = events.send(Event::Connected { conn: cfg.id.clone(), cancel: driver.cancel_handle() });
    // 读行期间被取消的连接上还有未读完的结果，不能再用；换连接失败时记下，下一条命令前再试
    let mut replace_pending = false;
    while let Ok(cmd) = rx.recv() {
        if replace_pending && !matches!(cmd, Cmd::Close) {
            replace_pending = !replace_abandoned(&mut driver, &cfg, &events, &open);
        }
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
                        let r = drivers::dump::dump(driver.as_mut(), &schema, dialect, 500, &mut |statements| tx.send(Cmd::Batch { tab: TRANSFER_BATCH, statements }).map_err(|_| sqlkit::errcode::coded("目标连接已断开", "err.target_closed", &[])));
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
                let mut lost = false;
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
                            lost = core_db::reconnect::is_connection_lost(&e);
                            result = Err(sqlkit::errcode::coded(format!("{e}（本批已成功 {done} 条，已回滚）"), "err.batch_rolled_back", &[&e, &done.to_string()]));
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
                // 断线导致的失败：把连接修好，用户再点一次导入 / 传输就能用，不用手动断开重连
                if lost {
                    if let Some(d) = reconnect(&cfg, &events, &open) {
                        driver = d;
                    }
                }
                let _ = events.send(Event::BatchDone { tab, result });
            }
            Cmd::Script { tab, statements } => {
                let atomic = script_atomic(cfg.engine);
                if atomic {
                    let _ = driver.execute("BEGIN", &mut |_| true);
                }
                let (mut done, mut failed, mut lost) = (0usize, None, false);
                for sql in &statements {
                    match driver.execute(sql, &mut |_| true) {
                        Ok(_) => done += 1,
                        Err(e) => {
                            lost = core_db::reconnect::is_connection_lost(&e);
                            failed = Some(script_error(atomic, done, statements.len(), &e));
                            break;
                        }
                    }
                }
                if atomic {
                    let _ = driver.execute(if failed.is_none() { "COMMIT" } else { "ROLLBACK" }, &mut |_| true);
                }
                if lost {
                    if let Some(d) = reconnect(&cfg, &events, &open) {
                        driver = d;
                    }
                }
                let _ = events.send(Event::BatchDone { tab, result: failed.map_or(Ok(done), Err) });
            }
            Cmd::Execute { tab, sql, limit, cancel } => {
                let started = Instant::now();
                if !cancel.start(driver.checked_cancel_handle()) {
                    cancel.finish();
                    let _ = events.send(Event::Done { tab, cancel: cancel.clone(), result: Ok(ExecSummary { cancelled: true, ..Default::default() }), elapsed_ms: 0, truncated: false });
                    continue;
                }
                let _ = events.send(Event::Started { tab, cancel: cancel.clone() });
                let mut sent: usize = 0;
                let mut truncated = false;
                let ev = events.clone();
                let run_once = |driver: &mut Box<dyn Driver>, sent: &mut usize, truncated: &mut bool| {
                    if cancel.requested() {
                        return Ok(ExecSummary { cancelled: true, ..Default::default() });
                    }
                    driver.execute(&sql, &mut |e| match e {
                    ExecEvent::Columns(columns) => !cancel.requested() && ev.send(Event::Columns { tab, columns }).is_ok(),
                    ExecEvent::Rows(mut rows) => {
                        if cancel.requested() { return false; }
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
                // 断线：一律先把连接修好（否则这条连接会一直是死的，用户重试同一条写语句会反复失败）；
                // 只有读语句、且还没有返回过任何行时才自动重试一次，写语句重试可能造成重复数据，交给用户确认
                if let Err(e) = &result {
                    if !cancel.requested() && core_db::reconnect::is_connection_lost(e) {
                        // 重连前解除旧句柄，并等待在途取消返回；新句柄不能被旧请求复用。
                        cancel.prepare_retry();
                        let kind = if cfg.engine == core_db::Engine::Redis { core_db::redis_cmd::redis_kind(&sql) } else { sqlkit::classify::classify(&sql) };
                        let retry = core_db::reconnect::safe_to_retry(kind) && sent == 0;
                        let e = e.clone();
                        if let Some(d) = reconnect(&cfg, &events, &open) {
                            driver = d;
                            result = if retry && cancel.start(driver.checked_cancel_handle()) {
                                let _ = events.send(Event::Started { tab, cancel: cancel.clone() });
                                run_once(&mut driver, &mut sent, &mut truncated)
                            } else if cancel.requested() {
                                Ok(ExecSummary { cancelled: true, ..Default::default() })
                            } else {
                                Err(sqlkit::errcode::coded(format!("{e}（连接已断开，已自动重新连接；这条语句没有自动重试，请确认后重新执行）"), "err.conn_lost_healed", &[&e]))
                            };
                        }
                    }
                }
                cancel.finish();
                let abandoned = matches!(&result, Ok(s) if s.abandoned);
                let _ = events.send(Event::Done { tab, cancel, result, elapsed_ms: started.elapsed().as_millis() as u64, truncated });
                // 先让界面收到“已停止”，再换连接；换连接期间到达的新命令排在后面
                if abandoned {
                    replace_pending = !replace_abandoned(&mut driver, &cfg, &events, &open);
                }
            }
        }
    }
}

/// 取消时驱动没读完结果（`ExecSummary::abandoned`），换一条新连接顶替它。
/// 旧连接交给后台线程释放：它可能卡在网络上，不能拖住工作线程。
/// 注意：当前库（USE）、临时表、会话变量、未提交的事务都在旧连接上，换连接后会丢失。
/// 返回是否已换成功。
fn replace_abandoned(driver: &mut Box<dyn Driver>, cfg: &ConnectionConfig, events: &Sender<Event>, open: &Opener) -> bool {
    let Some(new) = reconnect(cfg, events, open) else { return false };
    let old = std::mem::replace(driver, new);
    std::thread::spawn(move || drop(old));
    true
}

/// 连接断了就重新建立，让后面的命令能用。成功返回新驱动，并通知界面「已重新连接」。
/// 这里只负责修复连接；刚才那条命令要不要重试由调用方按读 / 写决定（写语句自动重试可能造成重复数据）。
fn reconnect(cfg: &ConnectionConfig, events: &Sender<Event>, open: &Opener) -> Option<Box<dyn Driver>> {
    let d = open(cfg).ok()?;
    let _ = events.send(Event::Connected { conn: cfg.id.clone(), cancel: d.cancel_handle() });
    let _ = events.send(Event::Reconnected);
    Some(d)
}

/// 结构变更能不能整体回滚：PostgreSQL / SQLite / DuckDB 的 DDL 在事务里；MySQL 的 DDL 会隐式提交，回滚不了。
pub fn script_atomic(engine: core_db::Engine) -> bool {
    matches!(engine, core_db::Engine::Postgres | core_db::Engine::Sqlite | core_db::Engine::DuckDb)
}

/// 脚本第 `done + 1` 条失败时给用户看的说明。要把「已经生效了多少」说准：说成「已回滚」而实际没回滚，用户会以为库没变。
pub fn script_error(atomic: bool, done: usize, total: usize, err: &str) -> String {
    if atomic {
        sqlkit::errcode::coded(format!("{err}（第 {}/{total} 条失败，已全部回滚，目标库没有改动）", done + 1), "err.script_atomic", &[err, &(done + 1).to_string(), &total.to_string()])
    } else {
        sqlkit::errcode::coded(format!("{err}（第 {}/{total} 条失败；该数据库的结构变更不能回滚，前 {done} 条已经生效）", done + 1), "err.script_partial", &[err, &(done + 1).to_string(), &total.to_string(), &done.to_string()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_db::Engine;
    use std::sync::Arc;

    /// 为什么测：MySQL 的 DDL 会隐式提交。把它当成可回滚的，失败时告诉用户「已回滚」，库其实已经改了一半。
    #[test]
    fn only_transactional_ddl_engines_are_atomic() {
        assert!(script_atomic(Engine::Postgres));
        assert!(script_atomic(Engine::Sqlite));
        assert!(script_atomic(Engine::DuckDb));
        assert!(!script_atomic(Engine::Mysql));
        assert!(!script_atomic(Engine::ClickHouse));
    }

    // ---------- 真实数据库：断线后的重连与重试（默认忽略，需要 DBBOY_TEST_PG_URL / DBBOY_TEST_MYSQL_URL） ----------

    /// 发一条语句给工作线程，等它的 Done，顺便记下期间有没有收到 Reconnected
    fn run_on(w: &Worker, rx: &Receiver<Event>, sql: &str) -> (Result<ExecSummary, String>, bool) {
        const TAB: u64 = 7;
        let _ = w.tx.send(Cmd::Execute { tab: TAB, sql: sql.to_string(), limit: 100, cancel: QueryCancel::default() });
        let mut reconnected = false;
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(1)) {
                Ok(Event::Reconnected) => reconnected = true,
                Ok(Event::Done { tab: TAB, result, .. }) => return (result, reconnected),
                _ => {}
            }
            assert!(Instant::now() < deadline, "等不到 Done：{sql}");
        }
    }

    /// 为什么测：断线后重连只在「读语句」上做过；写语句遇到断线连接不修，用户重试同一条写语句会一直失败。
    /// 期望：读语句——自动重连并重试，成功；写语句——连接修好、报错里说明没有自动重试；再发一次写语句——成功。
    fn lost_flow(url_var: &str, kill_others: impl Fn(&mut Box<dyn Driver>), label: &str) {
        let url = std::env::var(url_var).unwrap_or_else(|_| panic!("缺少 {url_var}"));
        let cfg = ConnectionConfig::from_url("t", &url).unwrap();
        let (tx, rx) = channel::<Event>();
        let w = spawn(cfg.clone(), tx);
        // 等连上
        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(20)) {
                Ok(Event::Connected { .. }) => break,
                Ok(Event::ConnectFailed { error, .. }) => panic!("[{label}] 连接失败：{error}"),
                _ => {}
            }
        }
        let mut admin = drivers::open(&cfg).unwrap();
        let mut kill = || {
            kill_others(&mut admin);
            std::thread::sleep(std::time::Duration::from_millis(400));
        };
        let (r, _) = run_on(&w, &rx, "create table if not exists lf_lost(id int primary key, note text)");
        r.unwrap_or_else(|e| panic!("[{label}] 建表失败：{e}"));
        // 1. 读语句：杀掉连接后，应自动重连并重试成功
        kill();
        let (r, reconnected) = run_on(&w, &rx, "select 1");
        assert!(r.is_ok(), "[{label}] 断线后的读语句应自动重试成功：{r:?}");
        assert!(reconnected, "[{label}] 应收到 Reconnected");
        // 2. 写语句：杀掉连接后，连接要被修好，但这条不自动重试，报错里要说明
        kill();
        let (r, reconnected) = run_on(&w, &rx, "update lf_lost set note = 'x' where id = -1");
        let err = r.expect_err(&format!("[{label}] 断线后的写语句不该被悄悄重试"));
        assert!(reconnected, "[{label}] 写语句断线后也应把连接修好（收到 Reconnected）");
        assert!(sqlkit::errcode::plain(&err).contains("没有自动重试"), "[{label}] 报错里应说明没有自动重试：{err}");
        assert!(err.contains("err.conn_lost_healed"), "[{label}] 应是带翻译键的错误：{err:?}");
        // 3. 同一条写语句再发一次：连接已经修好，应成功（原来会一直失败）
        let (r, _) = run_on(&w, &rx, "update lf_lost set note = 'x' where id = -1");
        assert!(r.is_ok(), "[{label}] 连接修好后再执行写语句应成功：{r:?}");
        let _ = run_on(&w, &rx, "drop table if exists lf_lost");
        let _ = w.tx.send(Cmd::Close);
    }

    #[test]
    #[ignore]
    fn live_postgres_write_after_connection_lost() {
        lost_flow(
            "DBBOY_TEST_PG_URL",
            |admin| {
                admin.execute("select count(pg_terminate_backend(pid)) from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid()", &mut |_| true).unwrap();
            },
            "pg",
        );
    }

    #[test]
    #[ignore]
    fn live_mysql_write_after_connection_lost() {
        // MySQL 一条语句只能 KILL 一个连接：先查出除自己以外的连接，再逐个杀
        lost_flow(
            "DBBOY_TEST_MYSQL_URL",
            |admin| {
                let mut ids: Vec<String> = vec![];
                admin
                    .execute("select id from information_schema.processlist where id <> connection_id()", &mut |e| {
                        if let ExecEvent::Rows(rows) = e {
                            ids.extend(rows.iter().map(|r| r[0].display()));
                        }
                        true
                    })
                    .unwrap();
                for id in ids {
                    let _ = admin.execute(&format!("kill {id}"), &mut |_| true);
                }
            },
            "mysql",
        );
    }

    // ---------- 读行期间取消（#24）：用假驱动，不连任何真实库 ----------

    /// 模拟驱动：`slow` 的那个每 50ms 吐一行，被取消时按真实驱动的约定返回 `abandoned`，
    /// 之后连接上留着未读完的数据，再执行就报错；另一个直接返回一行。
    struct FakeDriver {
        slow: bool,
        abandoned: bool,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for FakeDriver {
        fn drop(&mut self) {
            self.dropped.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Driver for FakeDriver {
        fn dialect(&self) -> sqlkit::Dialect {
            sqlkit::Dialect::Mysql
        }
        fn ping(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn schema(&mut self, _: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
            Ok(vec![])
        }
        fn execute(&mut self, _: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
            if self.abandoned {
                return Err("unread result left on connection".into());
            }
            let mut sum = ExecSummary::default();
            let rows = if self.slow { 200 } else { 1 };
            for i in 0..rows {
                if self.slow {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                sum.rows_returned += 1;
                if !sink(ExecEvent::Rows(vec![vec![Value::Int(i)]])) {
                    sum.cancelled = true;
                    sum.abandoned = true;
                    self.abandoned = true;
                    return Ok(sum);
                }
            }
            Ok(sum)
        }
        fn cancel_handle(&self) -> CancelHandle {
            Arc::new(|| {})
        }
    }

    /// 为什么测：取消发生在服务器还在发结果时，驱动不再读剩余数据，这条连接已经不能用了。
    /// 工作线程若继续用它，下一条语句会报协议错误；若同步等它释放，界面的“停止”会一直卡着。
    /// 期望：取消后很快收到 Done(cancelled)，随后换了新连接，下一条语句成功，旧连接被释放。
    #[test]
    fn cancel_while_reading_replaces_the_abandoned_connection() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;
        let opened = Arc::new(AtomicUsize::new(0));
        let first_dropped = Arc::new(AtomicBool::new(false));
        let opener: Opener = {
            let (opened, first_dropped) = (opened.clone(), first_dropped.clone());
            Box::new(move |_| {
                let n = opened.fetch_add(1, Ordering::SeqCst);
                let dropped = if n == 0 { first_dropped.clone() } else { Arc::default() };
                Ok(Box::new(FakeDriver { slow: n == 0, abandoned: false, dropped }) as Box<dyn Driver>)
            })
        };
        let cfg = ConnectionConfig::from_url("t", "mysql://u:p@127.0.0.1:1/db").unwrap();
        let (tx, rx) = channel::<Event>();
        let w = spawn_with(cfg, tx, opener);
        const TAB: u64 = 7;
        let cancel = QueryCancel::default();
        let _ = w.tx.send(Cmd::Execute { tab: TAB, sql: "slow".into(), limit: 100, cancel: cancel.clone() });
        // 等第一批行到达，说明查询已经在读行了，再点停止
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Rows { tab: TAB, .. }) => break,
                _ => assert!(Instant::now() < deadline, "等不到第一批行"),
            }
        }
        assert!(cancel.request());
        let cancel_at = Instant::now();
        let summary = loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(Event::Done { tab: TAB, result, .. }) => break result.expect("取消应返回摘要而不是错误"),
                Ok(_) => {}
                Err(_) => panic!("取消后 1 秒内没有收到 Done，停止按钮会一直卡着"),
            }
        };
        assert!(cancel_at.elapsed() < Duration::from_secs(1));
        assert!(summary.cancelled);
        // 下一条语句必须跑在新连接上
        let (r, reconnected) = run_on(&w, &rx, "select 2");
        let r = r.expect("换连接后的下一条语句应成功");
        assert_eq!(r.rows_returned, 1);
        assert!(reconnected, "应通知界面已重新连接");
        assert_eq!(opened.load(Ordering::SeqCst), 2, "应只重连一次");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !first_dropped.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "旧连接没有被释放");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = w.tx.send(Cmd::Close);
    }

    #[test]
    fn atomic_failure_says_everything_was_rolled_back() {
        let m = sqlkit::errcode::plain(&script_error(true, 2, 5, "boom"));
        assert!(m.starts_with("boom"), "{m}");
        assert!(m.contains("第 3/5 条") && m.contains("已全部回滚") && !m.contains("已经生效"), "{m}");
    }

    #[test]
    fn non_atomic_failure_says_how_many_already_took_effect() {
        let m = sqlkit::errcode::plain(&script_error(false, 2, 5, "boom"));
        assert!(m.contains("第 3/5 条") && m.contains("不能回滚") && m.contains("前 2 条已经生效"), "{m}");
        assert!(!m.contains("已全部回滚"), "{m}");
    }
}
