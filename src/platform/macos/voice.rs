use std::net::SocketAddr;
use std::process::Command;

pub(in crate::platform) fn peer_pid(peer: SocketAddr, local: SocketAddr) -> Option<u32> {
    let output = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-iTCP", "-sTCP:ESTABLISHED", "-Fpn"])
        .output()
        .ok()?;
    let name = format!("n{peer}->{local}");
    let mut pid = None;
    for line in std::str::from_utf8(&output.stdout).ok()?.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok();
        } else if line == name {
            return pid;
        }
    }
    None
}
