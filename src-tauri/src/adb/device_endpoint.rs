use std::net::IpAddr;

use serde::Serialize;

use super::error::AdbError;

const MAX_HOST_LENGTH: usize = 253;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEndpoint {
    host: String,
    port: u16,
}

impl DeviceEndpoint {
    pub fn parse(host: &str, port: &str) -> Result<Self, AdbError> {
        if host.is_empty()
            || host.len() > MAX_HOST_LENGTH
            || host
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            || host.contains(['/', '\\', '@', '?', '#', '%'])
            || host.contains("://")
        {
            return Err(invalid_endpoint());
        }

        let port = if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid_endpoint());
        } else {
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(invalid_endpoint)?
        };

        let normalized = if let Ok(ip) = host.parse::<IpAddr>() {
            ip.to_string()
        } else {
            validate_hostname(host)?;
            host.to_ascii_lowercase()
        };

        Ok(Self {
            host: normalized,
            port,
        })
    }

    /// Parses only canonical tracker serials with an explicit TCP port.
    pub fn from_serial(serial: &str) -> Result<Self, AdbError> {
        let (host, port) = if let Some(rest) = serial.strip_prefix('[') {
            let (host, port) = rest.split_once("]:").ok_or_else(invalid_endpoint)?;
            if host.contains(']') {
                return Err(invalid_endpoint());
            }
            (host, port)
        } else {
            let (host, port) = serial.rsplit_once(':').ok_or_else(invalid_endpoint)?;
            if host.contains(':') {
                return Err(invalid_endpoint());
            }
            (host, port)
        };
        Self::parse(host, port)
    }

    pub fn protocol_address(&self) -> String {
        if self.host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6()) {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }
}

fn validate_hostname(host: &str) -> Result<(), AdbError> {
    if host.len() > MAX_HOST_LENGTH || host.ends_with('.') || host.is_empty() {
        return Err(invalid_endpoint());
    }
    let labels: Vec<_> = host.split('.').collect();
    if labels.len() == 4
        && labels
            .iter()
            .all(|label| label.bytes().all(|byte| byte.is_ascii_digit()))
    {
        // A dotted numeric host is intended as IPv4; do not reinterpret an
        // invalid IPv4 address as a DNS name.
        return Err(invalid_endpoint());
    }
    for label in labels {
        if label.is_empty()
            || label.len() > 63
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !label.as_bytes()[0].is_ascii_alphanumeric()
            || !label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
        {
            return Err(invalid_endpoint());
        }
    }
    Ok(())
}

fn invalid_endpoint() -> AdbError {
    AdbError::InvalidConfiguration("Invalid device host or TCP port".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ipv4_ipv6_and_hostnames() {
        assert_eq!(
            DeviceEndpoint::parse("192.0.2.10", "1")
                .unwrap()
                .protocol_address(),
            "192.0.2.10:1"
        );
        assert_eq!(
            DeviceEndpoint::parse("2001:db8::10", "65535")
                .unwrap()
                .protocol_address(),
            "[2001:db8::10]:65535"
        );
        assert_eq!(
            DeviceEndpoint::parse("device.example", "5555")
                .unwrap()
                .protocol_address(),
            "device.example:5555"
        );
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_values() {
        for host in [
            "",
            "device name",
            "https://x",
            "host/path",
            "host:5555",
            "[2001:db8::1]",
            "fe80::1%eth0",
            "-bad.example",
            "999.999.999.999",
        ] {
            assert!(DeviceEndpoint::parse(host, "5555").is_err(), "{host:?}");
        }
        for port in ["", "0", "65536", "+5", " 5", "5x"] {
            assert!(
                DeviceEndpoint::parse("device.example", port).is_err(),
                "{port:?}"
            );
        }
        assert_eq!(
            DeviceEndpoint::from_serial("[2001:db8::10]:5555")
                .unwrap()
                .protocol_address(),
            "[2001:db8::10]:5555"
        );
        assert!(DeviceEndpoint::from_serial("").is_err());
    }
}
