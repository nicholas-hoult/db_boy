//! 检视类工具：数据概要、数据字典、进程列表。全部只「生成」SQL / 文本，不执行。
//!
//! 为什么单独测：这些语句在不同方言下写法不同——PG 的 MIN/MAX 不支持 boolean/json，
//! UNION ALL 各分支类型必须一致（所以统一转文本），MySQL 的文本类型叫 CHAR 不叫 TEXT；
//! 终止会话是破坏性操作，ID 必须是整数、不能拼进任意字符串。

use crate::diff::TableDef;
use crate::Dialect;

fn cast_text(d: Dialect, expr: &str) -> String {
    format!("CAST({expr} AS {})", if d == Dialect::Mysql { "CHAR" } else { "TEXT" })
}

/// 不能直接 MIN/MAX/COUNT DISTINCT 的类型
fn opaque(type_name: &str) -> bool {
    let t = type_name.to_lowercase();
    ["bool", "json", "blob", "bytea", "binary", "xml", "array"].iter().any(|k| t.contains(k))
}

/// 数据概要：每列一行——总行数、非空数、空值数、去重数、最小值、最大值。
pub fn profile_sql(d: Dialect, table: &str, cols: &[(String, String)]) -> Option<String> {
    if cols.is_empty() {
        return None;
    }
    let t = d.quote_ident(table);
    let parts: Vec<String> = cols
        .iter()
        .map(|(name, ty)| {
            let q = d.quote_ident(name);
            let (distinct, min, max) = if opaque(ty) {
                (format!("COUNT(DISTINCT {})", cast_text(d, &q)), "NULL".to_string(), "NULL".to_string())
            } else {
                (format!("COUNT(DISTINCT {q})"), cast_text(d, &format!("MIN({q})")), cast_text(d, &format!("MAX({q})")))
            };
            format!(
                "SELECT '{}' AS column_name, COUNT(*) AS total_rows, COUNT({q}) AS non_null, COUNT(*) - COUNT({q}) AS nulls, {distinct} AS distinct_values, {min} AS min_value, {max} AS max_value FROM {t}",
                name.replace('\'', "''")
            )
        })
        .collect();
    Some(parts.join("\nUNION ALL\n"))
}

/// 数据字典的文案键（译文在 i18n 的 `dict.*`）；`dict.count` 里的 `{0}` 是表的数量。
pub const DICT_KEYS: [&str; 11] = ["dict.count", "dict.col_name", "dict.col_type", "dict.col_null", "dict.col_default", "dict.col_pk", "dict.yes", "dict.no", "dict.indexes", "dict.unique", "dict.fks"];

/// 默认（中文）文案；`dictionary_markdown` 用它，界面按语言传译文给 [`dictionary_markdown_with`]
fn dict_zh(key: &str) -> String {
    match key {
        "dict.count" => "共 {0} 张表。",
        "dict.col_name" => "列名",
        "dict.col_type" => "类型",
        "dict.col_null" => "可空",
        "dict.col_default" => "默认值",
        "dict.col_pk" => "主键",
        "dict.yes" => "是",
        "dict.no" => "否",
        "dict.indexes" => "索引：",
        "dict.unique" => "唯一",
        "dict.fks" => "外键：",
        _ => "",
    }
    .to_string()
}

/// 数据字典（Markdown）：每张表一节，列出列、类型、是否可空、默认值、主键，以及索引与外键。
pub fn dictionary_markdown(db: &str, tables: &[TableDef]) -> String {
    dictionary_markdown_with(db, tables, &dict_zh)
}

/// 同 [`dictionary_markdown`]，文案由 `tr` 按键给出（[`DICT_KEYS`]）。
/// 为什么要这一层：原来标题、表头、「是 / 否」写死中文，英文 / 日文界面导出的字典也是中文。
pub fn dictionary_markdown_with(db: &str, tables: &[TableDef], tr: &dyn Fn(&str) -> String) -> String {
    let cell = |s: &str| s.replace('|', "\\|").replace('\n', " ");
    let mut out = format!("# {}\n\n{}\n", cell(db), tr("dict.count").replace("{0}", &tables.len().to_string()));
    let (yes, no, unique) = (tr("dict.yes"), tr("dict.no"), tr("dict.unique"));
    for t in tables {
        out.push_str(&format!(
            "\n## {}\n\n| {} | {} | {} | {} | {} |\n|---|---|---|---|---|\n",
            cell(&t.name),
            cell(&tr("dict.col_name")),
            cell(&tr("dict.col_type")),
            cell(&tr("dict.col_null")),
            cell(&tr("dict.col_default")),
            cell(&tr("dict.col_pk"))
        ));
        for c in &t.columns {
            out.push_str(&format!("| {} | {} | {} | {} | {} |\n", cell(&c.name), cell(&c.type_name), if c.nullable { &yes } else { &no }, c.default.as_deref().map(&cell).unwrap_or_default(), if c.pk { "✓" } else { "" }));
        }
        if !t.indexes.is_empty() {
            out.push_str(&format!("\n{}\n\n", tr("dict.indexes")));
            for i in &t.indexes {
                let u = if i.unique { format!(" {unique}") } else { String::new() };
                out.push_str(&format!("- {}{u} ({})\n", cell(&i.name), i.columns.join(", ")));
            }
        }
        if !t.foreign_keys.is_empty() {
            out.push_str(&format!("\n{}\n\n", tr("dict.fks")));
            for f in &t.foreign_keys {
                out.push_str(&format!("- ({}) → {}({})\n", f.columns.join(", "), cell(&f.ref_table), f.ref_columns.join(", ")));
            }
        }
    }
    out
}

/// 进程/会话列表。SQLite、DuckDB 没有服务进程，返回 None。
pub fn process_list_sql(d: Dialect) -> Option<&'static str> {
    match d {
        Dialect::Postgres => Some("SELECT pid, usename AS user, datname AS database, state, now() - query_start AS running_for, wait_event, left(query, 200) AS query FROM pg_stat_activity WHERE pid <> pg_backend_pid() ORDER BY query_start NULLS LAST"),
        Dialect::Mysql => Some("SELECT ID AS id, USER AS user, HOST AS host, DB AS db, COMMAND AS command, TIME AS seconds, STATE AS state, LEFT(INFO, 200) AS query FROM information_schema.PROCESSLIST ORDER BY TIME DESC"),
        Dialect::Sqlite | Dialect::ClickHouse => None,
    }
}

/// 终止会话。`id` 必须是整数——不接受字符串，杜绝把别的东西拼进 KILL。
pub fn kill_sql(d: Dialect, id: i64) -> Option<String> {
    match d {
        Dialect::Postgres => Some(format!("SELECT pg_terminate_backend({id})")),
        Dialect::Mysql => Some(format!("KILL {id}")),
        Dialect::Sqlite | Dialect::ClickHouse => None,
    }
}

/// 结果列像不像「进程列表」（本程序生成的 PG / MySQL 进程列表）：返回会话号所在列的下标。
/// 条件：第一列叫 `pid` 或 `id`，并且有 `user` 和 `query` 列——避免把任何带 id 列的表当成可终止会话的列表。
pub fn process_id_column(columns: &[&str]) -> Option<usize> {
    let first = columns.first()?;
    let has = |name: &str| columns.iter().any(|c| c.eq_ignore_ascii_case(name));
    if (first.eq_ignore_ascii_case("pid") || first.eq_ignore_ascii_case("id")) && has("user") && has("query") {
        Some(0)
    } else {
        None
    }
}

/// 严格解析会话号：只接受正整数文本（前后空白除外），其余一律 None，杜绝把别的东西拼进 KILL。
pub fn parse_session_id(text: &str) -> Option<i64> {
    let t = text.trim();
    if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    t.parse::<i64>().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{ColumnDef, ForeignKey, IndexDef};

    fn cols() -> Vec<(String, String)> {
        vec![("id".into(), "integer".into()), ("meta".into(), "jsonb".into()), ("it's".into(), "text".into())]
    }

    #[test]
    fn profile_has_one_branch_per_column_and_casts_to_text() {
        let s = profile_sql(Dialect::Postgres, "orders", &cols()).unwrap();
        assert_eq!(s.matches("UNION ALL").count(), 2);
        assert!(s.contains(r#"CAST(MIN("id") AS TEXT)"#));
        assert!(s.contains(r#"FROM "orders""#));
    }

    #[test]
    fn profile_skips_min_max_for_types_that_do_not_support_them() {
        let s = profile_sql(Dialect::Postgres, "t", &cols()).unwrap();
        let meta = s.split("UNION ALL").find(|p| p.contains("'meta'")).unwrap();
        assert!(meta.contains("NULL AS min_value, NULL AS max_value"), "{meta}");
        assert!(meta.contains(r#"COUNT(DISTINCT CAST("meta" AS TEXT))"#), "{meta}");
    }

    #[test]
    fn profile_mysql_uses_char_and_backticks_and_escapes_labels() {
        let s = profile_sql(Dialect::Mysql, "t", &cols()).unwrap();
        assert!(s.contains("CAST(MIN(`id`) AS CHAR)"));
        assert!(s.contains("SELECT 'it''s' AS column_name"));
        assert!(profile_sql(Dialect::Mysql, "t", &[]).is_none());
    }

    #[test]
    fn dictionary_lists_columns_indexes_and_fks_and_escapes_pipes() {
        let t = TableDef {
            name: "o|rders".into(),
            columns: vec![ColumnDef { name: "id".into(), type_name: "integer".into(), nullable: false, default: None, pk: true, extra: None }, ColumnDef { name: "note".into(), type_name: "text".into(), nullable: true, default: Some("'a|b'".into()), pk: false, extra: None }],
            indexes: vec![IndexDef { name: "ix".into(), columns: vec!["note".into()], unique: true }],
            foreign_keys: vec![ForeignKey { columns: vec!["id".into()], ref_table: "users".into(), ref_columns: vec!["id".into()] }],
            native_ddl: None,
        };
        let md = dictionary_markdown("demo.db", &[t]);
        assert!(md.starts_with("# demo.db\n\n共 1 张表。"));
        assert!(md.contains("## o\\|rders"));
        assert!(md.contains("| id | integer | 否 |  | ✓ |"));
        assert!(md.contains("| note | text | 是 | 'a\\|b' |  |"));
        assert!(md.contains("- ix 唯一 (note)"));
        assert!(md.contains("- (id) → users(id)"));
    }

    #[test]
    fn dictionary_uses_the_given_labels() {
        let t = TableDef { name: "t".into(), columns: vec![ColumnDef { name: "a".into(), type_name: "int".into(), nullable: true, default: None, pk: false, extra: None }], indexes: vec![IndexDef { name: "ix".into(), columns: vec!["a".into()], unique: true }], foreign_keys: vec![], native_ddl: None };
        let en = |k: &str| match k {
            "dict.count" => "{0} tables.",
            "dict.col_name" => "Column",
            "dict.col_null" => "Nullable",
            "dict.yes" => "Yes",
            "dict.no" => "No",
            "dict.indexes" => "Indexes:",
            "dict.unique" => "unique",
            _ => "X",
        }
        .to_string();
        let md = dictionary_markdown_with("db", &[t], &en);
        assert!(md.starts_with("# db\n\n1 tables."), "{md}");
        assert!(md.contains("| Column | X | Nullable | X | X |"), "{md}");
        assert!(md.contains("| a | int | Yes |  |  |"), "{md}");
        assert!(md.contains("Indexes:") && md.contains("- ix unique (a)"), "{md}");
        // 不能残留中文默认文案
        assert!(!md.contains('是') && !md.contains("索引") && !md.contains('共'), "{md}");
    }

    #[test]
    fn every_dictionary_key_has_a_default() {
        for k in DICT_KEYS {
            assert!(!dict_zh(k).is_empty(), "{k}");
        }
    }

    #[test]
    fn process_list_and_kill_per_dialect() {
        assert!(process_list_sql(Dialect::Postgres).unwrap().contains("pg_stat_activity"));
        assert!(process_list_sql(Dialect::Mysql).unwrap().contains("PROCESSLIST"));
        assert!(process_list_sql(Dialect::Sqlite).is_none());
        assert_eq!(kill_sql(Dialect::Postgres, 42).unwrap(), "SELECT pg_terminate_backend(42)");
        assert_eq!(kill_sql(Dialect::Mysql, 7).unwrap(), "KILL 7");
        assert!(kill_sql(Dialect::Sqlite, 1).is_none());
    }

    #[test]
    fn process_list_columns_are_recognised() {
        let pg = ["pid", "user", "database", "state", "running_for", "wait_event", "query"];
        let my = ["id", "user", "host", "db", "command", "seconds", "state", "query"];
        assert_eq!(process_id_column(&pg), Some(0));
        assert_eq!(process_id_column(&my), Some(0));
        assert_eq!(process_id_column(&["PID", "USER", "QUERY"]), Some(0));
    }

    #[test]
    fn ordinary_tables_are_not_process_lists() {
        assert_eq!(process_id_column(&["id", "name", "email"]), None);
        assert_eq!(process_id_column(&["id", "user", "note"]), None); // 缺 query
        assert_eq!(process_id_column(&["user", "id", "query"]), None); // 第一列不是 id/pid
        assert_eq!(process_id_column(&[]), None);
    }

    #[test]
    fn session_id_is_strict() {
        assert_eq!(parse_session_id("42"), Some(42));
        assert_eq!(parse_session_id(" 7 "), Some(7));
        for bad in ["", "0", "-1", "1; drop table t", "1 OR 1=1", "4.2", "0x10", "٣", "99999999999999999999", "NULL"] {
            assert_eq!(parse_session_id(bad), None, "{bad:?} 不该被接受");
        }
    }
}
