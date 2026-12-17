use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    // 构建时间戳（秒）：启动日志里打出来，排障时一眼确认老师装的是哪一版。
    // 不写 rerun-if-changed，随包内文件变化重跑。
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=CLADM_TEACH_BUILD_TS={ts}");
    tauri_build::build()
}
