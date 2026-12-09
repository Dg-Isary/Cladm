<#
.SYNOPSIS
    在**样板机**上安装 cladm 学生端（服务 + 悬浮条 + 互锁进程）。

.DESCRIPTION
    设计要点：
    * 程序目录配成"学生只能读、不能改"，互锁副本放这里，学生删不掉。
    * 数据目录对学生只读；只有 logs 子目录可写（互锁进程要写日志）。
    * 学生端**出厂不带任何规则**，规则等教师端下发。
    * 默认数据目录是 D 盘根目录（还原盘一般不还原 D:）；没有 D 盘则回落到 ProgramData。

.PARAMETER Teacher
    教师端地址（如 192.168.128.240:5101）。留空则靠 UDP 广播自动发现。

.EXAMPLE
    .\install-student.ps1
    .\install-student.ps1 -Teacher 192.168.128.240:5101
#>
[CmdletBinding()]
param(
    [string]$SourceDir,
    [string]$InstallDir = "C:\Program Files\cladm",
    [string]$DataDir,
    [string]$Teacher,
    [switch]$SkipStart
)

$ErrorActionPreference = "Stop"

function Assert-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $p = New-Object Security.Principal.WindowsPrincipal($id)
    if (-not $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "需要管理员权限运行（右键 → 以管理员身份运行）。"
    }
}

function Resolve-DataDir {
    if ($DataDir) { return $DataDir }
    # 还原盘通常只还原 C:，所以优先把数据放到 D 盘根目录。
    if (Test-Path "D:\") { return "D:\cladm-data" }
    return (Join-Path $env:ProgramData "cladm")
}

Assert-Admin

if (-not $SourceDir) {
    $SourceDir = Join-Path (Split-Path -Parent $PSScriptRoot) "target\release"
}
foreach ($f in @("cladm-studentd.exe", "cladm-client.exe", "cladm-guard.exe")) {
    if (-not (Test-Path (Join-Path $SourceDir $f))) {
        throw "缺少 $f（在 $SourceDir）。请先运行：cargo build --release"
    }
}

$DataDir = Resolve-DataDir
Write-Host "程序目录: $InstallDir"
Write-Host "数据目录: $DataDir"

# 1) 停掉旧服务，避免文件占用
$svc = Get-Service -Name "cladm-studentd" -ErrorAction SilentlyContinue
if ($svc -and $svc.Status -ne "Stopped") {
    Write-Host "停止已有服务…"
    Stop-Service -Name "cladm-studentd" -Force
    Start-Sleep -Seconds 1
}
# 互锁进程也要收掉，否则旧二进制删不掉
Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith($InstallDir) } |
    ForEach-Object { try { Stop-Process -Id $_.Id -Force } catch { } }

# 2) 建目录并拷文件
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
New-Item -ItemType Directory -Path $DataDir -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $DataDir "logs") -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $DataDir "backup") -Force | Out-Null

foreach ($f in @("cladm-studentd.exe", "cladm-client.exe", "cladm-guard.exe")) {
    Copy-Item (Join-Path $SourceDir $f) (Join-Path $InstallDir $f) -Force
    Write-Host "  已复制 $f"
}

# 3) 权限：程序只读可执行；数据只读；只有 logs 可写
Write-Host "设置 ACL…"
& icacls $InstallDir /inheritance:r /grant:r `
    "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" "Users:(OI)(CI)RX" | Out-Null
& icacls $DataDir /inheritance:r /grant:r `
    "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" "Users:(OI)(CI)RX" | Out-Null
& icacls (Join-Path $DataDir "logs") /grant "Users:(OI)(CI)M" | Out-Null
& icacls (Join-Path $DataDir "backup") /grant "Users:(OI)(CI)R" | Out-Null

# 4) 装服务（--install 会创建并配置服务，数据目录由参数带过去）
Write-Host "安装服务…"
$args = @("--install", "--data-dir", $DataDir)
if ($Teacher) { $args += @("--teacher", $Teacher) }
& (Join-Path $InstallDir "cladm-studentd.exe") @args
if ($LASTEXITCODE -ne 0) { throw "服务安装失败，退出码 $LASTEXITCODE" }

if (-not $SkipStart) {
    Write-Host "启动服务…"
    Start-Service -Name "cladm-studentd"
    Start-Sleep -Seconds 2
    Get-Service -Name "cladm-studentd" | Format-Table Name, Status, StartType -AutoSize
}

Write-Host ""
Write-Host "完成。下一步（很重要）：" -ForegroundColor Green
Write-Host "  1. 在样板机上确认悬浮条出现、教师端能看到这台机器；"
Write-Host "  2. 确认无误后再关机做同传镜像 —— 不要带着未验证的配置去克隆；"
Write-Host "  3. 克隆后每台机器的主机名不同，座位号自动取主机名（st01…）。"
Write-Host ""
Write-Host "教师端地址：" -NoNewline
if ($Teacher) { Write-Host $Teacher } else { Write-Host "（未指定，靠 UDP 5102 广播自动发现）" }
Write-Host "手动跑启动自检：cladm-hc <清单文件>  或  cladm-studentd --health-manifest <清单文件>"
