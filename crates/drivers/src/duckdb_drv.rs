//! DuckDB 驱动（bundled）。可打开 .duckdb 文件或内存库，并直接用 `read_csv_auto` / `read_parquet` / `read_json_auto` 查询本地文件。
//! 取消：`interrupt_handle`。

use core_db::{CancelHandle, Column, Driver, ExecEvent, ExecSummary, SchemaKind, SchemaNode, SchemaPath, Value};
use duckdb::types::{TimeUnit, ValueRef};
use duckdb::Connection;
use sqlkit::Dialect;
use std::sync::Arc;

const BATCH: usize = 2000;

pub struct DuckDbDriver {
    conn: Connection,
}

impl DuckDbDriver {
    pub fn open(path: &str) -> Result<Self, String> {
        let conn = if path.is_empty() || path == ":memory:" { Connection::open_in_memory() } else { Connection::open(path) }.map_err(|e| e.to_string())?;
        Ok(Self { conn })
    }
}

/// 自 1970-01-01 起的天数 → (年, 月, 日)。Howard Hinnant 的 civil_from_days 算法，对负数（1970 年之前）同样正确。
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn format_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn per_second(u: &TimeUnit) -> i64 {
    match u {
        TimeUnit::Second => 1,
        TimeUnit::Millisecond => 1_000,
        TimeUnit::Microsecond => 1_000_000,
        TimeUnit::Nanosecond => 1_000_000_000,
    }
}

pub fn format_time_of_day(unit: &TimeUnit, v: i64) -> String {
    let ps = per_second(unit);
    let secs = v.div_euclid(ps);
    let frac = v.rem_euclid(ps);
    let base = format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60);
    if frac == 0 { base } else { format!("{base}.{}", format!("{frac:0width$}", width = ps.ilog10() as usize).trim_end_matches('0')) }
}

pub fn format_timestamp(unit: &TimeUnit, v: i64) -> String {
    let ps = per_second(unit);
    let secs = v.div_euclid(ps);
    let frac = v.rem_euclid(ps);
    let day = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let t = format_time_of_day(&TimeUnit::Second, tod);
    let date = format_date(day);
    if frac == 0 { format!("{date} {t}") } else { format!("{date} {t}.{}", format!("{frac:0width$}", width = ps.ilog10() as usize).trim_end_matches('0')) }
}

/// Arrow 内部类型名 → 用户熟悉的 SQL 类型名（`Utf8` → varchar，`Int64` → bigint，`Date32` → date …）
pub fn friendly_type(arrow: &str) -> String {
    let a = arrow.trim();
    let t = match a {
        "Utf8" | "LargeUtf8" | "Utf8View" => "varchar",
        "Int8" => "tinyint",
        "Int16" => "smallint",
        "Int32" => "integer",
        "Int64" => "bigint",
        "UInt8" => "utinyint",
        "UInt16" => "usmallint",
        "UInt32" => "uinteger",
        "UInt64" => "ubigint",
        "Float16" | "Float32" => "float",
        "Float64" => "double",
        "Boolean" => "boolean",
        "Date32" | "Date64" => "date",
        "Binary" | "LargeBinary" | "FixedSizeBinary" => "blob",
        "Null" => "null",
        _ if a.starts_with("Timestamp") => "timestamp",
        _ if a.starts_with("Time") => "time",
        _ if a.starts_with("Interval") => "interval",
        _ if a.starts_with("Decimal") => {
            // Decimal128(18, 3) → decimal(18,3)
            let inner = a.split_once('(').and_then(|(_, r)| r.strip_suffix(')')).unwrap_or("").replace(' ', "");
            return if inner.is_empty() { "decimal".into() } else { format!("decimal({inner})") };
        }
        _ if a.starts_with("List") || a.starts_with("LargeList") || a.starts_with("FixedSizeList") => "list",
        _ if a.starts_with("Struct") => "struct",
        _ if a.starts_with("Map") => "map",
        _ => return a.to_ascii_lowercase(),
    };
    t.to_string()
}

pub fn to_value(v: ValueRef) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Boolean(b) => Value::Bool(b),
        ValueRef::TinyInt(i) => Value::Int(i as i64),
        ValueRef::SmallInt(i) => Value::Int(i as i64),
        ValueRef::Int(i) => Value::Int(i as i64),
        ValueRef::BigInt(i) => Value::Int(i),
        ValueRef::UTinyInt(i) => Value::Int(i as i64),
        ValueRef::USmallInt(i) => Value::Int(i as i64),
        ValueRef::UInt(i) => Value::Int(i as i64),
        ValueRef::UBigInt(i) => i64::try_from(i).map(Value::Int).unwrap_or_else(|_| Value::Text(i.to_string().into())),
        ValueRef::HugeInt(i) => i64::try_from(i).map(Value::Int).unwrap_or_else(|_| Value::Text(i.to_string().into())),
        ValueRef::UHugeInt(i) => i64::try_from(i).map(Value::Int).unwrap_or_else(|_| Value::Text(i.to_string().into())),
        ValueRef::Float(f) => Value::Float(f as f64),
        ValueRef::Double(f) => Value::Float(f),
        ValueRef::Decimal(d) => Value::Text(d.to_string().into()),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).as_ref().into()),
        ValueRef::Blob(b) => Value::Bytes(Arc::from(b)),
        ValueRef::Date32(d) => Value::Text(format_date(d as i64).into()),
        ValueRef::Timestamp(u, v) => Value::Text(format_timestamp(&u, v).into()),
        ValueRef::Time64(u, v) => Value::Text(format_time_of_day(&u, v).into()),
        // 列表 / 结构 / 映射等嵌套类型：用其调试文本展示（只读展示，不用于回写）
        other => Value::Json(format!("{:?}", other.to_owned()).into()),
    }
}

impl Driver for DuckDbDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Postgres
    }

    fn ping(&mut self) -> Result<(), String> {
        self.conn.query_row("select 1", [], |_| Ok(())).map_err(|e| e.to_string())
    }

    fn schema(&mut self, path: &SchemaPath) -> Result<Vec<SchemaNode>, String> {
        let esc = |s: &str| s.replace('\'', "''");
        let q = |sql: String, f: &dyn Fn(&duckdb::Row) -> duckdb::Result<SchemaNode>| -> Result<Vec<SchemaNode>, String> {
            let mut st = self.conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| f(r)).map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
        };
        match path.len() {
            0 => q("select schema_name from information_schema.schemata where catalog_name not in ('system','temp') and schema_name <> 'information_schema' order by 1".into(), &|r| Ok(SchemaNode::new(SchemaKind::Schema, r.get::<_, String>(0)?))),
            1 => q(
                format!("select table_name, table_type from information_schema.tables where table_schema = '{}' order by table_type, table_name", esc(&path[0])),
                &|r| Ok(SchemaNode::new(if r.get::<_, String>(1)? == "VIEW" { SchemaKind::View } else { SchemaKind::Table }, r.get::<_, String>(0)?)),
            ),
            _ => q(format!("select column_name, data_type from information_schema.columns where table_schema = '{}' and table_name = '{}' order by ordinal_position", esc(&path[0]), esc(&path[1])), &|r| {
                let mut n = SchemaNode::new(SchemaKind::Column, r.get::<_, String>(0)?);
                n.detail = r.get::<_, String>(1)?;
                Ok(n)
            }),
        }
    }

    fn execute(&mut self, sql: &str, sink: &mut dyn FnMut(ExecEvent) -> bool) -> Result<ExecSummary, String> {
        let mut stmt = self.conn.prepare(sql).map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut sum = ExecSummary::default();
        // 类型就是 NULL 的列（如 `select null`）：duckdb 库读取它会 panic，这里直接当 NULL，不去读
        let mut null_cols: Vec<bool> = vec![];
        let (ncols, cols): (usize, Vec<Column>) = match rows.as_ref() {
            Some(s) => {
                let n = s.column_count();
                null_cols = (0..n).map(|i| matches!(s.column_type(i), duckdb::arrow::datatypes::DataType::Null)).collect();
                (n, (0..n).map(|i| Column { name: s.column_name(i).map(|x| x.to_string()).unwrap_or_default(), type_name: friendly_type(&format!("{:?}", s.column_type(i))) }).collect())
            }
            None => (0, vec![]),
        };
        if ncols == 0 {
            return Ok(sum);
        }
        if !sink(ExecEvent::Columns(cols)) {
            sum.cancelled = true;
            return Ok(sum);
        }
        let mut batch = Vec::with_capacity(BATCH);
        loop {
            match rows.next() {
                Ok(Some(r)) => {
                    batch.push((0..ncols).map(|i| if null_cols[i] { Value::Null } else { r.get_ref(i).map(to_value).unwrap_or(Value::Null) }).collect());
                    sum.rows_returned += 1;
                    if batch.len() >= BATCH && !sink(ExecEvent::Rows(std::mem::take(&mut batch))) {
                        sum.cancelled = true;
                        return Ok(sum);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let msg = e.to_string();
                    if msg.to_ascii_lowercase().contains("interrupt") {
                        sum.cancelled = true;
                        break;
                    }
                    return Err(msg);
                }
            }
        }
        if !batch.is_empty() {
            sink(ExecEvent::Rows(batch));
        }
        Ok(sum)
    }

    fn cancel_handle(&self) -> CancelHandle {
        let h = self.conn.interrupt_handle();
        Arc::new(move || h.interrupt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 为什么测：DuckDB 的日期/时间是原始整数。算错一天，所有日期列都会错位，而且肉眼很难发现。
    #[test]
    fn civil_dates_including_before_1970_and_leap_days() {
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(-1), "1969-12-31");
        assert_eq!(format_date(19_723), "2024-01-01");
        assert_eq!(format_date(19_782), "2024-02-29");
        assert_eq!(format_date(11_016), "2000-02-29");
        assert_eq!(format_date(-719_162), "0001-01-01");
        assert_eq!(format_date(2_932_896), "9999-12-31");
    }

    #[test]
    fn arrow_types_get_sql_names() {
        for (a, b) in [("Utf8", "varchar"), ("Int64", "bigint"), ("Int32", "integer"), ("UInt8", "utinyint"), ("Float64", "double"), ("Date32", "date"), ("Boolean", "boolean"), ("Binary", "blob"), ("Null", "null")] {
            assert_eq!(friendly_type(a), b);
        }
        assert_eq!(friendly_type("Timestamp(Microsecond, None)"), "timestamp");
        assert_eq!(friendly_type("Decimal128(18, 3)"), "decimal(18,3)");
        assert_eq!(friendly_type("List(Field { name: \"item\" })"), "list");
        assert_eq!(friendly_type("SomethingNew"), "somethingnew", "不认识的类型原样小写，不要吞掉");
    }

    #[test]
    fn timestamps_and_times_with_fractions() {
        assert_eq!(format_timestamp(&TimeUnit::Microsecond, 1_700_000_000_000_000), "2023-11-14 22:13:20");
        assert_eq!(format_timestamp(&TimeUnit::Microsecond, 1_700_000_000_500_000), "2023-11-14 22:13:20.5");
        assert_eq!(format_timestamp(&TimeUnit::Second, 0), "1970-01-01 00:00:00");
        assert_eq!(format_timestamp(&TimeUnit::Millisecond, -1), "1969-12-31 23:59:59.999");
        assert_eq!(format_time_of_day(&TimeUnit::Microsecond, 3_661_000_001), "01:01:01.000001");
    }

    #[test]
    fn queries_stream_types_and_files() {
        let mut d = DuckDbDriver::open(":memory:").unwrap();
        let run = |d: &mut DuckDbDriver, sql: &str| -> (Vec<Column>, Vec<Vec<Value>>) {
            let (mut c, mut r) = (vec![], vec![]);
            d.execute(sql, &mut |e| {
                match e {
                    ExecEvent::Columns(x) => c = x,
                    ExecEvent::Rows(x) => r.extend(x),
                }
                true
            })
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
            (c, r)
        };
        let (cols, rows) = run(&mut d, "select 1 as i, 2.5::double as f, 'x' as t, null as n, true as b, date '2024-02-29' as d, timestamp '2023-11-14 22:13:20' as ts, 170141183460469231731687303715884105727::hugeint as huge");
        assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["i", "f", "t", "n", "b", "d", "ts", "huge"]);
        assert_eq!(rows[0][0], Value::Int(1));
        assert_eq!(rows[0][1], Value::Float(2.5));
        assert_eq!(rows[0][3], Value::Null);
        assert_eq!(rows[0][4], Value::Bool(true));
        assert_eq!(rows[0][5], Value::Text("2024-02-29".into()));
        assert_eq!(rows[0][6], Value::Text("2023-11-14 22:13:20".into()));
        assert_eq!(rows[0][7], Value::Text("170141183460469231731687303715884105727".into()), "超出 i64 的整数保持文本");
        // 直接查询本地 CSV 文件（拖文件进来的核心用法）
        let p = std::env::temp_dir().join(format!("dbboy-duck-{}.csv", std::process::id()));
        std::fs::write(&p, "id,name\n1,Ada\n2,\"Lin, Bo\"\n").unwrap();
        let q = sqlkit::filequery::file_query(p.to_str().unwrap()).unwrap();
        let (cols, rows) = run(&mut d, &q);
        assert_eq!(cols.len(), 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1][1], Value::Text("Lin, Bo".into()));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn schema_lists_tables_and_columns_and_errors_are_returned() {
        let mut d = DuckDbDriver::open(":memory:").unwrap();
        d.execute("create table t(id integer primary key, name varchar)", &mut |_| true).unwrap();
        let schemas = d.schema(&vec![]).unwrap();
        assert!(schemas.iter().any(|s| s.name == "main"));
        let tables = d.schema(&vec!["main".into()]).unwrap();
        assert_eq!(tables[0].name, "t");
        let cols = d.schema(&vec!["main".into(), "t".into()]).unwrap();
        assert_eq!(cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "name"]);
        assert!(d.execute("selec 1", &mut |_| true).is_err());
    }

    #[test]
    fn sink_false_stops_early() {
        let mut d = DuckDbDriver::open(":memory:").unwrap();
        let s = d.execute("select * from range(100000)", &mut |e| !matches!(e, ExecEvent::Rows(_))).unwrap();
        assert!(s.cancelled && s.rows_returned < 100_000);
    }
}
