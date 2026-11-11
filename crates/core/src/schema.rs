/// Schema 树节点类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaKind {
    Database,
    Schema,
    Table,
    View,
    Column,
    Index,
    ForeignKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaNode {
    pub kind: SchemaKind,
    pub name: String,
    /// 附加信息：列类型、索引列、外键目标…
    pub detail: String,
    /// 是否可继续展开（懒加载）
    pub expandable: bool,
    /// 列专用：是否主键
    pub primary_key: bool,
}

impl SchemaNode {
    pub fn new(kind: SchemaKind, name: impl Into<String>) -> Self {
        let expandable = matches!(kind, SchemaKind::Database | SchemaKind::Schema | SchemaKind::Table | SchemaKind::View);
        Self { kind, name: name.into(), detail: String::new(), expandable, primary_key: false }
    }
}

/// 从根到目标节点的名字路径，如 ["main", "users"]。空路径 = 根。
pub type SchemaPath = Vec<String>;
