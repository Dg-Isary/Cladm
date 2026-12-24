# cladm — 课堂终端管理系统

cladm 是一套面向 Windows 机房 / 课堂的终端管理工具：教师端集中查看学生机状态、
下发策略，完成点名、上机记录与事件审计、浏览记录与 AdGuard Home DNS 查询审计；
学生端服务 + 桌面客户端负责采集与守护，浏览器扩展负责上报浏览记录。

> 平台：Windows 10/11 x64 · Rust 2021 · Tauri v2 · SQLite · Chrome/Edge MV3

## 目录

- [功能概览](#功能概览)
- [系统架构](#系统架构)
- [仓库结构](#仓库结构)
- [环境要求](#环境要求)
- [构建与打包](#构建与打包)
- [安装与首次使用](#安装与首次使用)
- [配置与数据](#配置与数据)
- [安全说明](#安全说明)
- [测试](#测试)
- [已知限制](#已知限制)
- [许可](#许可)

## 功能概览

### 教师端 · `cladm-teach`

- **座位总览**：在线/离线、座位、姓名、状态；可按座位 / 班级勾选。
- **点名**：发起点名（全部在线或选中座位）、等待签到窗口（逐个确认、一键确认全部、
  一键确认并结束、结束点名、重新点名未点名机器）、自动确认、点名结果 / 未签到名单、导出。
- **事件**：时间、座位、类别、等级、摘要；可按类别、等级（告警 / 异常 / 常规）、
  座位、时间筛选并导出 CSV（带等级列）。
- **浏览记录审计**：浏览明细、IDF 排行（域名 / URL 形态、全量历史算分、时间只筛显示行、
  勾选域名置顶、降权 ×0.8（每点一次在原始分上乘一次 0.8）与撤销权重修改；破坏性的「重置权重」放在「策略 → 浏览 IDF 权重」），明细与 CSV 导出跟随当前筛选。
- **AdGuard Home DNS 审计**：独立页面；从 AdGuard 拉取查询日志入本地库，
  展示 DNS 明细与域名 IDF 排行（复用浏览排行的 IDF 公式与排序交互），可导出 CSV；
  设置页可配置地址 / 账号 / 拉取条数 / 自动同步。
- **上机记录**：按 30 分钟分桶，可按机器、班级筛选，导出跟随筛选。
- **班级名册**：新建 / 保存 / 删除班级，名单导入。
- **定时任务**：定时关机 / 重启 / 点名 / **运行脚本**，支持星期、白名单座位、班级、点名形态与脚本选择。
- **脚本**：独立「脚本」页保存批处理脚本（最多 50 个、每个 ≤ 20000 字符）随策略下发；
  可在本页「在全部在线座位运行」手动触发，可在「定时」页设到点触发，也可勾选「每次开机触发」
  （学生端服务每次启动后自动跑一次）。脚本 ID 自动生成，执行结果以 `ScriptRan` 事件上报（离线 spool 补传）。
- **策略**：游戏拦截、极域守护、断网与键盘、扩展守护、网络配置校验、悬浮条、信息条外观、点名、本机网络、
  AdGuard DNS、学生端连接等，应用并下发到学生端。
- **数据**：本地 SQLite，可导出 CSV（UTF-8 BOM，Excel 不乱码）。

### 学生端 · `cladm-studentd` / `cladm-client` / `cladm-guard` / `cladm-hc`

- **服务 `cladm-studentd`**：作为 Windows 服务运行，接入教师端 TCP；执行策略与指令，
  采集事件 / 浏览记录并 spool 重传。
- **桌面客户端 `cladm-client`**：悬浮条 / 任务栏信息条、桌面信息板、配置、点名弹窗、
  下课全屏倒计时、断网/卸载/扩展警告窗。**任务栏信息条与桌面信息条有教师端「悬浮条 → 信息条总开关」**
  （`OverlayPolicy.hint_enabled`，默认开；关闭后两条常驻提示都不显示，机号/姓名/IP/状态/临时消息不受影响）。
- **守护 `cladm-guard` / 自检 `cladm-hc`**：互锁保护进程与健康检查。
- **下课 / 断网**：下课关机/重启按倒计时执行；断网超时在屏幕警告后重启本机，
  网络恢复可取消。
- **扩展守护**：直接读 Chrome/Edge 各配置的 `Secure Preferences` / `Preferences`
  判断扩展是否启用。**是否惩罚、惩罚动作、警告秒数由教师端策略「策略 → 扩展守护」下发，默认不启用**；
  启用后可选择「重启整机（默认）/ 重启浏览器 / 仅屏幕警告并记事件」，倒计时内扩展恢复、
  策略关闭/改动或进入下课/停止流程会取消，发现时记 `Tamper` 事件。
- **网络配置校验**（默认不启用）：教师端「策略 → 网络配置校验」可点「自动获取学生 IP 填入」——
  读取在线学生机 IP 按 `/24` 推导 CIDR（多网段取人数最多者）。启用后学生端每 2 秒检查本机 IPv4，
  有网卡 IP 但都不在期望 CIDR 内 → 视为网络配置被更改：全屏警告倒计时（恢复原网段/老师关策略/下课可取消）
  → 按动作「重启整机（默认）」或「仅警告并上报」；事件 `NetConfigChanged` 先写 spool，断网期间发生也会在**重新联网后上报**。
- **脚本执行**：收到教师 `RunScript` 后按当前 `AgentConfig.scripts` 的 id 取内容，写入数据目录 `scripts\run-*.cmd`
  并以 `cmd.exe /D /C` 执行（最长 120 秒）；手动 / 定时 / 开机触发都在独立线程运行，退出码与成败以 `ScriptRan` 上报。
- **卸载**：`cladm-studentd.exe --uninstall` 屏幕警告 20 秒后卸载并重启本机
  （防止通过卸载脱离课堂管理）。
- **自检**：`cladm-studentd.exe --doctor` 打印数据目录、服务、管道等状态。

### 浏览器扩展 · `extension/`

- Chrome / Edge MV3 扩展；采集主框架导航、SPA 路由、标题，带稳定 `record_id` 去重、
  排队重试；只与本机学生端服务回环端口（127.0.0.1:5120–5129）通信，不直连教师端。
- 每 30 秒拉取一次本机配置（同时作为兜底心跳）；支持企业策略 `force_installed`，
  学生端服务每 15 秒看守并自动写回被删改的策略键。
- 另附 Tampermonkey 版本（`extension/tampermonkey/`）与 CRX 打包工具。
- 详见 [extension/README.md](extension/README.md)。

## 系统架构

```text
┌────────────────────────────── 教师机 ──────────────────────────────┐
│  cladm-teach (Tauri + WebView2)                                    │
│   ├─ 教师端 HTTP-less TCP 接入服务（学生端客户端/服务接入）         │
│   ├─ UDP 发现应答（学生端找教师机 IP）                              │
│   ├─ 策略 / 指令下发（点名、下课、断网等）                         │
│   ├─ SQLite（事件、浏览、点名声等）                                 │
│   └─ AdGuard Home ── HTTP /control/querylog ──▶ 本地 dns 表       │
└────────────────────────────────────────────────────────────────────┘
                    ▲ TCP（教师端实际端口显示在控制台） / UDP 广播
┌────────────────────────────── 学生机 ──────────────────────────────┐
│  cladm-studentd（Windows 服务）                                    │
│   ├─ 采集：事件 / 断网 / 键盘 / 点名 …                             │
│   ├─ 策略执行 & 扩展守护（extguard：直接读浏览器配置）            │
│   ├─ 回环 HTTP：ext-config / browse（127.0.0.1:5120–5129）        │
│   └─ IPC ── cladm-client（悬浮条 / 任务栏 / 点名 / 下课窗）        │
│  cladm-guard / cladm-hc（守护 / 自检）                             │
│  Chrome / Edge 扩展（MV3 或 Tampermonkey）                         │
└────────────────────────────────────────────────────────────────────┘
```

- **教师机 ↔ 学生机**：TCP 接入与指令下发，UDP 发现应答；端口协商后显示在教师端控制台，
  不硬编码。
- **扩展 ↔ 学生端服务**：仅本机回环 HTTP，由学生端服务 spool 后经教师端连接回传。
- **教师端 ↔ AdGuard Home**：教师端作为客户端 `GET http://<adguard>/control/querylog?limit=N`
  （Basic Auth）把查询日志写入本地 SQLite。

## 仓库结构

```text
cladm/
├─ client/                   学生端 Tauri 客户端（悬浮条 / 任务栏 / 点名 / 下课窗）
├─ teach/                    教师端 Tauri 控制台（前端 + src-tauri）
├─ crates/
│  ├─ cladm-proto/           协议、指令、事件、IPC 类型
│  ├─ cladm-win/             Windows 封装（服务 / 注册表 / 进程 / 会话 / 窗口等）
│  ├─ cladm-studentd/        学生端服务（采集、策略、点名、下课、扩展守护）
│  ├─ cladm-guard/           学生端互锁守护
│  └─ cladm-hc/              健康检查 / 自检
├─ extension/                浏览器扩展（MV3）、Tampermonkey 脚本、打包工具
├─ deploy/                   Inno Setup 安装脚本、受管设备脚本
├─ docs/                     开发备注 / 排查记录（本地维护，已从版本控制排除）
├─ Cargo.toml / Cargo.lock
└─ README.md
```

## 环境要求

- Windows 10 / 11 x64。
- Rust（stable，edition 2021）与 Cargo。
- Tauri v2 构建依赖：MSVC 工具链、WebView2 Runtime（Windows 11 一般自带）。
- 安装包打包需要 [Inno Setup 6](https://jrsoftware.org/isinfo.php)（`ISCC.exe`）。
- Node.js（可选，仅打包扩展 / 检查前端 JS 语法时用）。
- AdGuard Home DNS 审计需要一台可访问的 AdGuard Home 管理界面（HTTP，默认 3000 端口）。

## 构建与打包

```powershell
# 调试构建 / 测试 / 发布构建
cargo build
cargo test
cargo build --release

# 打包教师端安装包
& "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" deploy\cladm-teach.iss

# 打包学生端安装包
& "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" deploy\cladm-student.iss
```

产物位于 `target\release\bundle\inno\`：

- `cladm-student-0.1.0-setup.exe`（学生端：`cladm-studentd` 服务 + `cladm-client` + `cladm-guard` + `cladm-hc` + 扩展 / 解压版扩展）
- `cladm-teach-0.1.0-setup.exe`（教师端）

离线环境可在 cargo 命令后加 `--offline`。修改扩展后重新生成 CRX：

```powershell
node extension\tools\pack-crx.js   # 生成 extension\dist\cladm-ext.crx / cladm-ext.id
```

> 扩展 ID 由扩展密钥（`extension/cladm-ext.pem` 与 `manifest.key`）决定，**不要更换密钥**，
> 否则注册表外部安装 / 策略里的 ID 对不上。

## 安装与首次使用

### 1. 教师端

1. 运行 `cladm-teach-0.1.0-setup.exe`（需管理员）。
2. 启动「cladm 教师端控制台」；允许 Windows 防火墙提示，顶部会显示学生端接入端口。
3. 在「策略」页按班级情况配置各项并点「应用并下发」。

### 2. 学生端

1. 在学生机运行 `cladm-student-0.1.0-setup.exe`（需管理员）。
   安装目录 `%ProgramFiles%\cladm`；注册自动启动的 `cladm-studentd` 服务，并启动客户端。
2. 学生机与教师机需在同一可达网络；默认用 UDP 广播发现教师机，必要时在教师端
   「学生端连接」策略里填 `IP:端口`。
3. 排查用 `cladm-studentd.exe --doctor`；日志在数据目录 `logs\` 下（`service-*.log` 等），
   数据目录由 `--doctor` 第一段打印。
4. 维护命令：`cladm-studentd.exe --install` / `--uninstall`。
   **`--uninstall` 会警告 20 秒后卸载并重启本机**（这是防脱离管理的既定行为）。

### 3. 安装浏览器扩展

- **受管设备（推荐）**：通过 Chrome/Edge 企业策略 `force_installed` + 自托管
  `update_url`（学生端安装后自动写注册表，并由 `extguard` 看守写回）。
  参考 `deploy\enterprise\` 下的脚本。
- **未受管设备**：用开发者模式加载 `%ProgramFiles%\cladm\ext-unpacked` 文件夹。
  Edge / Chrome 稳定版每次启动会提示「停用开发者模式扩展」，这是浏览器限制，
  **无法通过策略或 cladm 关闭**；机房批量建议走受管设备路线。
- **Tampermonkey 版**：装 Tampermonkey 后加载 `extension/tampermonkey/cladm-logger.user.js`，
  不需填地址（不提供防卸载保护）。

## 配置与数据

- **教师端设置**：数据目录下的 `teacher-settings.json`（策略页保存的内容：游戏拦截 / 极域 /
  断网键盘 / 悬浮条 / 信息条外观 / 点名 / 本机网络 / 学生端连接 / 定时任务 / AdGuard）。
- **教师端数据库**：数据目录下的 `teach.db`（SQLite；事件 / 浏览 / DNS 查询等保留 90 天，
  点名数据保留约 24 小时）。
- **学生端数据目录**：`cladm-studentd.exe --doctor` 打印；含配置、spool、日志、标记等。
- **端口**：TCP/UDP 端口协商并持久化（不写死），实际值显示在教师端控制台；
  扩展回环端口 `127.0.0.1:5120–5129`。
- **AdGuard DNS 审计设置**（策略页 →「AdGuard DNS」）：
  - AdGuard 地址：`http://IP:3000`（**仅支持 http://**，暂不支持 HTTPS）；
  - 管理用户名 / 密码（Basic Auth；保存在本机 `teacher-settings.json`，请自行保护该文件）；
  - 每次同步拉取最近 N 条（1–5000，默认 1000）；
  - 自动同步：教师端后台线程每 N 分钟（默认 5）拉一次，无需开着 DNS 审计页；
    也可在 DNS 审计页手动「从 AdGuard 同步」。首次使用前先点「测试连接」。

## 安全说明

- 本项目本地优先：除教师端连 AdGuard Home 外，不需要外部云服务。
- 教师端 ↔ 学生端为局域网 TCP/UDP 协议，**未加密 / 未做双向认证**，仅适用于可信校园局域网，
  请用防火墙限制来源网段。
- 浏览器扩展只与本机回环地址通信；浏览记录先入学生端 spool 再回传。
- 受管设备的 `force_installed` 扩展由企业策略保护；未受管设备的开发者模式扩展可被学生停用，
  此时由 `extguard` 直接读浏览器配置发现；**只有教师端策略「扩展守护」启用后才会惩罚**（默认不启用）：
  可选警告后重启整机 / 重启浏览器 / 仅警告并记事件，警告倒计时内重新启用或老师关闭策略可中止。
- 学生端 `--uninstall` 会强制重启；断网超时也会警告后重启。请提前告知使用班级。
- 教师端 `teacher-settings.json` 里的 AdGuard 账号密码、以及 `extension/cladm-ext.pem`
  扩展私钥不要提交 / 外传。

## 测试

```powershell
cargo test --offline
```

当前测试 303 个（协议 / Windows 封装 / 学生端服务 / 教师端 / 互锁 / 自检），
加新功能时请同步补充对应单测。前端 JS 可用 `node --check teach/ui/app.js` 等做语法检查。

## 已知限制

- 仅支持 Windows。
- Edge / Chrome 稳定版的「停用开发者模式扩展」启动提示无法关闭（受管设备或商店来源才没有）。
- 未受管设备的 Chrome 137+ / Edge 不再接受自托管 `force_installed` 的商店外扩展。
- AdGuard DNS 审计：只支持 `http://`；DNS 查询日志能同步到多少历史取决于 AdGuard Home
  自身的查询日志保留；DNS 排行暂未提供降权 / 撤销权重修改。
- 扩展守护优先直接读浏览器配置；仅当配置里完全找不到该扩展时才退回心跳（`/cladm/ext-config`）判断。
- 脚本仅为批处理（`cmd.exe /C`，UTF-8 代码页）；学生端服务具有系统权限，脚本也以该权限执行，请只下发可信内容。
  脚本执行结果只记退出码 0/非 0，不采集 stdout/stderr；超过 120 秒强制结束并按失败上报。
- 网络配置校验只比较本机 IPv4 是否在期望 CIDR 内（不核对网关 / DNS / MAC）；完全没 IP（如拔网线、DHCP 中）不按本校验处理。
  「自动获取学生 IP」只推导 `/24`，实际网段不同请手改前缀；启用「重启整机」且网段一直不恢复时每次开机都会再触发。
- 扩展状态惩罚**默认关闭**，需在教师端「策略 → 扩展守护」勾选启用并「应用并下发」。
- 若启用「重启整机」动作：重启后扩展仍被停用且浏览器自动启动 → 会再次触发（循环），
  需重新启用扩展或老师在策略里关闭该项。

## 许可

GPL-3.0-only（GNU GPL v3；全文见根目录 `LICENSE`，SPDX 标识见 `Cargo.toml` 的 `workspace.package.license`）。
