//! 网络工具的共享策略：SSRF 防护、域名允许/阻止、大小限制。
//!
//! 使用者：`API` 的 `native.net.download`、发送前的媒体下载与 `WebFetch`。
//!
//! 防护顺序：
//! 1. 协议只允许 http/https；
//! 2. 域名允许/阻止列表（阻止优先）；
//! 3. 解析出的每个地址都必须是公网地址（拒绝 loopback/私网/链路本地/未指定）；
//! 4. 重定向最多 3 次，每次重新检查地址与域名；
//! 5. 读取上限由调用方给出，超过即中止。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;

/// 一次下载 / 抓取的策略。
#[derive(Debug, Clone)]
pub struct NetPolicy {
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub max_bytes: u64,
    pub max_redirects: usize,
    pub timeout_secs: u64,
    /// 仅测试用：允许 loopback/私网地址，并跳过公网 DNS 解析器。
    pub allow_private: bool,
}

impl Default for NetPolicy {
    fn default() -> Self {
        Self {
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            max_bytes: 512 * 1024 * 1024,
            max_redirects: 3,
            timeout_secs: 60,
            allow_private: false,
        }
    }
}

/// 只返回公网地址的 DNS 解析器。
///
/// `resolve_public` 在请求前解析一次，但 reqwest 连接时会再次解析；攻击者可以
/// 用 DNS rebinding 让第二次解析落到内网。把过滤下沉到连接层即可闭合这个
/// TOCTOU 窗口。
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })?
                .filter(|address| is_public_ip(address.ip()))
                .collect::<Vec<_>>();
            if addresses.is_empty() {
                return Err("host resolves only to non-public addresses".into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

impl NetPolicy {
    /// 构造 reqwest 客户端（重定向策略在 `check_hop` 之外由调用方逐跳检查）。
    ///
    /// 必须 `no_proxy()`：reqwest 默认读取 `HTTP(S)_PROXY` / `ALL_PROXY`，走代理时
    /// 目标域名由代理解析，[`PublicOnlyResolver`] 根本不会被调用，连接层的公网
    /// 过滤就失效了（只剩请求前那次可被 DNS rebinding 绕过的预检）。
    pub(crate) fn client(&self) -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(self.timeout_secs.max(1)))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if !self.allow_private {
            builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
        }
        builder.build().map_err(|error| error.to_string())
    }

    /// 校验 URL 的协议与域名；不解析 DNS。
    pub(crate) fn check_url(&self, raw: &str) -> Result<Url, String> {
        let url = Url::parse(raw).map_err(|error| format!("invalid URL: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("only http and https URLs are allowed".to_owned());
        }
        let host = url
            .host_str()
            .ok_or_else(|| "URL has no host".to_owned())?
            .trim_end_matches('.')
            .to_ascii_lowercase();

        for blocked in &self.blocked_domains {
            if domain_matches(&host, blocked) {
                return Err(format!("domain {host} is blocked"));
            }
        }
        if !self.allowed_domains.is_empty()
            && !self
                .allowed_domains
                .iter()
                .any(|allowed| domain_matches(&host, allowed))
        {
            return Err(format!("domain {host} is not in the allowed list"));
        }
        Ok(url)
    }

    /// 解析并校验每个 IP；拒绝非公网地址。
    pub(crate) async fn resolve_public(&self, url: &Url) -> Result<(), String> {
        if self.allow_private {
            return Ok(());
        }
        let host = url.host_str().ok_or_else(|| "URL has no host".to_owned())?;
        if let Ok(ip) = host.parse::<IpAddr>() {
            return if is_public_ip(ip) {
                Ok(())
            } else {
                Err(format!("address {ip} is not public"))
            };
        }
        let port = url.port_or_known_default().unwrap_or(443);
        let addresses = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| format!("DNS lookup for {host} timed out"))?
        .map_err(|error| format!("cannot resolve {host}: {error}"))?;
        let mut any = false;
        for address in addresses {
            any = true;
            if !is_public_ip(address.ip()) {
                return Err(format!(
                    "{host} resolves to a non-public address ({})",
                    address.ip()
                ));
            }
        }
        if !any {
            return Err(format!("{host} did not resolve to any address"));
        }
        Ok(())
    }

    /// 跟随有限次重定向，每一跳都重新校验。
    pub(crate) async fn send(
        &self,
        client: &reqwest::Client,
        url: Url,
        method: reqwest::Method,
        headers: reqwest::header::HeaderMap,
        body: Option<serde_json::Value>,
    ) -> Result<reqwest::Response, String> {
        let mut current = url;
        for _ in 0..=self.max_redirects {
            self.resolve_public(&current).await?;
            let mut request = client
                .request(method.clone(), current.clone())
                .headers(headers.clone());
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|error| error.to_string())?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| "redirect without a Location header".to_owned())?;
                let next = current
                    .join(location)
                    .map_err(|error| format!("invalid redirect target: {error}"))?;
                // 重定向同样要过协议与域名检查。
                current = self.check_url(next.as_str())?;
                continue;
            }
            return Ok(response);
        }
        Err("too many redirects".to_owned())
    }
}

/// 域名匹配：相等或以 `.domain` 结尾。
fn domain_matches(host: &str, rule: &str) -> bool {
    let rule = rule.trim().trim_start_matches('.').to_ascii_lowercase();
    host == rule || host.ends_with(&format!(".{rule}"))
}

/// 是否为公网地址。
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            // IPv4-mapped / 6to4 / NAT64 里可能藏着内网 IPv4，先还原再判断。
            if let Some(v4) = embedded_v4(v6) {
                return is_public_v4(v4);
            }
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_unique_local_v6(v6)
                && !is_link_local_v6(v6)
        }
    }
}

fn is_public_v4(v4: std::net::Ipv4Addr) -> bool {
    let octets = v4.octets();
    // 100.64.0.0/10（CGNAT）在 std 里不算 private，但同样不是公网。
    let cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    !v4.is_private()
        && !v4.is_loopback()
        && !v4.is_link_local()
        && !v4.is_unspecified()
        && !v4.is_broadcast()
        && !v4.is_documentation()
        && !v4.is_multicast()
        && !cgnat
}

/// 从 IPv6 地址里取出嵌入的 IPv4（mapped / 6to4 / NAT64 well-known prefix）。
fn embedded_v4(ip: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return Some(mapped);
    }
    let segments = ip.segments();
    let octets = ip.octets();
    if segments[0] == 0x2002 {
        return Some(std::net::Ipv4Addr::new(
            octets[2], octets[3], octets[4], octets[5],
        ));
    }
    if segments[0] == 0x0064
        && segments[1] == 0xff9b
        && segments[2..6].iter().all(|segment| *segment == 0)
    {
        return Some(std::net::Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        ));
    }
    None
}

fn is_unique_local_v6(ip: std::net::Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

fn is_link_local_v6(ip: std::net::Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// 读取响应体到内存，超过 `max_bytes` 立即中止。返回内容与 `Content-Type`。
///
/// 只适合小响应；可能很大的下载用 [`LimitedBody`] 边收边写（`API native.net.download`）。
pub async fn read_limited(
    response: reqwest::Response,
    max_bytes: u64,
) -> Result<(Vec<u8>, String), String> {
    let mut body = LimitedBody::new(response, max_bytes)?;
    let mut out = Vec::new();
    while let Some(chunk) = body.next_chunk().await? {
        out.extend_from_slice(chunk.as_ref());
    }
    Ok((out, body.content_type))
}

/// 有字节上限的响应体：逐段拉取，累计超过上限立即报错。
///
/// 声明的 `Content-Length` 已经超限时在创建时就报错，一个字节都不读；没有声明或声明
/// 不实时按实际字节数判断，超限的那一段不会交出去。
pub struct LimitedBody {
    response: reqwest::Response,
    max_bytes: u64,
    /// 已交出的字节数。
    received: u64,
    /// 响应的 `Content-Type`；缺省为 `application/octet-stream`。
    pub content_type: String,
}

impl LimitedBody {
    /// 检查声明长度并记下 `Content-Type`。
    pub fn new(response: reqwest::Response, max_bytes: u64) -> Result<Self, String> {
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        if let Some(length) = response.content_length()
            && length > max_bytes
        {
            return Err(format!(
                "response is {length} bytes; the limit is {max_bytes}"
            ));
        }
        Ok(Self {
            response,
            max_bytes,
            received: 0,
            content_type,
        })
    }

    /// 下一段；读完返回 `None`。
    pub async fn next_chunk(&mut self) -> Result<Option<impl AsRef<[u8]> + use<>>, String> {
        let Some(chunk) = self
            .response
            .chunk()
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        self.received = self.received.saturating_add(chunk.len() as u64);
        if self.received > self.max_bytes {
            return Err(format!(
                "response exceeded the {}-byte limit",
                self.max_bytes
            ));
        }
        Ok(Some(chunk))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ip_filter() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("fc00::1".parse().unwrap()));
        // 嵌在 IPv6 里的内网 IPv4 不能当成公网。
        for ip in [
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "2002:7f00:0001::1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(is_public_ip("::ffff:8.8.8.8".parse().unwrap()));
        // CGNAT 100.64.0.0/10。
        assert!(!is_public_ip("100.64.0.1".parse().unwrap()));
        assert!(!is_public_ip("100.127.255.254".parse().unwrap()));
        assert!(is_public_ip("100.63.0.1".parse().unwrap()));
    }

    #[test]
    fn domain_rules() {
        let policy = NetPolicy {
            allowed_domains: vec!["example.com".to_owned()],
            blocked_domains: vec!["evil.example.com".to_owned()],
            ..NetPolicy::default()
        };
        assert!(policy.check_url("https://example.com/a").is_ok());
        assert!(policy.check_url("https://sub.example.com/a").is_ok());
        assert!(policy.check_url("https://evil.example.com/a").is_err());
        // 末尾带点的完全限定域名指向同一个主机，不能绕过阻止列表。
        assert!(policy.check_url("https://evil.example.com./a").is_err());
        assert!(policy.check_url("https://other.com/a").is_err());
        assert!(policy.check_url("file:///etc/passwd").is_err());
    }

    #[tokio::test]
    async fn dns_resolver_filters_private_literals() {
        use reqwest::dns::Resolve;
        use std::str::FromStr;

        let resolver = PublicOnlyResolver;
        let private = reqwest::dns::Name::from_str("127.0.0.1").unwrap();
        assert!(resolver.resolve(private).await.is_err());
    }

    #[test]
    fn blocked_wins_over_allowed() {
        let policy = NetPolicy {
            allowed_domains: vec!["example.com".to_owned()],
            blocked_domains: vec!["bad.example.com".to_owned()],
            ..NetPolicy::default()
        };
        assert!(policy.check_url("https://bad.example.com").is_err());
    }
}
