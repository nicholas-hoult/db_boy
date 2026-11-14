//! 测试数据生成器：按列类型/列名生成 INSERT，给空表灌数据、造演示数据用。
//!
//! 为什么单独测：生成的是要在用户库里执行的语句。给自增主键硬塞值会撞已有数据；
//! 字符串里的单引号没转义会让整批失败；NOT NULL 列出现 NULL 会让整批回滚；
//! 同一个种子必须生成同样的数据（便于复现问题）。

use crate::Dialect;

#[derive(Debug, Clone)]
pub struct GenColumn {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub pk: bool,
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*：够用、可复现、无依赖
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

const NAMES: &[&str] = &["Alice", "Bob", "Carol", "Dave", "Eve", "Frank", "Grace", "O'Brien", "Heidi", "Ivan", "Judy", "Mallory"];
const CITIES: &[&str] = &["Shanghai", "Tokyo", "Berlin", "New York", "Madrid", "Paris", "Sydney", "Toronto"];
const WORDS: &[&str] = &["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet"];

fn esc(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[derive(PartialEq)]
enum Kind {
    Int,
    Float,
    Bool,
    Date,
    Timestamp,
    Uuid,
    Json,
    Text,
}

fn kind_of(type_name: &str) -> Kind {
    let t = type_name.to_lowercase();
    if t.contains("bool") {
        Kind::Bool
    } else if t.contains("uuid") {
        Kind::Uuid
    } else if t.contains("json") {
        Kind::Json
    } else if t.contains("timestamp") || t.contains("datetime") {
        Kind::Timestamp
    } else if t.contains("date") {
        Kind::Date
    } else if t.contains("int") || t.contains("serial") {
        Kind::Int
    } else if ["real", "float", "double", "numeric", "decimal", "money"].iter().any(|k| t.contains(k)) {
        Kind::Float
    } else {
        Kind::Text
    }
}

/// 自增主键（整数主键）不生成，交给数据库分配，避免与已有行冲突。
fn skipped(c: &GenColumn) -> bool {
    c.pk && kind_of(&c.type_name) == Kind::Int
}

fn value(d: Dialect, c: &GenColumn, n: u64, rng: &mut Rng) -> String {
    let name = c.name.to_lowercase();
    match kind_of(&c.type_name) {
        Kind::Int => (rng.below(10_000) as i64).to_string(),
        Kind::Float => format!("{}.{:02}", rng.below(1000), rng.below(100)),
        Kind::Bool => match (d, rng.below(2)) {
            (Dialect::Postgres, 0) => "false".into(),
            (Dialect::Postgres, _) => "true".into(),
            (_, v) => v.to_string(),
        },
        Kind::Date => esc(&format!("2024-{:02}-{:02}", 1 + rng.below(12), 1 + rng.below(28))),
        Kind::Timestamp => esc(&format!("2024-{:02}-{:02} {:02}:{:02}:{:02}", 1 + rng.below(12), 1 + rng.below(28), rng.below(24), rng.below(60), rng.below(60))),
        Kind::Uuid => {
            let (a, b) = (rng.next(), rng.next());
            esc(&format!("{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}", (a >> 32) as u32, (a >> 16) as u16, a & 0xfff, (b >> 52) & 0xfff, b & 0xffff_ffff_ffff))
        }
        Kind::Json => esc(&format!("{{\"k\": {}}}", rng.below(1000))),
        Kind::Text => {
            if name.contains("email") || name.contains("mail") {
                // 带行号保证唯一（常有 UNIQUE 约束）
                esc(&format!("user{n}@example.com"))
            } else if name.contains("phone") || name.contains("mobile") || name.contains("tel") {
                esc(&format!("1{:010}", rng.below(10_000_000_000)))
            } else if name.contains("city") {
                esc(CITIES[rng.below(CITIES.len() as u64) as usize])
            } else if name.contains("name") {
                esc(NAMES[rng.below(NAMES.len() as u64) as usize])
            } else if c.pk {
                esc(&format!("{}-{n}", WORDS[rng.below(WORDS.len() as u64) as usize]))
            } else {
                esc(&format!("{} {} {n}", WORDS[rng.below(WORDS.len() as u64) as usize], WORDS[rng.below(WORDS.len() as u64) as usize]))
            }
        }
    }
}

/// 生成 `rows` 行，每条 INSERT 最多 `batch` 行。`start` 是行号起点（用于让 email/主键与已有数据错开）。
pub fn generate(d: Dialect, table: &str, cols: &[GenColumn], rows: usize, seed: u64, start: u64, batch: usize) -> Vec<String> {
    let cols: Vec<&GenColumn> = cols.iter().filter(|c| !skipped(c)).collect();
    if rows == 0 || cols.is_empty() {
        return vec![];
    }
    let mut rng = Rng(seed.max(1).wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let head = format!("INSERT INTO {} ({}) VALUES\n", d.quote_ident(table), cols.iter().map(|c| d.quote_ident(&c.name)).collect::<Vec<_>>().join(", "));
    let mut out = vec![];
    let mut cur: Vec<String> = vec![];
    for i in 0..rows as u64 {
        let n = start + i;
        let vals: Vec<String> = cols.iter().map(|c| if c.nullable && !c.pk && rng.below(10) == 0 { "NULL".to_string() } else { value(d, c, n, &mut rng) }).collect();
        cur.push(format!("  ({})", vals.join(", ")));
        if cur.len() >= batch.max(1) {
            out.push(format!("{head}{};", cur.join(",\n")));
            cur.clear();
        }
    }
    if !cur.is_empty() {
        out.push(format!("{head}{};", cur.join(",\n")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(n: &str, t: &str) -> GenColumn {
        GenColumn { name: n.into(), type_name: t.into(), nullable: false, pk: false }
    }

    #[test]
    fn row_count_and_batching() {
        let cols = vec![c("name", "text"), c("age", "integer")];
        let s = generate(Dialect::Postgres, "t", &cols, 250, 1, 0, 100);
        assert_eq!(s.len(), 3);
        let rows: usize = s.iter().map(|x| x.matches("\n  (").count()).sum();
        assert_eq!(rows, 250);
        assert!(s[0].starts_with("INSERT INTO \"t\" (\"name\", \"age\") VALUES\n"));
        assert!(s[2].ends_with(");"));
    }

    #[test]
    fn same_seed_same_output_different_seed_differs() {
        let cols = vec![c("name", "text"), c("age", "integer")];
        let a = generate(Dialect::Sqlite, "t", &cols, 20, 7, 0, 100);
        let b = generate(Dialect::Sqlite, "t", &cols, 20, 7, 0, 100);
        let x = generate(Dialect::Sqlite, "t", &cols, 20, 8, 0, 100);
        assert_eq!(a, b);
        assert_ne!(a, x);
    }

    #[test]
    fn integer_primary_key_is_left_to_the_database() {
        let cols = vec![GenColumn { pk: true, ..c("id", "integer") }, c("name", "text")];
        let s = generate(Dialect::Mysql, "t", &cols, 3, 1, 0, 100);
        assert!(s[0].starts_with("INSERT INTO `t` (`name`) VALUES"), "{}", s[0]);
    }

    #[test]
    fn only_integer_pk_means_nothing_to_insert() {
        let cols = vec![GenColumn { pk: true, ..c("id", "integer") }];
        assert!(generate(Dialect::Sqlite, "t", &cols, 3, 1, 0, 100).is_empty());
        assert!(generate(Dialect::Sqlite, "t", &[c("a", "text")], 0, 1, 0, 100).is_empty());
    }

    #[test]
    fn strings_are_escaped() {
        // 名字池里有 O'Brien；多生成几行必然命中
        let s = generate(Dialect::Sqlite, "t", &[c("name", "text")], 300, 3, 0, 1000).join("\n");
        assert!(s.contains("'O''Brien'"));
        assert!(!s.contains("'O'Brien'"));
    }

    #[test]
    fn emails_are_unique_and_start_offsets_them() {
        let cols = vec![c("email", "varchar(100)")];
        let s = generate(Dialect::Postgres, "t", &cols, 3, 1, 10, 100).join("");
        assert!(s.contains("user10@example.com") && s.contains("user11@example.com") && s.contains("user12@example.com"));
    }

    #[test]
    fn not_null_columns_never_get_null_and_nullable_sometimes_do() {
        let cols = vec![c("a", "text")];
        let s = generate(Dialect::Sqlite, "t", &cols, 500, 5, 0, 1000).join("");
        assert!(!s.contains("NULL"));
        let cols = vec![GenColumn { nullable: true, ..c("a", "text") }];
        let s = generate(Dialect::Sqlite, "t", &cols, 500, 5, 0, 1000).join("");
        assert!(s.contains("NULL"));
    }

    #[test]
    fn booleans_follow_the_dialect() {
        let cols = vec![c("ok", "boolean")];
        let pg = generate(Dialect::Postgres, "t", &cols, 50, 1, 0, 1000).join("");
        assert!(pg.contains("true") || pg.contains("false"));
        let my = generate(Dialect::Mysql, "t", &cols, 50, 1, 0, 1000).join("");
        assert!(!my.contains("true") && !my.contains("false"));
    }

    #[test]
    fn dates_uuid_json_shapes() {
        let cols = vec![c("d", "date"), c("ts", "timestamp"), c("u", "uuid"), c("j", "jsonb"), c("p", "numeric(10,2)")];
        let s = generate(Dialect::Postgres, "t", &cols, 1, 1, 0, 10).join("");
        let re_ok = |needle: &str| s.contains(needle);
        assert!(re_ok("'2024-"), "{s}");
        assert!(re_ok("{\"k\": "), "{s}");
        // uuid：8-4-4-4-12
        let u = s.split('\'').find(|p| p.len() == 36 && p.matches('-').count() == 4);
        assert!(u.is_some(), "{s}");
    }

    #[test]
    fn text_primary_key_values_are_unique_within_a_run() {
        let cols = vec![GenColumn { pk: true, ..c("code", "text") }];
        let s = generate(Dialect::Sqlite, "t", &cols, 200, 9, 0, 1000).join("");
        let mut vals: Vec<&str> = s.split('\'').skip(1).step_by(2).collect();
        let n = vals.len();
        vals.sort();
        vals.dedup();
        assert_eq!(vals.len(), n);
    }
}
