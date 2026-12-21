# cladm: 检查这台 Windows 电脑的“浏览器受管状态”和我们的扩展策略是否就位。
# 用法（无需管理员也可运行部分检查，建议管理员 PowerShell）：
#   powershell -ExecutionPolicy Bypass -File .\check-browser-management.ps1
$ErrorActionPreference = 'SilentlyContinue'
$extId = 'dndlidhnhbjljgchkomhhojpfpgncgii'

Write-Host '=== 1. 设备是否受管（AD 入域 / Azure AD）==='
$cs = Get-CimInstance Win32_ComputerSystem
if ($cs) {
    Write-Host ("AD 入域 PartOfDomain = {0}   域 = {1}   工作组 = {2}" -f $cs.PartOfDomain, $cs.Domain, $cs.Workgroup)
} else {
    Write-Host '(读不到 Win32_ComputerSystem，可手动运行 systeminfo 看“域/工作组”)'
}
$ds = (& dsregcmd /status 2>$null | Out-String)
foreach ($k in 'DomainJoined', 'AzureAdJoined', 'WorkplaceJoined') {
    $m = [regex]::Match($ds, "(?m)^\s*$k\s*:\s*(\S+)")
    if ($m.Success) { Write-Host ("{0} = {1}" -f $k, $m.Groups[1].Value) }
}

$browsers = @(
    @{ N = 'Chrome'; P = 'HKLM:\SOFTWARE\Policies\Google\Chrome' },
    @{ N = 'Edge';   P = 'HKLM:\SOFTWARE\Policies\Microsoft\Edge' }
)
foreach ($b in $browsers) {
    $tok = (Get-ItemProperty ($b.P + '\CloudManagementEnrollmentToken')).CloudManagementEnrollmentToken
    if ($tok) { Write-Host ("{0} 云管理注册令牌: 有（{1}…）" -f $b.N, $tok.Substring(0, [Math]::Min(6, $tok.Length))) }
    else { Write-Host ("{0} 云管理注册令牌: 无" -f $b.N) }
}

Write-Host ''
Write-Host '=== 2. 浏览器版本 ==='
foreach ($e in @(
        'C:\Program Files\Google\Chrome\Application\chrome.exe',
        'C:\Program Files (x86)\Google\Chrome\Application\chrome.exe',
        'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe',
        'C:\Program Files\Microsoft\Edge\Application\msedge.exe')) {
    if (Test-Path $e) { Write-Host ("{0}  {1}" -f $e, (Get-Item $e).VersionInfo.ProductVersion) }
}

Write-Host ''
Write-Host '=== 3. 我们的扩展策略（安装程序/服务写入）==='
foreach ($b in $browsers) {
    Write-Host ("--- {0} ---" -f $b.N)
    $es = Join-Path $b.P ('ExtensionSettings\' + $extId)
    if (Test-Path $es) {
        $v = Get-ItemProperty $es
        Write-Host ("  ExtensionSettings\{0}: installation_mode = {1}; update_url = {2}" -f $extId, $v.installation_mode, $v.update_url)
    } else {
        Write-Host ("  ExtensionSettings\{0}: 不存在" -f $extId)
    }
    $fl = Get-ItemProperty ($b.P + '\ExtensionInstallForcelist')
    $any = $false
    if ($fl) {
        foreach ($p in $fl.PSObject.Properties) {
            if ($p.Name -notmatch '^PS') { Write-Host ("  ExtensionInstallForcelist\{0} = {1}" -f $p.Name, $p.Value); $any = $true }
        }
    }
    if (-not $any) { Write-Host '  ExtensionInstallForcelist: 不存在' }
}

Write-Host ''
Write-Host '=== 怎么判读 ==='
Write-Host '* PartOfDomain=True 或 AzureAdJoined=YES → 设备受管：最新版学生包的策略应生效。'
Write-Host '  重启浏览器后看 chrome://policy 的 ExtensionSettings 是否“已应用”，chrome://management 是否受管理。'
Write-Host '* 二者都非 True → 未受管：Chrome/Edge 新版会丢弃非商店 force_installed（chrome://policy 可能显示被忽略）。'
Write-Host '  → 走 docs/enterprise-management.md 的受管方案，或 ext-unpacked 的开发者模式手动加载。'
Write-Host '* 若 ExtensionSettings\<ID> 不存在 / 不是 force_installed → 最新学生包没装好，请重新安装。'
