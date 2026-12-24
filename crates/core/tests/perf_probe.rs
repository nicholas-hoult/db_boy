//! 性能探针（12-15 会话循环）：大库（几千张表）连接后装配表结构要多久。
//! 默认忽略；`cargo test --release -p core_db --test perf_probe -- --ignored --nocapture`
use core_db::tabledef::{assemble, RawCol, RawFk, RawIdx};
use std::time::Instant;

#[test]
#[ignore]
fn assemble_many_tables() {
    for tables in [1000usize, 3000, 6000] {
        let names: Vec<String> = (0..tables).map(|i| format!("table_{i}")).collect();
        let mut cols = vec![];
        let mut idxs = vec![];
        let mut fks = vec![];
        for t in &names {
            for c in 0..30 {
                cols.push(RawCol { table: t.clone(), name: format!("col_{c}"), type_name: "int".into(), nullable: true, default: None, pk: c == 0, extra: None });
            }
            for k in 0..2 {
                for c in 0..2 {
                    idxs.push(RawIdx { table: t.clone(), index: format!("idx_{k}"), column: format!("col_{c}"), unique: false });
                }
            }
            fks.push(RawFk { table: t.clone(), constraint: "fk".into(), column: "col_1".into(), ref_table: "table_0".into(), ref_column: "col_0".into() });
        }
        let n = cols.len();
        let s = Instant::now();
        let defs = assemble(&names, cols, idxs, fks);
        eprintln!("PERF assemble {tables} tables / {n} cols: {:.1} ms (defs={})", s.elapsed().as_secs_f64() * 1000.0, defs.len());
    }
}
