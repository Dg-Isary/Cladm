//! 注册表写入探测（诊断扩展策略为什么写不进去）。
//!
//! 用法（需要管理员）：`regprobe.exe <输出文件>`
//!
//! 直接用 cladm-win 自己的实现写策略键，逐级报告每一步的真实 Win32 错误码。

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "regprobe.txt".into());
    let id = "dndlidhnhbjljgchkomhhojpfpgncgii";
    let url = "http://127.0.0.1:5120/cladm/update.xml";

    let mut lines = Vec::new();
    lines.push(format!(
        "身份: {}",
        if cladm_win::service::running_as_system() {
            "SYSTEM"
        } else {
            "非 SYSTEM"
        }
    ));

    // ① 先看外部安装键能不能写（这个在真机上确实写成功了）
    match cladm_win::registry::install_external_extension(
        id,
        r"C:\Program Files\cladm\cladm-ext.crx",
        "4.0",
    ) {
        Ok(keys) => lines.push(format!("外部安装键: OK（{} 个）", keys.len())),
        Err(e) => lines.push(format!("外部安装键: 失败 {e}")),
    }

    // ② 企业策略键（真机上失败的那个）
    match cladm_win::registry::install_extension_policy(id, url) {
        Ok(keys) => {
            lines.push(format!("企业策略: OK（{} 个键）", keys.len()));
            for k in keys {
                lines.push(format!("  {k}"));
            }
        }
        Err(e) => lines.push(format!("企业策略: 失败 {e}")),
    }

    // ③ 读回确认
    match cladm_win::registry::read_extension_policy(id) {
        Some(mode) => lines.push(format!("读回 installation_mode = {mode}")),
        None => lines.push("读回: 读不到（键或值不存在）".into()),
    }

    // ④ 清理，别把测试机器弄脏
    let _ = cladm_win::registry::remove_extension_policy(id);
    lines.push("已清理策略键".into());

    let body = lines.join("\r\n");
    println!("{body}");
    if let Err(e) = std::fs::write(&out, &body) {
        eprintln!("写结果文件失败: {e}");
    }
}
