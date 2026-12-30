//! Finding the address the phone should use to reach this PC.
//!
//! The simple trick (ask the OS which address it would use to reach the
//! internet) picks the wrong one when a VPN is on: the VPN adapter becomes the
//! way to the internet, and the phone on the home Wi-Fi can't reach that
//! address. Docker, WSL and Hyper-V add more adapters that the phone can't
//! reach either. So we list every adapter through the OS
//! (`GetAdaptersAddresses` on Windows, `getifaddrs` on Linux and macOS),
//! drop the virtual ones and rank the rest.

use std::net::{Ipv4Addr, UdpSocket};

/// One IPv4 address of one network adapter, with what we know about it.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub ip: Ipv4Addr,
    /// A VPN, Docker/WSL/Hyper-V/VirtualBox adapter, or similar.
    pub looks_virtual: bool,
    /// The adapter has a default gateway (a router). Only known on Windows.
    pub has_gateway: bool,
    /// The OS would use this address to reach the internet.
    pub default_route: bool,
}

/// This PC's addresses that the phone might reach, best guess first.
/// Empty if the PC has no network at all.
pub fn lan_ips() -> Vec<Ipv4Addr> {
    let default = default_route_ip();
    let mut found = os::candidates();
    if found.is_empty() {
        // Listing adapters failed (or isn't supported here): use the simple trick.
        return default.into_iter().filter(|ip| usable(*ip)).collect();
    }
    for c in &mut found {
        c.default_route = Some(c.ip) == default;
    }
    rank(found)
}

/// Connecting a UDP socket sends no packets; it only makes the OS pick the
/// outgoing adapter, whose address we then read.
fn default_route_ip() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) => Some(ip),
        std::net::IpAddr::V6(_) => None,
    }
}

/// Sort the candidates best first, without duplicates. Virtual adapters are
/// left out, unless there is nothing else.
///
/// Kept separate from `lan_ips` (no OS calls) so it can be unit tested.
pub fn rank(mut found: Vec<Candidate>) -> Vec<Ipv4Addr> {
    found.retain(|c| usable(c.ip));
    if found.iter().any(|c| !c.looks_virtual) {
        found.retain(|c| !c.looks_virtual);
    }
    // `sort_by_key` is stable: equal scores keep the order the OS gave.
    // `Reverse` turns the ascending sort into "highest score first".
    found.sort_by_key(|c| std::cmp::Reverse(score(c)));
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for c in found {
        if !out.contains(&c.ip) {
            out.push(c.ip);
        }
    }
    out
}

fn score(c: &Candidate) -> i32 {
    // Home routers almost always hand out 192.168.x.x, then 10.x.x.x;
    // 172.16-31.x.x is more often Docker or a company network.
    let range = match c.ip.octets() {
        [192, 168, ..] => 3,
        [10, ..] => 2,
        [172, b, ..] if (16..32).contains(&b) => 1,
        _ => 0,
    };
    range + if c.has_gateway { 4 } else { 0 } + if c.default_route { 2 } else { 0 }
}

/// Addresses another device could never use to reach us.
fn usable(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
}

/// Adapter names that belong to VPNs and virtual machines rather than to a
/// real Wi-Fi or Ethernet card. Windows names are like "vEthernet (WSL)" or
/// "TAP-Windows Adapter V9"; Linux and macOS ones like "docker0" or "utun3".
pub fn looks_virtual(name: &str) -> bool {
    const WORDS: [&str; 15] = [
        "virtual", "vethernet", "vmware", "hyper-v", "vpn", "tunnel", "tap-", "wireguard", "tailscale",
        "zerotier", "docker", "wsl", "openvpn", "nordlynx", "loopback",
    ];
    const PREFIXES: [&str; 17] = [
        "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "tun", "tap", "wg", "utun", "zt", "ppp", "ipsec",
        "bridge", "awdl", "llw", "anpi",
    ];
    let name = name.to_ascii_lowercase();
    WORDS.iter().any(|w| name.contains(w)) || PREFIXES.iter().any(|p| name.starts_with(p))
}

// ---------------------------------------------------------------- Windows
#[cfg(windows)]
mod os {
    //! `GetAdaptersAddresses` fills a buffer with a linked list of adapters.
    //! The structs below copy the start of the C structs from <iptypes.h>
    //! field by field; `#[repr(C)]` makes Rust lay them out the same way. We
    //! only read fields up to `first_gateway`, so the rest can be left out.
    use super::{looks_virtual, Candidate};
    use std::ffi::c_void;
    use std::net::Ipv4Addr;

    #[repr(C)]
    struct SockaddrIn {
        family: u16,
        port: u16,
        addr: [u8; 4],
    }

    #[repr(C)]
    struct SocketAddress {
        sockaddr: *const SockaddrIn,
        len: i32,
    }

    /// Both IP_ADAPTER_UNICAST_ADDRESS and IP_ADAPTER_GATEWAY_ADDRESS start
    /// like this.
    #[repr(C)]
    struct AddressEntry {
        length: u32,
        flags: u32,
        next: *const AddressEntry,
        address: SocketAddress,
    }

    /// The start of IP_ADAPTER_ADDRESSES_LH.
    #[repr(C)]
    struct Adapter {
        length: u32,
        if_index: u32,
        next: *const Adapter,
        adapter_name: *const u8,
        first_unicast: *const AddressEntry,
        first_anycast: *const c_void,
        first_multicast: *const c_void,
        first_dns_server: *const c_void,
        dns_suffix: *const u16,
        description: *const u16,
        friendly_name: *const u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: i32,
        ipv6_if_index: u32,
        zone_indices: [u32; 16],
        first_prefix: *const c_void,
        transmit_link_speed: u64,
        receive_link_speed: u64,
        first_wins_server: *const c_void,
        first_gateway: *const AddressEntry,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            addresses: *mut Adapter,
            size: *mut u32,
        ) -> u32;
    }

    const AF_INET: u16 = 2;
    // Skip anycast, multicast and DNS server lists; include gateways.
    const FLAGS: u32 = 0x2 | 0x4 | 0x8 | 0x80;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const IF_OPER_STATUS_UP: i32 = 1;
    const IF_TYPE_LOOPBACK: u32 = 24;
    /// PPP, "proprietary virtual" (WireGuard and most VPNs) and tunnels.
    const VIRTUAL_TYPES: [u32; 3] = [23, 53, 131];

    pub fn candidates() -> Vec<Candidate> {
        let mut size: u32 = 16 * 1024;
        // A `Vec<u64>` rather than `Vec<u8>`, so the buffer is 8-byte
        // aligned like the structs Windows writes into it.
        let mut buf: Vec<u64>;
        let mut tries = 0;
        loop {
            buf = vec![0; (size as usize).div_ceil(8)];
            // SAFETY: the buffer is `size` bytes long and aligned; Windows
            // writes at most `size` bytes, or tells us the size it needs.
            let r = unsafe {
                GetAdaptersAddresses(AF_INET.into(), FLAGS, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
            };
            if r == 0 {
                break;
            }
            tries += 1;
            // Too small: `size` now holds the size needed. An adapter could
            // appear in between, so try a few times.
            if r != ERROR_BUFFER_OVERFLOW || tries == 3 {
                return Vec::new();
            }
        }

        let mut out = Vec::new();
        let mut adapter = buf.as_ptr() as *const Adapter;
        // SAFETY: every pointer below comes from the list Windows just built
        // inside `buf`, which lives until the end of this function.
        unsafe {
            while !adapter.is_null() {
                let a = &*adapter;
                if a.oper_status == IF_OPER_STATUS_UP && a.if_type != IF_TYPE_LOOPBACK {
                    let names = format!("{} {}", wide(a.friendly_name), wide(a.description));
                    let looks_virtual = VIRTUAL_TYPES.contains(&a.if_type) || looks_virtual(&names);
                    let mut entry = a.first_unicast;
                    while !entry.is_null() {
                        let sa = (*entry).address.sockaddr;
                        if !sa.is_null() && (*sa).family == AF_INET {
                            out.push(Candidate {
                                ip: Ipv4Addr::from((*sa).addr),
                                looks_virtual,
                                has_gateway: !a.first_gateway.is_null(),
                                default_route: false,
                            });
                        }
                        entry = (*entry).next;
                    }
                }
                adapter = a.next;
            }
        }
        out
    }

    /// A zero-terminated UTF-16 string from Windows, as a Rust `String`.
    unsafe fn wide(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

// ---------------------------------------------------------------- Linux, macOS
#[cfg(unix)]
mod os {
    //! `getifaddrs` returns a linked list with one entry per address of every
    //! adapter; `freeifaddrs` gives the memory back.
    use super::{looks_virtual, Candidate};
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
    use std::net::Ipv4Addr;

    #[repr(C)]
    struct IfAddrs {
        next: *mut IfAddrs,
        name: *const c_char,
        flags: c_uint,
        addr: *const u8,
        netmask: *const c_void,
        dstaddr: *const c_void,
        data: *mut c_void,
    }

    extern "C" {
        fn getifaddrs(out: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(list: *mut IfAddrs);
    }

    const AF_INET: u16 = 2;
    const IFF_UP: c_uint = 0x1;
    const IFF_LOOPBACK: c_uint = 0x8;

    pub fn candidates() -> Vec<Candidate> {
        let mut list: *mut IfAddrs = std::ptr::null_mut();
        // SAFETY: getifaddrs fills `list` on success (returns 0).
        if unsafe { getifaddrs(&mut list) } != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut entry = list;
        // SAFETY: we only follow pointers from the list, before freeing it.
        unsafe {
            while !entry.is_null() {
                let e = &*entry;
                if !e.addr.is_null() && e.flags & IFF_UP != 0 && e.flags & IFF_LOOPBACK == 0 && family(e.addr) == AF_INET
                {
                    // In `sockaddr_in` the address starts at byte 4 on every Unix.
                    let ip = Ipv4Addr::new(*e.addr.add(4), *e.addr.add(5), *e.addr.add(6), *e.addr.add(7));
                    let name = CStr::from_ptr(e.name).to_string_lossy();
                    out.push(Candidate { ip, looks_virtual: looks_virtual(&name), has_gateway: false, default_route: false });
                }
                entry = e.next;
            }
            freeifaddrs(list);
        }
        out
    }

    /// The address family of a `sockaddr`. Linux stores it as a 16-bit number
    /// at the start; macOS and the BSDs store the length in byte 0 and the
    /// family in byte 1.
    unsafe fn family(addr: *const u8) -> u16 {
        if cfg!(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))
        {
            *addr.add(1) as u16
        } else {
            (addr as *const u16).read_unaligned()
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    pub fn candidates() -> Vec<super::Candidate> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(ip: [u8; 4], looks_virtual: bool, has_gateway: bool, default_route: bool) -> Candidate {
        Candidate { ip: Ipv4Addr::from(ip), looks_virtual, has_gateway, default_route }
    }

    #[test]
    fn a_vpn_does_not_win_over_the_wifi() {
        // The VPN is where the internet goes, but it's virtual.
        let found = vec![c([10, 8, 0, 2], true, true, true), c([192, 168, 1, 5], false, true, false)];
        assert_eq!(rank(found), [Ipv4Addr::new(192, 168, 1, 5)]);
    }

    #[test]
    fn docker_and_wsl_are_left_out() {
        let found = vec![
            c([172, 17, 0, 1], true, false, false),
            c([172, 28, 16, 1], true, false, false),
            c([10, 0, 0, 7], false, true, true),
        ];
        assert_eq!(rank(found), [Ipv4Addr::new(10, 0, 0, 7)]);
    }

    #[test]
    fn the_adapter_with_a_router_comes_first() {
        // Two real adapters: Ethernet to a home router, and a cable straight
        // to another PC (no gateway).
        let found = vec![c([192, 168, 137, 1], false, false, false), c([10, 0, 0, 7], false, true, true)];
        assert_eq!(rank(found), [Ipv4Addr::new(10, 0, 0, 7), Ipv4Addr::new(192, 168, 137, 1)]);
    }

    #[test]
    fn useless_addresses_and_duplicates_are_dropped() {
        let found = vec![
            c([127, 0, 0, 1], false, false, false),
            c([169, 254, 3, 4], false, false, false),
            c([192, 168, 1, 5], false, false, true),
            c([192, 168, 1, 5], false, false, true),
        ];
        assert_eq!(rank(found), [Ipv4Addr::new(192, 168, 1, 5)]);
    }

    #[test]
    fn only_virtual_adapters_are_still_used() {
        // Better a VPN address than none at all.
        assert_eq!(rank(vec![c([10, 8, 0, 2], true, false, true)]), [Ipv4Addr::new(10, 8, 0, 2)]);
    }

    #[test]
    fn virtual_names() {
        for name in ["vEthernet (WSL)", "TAP-Windows Adapter V9", "WireGuard Tunnel", "docker0", "utun3", "wg0"] {
            assert!(looks_virtual(name), "{name}");
        }
        for name in ["Wi-Fi Intel(R) Wi-Fi 6 AX201 160MHz", "Ethernet Realtek PCIe GbE", "en0", "wlan0", "eth0"] {
            assert!(!looks_virtual(name), "{name}");
        }
    }

    #[test]
    fn this_pc_has_sane_addresses() {
        // Runs on the real OS: whatever it finds must be usable addresses.
        let ips = lan_ips();
        assert!(ips.iter().all(|ip| usable(*ip)), "{ips:?}");
        if std::env::var_os("FERRY_SHOW_ADAPTERS").is_some() {
            println!("candidates: {:#?}\nranked: {ips:?}", os::candidates());
        }
    }
}
