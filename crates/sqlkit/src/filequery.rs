//! 把本地数据文件变成 DuckDB 的查询语句（`read_csv_auto` / `read_parquet` / `read_json_auto`）。
//!
//! 为什么单独测：路径里的单引号没转义会让语句断掉甚至被注入；扩展名映射错了会用 CSV 读 Parquet 得到乱码。

/// 返回 `SELECT * FROM <reader>('<path>') LIMIT 1000`；不认识的扩展名返回 None。
pub fn file_query(path: &str) -> Option<String> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    let reader = match ext.as_str() {
        "csv" | "tsv" | "txt" | "gz" if ext != "gz" || path.to_ascii_lowercase().ends_with(".csv.gz") => "read_csv_auto",
        "parquet" | "pq" => "read_parquet",
        "json" | "jsonl" | "ndjson" => "read_json_auto",
        _ => return None,
    };
    Some(format!("SELECT * FROM {reader}('{}') LIMIT 1000", path.replace('\'', "''")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_reader_by_extension_case_insensitively() {
        assert_eq!(file_query("/data/a.csv").unwrap(), "SELECT * FROM read_csv_auto('/data/a.csv') LIMIT 1000");
        assert!(file_query("/d/a.TSV").unwrap().contains("read_csv_auto"));
        assert!(file_query("/d/a.parquet").unwrap().contains("read_parquet"));
        assert!(file_query("/d/a.PQ").unwrap().contains("read_parquet"));
        assert!(file_query("/d/a.jsonl").unwrap().contains("read_json_auto"));
        assert!(file_query("/d/a.csv.gz").unwrap().contains("read_csv_auto"));
    }

    #[test]
    fn unknown_extensions_are_rejected() {
        assert_eq!(file_query("/d/a.xlsx"), None);
        assert_eq!(file_query("/d/archive.gz"), None, "只有 .csv.gz 才按 CSV 读");
        assert_eq!(file_query("/d/noext"), None);
    }

    #[test]
    fn single_quotes_in_paths_are_escaped() {
        let q = file_query("/Users/o'brien/data.csv").unwrap();
        assert!(q.contains("'/Users/o''brien/data.csv'"), "{q}");
    }
}
