//! Windows 防火墙：按**程序**放行入站（原生 COM，不经过 `netsh`/脚本）。
//!
//! 为什么按程序而不是按端口：教师端三个端口都是协商出来的（避开被占用的），
//! 按端口写规则下次启动就失效。所以规则绑在 exe 上 —— 不管它今天占到哪个端口都能收包。
//!
//! 需要管理员权限。

use anyhow::{anyhow, Result};
use windows::core::{BSTR, GUID};
use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, INetFwRule, INetFwRules, NET_FW_ACTION_ALLOW, NET_FW_RULE_DIRECTION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};

// windows crate 没有导出这两个 CLSID，这里按文档值写死。
const CLSID_NET_FW_POLICY2: GUID = GUID::from_u128(0xE2B3_C97F_6AE1_41AC_817A_F6F9_2166_D7DD);
const CLSID_NET_FW_RULE: GUID = GUID::from_u128(0x2C5B_C43E_3369_4C33_AB0C_BE94_6967_7AF4);

/// 入站方向（`NET_FW_RULE_DIR_IN`）。
const DIR_IN: NET_FW_RULE_DIRECTION = NET_FW_RULE_DIRECTION(1);
const PROTO_TCP: i32 = 6;
const PROTO_UDP: i32 = 17;

fn rules() -> Result<INetFwRules> {
    unsafe {
        // 忽略 RPC_E_CHANGED_MODE：当前线程已经用别的模型初始化过也能继续用。
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let policy: INetFwPolicy2 =
            CoCreateInstance(&CLSID_NET_FW_POLICY2, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| anyhow!("创建 NetFwPolicy2 失败: {e}"))?;
        policy
            .Rules()
            .map_err(|e| anyhow!("读取防火墙规则集失败: {e}"))
    }
}

/// 放行一个程序的入站 TCP + UDP。
///
/// `name` 是规则显示名（会加 ` TCP`/` UDP` 后缀）。同名的旧规则先删掉再重建，
/// 这样改了 exe 路径也不会留下失效规则。
pub fn allow_program_inbound(name: &str, exe: &str) -> Result<()> {
    let rules = rules()?;
    for (suffix, proto) in [("TCP", PROTO_TCP), ("UDP", PROTO_UDP)] {
        let rule_name = format!("{name} {suffix}");
        let bname = BSTR::from(rule_name.as_str());
        unsafe {
            // 旧规则删不掉不算错（本来就没有）。
            let _ = rules.Remove(&bname);

            let rule: INetFwRule =
                CoCreateInstance(&CLSID_NET_FW_RULE, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| anyhow!("创建防火墙规则对象失败: {e}"))?;
            rule.SetName(&bname)
                .map_err(|e| anyhow!("设置规则名失败: {e}"))?;
            rule.SetDescription(&BSTR::from(
                "cladm 教师端入站（端口为协商结果，因此按程序放行）",
            ))
            .map_err(|e| anyhow!("设置规则说明失败: {e}"))?;
            rule.SetApplicationName(&BSTR::from(exe))
                .map_err(|e| anyhow!("设置规则程序路径失败: {e}"))?;
            rule.SetProtocol(proto)
                .map_err(|e| anyhow!("设置协议失败: {e}"))?;
            rule.SetDirection(DIR_IN)
                .map_err(|e| anyhow!("设置方向失败: {e}"))?;
            rule.SetAction(NET_FW_ACTION_ALLOW)
                .map_err(|e| anyhow!("设置动作失败: {e}"))?;
            rule.SetEnabled(VARIANT_BOOL(-1)) // VARIANT_TRUE
                .map_err(|e| anyhow!("启用规则失败: {e}"))?;
            rules
                .Add(&rule)
                .map_err(|e| anyhow!("加入规则失败: {e}"))?;
        }
    }
    unsafe { CoUninitialize() };
    Ok(())
}

/// 删除 `allow_program_inbound` 建的那两条规则（卸载时用）。
pub fn remove_program_rules(name: &str) -> Result<()> {
    let rules = rules()?;
    for suffix in ["TCP", "UDP"] {
        let rule_name = format!("{name} {suffix}");
        unsafe {
            let _ = rules.Remove(&BSTR::from(rule_name.as_str()));
        }
    }
    unsafe { CoUninitialize() };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clsids_are_the_documented_ones() {
        // 抄错一个字节，CoCreateInstance 就会返回 REGDB_E_CLASSNOTREG。
        assert_eq!(CLSID_NET_FW_POLICY2.data1, 0xE2B3_C97F);
        assert_eq!(CLSID_NET_FW_RULE.data1, 0x2C5B_C43E);
    }

    #[test]
    fn protocol_numbers_match_ipproto() {
        assert_eq!(PROTO_TCP, 6);
        assert_eq!(PROTO_UDP, 17);
    }

    #[test]
    fn rule_names_get_protocol_suffix() {
        // 两条规则必须能共存：名字不同。
        let a = format!("{} TCP", "cladm-teach");
        let b = format!("{} UDP", "cladm-teach");
        assert_ne!(a, b);
        assert!(a.ends_with(" TCP") && b.ends_with(" UDP"));
    }

    #[test]
    fn call_without_admin_returns_error_not_panic() {
        // 非管理员下 COM 会失败或被拒绝，但绝不能 panic。
        // 管理员下会成功 —— 两种结果都接受。
        let r = allow_program_inbound("cladm-selftest-should-not-exist", r"C:\nonexistent\x.exe");
        if let Err(e) = r {
            // 只要求是带上下文的错误，不是 panic。
            assert!(!e.to_string().is_empty());
        }
    }
}
