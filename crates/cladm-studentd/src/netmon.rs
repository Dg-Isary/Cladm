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

pub fn run(hub: Arc<Hub>) {
    let started = Instant::now();
    let mut fail_streak: u32 = 0;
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

        // 网关探测按自己的节奏来，比采样慢得多，避免频繁发包。
        let do_probe = last_probe.elapsed() >= Duration::from_millis(net.gateway_probe_ms.max(500));
        if do_probe {
            last_probe = Instant::now();
        }
        let gateway_override = net
            .gateway_override
            .as_deref()
            .and_then(|s| s.trim().parse::<std::net::Ipv4Addr>().ok());

        let snap = netinfo::snapshot(do_probe, gateway_override);
        let media_ok = snap.media_ok();
        let gateway_ok = snap.gateway_reachable != Some(false);

        // 交叉验证：教师端链路是通的，就说明网络**能用**。
        //
        // 机房常见的坑：没有网关（或网关不在本机路由表里）时
        // has_route 永远是 false，会被判成"网线断开"而且永不恢复 ——
        // 可教师端明明连着。链路能通就是最硬的证据。
        let teacher_ok = hub.teacher_connected.load(Ordering::Relaxed);
        let healthy = (media_ok && gateway_ok) || teacher_ok;
        if !media_ok && teacher_ok {
            tracing::debug!("本机判定无默认路由/介质异常，但教师端链路正常 → 不算断网");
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
            if fail_streak == net.confirm_failures {
                let reason = hub.current_link_state();
                let reason = if reason.is_healthy() {
                    LinkState::NoGateway
                } else {
                    reason
                };
                down_since = Some(Instant::now());
                hub.record(Event::NetDown {
                    reason,
                    since_ms: now_ms(),
                });
                tracing::warn!("判定断网：{:?}（{}）", reason, reason.label());
            }

            // 断网持续超过策略阈值且动作是重启时执行。
            if let Some(since) = down_since {
                let down_ms = since.elapsed().as_millis() as i64;
                if net.action == NetAction::Restart && down_ms >= net.restart_after_ms {
                    hub.record(Event::NetRestart {
                        reason: hub.current_link_state(),
                        down_duration_ms: down_ms,
                    });
                    tracing::warn!("断网 {down_ms} ms，按策略重启工作站");
                    let _ = cladm_win::sys::power_action(true, 5);
                    // 给关机流程留出时间，别继续刷事件。
                    down_since = None;
                    fail_streak = 0;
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

    #[test]
    fn hysteresis_constants_are_sane() {
        let d = Duration::from_secs(30);
        assert!(d > Duration::from_secs(5));
        assert!(TEACHER_LOST_ALERT >= Duration::from_secs(10));
    }

    #[test]
    fn restart_threshold_is_not_instant() {
        let p = cladm_proto::NetPolicy::default();
        assert!(p.restart_after_ms >= 60_000, "默认不应在 1 分钟内重启");
        assert_eq!(p.action, NetAction::None);
    }
}
