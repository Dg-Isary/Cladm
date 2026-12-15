//! 网络链路状态与网关可达性探测。
//!
//! 设计动机：旧 `NET_Down.bat` 用 `ping 教师机` 判断学生是否在线，方向是反的 ——
//! 学生拔掉网线后既无法告警也无法上报，教师端永远分不清“拔线”和“关机”。
//!
//! 这里改为自证式判断，全部是本地信息，不需要对端配合：
//! 1. **默认路由**：有没有一条 IPv4 默认路由（`GetIpForwardTable2`）。
//! 2. **链路状态**：承载默认路由的网卡 `OperStatus` / `MediaConnectState`
//!    （`GetIfTable2`）。拔网线时它立刻变成 disconnected，零网络往返。
//! 3. **网关可达**：对网关做一次 ARP 请求（`SendARP`）。网关一定和本机在同一
//!    广播域，ARP 是最廉价、也最不受 ICMP 过滤影响的探测方式。
//!
//! 三者组合就能把“拔线 / 上游断 / 都正常”区分开。

use std::net::Ipv4Addr;

use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, GetIpForwardTable2, GetUnicastIpAddressTable, SendARP, MIB_IF_ROW2,
    MIB_IF_TABLE2, MIB_IPFORWARD_TABLE2, MIB_UNICASTIPADDRESS_TABLE,
};
use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_INET};
use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, MediaConnectStateConnected};

const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const IF_TYPE_TUNNEL: u32 = 131;
const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
const IF_TYPE_IEEE80211: u32 = 71;

/// 一条默认路由的关键信息。
#[derive(Clone, Debug)]
pub struct DefaultRoute {
    pub if_index: u32,
    pub gateway: Ipv4Addr,
    pub metric: u32,
}

/// 网卡的媒体状态。
#[derive(Clone, Debug)]
pub struct IfState {
    pub if_index: u32,
    pub alias: String,
    pub description: String,
    pub oper_up: bool,
    pub media_connected: bool,
    pub mac: String,
    pub if_type: u32,
}

impl IfState {
    /// 是否是有意义的物理网卡（排除回环和 VPN 虚拟口）。
    pub fn is_physical_candidate(&self) -> bool {
        self.if_type != IF_TYPE_SOFTWARE_LOOPBACK && self.if_type != IF_TYPE_TUNNEL
    }

    pub fn is_wireless(&self) -> bool {
        self.if_type == IF_TYPE_IEEE80211
    }

    pub fn is_wired(&self) -> bool {
        self.if_type == IF_TYPE_ETHERNET_CSMACD
    }
}

/// 一次完整的链路快照。
#[derive(Clone, Debug, Default)]
pub struct LinkSnapshot {
    /// 是否存在 IPv4 默认路由。
    pub has_route: bool,
    pub if_index: u32,
    pub if_alias: String,
    pub oper_up: bool,
    pub media_connected: bool,
    pub gateway: Option<Ipv4Addr>,
    pub local_ip: Option<Ipv4Addr>,
    pub mac: String,
    /// 网关 ARP 是否得到应答；`None` 表示本轮没有测。
    pub gateway_reachable: Option<bool>,
    /// 所有候选网卡的摘要，便于教师端排查“网线插在另一个网口”。
    pub adapters: Vec<String>,
}

impl LinkSnapshot {
    /// 介质层面能否承载需要外网的业务（含连教师端）。
    pub fn media_ok(&self) -> bool {
        self.has_route && self.oper_up && self.media_connected
    }

    /// 一句话说明当前状态。
    pub fn describe(&self) -> String {
        if !self.has_route {
            return "没有 IPv4 默认路由".to_string();
        }
        if !self.oper_up || !self.media_connected {
            return format!("网卡 {} 介质断开", self.if_alias);
        }
        match self.gateway_reachable {
            Some(false) => "网关无 ARP 应答".to_string(),
            _ => "正常".to_string(),
        }
    }
}

fn sockaddr_to_ipv4(addr: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    unsafe {
        if addr.si_family != AF_INET {
            return None;
        }
        let raw = addr.Ipv4.sin_addr.S_un.S_addr;
        Some(Ipv4Addr::from(u32::from_be(raw)))
    }
}

fn ipv4_to_raw(ip: Ipv4Addr) -> u32 {
    u32::from_be(u32::from(ip))
}

fn format_mac(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

fn row_to_state(row: &MIB_IF_ROW2) -> IfState {
    let mac_len = (row.PhysicalAddressLength as usize).min(32);
    IfState {
        if_index: row.InterfaceIndex,
        alias: crate::array_to_string(&row.Alias),
        description: crate::array_to_string(&row.Description),
        // IF_OPER_STATUS::IfOperStatusUp == 1
        oper_up: row.OperStatus == IfOperStatusUp,
        // NET_IF_MEDIA_CONNECT_STATE: Unknown=0, Connected=1, Disconnected=2
        //
        // 曾经写成 `== 0`（把 Unknown 当成"已连接"）—— 正常在线的网卡返回的是 1，
        // 于是 media_connected 恒为 false：上线 20 秒宽限一过就判 NoCable
        // （HardDown），再按策略 180 秒后重启 —— 机器开机就进入重启循环。
        // 以前被"教师端链路通就算网络正常"的短路掩盖了，去掉那条以后立刻暴露。
        media_connected: row.MediaConnectState == MediaConnectStateConnected,
        mac: format_mac(&row.PhysicalAddress[..mac_len]),
        if_type: row.Type,
    }
}

/// 读取第一条 IPv4 默认路由（按 Metric 取最小）。
pub fn default_route() -> Option<DefaultRoute> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let err: WIN32_ERROR = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
    if !err.is_ok() || table.is_null() {
        return None;
    }
    let mut best: Option<DefaultRoute> = None;
    unsafe {
        let n = (*table).NumEntries as usize;
        let rows = (*table).Table.as_ptr();
        for i in 0..n {
            let row = &*rows.add(i);
            // 只关心 IPv4 默认路由：前缀长度 0。
            if row.DestinationPrefix.PrefixLength != 0 {
                continue;
            }
            if row.DestinationPrefix.Prefix.si_family != AF_INET {
                continue;
            }
            let Some(gw) = sockaddr_to_ipv4(&row.NextHop) else {
                continue;
            };
            // 0.0.0.0 的“网关”是 on-link 直连，不算默认网关。
            if gw.is_unspecified() {
                continue;
            }
            let candidate = DefaultRoute {
                if_index: row.InterfaceIndex,
                gateway: gw,
                metric: row.Metric,
            };
            match &best {
                Some(b) if b.metric <= candidate.metric => {}
                _ => best = Some(candidate),
            }
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    best
}

/// 读取指定网卡的媒体状态。
pub fn interface_state(if_index: u32) -> Option<IfState> {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let err: WIN32_ERROR = unsafe { GetIfTable2(&mut table) };
    if !err.is_ok() || table.is_null() {
        return None;
    }
    let mut found = None;
    unsafe {
        let n = (*table).NumEntries as usize;
        let rows = (*table).Table.as_ptr();
        for i in 0..n {
            let row = &*rows.add(i);
            if row.InterfaceIndex != if_index {
                continue;
            }
            found = Some(row_to_state(row));
            break;
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    found
}

/// 列出所有候选物理网卡。
pub fn list_adapters() -> Vec<IfState> {
    let mut out = Vec::new();
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let err: WIN32_ERROR = unsafe { GetIfTable2(&mut table) };
    if !err.is_ok() || table.is_null() {
        return out;
    }
    unsafe {
        let n = (*table).NumEntries as usize;
        let rows = (*table).Table.as_ptr();
        for i in 0..n {
            let st = row_to_state(&*rows.add(i));
            if st.is_physical_candidate() {
                out.push(st);
            }
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    out
}

/// 取指定网卡上的第一个非环回、非 169.254 的 IPv4 地址。
pub fn local_ipv4(if_index: u32) -> Option<Ipv4Addr> {
    let mut table: *mut MIB_UNICASTIPADDRESS_TABLE = std::ptr::null_mut();
    let err: WIN32_ERROR = unsafe { GetUnicastIpAddressTable(AF_INET, &mut table) };
    if !err.is_ok() || table.is_null() {
        return None;
    }
    let mut found = None;
    unsafe {
        let n = (*table).NumEntries as usize;
        let rows = (*table).Table.as_ptr();
        for i in 0..n {
            let row = &*rows.add(i);
            if row.InterfaceIndex != if_index {
                continue;
            }
            let Some(ip) = sockaddr_to_ipv4(&row.Address) else {
                continue;
            };
            if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
                continue;
            }
            found = Some(ip);
            break;
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    found
}

/// 对目标 IPv4 发一次 ARP 请求，得到应答即认为二层可达。
///
/// 只对同广播域地址有意义 —— 这正是默认网关的情况。
pub fn arp_probe(ip: Ipv4Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return false;
    }
    let mut mac = [0u8; 8];
    let mut len: u32 = mac.len() as u32;
    let ret = unsafe {
        SendARP(
            ipv4_to_raw(ip),
            0,
            mac.as_mut_ptr() as *mut core::ffi::c_void,
            &mut len,
        )
    };
    ret == 0 && len >= 6 && mac[..6].iter().any(|&b| b != 0)
}

/// 采集一次完整快照。
///
/// `probe_gateway` 为 false 时跳过 ARP 请求（只做本地判断，更快）。
pub fn snapshot(probe_gateway: bool, gateway_override: Option<Ipv4Addr>) -> LinkSnapshot {
    let adapters: Vec<String> = list_adapters()
        .into_iter()
        .map(|a| {
            format!(
                "{}|{}|{}|{}",
                a.alias,
                a.mac,
                if a.media_connected {
                    "connected"
                } else {
                    "disconnected"
                },
                if a.is_wireless() { "wifi" } else { "eth" }
            )
        })
        .collect();

    let route = default_route();
    let mut snap = LinkSnapshot {
        adapters,
        ..Default::default()
    };

    match route {
        Some(r) => {
            snap.has_route = true;
            snap.if_index = r.if_index;
            snap.gateway = Some(gateway_override.unwrap_or(r.gateway));
            match interface_state(r.if_index) {
                Some(state) => {
                    snap.if_alias = state.alias;
                    snap.oper_up = state.oper_up;
                    snap.media_connected = state.media_connected;
                    snap.mac = state.mac;
                }
                None => {
                    // 拿不到网卡表时不据此判定断网，只当未知。
                    snap.oper_up = true;
                    snap.media_connected = true;
                }
            }
            snap.local_ip = local_ipv4(r.if_index);
        }
        None => {
            // 没有默认路由：可能真没网，也可能只是路由被覆盖。
            // 看有没有任何网卡“线插着”，以区分“拔线”和“没配网关”。
            let any_connected = list_adapters().iter().any(|a| a.media_connected);
            snap.media_connected = any_connected;
            snap.oper_up = any_connected;
            snap.has_route = false;
        }
    }

    snap.gateway_reachable = if probe_gateway {
        snap.gateway.map(|g| arp_probe(g))
    } else {
        None
    };

    snap
}

/// 取本机“代表性” MAC：优先默认路由网卡，其次任一已连接网卡。
pub fn primary_mac() -> String {
    let snap = snapshot(false, None);
    if !snap.mac.is_empty() {
        return snap.mac;
    }
    list_adapters()
        .into_iter()
        .find(|a| a.media_connected && !a.mac.is_empty())
        .map(|a| a.mac)
        .unwrap_or_default()
}

/// 取本机对外 IPv4。
pub fn primary_ipv4() -> Option<Ipv4Addr> {
    snapshot(false, None).local_ip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_never_panics() {
        let s = snapshot(false, None);
        if !s.has_route {
            assert!(s.gateway.is_none());
        }
        let _ = s.describe();
    }

    #[test]
    fn mac_formatting() {
        assert_eq!(format_mac(&[0xAA, 0x0B, 0x00]), "AA-0B-00");
    }

    #[test]
    fn ipv4_raw_roundtrip() {
        let ip = Ipv4Addr::new(192, 168, 128, 1);
        assert_eq!(Ipv4Addr::from(u32::from_be(ipv4_to_raw(ip))), ip);
    }

    #[test]
    fn arp_probe_rejects_meaningless_targets() {
        assert!(!arp_probe(Ipv4Addr::UNSPECIFIED));
        assert!(!arp_probe(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn media_ok_requires_all_three() {
        let mut s = LinkSnapshot::default();
        assert!(!s.media_ok());
        s.has_route = true;
        s.oper_up = true;
        s.media_connected = true;
        assert!(s.media_ok());
    }

    /// 回归：NET_IF_MEDIA_CONNECT_STATE 的 Connected 是 1，不是 0。
    ///
    /// 以前写成 `row.MediaConnectState.0 == 0`（那是 Unknown）——正常在线的网卡
    /// 返回 1，于是 media_connected 恒为 false：一过启动宽限就判 NoCable → 重启，
    /// 机器进入"不停重启"的循环。
    #[test]
    fn media_connected_checks_the_connected_value() {
        use windows::Win32::NetworkManagement::Ndis::{
            MediaConnectStateConnected, MediaConnectStateDisconnected, MediaConnectStateUnknown,
        };
        assert_eq!(MediaConnectStateConnected.0, 1);
        assert_eq!(MediaConnectStateUnknown.0, 0);
        assert_eq!(MediaConnectStateDisconnected.0, 2);
    }
}
