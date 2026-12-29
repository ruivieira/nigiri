//! Shared address guard and private-address allowlist for `nigiri.net` and
//! `nigiri.git`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock};

use arc_swap::ArcSwap;
use nigiri_config::split_host_port;
use nigiri_providers::http::{DNS_ATTEMPTS, resolve};

pub(crate) const ALLOWLIST_HINT: &str =
    "add it to `net.allowed_private_hosts` in your init.lua to allow it";

/// Reserved IPv4 ranges the standard library has no predicate for.
const RESERVED_V4_NETS: [(Ipv4Addr, u8); 4] = [
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

/// Hosts the user marked as safe to reach on a private address, from
/// `net.allowed_private_hosts`. Process-wide because the guard sits far below
/// the config: every `nigiri.net` and `nigiri.git` call, in any plugin, on any
/// Lua thread, reads the same list, and `/reload` swaps it.
static ALLOWED_PRIVATE_HOSTS: LazyLock<ArcSwap<HostAllowlist>> = LazyLock::new(ArcSwap::default);

/// Applies `net.allowed_private_hosts`. Entries that parse as neither a host,
/// a `host:port`, nor a CIDR range are dropped with a warning.
pub fn set_allowed_private_hosts(entries: &[String]) {
    ALLOWED_PRIVATE_HOSTS.store(Arc::new(HostAllowlist::parse(entries)));
}

pub(crate) fn load_private_allowlist() -> Arc<HostAllowlist> {
    ALLOWED_PRIVATE_HOSTS.load_full()
}

/// Split by how far a rule may be trusted: a name only ever answers for the
/// host written in the URL, a range answers for resolved addresses too.
#[derive(Debug, Default)]
pub(crate) struct HostAllowlist {
    /// Name and the port it is pinned to, `None` for any port.
    pub(crate) names: Vec<(String, Option<u16>)>,
    /// Network address, prefix length, and port as above.
    pub(crate) nets: Vec<(IpAddr, u8, Option<u16>)>,
}

impl HostAllowlist {
    pub(crate) fn parse(entries: &[String]) -> Self {
        let mut list = Self::default();
        for entry in entries {
            if list.add(entry.trim()).is_none() {
                tracing::warn!(
                    entry,
                    "ignoring unparseable net.allowed_private_hosts entry"
                );
            }
        }
        list
    }

    fn add(&mut self, entry: &str) -> Option<()> {
        if let Some((addr, prefix)) = entry.split_once('/') {
            let addr: IpAddr = addr.parse().ok()?;
            let prefix = prefix.parse().ok().filter(|p| *p <= address_bits(addr))?;
            self.nets.push((addr, prefix, None));
            return Some(());
        }
        let (host, port) = split_host_port(entry)?;
        match host.parse::<IpAddr>() {
            Ok(addr) => self.nets.push((addr, address_bits(addr), port)),
            Err(_) => self.names.push((host.to_string(), port)),
        }
        Some(())
    }

    /// Answers for the host in the URL, before any DNS lookup: a name the user
    /// wrote is trusted whatever it resolves to.
    pub(crate) fn allows_host(&self, host: &str, port: u16) -> bool {
        self.names
            .iter()
            .any(|(name, allowed)| port_matches(*allowed, port) && name.eq_ignore_ascii_case(host))
            || host.parse().is_ok_and(|ip| self.allows_ip(ip, port))
    }

    /// Once DNS has spoken only the ranges count, so a name the user did not
    /// write cannot borrow another name's exemption, though it is let through
    /// when it resolves into a range the user opened.
    pub(crate) fn allows_ip(&self, ip: IpAddr, port: u16) -> bool {
        self.nets.iter().any(|(net, prefix, allowed)| {
            port_matches(*allowed, port) && ip_in_net(ip, *net, *prefix)
        })
    }
}

fn port_matches(allowed: Option<u16>, port: u16) -> bool {
    allowed.is_none_or(|allowed| allowed == port)
}

/// Width of the address, which is also the prefix of a rule naming one host.
fn address_bits(ip: IpAddr) -> u8 {
    if ip.is_ipv4() { 32 } else { 128 }
}

/// An IPv4 range also covers the `::ffff:` spelling of an address in it, while
/// an IPv6 range never covers IPv4.
fn ip_in_net(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            leading_bits_match(ip.to_bits().into(), net.to_bits().into(), prefix, u32::BITS)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            leading_bits_match(ip.to_bits(), net.to_bits(), prefix, u128::BITS)
        }
        (IpAddr::V6(ip), IpAddr::V4(_)) => ip
            .to_ipv4_mapped()
            .is_some_and(|ip| ip_in_net(ip.into(), net, prefix)),
        (IpAddr::V4(_), IpAddr::V6(_)) => false,
    }
}

/// `add` refuses a prefix longer than the address, so the shift stays in
/// range, and a `/0` gets its own answer because shifting by the full width
/// would panic.
fn leading_bits_match(ip: u128, net: u128, prefix: u8, width: u32) -> bool {
    prefix == 0 || (ip ^ net) >> (width - u32::from(prefix)) == 0
}

pub(crate) fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || is_reserved_v4(*v4)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(&IpAddr::V4(v4));
            }
            if let Some(v4) = v6.to_ipv4() {
                return is_private_ip(&IpAddr::V4(v4));
            }
            let bytes = v6.octets();
            // fe80::/10 link-local and fec0::/10 site-local. Site-local was
            // deprecated rather than withdrawn, and stacks still route it.
            if bytes[0] == 0xfe && matches!(bytes[1] & 0xc0, 0x80 | 0xc0) {
                return true;
            }
            if bytes[0] & 0xfe == 0xfc {
                return true;
            }
            false
        }
    }
}

fn is_reserved_v4(v4: Ipv4Addr) -> bool {
    RESERVED_V4_NETS
        .iter()
        .any(|(net, prefix)| ip_in_net(v4.into(), (*net).into(), *prefix))
}

/// Resolve a host for the Git HTTP transport with the same private-address
/// guard `nigiri.net` uses. Runs on the caller-provided runtime handle because
/// reqwest invokes the resolver from its own blocking worker thread.
pub(crate) fn resolve_for_git(
    handle: &tokio::runtime::Handle,
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, String> {
    let allowed = load_private_allowlist();
    let name_allowed = allowed.allows_host(host, port);
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_private_ip(&ip) && !allowed.allows_ip(ip, port) {
            return Err(format!(
                "blocked: {ip} is a private/metadata address ({ALLOWLIST_HINT})"
            ));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs = handle
        .block_on(resolve(host, port, DNS_ATTEMPTS))
        .map_err(|e| format!("cannot resolve {host}: {e}"))?;
    if !name_allowed
        && let Some(sa) = addrs
            .iter()
            .find(|sa| is_private_ip(&sa.ip()) && !allowed.allows_ip(sa.ip(), port))
    {
        return Err(format!(
            "blocked: {host} resolves to private address {} ({ALLOWLIST_HINT})",
            sa.ip()
        ));
    }
    if addrs.is_empty() {
        return Err(format!(
            "blocked: {host} resolves to no addresses ({ALLOWLIST_HINT})"
        ));
    }
    Ok(addrs)
}
