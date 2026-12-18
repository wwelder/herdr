//! Loopback address used by agy at launch, before a call host is running.

pub(crate) const MIC_ENV: &str = "ANTIGRAVITY_MIC";

pub(crate) const PORT_ENV: &str = "HERDR_VOICE_PORT";
pub(crate) const DEFAULT_PORT: u16 = 47130;

pub(crate) fn mic_address() -> String {
    format!("127.0.0.1:{}", configured_port())
}

/// The voice port from `HERDR_VOICE_PORT`, or 47130 when it is unset or not a
/// nonzero TCP port. Panes, `agent.start` and the call host all use this.
pub(crate) fn configured_port() -> u16 {
    voice_port(std::env::var(PORT_ENV).ok().as_deref())
}

fn voice_port(value: Option<&str>) -> u16 {
    value
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&port| port != 0)
        .unwrap_or(DEFAULT_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nonzero_tcp_ports_override_the_default() {
        for value in [None, Some(""), Some("0"), Some("65536"), Some("bad")] {
            assert_eq!(voice_port(value), 47130);
        }
        assert_eq!(voice_port(Some("1")), 1);
        assert_eq!(voice_port(Some("65535")), 65535);
    }
}
