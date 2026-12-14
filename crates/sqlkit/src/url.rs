//! 连接 URL 解析。
//!
//! 为什么单独测：用户在「新建连接」里直接粘贴 URL，解析错了会表现为
//! 主机/端口/库名填错、密码里的 `@` `:` `/` 把字段切歪，连接失败却看不出原因。

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConnUrl {
    pub scheme: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// 数据库名；SQLite 为文件路径（`:memory:` 表示内存库）
    pub database: Option<String>,
    pub params: Vec<(String, String)>,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        // 只认 `%` 后面紧跟两个十六进制数字。不能用 `&s[i + 1..i + 3]` 切 &str：`%` 后面是中文等多字节字符时
        // 切在字符中间会 panic（`100%中文` 的密码粘进来整个程序崩）；`from_str_radix` 还会把 `+1` 当成合法数字。
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse(input: &str) -> Result<ConnUrl, String> {
    let input = input.trim();
    let (scheme, rest) = input.split_once(':').ok_or_else(|| crate::errcode::coded("缺少协议，例如 postgres://", "err.url_no_scheme", &[]))?;
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
        return Err(crate::errcode::coded("协议不合法", "err.url_scheme", &[]));
    }
    let mut url = ConnUrl { scheme: scheme.to_ascii_lowercase(), ..Default::default() };
    if url.scheme.starts_with("sqlite") || url.scheme == "duckdb" {
        let path = rest.strip_prefix("//").unwrap_or(rest);
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        if path.is_empty() {
            return Err(crate::errcode::coded("缺少数据库文件路径", "err.url_no_path", &[]));
        }
        url.database = Some(pct_decode(path));
        url.params = parse_params(query);
        return Ok(url);
    }
    let rest = rest.strip_prefix("//").ok_or_else(|| crate::errcode::coded("协议后需要 //", "err.url_slashes", &[]))?;
    let (main, query) = rest.split_once('?').unwrap_or((rest, ""));
    url.params = parse_params(query);
    let (authority, path) = match main.find('/') {
        Some(i) => (&main[..i], &main[i + 1..]),
        None => (main, ""),
    };
    let hostport = match authority.rfind('@') {
        Some(i) => {
            let (u, p) = match authority[..i].split_once(':') {
                Some((u, p)) => (u, Some(p)),
                None => (&authority[..i], None),
            };
            if !u.is_empty() {
                url.user = Some(pct_decode(u));
            }
            url.password = p.map(pct_decode);
            &authority[i + 1..]
        }
        None => authority,
    };
    let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
        let (h, after) = r.split_once(']').ok_or_else(|| crate::errcode::coded("IPv6 地址缺少 ]", "err.url_ipv6", &[]))?;
        (h, after.strip_prefix(':'))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (hostport, None),
        }
    };
    if host.is_empty() {
        return Err(crate::errcode::coded("缺少主机名", "err.url_no_host", &[]));
    }
    url.host = Some(host.to_string());
    if let Some(p) = port.filter(|p| !p.is_empty()) {
        url.port = Some(p.parse::<u16>().map_err(|_| crate::errcode::coded(format!("端口不合法：{p}"), "err.url_port", &[p]))?);
    }
    if !path.is_empty() {
        url.database = Some(pct_decode(path));
    }
    Ok(url)
}

fn parse_params(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| match kv.split_once('=') {
            Some((k, v)) => (pct_decode(k), pct_decode(v)),
            None => (pct_decode(kv), String::new()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn postgres_full() {
        let u = parse("postgres://bob:s3cret@db.example.com:5433/shop?sslmode=require&application_name=x").unwrap();
        assert_eq!(u.scheme, "postgres");
        assert_eq!(u.user.as_deref(), Some("bob"));
        assert_eq!(u.password.as_deref(), Some("s3cret"));
        assert_eq!(u.host.as_deref(), Some("db.example.com"));
        assert_eq!(u.port, Some(5433));
        assert_eq!(u.database.as_deref(), Some("shop"));
        assert_eq!(u.params, vec![("sslmode".into(), "require".into()), ("application_name".into(), "x".into())]);
    }

    #[test]
    fn password_with_special_chars_is_percent_decoded() {
        let u = parse("mysql://root:p%40ss%3Aw%2Frd@127.0.0.1/app").unwrap();
        assert_eq!(u.password.as_deref(), Some("p@ss:w/rd"));
        assert_eq!(u.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(u.port, None);
    }

    #[test]
    fn a_bare_percent_is_kept_and_never_panics() {
        // `%` 后面是多字节字符：原来按字节切 &str 会在字符中间 panic
        assert_eq!(parse("postgres://u:100%25%E4%B8%AD@h/db").unwrap().password.as_deref(), Some("100%中"));
        assert_eq!(parse("postgres://u:100%中文@h/db").unwrap().password.as_deref(), Some("100%中文"));
        assert_eq!(parse("postgres://u:a%é@h/db").unwrap().password.as_deref(), Some("a%é"));
        // 不是合法十六进制的 `%xx` 原样保留（`+1` 不能被当成 0x01）
        assert_eq!(parse("postgres://u:a%+1b@h/db").unwrap().password.as_deref(), Some("a%+1b"));
        assert_eq!(parse("postgres://u:a%zzb%4@h/db").unwrap().password.as_deref(), Some("a%zzb%4"));
        // 末尾刚好是完整的 `%41`
        assert_eq!(parse("postgres://u:x%41@h/db").unwrap().password.as_deref(), Some("xA"));
    }

    #[test]
    fn minimal_host_only() {
        let u = parse("postgresql://localhost").unwrap();
        assert_eq!(u.scheme, "postgresql");
        assert_eq!(u.host.as_deref(), Some("localhost"));
        assert_eq!(u.database, None);
        assert_eq!(u.user, None);
    }

    #[test]
    fn sqlite_paths() {
        assert_eq!(parse("sqlite:///Users/me/a.db").unwrap().database.as_deref(), Some("/Users/me/a.db"));
        assert_eq!(parse("sqlite://relative/a.db").unwrap().database.as_deref(), Some("relative/a.db"));
        assert_eq!(parse("sqlite::memory:").unwrap().database.as_deref(), Some(":memory:"));
        assert_eq!(parse("sqlite:///Users/me/a.db").unwrap().host, None);
    }

    #[test]
    fn ipv6_host() {
        let u = parse("postgres://u@[::1]:5432/db").unwrap();
        assert_eq!(u.host.as_deref(), Some("::1"));
        assert_eq!(u.port, Some(5432));
    }

    #[test]
    fn invalid_inputs() {
        assert!(parse("not a url").is_err());
        assert!(parse("postgres://h:99999/db").is_err()); // 端口越界
        assert!(parse("").is_err());
    }
}
