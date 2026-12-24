//! 快捷键重绑：`keymap.json` 里写 `{"RunQuery": "cmd-enter", ...}`，覆盖默认值。
//!
//! 为什么单独测：配置是用户手写的。动作名拼错应当报"不认识 xxx"而不是静默无效；
//! 两个动作绑了同一个键应当在启动时就提示，而不是让其中一个悄悄失灵。

use sqlkit::errcode::coded;

use std::collections::BTreeMap;

/// 可绑定的动作及其默认键
pub const ACTIONS: &[(&str, &str)] = &[
    ("RunQuery", "cmd-enter"),
    ("RunAll", "cmd-shift-enter"),
    ("StopQuery", "cmd-."),
    ("NewTab", "cmd-t"),
    ("CloseTab", "cmd-w"),
    ("OpenPalette", "cmd-k"),
    ("CloseModal", "escape"),
    ("FindInResults", "cmd-shift-f"),
];

/// 校验单个键位写法：`修饰键-…-主键`，修饰键只能是 cmd/ctrl/alt/shift，主键非空。
pub fn valid_keystroke(s: &str) -> bool {
    let parts: Vec<&str> = s.split(' ').collect(); // 允许空格分隔的和弦，如 "cmd-k cmd-s"
    parts.iter().all(|p| {
        let segs: Vec<&str> = p.split('-').collect();
        // 主键本身可能就是 "-"（写成 "cmd--"），这里只要求最后一段非空或整体以 "--" 结尾
        let key_ok = segs.last().is_some_and(|k| !k.is_empty()) || p.ends_with("--");
        let mods = if p.ends_with("--") { &segs[..segs.len().saturating_sub(2)] } else { &segs[..segs.len().saturating_sub(1)] };
        key_ok && mods.iter().all(|m| matches!(*m, "cmd" | "ctrl" | "alt" | "shift"))
    })
}

/// 解析覆盖配置，返回「动作 → 键」的完整映射（未覆盖的用默认值）。
pub fn resolve(json: &str) -> Result<BTreeMap<String, String>, String> {
    let mut map: BTreeMap<String, String> = ACTIONS.iter().map(|(a, k)| (a.to_string(), k.to_string())).collect();
    if json.trim().is_empty() {
        return Ok(map);
    }
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| coded(format!("keymap.json 不是合法 JSON：{e}"), "keymap.err_json", &[&e.to_string()]))?;
    let obj = v.as_object().ok_or_else(|| coded("keymap.json 顶层必须是对象", "keymap.err_top", &[]))?;
    for (action, key) in obj {
        if !map.contains_key(action) {
            let all = ACTIONS.iter().map(|(a, _)| *a).collect::<Vec<_>>().join(", ");
            return Err(coded(format!("不认识的动作「{action}」；可用动作：{all}"), "keymap.err_action", &[action.as_str(), all.as_str()]));
        }
        let key = key.as_str().ok_or_else(|| coded(format!("「{action}」的值必须是字符串"), "keymap.err_value", &[action.as_str()]))?;
        if !valid_keystroke(key) {
            return Err(coded(format!("「{action}」的键位写法不合法：{key}（例：cmd-shift-p）"), "keymap.err_key", &[action.as_str(), key]));
        }
        map.insert(action.clone(), key.to_string());
    }
    // 冲突检测
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for (a, k) in &map {
        if let Some(prev) = seen.insert(k.as_str(), a.as_str()) {
            return Err(coded(format!("键位冲突：「{prev}」和「{a}」都绑定了 {k}"), "keymap.err_conflict", &[prev, a.as_str(), k.as_str()]));
        }
    }
    Ok(map)
}

/// 默认配置文件内容（带说明，方便用户改）
pub fn template() -> String {
    let body = ACTIONS.iter().map(|(a, k)| format!("  \"{a}\": \"{k}\"")).collect::<Vec<_>>().join(",\n");
    format!("{{\n{body}\n}}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_gives_defaults() {
        let m = resolve("").unwrap();
        assert_eq!(m["RunQuery"], "cmd-enter");
        assert_eq!(m.len(), ACTIONS.len());
        assert_eq!(resolve("{}").unwrap(), m);
    }

    #[test]
    fn overrides_replace_only_the_named_actions() {
        let m = resolve(r#"{"OpenPalette": "cmd-shift-p"}"#).unwrap();
        assert_eq!(m["OpenPalette"], "cmd-shift-p");
        assert_eq!(m["RunQuery"], "cmd-enter");
    }

    #[test]
    fn unknown_actions_and_bad_keys_are_reported() {
        assert!(resolve(r#"{"RunQury": "cmd-r"}"#).unwrap_err().contains("RunQury"));
        assert!(resolve(r#"{"RunQuery": "hyper-r"}"#).unwrap_err().contains("不合法"));
        assert!(resolve(r#"{"RunQuery": 5}"#).is_err());
        assert!(resolve("[1]").is_err());
        assert!(resolve("{oops").is_err());
    }

    #[test]
    fn errors_carry_translation_keys() {
        // 报错要能按界面语言翻译（英文界面不该弹中文）：每种错误都带翻译键
        for (json, key) in [
            ("{oops", "keymap.err_json"),
            ("[1]", "keymap.err_top"),
            (r#"{"RunQury": "cmd-r"}"#, "keymap.err_action"),
            (r#"{"RunQuery": 5}"#, "keymap.err_value"),
            (r#"{"RunQuery": "hyper-r"}"#, "keymap.err_key"),
            (r#"{"NewTab": "cmd-w"}"#, "keymap.err_conflict"),
        ] {
            let e = resolve(json).unwrap_err();
            // 按片段取出真正的键名再比，而不是子串匹配（`keymap.err_keyX` 也包含 `keymap.err_key`）
            let keys = std::cell::RefCell::new(Vec::new());
            sqlkit::errcode::replace(&e, |_, k, _| {
                keys.borrow_mut().push(k.to_string());
                String::new()
            });
            assert_eq!(keys.into_inner(), vec![key.to_string()], "{json} → {e:?}");
        }
    }

    #[test]
    fn conflicts_are_detected() {
        let e = resolve(r#"{"NewTab": "cmd-w"}"#).unwrap_err(); // 与 CloseTab 默认键冲突
        assert!(e.contains("冲突") && e.contains("CloseTab") && e.contains("NewTab"), "{e}");
        // 把两个都改掉就没问题
        assert!(resolve(r#"{"NewTab": "cmd-n", "CloseTab": "cmd-w"}"#).is_ok());
    }

    #[test]
    fn keystroke_syntax() {
        for ok in ["cmd-enter", "cmd-shift-p", "escape", "ctrl-alt-delete", "cmd-.", "cmd--", "f5", "cmd-k cmd-s"] {
            assert!(valid_keystroke(ok), "{ok}");
        }
        for bad in ["", "cmd-", "super-x", "cmd--shift", "-"] {
            assert!(!valid_keystroke(bad), "{bad}");
        }
    }

    #[test]
    fn template_round_trips_to_the_defaults() {
        assert_eq!(resolve(&template()).unwrap(), resolve("").unwrap());
    }
}
