; cladm 学生端安装包（Inno Setup 6）
;
; 为什么学生端不用 MSI：
;   1. MSI 只装界面，装不了 Windows 服务，服务得另跑脚本；
;   2. MSI 卸载时进程还活着，文件删不掉（表现为"卸载了但没删"）；
;   3. Tauri 的 MSI 默认还会建桌面快捷方式。
; Inno 这三件都能直接解决：[Run] 注册服务、[UninstallRun] 先停服务杀进程、
; 不写 [Icons] 就没有桌面图标。

#define AppName "cladm 学生端"
#define AppVer "0.1.0"
#define SrcDir "..\target\release"

[Setup]
AppId={{8E1F4B62-3C7A-4E51-9E0B-6C1F0A5D7B21}
AppName={#AppName}
AppVersion={#AppVer}
AppPublisher=cladm
DefaultDirName={autopf}\cladm
DisableDirPage=no
DisableProgramGroupPage=yes
; 不建开始菜单目录、不建桌面图标（下方没有任何 [Icons] 条目）
UninstallDisplayName={#AppName}
OutputDir=..\target\release\bundle\inno
OutputBaseFilename=cladm-student-{#AppVer}-setup
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=admin
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
; 安装程序自己就是要求学生机重启后仍生效的，不需要重启提示
RestartIfNeededByRun=no

[Languages]
Name: "zhcn"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"

[Files]
Source: "{#SrcDir}\cladm-client.exe";  DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\cladm-studentd.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SrcDir}\cladm-guard.exe";   DestDir: "{app}"; Flags: ignoreversion

[Run]
; 注册并启动服务（本安装包已提权，直接调用即可）
Filename: "{app}\cladm-studentd.exe"; \
  Parameters: "--install --data-dir ""{code:GetDataDir}"""; \
  Flags: runhidden waituntilterminated; \
  StatusMsg: "正在注册监控服务…"

[UninstallRun]
; 顺序很重要：先停服务，再删服务，最后杀残留进程。
Filename: "{sys}\sc.exe"; Parameters: "stop cladm-studentd";   Flags: runhidden waituntilterminated; RunOnceId: "StopSvc"
Filename: "{sys}\sc.exe"; Parameters: "delete cladm-studentd"; Flags: runhidden waituntilterminated; RunOnceId: "DelSvc"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-client.exe";  Flags: runhidden; RunOnceId: "KillClient"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-guard.exe";   Flags: runhidden; RunOnceId: "KillGuard"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-studentd.exe"; Flags: runhidden; RunOnceId: "KillSvc"

[UninstallDelete]
; 程序目录整个删掉（互锁会在这里生成随机名副本，一并清掉）
Type: filesandordirs; Name: "{app}"

[Code]
// 数据目录：有 D 盘就放 D:\cladm-data（和机房习惯一致），否则放 ProgramData。
// 这里必须和客户端 -exit/-resume 的解析逻辑一致，否则标记会写到别处。
function GetDataDir(Param: String): String;
begin
  if DirExists('D:\') then
    Result := 'D:\cladm-data'
  else
    Result := ExpandConstant('{commonappdata}\cladm');
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    DataDir := GetDataDir('');
    // 删掉"已关闭界面"标记，免得下次重装还处于关闭状态
    DeleteFile(DataDir + '\overlay.off');
    // 数据目录（日志、断线记录）保留：老师可能要留档复核。
    // 要彻底清干净就把下面这行取消注释。
    // DelTree(DataDir, True, True, True);
  end;
end;
