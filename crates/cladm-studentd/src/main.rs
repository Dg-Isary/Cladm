//! 学生机守护服务（`cladm-studentd`）。
//!
//! 架构要点：
//! * 本程序以 LOCAL SYSTEM 运行在 session 0，负责网络监测、游戏拦截、
//!   极域守护、spool 与教师链路 —— 这些都不需要用户桌面。
//! * 键盘钩子和悬浮编号条需要学生桌面，因此由 `cladm-client.exe` 在用户会话里
//!   运行，二者通过命名管道通信。
//! * 所有事件先落本地 spool 再上报；教师端才是记录的真账本（学生机有还原）。

mod config;
mod discover;
mod dismissal;
mod eclass;
mod enforce;
mod extcfg;
mod extguard;
mod netguard;
mod scripts;
mod health;
mod hub;
mod ipc;
mod link;
mod netmon;
mod roster_gen;
mod spool;
mod supervisor;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;

use crate::config::Paths;
use crate::hub::Hub;
use crate::spool::Spool;

/// 学生机守护服务
#[derive(Parser, Debug)]
#[command(name = "cladm-studentd", version, about)]
struct Args {
    /// 安装并注册为 Windows 服务（需管理员）
    #[arg(long)]
    install: bool,
    /// 停止并卸载服务（需管理员）
    #[arg(long)]
    uninstall: bool,
    /// 只停互锁三进程（立全局停止标记 + 按名册结束），不停服务
    #[arg(long)]
    stop_all: bool,
    /// 启动已安装的服务
    #[arg(long)]
    start: bool,
    /// 停止已安装的服务
    #[arg(long)]
    stop: bool,
    /// 查询服务状态
    #[arg(long)]
    status: bool,
    /// 前台运行（调试用，不作为服务）
    #[arg(long)]
    foreground: bool,
    /// 数据目录（默认优先固定盘上的 D:\cladm-data，没有固定盘才用 %ProgramData%\cladm）
    #[arg(long)]
    data_dir: Option<String>,
    /// 覆盖教师端地址，形如 192.168.128.240:5101
    #[arg(long)]
    teacher: Option<String>,
    /// 本地跑一遍启动自检并打印结果，然后退出
    #[arg(long, value_name = "MANIFEST")]
    health_manifest: Option<String>,
    /// 输出调试级日志
    #[arg(long)]
    verbose: bool,
    /// 只打印将要使用的数据目录，然后退出（诊断用）
    #[arg(long)]
    print_data_dir: bool,
    /// 全面自检：服务/管道/三个进程/扩展 一次看清（诊断用）
    #[arg(long)]
    doctor: bool,
}

/// panic 也要留痕：把原因追加到 `<数据目录>/logs/panic.log`。
///
/// 为什么必须要有：服务是 Windows service，没有控制台/标准错误；而 release 又是
/// `panic=abort`，任何线程 panic 都会直接终止整个进程 —— 日志里只剩"到某一行
/// 就没了"，查不出崩溃原因，也不会被服务管理器自动拉起（真机 st46 就这样）。
/// panic hook 在 abort 之前仍然会被调用，所以这里能写下最后一条线索。
fn install_panic_hook(paths: &Paths) {
    let log = paths.log_dir().join("panic.log");
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write as _;
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let msg = format!("{ms} panic: {info}\n");
        if let Some(dir) = log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
        {
            let _ = f.write_all(msg.as_bytes());
        }
    }));
}

fn main() -> Result<()> {
    let args = Args::parse();

    // 数据目录：安装器传什么用什么，但**有一个例外**做自动纠正。
    //
    // 如果传进来的是 `%ProgramData%\cladm`（也就是"没找到固定盘"的兜底），
    // 而本机其实有可用的固定盘（首选 `D:\cladm-data`）—— 那说明安装器的
    // 盘符判断没生效。这时按首选位置装，否则会一路装到 C 盘，
    // 等学生机还原把数据清掉才暴露出来（表现为名册/姓名/事件全丢）。
    let paths = {
        let given = args
            .data_dir
            .as_deref()
            .map(Paths::new)
            .map(|p| p.root)
            .unwrap_or_else(Paths::default_root);
        let programdata = {
            let base = std::env::var("ProgramData")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| std::path::PathBuf::from(r"C:\ProgramData"));
            base.join("cladm")
        };
        let preferred = Paths::default_root();
        if given == programdata && preferred != programdata {
            println!("数据目录纠正：安装器给的 {} 不是首选位置，改用 {}", given.display(), preferred.display());
            println!("  （本机有可用的固定盘；C 盘上的数据会被学生机还原清掉）");
            Paths::new(preferred)
        } else {
            Paths::new(given)
        }
    };
    paths.ensure().ok();
    install_panic_hook(&paths);

    // 管理类操作不需要完整日志栈，先做掉。
    if args.doctor {
        doctor(&paths);
        return Ok(());
    }
    if args.print_data_dir {
        println!("实际使用：{}", paths.root.display());
        println!("  位置：{}", cladm_win::sys::describe_data_root(&paths.root));
        println!("  首选：{}", Paths::default_root().display());
        println!("  传入：{}", args.data_dir.as_deref().unwrap_or("（未指定）"));
        return Ok(());
    }
    if args.install {
        install(&paths)?;
        return Ok(());
    }
    if args.uninstall {
        uninstall(&paths)?;
        return Ok(());
    }
    if args.stop_all {
        stop_all(&paths);
        println!("已要求全部停止（服务仍在，可用 --stop 停服务，或 --uninstall 卸载）");
        return Ok(());
    }
    if args.start {
        cladm_win::service::start()?;
        println!("服务已启动");
        return Ok(());
    }
    if args.stop {
        cladm_win::service::stop()?;
        println!("服务已停止");
        return Ok(());
    }
    if args.status {
        print_status()?;
        return Ok(());
    }

    config::init_logging(paths.log_dir(), args.foreground, args.verbose);

    // 双击（没有任何参数）时给一句话，而不是让人对着黑框发懵。
    if std::env::args().count() == 1 {
        println!("cladm 学生端服务");
        println!("  正在以「前台模式」运行，不是 Windows 服务。");
        println!("  安装为服务（需管理员）：cladm-studentd.exe --install");
        println!("  查看状态：            cladm-studentd.exe --status");
        println!("  数据目录：            {}", paths.root.display());
        println!("  教师端：              自动发现（UDP 广播）");
        println!("  按 Ctrl+C 结束。");
        println!();
    }

    // 独立自检模式：把 Test0.bat 的清单直接喂进来。
    if let Some(manifest) = args.health_manifest {
        let text = std::fs::read_to_string(&manifest)
            .unwrap_or_else(|_| manifest.clone());
        let entries = health::parse_manifest(&text);
        if entries.is_empty() {
            eprintln!("清单为空或格式不对：{manifest}");
            return Ok(());
        }
        let results: Vec<health::CheckResult> =
            entries.iter().map(cladm_win::probe::check_one).collect();
        print!("{}", health::render_table(&results));
        return Ok(());
    }

    // 正常启动 = 管理员/SCM 有意让服务跑起来：先把两个标记清掉。
    // （stop-all 可能是上一次"教师远程重启/关机"留下的，重启后应当自动恢复。）
    if cladm_win::sys::clear_kill_switch() {
        tracing::warn!("检测到 {}（紧急停止标记），已按正常启动清除", cladm_win::sys::KILL_SWITCH_FILE);
    }
    if let Err(e) = cladm_win::sys::set_stop_all(&paths.root, false) {
        tracing::warn!("清除全局停止标记失败（可忽略）：{e}");
    }

    // 先试服务模式。
    cladm_win::service::set_body(service_body);
    if cladm_win::service::run()? {
        // 被 SCM 接管并已正常停止。
        return Ok(());
    }

    // 不是由 SCM 启动 —— 前台跑同一套逻辑。
    if !cladm_win::process::is_elevated() {
        eprintln!("警告：未以管理员身份运行，注册表拦截与会话界面拉起将不可用。");
    }
    run_foreground(&paths, args.teacher.as_deref(), args.verbose)
}

fn print_status() -> Result<()> {
    match cladm_win::service::query_state() {
        Ok(code) => {
            let label = match code {
                1 => "已停止",
                2 => "正在启动",
                3 => "正在停止",
                4 => "运行中",
                _ => "未知",
            };
            println!("cladm-studentd: {label}（code={code}）");
        }
        Err(e) => println!("无法查询服务状态：{e}"),
    }
    println!(
        "悬浮界面进程：{}",
        if cladm_win::process::is_running(supervisor::CLIENT_EXE) {
            "在运行"
        } else {
            "未运行"
        }
    );
    println!("IPC 连接数：{}", ipc::connected_clients());
    Ok(())
}

/// 全面自检：把"界面连不上服务 / 监控没生效"所需的证据一次全打出来。
///
/// 为什么需要：真机上这些问题都能表现成"机号不显示、键盘不报、浏览没数据"，
/// 而学生看不到命令行、老师也找不到日志。一条 `--doctor` 就能看清是
/// **服务没起**、**管道没建**、**互锁进程没在跑**，还是**扩展没装上**。
fn doctor(paths: &Paths) {
    println!("=== cladm 学生端自检 ===");
    let host = cladm_win::sys::computer_name();
    let derived = crate::hub::seat_id_from_hostname(&host);
    let override_id = paths
        .load_config()
        .seat_id_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    println!("主机名：{host}");
    println!(
        "座位号：{derived}（从主机名推导）{}",
        match &override_id {
            Some(v) => format!("　[注意] 配置里手填了 {v}，实际会用它"),
            None => String::new(),
        }
    );
    println!("数据目录：{}", paths.root.display());
    println!("  位置：{}", cladm_win::sys::describe_data_root(&paths.root));
    println!(
        "  目录可写：{}",
        if std::fs::create_dir_all(&paths.root).is_ok() {
            "是"
        } else {
            "否（权限问题，日志/标记都写不进去）"
        }
    );

    println!("\n--- 服务 ---");
    println!(
        "  运行中：{}",
        if cladm_win::service::is_running() {
            "是"
        } else {
            "否（服务没起，所有监控都不会工作）"
        }
    );
    match cladm_win::service::query_state() {
        Ok(s) => println!("  SCM 状态码：{s}（4=运行中）"),
        Err(e) => println!("  查询 SCM 失败：{e}"),
    }
    println!(
        "  本进程身份：{}",
        if cladm_win::service::running_as_system() {
            "SYSTEM"
        } else {
            "普通用户（前台模式）"
        }
    );

    println!("\n--- 服务↔界面 管道（机号不显示就是这里断的）---");
    match cladm_win::pipe::connect(cladm_proto::ipc::PIPE_NAME, 1, Duration::from_millis(300)) {
        Ok(_) => println!("  可连接：是 —— 管道存在，界面应该能收到配置"),
        Err(e) => {
            println!("  可连接：否 —— {e}");
            println!("  含义：服务没在跑，或服务的 IPC 线程没起来。");
            println!("  结果：悬浮条显示 \"--\"、键盘事件发不出来、同学点名/锁屏都收不到。");
        }
    }

    println!("\n--- 互锁三进程 ---");
    if let Some(r) = cladm_proto::roster::Roster::load(&paths.root) {
        println!(
            "  名册：r{}，{} 项，完整={}",
            r.rev,
            r.entries.len(),
            r.is_complete()
        );
        for e in &r.entries {
            let running = cladm_win::watchdog::peer_running(e);
            println!(
                "  {:<8} {:<24} {}",
                e.role,
                e.file_name,
                if running { "在运行" } else { "未运行" }
            );
        }
    } else {
        println!("  名册不存在 —— 服务没装好，或数据目录被还原清掉了");
    }

    println!("\n--- 极域守护 ---");
    let ecfg = paths.load_config().eclass;
    println!(
        "  启用：{}",
        if ecfg.enabled {
            "是"
        } else {
            "否（没开就完全不管极域）"
        }
    );
    let name = ecfg.process_name.trim();
    if name.is_empty() {
        println!("  进程名：（未配置）—— 不会判定，也拉不起来");
    } else {
        let alive = cladm_win::process::is_running(name);
        println!("  进程名：{name}");
        println!(
            "  当前进程：{}",
            if alive {
                "在运行"
            } else {
                "不在运行（若配置正确，下面应有自动拉起）"
            }
        );
    }
    println!(
        "  自动拉起：{}",
        if ecfg.auto_restart { "是" } else { "否" }
    );
    if ecfg.exe_paths.is_empty() {
        println!("  程序路径：（未配置）—— 只能告警，不能拉起");
    } else {
        for p in &ecfg.exe_paths {
            let exists = std::path::Path::new(p).exists();
            println!(
                "  程序路径：{} （{}）",
                p,
                if exists { "存在" } else { "不存在" }
            );
        }
    }
    println!("  轮询/迟滞：{} ms × {} 次", ecfg.poll_ms, ecfg.confirm_misses);

    println!("\n--- 待发事件（卡键/断网等是否积压）---");
    match Spool::open(&paths.root) {
        Ok(sp) => {
            let n = sp.pending_records();
            println!("  待发：{n} 条");
            if n > 0 {
                println!("  含义：事件已经产生但还没送到教师端。");
                println!("  常见原因：连不上教师端（看下面），或服务刚重启还没补传。");
            } else {
                println!("  含义：本地没有积压，事件都已经发出去了。");
            }
        }
        Err(e) => println!("  打不开 spool：{e}"),
    }

    println!("\n--- 浏览器扩展 ---");
    if let Some((id, version)) = extension_sidecar(&paths.exe_dir()) {
        println!("  安装包内：{id} v{version}");
        match cladm_win::registry::read_extension_policy(&id) {
            Some(mode) => {
                println!("  企业策略：已写入（{mode}）—— 不会被禁用");
                // 把 update_url 打出来：Chrome 拉不到它就会退回"未在商店"的禁用状态，
                // 所以这条 URL 必须能从本机访问。
                // read_extension_policy_raw 现在直接返回 update_url 字段的值（纯 URL 字符串）。
                if let Some(url) = cladm_win::registry::read_extension_policy_raw(&id) {
                    println!("  更新地址：{url}");
                    println!("    用浏览器打开它应能下载到 XML；打不开就说明服务没在跑或端口变了。");
                } else {
                    println!("  更新地址：（策略里没有 update_url —— 旧版 JSON 写法浏览器不认，装新版后会自动改写）");
                }
            }
            None => println!("  企业策略：未写入 —— Chrome/Edge 会把它当非商店扩展禁用"),
        }
        // 逐浏览器核对「强制安装」策略是否齐全：Chrome / Edge 各自 2 个根
        // （ExtensionSettings + ExtensionInstallForcelist；64 位 + WOW6432Node）。
        let gaps = cladm_win::registry::extension_policy_gaps(&id);
        let chrome_gaps = gaps.iter().filter(|p| p.contains("Google\\Chrome")).count();
        let edge_gaps = gaps.iter().filter(|p| p.contains("Microsoft\\Edge")).count();
        println!(
            "  企业策略 Chrome：{}",
            if chrome_gaps == 0 {
                "齐全（ExtensionSettings + Forcelist，64/32 位都在）".to_string()
            } else {
                format!("缺 {chrome_gaps} 个键 —— 多半是没装新版学生包，或服务未以 SYSTEM 写策略")
            }
        );
        println!(
            "  企业策略 Edge  ：{}",
            if edge_gaps == 0 {
                "齐全（ExtensionSettings + Forcelist，64/32 位都在）".to_string()
            } else {
                format!("缺 {edge_gaps} 个键 —— 多半是没装新版学生包，或服务未以 SYSTEM 写策略")
            }
        );
        if gaps.is_empty() {
            if cladm_win::extrearm::device_is_managed() {
                println!("  受管状态：是（已入 AD 域 / 有云管理注册令牌）—— 自托管 force_installed 会生效");
            } else {
                println!("  受管状态：否（未入 AD 域、也没有 Chrome/Edge 云管理注册令牌）");
                println!("    Chrome 137+ / Edge 新版会禁用非商店扩展：策略键虽齐全，浏览器仍提示");
                println!("    「该扩展程序未列在 Chrome 应用商店中」并保持禁用。这是浏览器对未受管设备的限制。");
                println!("    办法①受管：AD 入域 / Chrome Enterprise Core 令牌（docs/enterprise-management.md）；");
                println!(
                    "    办法②手动：chrome://extensions 开开发者模式 →「加载已解压的扩展程序」→ 选 {}（同目录 加载说明.txt）",
                    paths.exe_dir().join("ext-unpacked").display()
                );
                println!("    未受管时不再清「曾卸载」标记：免得 Chrome 又把被禁用的外部版装回来，与手动加载的同 ID 扩展冲突。");
            }
        } else {
            println!("  提示：策略键不全 → 先装新版学生包并重启服务（或重跑 cladm-studentd.exe --install）；再重启浏览器看 chrome://policy。");
        }
        // 浏览器「用户曾卸载过外部扩展」的记忆：存在的话，重装包/重写注册表都不会自动补装，
        // 要等 extguard 清掉它（浏览器没在运行时）。
        let marks = cladm_win::extrearm::pending_uninstall_marks(&id);
        if marks.is_empty() {
            println!("  曾卸载标记：无（重装新版时会按注册表正常补装）");
        } else {
            println!("  曾卸载标记：{} 个配置里仍有（浏览器记着“用户移除过”→ 不会补装）", marks.len());
            for m in &marks {
                println!("    {m}");
            }
            println!("    extguard 会在浏览器关闭后清除标记（约 30 秒内），下次开浏览器自动重装；也可手动重跑 --install。");
        }
        println!(
            "  外部安装键：{}",
            cladm_win::registry::read_external_extension_path(&id).unwrap_or_else(|| "未登记".into())
        );
    } else {
        println!("  安装目录里没有 cladm-ext.id / cladm-ext.crx");
    }

    println!("\n--- 近 10 条界面诊断（client-diag.log）---");
    let diag = paths.log_dir().join("client-diag.log");
    match std::fs::read_to_string(&diag) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
            if lines.is_empty() {
                println!("  （空）");
            } else {
                for l in lines.iter().rev().take(10).rev() {
                    println!("  {l}");
                }
            }
        }
        Err(_) => println!("  没有 {}（界面可能从未启动过）", diag.display()),
    }

    println!("\n--- 日志文件 ---");
    match std::fs::read_dir(paths.log_dir()) {
        Ok(rd) => {
            let mut names: Vec<String> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            if names.is_empty() {
                println!("  （logs 目录为空）");
            } else {
                for n in names.iter().rev().take(8) {
                    println!("  {n}");
                }
            }
        }
        Err(e) => println!("  读不到 logs 目录：{e}"),
    }
}

fn install(paths: &Paths) -> Result<()> {
    paths.ensure().ok();
    // 清掉上次卸载/异常留下的「整机重启警告」通知，免得界面一启动就弹过期警告。
    cladm_win::sys::clear_reboot_notice(&paths.root);
    // 确认数据目录**真的**可写。
    //
    // 服务启动时第一件事就是在这里开 spool；开不了就停在初始化阶段。
    // 现在服务侧会重试，但装的时候就发现更好 —— 一条明确的警告
    // 比"装完什么都没反应"好排查得多。
    let probe = paths.root.join(".write-test");
    if let Err(e) = std::fs::create_dir_all(paths.log_dir())
        .and_then(|()| std::fs::write(&probe, b"ok"))
    {
        println!("警告：数据目录不可写（{e}）：{}", paths.root.display());
        println!("  服务可能无法启动，请检查磁盘权限，或换一个数据目录。");
    }
    let _ = std::fs::remove_file(&probe);
    // 首次安装不写任何业务规则：学生端出厂必须是惰性的，规则由教师端下发。
    if !paths.config_file().exists() {
        paths.save_config(&config::default_config()).ok();
    }

    // 生成互锁名册：把界面与守护复制成随机名，并留下指纹与备份。
    match roster_gen::ensure_roster(paths) {
        Ok((roster, _)) => {
            println!("互锁名册 r{}：", roster.rev);
            for e in &roster.entries {
                println!("  {:<8} {}", e.role, e.file_name);
            }
        }
        Err(e) => {
            println!("警告：互锁名册生成失败，将以单进程模式运行（{e}）");
            println!("请确认 cladm-client.exe 与 cladm-guard.exe 与本程序在同一目录。");
        }
    }

    let exe = std::env::current_exe()?;
    let program_dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    // 权限加固：程序目录只读可执行、数据目录只读、仅 logs 可写。
    // 用 Win32 原生 ACL（切断继承），不依赖 icacls 脚本。
    match cladm_win::acl::harden_install_layout(&program_dir, &paths.root) {
        Ok(()) => println!("ACL 加固完成：{} / {}", program_dir.display(), paths.root.display()),
        Err(e) => println!("警告：ACL 加固失败（{e}）。学生可能可以删除策略与日志文件。"),
    }

    // 浏览器扩展：用注册表"外部安装"登记本地 .crx，学生无需任何操作。
    install_extension(&program_dir);

    cladm_win::service::install(
        &exe.to_string_lossy(),
        "cladm 学生机守护：断网监测、极域守护、游戏拦截、卡键监测与日志上报",
    )?;
    cladm_win::service::start()?;
    println!("服务已安装并启动：{}", exe.display());

    // 等服务真的把 IPC 管道建起来再返回。
    //
    // 否则安装程序立刻退出、用户马上看效果，而服务还在初始化：
    // 界面连不上、机号显示 "--"、卡键发不出去，看起来就是"第一次装没反应，
    // 重启一次才好"。这里最多等 15 秒，能连上就立刻走。
    let mut ready = false;
    for _ in 0..30 {
        if cladm_win::pipe::connect(
            cladm_proto::ipc::PIPE_NAME,
            1,
            std::time::Duration::from_millis(200),
        )
        .is_ok()
        {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if ready {
        println!("服务已就绪（IPC 可连接）");
    } else {
        println!("⚠ 服务已启动但 IPC 还没就绪；若界面拿不到信息，请重启一次电脑");
    }
    println!("数据目录：{}", paths.root.display());
    println!(
        "  位置：{}",
        cladm_win::sys::describe_data_root(&paths.root)
    );

    // 校验：安装器传进来的目录是不是"首选"的那个。
    //
    // 以前这里完全不看，于是"明明有 D 盘却装到 C 盘"能一路装到底，
    // 直到学生机还原把数据清掉才被发现。现在直接把差异打印出来。
    let preferred = cladm_win::sys::preferred_data_root();
    if preferred != paths.root {
        println!();
        println!("⚠ 注意：数据目录与首选位置不一致");
        println!("  当前：{}", paths.root.display());
        println!("  首选：{}（固定盘优先）", preferred.display());
        println!("  C 盘上的数据目录会在学生机还原时被清掉（事件、姓名、名册）。");
        println!("  要改到首选位置：卸载后重装，或用 -exit 停掉界面后手动迁移。");
    }
    Ok(())
}

/// 扩展 ID 与版本从安装包里的 sidecar 读，避免和打包时的值各写一份。
fn extension_sidecar(program_dir: &std::path::Path) -> Option<(String, String)> {
    let id_file = program_dir.join("cladm-ext.id");
    let crx = program_dir.join("cladm-ext.crx");
    if !id_file.exists() || !crx.exists() {
        return None;
    }
    let text = std::fs::read_to_string(&id_file).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let id = lines.next()?.to_string();
    let version = lines.next().unwrap_or("1.0").to_string();
    if id.len() != 32 || !id.chars().all(|c| c.is_ascii_lowercase()) {
        return None;
    }
    Some((id, version))
}

fn install_extension(program_dir: &std::path::Path) {
    let Some((id, version)) = extension_sidecar(program_dir) else {
        println!("未找到 cladm-ext.crx / cladm-ext.id，跳过浏览器扩展自动安装。");
        return;
    };
    let crx = program_dir.join("cladm-ext.crx");
    match cladm_win::registry::install_external_extension(
        &id,
        &crx.to_string_lossy(),
        &version,
    ) {
        Ok(keys) => {
            println!("浏览器扩展已登记（{id} v{version}），Chrome/Edge 下次启动自动安装：");
            for k in &keys {
                println!("  {k}");
            }
        }
        Err(e) => println!("警告：浏览器扩展登记失败（{e}）。可稍后手动导入扩展。"),
    }

    // 光有"外部安装"不够：Chrome 137+ 会禁掉非商店来源的外部安装扩展，
    // 学生看到"已停用"且点启用无效。必须再写企业策略，把它指到本机的
    // update manifest —— 服务启动时会用实际端口再写一次。
    let port = cladm_proto::EXT_CONFIG_PORT_RANGE.0;
    let url = format!("http://localhost:{port}{}", extcfg::EXT_UPDATE_PATH);
    match cladm_win::registry::install_extension_policy(&id, &url) {
        Ok(keys) => {
            println!("浏览器扩展已设为强制安装（企业策略），不再被禁用：");
            for k in &keys {
                println!("  {k}");
            }
            println!("  更新地址：{url}");
            println!("  注意：服务启动时会用实际端口再写一次（端口可能顺延）。");
        }
        Err(e) => println!("警告：写企业策略失败（{e}）。扩展可能仍显示为已停用。"),
    }

    // 补装：只在「受管设备」上清浏览器记着的「用户移除过这个外部扩展」(extensions.external_uninstalls)。
    // 受管设备（AD 域 / Chrome Enterprise Core）才会接受自托管的 force_installed，清掉标记后能自动装回。
    // 未受管设备上 Chrome 137+ / Edge 新版会禁用非商店的外部安装扩展：此时要保留标记（不再自动装回
    // 那个被禁用的外部版），改走开发者模式手动加载 ext-unpacked（同 ID，带 key）。
    if cladm_win::extrearm::device_is_managed() {
        let rep = cladm_win::extrearm::clear_external_uninstall_marks(&id);
        if !rep.cleared.is_empty() {
            println!("扩展补装：已清除 {} 个浏览器配置的「曾卸载」标记，下次启动浏览器自动重装：", rep.cleared.len());
            for p in &rep.cleared {
                println!("  {p}");
            }
        }
        if !rep.skipped_running.is_empty() {
            println!(
                "扩展补装：{} 正在运行，暂不改其配置；服务会在浏览器关闭后自动清除标记并补装。",
                rep.skipped_running.join(" / ")
            );
        }
        for e in &rep.errors {
            println!("  补装跳过（读取失败）：{e}");
        }
    } else {
        println!("未受管设备：不清「曾卸载」标记（新版浏览器本来就会禁用非商店外部扩展）。");
        println!(
            "  请用开发者模式手动加载解包版：{}（Chrome: chrome://extensions；Edge: edge://extensions；步骤见 加载说明.txt）",
            program_dir.join("ext-unpacked").display()
        );
        println!("  或按安装目录 enterprise\\check-browser-management.ps1 体检后让设备受管（docs/enterprise-management.md）。");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> std::path::PathBuf {
        // 优先放工作区：受限环境下系统临时目录可能不可写。
        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        let p = base.join(name);
        if std::fs::create_dir_all(&p).is_ok() {
            return p;
        }
        let p = std::env::temp_dir().join(name);
        let _ = std::fs::create_dir_all(&p);
        p
    }

    fn write_sidecar(dir: &std::path::Path, body: &str, with_crx: bool) {
        let _ = std::fs::create_dir_all(dir);
        std::fs::write(dir.join("cladm-ext.id"), body).unwrap();
        if with_crx {
            std::fs::write(dir.join("cladm-ext.crx"), b"Cr24").unwrap();
        } else {
            let _ = std::fs::remove_file(dir.join("cladm-ext.crx"));
        }
    }

    #[test]
    fn sidecar_parses_id_and_version() {
        let d = test_dir("cladm-sidecar-ok");
        write_sidecar(&d, "dndlidhnhbjljgchkomhhojpfpgncgii\n3.0\n", true);
        let got = extension_sidecar(&d).expect("应解析成功");
        assert_eq!(got.0, "dndlidhnhbjljgchkomhhojpfpgncgii");
        assert_eq!(got.1, "3.0");
    }

    #[test]
    fn sidecar_defaults_version_when_missing() {
        let d = test_dir("cladm-sidecar-nov");
        write_sidecar(&d, "dndlidhnhbjljgchkomhhojpfpgncgii\n", true);
        let got = extension_sidecar(&d).expect("应解析成功");
        assert_eq!(got.1, "1.0", "缺版本行时用默认值");
    }

    #[test]
    fn sidecar_needs_crx_present() {
        // 只有 ID 没有 crx：登记了也没用，必须当成"没装扩展"。
        let d = test_dir("cladm-sidecar-nocrx");
        write_sidecar(&d, "dndlidhnhbjljgchkomhhojpfpgncgii\n3.0\n", false);
        assert!(extension_sidecar(&d).is_none());
    }

    #[test]
    fn sidecar_rejects_malformed_id() {
        // 扩展 ID 必须是 32 位 a-p；写错就宁可跳过，也不要往注册表里塞垃圾键。
        for (name, body) in [
            ("short", "abc\n3.0\n"),
            ("upper", "DNDLIDHNHBJLJGCHKOMHHOJPFPGNCGII\n3.0\n"),
            ("digits", "dndlidhnhbjljgchkomhhojpfpgncg01\n3.0\n"),
            ("empty", "\n"),
        ] {
            let d = test_dir(&format!("cladm-sidecar-bad-{name}"));
            write_sidecar(&d, body, true);
            assert!(
                extension_sidecar(&d).is_none(),
                "{name} 形态的 ID 应被拒绝"
            );
        }
    }
}

/// 按名册把互锁的随机名副本全部结束掉。
///
/// 为什么必须按名册：互锁三进程在安装时被改成随机文件名，
/// `taskkill /IM cladm-client.exe` 这类按固定名的杀法打不到它们。
fn kill_roster_processes(paths: &Paths) {
    if let Some(r) = cladm_proto::roster::Roster::load(&paths.root) {
        for e in &r.entries {
            let killed = cladm_win::process::kill_by_exe(&e.file_name);
            if !killed.is_empty() {
                println!("已结束 {}（{}）：{:?}", e.role, e.file_name, killed);
            }
        }
    }
}

/// 全局停止：立标记（互锁三进程看到就自行退出）+ 按名册杀残留。
fn stop_all(paths: &Paths) {
    if let Err(e) = cladm_win::sys::set_stop_all(&paths.root, true) {
        println!("写全局停止标记失败（可忽略）：{e}");
    } else {
        println!("已立全局停止标记：{}", cladm_win::sys::stop_all_flag(&paths.root).display());
    }
    // 给它们一点时间自行退出，再兜底杀。
    std::thread::sleep(Duration::from_millis(1500));
    kill_roster_processes(paths);
}

/// 卸载：先全局停止，再删服务 + 清扩展注册表键 + 清拦截策略键。
fn uninstall(paths: &Paths) -> Result<()> {
    // 学生端卸载 = 强制整机重启（防止学生通过卸载脱离课堂管理；教师端卸载不动）。
    // 先在屏幕上显示与「下课关机」同款的全屏倒计时警告（客户端轮询 control/reboot-notice，
    // 不依赖服务/链路是否还在），倒计时结束再清理并强制重启。
    const WARN_SECS: u32 = 20;
    const REBOOT_GRACE_SECS: u32 = 6;
    let warn_reason = format!(
        "检测到卸载 cladm 学生端；为防止脱离课堂管理，本机将在 {WARN_SECS} 秒后自动重启"
    );
    match cladm_win::sys::set_reboot_notice(&paths.root, "uninstall", WARN_SECS, &warn_reason) {
        Ok(()) => println!("卸载警告：已在屏幕显示，{WARN_SECS} 秒后整机重启"),
        Err(e) => println!("写卸载重启警告失败（仍会重启）：{e}"),
    }
    std::thread::sleep(std::time::Duration::from_secs(WARN_SECS as u64));

    stop_all(paths);
    cladm_win::service::uninstall()?;
    println!("服务已卸载");

    let exe = std::env::current_exe()?;
    let program_dir = exe.parent().map(|p| p.to_path_buf());
    if let Some(dir) = program_dir {
        if let Some((id, _)) = extension_sidecar(&dir) {
            let _ = cladm_win::registry::remove_external_extension(&id);
            // 企业策略也要删：否则浏览器还会一直显示"由贵单位管理"并尝试装扩展。
            let _ = cladm_win::registry::remove_extension_policy(&id);
            println!("已清除浏览器扩展登记与企业策略（{id}）");
        }
    }
    if let Err(e) = cladm_win::registry::delete_policy_key() {
        println!("清除游戏拦截策略键失败（可忽略）：{e}");
    } else {
        println!("已清除游戏拦截策略键");
    }
    cladm_win::sys::clear_reboot_notice(&paths.root);

    // 强制整机重启：ExitWindowsEx API 不支持延迟，先用 shutdown.exe 自带 /t（给 Inno 卸载器
    // 收尾留几秒），失败再退回 API 立即重启。
    let args = format!("/r /t {REBOOT_GRACE_SECS} /f");
    match cladm_win::process::spawn_detached("shutdown.exe", &args) {
        Ok(pid) => println!(
            "已安排整机重启：{REBOOT_GRACE_SECS} 秒后（shutdown.exe pid {pid}）"
        ),
        Err(e) => {
            tracing::warn!("shutdown.exe 安排重启失败：{e}；改用 ExitWindowsEx 立即重启");
            if let Err(e2) = cladm_win::sys::power_action(true, 0) {
                println!("警告：整机重启安排失败：{e2}（请手动重启）");
            }
        }
    }
    Ok(())
}

/// 构造共享状态。
fn build_hub(paths: &Paths, teacher_override: Option<&str>, stop: Arc<AtomicBool>) -> Result<Hub> {
    paths.ensure().ok();
    let mut cfg = paths.load_config();
    if let Some(t) = teacher_override {
        cfg.teacher_addr = Some(t.to_string());
    }
    let cfg = cfg.normalized();
    let spool = Spool::open(&paths.root)?;
    Ok(Hub::new(paths.clone(), cfg, spool, stop))
}

/// 起所有子系统线程。
fn spawn_subsystems(hub: &Arc<Hub>) -> Vec<std::thread::JoinHandle<()>> {
    let mut handles = Vec::new();
    let mut spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
        let label = name.to_string();
        let wrapped = move || {
            // 子系统 panic 以前是静默的：线程没了、服务还活着，
            // 表现为"某一项功能突然不工作"（卡键不报、连不上教师端…），
            // 而日志里一条都没有。至少留下一条 ERROR。
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
                tracing::error!("子系统 {label} 因 panic 退出，相关功能将失效");
            }
        };
        match std::thread::Builder::new()
            .name(name.into())
            .spawn(wrapped)
        {
            Ok(h) => handles.push(h),
            Err(e) => tracing::error!("启动线程 {name} 失败: {e}"),
        }
    };

    let h = hub.clone();
    spawn("cladm-link", Box::new(move || link::run(h)));

    let h = hub.clone();
    spawn("cladm-netmon", Box::new(move || netmon::run(h)));

    let h = hub.clone();
    spawn("cladm-enforce", Box::new(move || enforce::run(h)));

    let h = hub.clone();
    spawn("cladm-eclass", Box::new(move || eclass::run(h)));

    let h = hub.clone();
    spawn("cladm-ipc", Box::new(move || ipc::run(h)));

    // 浏览器扩展靠它自动拿到教师端上报地址与机号（免手填）。
    let h = hub.clone();
    spawn("cladm-extcfg", Box::new(move || extcfg::run(h)));

    // 扩展防卸载：企业策略（force_installed）被删/被改 → 自动写回 + 记 Tamper。
    let h = hub.clone();
    spawn("cladm-extguard", Box::new(move || extguard::run(h)));

    // 网络配置更改校验（CIDR 由教师端策略下发；默认不启用）。
    let h = hub.clone();
    spawn("cladm-netguard", Box::new(move || netguard::run(h)));

    // 每次开机（服务启动）触发一轮 run_on_boot 脚本；结果走事件 spool 上报。
    let h = hub.clone();
    spawn("cladm-scripts-boot", Box::new(move || scripts::boot_run(&h)));

    let h = hub.clone();
    spawn("cladm-supervisor", Box::new(move || supervisor::run(h)));

    handles
}

/// 服务的业务体：由 SCM 的服务主函数调用。
/// 停止/关机前尽力把 spool 里积压的消息送出去。
///
/// 只在链路已连上时做；最多等 4 秒，超时就放弃（事件仍留在 spool，
/// 下次开机连上教师端后照常补发）。
fn flush_before_exit(hub: &Arc<Hub>) {
    let pending = hub.spool.pending_bytes();
    if pending == 0 {
        return;
    }
    if !hub.teacher_connected.load(Ordering::Relaxed) {
        tracing::info!("停止前有 {pending} 字节待发，但教师端未连接，留待下次补发");
        return;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline && hub.spool.pending_bytes() > 0 {
        hub.wake_link();
        std::thread::sleep(Duration::from_millis(120));
    }
    tracing::info!(
        "停止前回传完成，剩余待发 {} 字节",
        hub.spool.pending_bytes()
    );
}

fn service_body(rx: Receiver<cladm_win::service::ServiceEvent>) {
    use cladm_win::service::ServiceEvent;

    let paths = Paths::new(Paths::default_root());
    let stop = Arc::new(AtomicBool::new(false));
    // 初始化失败要重试，不能直接 return。
    //
    // 首次安装或还原之后，数据目录与它的 ACL 可能还没就绪（`Spool::open` 写不进去），
    // 以前这里直接返回 —— 服务进程活着、SCM 也认为它在跑，但**什么都不做**：
    //   * IPC 没起 → 界面拿不到配置（机号显示 "--"）、点名/锁屏收不到
    //   * 链路没起 → 连不上教师端
    //   * keymon 拉起来了也没人听 → 卡键判定发不出去
    // 表现就是"第一次启动什么都收不到，重启一次才好"。
    let hub = loop {
        match build_hub(&paths, None, stop.clone()) {
            Ok(h) => break Arc::new(h),
            Err(e) => {
                if cladm_win::service::stop_requested() {
                    tracing::warn!("初始化失败，且服务已被要求停止，放弃: {e}");
                    return;
                }
                tracing::warn!("初始化失败，2 秒后重试: {e}");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };

    tracing::info!("cladm 学生机守护启动，数据目录 {}", paths.root.display());
    hub.record(cladm_proto::Event::AgentStarted {
        version: env!("CARGO_PKG_VERSION").to_string(),
        seat_id: hub.seat_info().seat_id,
    });

    // 启动时先按落盘策略应用一次拦截，避免还原后策略缺失的空窗。
    if let Err(e) = enforce::apply(&hub.config()) {
        tracing::warn!("启动时应用游戏拦截失败: {e}");
    }

    let _threads = spawn_subsystems(&hub);

    // 键鼠插入/拔出：服务级设备通知（不需要窗口，界面被关掉也照报）。
    match cladm_win::service::register_device_notifications() {
        Ok(()) => {}
        Err(e) => tracing::warn!("键鼠设备通知注册失败，拔键鼠不会上报: {e}"),
    }

    loop {
        match rx.recv_timeout(Duration::from_millis(1000)) {
            Ok(ServiceEvent::Stop)
            | Ok(ServiceEvent::Shutdown)
            | Ok(ServiceEvent::Preshutdown) => {
                tracing::info!("收到停止指令");
                // 关机/停止前尽力把积压的事件送出去（最多等 4 秒）。
                //
                // 否则这些事件只能留在本机 spool 里，学生机关着的时候
                // 教师端一条也看不到 —— 表现为"关机了就查不到事件"。
                flush_before_exit(&hub);
                // 服务停了，互锁三进程也要停 —— 否则它们会互相拉起，
                // 表现为"服务停了但界面还在、还卸不干净"。
                let _ = cladm_win::sys::set_stop_all(&paths.root, true);
                break;
            }
            Ok(ServiceEvent::DeviceEvent {
                event_type,
                keyboard,
                name,
            }) => {
                let arrived = event_type == cladm_win::service::DBT_DEVICEARRIVAL;
                let what = if keyboard { "键盘" } else { "鼠标" };
                if arrived {
                    tracing::info!("{what}已插入: {name}");
                } else {
                    // 拔出是学生逃避监测的典型动作，记 WARN 便于事后核对。
                    tracing::warn!("{what}已拔出: {name}");
                }
                hub.record(cladm_proto::Event::InputDeviceChanged {
                    arrived,
                    keyboard,
                    name,
                });
            }
            Ok(ServiceEvent::SessionChange { reason, session_id }) => {
                tracing::info!("会话变化 reason={reason} session={session_id}");
                supervisor::on_session_change(reason);
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if cladm_win::service::stop_requested() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    hub.stop.store(true, Ordering::SeqCst);
    hub.wake_link();
    // 给各线程一点收尾时间；服务本就该快速退出。
    std::thread::sleep(Duration::from_millis(400));
    tracing::info!("cladm 学生机守护已停止");
}

fn run_foreground(paths: &Paths, teacher: Option<&str>, _verbose: bool) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(build_hub(paths, teacher, stop.clone())?);

    tracing::info!("前台模式启动，数据目录 {}", paths.root.display());
    hub.record(cladm_proto::Event::AgentStarted {
        version: env!("CARGO_PKG_VERSION").to_string(),
        seat_id: hub.seat_info().seat_id,
    });
    if let Err(e) = enforce::apply(&hub.config()) {
        tracing::warn!("应用游戏拦截失败: {e}");
    }

    let threads = spawn_subsystems(&hub);
    println!("cladm-studentd 前台运行中，按 Ctrl+C 结束。");
    println!("  IPC 管道: \\\\.\\pipe\\{}", ipc::PIPE_NAME);
    println!("  教师端  : {:?}", hub.config().teacher_addr);

    // 前台模式下没有 SCM 事件，只能轮询一个永不置位的标志；
    // 进程由 Ctrl+C / 关闭窗口结束。
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(500));
    }
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}
