<#
.SYNOPSIS
    卸载 cladm 学生端（服务 + 互锁进程 + 可选数据）。

.PARAMETER KeepData
    保留数据目录（日志、spool、名册）。默认保留，避免误删证据。
#>
[CmdletBinding()]
param(
    [string]$InstallDir = "C:\Program Files\cladm",
    [string]$DataDir,
    [switch]$KeepData = $true
)

$ErrorActionPreference = "Continue"

$id = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "需要管理员权限运行。"
}

if (-not $DataDir) {
    $DataDir = if (Test-Path "D:\") { "D:\cladm-data" } else { Join-Path $env:ProgramData "cladm" }
}

Write-Host "停止并删除服务…"
$svc = Get-Service -Name "cladm-studentd" -ErrorAction SilentlyContinue
if ($svc) {
    Stop-Service -Name "cladm-studentd" -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 1
}
$exe = Join-Path $InstallDir "cladm-studentd.exe"
if (Test-Path $exe) {
    & $exe --uninstall
    Start-Sleep -Seconds 1
}

Write-Host "结束残留进程…"
Get-Process | Where-Object { $_.Path -and $_.Path.StartsWith($InstallDir) } |
    ForEach-Object { try { Stop-Process -Id $_.Id -Force } catch { } }

# 互锁副本是随机名的，所以在程序目录里按"不是我们认识的三个名字"来清
Write-Host "删除程序目录…"
Get-ChildItem $InstallDir -File -ErrorAction SilentlyContinue |
    Where-Object { $_.Extension -eq ".exe" } |
    ForEach-Object { Remove-Item $_.FullName -Force -ErrorAction SilentlyContinue }
Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue

if (-not $KeepData) {
    Write-Host "删除数据目录 $DataDir…"
    Remove-Item $DataDir -Recurse -Force -ErrorAction SilentlyContinue
} else {
    Write-Host "已保留数据目录：$DataDir"
}

Write-Host "完成。"
