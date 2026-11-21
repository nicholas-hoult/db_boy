//! SSH 隧道：调用系统 `ssh -N -L`，沿用用户的 ssh 配置、agent 和硬件密钥（与 DBDelve 同思路，不自带 SSH 库）。
//!
//! 为什么单独测：参数拼错会表现为隧道起不来或静默连到错误主机；端口选择错误会和别的服务冲突。

use serde::{Deserialize, Serialize};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// 私钥路径；为空则交给 ssh agent / 默认密钥
    pub key_path: Option<String>,
}

impl SshConfig {
    pub fn new(host: impl Into<String>) -> Self {
        Self { host: host.into(), port: 22, user: String::new(), key_path: None }
    }

    /// 生成 ssh 参数：`-N -L 127.0.0.1:本地端口:远端主机:远端端口 [user@]host`
    pub fn args(&self, local_port: u16, remote_host: &str, remote_port: u16) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "-N".into(),
            "-L".into(),
            format!("127.0.0.1:{local_port}:{remote_host}:{remote_port}"),
            "-p".into(),
            self.port.to_string(),
            "-o".into(),
            "ExitOnForwardFailure=yes".into(),
            "-o".into(),
            "ServerAliveInterval=30".into(),
            "-o".into(),
            "BatchMode=yes".into(), // 不弹交互式密码提示（GUI 里无处可输）
            "-o".into(),
            "StrictHostKeyChecking=accept-new".into(),
        ];
        if let Some(k) = self.key_path.as_deref().filter(|k| !k.is_empty()) {
            a.push("-i".into());
            a.push(k.to_string());
            a.push("-o".into());
            a.push("IdentitiesOnly=yes".into());
        }
        a.push(if self.user.is_empty() { self.host.clone() } else { format!("{}@{}", self.user, self.host) });
        a
    }
}

/// 向系统要一个空闲的本地端口
pub fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// 运行中的隧道；Drop 时杀掉 ssh 进程。
pub struct Tunnel {
    child: Child,
    pub local_port: u16,
}

impl Tunnel {
    /// 启动并等待本地端口可连（最多 15 秒）。
    pub fn start(cfg: &SshConfig, remote_host: &str, remote_port: u16) -> Result<Tunnel, String> {
        let local_port = free_port().map_err(|e| e.to_string())?;
        let mut child = Command::new("ssh")
            .args(cfg.args(local_port, remote_host, remote_port))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| sqlkit::errcode::coded(format!("无法启动 ssh：{e}"), "err.ssh_spawn", &[&e.to_string()]))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let mut err = String::new();
                if let Some(mut s) = child.stderr.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut err);
                }
                return Err(sqlkit::errcode::coded(format!("SSH 隧道退出（{status}）：{}", err.trim()), "err.ssh_exit", &[&status.to_string(), err.trim()]));
            }
            if TcpStream::connect_timeout(&([127, 0, 0, 1], local_port).into(), Duration::from_millis(200)).is_ok() {
                return Ok(Tunnel { child, local_port });
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err(sqlkit::errcode::coded("SSH 隧道 15 秒内未就绪", "err.ssh_timeout", &[]));
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_forward_to_remote_and_use_user_at_host_last() {
        let mut c = SshConfig::new("bastion.example.com");
        c.user = "deploy".into();
        c.port = 2222;
        let a = c.args(54321, "db.internal", 5432);
        assert!(a.windows(2).any(|w| w == ["-L", "127.0.0.1:54321:db.internal:5432"]));
        assert!(a.windows(2).any(|w| w == ["-p", "2222"]));
        assert_eq!(a.last().unwrap(), "deploy@bastion.example.com");
        assert!(a.contains(&"-N".to_string()));
        assert!(a.contains(&"ExitOnForwardFailure=yes".to_string()), "端口转发失败必须让 ssh 退出，否则界面会一直等");
        assert!(a.contains(&"BatchMode=yes".to_string()), "GUI 里不能弹交互式密码提示");
    }

    #[test]
    fn key_path_adds_identity_and_identities_only() {
        let mut c = SshConfig::new("h");
        c.key_path = Some("/keys/id".into());
        let a = c.args(1, "x", 2);
        assert!(a.windows(2).any(|w| w == ["-i", "/keys/id"]));
        assert!(a.contains(&"IdentitiesOnly=yes".to_string()));
        assert_eq!(a.last().unwrap(), "h"); // 没有 user 就不带 @
    }

    /// 真实的 ssh：连一个没人监听的端口、一个必然解析失败的域名，报错文字要能被归类出提示。
    /// 机器上没装 ssh 时跳过（报「无法启动 ssh」）。
    #[test]
    fn real_ssh_failures_get_a_hint() {
        for (host, port, want) in [("127.0.0.1", 1u16, "hint.refused"), ("no-such-host.invalid", 22, "hint.dns")] {
            let mut c = SshConfig::new(host);
            c.port = port;
            let Err(e) = Tunnel::start(&c, "db.internal", 5432) else { panic!("不可能连上 {host}") };
            let plain = sqlkit::errcode::plain(&e);
            if plain.contains("无法启动 ssh") {
                return;
            }
            assert_eq!(sqlkit::hint::connect_hint(&plain), Some(want), "{host}:{port} 的真实 ssh 报错没被归类：{plain}");
        }
    }

    #[test]
    fn blank_key_path_is_ignored() {
        let mut c = SshConfig::new("h");
        c.key_path = Some(String::new());
        assert!(!c.args(1, "x", 2).contains(&"-i".to_string()));
    }

    #[test]
    fn free_port_is_usable() {
        let p = free_port().unwrap();
        assert!(p > 0);
        assert!(TcpListener::bind(("127.0.0.1", p)).is_ok());
    }

    #[test]
    fn start_fails_fast_when_ssh_cannot_connect() {
        // 连一个不会有 ssh 服务的本地端口：应当报错返回，而不是挂死 15 秒以上
        let mut c = SshConfig::new("127.0.0.1");
        c.port = free_port().unwrap();
        let t = Instant::now();
        let r = Tunnel::start(&c, "127.0.0.1", 5432);
        assert!(r.is_err());
        assert!(t.elapsed() < Duration::from_secs(20));
    }
}
