//! Loopback address used by agy at launch, before a call host is running.

pub(crate) const MIC_ENV: &str = "ANTIGRAVITY_MIC";

pub(crate) fn mic_address() -> String {
    let port = voice_port(std::env::var("HERDR_VOICE_PORT").ok().as_deref());
    format!("127.0.0.1:{port}")
}

fn voice_port(value: Option<&str>) -> u16 {
    value
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&port| port != 0)
        .unwrap_or(47130)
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
