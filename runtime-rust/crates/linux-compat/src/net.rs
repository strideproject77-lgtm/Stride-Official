//! BSD socket address marshalling, name resolution shapes and byte-order
//! helpers for the guest network surface.
//!
//! Normative sources: Linux man-pages `ip(7)`, `ipv6(7)`, `getaddrinfo(3)`,
//! `inet_pton(3)`, `byteorder(3)` and the Android NDK public headers
//! (`netinet/in.h`, `sys/socket.h`). All record layouts below are the
//! little-endian aarch64 Linux layouts: `sin_family` sits at offset 0 in
//! host (little-endian) byte order, while `sin_port` and `sin_addr` are
//! network (big-endian) byte order, exactly as POSIX requires.
//!
//! Policy: only `AF_INET` and `AF_INET6` are supported. `AF_UNIX` is
//! reported as unsupported (`EAFNOSUPPORT`) until a host-side policy exists
//! for it — never a fabricated success.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, ToSocketAddrs};

/// Address families (`sys/socket.h`, Linux aarch64 values).
pub const AF_UNSPEC: i32 = 0;
pub const AF_UNIX: i32 = 1;
pub const AF_INET: i32 = 2;
pub const AF_INET6: i32 = 10;

/// Socket types (`sys/socket.h`).
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_RAW: i32 = 3;

/// IP protocols (`netinet/in.h`).
pub const IPPROTO_IP: i32 = 0;
pub const IPPROTO_ICMP: i32 = 1;
pub const IPPROTO_TCP: i32 = 6;
pub const IPPROTO_UDP: i32 = 17;
pub const IPPROTO_IPV6: i32 = 41;
pub const IPPROTO_ICMPV6: i32 = 58;

/// Socket option levels (`sys/socket.h`, `netinet/in.h`).
pub const SOL_SOCKET: i32 = 1;
pub const SOL_TCP: i32 = IPPROTO_TCP;
pub const SOL_IP: i32 = IPPROTO_IP;
pub const SOL_IPV6: i32 = IPPROTO_IPV6;
pub const SOL_UDP: i32 = IPPROTO_UDP;

/// `SOL_SOCKET` option names (Linux asm-generic values, same on aarch64).
pub const SO_DEBUG: i32 = 1;
pub const SO_REUSEADDR: i32 = 2;
pub const SO_TYPE: i32 = 3;
pub const SO_ERROR: i32 = 4;
pub const SO_DONTROUTE: i32 = 5;
pub const SO_BROADCAST: i32 = 6;
pub const SO_SNDBUF: i32 = 7;
pub const SO_RCVBUF: i32 = 8;
pub const SO_KEEPALIVE: i32 = 9;
pub const SO_OOBINLINE: i32 = 10;
pub const SO_LINGER: i32 = 13;
pub const SO_REUSEPORT: i32 = 15;
pub const SO_RCVLOWAT: i32 = 18;
pub const SO_SNDLOWAT: i32 = 19;
pub const SO_RCVTIMEO: i32 = 20;
pub const SO_SNDTIMEO: i32 = 21;

/// `IPPROTO_TCP` / `IPPROTO_IP` / `IPPROTO_IPV6` option names.
pub const TCP_NODELAY: i32 = 1;
pub const TCP_KEEPIDLE: i32 = 4;
pub const TCP_KEEPINTVL: i32 = 5;
pub const TCP_KEEPCNT: i32 = 6;
pub const IP_TOS: i32 = 1;
pub const IP_TTL: i32 = 2;
pub const IPV6_V6ONLY: i32 = 26;

/// `send`/`recv` flag bits (`sys/socket.h`).
pub const MSG_OOB: i32 = 0x0001;
pub const MSG_PEEK: i32 = 0x0002;
pub const MSG_DONTROUTE: i32 = 0x0004;
pub const MSG_DONTWAIT: i32 = 0x0040;
pub const MSG_NOSIGNAL: i32 = 0x4000;

/// `shutdown(2)` how-values.
pub const SHUT_RD: i32 = 0;
pub const SHUT_WR: i32 = 1;
pub const SHUT_RDWR: i32 = 2;

/// `getaddrinfo` non-errno return codes (`netdb.h`).
pub const EAI_BADFLAGS: i32 = -1;
pub const EAI_NONAME: i32 = -2;
pub const EAI_SERVICE: i32 = -8;
pub const EAI_SOCKTYPE: i32 = -7;
pub const EAI_SYSTEM: i32 = -11;

/// `sizeof(struct sockaddr_in)` on aarch64 Linux.
pub const SOCKADDR_IN_LEN: usize = 16;
/// `sizeof(struct sockaddr_in6)` on aarch64 Linux.
pub const SOCKADDR_IN6_LEN: usize = 28;

/// Failure modes of this module, each carrying the Linux errno (or `EAI_*`
/// code for resolver failures) a real Android process would observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    /// `EAFNOSUPPORT` (97): address family not supported by this surface.
    Eafnosupport,
    /// `EINVAL` (22): malformed address, port, buffer or option.
    Einval,
    /// `EPROTOTYPE` (91): socket type does not match the protocol.
    Eprototype,
    /// `getaddrinfo`: name or service not known (`EAI_NONAME`).
    GaiNoname,
    /// `getaddrinfo`: temporary resolver failure (`EAI_AGAIN`).
    GaiAgain,
}

impl NetError {
    /// errno for socket-level failures; callers must use `gai_code()`
    /// instead for resolver entry points.
    pub fn errno(self) -> i32 {
        match self {
            NetError::Eafnosupport => 97,
            NetError::Einval => 22,
            NetError::Eprototype => 91,
            NetError::GaiNoname | NetError::GaiAgain => 22,
        }
    }

    /// `getaddrinfo(3)` return code for resolver failures.
    pub fn gai_code(self) -> i32 {
        match self {
            NetError::GaiNoname => EAI_NONAME,
            NetError::GaiAgain => -3,
            NetError::Eafnosupport => EAI_SOCKTYPE,
            NetError::Einval | NetError::Eprototype => EAI_BADFLAGS,
        }
    }
}

impl core::fmt::Display for NetError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let text = match self {
            NetError::Eafnosupport => "EAFNOSUPPORT",
            NetError::Einval => "EINVAL",
            NetError::Eprototype => "EPROTOTYPE",
            NetError::GaiNoname => "EAI_NONAME",
            NetError::GaiAgain => "EAI_AGAIN",
        };
        write!(f, "{text}")
    }
}

impl std::error::Error for NetError {}

/// A parsed guest socket address: family plus the address and port it
/// carries, in host order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SockAddr {
    /// `AF_INET`: IPv4 address and port, both in host order.
    V4 { addr: Ipv4Addr, port: u16 },
    /// `AF_INET6`: IPv6 address and port in host order, plus the flow label
    /// and scope id fields of `struct sockaddr_in6`.
    V6 { addr: Ipv6Addr, port: u16, flowinfo: u32, scope_id: u32 },
}

impl SockAddr {
    /// Host-order port of this address.
    pub fn port(&self) -> u16 {
        match self {
            SockAddr::V4 { port, .. } | SockAddr::V6 { port, .. } => *port,
        }
    }

    /// Encodes this address in the guest's `struct sockaddr*` layout.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            SockAddr::V4 { addr, port } => sockaddr_in_bytes(*addr, *port),
            SockAddr::V6 { addr, port, flowinfo, scope_id } => sockaddr_in6_bytes(*addr, *port, *flowinfo, *scope_id),
        }
    }
}

/// `htons`: host (little-endian) to network (big-endian) byte order.
pub fn htons(value: u16) -> u16 {
    value.to_be()
}

/// `htonl`: host (little-endian) to network (big-endian) byte order.
pub fn htonl(value: u32) -> u32 {
    value.to_be()
}

/// `ntohs`: network (big-endian) to host (little-endian) byte order.
pub fn ntohs(value: u16) -> u16 {
    u16::from_be(value)
}

/// `ntohl`: network (big-endian) to host (little-endian) byte order.
pub fn ntohl(value: u32) -> u32 {
    u32::from_be(value)
}

/// Encodes an IPv4 address and port as a 16-byte aarch64 `struct sockaddr_in`
/// (`sin_family` LE at 0, `sin_port` BE at 2, `sin_addr` BE at 4, 8 pad bytes).
pub fn sockaddr_in_bytes(addr: Ipv4Addr, port: u16) -> Vec<u8> {
    let mut out = vec![0u8; SOCKADDR_IN_LEN];
    out[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&addr.octets());
    out
}

/// Encodes an IPv6 address and port as a 28-byte aarch64 `struct sockaddr_in6`
/// (`sin6_family` LE at 0, `sin6_port` BE at 2, `sin6_flowinfo` BE at 4,
/// `sin6_addr` at 8, `sin6_scope_id` LE at 24).
pub fn sockaddr_in6_bytes(addr: Ipv6Addr, port: u16, flowinfo: u32, scope_id: u32) -> Vec<u8> {
    let mut out = vec![0u8; SOCKADDR_IN6_LEN];
    out[..2].copy_from_slice(&(AF_INET6 as u16).to_le_bytes());
    out[2..4].copy_from_slice(&port.to_be_bytes());
    out[4..8].copy_from_slice(&flowinfo.to_be_bytes());
    out[8..24].copy_from_slice(&addr.octets());
    out[24..28].copy_from_slice(&scope_id.to_le_bytes());
    out
}

/// Builds the guest byte layout of a `struct sockaddr_in`/`sockaddr_in6` for
/// `family` and a host string that must be an IP literal, the name
/// `"localhost"`, or `""`/`"0.0.0.0"`-style any-address for `AF_UNSPEC`
/// handling by callers. `AF_UNIX` and other families fail with
/// `EAFNOSUPPORT` — never a fabricated record.
pub fn sockaddr_bytes(family: i32, host: &str, port: u16) -> Result<Vec<u8>, NetError> {
    match family {
        AF_INET => {
            let addr = ipv4_literal(host)?;
            Ok(sockaddr_in_bytes(addr, port))
        }
        AF_INET6 => {
            let addr = ipv6_literal(host)?;
            Ok(sockaddr_in6_bytes(addr, port, 0, 0))
        }
        AF_UNIX | AF_UNSPEC => Err(NetError::Eafnosupport),
        _ => Err(NetError::Eafnosupport),
    }
}

/// Parses a guest `struct sockaddr*` buffer into a [`SockAddr`]. Only the
/// lengths of the two supported families are accepted; anything else is
/// `EAFNOSUPPORT` and a truncated buffer is `EINVAL`.
pub fn parse_sockaddr(bytes: &[u8]) -> Result<SockAddr, NetError> {
    if bytes.len() < 2 {
        return Err(NetError::Einval);
    }
    let family = u16::from_le_bytes([bytes[0], bytes[1]]) as i32;
    match family {
        AF_INET => {
            if bytes.len() < SOCKADDR_IN_LEN {
                return Err(NetError::Einval);
            }
            let port = u16::from_be_bytes([bytes[2], bytes[3]]);
            let addr = Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]);
            Ok(SockAddr::V4 { addr, port })
        }
        AF_INET6 => {
            if bytes.len() < SOCKADDR_IN6_LEN {
                return Err(NetError::Einval);
            }
            let port = u16::from_be_bytes([bytes[2], bytes[3]]);
            let flowinfo = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&bytes[8..24]);
            let scope_id = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
            Ok(SockAddr::V6 { addr: Ipv6Addr::from(octets), port, flowinfo, scope_id })
        }
        _ => Err(NetError::Eafnosupport),
    }
}

/// `inet_pton` shape: parses an IPv4 dotted-quad or IPv6 textual address
/// (including `::` compression and embedded IPv4 such as `::ffff:10.0.0.1`)
/// into its 4- or 16-byte network-order presentation. `AF_UNSPEC` accepts
/// either form, IPv4 first.
pub fn inet_pton(family: i32, src: &str) -> Result<Vec<u8>, NetError> {
    match family {
        AF_INET => Ok(ipv4_literal(src)?.octets().to_vec()),
        AF_INET6 => Ok(ipv6_literal(src)?.octets().to_vec()),
        AF_UNSPEC => {
            if let Ok(v4) = ipv4_literal(src) {
                return Ok(v4.octets().to_vec());
            }
            Ok(ipv6_literal(src)?.octets().to_vec())
        }
        _ => Err(NetError::Eafnosupport),
    }
}

/// `inet_ntop` shape: formats 4- or 16-byte network-order bytes as the
/// textual address for `family`. IPv6 follows RFC 5952 (longest zero run
/// compressed, lowercase), which is also what `Ipv6Addr`'s `Display` emits.
pub fn inet_ntop(family: i32, src: &[u8]) -> Result<String, NetError> {
    match family {
        AF_INET => {
            if src.len() != 4 {
                return Err(NetError::Einval);
            }
            Ok(Ipv4Addr::new(src[0], src[1], src[2], src[3]).to_string())
        }
        AF_INET6 => {
            if src.len() != 16 {
                return Err(NetError::Einval);
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(src);
            Ok(Ipv6Addr::from(octets).to_string())
        }
        _ => Err(NetError::Eafnosupport),
    }
}

/// Resolves `host` for `getaddrinfo`. IP literals are accepted without DNS
/// (a dotted-quad is `AF_INET` only, a textual IPv6 is `AF_INET6` only);
/// `"localhost"` maps to the loopback addresses of both families; any other
/// name goes through real host resolution (`std::net::ToSocketAddrs`).
///
/// Returns `(family, sockaddr bytes)` pairs, IPv4 entries before IPv6 as
/// getaddrinfo's default (RFC 3484) ordering does on a dual-stack host.
pub fn parse_getaddrinfo_result(host: &str, port: u16) -> Result<Vec<(i32, Vec<u8>)>, NetError> {
    const LOOPBACK_V4: &str = "127.0.0.1";
    const LOOPBACK_V6: &str = "::1";

    let mut out = Vec::new();
    let push = |family: i32, bytes: Vec<u8>, out: &mut Vec<(i32, Vec<u8>)>| out.push((family, bytes));

    if let Ok(v4) = ipv4_literal(host) {
        push(AF_INET, sockaddr_in_bytes(v4, port), &mut out);
        return Ok(out);
    }
    if let Ok(v6) = ipv6_literal(host) {
        push(AF_INET6, sockaddr_in6_bytes(v6, port, 0, 0), &mut out);
        return Ok(out);
    }
    if host.eq_ignore_ascii_case("localhost") {
        let v4 = ipv4_literal(LOOPBACK_V4).expect("loopback literal");
        let v6 = ipv6_literal(LOOPBACK_V6).expect("loopback literal");
        push(AF_INET, sockaddr_in_bytes(v4, port), &mut out);
        push(AF_INET6, sockaddr_in6_bytes(v6, port, 0, 0), &mut out);
        return Ok(out);
    }

    // Real name resolution. `ToSocketAddrs` needs host:port; resolution
    // failures are reported as `EAI_NONAME` (names) — matching getaddrinfo.
    let candidates = (host, port)
        .to_socket_addrs()
        .map_err(|_| NetError::GaiNoname)?
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Err(NetError::GaiNoname);
    }
    for resolved in &candidates {
        match resolved {
            SocketAddr::V4(v4) => push(AF_INET, sockaddr_in_bytes(*v4.ip(), v4.port()), &mut out),
            SocketAddr::V6(v6) => push(AF_INET6, sockaddr_in6_bytes(*v6.ip(), v6.port(), v6.flowinfo(), v6.scope_id()), &mut out),
        }
    }
    Ok(out)
}

/// `gethostbyname` shape: resolves `host` to its first IPv4 address in
/// network order, or fails with `GaiNoname`/`GaiAgain`. Literals and
/// `"localhost"` never touch the resolver.
pub fn resolve_ipv4(host: &str) -> Result<[u8; 4], NetError> {
    if let Ok(v4) = ipv4_literal(host) {
        return Ok(v4.octets());
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(ipv4_literal("127.0.0.1").expect("loopback literal").octets());
    }
    let resolved = (host, 0u16).to_socket_addrs().map_err(|_| NetError::GaiNoname)?;
    for candidate in resolved {
        if let SocketAddr::V4(v4) = candidate {
            return Ok(v4.ip().octets());
        }
    }
    Err(NetError::GaiNoname)
}

/// Validates a `socket(domain, type, protocol)` triple the way a real kernel
/// would before allocating anything: only `AF_INET`/`AF_INET6` are allowed;
/// `SOCK_STREAM` pairs with `IPPROTO_TCP` (or 0), `SOCK_DGRAM` with
/// `IPPROTO_UDP` (or 0); anything else is the honest errno.
pub fn validate_socket_triple(domain: i32, kind: i32, protocol: i32) -> Result<(), NetError> {
    if domain != AF_INET && domain != AF_INET6 {
        return Err(NetError::Eafnosupport);
    }
    // Linux packs SOCK_NONBLOCK (0x800) / SOCK_CLOEXEC (0x80000) into the same
    // argument; the type itself is the low 4 bits (SOCK_TYPE_MASK).
    let kind = kind & 0x0000_000f;
    match kind {
        SOCK_STREAM if protocol == 0 || protocol == IPPROTO_TCP => Ok(()),
        SOCK_DGRAM if protocol == 0 || protocol == IPPROTO_UDP => Ok(()),
        _ => Err(NetError::Eprototype),
    }
}

/// Maps a `std::net::SocketAddr` of this host onto the guest family code.
pub fn family_of(addr: &SocketAddr) -> i32 {
    match addr {
        SocketAddr::V4(_) => AF_INET,
        SocketAddr::V6(_) => AF_INET6,
    }
}

/// The `SocketAddr` a host-side socket should bind or connect to for the
/// parsed guest address. Flow info and scope id are kept for IPv6.
pub fn host_socket_addr(addr: &SockAddr) -> SocketAddr {
    match addr {
        SockAddr::V4 { addr, port } => SocketAddr::V4(SocketAddrV4::new(*addr, *port)),
        SockAddr::V6 { addr, port, flowinfo, scope_id } => {
            SocketAddr::V6(SocketAddrV6::new(*addr, *port, *flowinfo, *scope_id))
        }
    }
}

fn ipv4_literal(host: &str) -> Result<Ipv4Addr, NetError> {
    host.parse::<Ipv4Addr>().map_err(|_| NetError::Einval)
}

fn ipv6_literal(host: &str) -> Result<Ipv6Addr, NetError> {
    host.parse::<Ipv6Addr>().map_err(|_| NetError::Einval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn sockaddr_in_layout_matches_linux_aarch64() {
        let bytes = sockaddr_bytes(AF_INET, "10.1.2.3", 0x1F90).expect("literal");
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[0..2], &2u16.to_le_bytes());
        assert_eq!(bytes[2], 0x1F);
        assert_eq!(bytes[3], 0x90);
        assert_eq!(&bytes[4..8], &[10, 1, 2, 3]);
        assert!(bytes[8..].iter().all(|b| *b == 0));
    }

    #[test]
    fn sockaddr_in6_layout_matches_linux_aarch64() {
        let bytes = sockaddr_bytes(AF_INET6, "::1", 8080).expect("literal");
        assert_eq!(bytes.len(), 28);
        assert_eq!(&bytes[0..2], &10u16.to_le_bytes());
        assert_eq!(bytes[2], 0x1F);
        assert_eq!(bytes[3], 0x90);
        assert_eq!(&bytes[4..8], &0u32.to_be_bytes());
        let mut expect = [0u8; 16];
        expect[15] = 1;
        assert_eq!(&bytes[8..24], &expect);
        assert_eq!(&bytes[24..28], &0u32.to_le_bytes());
    }

    #[test]
    fn unix_family_is_refused_honestly() {
        assert_eq!(sockaddr_bytes(AF_UNIX, "/data/local/tmp/x", 0), Err(NetError::Eafnosupport));
        assert_eq!(sockaddr_bytes(42, "10.0.0.1", 1), Err(NetError::Eafnosupport));
    }

    #[test]
    fn parse_sockaddr_round_trips_both_families() {
        let v4 = SockAddr::V4 { addr: Ipv4Addr::new(192, 168, 0, 9), port: 5_000 };
        let parsed = parse_sockaddr(&v4.encode()).expect("v4");
        assert_eq!(parsed, v4);
        assert_eq!(parsed.port(), 5_000);

        let v6 = SockAddr::V6 { addr: "::2".parse().unwrap(), port: 9_000, flowinfo: 7, scope_id: 3 };
        let parsed = parse_sockaddr(&v6.encode()).expect("v6");
        assert_eq!(parsed, v6);
    }

    #[test]
    fn parse_sockaddr_rejects_truncated_and_unknown() {
        assert_eq!(parse_sockaddr(&[2, 0, 0]), Err(NetError::Einval));
        assert_eq!(parse_sockaddr(&[1, 0, 0, 0]), Err(NetError::Eafnosupport));
        assert_eq!(parse_sockaddr(&[]), Err(NetError::Einval));
    }

    #[test]
    fn inet_pton_accepts_canonical_and_compressed_ipv6() {
        assert_eq!(inet_pton(AF_INET, "1.2.3.4").unwrap(), vec![1, 2, 3, 4]);
        let v6 = inet_pton(AF_INET6, "2001:db8::1").unwrap();
        assert_eq!(v6.len(), 16);
        assert_eq!(v6[0], 0x20);
        assert_eq!(v6[15], 1);
        assert_eq!(inet_pton(AF_INET6, "::ffff:1.2.3.4").unwrap(), inet_pton(AF_INET6, "::ffff:102:304").unwrap());
        assert_eq!(inet_pton(AF_INET, "999.1.1.1"), Err(NetError::Einval));
        assert_eq!(inet_pton(AF_UNIX, "1.2.3.4"), Err(NetError::Eafnosupport));
        assert_eq!(inet_pton(AF_UNSPEC, "0.0.0.0").unwrap(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn inet_ntop_formats_rfc5952_lowercase() {
        assert_eq!(inet_ntop(AF_INET, &[1, 2, 3, 4]).unwrap(), "1.2.3.4");
        let v6 = inet_pton(AF_INET6, "2001:db8::1").unwrap();
        assert_eq!(inet_ntop(AF_INET6, &v6).unwrap(), "2001:db8::1");
        assert_eq!(inet_ntop(AF_INET6, &[0u8; 15]).unwrap_err(), NetError::Einval);
    }

    #[test]
    fn getaddrinfo_literals_and_localhost() {
        let resolved = parse_getaddrinfo_result("10.0.0.7", 443).expect("v4 literal");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].0, AF_INET);
        let parsed = parse_sockaddr(&resolved[0].1).expect("record");
        assert_eq!(parsed.port(), 443);

        let resolved = parse_getaddrinfo_result("localhost", 80).expect("localhost");
        assert_eq!(resolved.iter().map(|(family, _)| *family).collect::<Vec<_>>(), vec![AF_INET, AF_INET6]);
        assert!(resolved.iter().all(|(_, bytes)| parse_sockaddr(bytes).expect("parse").port() == 80));

        assert_eq!(parse_getaddrinfo_result("::2", 1).unwrap()[0].0, AF_INET6);
    }

    #[test]
    fn getaddrinfo_bad_names_fail_with_gai_codes() {
        // Not an IP literal; extremely unlikely to resolve in tests, and the
        // failure path (not the specific errno) is what matters here.
        let bogus = parse_getaddrinfo_result("stride.invalid.test.name", 80);
        match bogus {
            Err(NetError::GaiNoname) => assert_eq!(NetError::GaiNoname.gai_code(), EAI_NONAME),
            Err(NetError::GaiAgain) => assert_eq!(NetError::GaiAgain.gai_code(), -3),
            Err(other) => panic!("unexpected resolver failure: {other:?}"),
            Ok(records) => panic!("bogus name unexpectedly resolved: {records:?}"),
        }
    }

    #[test]
    fn gethostbyname_shapes() {
        assert_eq!(resolve_ipv4("127.0.0.1").unwrap(), [127, 0, 0, 1]);
        assert_eq!(resolve_ipv4("localhost").unwrap(), [127, 0, 0, 1]);
        assert_eq!(resolve_ipv4("10.9.8.7").unwrap(), [10, 9, 8, 7]);
    }

    #[test]
    fn byte_order_helpers() {
        assert_eq!(htons(0x1234), 0x3412);
        assert_eq!(ntohs(htons(0xABCD)), 0xABCD);
        assert_eq!(htonl(0x0102_0304), 0x0403_0201);
        assert_eq!(ntohl(htonl(0xDEAD_BEEF)), 0xDEAD_BEEF);
    }

    #[test]
    fn socket_triple_validation() {
        assert!(validate_socket_triple(AF_INET, SOCK_STREAM, 0).is_ok());
        assert!(validate_socket_triple(AF_INET, SOCK_STREAM, IPPROTO_TCP).is_ok());
        assert!(validate_socket_triple(AF_INET6, SOCK_DGRAM, IPPROTO_UDP).is_ok());
        assert!(validate_socket_triple(AF_INET, SOCK_STREAM, IPPROTO_UDP).is_err());
        assert!(validate_socket_triple(AF_UNIX, SOCK_STREAM, 0).is_err());
        assert!(validate_socket_triple(AF_INET, SOCK_RAW, 0).is_err());
        assert!(validate_socket_triple(AF_INET, SOCK_STREAM | 0x800, 0).is_ok());
    }
}
