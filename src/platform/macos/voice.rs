use std::net::SocketAddr;
use std::process::Command;

pub(in crate::platform) fn peer_pid(
    peer: SocketAddr,
    local: SocketAddr,
    agent_pid: u32,
) -> Option<u32> {
    // Restrict output to this connection's ephemeral port. Both ends can
    // appear, so still require the exact client-to-listener direction.
    let output = Command::new("/usr/sbin/lsof")
        .args([
            "-nP",
            "-a",
            "-p",
            &agent_pid.to_string(),
            &format!("-iTCP:{}", peer.port()),
            "-sTCP:ESTABLISHED",
            "-Fpn",
        ])
        .output()
        .ok()?;
    parse_peer(&String::from_utf8_lossy(&output.stdout), peer, local)
}

fn parse_peer(rows: &str, peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    let mut pid = None;
    for line in rows.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok().filter(|pid| *pid > 1);
        } else if let Some((client, host)) = line.strip_prefix('n').and_then(|n| n.split_once("->"))
        {
            let address = |s: &str| {
                s.parse::<SocketAddr>()
                    .ok()
                    .map(|addr| SocketAddr::new(addr.ip().to_canonical(), addr.port()))
            };
            if address(client) == Some(peer)
                && host.split_whitespace().next().and_then(address) == Some(local)
            {
                return pid;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_lsof_requires_both_endpoints_in_the_client_direction() {
        let peer = "127.0.0.1:50123".parse().unwrap();
        let local = "127.0.0.1:47130".parse().unwrap();
        let unrelated =
            "p12\nn127.0.0.1:47130->127.0.0.1:50123\np15\nn127.0.0.1:50123->127.0.0.1:47131\n";
        assert_eq!(parse_peer(unrelated, peer, local), None);
        for row in [
            "127.0.0.1:50123->127.0.0.1:47130",
            "[::ffff:127.0.0.1]:50123->[::ffff:127.0.0.1]:47130 (ESTABLISHED)",
        ] {
            assert_eq!(
                parse_peer(&format!("{unrelated}p25\nn{row}\n"), peer, local),
                Some(25)
            );
        }
    }
}
