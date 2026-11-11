use std::sync::Arc;

/// 单元格值。文本用 `Arc<str>`，网格克隆/缓存不复制字节。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(Arc<str>),
    Bytes(Arc<[u8]>),
    /// JSON 以文本保存，展示层按需高亮
    Json(Arc<str>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// 网格里显示的单行文本（不含 NULL 样式，由界面处理）。
    pub fn display(&self) -> String {
        match self {
            Value::Null => "NULL".into(),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Text(s) | Value::Json(s) => s.to_string(),
            Value::Bytes(b) => {
                let mut s = String::from("0x");
                for x in b.iter().take(32) {
                    s.push_str(&format!("{x:02x}"));
                }
                if b.len() > 32 {
                    s.push_str(&format!("… ({} B)", b.len()));
                }
                s
            }
        }
    }

    /// 导出 CSV 用的原始文本；NULL 为空串。
    pub fn to_plain(&self) -> String {
        if self.is_null() { String::new() } else { self.display() }
    }
}

impl Value {
    /// 作为 WHERE 条件里的字面量；二进制值不支持（返回 None，调用方应禁止编辑）。
    pub fn to_lit(&self) -> Option<sqlkit::dml::Lit> {
        use sqlkit::dml::Lit;
        Some(match self {
            Value::Null => Lit::Null,
            Value::Bool(b) => Lit::Bool(*b),
            Value::Int(i) => Lit::Int(*i),
            Value::Float(f) => Lit::Float(*f),
            Value::Text(s) | Value::Json(s) => Lit::Text(s.to_string()),
            Value::Bytes(_) => return None,
        })
    }

    /// 用户在详情里输入了一段文字：按原值的类型解释它，解释不了就当文本（让数据库去报错，而不是我们悄悄改值）。
    pub fn lit_like(&self, text: &str) -> sqlkit::dml::Lit {
        use sqlkit::dml::Lit;
        let t = text.trim();
        match self {
            Value::Int(_) => t.parse::<i64>().map(Lit::Int).unwrap_or_else(|_| Lit::Text(text.to_string())),
            Value::Float(_) => t.parse::<f64>().ok().filter(|f| f.is_finite()).map(Lit::Float).unwrap_or_else(|| Lit::Text(text.to_string())),
            Value::Bool(_) => match t.to_ascii_lowercase().as_str() {
                "true" | "t" | "1" => Lit::Bool(true),
                "false" | "f" | "0" => Lit::Bool(false),
                _ => Lit::Text(text.to_string()),
            },
            _ => Lit::Text(text.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlkit::dml::Lit;

    /// 为什么测：详情里编辑后生成 UPDATE，类型解释错了会把数字列写成字符串，或悄悄改掉用户输入。
    #[test]
    fn user_text_is_interpreted_by_the_original_type() {
        assert_eq!(Value::Int(1).lit_like(" 42 "), Lit::Int(42));
        assert_eq!(Value::Float(1.0).lit_like("2.5"), Lit::Float(2.5));
        assert_eq!(Value::Bool(false).lit_like("TRUE"), Lit::Bool(true));
        assert_eq!(Value::Bool(true).lit_like("0"), Lit::Bool(false));
        assert_eq!(Value::Text("a".into()).lit_like(" keep spaces "), Lit::Text(" keep spaces ".into()));
        assert_eq!(Value::Null.lit_like("x"), Lit::Text("x".into()));
    }

    #[test]
    fn unparsable_input_stays_text_instead_of_being_rewritten() {
        assert_eq!(Value::Int(1).lit_like("12abc"), Lit::Text("12abc".into()));
        assert_eq!(Value::Float(1.0).lit_like("NaN"), Lit::Text("NaN".into()));
    }

    #[test]
    fn binary_values_cannot_be_used_as_keys() {
        assert!(Value::Bytes(vec![1u8].into()).to_lit().is_none());
        assert_eq!(Value::Null.to_lit(), Some(Lit::Null));
        assert_eq!(Value::Json("{}".into()).to_lit(), Some(Lit::Text("{}".into())));
    }
}
