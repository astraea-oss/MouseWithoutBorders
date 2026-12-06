//! Network artwork (media plan M3): opt-in with `[media]
//! fetch_remote_artwork = true`, off by default.
//!
//! A player's art URL could point anywhere, including services on this
//! computer or the LAN, so the fetch must not become a way to reach them:
//!
//! - `https` only, no cookies, no proxy, no referer.
//! - Every address is checked where it's used: names resolve through
//!   [`PublicResolver`], which hands the connector only public addresses, so
//!   the check covers the address actually connected to, on the first request
//!   and after every redirect. URLs naming an address directly are checked by
//!   [`check_url`], before the request and on each redirect.
//! - At most 3 redirects, 2 MiB, 5 s, and two fetches at once.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::{
    Url,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect,
};
use tokio::sync::Semaphore;

pub(crate) const MAX_BYTES: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REDIRECTS: usize = 3;
const MAX_CONCURRENT: usize = 2;

/// What destinations are allowed. Tests relax it to reach a local server.
#[derive(Debug, Clone, Default)]
struct Policy {
    allow_http: bool,
    /// Non-public addresses allowed anyway (tests only).
    allowed: Vec<IpAddr>,
}

impl Policy {
    fn address_allowed(&self, ip: IpAddr) -> bool {
        is_public(ip) || self.allowed.contains(&ip)
    }

    fn check_url(&self, url: &Url) -> Result<(), String> {
        match url.scheme() {
            "https" => {}
            "http" if self.allow_http => {}
            other => return Err(format!("artwork over {other} isn't fetched")),
        }
        let Some(host) = url.host_str() else {
            return Err("artwork URL has no host".into());
        };
        // IPv6 literals keep their brackets in `host_str`.
        let literal = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .ok();
        match literal {
            Some(ip) if !self.address_allowed(ip) => {
                Err(format!("artwork host {ip} isn't a public address"))
            }
            _ => Ok(()),
        }
    }
}

/// Fetches artwork bytes for the thumbnailer.
#[derive(Clone)]
pub(crate) struct ArtFetcher {
    client: reqwest::Client,
    policy: Arc<Policy>,
    slots: Arc<Semaphore>,
}

impl ArtFetcher {
    pub fn new() -> Result<Self> {
        Self::with_policy(Policy::default())
    }

    fn with_policy(policy: Policy) -> Result<Self> {
        let policy = Arc::new(policy);
        let redirects = Arc::clone(&policy);
        let client = reqwest::Client::builder()
            .https_only(!policy.allow_http)
            .no_proxy()
            .referer(false)
            .timeout(TIMEOUT)
            .user_agent("edge-kvm")
            .dns_resolver(Arc::new(PublicResolver {
                policy: Arc::clone(&policy),
            }))
            .redirect(redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                match redirects.check_url(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(reason) => attempt.error(reason),
                }
            }))
            .build()
            .context("couldn't build the artwork client")?;
        Ok(Self {
            client,
            policy,
            slots: Arc::new(Semaphore::new(MAX_CONCURRENT)),
        })
    }

    /// The image bytes at `url`, within the limits.
    pub async fn fetch(&self, url: &str) -> Result<Vec<u8>> {
        let url = Url::parse(url).context("bad artwork URL")?;
        if let Err(reason) = self.policy.check_url(&url) {
            bail!(reason);
        }
        let _slot = self.slots.acquire().await?;
        let response = self.client.get(url).send().await?.error_for_status()?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BYTES as u64)
        {
            bail!("artwork is larger than {MAX_BYTES} bytes");
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() + chunk.len() > MAX_BYTES {
                bail!("artwork is larger than {MAX_BYTES} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// Resolves names, keeping only addresses the policy allows. If none are
/// left, the connection fails.
struct PublicResolver {
    policy: Arc<Policy>,
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = Arc::clone(&self.policy);
        let host = name.as_str().to_string();
        Box::pin(async move {
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|address| policy.address_allowed(address.ip()))
                .collect();
            if resolved.is_empty() {
                return Err(format!("{host} has no public address").into());
            }
            Ok(Box::new(resolved.into_iter()) as Addrs)
        })
    }
}

/// Whether `ip` is a public unicast address: not loopback, private,
/// link-local, unique-local, shared (CGNAT), documentation, multicast,
/// broadcast or unspecified, including IPv4 inside IPv6.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let first = ip.segments()[0];
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                // fc00::/7 unique local
                || first & 0xfe00 == 0xfc00
                // fe80::/10 link local
                || first & 0xffc0 == 0xfe80
                // 2001:db8::/32 documentation
                || (first == 0x2001 && ip.segments()[1] == 0x0db8)
                // ::/96 IPv4-compatible, 64:ff9b::/96 NAT64 to anything
                || ip.segments()[..6] == [0; 6]
                || (first == 0x0064 && ip.segments()[1] == 0xff9b))
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_documentation()
        || a == 0
        // 100.64.0.0/10 shared address space
        || (a == 100 && (64..128).contains(&b))
        // 198.18.0.0/15 benchmarking, 240.0.0.0/4 reserved
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240)
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!is_public(blocked.parse().unwrap()), "{blocked}");
        }
        for allowed in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(is_public(allowed.parse().unwrap()), "{allowed}");
        }
    }

    #[tokio::test]
    async fn non_https_and_private_literals_are_refused_before_connecting() {
        let fetcher = ArtFetcher::new().unwrap();
        for url in [
            "http://example.com/a.png",
            "file:///etc/passwd",
            "https://127.0.0.1/a.png",
            "https://[::1]/a.png",
            "https://192.168.1.1/a.png",
        ] {
            assert!(fetcher.fetch(url).await.is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn names_resolving_to_loopback_are_refused() {
        let resolver = PublicResolver {
            policy: Arc::default(),
        };
        let name: Name = "localhost".parse().unwrap();
        assert!(resolver.resolve(name).await.is_err());
    }

    /// A one-shot HTTP server answering every request with `response`.
    async fn serve(address: &str, response: String) -> SocketAddr {
        let listener = TcpListener::bind(address).await.unwrap();
        let local = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        local
    }

    /// The test server sits on 127.0.0.2, which the test policy allows;
    /// its redirects to other loopback addresses must still be refused.
    async fn relaxed() -> ArtFetcher {
        ArtFetcher::with_policy(Policy {
            allow_http: true,
            allowed: vec!["127.0.0.2".parse().unwrap()],
        })
        .unwrap()
    }

    #[tokio::test]
    async fn redirects_to_loopback_are_refused() {
        let secret = serve(
            "127.0.0.1:0",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret".into(),
        )
        .await;
        let fetcher = relaxed().await;
        for target in [
            format!("http://127.0.0.1:{}/", secret.port()),
            format!("http://localhost:{}/", secret.port()),
        ] {
            let redirector = serve(
                "127.0.0.2:0",
                format!("HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"),
            )
            .await;
            let result = fetcher.fetch(&format!("http://{redirector}/art")).await;
            assert!(result.is_err(), "followed a redirect to {target}");
        }
    }

    #[tokio::test]
    async fn oversized_bodies_and_too_many_redirects_are_refused() {
        let fetcher = relaxed().await;
        let ok = serve(
            "127.0.0.2:0",
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc".into(),
        )
        .await;
        assert_eq!(
            fetcher.fetch(&format!("http://{ok}/")).await.unwrap(),
            b"abc"
        );

        let big = serve(
            "127.0.0.2:0",
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_BYTES + 1
            ),
        )
        .await;
        assert!(fetcher.fetch(&format!("http://{big}/")).await.is_err());

        let unannounced = serve(
            "127.0.0.2:0",
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}",
                "x".repeat(MAX_BYTES + 1)
            ),
        )
        .await;
        assert!(
            fetcher
                .fetch(&format!("http://{unannounced}/"))
                .await
                .is_err()
        );

        let listener = TcpListener::bind("127.0.0.2:0").await.unwrap();
        let looping = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{looping}/again\r\nContent-Length: 0\r\n\r\n"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        assert!(fetcher.fetch(&format!("http://{looping}/")).await.is_err());
    }
}
