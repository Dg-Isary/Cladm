param(
    [Parameter(Mandatory = $true)][string]$Token
)
# 把 Chrome Enterprise Core 的注册令牌写到本机（设备级）注册表，让 Chrome 变成“受管设备”。
# 需要管理员 PowerShell。令牌在 Google Admin 控制台 → Chrome Enterprise Core → 注册令牌 获取。
# 用法:
#   powershell -ExecutionPolicy Bypass -File .\set-chrome-enterprise-token.ps1 -Token "粘贴令牌"
# 撤销:
#   Remove-ItemProperty -Path 'HKLM:\SOFTWARE\Policies\Google\Chrome' -Name CloudManagementEnrollmentToken
$ErrorActionPreference = 'Stop'
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw '需要管理员权限：请用「以管理员身份运行」打开 PowerShell 后再执行。'
}
$t = $Token.Trim()
if (-not $t -or $t -match '\s') { throw '令牌为空或包含空白字符。' }

$path = 'HKLM:\SOFTWARE\Policies\Google\Chrome'
New-Item -Path $path -Force | Out-Null
Set-ItemProperty -Path $path -Name 'CloudManagementEnrollmentToken' -Value $t -Type String
Write-Host ("已写入 {0}\CloudManagementEnrollmentToken" -f $path)
Write-Host ''
Write-Host '下一步：完全退出并重新打开 Chrome；然后看 chrome://management 是否显示“由贵组织管理”，'
Write-Host '再看 chrome://policy 里的 ExtensionSettings 是否已应用（学生端服务会持续写回 force_installed）。'
