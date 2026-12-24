//! 网络配置更改校验：学生机当前 IPv4 是否还在教师端期望的 CIDR 网段内。
//!
//! 教师端策略 `AgentConfig.netcfg`（默认不启用；CIDR 可在策略页点「自动获取学生 IP」填入）。
//! 有可用 IPv4、但没有任何一个落在期望 CIDR 内 → 视为网络配置被改动：
//! 全屏警告倒计时（恢复网段/老师改策略/下课流程可取消）→ 按动作「重启整机」或「仅警告」；
//! 事件 `NetConfigChanged` 先经 `hub.record` 写 spool，断网期间发生也会在重新联网后补传。

use std::net::Ipv4Addr;
use std::time::Duration;

use cladm_proto::{Event, NetCfgAction};

use crate::hub::Hub;

/// 解析 IPv4 CIDR：`192.168.1.0/24` → (网络地址 u32, 前缀长度)。
pub fn parse_cidr(s: &str) -> Option<(u32, u8)> {
    let (ip, len) = s.trim().split_once('/')?;
    let ip: Ipv4Addr = ip.trim().parse().ok()?;
    let len: u8 = len.trim().parse().ok()?;
    if len > 32 {
        return None;
    }
    Some((u32::from(ip), len))
}

pub fn in_cidr(ip: Ipv4Addr, cidr: &str) -> Option<bool> {
    let (net, len) = parse_cidr(cidr)?;
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    Some((u32::from(ip) & mask) == (net & mask))
}

fn local_ipv4s() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for a in cladm_win::netinfo::list_adapters() {
        if !a.oper_up {
            continue;
        }
        if let Some(ip) = cladm_win::netinfo::local_ipv4(a.if_index) {
            if !ip.is_loopback() && !ip.is_link_local() {
                out.push(ip);
            }
        }
    }
    if out.is_empty() {
        if let Some(ip) = cladm_win::netinfo::primary_ipv4() {
            if !ip.is_loopback() {
                out.push(ip);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn inside(ips: &[Ipv4Addr], cidr: &str) -> bool {
    ips.iter().any(|ip| in_cidr(*ip, cidr).unwrap_or(false))
}

pub fn run(hub: std::sync::Arc<Hub>) {
    let mut reported = false;
    let mut last_bad_cidr = String::new();
    loop {
        if hub.stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
        let p = hub.config().netcfg;
        if !p.enabled {
            reported = false;
            last_bad_cidr.clear();
            continue;
        }
        if parse_cidr(&p.cidr).is_none() {
            if last_bad_cidr != p.cidr {
                tracing::warn!("网络配置校验：CIDR {:?} 无效，跳过校验", p.cidr);
                last_bad_cidr = p.cidr.clone();
            }
            reported = false;
            continue;
        }
        last_bad_cidr.clear();
        let ips = local_ipv4s();
        if ips.is_empty() {
            // 完全没 IP（断网/DHCP 中）：交给断网守护；等重新联网拿到 IP 后再校验。
            continue;
        }
        if inside(&ips, &p.cidr) {
            if reported {
                tracing::info!("网络配置校验恢复：当前 IP 已回到期望网段 {}", p.cidr);
            }
            reported = false;
            continue;
        }
        if reported {
            continue;
        }
        let actual = ips
            .iter()
            .map(|ip| ip.to_string())
            .collect::<Vec<_>>()
            .join("、");
        let warn_secs = p.warn_secs.clamp(1, 300);
        let (kind, tail) = match p.action {
            NetCfgAction::RestartPc => (
                "netcfg",
                format!("将在 {warn_secs} 秒后自动重启电脑（恢复原网络配置可取消）"),
            ),
            NetCfgAction::WarnOnly => (
                "netcfg_warn",
                format!("仅屏幕警告 {warn_secs} 秒并上报教师端，不会自动重启（恢复原网络配置可取消）"),
            ),
        };
        let reason = format!(
            "网络配置已更改：当前 IP {} 不在教师端期望的网段 {}（{}）",
            actual, p.cidr, tail
        );
        tracing::warn!("网络配置校验：{reason}");
        crate::ipc::push_reboot_warning(kind, warn_secs, &reason);
        let deadline = std::time::Instant::now() + Duration::from_secs(warn_secs as u64);
        let mut recovered = false;
        let mut aborted = false;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1000));
            if hub.stop.load(std::sync::atomic::Ordering::SeqCst)
                || cladm_win::sys::stop_all_requested(&hub.paths.root)
                || cladm_win::sys::kill_switch_present()
            {
                aborted = true;
                break;
            }
            let cur = hub.config().netcfg;
            if !cur.enabled || cur.cidr != p.cidr || cur.action != p.action {
                aborted = true;
                break;
            }
            let now_ips = local_ipv4s();
            if !now_ips.is_empty() && inside(&now_ips, &p.cidr) {
                recovered = true;
                break;
            }
        }
        if recovered {
            crate::ipc::push_reboot_warning_cancel();
            tracing::info!("网络配置在警告倒计时内恢复原网段，取消网络配置校验惩罚");
            reported = false;
            continue;
        }
        if aborted {
            crate::ipc::push_reboot_warning_cancel();
            tracing::info!("网络配置校验警告倒计时内策略被关闭/改动或进入下课流程，取消惩罚");
            reported = false;
            continue;
        }
        let action_name = match p.action {
            NetCfgAction::RestartPc => "restart_pc",
            NetCfgAction::WarnOnly => "warn_only",
        };
        // 先入 spool（断网/重启后重新联网时链路线程补传这条上报）。
        hub.record(Event::NetConfigChanged {
            expected: p.cidr.clone(),
            actual: actual.clone(),
            action: action_name.to_string(),
        });
        match p.action {
            NetCfgAction::RestartPc => {
                tracing::warn!(
                    "网络配置不符（当前 {actual}，期望 {}）：警告 {warn_secs} 秒后重启整机",
                    p.cidr
                );
                let _ = cladm_win::sys::set_stop_all(&hub.paths.root, true);
                match cladm_win::sys::power_action(true, 0) {
                    Ok(what) => {
                        tracing::warn!("网络配置校验：已发起重启电脑（{what}）");
                        reported = true;
                    }
                    Err(e) => {
                        tracing::warn!("网络配置校验：重启电脑失败: {e}");
                        reported = false;
                    }
                }
            }
            NetCfgAction::WarnOnly => {
                crate::ipc::push_reboot_warning_cancel();
                reported = true;
                tracing::warn!(
                    "网络配置不符（当前 {actual}，期望 {}）：仅警告并上报，不重启",
                    p.cidr
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_membership() {
        assert_eq!(parse_cidr("192.168.1.0/24"), Some((0xC0A8_0100, 24)));
        assert_eq!(parse_cidr("bad"), None);
        assert_eq!(parse_cidr("192.168.1.1/33"), None);
        let ip: Ipv4Addr = "192.168.1.57".parse().unwrap();
        assert_eq!(in_cidr(ip, "192.168.1.0/24"), Some(true));
        assert_eq!(in_cidr(ip, "192.168.2.0/24"), Some(false));
        assert_eq!(in_cidr(ip, "0.0.0.0/0"), Some(true));
        assert_eq!(in_cidr(ip, "bad"), None);
    }
}
