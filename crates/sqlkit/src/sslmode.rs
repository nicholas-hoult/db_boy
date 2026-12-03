//! PostgreSQL `sslmode` 语义（对齐 libpq）。
//!
//! 为什么单独做纯函数并测试：这是「连接是否加密、是否校验证书」的安全决策。
//! 判错的后果：verify-full 被当成 require 会让中间人证书被接受；prefer 被当成 require 会让不支持 TLS 的内网库连不上。

/// 一次连接该怎么对待 TLS。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsPolicy {
    /// 先尝试 TLS；false 表示先试明文（allow）或只用明文（disable）
    pub tls_first: bool,
    /// 是否允许退回另一种方式（prefer：TLS 失败退明文；allow：明文失败退 TLS）
    pub fallback: bool,
    /// 完全不用 TLS
    pub plain_only: bool,
    /// 校验服务器证书链
    pub verify_chain: bool,
    /// 校验证书里的主机名
    pub verify_host: bool,
}

/// 解析 sslmode。`has_root_cert`：给了根证书时，`require` 与 libpq 一样升级为校验证书链。
pub fn policy(mode: &str, has_root_cert: bool) -> Result<TlsPolicy, String> {
    let base = TlsPolicy { tls_first: true, fallback: false, plain_only: false, verify_chain: false, verify_host: false };
    match mode.trim().to_ascii_lowercase().as_str() {
        "disable" => Ok(TlsPolicy { tls_first: false, plain_only: true, ..base }),
        "allow" => Ok(TlsPolicy { tls_first: false, fallback: true, ..base }),
        "" | "prefer" => Ok(TlsPolicy { fallback: true, ..base }),
        "require" => Ok(TlsPolicy { verify_chain: has_root_cert, ..base }),
        "verify-ca" => Ok(TlsPolicy { verify_chain: true, ..base }),
        "verify-full" => Ok(TlsPolicy { verify_chain: true, verify_host: true, ..base }),
        other => Err(crate::errcode::coded(format!("不支持的 sslmode：{other}（可选 disable / allow / prefer / require / verify-ca / verify-full）"), "err.sslmode", &[other])),
    }
}

/// MySQL 的 `ssl-mode`（DISABLED / PREFERRED / REQUIRED / VERIFY_CA / VERIFY_IDENTITY，不分大小写）对应到本程序统一的模式名。
/// 认不出来返回 None：调用方不能悄悄当成 prefer——用户写了 VERIFY_IDENTITY 却按 prefer 连，等于静默降级安全级别。
pub fn from_mysql(v: &str) -> Option<&'static str> {
    match v.trim().to_ascii_uppercase().as_str() {
        "DISABLED" => Some("disable"),
        "PREFERRED" => Some("prefer"),
        "REQUIRED" => Some("require"),
        "VERIFY_CA" => Some("verify-ca"),
        "VERIFY_IDENTITY" => Some("verify-full"),
        _ => None,
    }
}

/// 界面上可选的 sslmode，顺序即显示顺序。
pub const MODES: [&str; 6] = ["prefer", "disable", "allow", "require", "verify-ca", "verify-full"];

/// 把配置里存的字符串对应到 `MODES` 里的某一项（空或不认识的按 prefer，大小写/空白不敏感）。
pub fn canonical(mode: &str) -> &'static str {
    let m = mode.trim().to_ascii_lowercase();
    MODES.iter().copied().find(|x| *x == m).unwrap_or("prefer")
}

/// 该模式下是否需要/可以填根证书（表单据此显示证书路径输入框）。
pub fn uses_root_cert(mode: &str) -> bool {
    matches!(canonical(mode), "require" | "verify-ca" | "verify-full")
}

/// 连接尝试的方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Tls,
    Plain,
}

impl TlsPolicy {
    /// 按顺序要尝试的方式；第一个失败后才试下一个。
    pub fn attempts(&self) -> Vec<Attempt> {
        if self.plain_only {
            return vec![Attempt::Plain];
        }
        match (self.tls_first, self.fallback) {
            (true, false) => vec![Attempt::Tls],
            (true, true) => vec![Attempt::Tls, Attempt::Plain],
            (false, _) => vec![Attempt::Plain, Attempt::Tls],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(m: &str) -> TlsPolicy {
        policy(m, false).unwrap()
    }

    #[test]
    fn disable_never_uses_tls() {
        let t = p("disable");
        assert!(t.plain_only && !t.verify_chain && !t.verify_host);
    }

    #[test]
    fn prefer_tries_tls_then_plain_without_verification() {
        let t = p("prefer");
        assert!(t.tls_first && t.fallback && !t.plain_only && !t.verify_chain);
        assert_eq!(policy("", false).unwrap(), t, "未指定等同 prefer（libpq 默认）");
    }

    #[test]
    fn allow_tries_plain_first_then_tls() {
        let t = p("allow");
        assert!(!t.tls_first && t.fallback && !t.plain_only && !t.verify_chain);
    }

    #[test]
    fn require_forces_tls_without_verification() {
        let t = p("require");
        assert!(t.tls_first && !t.fallback && !t.verify_chain && !t.verify_host);
    }

    #[test]
    fn require_with_root_cert_verifies_chain_like_libpq() {
        let t = policy("require", true).unwrap();
        assert!(t.verify_chain && !t.verify_host && !t.fallback);
    }

    #[test]
    fn verify_ca_checks_chain_only_and_verify_full_checks_host_too() {
        let ca = p("verify-ca");
        assert!(ca.verify_chain && !ca.verify_host && !ca.fallback && ca.tls_first);
        let full = p("verify-full");
        assert!(full.verify_chain && full.verify_host && !full.fallback && full.tls_first);
    }

    #[test]
    fn verifying_modes_never_fall_back_to_plain() {
        for m in ["require", "verify-ca", "verify-full"] {
            assert!(!p(m).fallback, "{m} 失败必须报错，不能静默退成明文");
        }
    }

    #[test]
    fn mode_is_case_and_space_insensitive_and_unknown_is_error() {
        assert_eq!(p(" Verify-Full "), p("verify-full"));
        assert!(policy("verify_full", false).is_err());
        assert!(policy("yes", false).is_err());
    }

    #[test]
    fn attempt_order_follows_mode() {
        let at = |m: &str| p(m).attempts();
        assert_eq!(at("disable"), [Attempt::Plain]);
        assert_eq!(at("allow"), [Attempt::Plain, Attempt::Tls]);
        assert_eq!(at("prefer"), [Attempt::Tls, Attempt::Plain]);
        for m in ["require", "verify-ca", "verify-full"] {
            assert_eq!(at(m), [Attempt::Tls], "{m} 只能走 TLS");
        }
    }

    /// 为什么测：表单的当前选中项靠它还原；映射错了，编辑已有连接时按钮高亮的是别的模式，保存就会悄悄改掉安全级别。
    #[test]
    fn canonical_maps_stored_value_to_a_listed_mode() {
        assert_eq!(canonical(""), "prefer");
        assert_eq!(canonical("garbage"), "prefer");
        assert_eq!(canonical(" VERIFY-FULL "), "verify-full");
        for m in MODES {
            assert_eq!(canonical(m), m);
            assert!(policy(m, false).is_ok(), "{m} 必须是 policy 认识的模式");
        }
    }

    #[test]
    fn root_cert_input_only_for_modes_that_can_use_it() {
        assert!(!uses_root_cert("prefer") && !uses_root_cert("disable") && !uses_root_cert("allow"));
        assert!(uses_root_cert("require") && uses_root_cert("verify-ca") && uses_root_cert("verify-full"));
    }

    #[test]
    fn mysql_ssl_mode_names_map_to_ours() {
        assert_eq!(from_mysql("DISABLED"), Some("disable"));
        assert_eq!(from_mysql("preferred"), Some("prefer"));
        assert_eq!(from_mysql(" Required "), Some("require"));
        assert_eq!(from_mysql("VERIFY_CA"), Some("verify-ca"));
        assert_eq!(from_mysql("verify_identity"), Some("verify-full"));
    }

    #[test]
    fn unknown_mysql_ssl_mode_is_not_guessed() {
        assert_eq!(from_mysql(""), None);
        assert_eq!(from_mysql("VERIFY_FULL"), None);
        assert_eq!(from_mysql("require"), None); // PG 的写法不是 MySQL 的 ssl-mode
    }
}
