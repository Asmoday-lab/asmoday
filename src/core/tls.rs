//! 内置 HTTPS（`[server.ssl]`）：rustls（ring）TLS 监听器。
//!
//! 设计取舍：
//! - 复用依赖树里已有的 rustls + ring（reqwest / librqbit 已引入），不引入第二套
//!   加密后端；`Cargo.toml` 里关闭了 rustls 默认的 aws-lc-rs（C 构建）。
//! - 证书与私钥只支持 PEM；`cert_path` 可以是完整证书链（中间证书按顺序附在叶证书后）。
//! - TLS 监听与证书在启动时确定：开关 SSL / 换证书需要重启进程，热重载会应用其余
//!   配置并输出一条 WARN。
//! - 不内置 ACME：证书由用户自行签发（Let's Encrypt / 云厂商）后放到这两个路径。

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::serve::Listener;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::core::config::SslConfig;

/// 单次 TLS 握手超时：慢/恶意连接不会长期占着握手任务（握手完成后不受此限）。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// 同时进行的握手上限；超过后 accept 循环等待，让内核 backlog 吸收突发连接。
const MAX_HANDSHAKES: usize = 256;
/// 已握手、等待 axum 取走的连接队列容量。
const READY_QUEUE: usize = 128;

/// 用 `[server.ssl]` 的证书 / 私钥构造 TLS acceptor。
///
/// 失败信息带上文件路径与阶段（读取 / 解析 / 匹配），启动日志直接可定位。
pub fn acceptor(ssl: &SslConfig, runtime_dir: &Path) -> Result<TlsAcceptor, String> {
    let cert_path = resolve_path(&ssl.cert_path, runtime_dir);
    let key_path = resolve_path(&ssl.key_path, runtime_dir);

    let cert_bytes = std::fs::read(&cert_path)
        .map_err(|e| format!("读取 TLS 证书 {} 失败: {e}", cert_path.display()))?;
    let certs = CertificateDer::pem_slice_iter(&cert_bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析 TLS 证书 {} 失败: {e}", cert_path.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "TLS 证书 {} 中没有 CERTIFICATE 段（需要 PEM 格式）",
            cert_path.display()
        ));
    }

    let key_bytes = std::fs::read(&key_path)
        .map_err(|e| format!("读取 TLS 私钥 {} 失败: {e}", key_path.display()))?;
    let key = PrivateKeyDer::from_pem_slice(&key_bytes)
        .map_err(|e| format!("解析 TLS 私钥 {} 失败: {e}", key_path.display()))?;

    let mut config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS 证书与私钥不匹配或无效: {e}"))?;
    // axum 未启用 http2 特性：ALPN 只宣告 http/1.1，避免客户端协商到 h2 后
    // 把 HTTP/2 preface 当请求行解析。
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// 证书路径：绝对路径原样使用；相对路径按程序目录（config.toml / data 的落点）解析。
fn resolve_path(raw: &str, runtime_dir: &Path) -> PathBuf {
    let path = PathBuf::from(raw.trim());
    if path.is_absolute() {
        path
    } else {
        runtime_dir.join(path)
    }
}

/// 给 axum 用的 TLS 监听器：后台并发握手，只把成功的 `TlsStream` 交给 `axum::serve`。
pub struct TlsListener {
    local_addr: SocketAddr,
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, acceptor: TlsAcceptor) -> io::Result<Self> {
        let local_addr = tcp.local_addr()?;
        let (ready_tx, ready) = mpsc::channel(READY_QUEUE);
        let handshake_slots = Arc::new(Semaphore::new(MAX_HANDSHAKES));

        tokio::spawn(async move {
            loop {
                let (stream, addr) = match tcp.accept().await {
                    Ok(pair) => pair,
                    Err(err) => {
                        // 与 axum 自带 TcpListener 的处理一致：连接级错误直接重试，
                        // 其它（如 EMFILE）打日志并退避，避免 accept 忙循环。
                        if !is_connection_error(&err) {
                            crate::log_warn!("TLS accept error: {err}");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        continue;
                    }
                };
                let Ok(slot) = handshake_slots.clone().acquire_owned().await else {
                    return;
                };
                let _ = stream.set_nodelay(true);
                let acceptor = acceptor.clone();
                let ready_tx = ready_tx.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            // axum 侧已结束（正常退出）时发送失败，丢弃这条连接即可
                            let _ = ready_tx.send((tls, addr)).await;
                        }
                        Ok(Err(err)) => {
                            crate::log_debug!("TLS handshake failed from {addr}: {err}");
                        }
                        Err(_) => {
                            crate::log_debug!("TLS handshake timed out from {addr}");
                        }
                    }
                });
            }
        });

        Ok(Self { local_addr, ready })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(pair) => pair,
            // 后台任务只在运行时结束时消失；这里挂起而不是忙循环。
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

fn is_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试专用自签证书与私钥（P-256，仅用于单测，无任何机密用途）。
    const TEST_CERT: &str = r#"-----BEGIN CERTIFICATE-----
MIIBgzCCASmgAwIBAgIUU8B3fpzWTaaRFfJNqNCgTDFpjtwwCgYIKoZIzj0EAwIw
FzEVMBMGA1UEAwwMYXNtb2RheS10ZXN0MB4XDTI3MDEwMjA1Mzk1MVoXDTM2MTIz
MDA1Mzk1MVowFzEVMBMGA1UEAwwMYXNtb2RheS10ZXN0MFkwEwYHKoZIzj0CAQYI
KoZIzj0DAQcDQgAEa0oGxMLyMGEg7PIigylpYccNLtRmf/DyZBxgM98NaQdZdJ2Q
ygKZ0IQ+I/w8a253fWpq2869t+dyxMwWAq0+1KNTMFEwHQYDVR0OBBYEFFjK+Jzr
khfYBaGr9xzPDz7ET5kdMB8GA1UdIwQYMBaAFFjK+JzrkhfYBaGr9xzPDz7ET5kd
MA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIgO19T0UUD2UiR5q+m
1Lyj+sdOqMQVxHaQoPaY6g8VlToCIQCZFeK1r2y98J2xE/ga2m9lcQitsM/Qbb4U
m9ajCXNTkQ==
-----END CERTIFICATE-----
"#;
    const TEST_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQga9vttbUpx2a/uRRj
DRWwPBBf76kgyAa63xr34zUWlQ+hRANCAARrSgbEwvIwYSDs8iKDKWlhxw0u1GZ/
8PJkHGAz3w1pB1l0nZDKApnQhD4j/Dxrbnd9amrbzr2353LEzBYCrT7U
-----END PRIVATE KEY-----
"#;

    fn scratch(tag: &str) -> PathBuf {
        let dir = crate::core::test_scratch_dir().join(format!("tls-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn resolve_path_keeps_absolute_and_joins_relative() {
        let base = Path::new("/opt/asmoday");
        let abs = std::env::temp_dir().join("asmoday-tls-abs.pem");
        let abs_str = abs.to_string_lossy();
        assert_eq!(resolve_path(&abs_str, base), abs);
        assert_eq!(
            resolve_path("certs/cert.pem", base),
            base.join("certs/cert.pem")
        );
        assert_eq!(
            resolve_path("  certs/key.pem  ", base),
            base.join("certs/key.pem")
        );
    }

    #[test]
    fn acceptor_loads_pem_certificate_and_key() {
        let dir = scratch("ok");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, TEST_CERT).unwrap();
        std::fs::write(&key, TEST_KEY).unwrap();
        let ssl = SslConfig {
            enabled: true,
            cert_path: cert.to_string_lossy().into_owned(),
            key_path: key.to_string_lossy().into_owned(),
        };
        acceptor(&ssl, &dir).expect("valid PEM cert/key should build an acceptor");
    }

    #[test]
    fn acceptor_reports_missing_and_mismatched_files() {
        let dir = scratch("bad");
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, TEST_CERT).unwrap();
        std::fs::write(&key, TEST_KEY).unwrap();

        let missing = SslConfig {
            enabled: true,
            cert_path: dir.join("nope.pem").to_string_lossy().into_owned(),
            key_path: key.to_string_lossy().into_owned(),
        };
        let err = acceptor(&missing, &dir)
            .err()
            .expect("missing cert must fail");
        assert!(err.contains("nope.pem"), "{err}");

        let mismatched = SslConfig {
            enabled: true,
            cert_path: cert.to_string_lossy().into_owned(),
            key_path: cert.to_string_lossy().into_owned(),
        };
        let err = acceptor(&mismatched, &dir)
            .err()
            .expect("wrong key must fail");
        assert!(err.contains("TLS 私钥"), "{err}");
    }
}
