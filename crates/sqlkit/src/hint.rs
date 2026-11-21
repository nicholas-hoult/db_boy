//! 连接失败的「下一步该做什么」提示：根据报错文字归类（#1 连接体验）。
//!
//! 为什么单独测：数据库和 ssh 的报错是英文原文，用户常常看不出该改哪里。最典型的是 ssh 的 `Permission denied (publickey)`：
//! 本程序用 BatchMode 启动 ssh，不能弹出口令输入，密钥带口令时只会得到这一句，用户不知道要先 `ssh-add`。
//! 归类错了比不提示更糟（把 DNS 问题说成端口问题会让人白查半天），所以每条规则都用真实报错文字测，且按「先具体后笼统」排序。
//! 返回的是 i18n 键，由界面翻译。无 IO，无 UI 依赖。

/// 返回提示的翻译键；认不出来返回 None（不乱猜）。
pub fn connect_hint(err: &str) -> Option<&'static str> {
    let e = err.to_ascii_lowercase();
    let has = |ps: &[&str]| ps.iter().any(|p| e.contains(p));
    // 先具体后笼统：SSH 认证 / 主机密钥 → TLS → pg_hba → DNS → 被拒绝 → 超时
    if has(&["permission denied (publickey", "permission denied, please try again", "too many authentication failures", "incorrect passphrase", "load key"]) {
        Some("hint.ssh_auth")
    } else if has(&["host key verification failed", "remote host identification has changed"]) {
        Some("hint.ssh_hostkey")
    } else if has(&["certificate verify failed", "self signed certificate", "self-signed certificate", "unable to get local issuer", "certificate has expired", "invalid certificate"]) {
        Some("hint.ssl_verify")
    } else if has(&["insecure transport are prohibited", "require_secure_transport", "ssl connection is required", "ssl/tls required", "ssl required", "tls required"]) {
        // 服务器强制加密（云上的 MySQL / PG 常见）：客户端用了明文
        Some("hint.ssl_required")
    } else if has(&["does not support tls", "does not support ssl", "ssl is not enabled", "server does not support secure connection", "requires secure connection but server", "does not have this capability", "ssl off"]) {
        Some("hint.ssl_unsupported")
    } else if has(&["no pg_hba.conf entry"]) {
        Some("hint.pg_hba")
    } else if has(&["failed to lookup address", "could not resolve hostname", "nodename nor servname", "name or service not known", "could not translate host name", "no such host is known", "temporary failure in name resolution"]) {
        Some("hint.dns")
    } else if has(&["connection refused", "actively refused"]) {
        Some("hint.refused")
    } else if has(&["timed out", "timeout", "etimedout"]) {
        Some("hint.timeout")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(s: &str) -> Option<&'static str> {
        connect_hint(s)
    }

    #[test]
    fn ssh_authentication_failures_point_at_ssh_add() {
        assert_eq!(k("SSH 隧道退出（exit status: 255）：deploy@bastion.example.com: Permission denied (publickey,password)."), Some("hint.ssh_auth"));
        assert_eq!(k("Permission denied, please try again."), Some("hint.ssh_auth"));
        assert_eq!(k("Load key \"/Users/me/.ssh/id_ed25519\": incorrect passphrase supplied to decrypt private key"), Some("hint.ssh_auth"));
        assert_eq!(k("Received disconnect from 10.0.0.5 port 22:2: Too many authentication failures"), Some("hint.ssh_auth"));
    }

    #[test]
    fn changed_or_unknown_host_keys() {
        assert_eq!(k("Host key verification failed."), Some("hint.ssh_hostkey"));
        assert_eq!(k("@@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@@"), Some("hint.ssh_hostkey"));
    }

    #[test]
    fn tls_problems_are_told_apart() {
        assert_eq!(k("error performing TLS handshake: error:0A000086:SSL routines::certificate verify failed"), Some("hint.ssl_verify"));
        assert_eq!(k("self signed certificate in certificate chain"), Some("hint.ssl_verify"));
        assert_eq!(k("server does not support TLS"), Some("hint.ssl_unsupported"));
        assert_eq!(k("SSL is not enabled on the server"), Some("hint.ssl_unsupported"));
    }

    #[test]
    fn real_mysql_tls_messages() {
        // 真实 mysql crate：服务器没有 TLS 而客户端要求加密
        assert_eq!(k("Client requires secure connection but server does not have this capability"), Some("hint.ssl_unsupported"));
        // 真实 MySQL 8：服务器强制加密而客户端用了明文
        assert_eq!(k("MySqlError { ERROR 3159 (HY000): Connections using insecure transport are prohibited while --require_secure_transport=ON. }"), Some("hint.ssl_required"));
        assert_eq!(k("FATAL: SSL connection is required"), Some("hint.ssl_required"));
    }

    #[test]
    fn postgres_access_rules() {
        assert_eq!(k("db error: FATAL: no pg_hba.conf entry for host \"10.1.2.3\", user \"app\", database \"shop\", no encryption"), Some("hint.pg_hba"));
    }

    #[test]
    fn name_resolution_failures_from_real_clients() {
        // 真实：PG 驱动、ssh、Linux 的 getaddrinfo
        assert_eq!(k("error connecting to server: failed to lookup address information: nodename nor servname provided, or not known"), Some("hint.dns"));
        assert_eq!(k("ssh: Could not resolve hostname bastion.invalid: nodename nor servname provided, or not known"), Some("hint.dns"));
        assert_eq!(k("failed to lookup address information: Name or service not known"), Some("hint.dns"));
    }

    #[test]
    fn refused_and_timeout() {
        assert_eq!(k("ssh: connect to host 127.0.0.1 port 1: Connection refused"), Some("hint.refused"));
        assert_eq!(k("error connecting to server: Connection refused (os error 61)"), Some("hint.refused"));
        assert_eq!(k("ssh: connect to host 10.255.255.1 port 22: Operation timed out"), Some("hint.timeout"));
        assert_eq!(k("connection timed out"), Some("hint.timeout"));
    }

    #[test]
    fn specific_causes_win_over_generic_ones() {
        // 同时出现「证书校验失败」和「timed out」时，要说证书的事
        assert_eq!(k("TLS handshake failed: certificate verify failed (and earlier: connection timed out)"), Some("hint.ssl_verify"));
        // 认证失败里带 refused 字样也不能说成端口问题
        assert_eq!(k("Permission denied (publickey). connection refused earlier"), Some("hint.ssh_auth"));
    }

    #[test]
    fn unrecognised_or_self_explanatory_errors_get_no_hint() {
        assert_eq!(k(""), None);
        assert_eq!(k("db error: FATAL: password authentication failed for user \"app\""), None);
        assert_eq!(k("Access denied for user 'root'@'localhost' (using password: YES)"), None);
        assert_eq!(k("database \"nope\" does not exist"), None);
    }

    #[test]
    fn matching_ignores_case() {
        assert_eq!(k("CONNECTION REFUSED"), Some("hint.refused"));
        assert_eq!(k("HOST KEY VERIFICATION FAILED"), Some("hint.ssh_hostkey"));
    }
}
