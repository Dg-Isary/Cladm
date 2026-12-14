//! 断网监测。
//!
//! 三路证据交叉，全部是本地或低频的：
//! 1. 网卡介质状态 + 默认路由（本地，微秒级，拔线立刻可见）
//! 2. 网关 ARP 应答（低频探测，识别"线插着但上游断了"）
//! 3. 教师端心跳（只在 `probe_teacher` 开启时作为旁证）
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

/// 教师端失联多少秒后单独告警（此时本机网络是好的）。
const TEACHER_LOST_ALERT: Duration = Duration::from_secs(30);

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

/// 判定一次采样。
///
/// `teacher_ok` 权重最高：教师端链路是通的，就说明网络**能用**，
/// 不管本地路由表长什么样（不少机房不配默认网关）。
pub(crate) fn classify(snap: &cladm_win::netinfo::LinkSnapshot, teacher_ok: bool) -> Verdict {
    if teacher_ok {
        return Verdict::Ok;
    }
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
    let mut teacher_lost_since: Option<Instant> = None;
    let mut teacher_lost_reported = false;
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

        // 交叉验证：教师端链路是通的，就说明网络**能用**。
        //
        // 机房常见的坑：没有网关（或网关不在本机路由表里）时
        // has_route 永远是 false，会被判成"网线断开"而且永不恢复 ——
        // 可教师端明明连着。链路能通就是最硬的证据。
        let teacher_ok = hub.teacher_connected.load(Ordering::Relaxed);
        let verdict = classify(&snap, teacher_ok);
        let healthy = verdict == Verdict::Ok;
        if verdict == Verdict::SoftBad && !snap.has_route && teacher_ok {
            tracing::debug!("本机没有默认路由，但教师端链路正常 → 不算断网");
        }

        // 启动宽限：这段时间不判定、不计数。
        if started.elapsed() < STARTUP_GRACE {
            {
                let mut link = hub.link.lock().unwrap_or_else(|p| p.into_inner());
                *link = snap;
            }
            std::thread::sleep(Duration::from_millis(net.sample_ms.max(200)));
            continue;
        }

        {
            let mut link = hub.link.lock().unwrap_or_else(|p| p.into_inner());
            *link = snap;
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
                    "判定断网：{:?}（{}）—— 持续 {} ms，采样 {} 次",
                    reason,
                    reason.label(),
                    since.elapsed().as_millis(),
                    fail_streak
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
                        hub.record(Event::NetRestart {
                            reason: LinkState::NoCable,
                            down_duration_ms: down_ms,
                        });
                        tracing::warn!(
                            "拔网线/禁网卡已持续 {down_ms} ms，重启工作站（网络恢复后会补传这条记录）"
                        );
                        let _ = cladm_win::sys::power_action(true, 5);
                        // 给关机流程留出时间，别继续刷事件。
                        down_since = None;
                        fail_streak = 0;
                        unhealthy_since = None;
                    }
                }
            }
        }

        // ---- 教师端失联（本机网络正常时才有意义）----
        if healthy && net.probe_teacher {
            let connected = hub.teacher_connected.load(Ordering::Relaxed);
            match (connected, teacher_lost_since) {
                (true, Some(since)) => {
                    if teacher_lost_reported {
                        hub.record(Event::NetRestored {
                            reason: LinkState::NoTeacher,
                            since_ms: now_ms() - since.elapsed().as_millis() as i64,
                            duration_ms: since.elapsed().as_millis() as i64,
                        });
                    }
                    teacher_lost_since = None;
                    teacher_lost_reported = false;
                }
                (false, None) => {
                    teacher_lost_since = Some(Instant::now());
                }
                (false, Some(since)) => {
                    if !teacher_lost_reported && since.elapsed() >= TEACHER_LOST_ALERT {
                        teacher_lost_reported = true;
                        hub.record(Event::TeacherLost {
                            since_ms: now_ms() - since.elapsed().as_millis() as i64,
                            duration_ms: since.elapsed().as_millis() as i64,
                        });
                        tracing::warn!("与教师端失联 {} 秒", since.elapsed().as_secs());
                    }
                }
                (true, None) => {}
            }
        } else {
            teacher_lost_since = None;
            teacher_lost_reported = false;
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
    fn teacher_link_overrides_local_evidence() {
        // 机房不配默认网关时 has_route 永远是 false。只要教师链路通，
        // 就必须算健康 —— 否则会一直报"断网"而且永远等不到恢复。
        assert_eq!(classify(&snap(true, true, false, None), true), Verdict::Ok);
        assert_eq!(classify(&snap(false, false, false, None), true), Verdict::Ok);
    }

    #[test]
    fn unplugged_cable_is_hard_down() {
        // 拔线 / 网卡禁用：确定性事件，和"网关丢包"不是一回事。
        assert_eq!(
            classify(&snap(false, false, false, None), false),
            Verdict::HardDown
        );
        assert_eq!(
            classify(&snap(true, false, true, Some(true)), false),
            Verdict::HardDown
        );
    }

    #[test]
    fn missing_route_or_gateway_is_soft() {
        // 介质正常但没默认路由：可能是机房拓扑，属模糊情形。
        assert_eq!(
            classify(&snap(true, true, false, None), false),
            Verdict::SoftBad
        );
        // 网关单次不应答：更模糊（交换机遇发丢包很常见）。
        assert_eq!(
            classify(&snap(true, true, true, Some(false)), false),
            Verdict::SoftBad
        );
        // 一路正常。
        assert_eq!(
            classify(&snap(true, true, true, Some(true)), false),
            Verdict::Ok
        );
        // 本轮没探测网关（None）不算失败。
        assert_eq!(classify(&snap(true, true, true, None), false), Verdict::Ok);
    }

    #[test]
    fn gateway_probe_is_off_by_default() {
        // 默认不发任何额外网络请求：教师链路已经覆盖"网络可用"，
        // 而 SendARP 会阻塞到超时、还会在多客户端场景引入额外流量。
        let p = cladm_proto::NetPolicy::default();
        assert!(!p.gateway_probe, "默认不该对网关发 ARP");
        // 不探测时 gateway_reachable 恒为 None，classify 不该因此判坏。
        assert_eq!(
            classify(&snap(true, true, true, None), false),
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
        assert!(TEACHER_LOST_ALERT >= Duration::from_secs(10));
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
