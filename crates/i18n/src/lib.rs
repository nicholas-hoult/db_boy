//! 多语言。词表是静态数组，查找 O(n) 但只在渲染文案时调用且 n 很小；
//! 为什么要测：漏翻一个键，界面上就会直接露出 `menu.xxx` 这样的键名。

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    ZhCn,
    En,
    ZhTw,
    Ja,
    Es,
}

impl Lang {
    pub const ALL: [Lang; 5] = [Lang::ZhCn, Lang::En, Lang::ZhTw, Lang::Ja, Lang::Es];

    pub fn code(self) -> &'static str {
        match self {
            Lang::ZhCn => "zh-CN",
            Lang::En => "en",
            Lang::ZhTw => "zh-TW",
            Lang::Ja => "ja",
            Lang::Es => "es",
        }
    }

    /// 语言自称，用于设置里的下拉
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::ZhCn => "简体中文",
            Lang::En => "English",
            Lang::ZhTw => "繁體中文",
            Lang::Ja => "日本語",
            Lang::Es => "Español",
        }
    }

    pub fn from_code(s: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.code().eq_ignore_ascii_case(s))
    }

    /// 从系统语言环境推断（如 `zh_CN.UTF-8`、`en_US`、`zh-Hant-TW`）
    pub fn detect(locale: &str) -> Lang {
        let l = locale.to_ascii_lowercase().replace('_', "-");
        if l.starts_with("zh") {
            if l.contains("tw") || l.contains("hk") || l.contains("hant") { Lang::ZhTw } else { Lang::ZhCn }
        } else if l.starts_with("ja") {
            Lang::Ja
        } else if l.starts_with("es") {
            Lang::Es
        } else {
            Lang::En
        }
    }

    fn table(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Lang::ZhCn => tables::ZH_CN,
            Lang::En => tables::EN,
            Lang::ZhTw => tables::ZH_TW,
            Lang::Ja => tables::JA,
            Lang::Es => tables::ES,
        }
    }
}

/// 取译文；缺失时回退英文，再缺失返回键名本身。
/// 数字按语言加千分位：中日英 `1,234,567`，西班牙语 `1.234.567`。
pub fn fmt_count(lang: Lang, n: u64) -> String {
    let sep = if lang == Lang::Es { '.' } else { ',' };
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

/// 「多久以前」：只用时间差，不依赖时区（std 里没有本地时区）。
/// 不到 1 分钟「刚刚」；不到 1 小时按分钟；不到 1 天按小时；不到 60 天按天；再久按月（30 天一个月）。
pub fn fmt_ago(lang: Lang, secs: u64) -> String {
    let (key, n): (&'static str, u64) = match secs {
        0..=59 => return tr(lang, "ago.now").to_string(),
        60..=3599 => ("ago.min", secs / 60),
        3600..=86_399 => ("ago.hour", secs / 3600),
        86_400..=5_183_999 => ("ago.day", secs / 86_400),
        _ => ("ago.month", secs / 2_592_000),
    };
    trf(lang, key, &[&n.to_string()])
}

/// 已经过的时间，紧凑且与语言无关：不到 1 分钟 `8s`，不到 1 小时 `1:05`，再长 `1:02:03`。
pub fn fmt_elapsed(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}:{:02}", secs / 60, secs % 60),
        _ => format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60),
    }
}

pub fn tr(lang: Lang, key: &'static str) -> &'static str {
    let find = |l: Lang| l.table().iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    find(lang).or_else(|| find(Lang::En)).unwrap_or(key)
}

/// 按运行时的键取译文（用于错误里自带的翻译键）：缺失时回退英文，两边都没有返回 None，由调用方用自带的默认文案。
pub fn lookup(lang: Lang, key: &str) -> Option<&'static str> {
    let find = |l: Lang| l.table().iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    find(lang).or_else(|| find(Lang::En))
}

/// 把译文里的 `{0}` `{1}` 换成参数
pub fn fill(template: &str, args: &[&str]) -> String {
    let mut s = template.to_string();
    for (i, a) in args.iter().enumerate() {
        s = s.replace(&format!("{{{i}}}"), a);
    }
    s
}

/// 带 `{0}` `{1}` 占位符的译文
pub fn trf(lang: Lang, key: &'static str, args: &[&str]) -> String {
    let mut s = tr(lang, key).to_string();
    for (i, a) in args.iter().enumerate() {
        s = s.replace(&format!("{{{i}}}"), a);
    }
    s
}

mod tables;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn keys(l: Lang) -> BTreeSet<&'static str> {
        l.table().iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn every_language_has_every_key() {
        let base = keys(Lang::En);
        for l in Lang::ALL {
            let k = keys(l);
            let missing: Vec<_> = base.difference(&k).collect();
            let extra: Vec<_> = k.difference(&base).collect();
            assert!(missing.is_empty(), "{:?} 缺键：{missing:?}", l);
            assert!(extra.is_empty(), "{:?} 多余键：{extra:?}", l);
        }
    }

    #[test]
    fn no_duplicate_keys_and_no_empty_values() {
        for l in Lang::ALL {
            let t = l.table();
            assert_eq!(t.len(), keys(l).len(), "{:?} 有重复键", l);
            assert!(t.iter().all(|(_, v)| !v.is_empty()), "{:?} 有空译文", l);
        }
    }

    #[test]
    fn placeholders_match_across_languages() {
        let count = |s: &str| (0..4).filter(|i| s.contains(&format!("{{{i}}}"))).count();
        for (k, v) in Lang::En.table() {
            for l in Lang::ALL {
                assert_eq!(count(v), count(tr(l, k)), "{:?} 的 {k} 占位符数量不一致", l);
            }
        }
    }

    #[test]
    fn detect_locale() {
        assert_eq!(Lang::detect("zh_CN.UTF-8"), Lang::ZhCn);
        assert_eq!(Lang::detect("zh-Hant-TW"), Lang::ZhTw);
        assert_eq!(Lang::detect("ja_JP"), Lang::Ja);
        assert_eq!(Lang::detect("es-MX"), Lang::Es);
        assert_eq!(Lang::detect("fr_FR"), Lang::En);
        assert_eq!(Lang::from_code("ZH-cn"), Some(Lang::ZhCn));
    }

    #[test]
    fn fallback_and_format() {
        assert_eq!(tr(Lang::Ja, "no.such.key"), "no.such.key");
        assert_eq!(trf(Lang::En, "status.rows", &["1,000", "12"]), "1,000 rows · 12 ms");
    }

    /// 为什么测：状态栏的行数（上限 100 万）不加分隔符很难一眼读出量级；分隔符写错会让 1000000 变成 1,00,000 之类。
    #[test]
    fn counts_get_thousands_separators() {
        assert_eq!(fmt_count(Lang::En, 0), "0");
        assert_eq!(fmt_count(Lang::En, 999), "999");
        assert_eq!(fmt_count(Lang::En, 1000), "1,000");
        assert_eq!(fmt_count(Lang::ZhCn, 1_000_000), "1,000,000");
        assert_eq!(fmt_count(Lang::Ja, 12_345), "12,345");
        assert_eq!(fmt_count(Lang::Es, 1_234_567), "1.234.567");
        assert_eq!(fmt_count(Lang::En, 100_000), "100,000");
    }

    /// 源码里调用 `sqlkit::errcode::coded` 时写的每个翻译键（以 err. 开头），五种语言都必须有译文：
    /// 缺了，该语言的用户看到的就是写死的中文默认文案（功能没坏，但多语言形同虚设）。
    #[test]
    fn every_error_key_used_in_source_has_a_translation() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") && p.file_name().is_some_and(|n| n != "tables.rs" && n != "errcode.rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = vec![];
        walk(&root, &mut files);
        let mut keys = BTreeSet::new();
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap_or_default();
            let mut rest = text.as_str();
            while let Some(i) = rest.find("\"err.") {
                let tail = &rest[i + 1..];
                let end = tail.find('"').unwrap_or(0);
                let k = &tail[..end];
                if end > 4 && k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.') {
                    keys.insert(k.to_string());
                }
                rest = &rest[i + 5..];
            }
        }
        assert!(keys.len() >= 30, "没扫到足够的错误键（{}），扫描逻辑坏了？", keys.len());
        for k in &keys {
            for l in Lang::ALL {
                assert!(l.table().iter().any(|(tk, _)| tk == k), "{:?} 缺错误译文 {k}（扫到的全部键：{keys:?}）", l);
            }
        }
    }

    #[test]
    fn lookup_and_fill_work_with_runtime_keys() {
        assert_eq!(lookup(Lang::En, "err.file_empty"), Some("The file is empty"));
        assert_eq!(lookup(Lang::ZhCn, "err.file_empty"), Some("文件是空的"));
        assert_eq!(lookup(Lang::Ja, "no.such.key"), None);
        assert_eq!(fill("{1} / {0}", &["a", "b"]), "b / a");
    }

    #[test]
    fn elapsed_time_is_compact_and_language_neutral() {
        assert_eq!(fmt_elapsed(0), "0s");
        assert_eq!(fmt_elapsed(8), "8s");
        assert_eq!(fmt_elapsed(59), "59s");
        assert_eq!(fmt_elapsed(60), "1:00");
        assert_eq!(fmt_elapsed(65), "1:05");
        assert_eq!(fmt_elapsed(3599), "59:59");
        assert_eq!(fmt_elapsed(3600), "1:00:00");
        assert_eq!(fmt_elapsed(3723), "1:02:03");
    }

    #[test]
    fn ago_picks_the_largest_sensible_unit() {
        let en = |s| fmt_ago(Lang::En, s);
        assert_eq!(en(0), "just now");
        assert_eq!(en(59), "just now");
        assert_eq!(en(60), "1 min ago");
        assert_eq!(en(3599), "59 min ago");
        assert_eq!(en(3600), "1 h ago");
        assert_eq!(en(86_399), "23 h ago");
        assert_eq!(en(86_400), "1 d ago");
        assert_eq!(en(86_400 * 59), "59 d ago");
        assert_eq!(en(86_400 * 60), "2 mo ago");
        assert_eq!(en(86_400 * 400), "13 mo ago");
    }

    #[test]
    fn ago_is_translated() {
        assert_eq!(fmt_ago(Lang::ZhCn, 120), "2 分钟前");
        assert_eq!(fmt_ago(Lang::ZhCn, 10), "刚刚");
        assert_eq!(fmt_ago(Lang::Ja, 7200), "2 時間前");
        assert_eq!(fmt_ago(Lang::Es, 86_400 * 3), "hace 3 d");
    }
}
