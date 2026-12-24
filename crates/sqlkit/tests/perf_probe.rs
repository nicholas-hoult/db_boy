//! 性能探针（12-14 三方向优化）：量出每次按键 / 每次执行都会跑的纯函数的实际耗时。
//! 默认忽略；`cargo test --release -p sqlkit --test perf_probe -- --ignored --nocapture`
use std::time::Instant;

use sqlkit::dml::Lit;
use sqlkit::Dialect;

fn t<R>(name: &str, f: impl FnOnce() -> R) -> R {
    let s = Instant::now();
    let r = f();
    eprintln!("PERF {name}: {:.1} ms", s.elapsed().as_secs_f64() * 1000.0);
    r
}

fn script(n: usize) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(&format!("insert into t_{} (id, name, note) values ({i}, 'name {i}', 'it''s a; note'); -- c{i}\nselect a.id, b.name from users a join orders b on a.id = b.uid where a.id = {i};\n", i % 50));
    }
    s
}

#[test]
#[ignore]
fn probe() {
    // 1) 结果内搜索：100 万行 × 5 列，每次输入都重搜
    let rows = 1_000_000usize;
    let data: Vec<String> = (0..rows * 5).map(|i| format!("Value-{i}-Alpha")).collect();
    let hits = t("find_matches 1M×5 ci, needle=zzz(0 hit)", || {
        sqlkit::gridsearch::find_matches(rows, &[0, 1, 2, 3, 4], |r, c| Some(data[r * 5 + c].clone()), "zzz", Default::default())
    });
    assert!(hits.is_empty());
    let hits = t("find_matches 1M×5 ci, needle=ALPHA(all hit)", || {
        sqlkit::gridsearch::find_matches(rows, &[0, 1, 2, 3, 4], |r, c| Some(data[r * 5 + c].clone()), "ALPHA", Default::default())
    });
    eprintln!("hits={}", hits.len());
    // 同样的搜索，单元格文本借用而不复制（app 里文本列现在这样取）
    let hits = t("find_matches 1M×5 ci, needle=zzz(no hit), borrowed", || {
        sqlkit::gridsearch::find_matches(rows, &[0, 1, 2, 3, 4], |r, c| Some(data[r * 5 + c].as_str()), "zzz", Default::default())
    });
    assert!(hits.is_empty());
    let hits = t("find_matches 1M×5 ci, needle=ALPHA(all hit), borrowed", || {
        sqlkit::gridsearch::find_matches(rows, &[0, 1, 2, 3, 4], |r, c| Some(data[r * 5 + c].as_str()), "ALPHA", Default::default())
    });
    eprintln!("hits={}", hits.len());
    // 2) 脚本：5 万条语句（约 9MB）
    let s = script(50_000);
    eprintln!("script bytes = {}", s.len());
    let st = t("split 100k stmts", || sqlkit::split::split(&s));
    eprintln!("stmts={}", st.len());
    t("at_cursor (middle)", || sqlkit::split::at_cursor(&s, s.len() / 2));
    t("lint", || sqlkit::lint::lint(Dialect::Postgres, &s));
    t("complete::aliases whole text", || sqlkit::complete::aliases(&s));
    t("complete::context (tail)", || sqlkit::complete::context(&s));
    t("params::scan", || sqlkit::params::scan(&s));
    t("classify last", || sqlkit::classify::classify(&s));
    let small = script(2000);
    t("format 2000×2 stmts", || sqlkit::format::format(&small));
    // 3) 补全排序：10 万个名字
    let names: Vec<String> = (0..100_000).map(|i| format!("Table_Name_{i}")).collect();
    t("rank 100k", || sqlkit::complete::rank("name_9", &names));
    // 4) 列值统计：100 万个值
    let vals = (0..1_000_000u64).map(|i| Lit::Text(format!("v{}", i % 5000)));
    t("tally 1M", || sqlkit::colfilter::tally(vals, 500));
    // 5) CSV：50 万行 × 6 列
    let mut csv = String::from("id,name,city,amount,note,flag\n");
    for i in 0..500_000 {
        csv.push_str(&format!("{i},\"name, {i}\",city{},{}.5,\"say \"\"hi\"\"\",true\n", i % 100, i));
    }
    eprintln!("csv bytes = {}", csv.len());
    let tbl = t("parse_csv 500k", || sqlkit::csvimport::parse_csv(&csv, ',').unwrap());
    let ty = t("infer_types", || sqlkit::csvimport::infer_types(&tbl));
    let _ = ty;
    t("detect_delimiter", || sqlkit::csvimport::detect_delimiter(&csv));
}

#[test]
#[ignore]
fn probe_more() {
    // 美元引用：pg_dump 风格，N 个函数体
    for n in [2_000usize, 8_000] {
        let mut dq = String::new();
        for i in 0..n {
            dq.push_str(&format!("CREATE FUNCTION f{i}() RETURNS int AS $$ BEGIN RETURN {i}; END $$ LANGUAGE plpgsql;\n"));
        }
        eprintln!("dollar script bytes = {} ({n} blocks)", dq.len());
        t(&format!("format dollar-quote {n} blocks"), || sqlkit::format::format(&dq));
        t(&format!("split dollar-quote {n} blocks"), || sqlkit::split::split(&dq));
    }
    // 超长 IN 列表
    let inlist = format!("select * from t where id in ({})", (0..100_000).map(|i| i.to_string()).collect::<Vec<_>>().join(","));
    t("format IN list 100k", || sqlkit::format::format(&inlist));
    // 数据比对：20 万行 × 6 列，改动 1%
    use sqlkit::datadiff::{compare, sync_sql, DataTable, SyncOpts};
    let cols: Vec<String> = ["id", "a", "b", "c", "d", "e"].iter().map(|s| s.to_string()).collect();
    let mk = |shift: i64| DataTable {
        columns: cols.clone(),
        rows: (0..200_000i64)
            .map(|i| vec![Lit::Int(i), Lit::Text(format!("n{i}")), Lit::Float(i as f64 + 0.5), Lit::Null, Lit::Text("x".into()), Lit::Int(if i % 100 == 0 { i + shift } else { i })])
            .collect(),
    };
    let (src, dst) = (mk(0), mk(1));
    let d = t("datadiff::compare 200k×6", || compare(&src, &dst, &["id".to_string()]).unwrap());
    eprintln!("changed={}", d.changed.len());
    t("datadiff::sync_sql", || sync_sql(Dialect::Postgres, "\"t\"", &d, SyncOpts::default()));
    // 其它
    let big = vec![0xABu8; 65536];
    t("hexview::dump 64KB", || sqlkit::hexview::dump(&big, 65536, 16));
    let cjk = "数据库管理器 db_boy 结果".repeat(200_000);
    t("display_width 5MB", || sqlkit::collayout::display_width(&cjk));
}

#[test]
#[ignore]
fn probe_schema() {
    use sqlkit::diff::{ColumnDef, ForeignKey, TableDef};
    let mk = |n: usize, shift: usize| -> Vec<TableDef> {
        (0..n)
            .map(|i| TableDef {
                name: format!("table_{}", i + shift),
                columns: (0..30).map(|c| ColumnDef { name: format!("col_{c}"), type_name: "int".into(), nullable: true, default: None, pk: c == 0, extra: None }).collect(),
                indexes: vec![],
                foreign_keys: vec![ForeignKey { columns: vec!["col_1".into()], ref_table: format!("table_{}", (i * 7 + 1) % n + shift), ref_columns: vec!["col_0".into()] }],
                native_ddl: None,
            })
            .collect()
    };
    for n in [1000usize, 3000, 6000] {
        let (a, b) = (mk(n, 0), mk(n, 10));
        let ch = t(&format!("diff {n} tables (10 differ)"), || sqlkit::diff::diff(&a, &b));
        eprintln!("changes={}", ch.len());
        t(&format!("er::layout {n} tables"), || sqlkit::er::layout(&a));
        t(&format!("inspect::dictionary_markdown {n} tables"), || sqlkit::inspect::dictionary_markdown("db", &a));
    }
    use sqlkit::datagen::{generate, GenColumn};
    let gc = |n: &str, ty: &str| GenColumn { name: n.into(), type_name: ty.into(), nullable: true, pk: false };
    let cols = vec![gc("id", "int"), gc("name", "varchar"), gc("city", "text"), gc("amount", "numeric"), gc("created_at", "timestamp"), gc("ok", "boolean")];
    let out = t("datagen 200k rows × 6 cols", || generate(Dialect::Postgres, "t", &cols, 200_000, 42, 0, 500));
    eprintln!("stmts={}", out.len());
}
