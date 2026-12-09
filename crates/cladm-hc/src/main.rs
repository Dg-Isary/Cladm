//! `cladm-hc` —— 程序启动自检工具（`Test0.bat` 的 Rust 化）。
//!
//! 用法：
//!   cladm-hc Test0.txt                 # 逐行路径清单，原 .bat 直接可用
//!   cladm-hc manifest.json --json      # JSON 清单，结果输出 JSON
//!   cladm-hc Test0.txt --dry-run       # 只检查文件是否存在，不启动
//!   cladm-hc Test0.txt --wait 4000     # 统一改等待时间
//!   cladm-hc Test0.txt --out report.txt
//!
//! 退出码：0 全部通过；2 有失败；1 参数/读取错误。
//! 这样它既能给老师双击看结果，也能被教师端或批处理脚本消费。

use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::Parser;
use cladm_win::probe::{self, CheckResult, ProbeEntry};

/// 程序启动自检
#[derive(Parser, Debug)]
#[command(name = "cladm-hc", version, about)]
struct Args {
    /// 清单文件：逐行路径（原 Test0.bat 格式）或 JSON
    manifest: String,

    /// 每条程序启动后等待多久再判定（毫秒）；不给则用清单里的值或默认 6000
    #[arg(long)]
    wait: Option<u64>,

    /// 以 JSON 输出结果
    #[arg(long)]
    json: bool,

    /// 只检查文件是否存在，不实际启动
    #[arg(long)]
    dry_run: bool,

    /// 把结果另存到文件
    #[arg(long)]
    out: Option<String>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误：{e}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &Args) -> Result<ExitCode> {
    let text = cladm_win::fs::read_text_lossy(std::path::Path::new(&args.manifest))
        .with_context(|| format!("读取清单失败: {}", args.manifest))?;

    // 先按 JSON 试，不行再按"一行一个路径"（兼容原 Test0.bat）。
    let mut entries: Vec<ProbeEntry> = match probe::parse_json_manifest(&text) {
        Some(v) => {
            if v.is_empty() {
                anyhow::bail!("JSON 清单里没有任何条目");
            }
            v
        }
        None => probe::parse_manifest(&text),
    };

    if entries.is_empty() {
        anyhow::bail!("清单为空：{}", args.manifest);
    }

    // 显式给了 --wait 就统一覆盖；否则用条目自带的值（文本清单默认 6000）。
    if let Some(w) = args.wait {
        for e in &mut entries {
            e.wait_ms = w;
        }
    }

    if args.dry_run {
        for e in &mut entries {
            e.wait_ms = 0;
        }
    }

    println!(
        "cladm-hc：{} 项，{}，等待 {} ms",
        entries.len(),
        if args.dry_run { "仅检查存在性" } else { "逐个启动探测" },
        entries.iter().map(|e| e.wait_ms).max().unwrap_or(0)
    );

    let mut results: Vec<CheckResult> = Vec::with_capacity(entries.len());
    for e in &entries {
        let r = if args.dry_run {
            dry_check(e)
        } else {
            probe::check_one(e)
        };
        // 边跑边打，长清单时不必等到最后才看到进展。
        if !args.json {
            println!(
                "  {:<34} {}",
                truncate(r.name.chars().collect(), 34),
                if r.ok {
                    "通过".to_string()
                } else {
                    format!("失败 — {}", r.detail)
                }
            );
        }
        results.push(r);
    }

    let body = if args.json {
        probe::render_json(&results)
    } else {
        format!("\n{}", probe::render_table(&results))
    };
    println!("{body}");

    if let Some(path) = &args.out {
        // 带 BOM：Windows 记事本默认按 ANSI 打开，没有 BOM 中文会乱码。
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(body.as_bytes());
        std::fs::write(path, bytes)
            .with_context(|| format!("写入结果文件失败: {path}"))?;
        println!("结果已写入 {path}");
    }

    let failed = results.iter().filter(|r| !r.ok).count();
    Ok(if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

/// 只检查文件存在性。
fn dry_check(e: &ProbeEntry) -> CheckResult {
    let path = e.exe.trim();
    let name = if e.name.trim().is_empty() {
        std::path::Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(path)
            .to_string()
    } else {
        e.name.clone()
    };
    let ok = !path.is_empty() && std::path::Path::new(path).exists();
    CheckResult {
        name,
        path: path.to_string(),
        ok,
        detail: if ok {
            "存在".into()
        } else if path.is_empty() {
            "路径为空".into()
        } else {
            "文件不存在".into()
        },
        elapsed_ms: 0,
    }
}

fn truncate(chars: Vec<char>, n: usize) -> String {
    if chars.len() <= n {
        chars.into_iter().collect()
    } else {
        chars[..n.saturating_sub(1)].iter().collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_check_flags_missing_and_present() {
        let present = dry_check(&ProbeEntry {
            name: "".into(),
            exe: r"C:\Windows\System32\cmd.exe".into(),
            wait_ms: 0,
        });
        assert!(present.ok);
        assert_eq!(present.name, "cmd");
        assert_eq!(present.detail, "存在");

        let missing = dry_check(&ProbeEntry {
            name: "x".into(),
            exe: r"C:\nope\nope.exe".into(),
            wait_ms: 0,
        });
        assert!(!missing.ok);
        assert_eq!(missing.detail, "文件不存在");
    }

    #[test]
    fn dry_check_rejects_empty_path() {
        let r = dry_check(&ProbeEntry {
            name: "e".into(),
            exe: "  ".into(),
            wait_ms: 0,
        });
        assert!(!r.ok);
        assert_eq!(r.detail, "路径为空");
    }

    #[test]
    fn truncate_is_char_safe() {
        let t: Vec<char> = "中文测试内容".chars().collect();
        assert_eq!(truncate(t, 3), "中文…");
    }
}
