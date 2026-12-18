use std::net::SocketAddr;

/// Look up the client socket, not the accepted socket owned by this host.
/// agy may use an IPv4-mapped IPv6 socket to dial our IPv4 listener.
pub(in crate::platform) fn peer_pid(
    peer: SocketAddr,
    local: SocketAddr,
    agent_pid: u32,
) -> Option<u32> {
    let (SocketAddr::V4(peer), SocketAddr::V4(local)) = (peer, local) else {
        return None;
    };
    let inode = [
        ("/proc/net/tcp", ""),
        ("/proc/net/tcp6", "0000000000000000FFFF0000"),
    ]
    .into_iter()
    .find_map(|(path, prefix)| {
        let src = format!(
            "{prefix}{:08X}:{:04X}",
            u32::from_ne_bytes(peer.ip().octets()),
            peer.port()
        );
        let dst = format!(
            "{prefix}{:08X}:{:04X}",
            u32::from_ne_bytes(local.ip().octets()),
            local.port()
        );
        std::fs::read_to_string(path).ok()?.lines().find_map(|row| {
            let mut cols = row.split_ascii_whitespace().skip(1);
            if cols.next()? != src || cols.next()? != dst || cols.next()? != "01" {
                return None;
            }
            cols.nth(5)?.parse::<u64>().ok().filter(|inode| *inode != 0)
        })
    })?;
    let target = std::path::PathBuf::from(format!("socket:[{inode}]"));
    let owns_socket = |pid: u32| {
        std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|entry| std::fs::read_link(entry.path()).is_ok_and(|link| link == target))
        })
    };
    // agy normally opens both sockets itself. Avoid a full procfs walk
    // on the latency-sensitive path, retaining the lookup for helpers.
    if owns_socket(agent_pid) {
        return Some(agent_pid);
    }
    if owns_socket(std::process::id()) {
        return Some(std::process::id());
    }
    std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| owns_socket(*pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_lookup_finds_client_on_ephemeral_loopback_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = std::net::TcpStream::connect(addr).unwrap();
        let (_host, peer) = listener.accept().unwrap();
        assert_eq!(
            peer_pid(peer, addr, std::process::id()),
            Some(std::process::id())
        );
        assert_eq!(
            crate::platform::voice_peer_in_pane(peer, addr, std::process::id()),
            Some(true)
        );
        assert_eq!(
            crate::platform::voice_peer_in_pane(peer, addr, u32::MAX),
            Some(false)
        );
    }
}
