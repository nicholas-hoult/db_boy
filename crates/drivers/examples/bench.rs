//! 数据层基准：SQLite 流式读 N 行进 ResultBuffer 的耗时与内存。
//! `cargo run --release -p drivers --example bench -- 1000000`
use core_db::{Driver, ExecEvent, ResultBuffer};
use std::time::Instant;

fn rss_mb() -> f64 {
    let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().unwrap_or(0.0) / 1024.0
}

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let mut d = drivers::sqlite::SqliteDriver::open(":memory:").unwrap();
    let before = rss_mb();
    let sql = format!("with recursive c(x) as (select 1 union all select x+1 from c where x<{n}) select x, 'Customer ' || x, x*1.5, case when x%7=0 then null else 'note '||x end, '2026-11-12' from c");
    let t = Instant::now();
    let mut buf = ResultBuffer::new(usize::MAX);
    let mut first = None;
    d.execute(&sql, &mut |e| {
        if let ExecEvent::Rows(r) = e {
            if first.is_none() {
                first = Some(t.elapsed());
            }
            buf.push_rows(r);
        }
        true
    })
    .unwrap();
    let total = t.elapsed();
    // 随机读取 100 万次，模拟滚动
    let r = Instant::now();
    let mut acc = 0usize;
    for i in 0..1_000_000usize {
        if let Some(row) = buf.row((i * 7919) % buf.len()) {
            acc += row.len();
        }
    }
    println!("rows={} first_batch={:?} total={:?} ({:.0} 行/秒)", buf.len(), first.unwrap(), total, buf.len() as f64 / total.as_secs_f64());
    println!("random_access_1M={:?} (acc={acc})", r.elapsed());
    println!("rss_before={:.0}MB rss_after={:.0}MB (缓冲约 {:.0}MB)", before, rss_mb(), rss_mb() - before);
}
