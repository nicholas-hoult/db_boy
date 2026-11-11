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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
}
