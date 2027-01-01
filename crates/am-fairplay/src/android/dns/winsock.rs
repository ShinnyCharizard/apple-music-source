//! The two system-dependent halves of [`super`] for Windows: the resolver call and the probe.

use super::{AF_INET, AF_INET6, AddrInfo, BIONIC_EAI_AGAIN, BIONIC_EAI_MEMORY};
use super::{BIONIC_EAI_NONAME, BIONIC_EAI_SYSTEM, Entry, PROBE_WAIT, remaining};
use std::ffi::{c_char, c_int};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::ptr;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Winsock's `ADDRINFOA`: `ai_canonname` before `ai_addr`, as in Bionic.
#[repr(C)]
struct WinAddrInfo {
    ai_flags: c_int,
    ai_family: c_int,
    ai_socktype: c_int,
    ai_protocol: c_int,
    ai_addrlen: usize,
    ai_canonname: *mut c_char,
    ai_addr: *const u8,
    ai_next: *mut WinAddrInfo,
}

#[link(name = "ws2_32")]
unsafe extern "system" {
    #[link_name = "getaddrinfo"]
    fn ws_getaddrinfo(
        node: *const c_char,
        service: *const c_char,
        hints: *const WinAddrInfo,
        res: *mut *mut WinAddrInfo,
    ) -> c_int;
    #[link_name = "freeaddrinfo"]
    fn ws_freeaddrinfo(res: *mut WinAddrInfo);
}

const WIN_AF_INET6: c_int = 23;
/// AI_PASSIVE, AI_CANONNAME, AI_NUMERICHOST and AI_NUMERICSERV have Bionic's values.
const SAME_FLAGS: c_int = 0xF;

fn bionic_error(code: c_int) -> c_int {
    match code {
        11002 => BIONIC_EAI_AGAIN,  // WSATRY_AGAIN
        11001 => BIONIC_EAI_NONAME, // WSAHOST_NOT_FOUND
        11004 => BIONIC_EAI_NONAME, // WSANO_DATA: the name has no address
        8 => BIONIC_EAI_MEMORY,     // WSA_NOT_ENOUGH_MEMORY
        _ => BIONIC_EAI_SYSTEM,
    }
}

/// The system resolver's answer, with Bionic hints translated.
///
/// # Safety
/// As for [`super::getaddrinfo`].
pub(super) unsafe fn resolve(
    node: *const c_char,
    service: *const c_char,
    hints: *const AddrInfo,
) -> Result<Vec<Entry>, c_int> {
    // The standard library starts Winsock on first use; a lookup through it does that.
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
    });
    // SAFETY: zeroed is a valid empty ADDRINFOA.
    let mut want: WinAddrInfo = unsafe { std::mem::zeroed() };
    if !hints.is_null() {
        // SAFETY: the caller's hints, read only.
        let h = unsafe { &*hints };
        want.ai_flags = h.ai_flags & SAME_FLAGS;
        want.ai_family = if h.ai_family == AF_INET6 {
            WIN_AF_INET6
        } else {
            h.ai_family
        };
        want.ai_socktype = h.ai_socktype;
        want.ai_protocol = h.ai_protocol;
    }
    let mut list: *mut WinAddrInfo = ptr::null_mut();
    let hint_ptr = if hints.is_null() { ptr::null() } else { &want };
    // SAFETY: NULL or NUL-terminated strings from the caller, valid hints, an out pointer.
    let rc = unsafe { ws_getaddrinfo(node, service, hint_ptr, &mut list) };
    if rc != 0 {
        return Err(bionic_error(rc));
    }
    let mut entries = Vec::new();
    let mut at = list;
    while !at.is_null() {
        // SAFETY: a node of the list Winsock returned.
        let ai = unsafe { &*at };
        // SAFETY: ai_addr holds ai_addrlen bytes.
        let bytes = unsafe { std::slice::from_raw_parts(ai.ai_addr, ai.ai_addrlen) };
        let (family, ip) = match ai.ai_family {
            AF_INET if bytes.len() >= 16 => {
                let ip: [u8; 4] = [bytes[4], bytes[5], bytes[6], bytes[7]];
                (AF_INET, IpAddr::from(Ipv4Addr::from(ip)))
            }
            WIN_AF_INET6 if bytes.len() >= 24 => {
                let mut ip = [0u8; 16];
                ip.copy_from_slice(&bytes[8..24]);
                (AF_INET6, IpAddr::from(Ipv6Addr::from(ip)))
            }
            _ => {
                at = ai.ai_next;
                continue;
            }
        };
        entries.push(Entry {
            family,
            socktype: ai.ai_socktype,
            protocol: ai.ai_protocol,
            addr: SocketAddr::new(ip, u16::from_be_bytes([bytes[2], bytes[3]])),
        });
        at = ai.ai_next;
    }
    // SAFETY: the list Winsock returned, freed once.
    unsafe { ws_freeaddrinfo(list) };
    if entries.is_empty() {
        return Err(BIONIC_EAI_NONAME);
    }
    Ok(entries)
}

/// Connects to every address at once; see the Linux `probe`.
pub(super) fn probe(
    ips: &[IpAddr],
    port: u16,
    grace: Duration,
    stop_after: Option<usize>,
) -> (Vec<IpAddr>, Vec<IpAddr>) {
    let (tx, rx) = mpsc::channel();
    let mut pending: Vec<IpAddr> = Vec::with_capacity(ips.len());
    let (mut good, mut dead) = (Vec::new(), Vec::new());
    for &ip in ips {
        let tx = tx.clone();
        let started = std::thread::Builder::new().spawn(move || {
            let up = TcpStream::connect_timeout(&SocketAddr::new(ip, port), PROBE_WAIT).is_ok();
            let _ = tx.send((ip, up));
        });
        match started {
            Ok(_) => pending.push(ip),
            Err(_) => dead.push(ip),
        }
    }
    let mut deadline = Instant::now() + PROBE_WAIT;
    while !pending.is_empty() {
        let Some(left) = remaining(deadline) else {
            break;
        };
        let Ok((ip, up)) = rx.recv_timeout(left) else {
            break;
        };
        pending.retain(|&p| p != ip);
        if up {
            if good.is_empty() {
                deadline = deadline.min(Instant::now() + grace);
            }
            good.push(ip);
        } else {
            dead.push(ip);
        }
        if stop_after.is_some_and(|n| good.len() >= n) {
            break;
        }
    }
    dead.extend(pending);
    (good, dead)
}
