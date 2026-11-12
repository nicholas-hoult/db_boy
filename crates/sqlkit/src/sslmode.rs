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
        other => Err(format!("不支持的 sslmode：{other}（可选 disable / allow / prefer / require / verify-ca / verify-full）")),
    }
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
}
