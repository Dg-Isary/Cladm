; cladm 教师端安装包（Inno Setup 6）
;
; 教师端一个 exe 就够，所以重点是三件"装完才有的东西"：
;   * 防火墙按**程序**放行入站（端口是协商的，按端口写规则下次启动就失效）
;     —— 由 Rust 用 COM 调 Windows 防火墙 API 完成（--install-firewall）
;   * 开机自启：放一个快捷方式到公共启动目录（Inno 原生 [Icons]）
;   * 卸载时把上面两样都清掉
;
; 不用 MSI：Tauri 的 MSI 打包链路要额外拉 WiX 工具集，而这里需要的
; 防火墙/自启/卸载清理 Inno 都能原生表达，装出来也更小更直接。

#define AppName "cladm 教师端"
#define AppVer "0.1.0"
#define SrcDir "..\target\release"

[Setup]
AppId={{3B7C2D19-5A64-4F82-9D3E-71C8A0E4B6F5}
AppName={#AppName}
AppVersion={#AppVer}
AppPublisher=cladm
DefaultDirName={autopf}\cladm-teach
DefaultGroupName=cladm
DisableProgramGroupPage=no
UninstallDisplayName={#AppName}
OutputDir=..\target\release\bundle\inno
OutputBaseFilename=cladm-teach-{#AppVer}-setup
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=admin
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
RestartIfNeededByRun=no

[Languages]
Name: "zhcn"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"

[Tasks]
Name: "autostart"; Description: "开机自动启动（静默：缩到托盘继续收数据）"; GroupDescription: "附加任务"
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务"; Flags: unchecked

[Files]
Source: "{#SrcDir}\cladm-teach.exe"; DestDir: "{app}"; Flags: ignoreversion

[Dirs]
Name: "{code:GetDataDir}"

[Icons]
; 教师端要长期在后台收数据，所以默认开机自启（放在公共启动目录，所有用户生效）。
Name: "{commonstartup}\cladm 教师端"; Filename: "{app}\cladm-teach.exe"; \
  Parameters: "--data-dir ""{code:GetDataDir}"" --tray"; Tasks: autostart
Name: "{group}\cladm 教师端控制台"; Filename: "{app}\cladm-teach.exe"; \
  Parameters: "--data-dir ""{code:GetDataDir}"""
Name: "{group}\卸载 cladm 教师端"; Filename: "{uninstallexe}"
Name: "{autodesktop}\cladm 教师端"; Filename: "{app}\cladm-teach.exe"; \
  Parameters: "--data-dir ""{code:GetDataDir}"""; Tasks: desktopicon

[Run]
; 防火墙按程序放行（需要管理员，安装程序本身就是管理员）。
Filename: "{app}\cladm-teach.exe"; Parameters: "--install-firewall"; \
  Flags: runhidden waituntilterminated; StatusMsg: "正在配置防火墙（按程序放行入站）…"
Filename: "{app}\cladm-teach.exe"; Parameters: "--data-dir ""{code:GetDataDir}"""; \
  Flags: nowait postinstall skipifsilent; Description: "立即启动 cladm 教师端"

[UninstallRun]
Filename: "{app}\cladm-teach.exe"; Parameters: "--uninstall-firewall"; \
  Flags: runhidden waituntilterminated; RunOnceId: "Firewall"
Filename: "{sys}\taskkill.exe"; Parameters: "/f /im cladm-teach.exe"; \
  Flags: runhidden; RunOnceId: "KillTeach"

[UninstallDelete]
Type: filesandordirs; Name: "{app}"

[Code]
function GetDataDir(Param: String): String;
begin
  Result := ExpandConstant('{commonappdata}\cladm-teach');
end;
