#![allow(dead_code)]

//! pandora.cfg 解析与节点配置
//! 支持 server_host（域名 / IPv4 / IPv6 字面量）以及旧版 server_ip 字段。

#[derive(Clone)]
pub struct NodeConfig {
    pub ssid: [u8; 33],
    pub ssid_len: u8,
    pub pass: [u8; 65],
    pub pass_len: u8,
    pub server_host: [u8; 128],
    pub server_host_len: u8,
    pub server_port: u16,
    /// 可选: 手动指定 DNS 服务器 (IP 字面量)，留空则使用 DHCPv4 下发的 DNS
    pub dns_server: [u8; 64],
    pub dns_len: u8,
    /// 无操作自动进入待机的秒数 (默认 20s)
    pub standby_sec: u16,
    /// 显示时区偏移 (小时), RTC 内部保存 UTC; 默认 +8 (Asia/Shanghai)
    pub tz_offset_hours: i8,
    /// DHCP Host Name option 12, 路由器侧显示的主机名
    pub hostname: [u8; 64],
    pub hostname_len: u8,
    /// 可选 NTP 服务器 (IP 或域名); 留空则使用 DHCP option 42 下发的 NTP 服务器
    pub ntp_server: [u8; 128],
    pub ntp_server_len: u8,
}

impl NodeConfig {
    pub const fn new() -> Self {
        let mut hostname = [0u8; 64];
        let default_name = b"pandora";
        let mut i = 0;
        while i < default_name.len() {
            hostname[i] = default_name[i];
            i += 1;
        }
        Self {
            ssid: [0; 33],
            ssid_len: 0,
            pass: [0; 65],
            pass_len: 0,
            server_host: [0; 128],
            server_host_len: 0,
            server_port: 0,
            dns_server: [0; 64],
            dns_len: 0,
            standby_sec: 20,
            tz_offset_hours: 8,
            hostname,
            hostname_len: default_name.len() as u8,
            ntp_server: [0; 128],
            ntp_server_len: 0,
        }
    }

    pub fn ssid_str(&self) -> &str {
        core::str::from_utf8(&self.ssid[..self.ssid_len as usize]).unwrap_or("")
    }

    pub fn pass_str(&self) -> &str {
        core::str::from_utf8(&self.pass[..self.pass_len as usize]).unwrap_or("")
    }

    pub fn server_host_str(&self) -> &str {
        core::str::from_utf8(&self.server_host[..self.server_host_len as usize]).unwrap_or("")
    }

    pub fn dns_server_str(&self) -> &str {
        core::str::from_utf8(&self.dns_server[..self.dns_len as usize]).unwrap_or("")
    }

    pub fn hostname_str(&self) -> &str {
        core::str::from_utf8(&self.hostname[..self.hostname_len as usize]).unwrap_or("pandora")
    }

    pub fn ntp_server_str(&self) -> &str {
        core::str::from_utf8(&self.ntp_server[..self.ntp_server_len as usize]).unwrap_or("")
    }

    pub fn valid(&self) -> bool {
        self.ssid_len > 0 && self.server_host_len > 0 && self.server_port != 0
    }

    fn trim(s: &[u8]) -> &[u8] {
        let mut a = 0;
        let mut b = s.len();
        while a < b && (s[a] == b' ' || s[a] == b'\t' || s[a] == b'\r') {
            a += 1;
        }
        while b > a && (s[b - 1] == b' ' || s[b - 1] == b'\t' || s[b - 1] == b'\r') {
            b -= 1;
        }
        &s[a..b]
    }

    fn parse_u16(s: &[u8]) -> Option<u16> {
        if s.is_empty() || s.len() > 5 {
            return None;
        }
        let mut v: u32 = 0;
        for &c in s {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as u32;
        }
        if v == 0 || v > 65535 {
            None
        } else {
            Some(v as u16)
        }
    }

    /// 去掉 IPv6 字面量两侧的 []，并检查主机名字符合法性
    fn normalize_host<'a>(val: &'a [u8]) -> Option<&'a [u8]> {
        if val.len() >= 2 && val[0] == b'[' && val[val.len() - 1] == b']' {
            let inner = &val[1..val.len() - 1];
            if inner.is_empty() {
                return None;
            }
            return Self::normalize_host(inner);
        }
        if val.is_empty() || val.len() > 127 {
            return None;
        }
        for &c in val {
            if c <= b' ' || c > b'~' {
                return None;
            }
        }
        Some(val)
    }

    fn parse_tz_offset(s: &[u8]) -> Option<i8> {
        let mut v = s;
        if v.len() >= 3
            && (v[..3].eq_ignore_ascii_case(b"UTC") || v[..3].eq_ignore_ascii_case(b"GMT"))
        {
            v = &v[3..];
        }
        if v.is_empty() {
            return None;
        }
        let mut neg = false;
        if v[0] == b'+' {
            v = &v[1..];
        } else if v[0] == b'-' {
            neg = true;
            v = &v[1..];
        }
        if v.is_empty() || v.len() > 2 {
            return None;
        }
        let mut n: i32 = 0;
        for &c in v {
            if !c.is_ascii_digit() {
                return None;
            }
            n = n * 10 + (c - b'0') as i32;
        }
        let val = if neg { -n } else { n };
        if !(-12..=14).contains(&val) {
            return None;
        }
        Some(val as i8)
    }

    /// 解析配置文件文本；成功返回 true 并更新 self
    pub fn load(&mut self, data: &[u8]) -> bool {
        let mut ssid = [0u8; 33];
        let mut ssid_len = 0usize;
        let mut pass = [0u8; 65];
        let mut pass_len = 0usize;
        let mut host = [0u8; 128];
        let mut host_len = 0usize;
        let mut port: u16 = 0;
        let mut dns = [0u8; 64];
        let mut dns_len = 0usize;
        let mut standby_sec: u16 = 20;
        let mut tz_offset_hours: i8 = 8;
        let mut hostname = [0u8; 64];
        let default_hostname = b"pandora";
        let mut hostname_len = default_hostname.len();
        hostname[..hostname_len].copy_from_slice(default_hostname);
        let mut ntp_server = [0u8; 128];
        let mut ntp_len = 0usize;
        let mut have_ssid = false;
        let mut have_pass = false;
        let mut have_host = false;
        let mut have_port = false;

        for line in data.split(|&c| c == b'\n') {
            let line = Self::trim(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let Some(eq) = line.iter().position(|&c| c == b'=') else {
                continue;
            };
            let key = Self::trim(&line[..eq]);
            let val = Self::trim(&line[eq + 1..]);
            match key {
                b"wifi_ssid" => {
                    if val.is_empty() || val.len() > 32 {
                        return false;
                    }
                    ssid[..val.len()].copy_from_slice(val);
                    ssid_len = val.len();
                    have_ssid = true;
                }
                b"wifi_pass" => {
                    if val.len() > 64 {
                        return false;
                    }
                    pass[..val.len()].copy_from_slice(val);
                    pass_len = val.len();
                    have_pass = true;
                }
                b"server_host" | b"server_ip" => {
                    let Some(h) = Self::normalize_host(val) else {
                        return false;
                    };
                    host[..h.len()].copy_from_slice(h);
                    host_len = h.len();
                    have_host = true;
                }
                b"server_port" => {
                    let Some(v) = Self::parse_u16(val) else {
                        return false;
                    };
                    port = v;
                    have_port = true;
                }
                b"dns_server" => {
                    let Some(h) = Self::normalize_host(val) else {
                        return false;
                    };
                    if h.len() > 63 {
                        return false;
                    }
                    dns[..h.len()].copy_from_slice(h);
                    dns_len = h.len();
                }
                b"standby_sec" => {
                    let Some(v) = Self::parse_u16(val) else {
                        return false;
                    };
                    if !(5..=3600).contains(&v) {
                        return false;
                    }
                    standby_sec = v;
                }
                b"tz_offset" | b"timezone" => {
                    let Some(v) = Self::parse_tz_offset(val) else {
                        return false;
                    };
                    tz_offset_hours = v;
                }
                b"hostname" => {
                    if val.is_empty() || val.len() > 63 {
                        return false;
                    }
                    if !val
                        .iter()
                        .all(|&c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
                    {
                        return false;
                    }
                    hostname[..val.len()].copy_from_slice(val);
                    hostname_len = val.len();
                }
                b"ntp_server" => {
                    let Some(h) = Self::normalize_host(val) else {
                        return false;
                    };
                    ntp_server[..h.len()].copy_from_slice(h);
                    ntp_len = h.len();
                }
                _ => {}
            }
        }

        if !(have_ssid && have_pass && have_host && have_port) {
            return false;
        }
        self.ssid = ssid;
        self.ssid_len = ssid_len as u8;
        self.pass = pass;
        self.pass_len = pass_len as u8;
        self.server_host = host;
        self.server_host_len = host_len as u8;
        self.server_port = port;
        self.dns_server = dns;
        self.dns_len = dns_len as u8;
        self.standby_sec = standby_sec;
        self.tz_offset_hours = tz_offset_hours;
        self.hostname = hostname;
        self.hostname_len = hostname_len as u8;
        self.ntp_server = ntp_server;
        self.ntp_server_len = ntp_len as u8;
        true
    }
}
