//! 断网监测（只看本机证据）。
//!
//! 1. 网卡介质状态 + 默认路由（本地，微秒级，拔线立刻可见）
//! 2. 网关 ARP 应答（低频探测，识别"线插着但上游断了"）
//!
//! **教师端在不在线不参与任何判定**：老师还没开机不等于学生断网；
//! 只有本机硬件层面的断开（拔网线 / 禁用网卡）才按策略重启。
//!
//! 用 `confirm_failures` 做迟滞：连续多次判定不健康才算断网，避免交换机
//! 闪断、ARP 抖动造成误报。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cladm_proto::{Event, LinkState, NetAction};
use cladm_win::netinfo;

use crate::config::now_ms;
use crate::hub::Hub;

/// 启动后这段时间内不判定断网。
///
/// 开机瞬间网卡/路由常常还没就绪，会误报"网线断开"，而且之后再也等不到恢复事件。
const STARTUP_GRACE: Duration = Duration::from_secs(20);

/// 介质明确断开（拔线 / 网卡被禁用）要持续这么久才报。
///
/// 这类是确定性事件，本该立刻报；但插拔网卡、休眠唤醒瞬间会有一两次采样是
/// `media_connected=false`，留 3 秒防抖，既不误报也不迟钝。
const HARD_CONFIRM: Duration = Duration::from_secs(3);

/// 模糊不健康（无默认路由 / 网关不应答）要持续这么久才报。
///
/// **这是误报的主要来源**：机房常没有网关、或网关对 ICMP 不回应、或交换机
/// 偶发丢一两个包。以前"连续 3 次采样"（≈3 秒）就判，抖一下就报一次。
const SOFT_CONFIRM: Duration = Duration::from_secs(20);

/// 一次采样的结论。
///
/// 关键是把"确定性事件"和"可能抖动的情况"分开：
/// 拔网线要立刻知道，网关 ping 丢一个包不该算断网。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Verdict {
    Ok,
    /// 介质层明确断开：拔线、网卡禁用。
    HardDown,
    /// 本地证据不利，但可能是机房拓扑（无网关）或探测抖动。
    SoftBad,
}

/// 判定一次采样（只看本机证据，与教师端在不在线无关）。
pub(crate) fn classify(snap: &cladm_win::netinfo::LinkSnapshot) -> Verdict {
    if !snap.media_connected || !snap.oper_up {
        return Verdict::HardDown;
    }
    if !snap.has_route || snap.gateway_reachable == Some(false) {
        return Verdict::SoftBad;
    }
    Verdict::Ok
}

pub fn run(hub: Arc<Hub>) {
    let started = Instant::now();
    let mut fail_streak: u32 = 0;
    // 当前这段"不健康"是什么时候开始的，以及是哪一类。
    let mut unhealthy_since: Option<(Instant, Verdict)> = None;
    let mut down_since: Option<Instant> = None;
    let mut last_probe = Instant::now() - Duration::from_secs(60);

    while !hub.stop.load(Ordering::SeqCst) {
        let cfg = hub.config();
        let net = cfg.net.clone();

        if !net.enabled {
            std::thread::sleep(Duration::from_millis(1000));
            continue;
        }

        // 教师端下课关机 / 紧急停止期间：不判定、不重启。
        //
        // 否则学生收拾东西时拔了网线，正好撞上下课关机流程，
        // 会被这里判成"逃避监控"并抢着重启 —— 关机变重启。
        if cladm_win::sys::stop_all_requested(&hub.paths.root)
            || cladm_win::sys::kill_switch_present()
        {
            fail_streak = 0;
            unhealthy_since = None;
            down_since = None;
            std::thread::sleep(Duration::from_millis(net.sample_ms.max(200)));
            continue;
        }

        // 网关探测按自己的节奏来，比采样慢得多，避免频繁发包。
        //
        // **默认根本不做**（`gateway_probe = false`）：教师端心跳已经是最强的
        // "网络可用"证据，而 `SendARP` 对不存在的地址会阻塞到超时，
        // 反而拖慢采样节奏。多客户端场景下也不想再引入额外网络动作。
        let do_probe =
            net.gateway_probe && last_probe.elapsed() >= Duration::from_millis(net.gateway_probe_ms.max(500));
        if do_probe {
            last_probe = Instant::now();
        }
        let gateway_override = net
            .gateway_override
            .as_deref()
            .and_then(|s| s.trim().parse::<std::net::Ipv4Addr>().ok());

        let snap = netinfo::snapshot(do_probe, gateway_override);

        // 只看本机证据判定；教师端在不在线不参与（老师还没开机 ≠ 学生断网）。
        let verdict = classify(&snap);
        let healthy = verdict == Verdict::Ok;

        // 启动宽限：这段时间不判定、不计数。
        if started.elapsed() < STARTUP_GRACE {
            {
                let mut link = hub.link.lock().unwrap_or_else(|p| p.into_inner());
                *link = snap.clone();
            }
            std::thread::sleep(Duration::from_millis(net.sample_ms.max(200)));
            continue;
        }

        {
            let mut link = hub.link.lock().unwrap_or_else(|p| p.into_inner());
            *link = snap.clone();
        }

        if healthy {
            fail_streak = 0;
            unhealthy_since = None;
            if let Some(since) = down_since.take() {
                let reason = hub.current_link_state();
                let reason = if reason.is_healthy() {
                    LinkState::NoCable
                } else {
                    reason
                };
                hub.record(Event::NetRestored {
                    reason,
                    since_ms: now_ms() - since.elapsed().as_millis() as i64,
                    duration_ms: since.elapsed().as_millis() as i64,
                });
                tracing::info!("网络恢复，中断 {} ms", since.elapsed().as_millis());
            }
        } else {
            fail_streak = fail_streak.saturating_add(1);

            // 起算或换类：从软变硬（或反过来）都重新计时，
            // 免得"软抖了 19 秒 + 硬断 1 秒"被当成硬断 20 秒。
            let since = match unhealthy_since {
                Some((t, k)) if k == verdict => t,
                _ => {
                    let t = Instant::now();
                    unhealthy_since = Some((t, verdict));
                    t
                }
            };

            // **按时长判定，不按次数**：次数受 sample_ms 影响，
            // 3 次×1 秒 = 3 秒就报，太容易误报。
            let need = match verdict {
                Verdict::HardDown => HARD_CONFIRM,
                _ => SOFT_CONFIRM,
            };
            let confirmed =
                since.elapsed() >= need && fail_streak >= net.confirm_failures.max(1);

            if confirmed && down_since.is_none() {
                let reason = match verdict {
                    Verdict::HardDown => LinkState::NoCable,
                    _ => LinkState::NoGateway,
                };
                down_since = Some(since);
                hub.record(Event::NetDown {
                    reason,
                    since_ms: now_ms(),
                });
                tracing::warn!(
                    "判定断网：{:?}（{}）—— 持续 {} ms，采样 {} 次（网卡 {} oper_up={} media_connected={} has_route={}）",
                    reason,
                    reason.label(),
                    since.elapsed().as_millis(),
                    fail_streak,
                    snap.if_alias,
                    snap.oper_up,
                    snap.media_connected,
                    snap.has_route
                );
            }

            // **只对"拔网线 / 禁用网卡"（HardDown）重启。**
            //
            // 为什么不碰 SoftBad：无路由/网关不应答在机房里太常见，
            // 也可能是拓扑问题，拿它触发重启会误伤正常机器 —— 那种只告警。
            //
            // 为什么必须重启：学生拔线的目的就是逃避监控，而教师端此时
            // 只能看到"离线"，拿不到真实状态。重启后网络恢复，
            // spool 里的 NetDown / NetRestart 才补传得出去。
            if net.action == NetAction::Restart && verdict == Verdict::HardDown {
                if let Some(since) = down_since {
                    // 教师端下课关机 / 紧急停止期间不要抢着重启，
                    // 否则会把正常关机变成"重启"。
                    let busy = cladm_win::sys::stop_all_requested(&hub.paths.root)
                        || cladm_win::sys::kill_switch_present();
                    let down_ms = since.elapsed().as_millis() as i64;
                    if !busy && down_ms >= net.restart_after_ms as i64 {
                        // 整机重启前先在屏幕上警告（复用下课全屏窗），倒计时内网络恢复 / 进入
                        // 下课关机流程则取消重启。
                        let warn_secs: u64 = 15;
                        let reason = format!(
                            "网络已断开 {} 秒，为防止脱离课堂管理，本机将在 {} 秒后自动重启（恢复网络可取消）",
                            down_ms / 1000,
                            warn_secs
                        );
                        tracing::warn!(
                            "拔网线/禁网卡已持续 {down_ms} ms → 屏幕警告 {warn_secs} 秒后重启（恢复网络则取消）"
                        );
                        crate::ipc::push_reboot_warning("netdown", warn_secs as u32, &reason);

                        let deadline = Instant::now() + Duration::from_secs(warn_secs);
                        let mut recovered = false;
                        let mut aborted = false;
                        while Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(1000));
                            if hub.stop.load(Ordering::SeqCst) {
                                aborted = true;
                                break;
                            }
                            if cladm_win::sys::stop_all_requested(&hub.paths.root)
                                || cladm_win::sys::kill_switch_present()
                            {
                                aborted = true;
                                break;
                            }
                            let snap2 = netinfo::snapshot(false, gateway_override);
                            if classify(&snap2) == Verdict::Ok {
                                recovered = true;
                                break;
                            }
                        }
                        if recovered {
                            crate::ipc::push_reboot_warning_cancel();
                            tracing::info!("断网在重启倒计时内恢复，已取消重启");
                            down_since = None;
                            fail_streak = 0;
                            unhealthy_since = None;
                        } else if aborted {
                            crate::ipc::push_reboot_warning_cancel();
                            tracing::info!("重启倒计时内进入下课/停止流程，取消本次断网重启");
                            down_since = None;
                        } else {
                            hub.record(Event::NetRestart {
                                reason: LinkState::NoCable,
                                down_duration_ms: since.elapsed().as_millis() as i64,
                            });
                            tracing::warn!(
                                "拔网线/禁网卡警告倒计时结束，重启工作站（网络恢复后会补传这条记录）"
                            );
                            let _ = cladm_win::sys::set_stop_all(&hub.paths.root, true);
                            let _ = cladm_win::sys::power_action(true, 0);
                            // 给关机流程留出时间，别继续刷事件。
                            down_since = None;
                            fail_streak = 0;
                            unhealthy_since = None;
                        }
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(net.sample_ms.max(200)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_win::netinfo::LinkSnapshot;

    fn snap(media: bool, oper: bool, route: bool, gw: Option<bool>) -> LinkSnapshot {
        LinkSnapshot {
            has_route: route,
            if_index: 1,
            if_alias: "eth".into(),
            oper_up: oper,
            media_connected: media,
            gateway: None,
            local_ip: None,
            mac: String::new(),
            gateway_reachable: gw,
            adapters: Vec::new(),
        }
    }

    #[test]
    fn verdict_ignores_teacher_presence() {
        // 判定只看本机证据：教师端在不在线都一样。
        // 介质正常且有路由 → 健康（老师没开机也不报断网）。
        assert_eq!(classify(&snap(true, true, true, None)), Verdict::Ok);
        // 没路由 → SoftBad（只告警，不重启）。
        assert_eq!(classify(&snap(true, true, false, None)), Verdict::SoftBad);
        // 拔线 / 网卡禁用 → HardDown（按策略重启）。
        assert_eq!(classify(&snap(false, false, false, None)), Verdict::HardDown);
    }

    #[test]
    fn unplugged_cable_is_hard_down() {
        // 拔线 / 网卡禁用：确定性事件，和"网关丢包"不是一回事。
        assert_eq!(
            classify(&snap(false, false, false, None)),
            Verdict::HardDown
        );
        assert_eq!(
            classify(&snap(true, false, true, Some(true))),
            Verdict::HardDown
        );
    }

    #[test]
    fn missing_route_or_gateway_is_soft() {
        // 介质正常但没默认路由：可能是机房拓扑，属模糊情形。
        assert_eq!(
            classify(&snap(true, true, false, None)),
            Verdict::SoftBad
        );
        // 网关单次不应答：更模糊（交换机遇发丢包很常见）。
        assert_eq!(
            classify(&snap(true, true, true, Some(false))),
            Verdict::SoftBad
        );
        // 一路正常。
        assert_eq!(
            classify(&snap(true, true, true, Some(true))),
            Verdict::Ok
        );
        // 本轮没探测网关（None）不算失败。
        assert_eq!(classify(&snap(true, true, true, None)), Verdict::Ok);
    }

    #[test]
    fn gateway_probe_is_off_by_default() {
        // 默认不发任何额外网络请求：SendARP 会阻塞到超时、
        // 还会在多客户端场景引入额外流量。
        let p = cladm_proto::NetPolicy::default();
        assert!(!p.gateway_probe, "默认不该对网关发 ARP");
        // 不探测时 gateway_reachable 恒为 None，classify 不该因此判坏。
        assert_eq!(
            classify(&snap(true, true, true, None)),
            Verdict::Ok
        );
    }

    #[test]
    fn soft_confirmation_is_much_longer_than_hard() {
        assert!(
            SOFT_CONFIRM >= Duration::from_secs(15),
            "模糊情况必须给足抖动余量，否则就是误报"
        );
        assert!(HARD_CONFIRM < SOFT_CONFIRM);
        assert!(HARD_CONFIRM >= Duration::from_secs(2), "也要留一点防抖");
    }

    #[test]
    fn hysteresis_constants_are_sane() {
        assert!(STARTUP_GRACE >= Duration::from_secs(10), "开机瞬间网卡还没就绪");
    }

    #[test]
    fn restart_defaults_to_on_for_unplugged_cable() {
        // 拔网线/禁网卡：不需要老师配置，默认就重启。
        // 教师端此时只能看到"离线"，拿不到真实状态。
        let p = cladm_proto::NetPolicy::default();
        assert_eq!(p.action, NetAction::Restart, "默认就应该重启");
        assert!(
            p.restart_after_ms <= 60_000,
            "检测要在 1 分钟内完成，实际 {} ms",
            p.restart_after_ms
        );
        assert!(p.restart_after_ms >= 20_000, "也要给插拔留余量");
    }
}
