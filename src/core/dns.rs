//! 出站 HTTP 的 DNS 适配（Termux / Android）。
//!
//! 背景：给 Android/Termux 用的发布二进制是 `*-linux-musl` 静态链接，musl 的
//! `getaddrinfo` 只认 `/etc/resolv.conf`；而 Android 上没有这个文件（系统解析
//! 走 netd，Termux 把 DNS 放在 `$PREFIX/etc/resolv.conf`）。读不到配置时 musl
//! 回退到 `127.0.0.1:53`，本机并没有本地 DNS，于是每次域名查询白等 5 秒后失败。
//!
//! 这里在「系统 resolv.conf 不可用、但能读到 Termux 的 resolv.conf」时，给
//! reqwest 客户端挂一个内置小解析器：按该文件的 nameserver 直接发 UDP A / AAAA
//! 查询（跟随 CNAME，先查 hosts 文件），不引入新依赖；Termux 之外原样放行。

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// 单个 DNS 服务器一次查询的等待时间（两个 nameserver 串行，留出余量）。
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// CNAME 最多跟几层（正常 CDN 一层，留一层余量）。
const MAX_CNAME_DEPTH: usize = 2;
const QTYPE_A: u16 = 1;
const QTYPE_CNAME: u16 = 5;
const QTYPE_AAAA: u16 = 28;
const QCLASS_IN: u16 = 1;
const DNS_PORT: u16 = 53;
/// 环境变量都缺失时，Termux 的默认前缀。
const TERMUX_PREFIX_DEFAULT: &str = "/data/data/com.termux/files/usr";

static QUERY_ID: AtomicU16 = AtomicU16::new(0x7a31);

/// 把环境适配应用到 reqwest 的 `ClientBuilder` 上；系统 DNS 正常时原样返回。
pub fn configure(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match resolver_for_env() {
        Some(resolver) => builder.dns_resolver(Arc::new(resolver)),
        None => builder,
    }
}

/// 只在「系统没有可用的 resolv.conf + 能读到 Termux 的 resolv.conf」时返回解析器。
fn resolver_for_env() -> Option<TermuxResolver> {
    if !parse_nameservers(&read_text(Path::new("/etc/resolv.conf"))).is_empty() {
        return None;
    }
    let prefix = termux_prefix()?;
    let servers = parse_nameservers(&read_text(&prefix.join("etc/resolv.conf")));
    if servers.is_empty() {
        return None;
    }
    let mut hosts = HashMap::new();
    for path in [PathBuf::from("/etc/hosts"), prefix.join("etc/hosts")] {
        merge_hosts(&read_text(&path), &mut hosts);
    }
    let localhost = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
    hosts.entry("localhost".to_string()).or_insert(localhost);
    Some(TermuxResolver { servers, hosts })
}

fn termux_prefix() -> Option<PathBuf> {
    for key in ["PREFIX", "TERMUX__PREFIX"] {
        if let Some(value) = std::env::var_os(key) {
            let prefix = PathBuf::from(value);
            if prefix.join("etc/resolv.conf").is_file() {
                return Some(prefix);
            }
        }
    }
    let fallback = PathBuf::from(TERMUX_PREFIX_DEFAULT);
    if fallback.join("etc/resolv.conf").is_file() {
        return Some(fallback);
    }
    None
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// 解析 resolv.conf 里的 `nameserver`；跳过回环 / 未指定地址（本机没有本地 DNS）。
fn parse_nameservers(text: &str) -> Vec<IpAddr> {
    let mut servers: Vec<IpAddr> = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut parts = line.split_whitespace();
        if parts.next() != Some("nameserver") {
            continue;
        }
        let Some(ip) = parts.next().and_then(|value| value.parse::<IpAddr>().ok()) else {
            continue;
        };
        if !ip.is_loopback() && !ip.is_unspecified() && !servers.contains(&ip) {
            servers.push(ip);
        }
    }
    servers
}

fn merge_hosts(text: &str, hosts: &mut HashMap<String, Vec<IpAddr>>) {
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        let mut parts = line.split_whitespace();
        let Some(ip) = parts.next().and_then(|value| value.parse::<IpAddr>().ok()) else {
            continue;
        };
        for name in parts {
            let list = hosts.entry(name.to_ascii_lowercase()).or_default();
            if !list.contains(&ip) {
                list.push(ip);
            }
        }
    }
}

#[derive(Debug)]
struct DnsError(String);

impl fmt::Display for DnsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DnsError {}

/// 绑定 Termux resolv.conf 的解析器（`Resolve` 实现见下）。
#[derive(Clone)]
pub struct TermuxResolver {
    servers: Vec<IpAddr>,
    hosts: HashMap<String, Vec<IpAddr>>,
}

impl TermuxResolver {
    async fn resolve_host(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if let Ok(ip) = lower.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        if let Some(ips) = self.hosts.get(&lower).filter(|ips| !ips.is_empty()) {
            return Ok(ips.clone());
        }
        let mut last_error: Option<String> = None;
        for server in &self.servers {
            match lookup_server(*server, &lower).await {
                Ok(ips) => return Ok(ips),
                Err(LookupFail::NotFound(reason)) => return Err(reason),
                Err(LookupFail::Server(reason)) => last_error = Some(reason),
            }
        }
        Err(last_error.unwrap_or_else(|| "没有可用的 DNS 服务器".to_string()))
    }
}

impl reqwest::dns::Resolve for TermuxResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let this = self.clone();
        Box::pin(async move {
            let ips = match this.resolve_host(&host).await {
                Ok(ips) => ips,
                Err(err) => return Err(Box::new(DnsError(err)) as BoxError),
            };
            let mut addrs: Vec<SocketAddr> = Vec::with_capacity(ips.len());
            for ip in ips {
                addrs.push(SocketAddr::new(ip, 0));
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

enum LookupFail {
    NotFound(String),
    Server(String),
}

/// 向单个服务器解析：先 A，再 AAAA；带 CNAME 时按目标重查（有层数上限）。
async fn lookup_server(server: IpAddr, host: &str) -> Result<Vec<IpAddr>, LookupFail> {
    let mut name = host.to_string();
    for _ in 0..=MAX_CNAME_DEPTH {
        let mut cname: Option<String> = None;
        for qtype in [QTYPE_A, QTYPE_AAAA] {
            let reply = match query_server(server, &name, qtype).await {
                Ok(reply) => reply,
                Err(err) => return Err(LookupFail::Server(err)),
            };
            match reply.rcode {
                0 => {
                    if !reply.addrs.is_empty() {
                        return Ok(reply.addrs);
                    }
                    cname = cname.or(reply.cname);
                }
                3 => return Err(LookupFail::NotFound(format!("域名不存在：{name}"))),
                other => return Err(LookupFail::Server(format!("DNS 返回错误码 {other}"))),
            }
        }
        match cname {
            Some(next) if next != name => name = next,
            _ => break,
        }
    }
    Err(LookupFail::NotFound(format!("没有找到 {host} 的地址记录")))
}

async fn query_server(server: IpAddr, name: &str, qtype: u16) -> Result<Reply, String> {
    let bind = match server {
        IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    };
    let socket = match UdpSocket::bind(bind).await {
        Ok(socket) => socket,
        Err(err) => return Err(format!("创建 DNS 套接字失败：{err}")),
    };
    if let Err(err) = socket.connect(SocketAddr::new(server, DNS_PORT)).await {
        return Err(format!("连接 DNS 服务器失败：{err}"));
    }
    let id = next_query_id();
    let packet = build_query(id, name, qtype)?;
    if let Err(err) = socket.send(&packet).await {
        return Err(format!("发送 DNS 查询失败：{err}"));
    }
    let mut buf = [0u8; 512];
    let read = match tokio::time::timeout(QUERY_TIMEOUT, socket.recv(&mut buf)).await {
        Ok(Ok(read)) => read,
        Ok(Err(err)) => return Err(format!("读取 DNS 响应失败：{err}")),
        Err(_) => return Err("等待 DNS 响应超时".to_string()),
    };
    parse_reply(&buf[..read], id)
}

fn next_query_id() -> u16 {
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u16)
        .unwrap_or(0);
    QUERY_ID.fetch_add(0x9e37, Ordering::Relaxed) ^ seed
}

fn build_query(id: u16, name: &str, qtype: u16) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x00]);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    encode_name(name, &mut out)?;
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&QCLASS_IN.to_be_bytes());
    Ok(out)
}

fn encode_name(name: &str, out: &mut Vec<u8>) -> Result<(), String> {
    let trimmed = name.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(format!("域名长度不合法：{name}"));
    }
    for label in trimmed.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(format!("域名标签不合法：{name}"));
        }
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    out.push(0);
    Ok(())
}

struct Reply {
    rcode: u8,
    addrs: Vec<IpAddr>,
    cname: Option<String>,
}

fn parse_reply(msg: &[u8], expect_id: u16) -> Result<Reply, String> {
    if msg.len() < 12 {
        return Err("DNS 响应过短".to_string());
    }
    let id = u16::from_be_bytes([msg[0], msg[1]]);
    if id != expect_id {
        return Err("DNS 响应 id 不匹配".to_string());
    }
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    if flags & 0x8000 == 0 {
        return Err("DNS 响应不是应答".to_string());
    }
    if flags & 0x0200 != 0 {
        return Err("DNS 响应被截断".to_string());
    }
    let rcode = (flags & 0x000f) as u8;
    let qdcount = usize::from(u16::from_be_bytes([msg[4], msg[5]]));
    let ancount = usize::from(u16::from_be_bytes([msg[6], msg[7]]));
    let mut offset = 12;
    for _ in 0..qdcount {
        offset = skip_name(msg, offset)?;
        offset = offset
            .checked_add(4)
            .filter(|end| *end <= msg.len())
            .ok_or_else(|| "DNS 问题区越界".to_string())?;
    }
    let mut addrs = Vec::new();
    let mut cname = None;
    for _ in 0..ancount {
        offset = skip_name(msg, offset)?;
        let rdata_start = offset
            .checked_add(10)
            .filter(|end| *end <= msg.len())
            .ok_or_else(|| "DNS 应答越界".to_string())?;
        let kind = u16::from_be_bytes([msg[offset], msg[offset + 1]]);
        let class = u16::from_be_bytes([msg[offset + 2], msg[offset + 3]]);
        let rdlen = usize::from(u16::from_be_bytes([msg[offset + 8], msg[offset + 9]]));
        let rdata_end = rdata_start
            .checked_add(rdlen)
            .filter(|end| *end <= msg.len())
            .ok_or_else(|| "DNS 应答数据越界".to_string())?;
        if class == QCLASS_IN {
            match kind {
                QTYPE_A if rdlen == 4 => {
                    let mut octets = [0u8; 4];
                    octets.copy_from_slice(&msg[rdata_start..rdata_end]);
                    addrs.push(IpAddr::V4(Ipv4Addr::from(octets)));
                }
                QTYPE_AAAA if rdlen == 16 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&msg[rdata_start..rdata_end]);
                    addrs.push(IpAddr::V6(Ipv6Addr::from(octets)));
                }
                QTYPE_CNAME if rdlen > 0 => {
                    let (name, _) = read_name(msg, rdata_start)?;
                    if !name.is_empty() {
                        cname = Some(name);
                    }
                }
                _ => {}
            }
        }
        offset = rdata_end;
    }
    Ok(Reply {
        rcode,
        addrs,
        cname,
    })
}

/// 跳过（可能带压缩指针的）域名段，返回名字之后的偏移。
fn skip_name(msg: &[u8], start: usize) -> Result<usize, String> {
    let mut offset = start;
    loop {
        let Some(&len) = msg.get(offset) else {
            return Err("DNS 报文名越界".to_string());
        };
        offset += 1;
        match len & 0xc0 {
            0x00 => {
                if len == 0 {
                    return Ok(offset);
                }
                offset += usize::from(len);
                if offset > msg.len() {
                    return Err("DNS 报文名越界".to_string());
                }
            }
            0xc0 => {
                if offset >= msg.len() {
                    return Err("DNS 报文压缩指针越界".to_string());
                }
                // 指针之后名字结束，目标只影响内容不影响后续记录的起点
                return Ok(offset + 1);
            }
            _ => return Err("不支持的 DNS 名称类型".to_string()),
        }
    }
}

/// 读取（可能带压缩指针的）域名；返回小写域名与名字之后的偏移。
fn read_name(msg: &[u8], start: usize) -> Result<(String, usize), String> {
    let mut labels: Vec<String> = Vec::new();
    let mut offset = start;
    let mut end: Option<usize> = None;
    let mut jumps = 0;
    loop {
        let Some(&len) = msg.get(offset) else {
            return Err("DNS 报文名越界".to_string());
        };
        match len & 0xc0 {
            0x00 => {
                offset += 1;
                if len == 0 {
                    end = end.or(Some(offset));
                    break;
                }
                let label_bytes = msg
                    .get(offset..offset + usize::from(len))
                    .ok_or_else(|| "DNS 报文名越界".to_string())?;
                let label = std::str::from_utf8(label_bytes)
                    .map_err(|_| "DNS 名称不是 UTF-8".to_string())?;
                labels.push(label.to_ascii_lowercase());
                offset += usize::from(len);
            }
            0xc0 => {
                let Some(&lo) = msg.get(offset + 1) else {
                    return Err("DNS 报文压缩指针越界".to_string());
                };
                end = end.or(Some(offset + 2));
                jumps += 1;
                if jumps > 16 {
                    return Err("DNS 报文压缩指针成环".to_string());
                }
                offset = (usize::from(len & 0x3f) << 8) | usize::from(lo);
            }
            _ => return Err("不支持的 DNS 名称类型".to_string()),
        }
    }
    Ok((labels.join("."), end.unwrap_or(offset)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_termux_resolv_conf_and_skips_loopback() {
        let text = "# generated\nnameserver 8.8.8.8\nnameserver 8.8.4.4\nnameserver 127.0.0.1\nsearch lan\nnameserver not-an-ip\n";
        assert_eq!(
            parse_nameservers(text),
            vec![
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
                IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4)),
            ]
        );
    }

    #[test]
    fn builds_a_query_with_header_and_labels() {
        let packet = build_query(0x1234, "cdn.jsdelivr.net", QTYPE_A).unwrap();
        assert_eq!(&packet[..4], &[0x12u8, 0x34, 0x01, 0x00]);
        assert_eq!(&packet[4..6], &[0x00u8, 0x01]);
        assert_eq!(packet[12], 3);
        assert_eq!(&packet[13..16], b"cdn");
        assert_eq!(packet[16], 8);
        assert_eq!(&packet[17..25], b"jsdelivr");
        assert_eq!(packet[25], 3);
        assert_eq!(&packet[26..29], b"net");
        assert_eq!(packet[29], 0);
        assert_eq!(&packet[30..34], &[0x00u8, 0x01, 0x00, 0x01]);
        assert!(build_query(1, "bad..name", QTYPE_A).is_err());
    }

    fn push_name(out: &mut Vec<u8>, name: &str) {
        encode_name(name, out).unwrap();
    }

    #[test]
    fn parses_reply_with_cname_and_a_record() {
        let mut msg = Vec::new();
        msg.extend_from_slice(&0x4321u16.to_be_bytes());
        msg.extend_from_slice(&[0x81, 0x80]);
        msg.extend_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&2u16.to_be_bytes());
        msg.extend_from_slice(&[0, 0, 0, 0]);
        push_name(&mut msg, "cdn.example.com");
        msg.extend_from_slice(&QTYPE_A.to_be_bytes());
        msg.extend_from_slice(&QCLASS_IN.to_be_bytes());
        // 第一条：CNAME
        push_name(&mut msg, "cdn.example.com");
        msg.extend_from_slice(&QTYPE_CNAME.to_be_bytes());
        msg.extend_from_slice(&QCLASS_IN.to_be_bytes());
        msg.extend_from_slice(&60u32.to_be_bytes());
        let mut rdata = Vec::new();
        push_name(&mut rdata, "edge.example.com");
        msg.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        msg.extend_from_slice(&rdata);
        // 第二条：A 93.184.216.34
        push_name(&mut msg, "edge.example.com");
        msg.extend_from_slice(&QTYPE_A.to_be_bytes());
        msg.extend_from_slice(&QCLASS_IN.to_be_bytes());
        msg.extend_from_slice(&60u32.to_be_bytes());
        msg.extend_from_slice(&4u16.to_be_bytes());
        msg.extend_from_slice(&[93, 184, 216, 34]);
        let reply = parse_reply(&msg, 0x4321).unwrap();
        assert_eq!(reply.rcode, 0);
        let expected = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
        assert_eq!(reply.addrs, vec![expected]);
        assert_eq!(reply.cname.as_deref(), Some("edge.example.com"));
    }

    #[test]
    fn parses_compressed_answer_name_and_aaaa_record() {
        let mut msg = Vec::new();
        msg.extend_from_slice(&0x0001u16.to_be_bytes());
        msg.extend_from_slice(&[0x81, 0x80]);
        msg.extend_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&1u16.to_be_bytes());
        msg.extend_from_slice(&[0, 0, 0, 0]);
        let question_start = msg.len();
        push_name(&mut msg, "v6.example.com");
        msg.extend_from_slice(&QTYPE_AAAA.to_be_bytes());
        msg.extend_from_slice(&QCLASS_IN.to_be_bytes());
        // 应答名用压缩指针指回问题里的域名（0xC00C）
        msg.extend_from_slice(&[0xc0, question_start as u8]);
        msg.extend_from_slice(&QTYPE_AAAA.to_be_bytes());
        msg.extend_from_slice(&QCLASS_IN.to_be_bytes());
        msg.extend_from_slice(&60u32.to_be_bytes());
        msg.extend_from_slice(&16u16.to_be_bytes());
        let addr: Ipv6Addr = "2001:db8::1".parse().unwrap();
        msg.extend_from_slice(&addr.octets());
        let reply = parse_reply(&msg, 0x0001).unwrap();
        assert_eq!(reply.addrs, vec![IpAddr::V6(addr)]);
        assert!(reply.cname.is_none());
    }

    #[test]
    fn rejects_mismatched_id_and_truncated_reply() {
        let mut msg = vec![0u8; 12];
        msg[..2].copy_from_slice(&0x1111u16.to_be_bytes());
        msg[2] = 0x81;
        assert!(parse_reply(&msg, 0x2222).is_err());
        msg[2] = 0x83; // QR + TC
        assert!(parse_reply(&msg, 0x1111).is_err());
        msg[2] = 0x71; // 没有 QR
        assert!(parse_reply(&msg, 0x1111).is_err());
    }

    #[test]
    fn merges_hosts_aliases_case_insensitively() {
        let mut hosts = HashMap::new();
        merge_hosts("127.0.0.1 localhost\n10.0.0.5 NAS.local nas\n", &mut hosts);
        let nas = vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))];
        assert_eq!(hosts.get("nas.local"), Some(&nas));
        assert_eq!(hosts.get("nas"), Some(&nas));
        assert_eq!(hosts.len(), 2);
    }
}
