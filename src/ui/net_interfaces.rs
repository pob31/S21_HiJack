use std::net::{Ipv4Addr, SocketAddr};
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;

use tracing::{info, warn};

/// Target SO_RCVBUF/SO_SNDBUF for the high-volume Mode 3 proxy sockets.
/// The OS may clamp this (Linux: net.core.rmem_max / wmem_max); the actual size
/// achieved is logged so a clamp is visible.
pub const PROXY_SOCKET_BUFFER_BYTES: usize = 4 * 1024 * 1024; // 4 MB

/// A discovered network interface with its name and IPv4 address.
#[derive(Clone, Debug)]
pub struct NetInterface {
    pub name: String,
    pub ip: Ipv4Addr,
}

impl NetInterface {
    pub fn label(&self) -> String {
        format!("{} ({})", self.name, self.ip)
    }
}

/// Enumerate all active IPv4 network interfaces, sorted by name.
/// Filters out loopback (127.x.x.x) and link-local (169.254.x.x).
///
/// The Setup tab calls this every frame, so the OS query is cached for one
/// second: cheap enough per frame, fresh enough to pick up a hub that was
/// just plugged in.
pub fn list_interfaces() -> Vec<NetInterface> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static CACHE: Mutex<Option<(Instant, Vec<NetInterface>)>> = Mutex::new(None);
    const TTL: Duration = Duration::from_secs(1);

    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, list)) = cache.as_ref() {
        if at.elapsed() < TTL {
            return list.clone();
        }
    }
    let mut list = enumerate_interfaces();
    list.sort_by(|a, b| a.name.cmp(&b.name).then(a.ip.cmp(&b.ip)));
    *cache = Some((Instant::now(), list.clone()));
    list
}

#[cfg(unix)]
fn enumerate_interfaces() -> Vec<NetInterface> {
    let mut result = Vec::new();

    unsafe {
        let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifaddrs) != 0 {
            return result;
        }

        let mut current = ifaddrs;
        while !current.is_null() {
            let ifa = &*current;
            if !ifa.ifa_addr.is_null() {
                let family = (*ifa.ifa_addr).sa_family as i32;
                if family == libc::AF_INET {
                    let addr = ifa.ifa_addr as *const libc::sockaddr_in;
                    let ip = Ipv4Addr::from(u32::from_be((*addr).sin_addr.s_addr));
                    let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                        .to_string_lossy()
                        .to_string();

                    // Skip loopback and link-local
                    if !ip.is_loopback() && !ip.is_link_local() {
                        result.push(NetInterface { name, ip });
                    }
                }
            }
            current = ifa.ifa_next;
        }
        libc::freeifaddrs(ifaddrs);
    }

    result
}

/// Windows: every adapter that is up, with each of its IPv4 unicast
/// addresses, named by its friendly name ("Ethernet 3", "Wi-Fi").
#[cfg(windows)]
fn enumerate_interfaces() -> Vec<NetInterface> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let mut result = Vec::new();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;

    // u64 elements keep the buffer aligned for the structs written into it.
    // 16 KB is Microsoft's recommended first try; retry with the size the
    // call asks for if adapters were added in between.
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64>;
    let mut attempts = 0;
    loop {
        buf = vec![0u64; (size as usize).div_ceil(8)];
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if ret == NO_ERROR {
            break;
        }
        attempts += 1;
        if ret != ERROR_BUFFER_OVERFLOW || attempts >= 3 {
            warn!(error = ret, "GetAdaptersAddresses failed");
            return result;
        }
    }

    unsafe {
        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = &*adapter;
            if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                let name = wide_to_string(a.FriendlyName);
                let mut unicast = a.FirstUnicastAddress;
                while !unicast.is_null() {
                    let u = &*unicast;
                    let sa = u.Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                        if !ip.is_loopback() && !ip.is_link_local() {
                            result.push(NetInterface {
                                name: name.clone(),
                                ip,
                            });
                        }
                    }
                    unicast = u.Next;
                }
            }
            adapter = a.Next;
        }
    }

    result
}

/// A NUL-terminated UTF-16 string from the OS, as a Rust `String`.
#[cfg(windows)]
unsafe fn wide_to_string(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the caller passes a valid NUL-terminated UTF-16 string.
    unsafe {
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

/// Find the interface name for a given IP address.
pub fn interface_for_ip(ip: &str) -> Option<String> {
    list_interfaces()
        .into_iter()
        .find(|i| i.ip.to_string() == ip)
        .map(|i| i.name)
}

/// Create a tokio UDP socket bound to `bind_addr`, optionally pinned to a specific
/// network interface. The interface binding is set BEFORE bind() to ensure the very
/// first packet goes out the correct interface.
///
/// On macOS: uses `IP_BOUND_IF` with the interface index.
/// On Linux: uses `SO_BINDTODEVICE` with the interface name.
///
/// A port in use is an error. `SO_REUSEADDR` used to be set, and on a UDP
/// socket it lets a second copy of the app take the port, and the packets,
/// from the first without either of them noticing.
pub async fn create_bound_udp_socket(
    bind_addr: SocketAddr,
    interface_name: Option<&str>,
) -> std::io::Result<tokio::net::UdpSocket> {
    create_bound_udp_socket_inner(bind_addr, interface_name, None).await
}

/// Like `create_bound_udp_socket` but requests an enlarged SO_RCVBUF/SO_SNDBUF
/// (`buffer_bytes`). Used by the Mode 3 proxy, where the console's initial flood
/// can overflow the default OS receive buffer and silently drop datagrams
/// (matrix/bus route responses going missing on the first connection).
pub async fn create_bound_udp_socket_buffered(
    bind_addr: SocketAddr,
    interface_name: Option<&str>,
    buffer_bytes: usize,
) -> std::io::Result<tokio::net::UdpSocket> {
    create_bound_udp_socket_inner(bind_addr, interface_name, Some(buffer_bytes)).await
}

/// How long a bind waits for a port in use, and how often it tries. The
/// connection just closed lets go of its ports a moment after Disconnect.
const PORT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
const PORT_RETRY: std::time::Duration = std::time::Duration::from_millis(50);

async fn create_bound_udp_socket_inner(
    bind_addr: SocketAddr,
    interface_name: Option<&str>,
    buffer_bytes: Option<usize>,
) -> std::io::Result<tokio::net::UdpSocket> {
    let give_up = tokio::time::Instant::now() + PORT_WAIT;
    loop {
        match try_bind_udp_socket(bind_addr, interface_name, buffer_bytes) {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if tokio::time::Instant::now() >= give_up {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!(
                            "UDP port {} is already in use on this computer, by another \
                             program or a second S21 HiJack",
                            bind_addr.port()
                        ),
                    ));
                }
                tokio::time::sleep(PORT_RETRY).await;
            }
            result => return result,
        }
    }
}

fn try_bind_udp_socket(
    bind_addr: SocketAddr,
    interface_name: Option<&str>,
    buffer_bytes: Option<usize>,
) -> std::io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;

    // Set interface binding BEFORE bind
    if let Some(iface) = interface_name {
        set_interface_binding(&socket, iface)?;
    }

    // Enlarge the kernel socket buffers BEFORE bind so they apply from the very
    // first datagram. The OS may clamp the request (Linux caps at
    // net.core.rmem_max / wmem_max and reports ~2x the request internally); we
    // read back the actual sizes and log them so an operator can see when a
    // clamp leaves them too small. set_* failures are non-fatal — the socket
    // still works at the default size, just more prone to drops under a flood.
    if let Some(target) = buffer_bytes {
        if let Err(e) = socket.set_recv_buffer_size(target) {
            warn!(target, "Failed to set SO_RCVBUF: {e}");
        }
        if let Err(e) = socket.set_send_buffer_size(target) {
            warn!(target, "Failed to set SO_SNDBUF: {e}");
        }
        let actual_rcv = socket.recv_buffer_size().unwrap_or(0);
        let actual_snd = socket.send_buffer_size().unwrap_or(0);
        info!(
            requested = target,
            actual_rcvbuf = actual_rcv,
            actual_sndbuf = actual_snd,
            "Proxy socket buffer sizes (raise net.core.rmem_max/wmem_max if actual << requested)"
        );
        if actual_rcv < target {
            warn!(
                requested = target,
                actual = actual_rcv,
                "SO_RCVBUF clamped by OS — raise sysctl net.core.rmem_max to reduce UDP drops under flood"
            );
        }
    }

    socket.bind(&bind_addr.into())?;
    socket.set_nonblocking(true)?;

    let std_socket: std::net::UdpSocket = socket.into();
    let tokio_socket = tokio::net::UdpSocket::from_std(std_socket)?;

    if let Some(iface) = interface_name {
        info!(
            interface = iface,
            local_addr = %tokio_socket.local_addr()?,
            "Socket bound to interface {iface} (IP_BOUND_IF set before bind)"
        );
    }

    Ok(tokio_socket)
}

/// Set the platform-specific interface binding on a raw socket (before bind).
#[cfg(target_os = "macos")]
fn set_interface_binding(socket: &socket2::Socket, interface_name: &str) -> std::io::Result<()> {
    const IP_BOUND_IF: libc::c_int = 25;

    let ifname = std::ffi::CString::new(interface_name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let ifindex = unsafe { libc::if_nametoindex(ifname.as_ptr()) };
    if ifindex == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Interface not found: {interface_name}"),
        ));
    }

    let ret = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            IP_BOUND_IF,
            &ifindex as *const u32 as *const libc::c_void,
            std::mem::size_of::<u32>() as libc::socklen_t,
        )
    };

    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }

    info!(interface_name, ifindex, "IP_BOUND_IF set before bind");
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_interface_binding(socket: &socket2::Socket, interface_name: &str) -> std::io::Result<()> {
    socket.bind_device(Some(interface_name.as_bytes()))?;
    info!(interface_name, "SO_BINDTODEVICE set before bind");
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn set_interface_binding(_socket: &socket2::Socket, interface_name: &str) -> std::io::Result<()> {
    tracing::warn!(
        interface_name,
        "Interface binding not supported on this platform"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit console-link-7: a second app on the same port gets an error
    /// instead of the first one's packets.
    #[tokio::test]
    async fn a_port_in_use_is_refused() {
        let any = "0.0.0.0:0".parse().unwrap();
        let first = create_bound_udp_socket(any, None).await.unwrap();
        let taken = first.local_addr().unwrap();
        let second = create_bound_udp_socket(taken, None).await;
        let e = second.expect_err("the port is in use");
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);
        assert!(e.to_string().contains(&taken.port().to_string()), "{e}");
    }

    /// The port of a connection being closed is waited for.
    #[tokio::test]
    async fn a_port_about_to_be_released_is_waited_for() {
        let any = "127.0.0.1:0".parse().unwrap();
        let first = create_bound_udp_socket(any, None).await.unwrap();
        let addr = first.local_addr().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(first);
        });
        create_bound_udp_socket(addr, None).await.unwrap();
    }

    /// A sender still held after Disconnect, by a macro or a fade, must not
    /// keep the port from the next Connect.
    #[tokio::test]
    async fn a_sender_kept_after_disconnect_does_not_hold_the_port() {
        use tokio_util::sync::CancellationToken;
        let desk = "127.0.0.1:9".parse().unwrap();
        let local = "127.0.0.1:0".parse().unwrap();

        let socket = create_bound_udp_socket(local, None).await.unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);

        let cancel = CancellationToken::new();
        let gp = crate::osc::client::OscClient::new(addr, desk, None)
            .await
            .unwrap();
        let (gp, _rx) = gp.into_parts_with_log(None, cancel.clone());
        cancel.cancel();
        let cancel = CancellationToken::new();
        let pad = crate::osc::ipad_client::IpadClient::new(addr, desk, None)
            .await
            .expect("the GP sender holds the port");
        let (pad, _rx) = pad.into_parts_with_cancel(cancel.clone());
        assert!(gp.send("/console/ping", vec![]).await.is_err());
        cancel.cancel();
        create_bound_udp_socket(addr, None)
            .await
            .expect("the iPad sender holds the port");
        assert!(pad.send("/Console/Name/?", vec![]).await.is_err());
    }

    /// Prints what the OS reports (run with `--nocapture`); asserts only that
    /// loopback and link-local never make it into the list.
    #[test]
    fn list_interfaces_excludes_loopback_and_link_local() {
        let list = list_interfaces();
        for i in &list {
            println!("{}", i.label());
            assert!(
                !i.ip.is_loopback() && !i.ip.is_link_local(),
                "{}",
                i.label()
            );
        }
    }
}
