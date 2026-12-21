use anyhow::{Result, anyhow};
use std::net::IpAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl IpCidr {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(anyhow!("CIDR entry cannot be empty"));
        }

        if let Some((addr_str, prefix_str)) = s.split_once('/') {
            let addr: IpAddr = addr_str
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid IP address in CIDR '{s}'"))?;
            let prefix: u8 = prefix_str
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid prefix length in CIDR '{s}'"))?;
            Self::from_addr_prefix(addr, prefix, s)
        } else {
            let addr: IpAddr = s
                .parse()
                .map_err(|_| anyhow!("invalid IP or CIDR entry '{s}'"))?;
            let prefix = match addr {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            Self::from_addr_prefix(addr, prefix, s)
        }
    }

    fn from_addr_prefix(addr: IpAddr, prefix: u8, raw: &str) -> Result<Self> {
        match addr {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    return Err(anyhow!("IPv4 prefix length must be 0..=32 in '{raw}'"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    return Err(anyhow!("IPv6 prefix length must be 0..=128 in '{raw}'"));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let normalized = normalize_ip(ip);
        match (self, normalized) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & *mask) == *network,
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & *mask) == *network,
            // Allow matching raw IPv4-mapped IPv6 rules if a user explicitly wrote `::ffff:...`.
            (Self::V6 { network, mask }, IpAddr::V4(v4)) => {
                let mapped = u128::from(v4.to_ipv6_mapped());
                (mapped & *mask) == *network
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IpAllowlist {
    entries: Vec<IpCidr>,
}

impl IpAllowlist {
    pub fn parse(raw_entries: &[String]) -> Result<Self> {
        let mut entries = Vec::with_capacity(raw_entries.len());
        for raw in raw_entries {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            entries.push(IpCidr::parse(trimmed)?);
        }
        Ok(Self { entries })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        self.entries.iter().any(|cidr| cidr.contains(ip))
    }
}

/// Convert IPv4-mapped IPv6 addresses (`::ffff:192.168.1.1`) to plain IPv4.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_ipv4_ipv6_and_mapped_addresses() {
        let list = IpAllowlist::parse(&[
            "127.0.0.1".into(),
            "10.0.0.0/8".into(),
            "192.168.1.0/24".into(),
            "fd00::/8".into(),
            "::1/128".into(),
        ])
        .unwrap();

        assert!(list.contains("127.0.0.1".parse().unwrap()));
        assert!(!list.contains("127.0.0.2".parse().unwrap()));
        assert!(list.contains("10.42.9.1".parse().unwrap()));
        assert!(list.contains("192.168.1.200".parse().unwrap()));
        assert!(!list.contains("192.168.2.1".parse().unwrap()));
        assert!(list.contains("::ffff:192.168.1.55".parse().unwrap()));
        assert!(list.contains("fd12:3456::1".parse().unwrap()));
        assert!(list.contains("::1".parse().unwrap()));
        assert!(!list.contains("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn rejects_invalid_cidr_entries() {
        assert!(IpCidr::parse("192.168.1.0/33").is_err());
        assert!(IpCidr::parse("fd00::/129").is_err());
        assert!(IpCidr::parse("not-an-ip").is_err());
        assert!(IpCidr::parse("10.0.0.0/abc").is_err());
    }
}
