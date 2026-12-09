<#
.SYNOPSIS
    在教师机上安装 cladm 教师端（控制台 + 采集服务）。

.DESCRIPTION
    教师端一个进程里同时提供三路服务，**端口全部是协商出来的**（不写死）：
      * 学生端接入（握手、心跳、事件、浏览记录）—— TCP，绑系统分配的空闲端口，
        写进 ports.json 下次复用，并在发现应答里报出实际值
      * 浏览器扩展上报（POST /log）—— TCP/HTTP，同上；实际地址显示在控制台
      * 发现应答 —— UDP，从 5102–5112 里挑一个可用端口；学生端靠它找到这台机器，
        所以 IP 不用写死

    因为端口每次可能不同，防火墙必须**按程序放行**（见下方 NoFirewall 段）。

    也可以用 -Headless 装成"只跑采集、不开界面"，适合教师机同时兼作服务器。
#>
[CmdletBinding()]
param(
    [string]$SourceDir,
    [string]$InstallDir = "C:\Program Files\cladm-teach",
    [string]$DataDir,
    [switch]$Headless,
    [switch]$NoFirewall
)

$ErrorActionPreference = "Stop"

$id = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "需要管理员权限运行（右键 → 以管理员身份运行）。"
}

if (-not $SourceDir) { $SourceDir = Join-Path (Split-Path -Parent $PSScriptRoot) "target\release" }
if (-not $DataDir) { $DataDir = Join-Path $env:ProgramData "cladm-teach" }

$exe = Join-Path $SourceDir "cladm-teach.exe"
if (-not (Test-Path $exe)) { throw "缺少 cladm-teach.exe（在 $SourceDir）。请先运行：cargo build --release" }

New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
New-Item -ItemType Directory -Path $DataDir -Force | Out-Null
Copy-Item $exe (Join-Path $InstallDir "cladm-teach.exe") -Force
Write-Host "已复制到 $InstallDir"

if (-not $NoFirewall) {
    # 关键：端口是**协商**出来的（系统分配），按端口开规则会在下次启动时全部失效。
    # 所以这里按**程序**放行 —— 不管它今天占到哪个端口都能收包。
    Write-Host "按程序放行入站（端口是协商的，不能按端口写死）…"
    $exePath = Join-Path $InstallDir "cladm-teach.exe"
    foreach ($rule in @(
            @{ N = "cladm-teach 入站 TCP"; Proto = "TCP" },
            @{ N = "cladm-teach 入站 UDP"; Proto = "UDP" })) {
        $name = $rule["N"]
        Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue |
            Remove-NetFirewallRule -ErrorAction SilentlyContinue
        New-NetFirewallRule -DisplayName $name -Direction Inbound -Action Allow `
            -Program $exePath -Protocol $rule["Proto"] -Profile Any | Out-Null
    }
    # 顺带清掉旧版本按端口写的规则，避免留着误导人
    foreach ($stale in @("cladm-扩展上报", "cladm-学生端接入", "cladm-发现应答")) {
        Get-NetFirewallRule -DisplayName $stale -ErrorAction SilentlyContinue |
            Remove-NetFirewallRule -ErrorAction SilentlyContinue
    }
}

# 开机自启：教师端要长期在后台收数据
$startup = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\Startup"
$lnk = Join-Path $startup "cladm 教师端.lnk"
$args = "--data-dir `"$DataDir`""
if ($Headless) { $args = "--headless " + $args }
$sh = New-Object -ComObject WScript.Shell
$s = $sh.CreateShortcut($lnk)
$s.TargetPath = Join-Path $InstallDir "cladm-teach.exe"
$s.Arguments = $args
$s.WorkingDirectory = $InstallDir
$s.Save()
Write-Host "已添加开机自启：$lnk"

Write-Host ""
Write-Host "完成。启动：" -ForegroundColor Green
Write-Host "  & `"$(Join-Path $InstallDir 'cladm-teach.exe')`" $args"
Write-Host ""
Write-Host "数据目录：$DataDir（teach.db 就在里面）"
Write-Host "学生端发现：学生机会向 5102/UDP 广播，本机自动应答，不需要填 IP。"
if ($Headless) { Write-Host "当前为无界面模式：只有采集与下发，没有看板。" }
