//! 真实 PG / MySQL 联调：验证最近的纯逻辑功能在真实数据库上说的是真话（#1 联调）。
//!
//! 为什么需要：这些功能的单测只在 SQLite 或手写文本上跑过。列过滤拼出的 `NOT IN` / 转义、SQL 诊断声称
//! "一定报错 / 一定能跑"、Explain 把 `Seq Scan` / `type=ALL` 当全表扫描——任何一条和真实数据库对不上，
//! 用户看到的就是错的筛选结果或误导的提示。
//!
//! 用法（需要真实服务器，默认忽略）：
//! `DBBOY_TEST_PG_URL=postgres://u:p@h/db DBBOY_TEST_MYSQL_URL=mysql://u:p@h/db cargo test -p drivers --test live_features -- --ignored`

use core_db::{ConnectionConfig, Driver, ExecEvent};
use sqlkit::colfilter;
use sqlkit::datadiff::{self, SyncOpts};
use sqlkit::dml::{literal, Lit};
use sqlkit::lint::{self, Severity};
use sqlkit::plan;
use sqlkit::Dialect;

type Rows = (Vec<String>, Vec<Vec<String>>);

fn connect(var: &str) -> Box<dyn Driver> {
    let url = std::env::var(var).unwrap_or_else(|_| panic!("缺少 {var}"));
    drivers::open(&ConnectionConfig::from_url("t", &url).unwrap()).unwrap()
}

fn q(d: &mut Box<dyn Driver>, sql: &str) -> Result<Rows, String> {
    let (mut cols, mut rows) = (vec![], vec![]);
    d.execute(sql, &mut |e| {
        match e {
            ExecEvent::Columns(c) => cols = c.iter().map(|c| c.name.to_string()).collect(),
            ExecEvent::Rows(r) => rows.extend(r.iter().map(|row| row.iter().map(|v| v.display()).collect::<Vec<_>>())),
        }
        true
    })?;
    Ok((cols, rows))
}

fn count(d: &mut Box<dyn Driver>, cond: &str) -> usize {
    let sql = format!("select count(*) from lf_orders where {cond}");
    let r = q(d, &sql).unwrap_or_else(|e| panic!("{sql}\n{e}"));
    r.1[0][0].parse().unwrap()
}

fn setup(d: &mut Box<dyn Driver>, dialect: Dialect) {
    q(d, "drop table if exists lf_orders").unwrap();
    q(d, "create table lf_orders(id int primary key, customer varchar(20), status varchar(20), amount decimal(10,2), note varchar(40))").unwrap();
    // 值一律走 dml::literal，这样「插入」和「筛选」用的是同一套转义，才能验证往返一致
    let t = |s: &str| literal(dialect, &Lit::Text(s.into()));
    let rows = [
        (1, "alice", Some("paid"), "10.5", None),
        (2, "bob", Some("paid"), "20", Some("it's ok")),
        (3, "alice", Some("refunded"), "5", Some("a,b")),
        (4, "carol", None, "7.25", Some("x")),
        (5, "bob", Some("paid"), "3", None),
        (6, "dave", Some("new"), "99.99", Some("NULL")),
        (7, "erin", Some("new"), "1", None), // note 稍后用写死的字面量单独写入
    ];
    // 反斜杠不能用 literal() 插入再用 literal() 筛选：两边一起错，往返照样一致，测不出问题。
    // 所以这一行按方言写死「真值」：MySQL 里 `\\` 才是一个反斜杠，PG 里 `\` 就是普通字符。
    let backslash = if dialect == Dialect::Mysql { r"'a\\b'" } else { r"'a\b'" };
    for (id, c, s, a, n) in rows {
        let s = s.map(&t).unwrap_or("null".into());
        let n = n.map(&t).unwrap_or("null".into());
        q(d, &format!("insert into lf_orders values ({id}, {}, {s}, {a}, {n})", t(c))).unwrap();
    }
    q(d, &format!("update lf_orders set note = {backslash} where id = 7")).unwrap();
    let len = q(d, "select char_length(note) from lf_orders where id = 7").unwrap().1[0][0].clone();
    assert_eq!(len, "3", "存进去的应该是 a、反斜杠、b 三个字符");
}

/// 列过滤：拼出的条件在真实数据库里数出的行数，必须和手算一致
fn check_colfilter(d: &mut Box<dyn Driver>, dialect: Dialect, name: &str) {
    let t = |s: &str| Lit::Text(s.into());
    let cases: Vec<(&str, Vec<Lit>, bool, usize)> = vec![
        ("status", vec![t("paid")], false, 3),
        ("status", vec![t("new"), Lit::Null], false, 3), // new 两行 + NULL 一行
        ("status", vec![t("paid")], true, 4),            // 排除 paid：refunded、NULL、new×2（NULL 必须被补回来）
        ("status", vec![Lit::Null], true, 6),
        ("status", vec![t("paid"), Lit::Null], true, 3),
        ("note", vec![t("it's ok")], false, 1),   // 单引号
        ("note", vec![t("NULL")], false, 1),      // 文本 "NULL" 不是 NULL
        ("note", vec![Lit::Null], false, 2),
        ("note", vec![t("a,b")], false, 1),
        ("note", vec![t("a\\b")], false, 1), // 反斜杠：MySQL 要翻倍转义
        ("id", vec![Lit::Int(1), Lit::Int(2), Lit::Int(99)], false, 2),
    ];
    for (col, picks, exclude, want) in cases {
        let cond = colfilter::condition(dialect, col, &picks, exclude).unwrap();
        let got = count(d, &cond);
        assert_eq!(got, want, "[{name}] {cond}");
    }
}

/// SQL 诊断：声称「一定报错」的真的报错，声称「干净」的真的能跑
fn check_lint(d: &mut Box<dyn Driver>, dialect: Dialect, name: &str) {
    for sql in [
        "select id from lf_orders where id in ()",
        "select id, from lf_orders",
        "select (1 from lf_orders",
        "select 'abc from lf_orders",
        "select id from lf_orders where id = 1)",
        "select id from lf_orders order by id,",
    ] {
        let f = lint::lint(dialect, sql);
        assert!(f.iter().any(|x| x.severity == Severity::Error), "[{name}] 诊断没把它当错误：{sql}");
        assert!(q(d, sql).is_err(), "[{name}] 诊断说会报错，但数据库执行成功了：{sql}");
    }
    let upsert = match dialect {
        Dialect::Mysql => "insert into lf_orders(id, customer) values (1, 'z') on duplicate key update note = null",
        _ => "insert into lf_orders(id, customer) values (1, 'z') on conflict (id) do update set note = null",
    };
    let mut clean = vec![
        "select id from lf_orders where status is null",
        "update lf_orders set note = null where id = 999",
        "select count(*) from lf_orders where id in (1, 2)",
        upsert,
    ];
    if dialect == Dialect::Mysql {
        clean.push(r"select 'it\'s' as x");
    } else {
        clean.push("select $$ it's ( $$ as x");
    }
    for sql in clean {
        assert!(lint::lint(dialect, sql).is_empty(), "[{name}] 误报：{sql}");
        q(d, sql).unwrap_or_else(|e| panic!("[{name}] 诊断说干净，但数据库报错：{sql}\n{e}"));
    }
    // 警告类：= NULL 真的什么都查不到
    assert!(lint::lint(dialect, "select 1 from lf_orders where status = null").iter().any(|x| x.code == "eq_null"));
    assert_eq!(count(d, "status = null"), 0, "[{name}] = NULL 应该查不到任何行");
    assert!(count(d, "status is null") > 0);
}

fn pg_plan(d: &mut Box<dyn Driver>, sql: &str) -> plan::Plan {
    let (_, rows) = q(d, sql).unwrap();
    plan::parse_pg(&rows.into_iter().map(|r| r[0].clone()).collect::<Vec<_>>())
}

fn mysql_plan(d: &mut Box<dyn Driver>, sql: &str) -> plan::Plan {
    let (cols, rows) = q(d, sql).unwrap();
    plan::parse_mysql(&cols, &rows)
}

#[test]
#[ignore]
fn live_postgres_features() {
    let mut d = connect("DBBOY_TEST_PG_URL");
    setup(&mut d, Dialect::Postgres);
    check_colfilter(&mut d, Dialect::Postgres, "pg");
    check_lint(&mut d, Dialect::Postgres, "pg");
    // Explain：小表默认 Seq Scan；关掉顺序扫描后走主键索引
    let p = pg_plan(&mut d, "explain select * from lf_orders where amount > 5");
    assert!(p.nodes.iter().any(|n| n.full_scan && n.label.contains("Seq Scan")), "{:#?}", p.nodes);
    q(&mut d, "set enable_seqscan = off").unwrap();
    let p = pg_plan(&mut d, "explain select * from lf_orders where id = 1");
    assert!(!p.nodes.is_empty() && p.nodes.iter().all(|n| !n.full_scan), "{:#?}", p.nodes);
    assert!(p.nodes.iter().any(|n| n.label.contains("Index")), "{:#?}", p.nodes);
    // ANALYZE：带 (actual ...) 的输出和 Planning/Execution Time 收尾行也得能解析
    let p = pg_plan(&mut d, "explain analyze select * from lf_orders order by amount");
    assert!(p.nodes.iter().any(|n| n.label.contains("Sort")), "{:#?}", p.nodes);
    assert!(p.footer.iter().any(|l| l.contains("Execution Time")), "{:?}", p.footer);
}

#[test]
#[ignore]
fn live_mysql_features() {
    let mut d = connect("DBBOY_TEST_MYSQL_URL");
    setup(&mut d, Dialect::Mysql);
    check_colfilter(&mut d, Dialect::Mysql, "mysql");
    check_lint(&mut d, Dialect::Mysql, "mysql");
    let p = mysql_plan(&mut d, "explain select * from lf_orders where amount > 5");
    assert!(p.nodes.iter().any(|n| n.full_scan), "{:#?}", p.nodes);
    let p = mysql_plan(&mut d, "explain select * from lf_orders where id = 1");
    assert!(!p.nodes.is_empty() && p.nodes.iter().all(|n| !n.full_scan), "{:#?}", p.nodes);
}

// ---------- 数据比对：PG ↔ MySQL 跨引擎端到端 ----------

fn fetch(d: &mut Box<dyn Driver>, sql: &str) -> (Vec<core_db::Column>, Vec<Vec<core_db::Value>>) {
    let (mut cols, mut rows) = (vec![], vec![]);
    d.execute(sql, &mut |e| {
        match e {
            ExecEvent::Columns(c) => cols = c,
            ExecEvent::Rows(r) => rows.extend(r),
        }
        true
    })
    .unwrap();
    (cols, rows)
}

fn setup_cmp(d: &mut Box<dyn Driver>) {
    q(d, "drop table if exists lf_cmp").unwrap();
    q(d, "create table lf_cmp(id int primary key, customer varchar(20), status varchar(20), amount decimal(10,2), note varchar(40))").unwrap();
    for r in [
        "(1, 'alice', 'paid', 10.5, null)",
        "(2, 'bob', 'paid', 20, 'it''s ok')",
        "(3, 'alice', 'refunded', 5, 'a,b')",
        "(4, 'carol', null, 7.25, 'x')",
        "(5, 'bob', 'paid', 3, null)",
    ] {
        q(d, &format!("insert into lf_cmp values {r}")).unwrap();
    }
}

/// 与界面同一条路径：查出整表 → core_db::datacmp::to_table → datadiff::compare
fn diff(src: &mut Box<dyn Driver>, dst: &mut Box<dyn Driver>) -> datadiff::DataDiff {
    let sql = "select id, customer, status, amount, note from lf_cmp order by id";
    let (sc, sr) = fetch(src, sql);
    let (dc, dr) = fetch(dst, sql);
    let (s, _) = core_db::datacmp::to_table(&sc, &sr);
    let (t, _) = core_db::datacmp::to_table(&dc, &dr);
    datadiff::compare(&s, &t, &["id".to_string()]).unwrap()
}

/// 把目标改成和源一致：生成同步语句、真的在目标库上执行、再比对
fn sync_and_verify(src: &mut Box<dyn Driver>, dst: &mut Box<dyn Driver>, dialect: Dialect, label: &str) {
    let df = diff(src, dst);
    assert_eq!(df.only_src.len(), 1, "[{label}] 只在源里：{:?}", df.only_src);
    assert_eq!(df.only_dst.len(), 1, "[{label}] 只在目标里：{:?}", df.only_dst);
    assert_eq!(df.changed.len(), 2, "[{label}] 内容不同：{:?}", df.changed);
    assert_eq!(df.same, 2, "[{label}] 没动过的两行应判为相同");
    for stmt in datadiff::sync_sql(dialect, &dialect.quote_ident("lf_cmp"), &df, SyncOpts::default()) {
        q(dst, stmt.trim_end_matches(';')).unwrap_or_else(|e| panic!("[{label}] 同步语句执行失败：{stmt}\n{e}"));
    }
    let after = diff(src, dst);
    assert!(after.is_identical(), "[{label}] 同步后仍有差异：{after:?}");
}

#[test]
#[ignore]
fn live_cross_engine_data_compare() {
    let mut pg = connect("DBBOY_TEST_PG_URL");
    let mut my = connect("DBBOY_TEST_MYSQL_URL");
    setup_cmp(&mut pg);
    setup_cmp(&mut my);
    // 两边内容一样：跨引擎的值表示（decimal、NULL、引号）不能制造出假差异
    let df = diff(&mut pg, &mut my);
    assert!(df.is_identical(), "PG 与 MySQL 内容相同却报出差异：{df:?}");
    assert_eq!(df.same, 5);

    // 改动目标：改一行、把一行的 status 置空、删一行、多一行
    for sql in [
        "update lf_cmp set customer = 'bobby' where id = 2",
        "update lf_cmp set status = null where id = 1",
        "delete from lf_cmp where id = 3",
        "insert into lf_cmp values (8, 'zed', 'new', 1.5, 'it''s')",
    ] {
        q(&mut my, sql).unwrap();
    }
    sync_and_verify(&mut pg, &mut my, Dialect::Mysql, "PG→MySQL");

    // 反方向：MySQL 当源、PG 当目标
    for sql in [
        "update lf_cmp set customer = 'bobby' where id = 2",
        "update lf_cmp set note = 'changed' where id = 1",
        "delete from lf_cmp where id = 4",
        "insert into lf_cmp values (9, 'yan', null, 2, null)",
    ] {
        q(&mut pg, sql).unwrap();
    }
    sync_and_verify(&mut my, &mut pg, Dialect::Postgres, "MySQL→PG");
}

/// 常见类型的跨引擎表示：PG 的 boolean / MySQL 的 tinyint(1)、时间戳、日期、浮点、NULL，
/// 内容相同就必须判为一致，否则用户会看到成百上千条假差异。
#[test]
#[ignore]
fn live_cross_engine_types_compare() {
    let mut pg = connect("DBBOY_TEST_PG_URL");
    let mut my = connect("DBBOY_TEST_MYSQL_URL");
    for (d, flag, ts, f) in [(&mut pg, "boolean", "timestamp", "double precision"), (&mut my, "tinyint(1)", "datetime", "double")] {
        q(d, "drop table if exists lf_types").unwrap();
        q(d, &format!("create table lf_types(id bigint primary key, flag {flag}, ts {ts}, dt date, f {f}, big bigint)")).unwrap();
    }
    let rows = [
        "(1, {t}, '2026-11-20 08:30:15', '2026-11-20', 1.5, 9007199254740993)",
        "(2, {f}, '2026-01-02 00:00:00', '2026-01-02', -0.25, -5)",
        "(3, null, null, null, null, null)",
        "(4, {t}, '2026-12-31 23:59:59', '2026-12-31', 100, 0)",
    ];
    for r in rows {
        q(&mut pg, &format!("insert into lf_types values {}", r.replace("{t}", "true").replace("{f}", "false"))).unwrap();
        q(&mut my, &format!("insert into lf_types values {}", r.replace("{t}", "1").replace("{f}", "0"))).unwrap();
    }
    let sql = "select id, flag, ts, dt, f, big from lf_types order by id";
    let (pc, pr) = fetch(&mut pg, sql);
    let (mc, mr) = fetch(&mut my, sql);
    let (s, _) = core_db::datacmp::to_table(&pc, &pr);
    let (t, _) = core_db::datacmp::to_table(&mc, &mr);
    let df = datadiff::compare(&s, &t, &["id".to_string()]).unwrap();
    assert!(df.is_identical(), "类型表示差异造成假差异：\nPG    = {:?}\nMySQL = {:?}\n{df:?}", s.rows, t.rows);
    assert_eq!(df.same, 4);
}

// ---------- 结构同步：Schema 对比生成的 DDL 在真实库上执行 ----------

/// 两个 schema/库：a 是参照（源），b 是被修改的（目标）。b 缺列、缺表、多表、缺索引。
/// 生成「让 b 与 a 一致」的语句、在真实数据库上逐条执行，再对比应当没有差异。
fn sync_roundtrip(d: &mut Box<dyn Driver>, dialect: Dialect, use_b: &str, qa: &str, qb: &str, label: &str) {
    use sqlkit::diff;
    let t = |s: &str, n: &str| format!("{s}.{n}");
    for (s, full) in [(qa, true), (qb, false)] {
        let ddl = [
            if full { format!("create table {} (id int primary key, name varchar(30) not null, email varchar(80), vip int default 0)", t(s, "customers")) } else { format!("create table {} (id int primary key, name varchar(30))", t(s, "customers")) },
            if full { format!("create table {} (id int primary key, customer_id int, amount decimal(10,2), note varchar(40))", t(s, "orders")) } else { format!("create table {} (id int primary key, customer_id int)", t(s, "orders")) },
        ];
        for sql in ddl {
            q(d, &sql).unwrap_or_else(|e| panic!("[{label}] {sql}\n{e}"));
        }
        if full {
            q(d, &format!("create index idx_orders_customer on {} (customer_id)", t(s, "orders"))).unwrap();
        } else {
            q(d, &format!("create table {} (id int primary key)", t(s, "old_table"))).unwrap();
        }
    }
    let (sa, sb) = (qa.trim_matches('`').trim_matches('"'), qb.trim_matches('`').trim_matches('"'));
    let defs_a = d.table_defs(sa).unwrap();
    let defs_b = d.table_defs(sb).unwrap();
    let changes = diff::changes_to_match(&defs_b, &defs_a);
    let (stmts, manual) = diff::sync_statements(dialect, &changes);
    assert!(manual.is_empty(), "[{label}] 不该有需要人工处理的：{manual:?}");
    assert!(stmts.iter().any(|s| s.destructive && s.sql.contains("old_table")), "[{label}] 应该有删除 old_table：{stmts:?}");
    assert!(stmts.iter().any(|s| s.sql.contains("email")), "[{label}] 应该补 email 列：{stmts:?}");
    assert!(stmts.iter().any(|s| s.sql.contains("idx_orders_customer")), "[{label}] 应该补索引：{stmts:?}");
    q(d, use_b).unwrap();
    for st in &stmts {
        q(d, &st.sql).unwrap_or_else(|e| panic!("[{label}] 同步语句执行失败：{}\n{e}\n全部语句：{stmts:#?}", st.sql));
    }
    let after = diff::changes_to_match(&d.table_defs(sb).unwrap(), &defs_a);
    assert!(after.is_empty(), "[{label}] 同步后仍有差异：{after:#?}");
}

#[test]
#[ignore]
fn live_postgres_schema_sync() {
    let mut d = connect("DBBOY_TEST_PG_URL");
    for s in ["sync_a", "sync_b"] {
        q(&mut d, &format!("drop schema if exists {s} cascade")).unwrap();
        q(&mut d, &format!("create schema {s}")).unwrap();
    }
    sync_roundtrip(&mut d, Dialect::Postgres, "set search_path to sync_b", "sync_a", "sync_b", "pg");
}

#[test]
#[ignore]
fn live_mysql_schema_sync() {
    let mut d = connect("DBBOY_TEST_MYSQL_URL");
    for s in ["sync_a", "sync_b"] {
        q(&mut d, &format!("drop database if exists {s}")).unwrap();
        q(&mut d, &format!("create database {s}")).unwrap();
    }
    sync_roundtrip(&mut d, Dialect::Mysql, "use sync_b", "sync_a", "sync_b", "mysql");
}

// ---------- 断线：真实服务器把连接杀掉之后，错误文字要能被 is_connection_lost 认出来 ----------

/// 为什么需要：重连只在 `is_connection_lost` 认出错误文字时才触发。认不出，用户睡一觉回来每条语句都报错、只能手动断开重连；
/// 单测里的文字是照记忆写的，必须拿真实服务器杀连接后的真实报错验证。
fn kill_and_check(var: &str, pid_sql: &str, kill_sql: impl Fn(&str) -> String, label: &str) {
    let mut victim = connect(var);
    let mut admin = connect(var);
    let id = q(&mut victim, pid_sql).unwrap().1[0][0].clone();
    q(&mut admin, &kill_sql(&id)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    for sql in ["select 1", "update lf_kill set note = note where id = -1"] {
        let e = q(&mut victim, sql).expect_err(&format!("[{label}] 连接被杀后执行 {sql} 应该报错"));
        assert!(core_db::reconnect::is_connection_lost(&e), "[{label}] 真实断线报错没被认出来（{sql}）：{e}");
    }
    // 重新连接后能正常用
    let mut again = connect(var);
    assert_eq!(q(&mut again, "select 1").unwrap().1[0][0], "1");
}

#[test]
#[ignore]
fn live_postgres_connection_lost_is_recognised() {
    // 断线测试用自己专用的表：别的联调测试会 drop / 重建 lf_orders，并行时会互相踩
    let mut d = connect("DBBOY_TEST_PG_URL");
    q(&mut d, "create table if not exists lf_kill(id int primary key, note text)").unwrap();
    kill_and_check("DBBOY_TEST_PG_URL", "select pg_backend_pid()", |id| format!("select pg_terminate_backend({id})"), "pg");
}

#[test]
#[ignore]
fn live_mysql_connection_lost_is_recognised() {
    let mut d = connect("DBBOY_TEST_MYSQL_URL");
    q(&mut d, "create table if not exists lf_kill(id int primary key, note text)").unwrap();
    kill_and_check("DBBOY_TEST_MYSQL_URL", "select connection_id()", |id| format!("kill {id}"), "mysql");
}

// ---------- 连接失败提示：真实服务器的报错要能被归类 ----------

fn connect_err(url: &str, tweak: impl Fn(&mut ConnectionConfig)) -> String {
    let mut cfg = ConnectionConfig::from_url("t", url).unwrap();
    tweak(&mut cfg);
    match drivers::open(&cfg) {
        Ok(_) => panic!("不该连上：{url}"),
        Err(e) => e,
    }
}

#[test]
#[ignore]
fn live_postgres_connect_hints() {
    let url = std::env::var("DBBOY_TEST_PG_URL").expect("缺少 DBBOY_TEST_PG_URL");
    // 端口没人监听
    let refused = connect_err(&url.replacen(":55432", ":55999", 1), |_| {});
    eprintln!("PG refused = {refused:?}");
    assert_eq!(sqlkit::hint::connect_hint(&refused), Some("hint.refused"), "{refused}");
    // 对没开 SSL 的服务器要求 SSL
    let nossl = connect_err(&url, |c| c.ssl_mode = "require".into());
    eprintln!("PG require-ssl = {nossl:?}");
    assert_eq!(sqlkit::hint::connect_hint(&nossl), Some("hint.ssl_unsupported"), "{nossl}");
    // 安全回归：服务器没开 SSL 时，require / verify-ca / verify-full 必须连不上，不能悄悄退回明文
    for mode in ["require", "verify-ca", "verify-full"] {
        let e = connect_err(&url, |c| c.ssl_mode = mode.into());
        assert_eq!(sqlkit::hint::connect_hint(&e), Some("hint.ssl_unsupported"), "[{mode}] {e}");
    }
    // 对照：prefer（允许退回明文）和 disable 在同一台服务器上必须连得上
    for mode in ["prefer", "disable", "allow"] {
        let mut cfg = ConnectionConfig::from_url("t", &url).unwrap();
        cfg.ssl_mode = mode.into();
        let mut d = drivers::open(&cfg).unwrap_or_else(|e| panic!("[{mode}] 应能连上没开 SSL 的服务器：{e}"));
        assert_eq!(q(&mut d, "select 1").unwrap().1[0][0], "1");
    }
    // 密码错：报错本身就清楚，不该乱给提示
    let badpw = connect_err(&url.replace(":pw@", ":wrong@"), |_| {});
    eprintln!("PG bad password = {badpw:?}");
    assert_eq!(sqlkit::hint::connect_hint(&badpw), None, "{badpw}");
}

#[test]
#[ignore]
fn live_mysql_connect_hints() {
    let url = std::env::var("DBBOY_TEST_MYSQL_URL").expect("缺少 DBBOY_TEST_MYSQL_URL");
    let refused = connect_err(&url.replacen(":53306", ":53999", 1), |_| {});
    eprintln!("MySQL refused = {refused:?}");
    assert_eq!(sqlkit::hint::connect_hint(&refused), Some("hint.refused"), "{refused}");
    let badpw = connect_err(&url.replace(":pw@", ":wrong@"), |_| {});
    eprintln!("MySQL bad password = {badpw:?}");
    assert_eq!(sqlkit::hint::connect_hint(&badpw), None, "{badpw}");
}

// ---------- MySQL 的 TLS：加密是真的、不会悄悄降级 ----------

/// 当前会话实际用的加密套件；空串 = 明文。比「连上了」更可靠：只有它能证明传输真的被加密了。
fn mysql_cipher(d: &mut Box<dyn Driver>) -> String {
    q(d, "show session status like 'Ssl_cipher'").unwrap().1.first().map(|r| r[1].clone()).unwrap_or_default()
}

fn mysql_open(url: &str, mode: &str, root: &str) -> Result<Box<dyn Driver>, String> {
    let mut cfg = ConnectionConfig::from_url("t", url).unwrap();
    cfg.ssl_mode = mode.into();
    cfg.ssl_root_cert = root.into();
    drivers::open(&cfg)
}

#[test]
#[ignore]
fn live_mysql_tls_modes_on_a_server_with_tls() {
    let url = std::env::var("DBBOY_TEST_MYSQL_URL").expect("缺少 DBBOY_TEST_MYSQL_URL");
    let ca = std::env::var("DBBOY_TEST_MYSQL_CA").expect("缺少 DBBOY_TEST_MYSQL_CA（服务器的 ca.pem 路径）");
    for mode in ["require", "prefer", ""] {
        let mut d = mysql_open(&url, mode, "").unwrap_or_else(|e| panic!("[{mode:?}] 应能连上：{e}"));
        assert!(!mysql_cipher(&mut d).is_empty(), "[{mode:?}] 服务器支持 TLS，连接必须是加密的");
    }
    let mut d = mysql_open(&url, "disable", "").unwrap();
    assert_eq!(mysql_cipher(&mut d), "", "disable 必须是明文");
    // 自签名证书：不给根证书的 verify-ca 必须失败，并给出「证书校验失败」的提示
    let e = mysql_open(&url, "verify-ca", "").err().expect("verify-ca 没有根证书时不该连上自签名证书的服务器");
    eprintln!("MySQL verify-ca without root = {e:?}");
    assert_eq!(sqlkit::hint::connect_hint(&e), Some("hint.ssl_verify"), "{e}");
    // 给了服务器自己的 CA：verify-ca 通过（不校验主机名）
    let mut d = mysql_open(&url, "verify-ca", &ca).unwrap_or_else(|e| panic!("verify-ca + 正确的 CA 应能连上：{e}"));
    assert!(!mysql_cipher(&mut d).is_empty());
    // verify-full 还要校验主机名：证书里没有 127.0.0.1，必须失败
    let e = mysql_open(&url, "verify-full", &ca).err().expect("verify-full 不该接受主机名对不上的证书");
    eprintln!("MySQL verify-full wrong host = {e:?}");
    // 根证书路径不存在：要明确报错，不能当成没给
    assert!(mysql_open(&url, "verify-ca", "/no/such/ca.pem").is_err());
}

#[test]
#[ignore]
fn live_mysql_tls_never_silently_downgrades_on_a_server_without_tls() {
    let url = std::env::var("DBBOY_TEST_MYSQL_NOSSL_URL").expect("缺少 DBBOY_TEST_MYSQL_NOSSL_URL");
    // 安全回归：服务器不支持 TLS 时，要求 TLS 的模式必须连不上，不能悄悄退回明文
    for mode in ["require", "verify-ca", "verify-full"] {
        let e = mysql_open(&url, mode, "").err().unwrap_or_else(|| panic!("[{mode}] 服务器没有 TLS，不该连上"));
        eprintln!("MySQL [{mode}] on no-TLS server = {e:?}");
        assert_eq!(sqlkit::hint::connect_hint(&e), Some("hint.ssl_unsupported"), "[{mode}] {e}");
    }
    // 对照：prefer / allow 允许退回明文，disable 本来就是明文
    for mode in ["prefer", "allow", "disable", ""] {
        let mut d = mysql_open(&url, mode, "").unwrap_or_else(|e| panic!("[{mode:?}] 应能连上没有 TLS 的服务器：{e}"));
        assert_eq!(mysql_cipher(&mut d), "", "[{mode:?}] 服务器没有 TLS，只能是明文");
    }
}

#[test]
#[ignore]
fn live_mysql_wrong_password_is_counted_once_not_twice() {
    // prefer 模式下 TLS 那次尝试被「密码错」拒绝后，原来会再用明文试一遍：服务器记两次失败登录（有账号锁定策略的会更快锁）
    let url = std::env::var("DBBOY_TEST_MYSQL_URL").expect("缺少 DBBOY_TEST_MYSQL_URL");
    let mut admin = connect("DBBOY_TEST_MYSQL_URL");
    let aborted = |d: &mut Box<dyn Driver>| -> i64 { q(d, "show global status like 'Aborted_connects'").unwrap().1[0][1].parse().unwrap() };
    let before = aborted(&mut admin);
    let e = mysql_open(&url.replace(":pw@", ":wrong@"), "prefer", "").err().expect("密码错不该连上");
    assert!(e.contains("Access denied"), "{e}");
    assert_eq!(aborted(&mut admin) - before, 1, "输错一次密码，服务器应只记一次失败连接（没有用明文再试一遍）");
}
