//! 浏览器扩展「防卸载」看守。
//!
//! `extcfg` 启动时把 Chrome/Edge 的企业策略写成
//! `ExtensionSettings\<ID> = {"installation_mode":"force_installed","update_url":...}`。
//! 这样浏览器把扩展标成「由贵单位管理」，学生点不了「移除 / 停用」。
//!
//! 但策略是写在 HKLM 注册表里的 —— 有管理员权限的学生可以把它删掉，
//! Chrome 一刷新策略扩展就又能卸载了。而 extcfg 只在服务启动时写一次，删了不会回来。
//!
//! 这个线程每 15 秒检查一遍：4 个浏览器的 ExtensionSettings / Forcelist 键是否都还在、
//! 模式是否还是 force_installed、update_url 是否指向当前端口：
//! * 少了 / 被改了 → 立刻用 SYSTEM 权限写回；
//! * 之前是好的、现在没了 → 给教师端记一条 `Tamper` 事件（「浏览器扩展企业策略被删除」）。
//!
//! 只在「正常 → 不正常」那一下记事件，不会每轮刷屏。

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use cladm_proto::Event;

use crate::hub::Hub;

/// 每 15 秒检查一次（每秒看一次 stop，停机不会拖）。
const CHECK_SECS: u64 = 15;

pub fn run(hub: Arc<Hub>) {
    // 是否见过「策略齐全」的状态：只有见过之后又变缺，才算被学生删了（记 Tamper）。
    let mut ever_ok = false;
    // 同一次被删只记一条事件；恢复正常后重置。
    let mut reported = false;
    let mut missing_pkg_logged = false;

    loop {
        if hub.stop.load(Ordering::SeqCst) {
            break;
        }
        let port = crate::extcfg::active_port();
        if port != 0 {
            if let Some((id, version, _)) = crate::extcfg::ext_package() {
                missing_pkg_logged = false;
                let gaps = cladm_win::registry::extension_policy_gaps(&id);
                let url_ok = cladm_win::registry::read_extension_policy_raw(&id)
                    .map(|j| j.contains(&format!("localhost:{port}")))
                    .unwrap_or(false);
                if gaps.is_empty() && url_ok {
                    if !ever_ok {
                        tracing::info!("扩展防卸载：企业策略齐全（{id} v{version}）");
                    }
                    ever_ok = true;
                    reported = false;
                } else {
                    let url = format!("http://localhost:{port}{}", crate::extcfg::EXT_UPDATE_PATH);
                    match cladm_win::registry::install_extension_policy(&id, &url) {
                        Ok(keys) => {
                            tracing::warn!(
                                "扩展防卸载：策略缺失或被改（{} 处），已自动写回 {} 个键",
                                gaps.len().max(1),
                                keys.len()
                            );
                            if ever_ok && !reported {
                                reported = true;
                                let what = if gaps.is_empty() {
                                    "浏览器扩展企业策略被改动"
                                } else {
                                    "浏览器扩展企业策略被删除"
                                };
                                hub.record(Event::Tamper {
                                    what: what.to_string(),
                                    detail: format!(
                                        "已自动恢复强制安装策略（扩展 {id} v{version}）"
                                    ),
                                });
                            }
                        }
                        Err(e) => tracing::warn!("扩展防卸载：写回企业策略失败: {e}"),
                    }
                }
            } else if !missing_pkg_logged {
                missing_pkg_logged = true;
                tracing::warn!(
                    "扩展防卸载：安装目录缺少 cladm-ext.id / cladm-ext.crx，跳过看守"
                );
            }
        }

        // 1 秒切片睡眠：停机时 1 秒内能退出
        for _ in 0..CHECK_SECS {
            if hub.stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}
