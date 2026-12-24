//! AI 生成 SQL 的纯逻辑部分：提示词构建、响应解析、从回复里提取 SQL。网络请求不在这里。
//!
//! 为什么单独测：提示词决定模型能不能写出对得上库结构的 SQL；提取错了会把解释文字当 SQL 执行，
//! 或者把 ```sql 围栏符号一起塞进编辑器。**AI 生成的 SQL 只放进编辑器，从不自动执行**——
//! 执行前仍要过访问模式与破坏性确认。

use crate::Dialect;
use serde_json::{Value as J, json};

/// 最多放进提示词的表数 / 每表的列数；库很大时截断，避免超出模型上下文
pub const MAX_TABLES: usize = 60;
pub const MAX_COLUMNS: usize = 40;

fn dialect_name(d: Dialect) -> &'static str {
    match d {
        Dialect::Sqlite => "SQLite",
        Dialect::Postgres => "PostgreSQL",
        Dialect::Mysql => "MySQL",
        Dialect::ClickHouse => "ClickHouse",
    }
}

/// `schema`: (表名, 列名列表)。返回 chat messages。
pub fn build_messages(d: Dialect, schema: &[(String, Vec<String>)], question: &str, readonly: bool) -> Vec<J> {
    let mut desc = String::new();
    for (t, cols) in schema.iter().take(MAX_TABLES) {
        let shown: Vec<&str> = cols.iter().take(MAX_COLUMNS).map(String::as_str).collect();
        let more = if cols.len() > MAX_COLUMNS { format!(", … (+{})", cols.len() - MAX_COLUMNS) } else { String::new() };
        desc.push_str(&format!("- {t}({}{more})\n", shown.join(", ")));
    }
    if schema.len() > MAX_TABLES {
        desc.push_str(&format!("- … 另有 {} 张表\n", schema.len() - MAX_TABLES));
    }
    let mut system = format!("你是 {} 专家。根据用户的需求和下面的表结构，只输出一条可直接执行的 SQL，放在 ```sql 代码块里，不要解释。只使用下面出现过的表和列。", dialect_name(d));
    if readonly {
        system.push_str("该连接是只读的：只能写 SELECT 查询。");
    }
    vec![json!({"role": "system", "content": system}), json!({"role": "user", "content": format!("表结构：\n{desc}\n需求：{question}")})]
}

pub fn request_body(model: &str, messages: Vec<J>) -> J {
    json!({"model": model, "messages": messages, "temperature": 0.1})
}

/// 解析 OpenAI 兼容响应里的文本；错误响应带上服务端的 message。
pub fn parse_response(body: &str) -> Result<String, String> {
    let v: J = serde_json::from_str(body).map_err(|e| format!("响应不是合法 JSON：{e}"))?;
    if let Some(msg) = v.pointer("/error/message").and_then(|m| m.as_str()) {
        return Err(msg.to_string());
    }
    v.pointer("/choices/0/message/content").and_then(|c| c.as_str()).map(str::to_string).ok_or_else(|| "响应里没有 choices[0].message.content".to_string())
}

/// 从模型回复里取出 SQL：优先 ```sql 围栏，其次任意围栏，最后整段文字。
pub fn extract_sql(reply: &str) -> String {
    let fence = |lang_required: bool| -> Option<String> {
        let mut rest = reply;
        while let Some(start) = rest.find("```") {
            let after = &rest[start + 3..];
            let (head, body) = after.split_once('\n')?;
            let end = body.find("```")?;
            let lang = head.trim().to_ascii_lowercase();
            if !lang_required || lang == "sql" {
                return Some(body[..end].trim().to_string());
            }
            rest = &body[end + 3..];
        }
        None
    };
    fence(true).or_else(|| fence(false)).unwrap_or_else(|| reply.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Vec<(String, Vec<String>)> {
        vec![("orders".into(), vec!["id".into(), "amount".into()]), ("customers".into(), vec!["id".into(), "name".into()])]
    }

    #[test]
    fn prompt_names_the_dialect_schema_and_question() {
        let m = build_messages(Dialect::Postgres, &schema(), "上个月的订单总额", false);
        assert_eq!(m.len(), 2);
        let sys = m[0]["content"].as_str().unwrap();
        let user = m[1]["content"].as_str().unwrap();
        assert!(sys.contains("PostgreSQL") && sys.contains("```sql"));
        assert!(!sys.contains("只读"));
        assert!(user.contains("- orders(id, amount)") && user.contains("- customers(id, name)"));
        assert!(user.contains("上个月的订单总额"));
    }

    #[test]
    fn read_only_connections_tell_the_model_to_only_select() {
        let m = build_messages(Dialect::Mysql, &schema(), "x", true);
        assert!(m[0]["content"].as_str().unwrap().contains("只读"));
    }

    #[test]
    fn big_schemas_are_truncated_so_the_prompt_stays_bounded() {
        let tables: Vec<(String, Vec<String>)> = (0..200).map(|i| (format!("t{i}"), (0..100).map(|c| format!("c{c}")).collect())).collect();
        let user = build_messages(Dialect::Sqlite, &tables, "q", false)[1]["content"].as_str().unwrap().to_string();
        assert!(user.contains("t59(") && !user.contains("t60("));
        assert!(user.contains("另有 140 张表"));
        assert!(user.contains("c39") && !user.contains("c40,") && user.contains("(+60)"));
    }

    #[test]
    fn sql_is_extracted_from_fences_even_with_chatter() {
        assert_eq!(extract_sql("好的：\n```sql\nSELECT 1;\n```\n希望有帮助"), "SELECT 1;");
        assert_eq!(extract_sql("```SQL\nselect 2\n```"), "select 2");
        // 先出现非 sql 围栏时，仍取 sql 围栏
        assert_eq!(extract_sql("```json\n{}\n```\n```sql\nselect 3\n```"), "select 3");
        // 只有无语言围栏
        assert_eq!(extract_sql("```\nselect 4\n```"), "select 4");
        // 没有围栏：整段当 SQL（去首尾空白）
        assert_eq!(extract_sql("  select 5  \n"), "select 5");
        // 围栏没闭合：不丢内容
        assert_eq!(extract_sql("```sql\nselect 6"), "```sql\nselect 6");
    }

    #[test]
    fn multi_line_sql_keeps_its_formatting() {
        assert_eq!(extract_sql("```sql\nSELECT a,\n  b\nFROM t\n```"), "SELECT a,\n  b\nFROM t");
    }

    #[test]
    fn response_parsing_covers_success_and_server_errors() {
        assert_eq!(parse_response(r#"{"choices":[{"message":{"role":"assistant","content":"hi"}}]}"#).unwrap(), "hi");
        assert_eq!(parse_response(r#"{"error":{"message":"Invalid API key","type":"auth"}}"#).unwrap_err(), "Invalid API key");
        assert!(parse_response(r#"{"choices":[]}"#).is_err());
        assert!(parse_response("<html>502</html>").is_err());
    }

    #[test]
    fn request_body_shape() {
        let b = request_body("gpt-x", build_messages(Dialect::Sqlite, &schema(), "q", false));
        assert_eq!(b["model"], "gpt-x");
        assert!(b["messages"].as_array().unwrap().len() == 2);
        assert!(b["temperature"].as_f64().unwrap() < 0.5, "生成 SQL 要稳定，不要发散");
    }
}
