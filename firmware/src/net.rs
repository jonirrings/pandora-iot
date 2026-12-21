#![allow(dead_code)]

//! 基于 smoltcp 的极简网络栈: DHCPv4 + SLAAC(IPv6) + DNS(A/AAAA) + TCP 客户端
//! 底层通过 wiced.rs 的 AP6181 WICED 驱动收发以太网帧

use core::cell::UnsafeCell;

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet, SocketStorage};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{dhcpv4, dns, tcp, udp};
use smoltcp::time::{Duration as SmolDuration, Instant as SmolInstant};
use smoltcp::wire::{
    DhcpOption, DnsQueryType, EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address,
    Ipv6Address, Ipv6Cidr,
};
use static_cell::StaticCell;

use crate::wiced;

const MAX_FRAME: usize = 768;
const RX_SLOTS: usize = 4;
const TCP_RX_SIZE: usize = 1024;
const TCP_TX_SIZE: usize = 1024;

const DNS_TRY_AAAA: u8 = 1;
const DNS_TRY_A: u8 = 2;

/// 时间同步来源 (供 UI 显示)
pub const TIME_SRC_NONE: u8 = 0;
pub const TIME_SRC_TCP: u8 = 2;
pub const TIME_SRC_NTP: u8 = 3;

/// NTP 同步状态
pub const NTP_ST_NONE: u8 = 0; // 无可用服务器
pub const NTP_ST_WAIT: u8 = 1; // 等待地址/DNS/首次同步
pub const NTP_ST_SYNCING: u8 = 2;
pub const NTP_ST_OK: u8 = 3;
pub const NTP_ST_FAIL: u8 = 4;

/// NTP 服务器来源
pub const NTP_SRC_NONE: u8 = 0;
pub const NTP_SRC_DHCP: u8 = 1;
pub const NTP_SRC_CFG: u8 = 2;
pub const NTP_SRC_DEFAULT: u8 = 3;

/// DHCP 参数请求列表: subnet(1), router(3), dns(6), domain(15), NTP(42)
static DHCP_PARAM_REQ: [u8; 5] = [1, 3, 6, 15, 42];

struct Global<T>(UnsafeCell<T>);
unsafe impl<T> Sync for Global<T> {}

struct RxQueue {
    head: usize,
    tail: usize,
    count: usize,
    lens: [u16; RX_SLOTS],
    data: [[u8; MAX_FRAME]; RX_SLOTS],
}

static ROUTER_MAC: [core::sync::atomic::AtomicU8; 6] = [
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
];
static ROUTER_LL: [core::sync::atomic::AtomicU8; 16] = [
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
    core::sync::atomic::AtomicU8::new(0),
];
static ROUTER_VALID: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

static RXQ: Global<RxQueue> = Global(UnsafeCell::new(RxQueue {
    head: 0,
    tail: 0,
    count: 0,
    lens: [0; RX_SLOTS],
    data: [[0; MAX_FRAME]; RX_SLOTS],
}));

/// 由 WICED 的 rt_wlan_dev_report_data 回调调用: 把收到的以太网帧放进 RX 环
pub fn rx_push(frame: &[u8]) {
    if frame.is_empty() || frame.len() > MAX_FRAME {
        return;
    }
    let q = unsafe { &mut *RXQ.0.get() };
    if q.count >= RX_SLOTS {
        return;
    }
    let idx = q.tail;
    q.data[idx][..frame.len()].copy_from_slice(frame);
    q.lens[idx] = frame.len() as u16;
    q.tail = (q.tail + 1) % RX_SLOTS;
    q.count += 1;
}

fn rx_pop(buf: &mut [u8; MAX_FRAME]) -> Option<usize> {
    let q = unsafe { &mut *RXQ.0.get() };
    if q.count == 0 {
        return None;
    }
    let idx = q.head;
    let n = q.lens[idx] as usize;
    buf[..n].copy_from_slice(&q.data[idx][..n]);
    q.head = (q.head + 1) % RX_SLOTS;
    q.count -= 1;
    Some(n)
}

struct WicedDevice {
    rx_buf: [u8; MAX_FRAME],
    tx_buf: [u8; MAX_FRAME],
}

struct WicedRxToken<'a> {
    buf: &'a [u8],
}

impl<'a> RxToken for WicedRxToken<'a> {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.buf)
    }
}

struct WicedTxToken<'a> {
    buf: &'a mut [u8; MAX_FRAME],
}

impl<'a> TxToken for WicedTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let n = len.min(MAX_FRAME);
        let r = f(&mut self.buf[..n]);
        let _ = wiced::send_ethernet_frame(&self.buf[..n]);
        r
    }
}

impl Device for WicedDevice {
    type RxToken<'a>
        = WicedRxToken<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = WicedTxToken<'a>
    where
        Self: 'a;

    fn receive(
        &mut self,
        _timestamp: SmolInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let n = rx_pop(&mut self.rx_buf)?;
        if n >= 54 && self.rx_buf[12] == 0x86 && self.rx_buf[13] == 0xdd && self.rx_buf[20] == 58 {
            let icmp_type = self.rx_buf[54];
            if (icmp_type == 134 || icmp_type == 135)
                && self.rx_buf[22] == 0xfe
                && self.rx_buf[23] == 0x80
            {
                for i in 0..6 {
                    ROUTER_MAC[i].store(self.rx_buf[6 + i], core::sync::atomic::Ordering::Relaxed);
                }
                for i in 0..16 {
                    ROUTER_LL[i].store(self.rx_buf[22 + i], core::sync::atomic::Ordering::Relaxed);
                }
                ROUTER_VALID.store(true, core::sync::atomic::Ordering::Release);
            }
        }
        let rx = WicedRxToken {
            buf: &self.rx_buf[..n],
        };
        let tx = WicedTxToken {
            buf: &mut self.tx_buf,
        };
        Some((rx, tx))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(WicedTxToken {
            buf: &mut self.tx_buf,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        // 单帧不超过 512 字节: 对应 AP6181 fn2 单次 CMD53 byte 传输上限
        // IPv6 TCP 会按此 MTU 通告 MSS，帧仍不超过 AP6181 单次传输上限
        caps.max_transmission_unit = 512;
        caps.max_burst_size = Some(1);
        caps
    }
}

static NET_CELL: StaticCell<NetStack> = StaticCell::new();
static DHCP_HOSTNAME_BUF: StaticCell<[u8; 64]> = StaticCell::new();
static DHCP_OPTIONS: StaticCell<[DhcpOption<'static>; 1]> = StaticCell::new();
static DHCP_RX_BUF: StaticCell<[u8; 600]> = StaticCell::new();
static SOCKET_STORAGE: StaticCell<[SocketStorage<'static>; 4]> = StaticCell::new();
static TCP_RX_BUF: StaticCell<[u8; TCP_RX_SIZE]> = StaticCell::new();
static TCP_TX_BUF: StaticCell<[u8; TCP_TX_SIZE]> = StaticCell::new();
static DNS_QUERIES: StaticCell<[Option<dns::DnsQuery>; 1]> = StaticCell::new();
static NTP_RX_META: StaticCell<[udp::PacketMetadata; 1]> = StaticCell::new();
static NTP_RX_DATA: StaticCell<[u8; 64]> = StaticCell::new();
static NTP_TX_META: StaticCell<[udp::PacketMetadata; 1]> = StaticCell::new();
static NTP_TX_DATA: StaticCell<[u8; 64]> = StaticCell::new();

pub fn now_ms() -> u64 {
    (embassy_time::Instant::now().as_ticks() / (embassy_time::TICK_HZ / 1000)) as u64
}

fn tcp_state_name(s: tcp::State) -> &'static str {
    match s {
        tcp::State::Closed => "CLOSED",
        tcp::State::Listen => "LISTEN",
        tcp::State::SynSent => "SYN-SENT",
        tcp::State::SynReceived => "SYN-RECEIVED",
        tcp::State::Established => "ESTABLISHED",
        tcp::State::FinWait1 => "FIN-WAIT-1",
        tcp::State::FinWait2 => "FIN-WAIT-2",
        tcp::State::CloseWait => "CLOSE-WAIT",
        tcp::State::Closing => "CLOSING",
        tcp::State::LastAck => "LAST-ACK",
        tcp::State::TimeWait => "TIME-WAIT",
    }
}

fn parse_ipv4(s: &str) -> Option<Ipv4Address> {
    let b = s.as_bytes();
    let mut octets = [0u8; 4];
    let mut part = 0usize;
    let mut val: u32 = 0;
    let mut digits = 0usize;
    for &c in b {
        if c == b'.' {
            if digits == 0 || part >= 3 || val > 255 {
                return None;
            }
            octets[part] = val as u8;
            part += 1;
            val = 0;
            digits = 0;
        } else if c.is_ascii_digit() {
            if digits >= 3 {
                return None;
            }
            val = val * 10 + (c - b'0') as u32;
            digits += 1;
        } else {
            return None;
        }
    }
    if part != 3 || digits == 0 || val > 255 {
        return None;
    }
    if val > 255 {
        return None;
    }
    octets[3] = val as u8;
    Some(Ipv4Address::from_octets(octets))
}

fn parse_hex16(s: &str) -> Option<u16> {
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let mut v: u32 = 0;
    for c in s.bytes() {
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u32,
            b'a'..=b'f' => (c - b'a' + 10) as u32,
            b'A'..=b'F' => (c - b'A' + 10) as u32,
            _ => return None,
        };
        v = (v << 4) | d;
    }
    Some(v as u16)
}

fn parse_ipv6(s: &str) -> Option<Ipv6Address> {
    if s.is_empty() || s.contains('.') || s.contains('%') {
        return None;
    }
    let (left, right, has_double) = if let Some(pos) = s.find("::") {
        if s[pos + 2..].contains("::") {
            return None;
        }
        (&s[..pos], &s[pos + 2..], true)
    } else {
        (s, "", false)
    };

    let mut groups = [0u16; 8];
    let mut n = 0usize;
    if !left.is_empty() {
        for g in left.split(':') {
            if n >= 8 {
                return None;
            }
            groups[n] = parse_hex16(g)?;
            n += 1;
        }
    }
    let mut rgroups = [0u16; 8];
    let mut rn = 0usize;
    if !right.is_empty() {
        for g in right.split(':') {
            if rn >= 8 {
                return None;
            }
            rgroups[rn] = parse_hex16(g)?;
            rn += 1;
        }
    }
    if has_double {
        if n + rn >= 8 {
            return None;
        }
        for i in 0..rn {
            groups[8 - rn + i] = rgroups[i];
        }
    } else {
        if rn != 0 || n != 8 {
            return None;
        }
    }
    let mut o = [0u8; 16];
    for i in 0..8 {
        let be = groups[i].to_be_bytes();
        o[i * 2] = be[0];
        o[i * 2 + 1] = be[1];
    }
    Some(Ipv6Address::from_octets(o))
}

fn parse_ip_literal(s: &str) -> Option<IpAddress> {
    if let Some(v4) = parse_ipv4(s) {
        return Some(IpAddress::Ipv4(v4));
    }
    parse_ipv6(s).map(IpAddress::Ipv6)
}

fn format_ip_for_log(ip: IpAddress) -> ([u8; 16], bool) {
    let mut out = [0u8; 16];
    match ip {
        IpAddress::Ipv4(a) => {
            let o = a.octets();
            out[..4].copy_from_slice(&o);
            (out, false)
        }
        IpAddress::Ipv6(a) => {
            out.copy_from_slice(&a.octets());
            (out, true)
        }
    }
}

fn parse_i64_ascii(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let mut neg = false;
    if s[0] == b'-' {
        neg = true;
        i = 1;
    } else if s[0] == b'+' {
        i = 1;
    }
    if i >= s.len() {
        return None;
    }
    let mut v: i64 = 0;
    while i < s.len() {
        let c = s[i];
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as i64)?;
        i += 1;
    }
    Some(if neg { -v } else { v })
}

pub struct NetStack {
    mac: [u8; 6],
    device: WicedDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    dhcp_handle: SocketHandle,
    tcp_handle: SocketHandle,
    dns_handle: SocketHandle,
    ntp_handle: SocketHandle,

    host: [u8; 128],
    host_len: u8,
    server_port: u16,
    manual_dns: Option<IpAddress>,

    dhcp_done: bool,
    dhcp_done_ms: u64,
    local_ip: [u8; 4],
    prefix_len: u8,
    dhcp_dns: Option<IpAddress>,
    active_dns: Option<IpAddress>,
    dns_server_set: bool,

    local_ipv6: Option<Ipv6Address>,
    ipv6_logged: bool,
    na_times_left: u8,
    na_next_ms: u64,
    na_logged: bool,

    // 域名解析
    target_ip: Option<IpAddress>,
    dns_inflight: Option<dns::QueryHandle>,
    dns_inflight_v6: bool,
    dns_start_ms: u64,
    dns_next_try_ms: u64,
    dns_skip_v6: bool,
    dns_have_v4: bool,
    dns_for_ntp: bool,

    // NTP / 时间同步
    ntp_manual: bool,
    ntp_manual_ip: Option<IpAddress>,
    ntp_host: [u8; 128],
    ntp_host_len: u8,
    ntp_resolved_ip: Option<IpAddress>,
    ntp_dns_next_ms: u64,
    ntp_dhcp: Option<Ipv4Address>,
    ntp_active: Option<IpAddress>,
    ntp_active_src: u8,
    ntp_state: u8,
    ntp_inflight: bool,
    ntp_sent_ms: u64,
    ntp_last_ok_ms: u64,
    ntp_last_ok_epoch: i64,
    ntp_next_try_ms: u64,
    ntp_manual_request: bool,

    last_connect_ms: u64,
    tcp_connect_pending: bool,
    had_dhcp: bool,
    pub tx_frames: u32,

    rx_line: [u8; 96],
    rx_line_len: u8,
    time_sync_utc: Option<i64>,
    time_sync_src: u8,
}

fn csum_add(sum: &mut u32, data: &[u8]) {
    let mut i = 0usize;
    while i + 1 < data.len() {
        *sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        i += 2;
    }
    if i < data.len() {
        *sum += (data[i] as u32) << 8;
    }
}

fn csum_finish(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn build_unsolicited_na(
    our_mac: [u8; 6],
    router_mac: [u8; 6],
    router_ll: [u8; 16],
    target_global: [u8; 16],
) -> [u8; 86] {
    let mut f = [0u8; 86];
    // Ethernet
    f[0..6].copy_from_slice(&router_mac);
    f[6..12].copy_from_slice(&our_mac);
    f[12] = 0x86;
    f[13] = 0xdd;
    // IPv6
    f[14] = 0x60;
    f[18] = 0;
    f[19] = 32; // payload len
    f[20] = 58; // ICMPv6
    f[21] = 255;
    f[22..38].copy_from_slice(&target_global); // src = our global
    f[38..54].copy_from_slice(&router_ll); // dst = router link-local
    // ICMPv6 Neighbor Advertisement
    f[54] = 136; // type
    f[55] = 0; // code
    // checksum at 56..58 = 0 for now
    f[58] = 0x20; // flags: Override=1, Solicited=0
    // target address at 62..78
    f[62..78].copy_from_slice(&target_global);
    // option: Target Link-Layer Address
    f[78] = 2;
    f[79] = 1;
    f[80..86].copy_from_slice(&our_mac);
    // checksum: pseudo header + icmpv6
    let mut sum: u32 = 0;
    csum_add(&mut sum, &f[22..54]);
    sum += 32u32; // upper-layer length
    sum += 58u32; // next header
    csum_add(&mut sum, &f[54..86]);
    let c = csum_finish(sum);
    f[56..58].copy_from_slice(&c.to_be_bytes());
    f
}

fn build_neighbor_solicit(
    our_mac: [u8; 6],
    router_mac: [u8; 6],
    router_ll: [u8; 16],
    src_global: [u8; 16],
) -> [u8; 86] {
    let mut f = [0u8; 86];
    f[0..6].copy_from_slice(&router_mac);
    f[6..12].copy_from_slice(&our_mac);
    f[12] = 0x86;
    f[13] = 0xdd;
    f[14] = 0x60;
    f[18] = 0;
    f[19] = 32;
    f[20] = 58;
    f[21] = 255;
    f[22..38].copy_from_slice(&src_global);
    f[38..54].copy_from_slice(&router_ll);
    f[54] = 135; // Neighbor Solicitation
    f[55] = 0;
    // reserved f[58..62] = 0
    f[62..78].copy_from_slice(&router_ll); // target = router link-local
    f[78] = 1; // Source Link-Layer Address option
    f[79] = 1;
    f[80..86].copy_from_slice(&our_mac);
    let mut sum: u32 = 0;
    csum_add(&mut sum, &f[22..54]);
    sum += 32u32;
    sum += 58u32;
    csum_add(&mut sum, &f[54..86]);
    let c = csum_finish(sum);
    f[56..58].copy_from_slice(&c.to_be_bytes());
    f
}

impl NetStack {
    pub fn new(
        mac: [u8; 6],
        host: &str,
        server_port: u16,
        dns_override: &str,
        seed: u64,
        hostname: &str,
        ntp_server_cfg: &str,
    ) -> &'static mut NetStack {
        let storage = SOCKET_STORAGE.init([SocketStorage::EMPTY; 4]);
        let mut sockets = SocketSet::new(&mut storage[..]);

        // DHCP option 12 (Host Name): 让路由器侧显示设备主机名
        let hname_len = hostname.len().min(63);
        let hname_buf = DHCP_HOSTNAME_BUF.init([0u8; 64]);
        hname_buf[..hname_len].copy_from_slice(&hostname.as_bytes()[..hname_len]);
        let hname: &'static [u8] = &hname_buf[..hname_len];
        let dhcp_options = DHCP_OPTIONS.init([DhcpOption {
            kind: 12, // Host Name
            data: hname,
        }]);
        let mut dhcp_socket = dhcpv4::Socket::new();
        dhcp_socket.set_outgoing_options(dhcp_options);
        dhcp_socket.set_parameter_request_list(&DHCP_PARAM_REQ);
        let dhcp_rx = DHCP_RX_BUF.init([0u8; 600]);
        dhcp_socket.set_receive_packet_buffer(&mut dhcp_rx[..]);
        let dhcp_handle = sockets.add(dhcp_socket);
        defmt::info!("NET DHCP hostname option: {}", hostname);

        let rx_buf = &mut TCP_RX_BUF.init([0u8; TCP_RX_SIZE])[..];
        let tx_buf = &mut TCP_TX_BUF.init([0u8; TCP_TX_SIZE])[..];
        let mut tcp_socket = tcp::Socket::new(
            tcp::SocketBuffer::new(rx_buf),
            tcp::SocketBuffer::new(tx_buf),
        );
        tcp_socket.set_timeout(Some(SmolDuration::from_secs(10)));
        let tcp_handle = sockets.add(tcp_socket);

        let queries = &mut DNS_QUERIES.init([None])[..];
        let dns_handle = sockets.add(dns::Socket::new(&[], queries));

        // NTP UDP socket: 本地端口 12345, 服务器端口 123
        let ntp_rx_meta = NTP_RX_META.init([udp::PacketMetadata::EMPTY; 1]);
        let ntp_rx_data = NTP_RX_DATA.init([0u8; 64]);
        let ntp_tx_meta = NTP_TX_META.init([udp::PacketMetadata::EMPTY; 1]);
        let ntp_tx_data = NTP_TX_DATA.init([0u8; 64]);
        let mut ntp_socket = udp::Socket::new(
            udp::PacketBuffer::new(&mut ntp_rx_meta[..], &mut ntp_rx_data[..]),
            udp::PacketBuffer::new(&mut ntp_tx_meta[..], &mut ntp_tx_data[..]),
        );
        let _ = ntp_socket.bind(12345u16);
        let ntp_handle = sockets.add(ntp_socket);

        let mut device = WicedDevice {
            rx_buf: [0; MAX_FRAME],
            tx_buf: [0; MAX_FRAME],
        };
        let mut config = IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
        config.random_seed = seed;
        config.slaac = true;
        let mut iface = Interface::new(
            config,
            &mut device,
            SmolInstant::from_millis(now_ms() as i64),
        );
        iface.set_any_ip(true);

        // 为 SLAAC 准备链路本地地址 (EUI-64, 基于 MAC)
        let ll_prefix = Ipv6Cidr::new(Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 64);
        if let Some(ll) =
            Ipv6Cidr::from_link_prefix(&ll_prefix, HardwareAddress::Ethernet(EthernetAddress(mac)))
        {
            iface.update_ip_addrs(|addrs| {
                let _ = addrs.push(IpCidr::Ipv6(ll));
            });
        }

        let mut host_arr = [0u8; 128];
        let hl = host.len().min(127);
        host_arr[..hl].copy_from_slice(&host.as_bytes()[..hl]);
        let host_str = core::str::from_utf8(&host_arr[..hl]).unwrap_or("");

        let target_ip = parse_ip_literal(host_str);
        let manual_dns = parse_ip_literal(dns_override);

        let mut ntp_manual = false;
        let mut ntp_manual_ip = None;
        let mut ntp_host = [0u8; 128];
        let mut ntp_host_len = 0usize;
        if !ntp_server_cfg.is_empty() {
            ntp_manual = true;
            if let Some(ip) = parse_ip_literal(ntp_server_cfg) {
                ntp_manual_ip = Some(ip);
                defmt::info!("NET NTP manual (literal): {}", ntp_server_cfg);
            } else {
                let n = ntp_server_cfg.len().min(127);
                ntp_host[..n].copy_from_slice(&ntp_server_cfg.as_bytes()[..n]);
                ntp_host_len = n;
                defmt::info!("NET NTP manual hostname: {} (DNS needed)", ntp_server_cfg);
            }
        } else {
            // 未配置手动服务器: 优先 DHCP option 42，未下发时回退到公共 NTP 服务器
            let default_ntp = b"ntp.aliyun.com";
            ntp_host[..default_ntp.len()].copy_from_slice(default_ntp);
            ntp_host_len = default_ntp.len();
            defmt::info!("NET NTP server: DHCP option 42 / fallback ntp.aliyun.com");
        }

        if let Some(t) = target_ip {
            let (oct, v6) = format_ip_for_log(t);
            if v6 {
                defmt::info!("NET target literal IPv6: {=[u8]:#x}", &oct[..]);
            } else {
                defmt::info!(
                    "NET target literal IPv4: {}.{}.{}.{}",
                    oct[0],
                    oct[1],
                    oct[2],
                    oct[3]
                );
            }
        } else {
            defmt::info!("NET target hostname: {} (DNS needed)", host_str);
        }
        if let Some(d) = manual_dns {
            let (oct, v6) = format_ip_for_log(d);
            if v6 {
                defmt::info!("NET manual DNS IPv6: {=[u8]:#x}", &oct[..]);
            } else {
                defmt::info!(
                    "NET manual DNS IPv4: {}.{}.{}.{}",
                    oct[0],
                    oct[1],
                    oct[2],
                    oct[3]
                );
            }
        }

        let net = NetStack {
            mac,
            device,
            iface,
            sockets,
            dhcp_handle,
            tcp_handle,
            dns_handle,
            ntp_handle,
            host: host_arr,
            host_len: hl as u8,
            server_port,
            manual_dns,
            dhcp_done: false,
            dhcp_done_ms: 0,
            local_ip: [0; 4],
            prefix_len: 0,
            dhcp_dns: None,
            active_dns: None,
            dns_server_set: false,
            local_ipv6: None,
            ipv6_logged: false,
            na_times_left: 0,
            na_next_ms: 0,
            na_logged: false,
            target_ip,
            dns_inflight: None,
            dns_inflight_v6: false,
            dns_start_ms: 0,
            dns_next_try_ms: 0,
            dns_skip_v6: false,
            dns_have_v4: false,
            dns_for_ntp: false,
            ntp_manual,
            ntp_manual_ip,
            ntp_host,
            ntp_host_len: ntp_host_len as u8,
            ntp_resolved_ip: None,
            ntp_dns_next_ms: 0,
            ntp_dhcp: None,
            ntp_active: None,
            ntp_active_src: NTP_SRC_NONE,
            ntp_state: NTP_ST_NONE,
            ntp_inflight: false,
            ntp_sent_ms: 0,
            ntp_last_ok_ms: 0,
            ntp_last_ok_epoch: 0,
            ntp_next_try_ms: 0,
            ntp_manual_request: false,
            last_connect_ms: 0,
            tcp_connect_pending: false,
            had_dhcp: false,
            tx_frames: 0,
            rx_line: [0u8; 96],
            rx_line_len: 0,
            time_sync_utc: None,
            time_sync_src: TIME_SRC_NONE,
        };
        NET_CELL.init(net)
    }

    fn host_str(&self) -> &str {
        core::str::from_utf8(&self.host[..self.host_len as usize]).unwrap_or("")
    }

    fn apply_dhcp(
        &mut self,
        ip: [u8; 4],
        prefix: u8,
        router: Option<[u8; 4]>,
        dns: Option<[u8; 4]>,
        ntp_dhcp: Option<Ipv4Address>,
    ) {
        let ipv4 = Ipv4Address::from_octets(ip);
        let cidr = IpCidr::new(IpAddress::Ipv4(ipv4), prefix);
        self.iface.update_ip_addrs(|addrs| {
            addrs.retain(|c| matches!(c, IpCidr::Ipv6(_)));
            let _ = addrs.push(cidr);
        });
        if let Some(gw) = router {
            let _ = self
                .iface
                .routes_mut()
                .add_default_ipv4_route(Ipv4Address::from_octets(gw));
        }
        self.dhcp_done = true;
        self.had_dhcp = true;
        self.dhcp_done_ms = now_ms();
        self.local_ip = ip;
        self.prefix_len = prefix;
        self.dhcp_dns = dns.map(|d| IpAddress::Ipv4(Ipv4Address::from_octets(d)));
        self.last_connect_ms = 0;
        defmt::info!(
            "NET DHCP OK: ip={}.{}.{}.{}/{}",
            ip[0],
            ip[1],
            ip[2],
            ip[3],
            prefix
        );
        if let Some(gw) = router {
            defmt::info!("NET DHCP gateway: {}.{}.{}.{}", gw[0], gw[1], gw[2], gw[3]);
        } else {
            defmt::info!("NET DHCP gateway: none");
        }
        if let Some(d) = dns {
            defmt::info!("NET DHCP DNS: {}.{}.{}.{}", d[0], d[1], d[2], d[3]);
        } else {
            defmt::info!("NET DHCP DNS: none");
        }
        if let Some(n) = ntp_dhcp {
            if self.ntp_dhcp != Some(n) {
                self.ntp_dhcp = Some(n);
                let o = n.octets();
                defmt::info!(
                    "NET DHCP NTP server: {}.{}.{}.{} (option 42)",
                    o[0],
                    o[1],
                    o[2],
                    o[3]
                );
            }
        } else if self.ntp_dhcp.is_none() {
            defmt::info!("NET DHCP NTP server: none (no option 42)");
        }
    }

    fn update_local_ipv6(&mut self) {
        let mut v6: Option<Ipv6Address> = None;
        for cidr in self.iface.ip_addrs() {
            if let IpCidr::Ipv6(c) = cidr {
                if !c.address().is_unicast_link_local() && !c.address().is_unspecified() {
                    v6 = Some(c.address());
                }
            }
        }
        if v6 != self.local_ipv6 || (!self.ipv6_logged && v6.is_some()) {
            if let Some(a) = v6 {
                if self.local_ipv6 != Some(a) {
                    self.na_times_left = 3;
                    self.na_next_ms = 0;
                    self.na_logged = false;
                }
                self.local_ipv6 = v6;
                if !self.ipv6_logged {
                    self.ipv6_logged = true;
                    let o = a.octets();
                    defmt::info!("NET IPv6 SLAAC addr: {=[u8]:#x}", &o[..]);
                }
            } else {
                self.ipv6_logged = false;
                self.na_times_left = 0;
            }
        }
    }

    fn refresh_dns_server(&mut self) {
        let want = self.manual_dns.or(self.dhcp_dns);
        if want != self.active_dns || (!self.dns_server_set && want.is_some()) {
            self.active_dns = want;
            if let Some(srv) = want {
                let res = {
                    let Self {
                        sockets,
                        dns_handle,
                        ..
                    } = self;
                    let sock = sockets.get_mut::<dns::Socket>(*dns_handle);
                    sock.update_servers(&[srv]);
                    true
                };
                self.dns_server_set = res;
                let (oct, v6) = format_ip_for_log(srv);
                if v6 {
                    defmt::info!("NET DNS server IPv6: {=[u8]:#x}", &oct[..]);
                } else {
                    defmt::info!(
                        "NET DNS server IPv4: {}.{}.{}.{}",
                        oct[0],
                        oct[1],
                        oct[2],
                        oct[3]
                    );
                }
            }
        }
    }

    fn start_dns_query(&mut self, now_ms: u64) {
        if self.dns_inflight.is_some() || self.active_dns.is_none() {
            return;
        }
        if now_ms < self.dns_next_try_ms {
            return;
        }
        if !self.dhcp_done && self.manual_dns.is_none() {
            return;
        }

        // 有 IPv6 全局地址优先尝试 AAAA；否则等最多 1500ms SLAAC，再退回 A
        let try_v6 = if self.dns_skip_v6 {
            false
        } else if self.local_ipv6.is_some() {
            true
        } else {
            if self.dhcp_done && now_ms.saturating_sub(self.dhcp_done_ms) < 1500 {
                return;
            }
            false
        };
        if !try_v6 && !self.dhcp_done {
            return;
        }

        let qtype = if try_v6 {
            DnsQueryType::Aaaa
        } else {
            DnsQueryType::A
        };
        let mut hbuf = [0u8; 128];
        let hl = self.host_len as usize;
        hbuf[..hl].copy_from_slice(&self.host[..hl]);
        let Ok(host_str) = core::str::from_utf8(&hbuf[..hl]) else {
            self.dns_next_try_ms = now_ms + 2000;
            return;
        };

        let qres = {
            let Self {
                sockets,
                iface,
                dns_handle,
                ..
            } = self;
            let sock = sockets.get_mut::<dns::Socket>(*dns_handle);
            sock.start_query(iface.context(), host_str, qtype)
        };
        match qres {
            Ok(h) => {
                self.dns_inflight = Some(h);
                self.dns_inflight_v6 = try_v6;
                self.dns_for_ntp = false;
                self.dns_start_ms = now_ms;
                if try_v6 {
                    defmt::info!("NET DNS AAAA query: {}", host_str);
                } else {
                    defmt::info!("NET DNS A query: {}", host_str);
                }
            }
            Err(_) => {
                defmt::warn!("NET DNS start_query failed");
                self.dns_next_try_ms = now_ms + 2000;
            }
        }
    }

    fn start_ntp_dns_query(&mut self, now_ms: u64) {
        if self.dns_inflight.is_some() || self.active_dns.is_none() {
            return;
        }
        if self.ntp_host_len == 0 || self.ntp_resolved_ip.is_some() {
            return;
        }
        if !self.ntp_manual && self.ntp_dhcp.is_some() {
            return;
        }
        if now_ms < self.ntp_dns_next_ms {
            return;
        }
        if !self.dhcp_done && self.manual_dns.is_none() {
            return;
        }
        let hl = self.ntp_host_len as usize;
        let mut hbuf = [0u8; 128];
        hbuf[..hl].copy_from_slice(&self.ntp_host[..hl]);
        let Ok(host_str) = core::str::from_utf8(&hbuf[..hl]) else {
            self.ntp_dns_next_ms = now_ms + 5000;
            return;
        };
        let qres = {
            let Self {
                sockets,
                iface,
                dns_handle,
                ..
            } = self;
            let sock = sockets.get_mut::<dns::Socket>(*dns_handle);
            sock.start_query(iface.context(), host_str, DnsQueryType::A)
        };
        match qres {
            Ok(h) => {
                self.dns_inflight = Some(h);
                self.dns_inflight_v6 = false;
                self.dns_for_ntp = true;
                self.dns_start_ms = now_ms;
                defmt::info!("NET NTP DNS A query: {}", host_str);
            }
            Err(_) => {
                self.ntp_dns_next_ms = now_ms + 5000;
                defmt::warn!("NET NTP DNS start_query failed");
            }
        }
    }

    fn poll_dns(&mut self, now_ms: u64) {
        if let Some(handle) = self.dns_inflight {
            let res = {
                let sock = self.sockets.get_mut::<dns::Socket>(self.dns_handle);
                sock.get_query_result(handle)
            };
            match res {
                Err(dns::GetQueryResultError::Pending) => {
                    if now_ms.saturating_sub(self.dns_start_ms) > 5000 {
                        let _ = {
                            let sock = self.sockets.get_mut::<dns::Socket>(self.dns_handle);
                            sock.cancel_query(handle)
                        };
                        self.dns_inflight = None;
                        if self.dns_for_ntp {
                            self.ntp_dns_next_ms = now_ms + 5000;
                            defmt::warn!("NET NTP DNS timeout");
                        } else if self.dns_inflight_v6 {
                            self.dns_skip_v6 = true;
                            self.dns_next_try_ms = now_ms;
                        } else {
                            self.dns_next_try_ms = now_ms + 2000;
                        }
                    }
                }
                Err(dns::GetQueryResultError::Failed) => {
                    self.dns_inflight = None;
                    if self.dns_for_ntp {
                        self.ntp_dns_next_ms = now_ms + 5000;
                        defmt::warn!("NET NTP DNS failed");
                    } else if self.dns_inflight_v6 {
                        self.dns_skip_v6 = true;
                        self.dns_next_try_ms = now_ms;
                    } else {
                        self.dns_next_try_ms = now_ms + 2000;
                        self.dns_have_v4 = true;
                    }
                }
                Ok(addrs) => {
                    self.dns_inflight = None;
                    let first = addrs.first().copied();
                    if self.dns_for_ntp {
                        if let Some(ip) = first {
                            self.ntp_resolved_ip = Some(ip);
                            self.ntp_dns_next_ms = 0;
                            let (oct, v6) = format_ip_for_log(ip);
                            if v6 {
                                defmt::info!("NET NTP DNS resolved -> IPv6 {=[u8]:#x}", &oct[..]);
                            } else {
                                defmt::info!(
                                    "NET NTP DNS resolved -> IPv4 {}.{}.{}.{}",
                                    oct[0],
                                    oct[1],
                                    oct[2],
                                    oct[3]
                                );
                            }
                        } else {
                            self.ntp_dns_next_ms = now_ms + 5000;
                        }
                    } else if let Some(ip) = first {
                        self.target_ip = Some(ip);
                        let (oct, v6) = format_ip_for_log(ip);
                        if v6 {
                            defmt::info!("NET DNS resolved -> IPv6 {=[u8]:#x}", &oct[..]);
                        } else {
                            defmt::info!(
                                "NET DNS resolved -> IPv4 {}.{}.{}.{}",
                                oct[0],
                                oct[1],
                                oct[2],
                                oct[3]
                            );
                        }
                    } else if self.dns_inflight_v6 {
                        self.dns_skip_v6 = true;
                        self.dns_next_try_ms = now_ms;
                    } else {
                        self.dns_next_try_ms = now_ms + 2000;
                        self.dns_have_v4 = true;
                    }
                }
            }
            return;
        }
        if self.target_ip.is_none() {
            if self.active_dns.is_some() {
                self.start_dns_query(now_ms);
            }
            return;
        }
        // 目标地址已确定后，如果配置了 NTP 域名则继续解析 NTP 服务器
        if self.ntp_host_len > 0 && self.ntp_resolved_ip.is_none() {
            self.start_ntp_dns_query(now_ms);
        }
    }

    fn update_ntp_server(&mut self) {
        let desired = if self.ntp_manual {
            self.ntp_manual_ip.or(self.ntp_resolved_ip)
        } else if let Some(d) = self.ntp_dhcp {
            Some(IpAddress::Ipv4(d))
        } else if self.ntp_host_len > 0 {
            self.ntp_resolved_ip
        } else {
            None
        };
        let src = if desired.is_some() {
            if self.ntp_manual {
                NTP_SRC_CFG
            } else if self.ntp_dhcp.is_some() {
                NTP_SRC_DHCP
            } else {
                NTP_SRC_DEFAULT
            }
        } else {
            NTP_SRC_NONE
        };
        if desired != self.ntp_active || src != self.ntp_active_src {
            let changed = desired != self.ntp_active;
            self.ntp_active = desired;
            self.ntp_active_src = src;
            if changed {
                self.ntp_inflight = false;
                self.ntp_next_try_ms = 0;
                if let Some(ip) = desired {
                    let (oct, v6) = format_ip_for_log(ip);
                    let label = match src {
                        NTP_SRC_CFG => "CFG",
                        NTP_SRC_DHCP => "DHCP",
                        _ => "DEFAULT",
                    };
                    if v6 {
                        defmt::info!("NET NTP active: {} IPv6 {=[u8]:#x}", label, &oct[..]);
                    } else {
                        defmt::info!(
                            "NET NTP active: {} IPv4 {}.{}.{}.{}",
                            label,
                            oct[0],
                            oct[1],
                            oct[2],
                            oct[3]
                        );
                    }
                } else {
                    defmt::info!("NET NTP active: none");
                }
                self.ntp_state = if desired.is_some() {
                    NTP_ST_WAIT
                } else {
                    NTP_ST_NONE
                };
            }
        }
        let waiting_host = if self.ntp_manual {
            self.ntp_manual_ip.is_none() && self.ntp_resolved_ip.is_none()
        } else {
            self.ntp_dhcp.is_none() && self.ntp_host_len > 0 && self.ntp_resolved_ip.is_none()
        };
        if waiting_host {
            self.ntp_state = NTP_ST_WAIT;
        } else if self.ntp_active.is_none() {
            if self.ntp_state != NTP_ST_NONE {
                self.ntp_state = NTP_ST_NONE;
            }
        } else if !self.ntp_inflight && self.ntp_state != NTP_ST_OK && self.ntp_state != NTP_ST_FAIL
        {
            self.ntp_state = NTP_ST_WAIT;
        }
    }

    fn poll_ntp(&mut self, now_ms: u64) {
        loop {
            let mut buf = [0u8; 48];
            let res = {
                let sock = self.sockets.get_mut::<udp::Socket>(self.ntp_handle);
                sock.recv_slice(&mut buf)
            };
            let Ok((n, meta)) = res else { break };
            if n >= 48 && (buf[0] & 0x07) == 4 && buf[1] != 0 {
                let secs = u32::from_be_bytes([buf[40], buf[41], buf[42], buf[43]]);
                if secs >= 2_208_988_800 {
                    let epoch = (secs - 2_208_988_800) as i64;
                    self.ntp_inflight = false;
                    self.ntp_last_ok_ms = now_ms;
                    self.ntp_last_ok_epoch = epoch;
                    self.ntp_next_try_ms = now_ms + 3_600_000;
                    self.ntp_state = NTP_ST_OK;
                    self.time_sync_utc = Some(epoch);
                    self.time_sync_src = TIME_SRC_NTP;
                    let _ = meta;
                    defmt::info!("NET NTP sync OK: epoch={}", epoch);
                }
            }
        }

        if self.ntp_inflight && now_ms.saturating_sub(self.ntp_sent_ms) > 3000 {
            self.ntp_inflight = false;
            self.ntp_state = NTP_ST_FAIL;
            self.ntp_next_try_ms = now_ms + 10_000;
            defmt::warn!("NET NTP timeout");
        }

        self.update_ntp_server();
        let Some(server) = self.ntp_active else {
            return;
        };
        let source_ready = match server {
            IpAddress::Ipv4(_) => self.dhcp_done,
            IpAddress::Ipv6(_) => self.local_ipv6.is_some(),
        };
        if !source_ready {
            return;
        }
        let periodic_due = if self.ntp_last_ok_ms == 0 {
            true
        } else {
            now_ms.saturating_sub(self.ntp_last_ok_ms) >= 3_600_000
        };
        if !self.ntp_inflight
            && (self.ntp_manual_request || (periodic_due && now_ms >= self.ntp_next_try_ms))
        {
            let mut req = [0u8; 48];
            req[0] = 0x1B; // LI=0, VN=3, Mode=3 (client)
            let res = {
                let sock = self.sockets.get_mut::<udp::Socket>(self.ntp_handle);
                sock.send_slice(&req, (server, 123u16))
            };
            match res {
                Ok(()) => {
                    self.ntp_inflight = true;
                    self.ntp_sent_ms = now_ms;
                    self.ntp_state = NTP_ST_SYNCING;
                    self.ntp_manual_request = false;
                    let (oct, v6) = format_ip_for_log(server);
                    if v6 {
                        defmt::info!("NET NTP query -> [IPv6 {=[u8]:#x}]:123", &oct[..]);
                    } else {
                        defmt::info!(
                            "NET NTP query -> {}.{}.{}.{}:123",
                            oct[0],
                            oct[1],
                            oct[2],
                            oct[3]
                        );
                    }
                }
                Err(_) => {
                    self.ntp_next_try_ms = now_ms + 1000;
                    defmt::warn!("NET NTP send failed");
                }
            }
        }
    }

    /// 驱动一次 WICED 泵 + smoltcp 收发 + DHCP/SLAAC/DNS/TCP 状态机
    pub fn poll(&mut self) {
        wiced::pump();

        let now_ms = now_ms();
        let now = SmolInstant::from_millis(now_ms as i64);

        self.iface.poll(now, &mut self.device, &mut self.sockets);
        self.update_local_ipv6();

        // SLAAC 地址生成后主动向路由器发无请求 NA，让路由器立刻学到本机全局地址的 MAC
        if self.na_times_left > 0
            && now_ms >= self.na_next_ms
            && ROUTER_VALID.load(core::sync::atomic::Ordering::Acquire)
        {
            if let Some(v6) = self.local_ipv6 {
                let mut rmac = [0u8; 6];
                let mut rll = [0u8; 16];
                for i in 0..6 {
                    rmac[i] = ROUTER_MAC[i].load(core::sync::atomic::Ordering::Relaxed);
                }
                for i in 0..16 {
                    rll[i] = ROUTER_LL[i].load(core::sync::atomic::Ordering::Relaxed);
                }
                let na = build_unsolicited_na(self.mac, rmac, rll, v6.octets());
                let ns = build_neighbor_solicit(self.mac, rmac, rll, v6.octets());
                let ok_na = wiced::send_ethernet_frame(&na);
                let ok_ns = wiced::send_ethernet_frame(&ns);
                if !self.na_logged {
                    self.na_logged = true;
                    defmt::info!(
                        "NET IPv6 NA/NS to router: mac={=[u8]:#x} ok={}/{}",
                        &rmac[..],
                        ok_na,
                        ok_ns
                    );
                }
                self.na_times_left -= 1;
                self.na_next_ms = now_ms + 500;
            }
        }

        if !self.dhcp_done {
            let mut cfg: Option<(
                [u8; 4],
                u8,
                Option<[u8; 4]>,
                Option<[u8; 4]>,
                Option<Ipv4Address>,
            )> = None;
            {
                let sock = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp_handle);
                if let Some(ev) = sock.poll() {
                    match ev {
                        dhcpv4::Event::Configured(c) => {
                            let addr = c.address.address().octets();
                            let prefix = c.address.prefix_len();
                            let gw = c.router.map(|r| r.octets());
                            let dns = c.dns_servers.first().map(|d| d.octets());
                            let mut ntp_dhcp = None;
                            if let Some(pkt) = c.packet {
                                for opt in pkt.options() {
                                    if opt.kind == 42 && opt.data.len() >= 4 {
                                        for chunk in opt.data.chunks_exact(4) {
                                            let o = [chunk[0], chunk[1], chunk[2], chunk[3]];
                                            if o != [0, 0, 0, 0] && o != [255, 255, 255, 255] {
                                                ntp_dhcp = Some(Ipv4Address::from_octets(o));
                                                break;
                                            }
                                        }
                                        if ntp_dhcp.is_some() {
                                            break;
                                        }
                                    }
                                }
                            }
                            cfg = Some((addr, prefix, gw, dns, ntp_dhcp));
                        }
                        dhcpv4::Event::Deconfigured => {
                            if self.had_dhcp {
                                defmt::warn!("NET DHCP deconfigured");
                            }
                            self.dhcp_done = false;
                        }
                    }
                }
            }
            if let Some((ip, prefix, gw, dns, ntp_dhcp)) = cfg {
                self.apply_dhcp(ip, prefix, gw, dns, ntp_dhcp);
            }
        }

        self.refresh_dns_server();
        self.poll_dns(now_ms);
        self.poll_ntp(now_ms);

        // 目标地址确定后连 TCP 服务器
        if let Some(target) = self.target_ip {
            let need_v6 = matches!(target, IpAddress::Ipv6(_));
            let source_ready = if need_v6 {
                self.local_ipv6.is_some()
            } else {
                self.dhcp_done
            };
            if source_ready {
                let mut state = self.sockets.get_mut::<tcp::Socket>(self.tcp_handle).state();
                if matches!(
                    state,
                    tcp::State::CloseWait
                        | tcp::State::FinWait1
                        | tcp::State::FinWait2
                        | tcp::State::Closing
                        | tcp::State::LastAck
                        | tcp::State::TimeWait
                ) {
                    self.sockets.get_mut::<tcp::Socket>(self.tcp_handle).abort();
                    state = tcp::State::Closed;
                    defmt::warn!("NET TCP closed by peer, resetting");
                }
                if state == tcp::State::Closed
                    && now_ms.saturating_sub(self.last_connect_ms) >= 2000
                {
                    let remote = (target, self.server_port);
                    let res = {
                        let Self {
                            sockets,
                            iface,
                            tcp_handle,
                            ..
                        } = self;
                        let sock = sockets.get_mut::<tcp::Socket>(*tcp_handle);
                        sock.connect(iface.context(), remote, 49152u16)
                    };
                    match res {
                        Ok(()) => {
                            let (oct, v6) = format_ip_for_log(target);
                            if v6 {
                                defmt::info!(
                                    "NET TCP connecting to [IPv6 {=[u8]:#x}]:{} ...",
                                    &oct[..],
                                    self.server_port
                                );
                            } else {
                                defmt::info!(
                                    "NET TCP connecting to {}.{}.{}.{}:{} ...",
                                    oct[0],
                                    oct[1],
                                    oct[2],
                                    oct[3],
                                    self.server_port
                                );
                            }
                            self.last_connect_ms = now_ms;
                        }
                        Err(_) => {
                            defmt::warn!("NET TCP connect failed");
                            self.last_connect_ms = now_ms;
                        }
                    }
                }
                self.iface.poll(now, &mut self.device, &mut self.sockets);
            }
        }

        let state = self.sockets.get_mut::<tcp::Socket>(self.tcp_handle).state();
        let connected = state == tcp::State::Established;
        if connected && !self.tcp_connect_pending {
            self.tcp_connect_pending = true;
            defmt::info!("NET TCP connected");
        } else if !connected && self.tcp_connect_pending {
            self.tcp_connect_pending = false;
            defmt::warn!("NET TCP disconnected (state={})", tcp_state_name(state));
        }
        if connected {
            self.poll_tcp_rx();
        }
        // 把 NTP UDP 请求/应答和 TCP 数据尽快发出
        self.iface.poll(now, &mut self.device, &mut self.sockets);
    }

    pub fn is_tcp_connected(&self) -> bool {
        self.sockets.get::<tcp::Socket>(self.tcp_handle).state() == tcp::State::Established
    }

    pub fn local_ip(&self) -> [u8; 4] {
        self.local_ip
    }

    pub fn local_ipv6(&self) -> Option<[u8; 16]> {
        self.local_ipv6.map(|a| a.octets())
    }

    pub fn target_ipv4(&self) -> Option<[u8; 4]> {
        match self.target_ip {
            Some(IpAddress::Ipv4(a)) => Some(a.octets()),
            _ => None,
        }
    }

    pub fn target_ipv6(&self) -> Option<[u8; 16]> {
        match self.target_ip {
            Some(IpAddress::Ipv6(a)) => Some(a.octets()),
            _ => None,
        }
    }

    pub fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    /// 读取服务器通过 TCP 发来的文本命令 (如 $TIME,<unix_utc>)
    fn poll_tcp_rx(&mut self) {
        let mut buf = [0u8; 64];
        loop {
            let n = {
                let sock = self.sockets.get_mut::<tcp::Socket>(self.tcp_handle);
                if sock.state() != tcp::State::Established || !sock.can_recv() {
                    break;
                }
                match sock.recv_slice(&mut buf) {
                    Ok(n) => n,
                    Err(_) => break,
                }
            };
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                if b == b'\n' {
                    let mut line = &self.rx_line[..self.rx_line_len as usize];
                    if line.last() == Some(&b'\r') {
                        line = &line[..line.len() - 1];
                    }
                    if let Some(rest) = line.strip_prefix(b"$TIME,") {
                        if let Some(v) = parse_i64_ascii(rest) {
                            self.time_sync_utc = Some(v);
                            self.time_sync_src = TIME_SRC_TCP;
                            defmt::info!("NET TIME rx: {} (UTC epoch)", v);
                        }
                    }
                    self.rx_line_len = 0;
                } else if (self.rx_line_len as usize) < self.rx_line.len() {
                    let idx = self.rx_line_len as usize;
                    self.rx_line[idx] = b;
                    self.rx_line_len += 1;
                } else {
                    self.rx_line_len = 0;
                }
            }
        }
    }

    /// 取出最近一次同步得到的时间戳 (Unix UTC 秒, 来源 TIME_SRC_*)
    pub fn take_time_sync(&mut self) -> Option<(i64, u8)> {
        self.time_sync_utc
            .take()
            .map(|epoch| (epoch, self.time_sync_src))
    }

    /// 立即触发一次 NTP 对时 (供页面 KEY1 调用)
    pub fn request_ntp_sync(&mut self) {
        self.ntp_manual_request = true;
        self.ntp_next_try_ms = 0;
        if self.ntp_state == NTP_ST_OK {
            self.ntp_state = NTP_ST_WAIT;
        }
    }

    pub fn ntp_state(&self) -> u8 {
        self.ntp_state
    }

    pub fn ntp_source(&self) -> u8 {
        self.ntp_active_src
    }

    /// 当前选中的 NTP 服务器地址: (is_ipv6, 16 字节地址)
    pub fn ntp_server_info(&self) -> Option<(bool, [u8; 16])> {
        self.ntp_active.map(|ip| {
            let (oct, v6) = format_ip_for_log(ip);
            (v6, oct)
        })
    }

    /// 向 TCP 服务器发送一段数据 (需随后调用 poll 实际发出)
    pub fn send(&mut self, data: &[u8]) -> bool {
        let sock = self.sockets.get_mut::<tcp::Socket>(self.tcp_handle);
        if sock.state() != tcp::State::Established {
            return false;
        }
        match sock.send_slice(data) {
            Ok(n) if n == data.len() => {
                self.tx_frames = self.tx_frames.wrapping_add(1);
                true
            }
            Ok(n) => {
                defmt::warn!("NET TCP short send {}/{}", n, data.len());
                true
            }
            Err(_) => {
                defmt::warn!("NET TCP send failed");
                false
            }
        }
    }

    /// 先入队发送再立刻 poll 发出
    pub fn send_and_flush(&mut self, data: &[u8]) -> bool {
        let ok = self.send(data);
        self.poll();
        ok
    }
}
