//! Fetching a remote file the application didn't choose: `Laravel\Ai\Files\UntrustedUrl`. Only
//! `http` and `https` URLs on public addresses are fetched, the resolved addresses are pinned for
//! the request, redirects are followed by hand and checked the same way, and the body is capped.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt;

use crate::error::AiError;

const MAX_REDIRECTS: usize = 5;
const BLOCKED_HOSTS: [&str; 1] = ["localhost"];
const BLOCKED_HOST_SUFFIXES: [&str; 2] = [".local", ".localhost"];

type Resolver = Arc<dyn Fn(&str) -> Vec<IpAddr> + Send + Sync>;

static RESOLVER: Mutex<Option<Resolver>> = Mutex::new(None);

/// Resolves hosts with `resolver` instead of DNS, such as in tests; `None` restores DNS:
/// `UntrustedUrl::resolveUsing()`.
pub fn resolve_using(resolver: Option<impl Fn(&str) -> Vec<IpAddr> + Send + Sync + 'static>) {
    *RESOLVER.lock().unwrap_or_else(PoisonError::into_inner) = resolver.map(|resolver| Arc::new(resolver) as Resolver);
}

/// A fetched remote file.
pub(crate) struct Fetched {
    pub body: Vec<u8>,
    pub content_type: Option<String>,
}

fn invalid(message: String) -> laravel::Error {
    AiError::InvalidArgument(message).into()
}

/// `UntrustedUrl::fetch()`, failing for a response that isn't successful, like `->throw()`.
pub(crate) async fn fetch(url: &str) -> laravel::Result<Fetched> {
    let config = crate::config::current();
    let kilobytes = config.remote_files.max_size;
    let limit = kilobytes.saturating_mul(1024);
    let mut url = laravel::http::client::reqwest::Url::parse(url)
        .map_err(|_| invalid(format!("The remote file URL [{url}] must use http or https.")))?;
    for _ in 0..=MAX_REDIRECTS {
        let pinned = validate(&url, &config.remote_files.allowed_hosts).await?;
        let mut request = laravel::http::client::get(url.as_str());
        let host = url.host_str().unwrap_or_default().to_owned();
        request = request.configure_transport(move |transport| {
            let transport = transport.redirect(laravel::http::client::reqwest::redirect::Policy::none());
            if pinned.is_empty() {
                transport
            } else {
                transport.resolve_to_addrs(&host, &pinned)
            }
        });
        let response = request.stream().await?;
        if response.redirect()
            && let Some(location) = response
                .header("location")
                .filter(|location| !location.trim().is_empty())
        {
            url = url
                .join(location)
                .map_err(|_| invalid(format!("The remote file URL [{location}] must use http or https.")))?;
            continue;
        }
        let too_large = || {
            invalid(format!(
                "The remote file URL [{url}] exceeds the maximum size of {kilobytes} kilobytes."
            ))
        };
        if response
            .header("content-length")
            .and_then(|length| length.trim().parse::<u64>().ok())
            .is_some_and(|length| length > limit)
        {
            return Err(too_large());
        }
        let status = response.status();
        let content_type = response.header("content-type").map(str::to_owned);
        let mut body = Vec::new();
        let mut chunks = response.chunks();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk?;
            if (body.len() + chunk.len()) as u64 > limit {
                return Err(too_large());
            }
            body.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            return Err(laravel::Error::msg(format!(
                "HTTP request returned status code {}",
                status.as_u16()
            )));
        }
        return Ok(Fetched { body, content_type });
    }
    Err(invalid("The remote file URL redirected too many times.".to_owned()))
}

/// `validate()`: the addresses to pin the request to, none for an allowed host or an IP literal.
async fn validate(
    url: &laravel::http::client::reqwest::Url,
    allowed_hosts: &[String],
) -> laravel::Result<Vec<SocketAddr>> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid(format!("The remote file URL [{url}] must use http or https.")));
    }
    let raw_host = url.host_str().unwrap_or_default();
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if allowed_hosts.iter().any(|allowed| allowed == host) {
        return Ok(Vec::new());
    }
    if host.is_empty()
        || BLOCKED_HOSTS.contains(&host)
        || BLOCKED_HOST_SUFFIXES.iter().any(|suffix| host.ends_with(suffix))
    {
        return Err(invalid(format!(
            "The remote file URL [{url}] points to a blocked host."
        )));
    }
    let literal = host.parse::<IpAddr>().ok();
    let addresses = match literal {
        Some(address) => vec![address],
        None => resolve(host).await,
    };
    if addresses.is_empty() {
        return Err(invalid(format!(
            "The remote file URL [{url}] host could not be resolved."
        )));
    }
    if addresses.iter().any(|address| is_blocked(*address)) {
        return Err(invalid(format!(
            "The remote file URL [{url}] points to a blocked address."
        )));
    }
    if literal.is_some() {
        return Ok(Vec::new());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    Ok(addresses
        .into_iter()
        .map(|address| SocketAddr::new(address, port))
        .collect())
}

async fn resolve(host: &str) -> Vec<IpAddr> {
    let resolver = RESOLVER.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(resolver) = resolver {
        return resolver(host);
    }
    tokio::net::lookup_host((host, 0))
        .await
        .map(|addresses| addresses.map(|address| address.ip()).collect())
        .unwrap_or_default()
}

/// `isBlocked()`: anything outside the global ranges of RFC 6890, as PHP's
/// `FILTER_FLAG_GLOBAL_RANGE`, with NAT64 addresses checked by the IPv4 address they carry.
pub(crate) fn is_blocked(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => !is_global_v4(address),
        IpAddr::V6(address) => {
            let segments = address.segments();
            // 64:ff9b::/96, the well-known NAT64 prefix.
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let octets = address.octets();
                return !is_global_v4(Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]));
            }
            // 64:ff9b:1::/48, the local-use NAT64 prefix.
            if segments[..3] == [0x64, 0xff9b, 1] {
                return true;
            }
            if let Some(mapped) = address.to_ipv4_mapped() {
                return !is_global_v4(mapped);
            }
            !is_global_v6(address)
        }
    }
}

fn in_v4(address: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
    u32::from(address) & mask == u32::from(Ipv4Addr::from(network)) & mask
}

fn is_global_v4(address: Ipv4Addr) -> bool {
    const NOT_GLOBAL: [([u8; 4], u32); 15] = [
        ([0, 0, 0, 0], 8),
        ([10, 0, 0, 0], 8),
        ([100, 64, 0, 0], 10),
        ([127, 0, 0, 0], 8),
        ([169, 254, 0, 0], 16),
        ([172, 16, 0, 0], 12),
        ([192, 0, 0, 0], 24),
        ([192, 0, 2, 0], 24),
        ([192, 88, 99, 0], 24),
        ([192, 168, 0, 0], 16),
        ([198, 18, 0, 0], 15),
        ([198, 51, 100, 0], 24),
        ([203, 0, 113, 0], 24),
        ([224, 0, 0, 0], 4),
        ([240, 0, 0, 0], 4),
    ];
    !NOT_GLOBAL
        .iter()
        .any(|(network, prefix)| in_v4(address, *network, *prefix))
}

fn in_v6(address: Ipv6Addr, network: Ipv6Addr, prefix: u32) -> bool {
    let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
    u128::from(address) & mask == u128::from(network) & mask
}

fn is_global_v6(address: Ipv6Addr) -> bool {
    const NOT_GLOBAL: [(u128, u32); 11] = [
        (0, 128),                                        // ::
        (1, 128),                                        // ::1
        (0x0000_0000_0000_0000_0000_ffff_0000_0000, 96), // ::ffff:0:0/96
        (0x0100_0000_0000_0000_0000_0000_0000_0000, 64), // 100::/64
        (0x2001_0000_0000_0000_0000_0000_0000_0000, 23), // 2001::/23
        (0x2001_0db8_0000_0000_0000_0000_0000_0000, 32), // 2001:db8::/32
        (0x2002_0000_0000_0000_0000_0000_0000_0000, 16), // 2002::/16
        (0xfc00_0000_0000_0000_0000_0000_0000_0000, 7),  // fc00::/7
        (0xfe80_0000_0000_0000_0000_0000_0000_0000, 10), // fe80::/10
        (0xfec0_0000_0000_0000_0000_0000_0000_0000, 10), // fec0::/10
        (0xff00_0000_0000_0000_0000_0000_0000_0000, 8),  // ff00::/8
    ];
    !NOT_GLOBAL
        .iter()
        .any(|(network, prefix)| in_v6(address, Ipv6Addr::from(*network), *prefix))
}

#[cfg(test)]
mod tests {
    use super::is_blocked;

    #[test]
    fn private_and_reserved_addresses_are_blocked() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
        ] {
            assert!(is_blocked(address.parse().unwrap()), "{address}");
        }
        for address in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "64:ff9b::808:808"] {
            assert!(!is_blocked(address.parse().unwrap()), "{address}");
        }
    }
}
