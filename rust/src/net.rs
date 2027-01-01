//! Requests to the internet.
use crate::cfg::{cfg, env};
use crate::{debug, warn};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{redirect, Client, RequestBuilder, Response};
use serde_json::Value;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub const USER_AGENT: &str = "audiobookshelf (+https://audiobookshelf.org)";

/// Addresses on the internet. Links in feeds and covers must not lead to devices at home.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19)))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public(v4.into());
            }
            let s = ip.segments();
            // 64:ff9b::/96 and 2002::/16 contain an address of the other kind
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                return is_public(IpAddr::from([(s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8]));
            }
            if s[0] == 0x2002 {
                return is_public(IpAddr::from([(s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8]));
            }
            (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && (s[1] == 0xdb8 || s[1] == 0))
        }
    }
}

fn may_be_private(host: &str) -> bool {
    cfg().ssrf_allow.as_ref().is_some_and(|hosts| hosts.is_empty() || hosts.iter().any(|h| h == host))
}

/// Checks a host that is given as a number. Names are checked by the resolver.
fn check_host(url: &url::Url) -> Result<(), String> {
    let host = url.host_str().unwrap_or("");
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        _ => return Ok(()),
    };
    if is_public(ip) || may_be_private(host) { Ok(()) } else { Err(format!("Call to {host} is blocked.")) }
}

struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed: Vec<SocketAddr> = found.into_iter().filter(|a| is_public(a.ip()) || may_be_private(&host)).collect();
            if allowed.is_empty() {
                return Err(format!("Call to {host} is blocked.").into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

fn build(public_only: bool) -> Client {
    let mut builder = Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(1)
        .redirect(redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > 10 {
                return attempt.error("too many redirects");
            }
            match check_host(attempt.url()) {
                Err(message) if public_only => attempt.error(message),
                _ => attempt.follow(),
            }
        }));
    if public_only {
        builder = builder.dns_resolver(Arc::new(PublicOnly));
    }
    for cert in extra_certificates() {
        builder = builder.add_root_certificate(cert);
    }
    builder.build().expect("the options are valid")
}

/// The same variable as for the Node version, for networks with their own certificates
fn extra_certificates() -> Vec<reqwest::Certificate> {
    let Some(path) = env("NODE_EXTRA_CA_CERTS") else { return vec![] };
    let found = std::fs::read(&path).map_err(anyhow::Error::from).and_then(|pem| Ok(reqwest::Certificate::from_pem_bundle(&pem)?));
    found.inspect_err(|err| warn!("[Server] Certificates in \"{path}\" can not be used: {err:#}")).unwrap_or_default()
}

/// For addresses that come from somebody else. Devices at home can not be reached.
fn guarded() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| build(true))
}

/// For services that are fixed in this program or were entered by an admin
pub fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| build(false))
}

/// A GET request to an address that comes from somebody else
pub fn get_guarded(url: &str) -> Result<RequestBuilder> {
    let url = url::Url::parse(url).context("Invalid URL")?;
    if !["http", "https"].contains(&url.scheme()) {
        bail!("Invalid URL");
    }
    check_host(&url).map_err(anyhow::Error::msg)?;
    Ok(guarded().get(url))
}

/// The answer as JSON, or an error for every status except 2xx
pub async fn json_of(request: RequestBuilder, timeout: Duration) -> Result<Value> {
    let response = request.timeout(timeout).send().await.map_err(short)?;
    let status = response.status();
    if !status.is_success() {
        bail!("Request failed with status code {}", status.as_u16());
    }
    let bytes = response.bytes().await.map_err(short)?;
    serde_json::from_slice(&bytes).context("The answer is not JSON")
}

/// Errors of this library contain the address, which can have secrets in it
pub fn short(err: reqwest::Error) -> anyhow::Error {
    let err = err.without_url();
    let mut text = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(next) = source {
        text = format!("{text}: {next}");
        source = next.source();
    }
    anyhow::Error::msg(text)
}

/// Writes the answer into a file. Without new data for `patience` the download ends.
pub async fn save(mut response: Response, path: &str, patience: Duration, mut progress: impl FnMut(u64)) -> Result<u64> {
    response = response.error_for_status().map_err(short)?;
    let length = response.content_length();
    let mut file = tokio::fs::File::create(path).await.with_context(|| format!("Failed to write \"{path}\""))?;
    let mut size = 0u64;
    let mut stream = response.bytes_stream();
    let outcome = loop {
        match tokio::time::timeout(patience, stream.next()).await {
            Err(_) => break Err(anyhow::Error::msg(format!("timeout of {}ms exceeded", patience.as_millis()))),
            Ok(None) => break Ok(()),
            Ok(Some(Err(err))) => break Err(short(err)),
            Ok(Some(Ok(bytes))) => {
                if let Err(err) = file.write_all(&bytes).await {
                    break Err(err.into());
                }
                size += bytes.len() as u64;
                progress(size);
            }
        }
    };
    let outcome = match outcome {
        Ok(()) => file.flush().await.map_err(anyhow::Error::from),
        err => err,
    };
    let outcome = match outcome {
        Ok(()) if length.is_some_and(|l| l != size) => Err(anyhow::Error::msg("The connection ended too early")),
        other => other,
    };
    drop(file);
    if let Err(err) = outcome {
        let _ = tokio::fs::remove_file(path).await;
        return Err(err);
    }
    Ok(size)
}

/// Saves a picture from an address that was entered or found
pub async fn download_image(url: &str, path: &str) -> Result<()> {
    debug!("[fileUtils] Downloading file to {path}");
    let response = get_guarded(url)?.timeout(Duration::from_secs(120)).send().await.map_err(short)?;
    let kind = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if response.status().is_success() && (!kind.starts_with("image/") || kind.starts_with("image/svg+xml")) {
        bail!("Invalid content type \"{kind}\"");
    }
    save(response, path, Duration::from_secs(30), |_| {}).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses() {
        for ip in ["8.8.8.8", "2606:4700::1111", "::ffff:1.1.1.1"] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "192.168.1.5", "10.0.0.1", "172.20.0.1", "169.254.169.254", "0.0.0.0", "100.64.0.1", "::1", "fe80::1", "fc00::1", "::ffff:127.0.0.1", "64:ff9b::7f00:1", "2002:7f00:1::", "224.0.0.1"] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }
}
