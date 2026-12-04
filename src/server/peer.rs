//! Find the program on the other end of a loopback TCP connection (#64), the
//! way `ss -p` does: the socket's uid and inode from /proc/net/tcp, then the
//! processes holding that inode. Only processes of this user can be read.

use std::net::{IpAddr, SocketAddr};

/// The uid and inode of the socket whose local end is `local` and whose
/// remote end is `remote`.
pub fn tcp_socket(local: SocketAddr, remote: SocketAddr) -> Option<(u32, u64)> {
    let table = match local.ip() {
        IpAddr::V4(_) => "/proc/net/tcp",
        IpAddr::V6(_) => "/proc/net/tcp6",
    };
    let text = std::fs::read_to_string(table).ok()?;
    find(&text, local, remote)
}

fn find(table: &str, local: SocketAddr, remote: SocketAddr) -> Option<(u32, u64)> {
    let (want_local, want_remote) = (hex(local), hex(remote));
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10
            || !fields[1].eq_ignore_ascii_case(&want_local)
            || !fields[2].eq_ignore_ascii_case(&want_remote)
        {
            return None;
        }
        Some((fields[7].parse().ok()?, fields[9].parse().ok()?))
    })
}

/// An address as the kernel prints it: each 32-bit word of the address in
/// host byte order, then the port.
fn hex(addr: SocketAddr) -> String {
    let words: Vec<u32> = match addr.ip() {
        IpAddr::V4(ip) => vec![u32::from_ne_bytes(ip.octets())],
        IpAddr::V6(ip) => ip
            .octets()
            .chunks(4)
            .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect(),
    };
    let mut text: String = words.iter().map(|word| format!("{word:08X}")).collect();
    text.push_str(&format!(":{:04X}", addr.port()));
    text
}

/// Every readable process holding socket `inode` open. A nonzero inode only;
/// a socket in TIME_WAIT has none.
pub fn socket_owners(inode: u64) -> Vec<u32> {
    if inode == 0 {
        return Vec::new();
    }
    let target = format!("socket:[{inode}]");
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    procs
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                fds.flatten().any(|fd| {
                    std::fs::read_link(fd.path())
                        .is_ok_and(|link| link.as_os_str() == target.as_str())
                })
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn finds_this_process_on_the_other_end_of_a_loopback_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, peer) = listener.accept().unwrap();
        let (uid, inode) = tcp_socket(peer, server.local_addr().unwrap()).unwrap();
        assert_eq!(uid, crate::ipc::uid());
        assert!(socket_owners(inode).contains(&std::process::id()));
        drop(client);
    }

    #[test]
    fn matches_the_kernel_format() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
                     0: 0100007F:1EC6 0100007F:A1B2 01 00000000:00000000 00:00000000 00000000  1000        0 4242 1\n";
        let local: SocketAddr = "127.0.0.1:7878".parse().unwrap();
        let remote: SocketAddr = "127.0.0.1:41394".parse().unwrap();
        if cfg!(target_endian = "little") {
            assert_eq!(find(table, local, remote), Some((1000, 4242)));
        }
        assert_eq!(find(table, remote, local), None);
    }
}
