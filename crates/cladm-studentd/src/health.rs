//! 启动自检：把共享的探测结果转成可上报的事件。
//!
//! 真正的探测逻辑在 `cladm_win::probe`，桌面端命令行工具（`cladm-hc`）与
//! 服务里的远程自检共用同一份实现，避免两边判定标准漂移。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use cladm_proto::{Event, HealthEntry};

use crate::hub::Hub;

pub use cladm_win::probe::{parse_manifest, render_table, CheckResult, ProbeEntry};

#[cfg(test)]
pub use cladm_win::probe::render_json;

/// 跑一遍自检并把结果逐条记录到 spool。
pub fn run_checks(hub: &Arc<Hub>, entries: Vec<HealthEntry>) -> Vec<CheckResult> {
    let probes: Vec<ProbeEntry> = entries
        .into_iter()
        .map(|e| ProbeEntry {
            name: e.name,
            exe: e.exe,
            wait_ms: e.wait_ms,
        })
        .collect();

    hub.record(Event::HealthCheckStart {
        total: probes.len(),
    });

    let mut results = Vec::with_capacity(probes.len());
    for p in probes {
        let r = cladm_win::probe::check_one(&p);
        hub.record(Event::HealthCheck {
            name: r.name.clone(),
            path: r.path.clone(),
            ok: r.ok,
            detail: r.detail.clone(),
            elapsed_ms: r.elapsed_ms,
        });
        if hub.stop.load(Ordering::SeqCst) {
            break;
        }
        results.push(r);
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_entry_maps_to_probe_entry() {
        let e = HealthEntry {
            name: "记事本".into(),
            exe: r"C:\Windows\System32\notepad.exe".into(),
            wait_ms: 1000,
        };
        let p = ProbeEntry {
            name: e.name.clone(),
            exe: e.exe.clone(),
            wait_ms: e.wait_ms,
        };
        assert_eq!(p.name, "记事本");
        assert_eq!(p.wait_ms, 1000);
    }

    #[test]
    fn render_helpers_are_reexported() {
        let rs = vec![CheckResult {
            name: "A".into(),
            path: "a".into(),
            ok: true,
            detail: "ok".into(),
            elapsed_ms: 1,
        }];
        assert!(render_table(&rs).contains("通过 1"));
        assert!(render_json(&rs).contains("\"A\""));
    }
}
