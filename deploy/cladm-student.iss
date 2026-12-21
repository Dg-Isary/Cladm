; cladm 学生端安装包（Inno Setup 6）
;
; 安装流程全部交给 Rust + Inno 的原生能力，不依赖任何 PowerShell 脚本：
;   * [Files]     装齐 3 个 exe + 浏览器扩展（.crx 与它的 ID sidecar）
;   * [Run]       调 cladm-studentd.exe --install —— 由 Rust 完成：
;                   注册服务、生成互锁随机名副本、Win32 原生 ACL 加固、
;                   写 Chrome/Edge 注册表键自动安装扩展
;   * [UninstallRun] 先停服务、再删服务、再杀残留进程、最后清扩展与策略键
;   * 不写 [Icons] —— 学生端不建桌面图标

#define AppName "cladm 学生端"
#define AppVer "0.1.0"
#define SrcDir "..\target\release"
#define ExtDir "..\extension\dist"

[Setup]
AppId={{8E1F4B62-3C7A-4E51-9E0B-6C1F0A5D7B21}
AppName={#AppName}
AppVersion={#AppVer}
AppPublisher=cladm
DefaultDirName={autopf}\cladm
DisableProgramGroupPage=yes
UninstallDisplayName={#AppName}
OutputDir=..\target\release\bundle\inno
OutputBaseFilename=cladm-student-{#AppVer}-setup
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=admin
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
RestartIfNeededByRun=no

[Languages]
Name: "zhcn"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"

[Files]
Source: "{#SrcDir}\cladm-client.exe";    DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\cladm-studentd.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\cladm-guard.exe";     DestDir: "{app}"; Flags: ignoreversion
; 启动自检工具（取代 Test0.bat），装完可直接手动跑：cladm-hc 清单.txt
Source: "{#SrcDir}\cladm-hc.exe";        DestDir: "{app}"; Flags: ignoreversion
; 浏览器扩展：第一行是扩展 ID，第二行是版本；--install 读它写注册表。
Source: "{#ExtDir}\cladm-ext.crx"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ExtDir}\cladm-ext.id";  DestDir: "{app}"; Flags: ignoreversion
; 兜底：开发者模式“加载已解压的扩展程序”用的解包版（manifest 带 key → 与 crx 同一扩展 ID）
Source: "..\extension\manifest.json"; DestDir: "{app}\ext-unpacked"; Flags: ignoreversion
Source: "..\extension\background.js"; DestDir: "{app}\ext-unpacked"; Flags: ignoreversion
Source: "..\extension\icons\*"; DestDir: "{app}\ext-unpacked\icons"; Flags: ignoreversion
Source: "ext-unpacked-README.txt"; DestDir: "{app}\ext-unpacked"; DestName: "加载说明.txt"; Flags: ignoreversion
; 受管设备（AD 入域 / Chrome Enterprise Core）检查与注册令牌脚本
Source: "enterprise\*"; DestDir: "{app}\enterprise"; Flags: ignoreversion

[Dirs]
; 目录由 Inno 建好，权限由 Rust 的 Win32 ACL 负责（切断继承 + 精确授权）。
; 这里只声明存在性，避免 --install 时目录还没建。
Name: "{code:GetDataDir}"
Name: "{code:GetDataDir}\logs"
Name: "{code:GetDataDir}\backup"
; -exit 的标记文件写在这里（ACL 上给学生写权限；数据目录根是只读的）
Name: "{code:GetDataDir}\control"

[Run]
Filename: "{app}\cladm-studentd.exe"; \
  Parameters: "--install --data-dir ""{code:GetDataDir}"""; \
  Flags: runhidden waituntilterminated; \
  StatusMsg: "正在安装监控服务、加固权限并登记浏览器扩展…"

[UninstallRun]
; 顺序重要：先停服务，再让 Rust 清注册表与扩展键，最后杀残留进程。
Filename: "{app}\cladm-studentd.exe"; Parameters: "--stop-all --data-dir ""{code:GetDataDir}"""; Flags: runhidden waituntilterminated; RunOnceId: "StopAll"
Filename: "{sys}\sc.exe"; Parameters: "stop cladm-studentd";   Flags: runhidden waituntilterminated; RunOnceId: "StopSvc"
Filename: "{app}\cladm-studentd.exe"; Parameters: "--uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "RustUninstall"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-client.exe";  Flags: runhidden; RunOnceId: "KillClient"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-guard.exe";   Flags: runhidden; RunOnceId: "KillGuard"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-studentd.exe"; Flags: runhidden; RunOnceId: "KillSvc"

[UninstallDelete]
; 程序目录整个删掉（含互锁生成的随机名副本）。
Type: filesandordirs; Name: "{app}"

[Code]

// 数据目录：优先**固定盘**上的 D:\cladm-data（还原盘一般不还原 D:），
// 没有可用的固定盘才落到 ProgramData。
//
// 为什么不用 `DirExists('D:\')` 单独判断：那个只看目录属性，
// 对光驱 / 网络盘 / 某些虚拟盘也会成立，反过来在某些环境又可能不成立 ——
// 结果就是"明明有 D 盘却装到 C 盘"。这里用 GetDriveType 明确要 DRIVE_FIXED。
// 顺序必须与客户端 -exit/-resume 及服务默认值一致，否则标记会写到别处。
const
  DRIVE_FIXED = 3;

function GetDriveTypeW(lpRootPathName: String): Cardinal;
  external 'GetDriveTypeW@kernel32.dll stdcall';

// 该盘符是不是可用的固定盘（硬盘/固态，不是光驱/网络盘/U 盘）。
function IsFixedDrive(Letter: String): Boolean;
begin
  Result := (GetDriveTypeW(Letter + ':\') = DRIVE_FIXED) and DirExists(Letter + ':\');
end;

function GetDataDir(Param: String): String;
begin
  if IsFixedDrive('D') then
    Result := 'D:\cladm-data'
  else if IsFixedDrive('E') then
    Result := 'E:\cladm-data'
  else
    Result := ExpandConstant('{commonappdata}\cladm');
end;

// ---------------------------------------------------------------------------
// 升级安装前必须先停旧服务、结束旧进程
// ---------------------------------------------------------------------------
//
// 为什么：Inno 先 [Files] 复制、再 [Run] 执行。如果上一版的服务/界面还在跑，
// exe 被占用 → 复制失败 → **服务是新的，界面还是旧的**。
// 表现就是"第一次装没效果（机号不显示/监控不生效），同一台机器再装一次才好"。
//
// PrepareToInstall 在复制文件**之前**执行，正好用来停干净。
var
  PrepareResultCode: Integer;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Dir: String;
begin
  Result := '';
  Dir := GetDataDir('');
  // ① 停服务（首次安装时不存在，失败无所谓）。
  Exec(ExpandConstant('{sys}\sc.exe'), 'stop cladm-studentd', '', SW_HIDE,
    ewWaitUntilTerminated, PrepareResultCode);
  // ② 用**安装目录里已有的**旧版程序立全局停止标记，并按名册杀随机名副本。
  //    这一步是关键：互锁三进程是随机文件名，taskkill 固定名打不到。
  if FileExists(ExpandConstant('{app}\cladm-studentd.exe')) then
    Exec(ExpandConstant('{app}\cladm-studentd.exe'),
      '--stop-all --data-dir "' + Dir + '"', '', SW_HIDE,
      ewWaitUntilTerminated, PrepareResultCode);
  // ③ 兜底：按固定名杀（--stop-all 覆盖不到的情况，例如旧版没这个参数）。
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im cladm-client.exe', '', SW_HIDE,
    ewWaitUntilTerminated, PrepareResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im cladm-guard.exe', '', SW_HIDE,
    ewWaitUntilTerminated, PrepareResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im cladm-studentd.exe', '', SW_HIDE,
    ewWaitUntilTerminated, PrepareResultCode);
  Exec(ExpandConstant('{sys}\sc.exe'), 'stop cladm-studentd', '', SW_HIDE,
    ewWaitUntilTerminated, PrepareResultCode);
  // 给服务和进程一点时间释放文件句柄。
  Sleep(2500);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    DataDir := GetDataDir('');
    // 删掉"已关闭界面"标记，免得重装后还处于关闭状态（新旧两个位置都清）。
    DeleteFile(DataDir + '\control\overlay.off');
    DeleteFile(DataDir + '\overlay.off');
    // 数据目录（日志、断线记录）默认保留：老师可能要留档复核。
    // 要彻底清干净就取消下一行注释。
    // DelTree(DataDir, True, True, True);
  end;
end;
