//! 带翻译键的错误文案（多语言错误提示，#1）。
//!
//! 为什么单独测：纯逻辑层（sqlkit / core）不依赖界面和译文表，但它们产生的错误会直接显示给用户。
//! 写死中文，英文 / 日文 / 西班牙文界面就会弹出中文报错。做法：错误字符串里嵌一个**标记片段**
//! `STX 默认文案 FS 键 FS 参数… ETX`——界面显示时按当前语言把片段替换成译文，找不到译文就退回默认文案；
//! 命令行 / 日志用 [`plain`] 取默认文案。因为是片段，错误被拼进别的文字里（`路径: 错误`）也能正确翻译。
//! 无 IO，无 UI 依赖。

/// 片段开始 / 结束、字段分隔（都是不会出现在正常文本里的控制字符）
const START: char = '\u{2}';
const END: char = '\u{3}';
const FS: char = '\u{1f}';

/// 造一个带翻译键的错误。`default` 是已经把参数填好的默认（中文）文案，`args` 是译文里 `{0}` `{1}` 要填的值。
pub fn coded(default: impl AsRef<str>, key: &str, args: &[&str]) -> String {
    let mut s = String::new();
    s.push(START);
    s.push_str(&strip(default.as_ref()));
    s.push(FS);
    s.push_str(key);
    for a in args {
        s.push(FS);
        s.push_str(&strip(a));
    }
    s.push(END);
    s
}

/// 参数里万一带了控制字符，会破坏片段结构：直接去掉
fn strip(s: &str) -> String {
    s.chars().filter(|c| !matches!(*c, START | END | FS)).collect()
}

/// 把字符串里每个片段交给 `f(默认文案, 键, 参数)` 换成文本；片段之外的原样保留。结构不完整的片段（缺结束符）当普通文字。
pub fn replace(s: &str, f: impl Fn(&str, &str, &[&str]) -> String) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(START) {
        out.push_str(&rest[..i]);
        let after = &rest[i + START.len_utf8()..];
        let Some(j) = after.find(END) else {
            out.push_str(&rest[i..]);
            return out;
        };
        let mut fields = after[..j].split(FS);
        let default = fields.next().unwrap_or("");
        let key = fields.next().unwrap_or("");
        let args: Vec<&str> = fields.collect();
        out.push_str(&f(default, key, &args));
        rest = &after[j + END.len_utf8()..];
    }
    out.push_str(rest);
    out
}

/// 去掉标记，只留默认文案（命令行、日志、测试用）
pub fn plain(s: &str) -> String {
    replace(s, |d, _, _| d.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_returns_the_default_text() {
        assert_eq!(plain(&coded("文件是空的", "err.csv_empty", &[])), "文件是空的");
    }

    #[test]
    fn text_without_markers_is_untouched() {
        assert_eq!(plain("duplicate key"), "duplicate key");
        assert_eq!(replace("a b", |_, _, _| "X".into()), "a b");
    }

    #[test]
    fn replace_passes_key_and_arguments() {
        let e = coded("协议不合法：foo", "err.url_scheme", &["foo", "x"]);
        let got = replace(&e, |d, k, a| format!("{d}|{k}|{}", a.join(",")));
        assert_eq!(got, "协议不合法：foo|err.url_scheme|foo,x");
    }

    #[test]
    fn a_coded_error_can_be_embedded_in_other_text() {
        let e = format!("/tmp/a.csv: {}（已跳过）", coded("文件是空的", "err.csv_empty", &[]));
        assert_eq!(plain(&e), "/tmp/a.csv: 文件是空的（已跳过）");
        assert_eq!(replace(&e, |_, k, _| format!("<{k}>")), "/tmp/a.csv: <err.csv_empty>（已跳过）");
    }

    #[test]
    fn several_coded_errors_in_one_string() {
        let e = format!("{}; {}", coded("甲", "err.a", &[]), coded("乙", "err.b", &[]));
        assert_eq!(replace(&e, |_, k, _| k.to_string()), "err.a; err.b");
    }

    #[test]
    fn control_characters_in_arguments_cannot_break_the_structure() {
        let e = coded("默认", "err.x", &["a\u{1f}b\u{3}c"]);
        let got = replace(&e, |_, _, a| a.join("|"));
        assert_eq!(got, "abc");
    }

    #[test]
    fn an_unterminated_marker_is_plain_text_not_a_panic() {
        let broken = format!("前面{}没有结束", START);
        assert_eq!(replace(&broken, |_, _, _| "X".into()), broken);
    }

    #[test]
    fn arguments_may_contain_ordinary_separators() {
        // 数据库报错里常有 | 和换行
        let e = coded("默认", "err.x", &["a|b\nc"]);
        assert_eq!(replace(&e, |_, _, a| a[0].to_string()), "a|b\nc");
    }
}
