//! Outbound HTTP to a destination a tenant chose.
//!
//! Requests reach only public addresses by default.
//! An operator can allow additional networks with `provider_allowed_networks`.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use ipnet::IpNet;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::error::YorishiroError;

/// Whether `address` belongs to the public internet or to a network an operator allowed.
pub(crate) fn is_permitted(address: IpAddr, allowed: &[IpNet]) -> bool {
    let address = match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    };
    allowed.iter().any(|net| net.contains(&address)) || is_public(address)
}

fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [first, second, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                // Carrier-grade NAT, 100.64.0.0/10.
                || (first == 100 && (64..128).contains(&second)))
        }
        IpAddr::V6(v6) => {
            // NAT64 (64:ff9b::/96) and 6to4 (2002::/16) reach the IPv4 address they embed.
            let octets = v6.octets();
            let embedded = |at: usize| {
                is_public(Ipv4Addr::from(std::array::from_fn(|n| octets[at + n])).into())
            };
            match v6.segments() {
                [0x64, 0xff9b, 0, 0, 0, 0, _, _] => return embedded(12),
                [0x2002, ..] => return embedded(2),
                _ => {}
            }
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local())
        }
    }
}

/// Rejects an address written into `base_url`; a host name is checked when the client resolves it.
pub(crate) fn require_public_host(url: &str, allowed: &[IpNet]) -> Result<(), YorishiroError> {
    let literal = reqwest::Url::parse(url).ok().and_then(|url| {
        url.host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
    });
    if literal.is_some_and(|address| !is_permitted(address, allowed)) {
        return Err(YorishiroError::invalid_input(
            "base_url must name a public address",
            "a private, loopback or link-local address is not reachable; ask an administrator to allow its network",
        ));
    }
    Ok(())
}

struct PublicOnly {
    allowed: Arc<[IpNet]>,
}

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        let allowed = Arc::clone(&self.allowed);
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| is_permitted(address.ip(), &allowed))
                .collect();
            if found.is_empty() {
                return Err("the host resolves only to addresses that are not public".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// One client per timeout and allow-list for the process, so a workspace's provider reuses connections and TLS configuration.
/// Redirects are not followed: each request carries a workspace's bearer key, and following one would re-send it to a host nobody configured.
/// A name is resolved here and refused unless it yields a permitted address, which also stops a name that later points inward.
pub(crate) fn tenant_client(timeout: Duration, allowed: &[IpNet]) -> reqwest::Client {
    type Key = (Duration, Vec<IpNet>);
    static CLIENTS: LazyLock<Mutex<HashMap<Key, reqwest::Client>>> =
        LazyLock::new(Default::default);
    CLIENTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry((timeout, allowed.to_vec()))
        .or_insert_with(|| {
            reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                // A proxy from the environment would resolve the name itself and bypass the address check.
                .no_proxy()
                .dns_resolver(Arc::new(PublicOnly {
                    allowed: allowed.into(),
                }))
                .build()
                .expect("reqwest client configuration is static and always valid")
        })
        .clone()
}
