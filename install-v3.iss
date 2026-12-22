; UU Lite 远程 v3 — 现代化 Windows 11 自适应深浅色安装程序（Inno Setup 6.7+）
; 支持两种编译模式：
;   1. 开源公开通用版（ISCC /DUU_PUBLIC=1）：不含任何写死服务器/密钥，默认纯局域网/直连，安装后可在界面设置自建服务器，也支持命令行 /SERVER= /ROOM= /SECRET= 静默预配。
;   2. 私有预配版（deploy\params.iss 存在且未传 /DUU_PUBLIC=1）：输出 UULite-v3-Setup-Private.exe，供个人自用双击即连。

#ifndef UU_VER
  #define UU_VER "3.9.31"
#endif

#ifdef UU_PUBLIC
  #define UU_SERVER ""
  #define UU_ROOM   "local"
  #define UU_SECRET ""
  #define OutBase   "UULite-v" + UU_VER + "-Setup"
#else
  #ifexist "deploy\params.iss"
    #include "deploy\params.iss"
    #define OutBase "UULite-v" + UU_VER + "-Setup-Private"
  #else
    #define UU_SERVER ""
    #define UU_ROOM   "local"
    #define UU_SECRET ""
    #define OutBase   "UULite-v" + UU_VER + "-Setup"
  #endif
#endif

#define AppName "UU Lite 远程"
#define AppVer  UU_VER
#define Src     "dist-v3"

[Setup]
AppId={{8D6E4A21-9B12-4F53-A1C9-3E7B5F902D11}
AppName={#AppName}
AppVersion={#AppVer}
AppVerName={#AppName} v{#AppVer}
AppPublisher=UU Lite Contributors
AppSupportURL=https://github.com/ZJK20520/uulite-remote
AppUpdatesURL=https://github.com/ZJK20520/uulite-remote/releases
DefaultDirName={autopf}\UULite
DefaultGroupName={#AppName}
UsePreviousAppDir=yes
UsePreviousTasks=yes
DirExistsWarning=no
SetupIconFile=crates\app\assets\uulite.ico
UninstallDisplayIcon={app}\uulite.exe
UninstallDisplayName={#AppName}
OutputDir=out
OutputBaseFilename={#OutBase}
Compression=lzma2/max
SolidCompression=yes
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=commandline
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

; 现代化 Windows 11 自适应深浅色主题 + 高清双套品牌视觉素材
WizardStyle=modern dynamic windows11 hidebevels
WizardSizePercent=118,118
WizardBackColor=#F7FAFF
WizardBackColorDynamicDark=#101622
WizardImageFile=installer\wizard-side-light.png
WizardImageFileDynamicDark=installer\wizard-side-dark.png
WizardSmallImageFile=installer\wizard-small-light.png
WizardSmallImageFileDynamicDark=installer\wizard-small-dark.png
WizardImageStretch=yes

; 完整向导流程：欢迎(含覆盖升级检测) -> 用户协议 -> 自定义安装目录 -> 开机自启/快捷方式/配置选项 -> 摘要确认 -> 安装进度 -> 完成启动
LicenseFile=installer\LICENSE_ZH.txt
DisableWelcomePage=no
DisableDirPage=no
DisableProgramGroupPage=yes
DisableReadyPage=no
DisableFinishedPage=no
AlwaysShowDirOnReadyPage=yes

; 由 PrepareToInstall 主动停止旧服务并等待文件解锁，平滑覆盖升级不弹 RestartManager 弹窗
CloseApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "installer\ChineseSimplified.isl"

[Tasks]
Name: "autostart";     Description: "{cm:AutoStartTask}";       GroupDescription: "{cm:AutoStartGroup}"
Name: "allowbg";       Description: "{cm:AllowBgTask}";         GroupDescription: "{cm:AutoStartGroup}"; Flags: unchecked
Name: "headless"; Description: "无屏主机支持（可选，仅被控端需要，预装 x64 虚拟显示驱动）"; GroupDescription: "{cm:AutoStartGroup}"; Flags: unchecked; Check: IsX64OS
Name: "desktopicon";   Description: "{cm:CreateDesktopIcon}";   GroupDescription: "{cm:AdditionalIcons}"
Name: "startmenuicon"; Description: "{cm:CreateStartMenuIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "resetconfig";   Description: "{cm:ResetConfigTask}";     GroupDescription: "{cm:UpgradeGroup}"; Flags: unchecked

[Files]
Source: "{#Src}\vdd\MttVDD.inf"; DestDir: "{tmp}\UULiteVDD"; Tasks: headless; Flags: deleteafterinstall
Source: "{#Src}\vdd\MttVDD.cat"; DestDir: "{tmp}\UULiteVDD"; Tasks: headless; Flags: deleteafterinstall
Source: "{#Src}\vdd\MttVDD.dll"; DestDir: "{tmp}\UULiteVDD"; Tasks: headless; Flags: deleteafterinstall
Source: "installer\vdd\LICENSE.txt"; DestDir: "{app}\licenses"; DestName: "MttVDD-LICENSE.txt"; Flags: ignoreversion
Source: "{#Src}\uulite.exe";                     DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\WebView2Loader.dll";             DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\easytier-core.exe";              DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\easytier-cli.exe";               DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\EasyTier-LICENSE.txt";          DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "THIRD_PARTY_NOTICES.md";               DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "tools\easytier\nat3-windows.patch";    DestDir: "{app}\licenses\easytier"; Flags: ignoreversion
Source: "tools\easytier\build-core.ps1";        DestDir: "{app}\licenses\easytier"; Flags: ignoreversion
Source: "{#Src}\Packet.dll";                     DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\wintun.dll";                     DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\MicrosoftEdgeWebview2Setup.exe"; Flags: dontcopy

[InstallDelete]
; 清理历史 v2 / 旧版 v3 遗留的重复桌面与开始菜单快捷方式
Type: files; Name: "{autodesktop}\uu-lite 远程.lnk"
Type: files; Name: "{autodesktop}\UU Lite v3.lnk"
Type: files; Name: "{group}\UU Lite v3.lnk"

[Icons]
Name: "{group}\UU Lite 远程";       Filename: "{app}\uulite.exe"; WorkingDir: "{app}"; Tasks: startmenuicon
Name: "{group}\卸载 UU Lite 远程";  Filename: "{uninstallexe}";                        Tasks: startmenuicon
Name: "{autodesktop}\UU Lite 远程"; Filename: "{app}\uulite.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
; 勾选“开机自启”时写入系统开机启动项（静默最小化到系统托盘，不弹窗打扰）
Root: HKLM; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "UULite"; ValueData: """{app}\uulite.exe"" --minimized"; Tasks: autostart; Flags: uninsdeletevalue

[UninstallDelete]
Type: files; Name: "{app}\headless.enabled"

[Run]
; 完成页默认勾选“立即启动 UU Lite 远程”，以普通登录用户身份拉起客户端；静默安装时自动跳过。
Filename: "{app}\uulite.exe"; Description: "{cm:LaunchProgram}"; Flags: nowait postinstall runasoriginaluser skipifsilent

[UninstallRun]
Filename: "cmd.exe"; Parameters: "/c taskkill /F /IM uulite.exe /IM easytier-core.exe"; Flags: runhidden; RunOnceId: "killUulite"
Filename: "cmd.exe"; Parameters: "/c sc stop UULiteService"; Flags: runhidden; RunOnceId: "stopSvc"
Filename: "cmd.exe"; Parameters: "/c sc delete UULiteService"; Flags: runhidden; RunOnceId: "delSvc"
Filename: "{app}\uulite.exe"; Parameters: "--fwsetup --remove --dir ""{app}"""; Flags: runhidden waituntilterminated; RunOnceId: "fwCleanup"

[Code]
const
  WV2_KEY_32 = 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WV2_KEY_64 = 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';
  WV2_URL    = 'https://go.microsoft.com/fwlink/p/?LinkId=2124703';
  UNINST_KEY = 'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{8D6E4A21-9B12-4F53-A1C9-3E7B5F902D11}_is1';
  RUN_KEY    = 'Software\Microsoft\Windows\CurrentVersion\Run';
  // 允许当前交互式登录用户 (IU) 在取消“开机自启”时按需免 UAC 唤醒 UULiteService，同时仍由 SYSTEM/Administrators 完全管控
  SVC_SDDL   = 'D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)';

var
  PrevInstallDir: String;
  PrevInstallVer: String;
  ExistingPage: TInputOptionWizardPage;
  SkipExitPrompt: Boolean;
  ResetTaskCleared: Boolean;

function DetectPreviousInstall(var outDir, outVer: String): Boolean;
var
  loc, ver: String;
begin
  Result := False;
  outDir := '';
  outVer := '';
  if RegQueryStringValue(HKLM64, UNINST_KEY, 'InstallLocation', loc) and (loc <> '') then begin
    outDir := RemoveBackslashUnlessRoot(loc);
    if not RegQueryStringValue(HKLM64, UNINST_KEY, 'DisplayVersion', ver) then ver := '';
    outVer := ver;
    if FileExists(outDir + '\uulite.exe') then begin
      Result := True;
      Exit;
    end;
  end;
  if RegQueryStringValue(HKLM, UNINST_KEY, 'InstallLocation', loc) and (loc <> '') then begin
    outDir := RemoveBackslashUnlessRoot(loc);
    if not RegQueryStringValue(HKLM, UNINST_KEY, 'DisplayVersion', ver) then ver := '';
    outVer := ver;
    if FileExists(outDir + '\uulite.exe') then begin
      Result := True;
      Exit;
    end;
  end;
  if FileExists(ExpandConstant('{autopf}\UULite\uulite.exe')) then begin
    outDir := ExpandConstant('{autopf}\UULite');
    outVer := '旧版';
    Result := True;
  end;
end;

function FindExistingUninstaller(): String;
var
  s: String;
begin
  Result := '';
  if RegQueryStringValue(HKLM64, UNINST_KEY, 'UninstallString', s) and (s <> '') then
    Result := RemoveQuotes(s)
  else if RegQueryStringValue(HKLM, UNINST_KEY, 'UninstallString', s) and (s <> '') then
    Result := RemoveQuotes(s)
  else if (PrevInstallDir <> '') and FileExists(PrevInstallDir + '\unins000.exe') then
    Result := PrevInstallDir + '\unins000.exe';
end;

function DirHasAnyFiles(const Dir: String): Boolean;
var
  FindRec: TFindRec;
begin
  Result := False;
  if not DirExists(Dir) then Exit;
  if FindFirst(Dir + '\*', FindRec) then begin
    try
      repeat
        if (FindRec.Name <> '.') and (FindRec.Name <> '..') then begin
          Result := True;
          Exit;
        end;
      until not FindNext(FindRec);
    finally
      FindClose(FindRec);
    end;
  end;
end;

procedure InitializeWizard();
var
  verDisp: String;
begin
  SkipExitPrompt := False;
  ResetTaskCleared := False;
  DetectPreviousInstall(PrevInstallDir, PrevInstallVer);
  if (PrevInstallVer <> '') and (PrevInstallVer <> '旧版') then
    verDisp := 'v' + PrevInstallVer
  else
    verDisp := '旧版';

  // 若检测到已安装旧版，在欢迎页之后插入专属“覆盖升级 / 更改目录 / 卸载旧版”选择页
  ExistingPage := CreateInputOptionPage(
    wpWelcome,
    CustomMessage('ExistingPageTitle'),
    CustomMessage('ExistingPageDesc'),
    FmtMessage(CustomMessage('ExistingPageSub'), [verDisp, PrevInstallDir]),
    True,
    False
  );
  ExistingPage.Add(CustomMessage('ExistingOptOverwrite'));
  ExistingPage.Add(CustomMessage('ExistingOptChangeDir'));
  ExistingPage.Add(CustomMessage('ExistingOptUninstall'));
  ExistingPage.SelectedValueIndex := 0;

  // 让欢迎页和完成页标题视觉更舒展、对齐更精致
  WizardForm.WelcomeLabel1.Font.Style := [fsBold];
  WizardForm.FinishedHeadingLabel.Font.Style := [fsBold];

  if PrevInstallDir <> '' then begin
    WizardForm.WelcomeLabel1.Caption := '欢迎升级 UU Lite 远程 v{#AppVer}';
    WizardForm.WelcomeLabel2.Caption :=
      FmtMessage(CustomMessage('UpgradeDetected'), [verDisp, PrevInstallDir]) + #13#10 + #13#10 +
      '• 原生 GPU 硬件编解码与 2K60 显存零拷贝直出' + #13#10 +
      '• QUIC + EasyTier P2P 加密直连，兼容局域网自动发现' + #13#10 +
      '• 支持隐私屏、多屏切换、音频透传与退出即断安全守护' + #13#10 + #13#10 +
      '点击「下一步」选择覆盖升级、更改安装目录或卸载旧版。';
  end else begin
    WizardForm.WelcomeLabel2.Caption :=
      CustomMessage('FreshInstallTip') + #13#10 + #13#10 +
      '• 原生 GPU 硬件编解码与 2K60 显存零拷贝直出' + #13#10 +
      '• QUIC + EasyTier P2P 加密直连，兼容局域网自动发现' + #13#10 +
      '• 支持隐私屏、多屏切换、音频透传与退出即断安全守护' + #13#10 + #13#10 +
      '点击「下一步」阅读用户协议并自定义安装选项。';
  end;
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := False;
  if PageID = ExistingPage.ID then begin
    // 全新安装（未检测到旧版）时直接跳过“检测到已安装”页
    Result := (PrevInstallDir = '');
  end else if PageID = wpSelectDir then begin
    // 用户明确选择了“覆盖升级当前安装（沿用原目录）”时直接锁定原目录，减少多余步骤
    if (PrevInstallDir <> '') and (ExistingPage.SelectedValueIndex = 0) then begin
      WizardForm.DirEdit.Text := PrevInstallDir;
      Result := True;
    end;
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  // 防止 UsePreviousTasks=yes 在下次覆盖升级时自动沿用“重置本地配置”勾选状态导致误清配置
  if (CurPageID = wpSelectTasks) and (not ResetTaskCleared) then begin
    ResetTaskCleared := True;
    WizardSelectTasks('!resetconfig');
  end;
end;

procedure CancelButtonClick(CurPageID: Integer; var Cancel, Confirm: Boolean);
begin
  if SkipExitPrompt then
    Confirm := False;
end;

function JsonEscape(const S: String): String;
var
  i: Integer;
  c: Char;
begin
  Result := '';
  for i := 1 to Length(S) do begin
    c := S[i];
    if c = '\' then
      Result := Result + '\\'
    else if c = '"' then
      Result := Result + '\"'
    else if c = #13 then
      Result := Result + '\r'
    else if c = #10 then
      Result := Result + '\n'
    else
      Result := Result + c;
  end;
end;

function HasWebView2(): Boolean;
var
  pv: String;
begin
  Result :=
    (RegQueryStringValue(HKLM, WV2_KEY_32, 'pv', pv) and (pv <> '')) or
    (RegQueryStringValue(HKLM64, WV2_KEY_64, 'pv', pv) and (pv <> '')) or
    (RegQueryStringValue(HKCU, WV2_KEY_64, 'pv', pv) and (pv <> ''));
end;

function InstallWebView2(): Boolean;
var
  TmpPath: String;
  rc: Integer;
begin
  Result := False;
  ExtractTemporaryFile('MicrosoftEdgeWebview2Setup.exe');
  TmpPath := ExpandConstant('{tmp}\MicrosoftEdgeWebview2Setup.exe');
  try
    Exec(TmpPath, '/silent /install', '', SW_HIDE, ewWaitUntilTerminated, rc);
    Result := (rc = 0) or HasWebView2();
    Log('webview2 install -> exit ' + IntToStr(rc));
  except
    Log('webview2 install failed: ' + GetExceptionMessage());
  end;
end;

procedure EnsureWebView2;
begin
  if HasWebView2() then begin
    Log('webview2 runtime present');
    Exit;
  end;
  WizardForm.StatusLabel.Caption := '正在自动安装 Microsoft WebView2 运行时...';
  Log('webview2 runtime missing, installing silently...');
  if InstallWebView2() then
    Exit;
  if not WizardSilent then
    MsgBox('未能自动安装 WebView2 运行时，客户端窗口可能无法打开。' + #13#10 +
           '请手动安装：' + WV2_URL, mbInformation, MB_OK);
end;

procedure StopAndWaitService(const svcName: String);
var
  rc, i: Integer;
begin
  Exec('cmd.exe', '/c sc query "' + svcName + '" >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  if rc <> 0 then Exit;
  Exec('cmd.exe', '/c sc stop "' + svcName + '" >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  for i := 1 to 12 do begin
    Exec('cmd.exe', '/c sc query "' + svcName + '" | findstr /I "STOPPED" >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
    if rc = 0 then Exit;
    Sleep(250);
  end;
end;

procedure WaitForFileUnlock(const filePath: String);
var
  i: Integer;
begin
  if not FileExists(filePath) then Exit;
  for i := 1 to 16 do begin
    if RenameFile(filePath, filePath + '.old') then begin
      DeleteFile(filePath + '.old');
      Exit;
    end;
    Sleep(250);
  end;
end;

procedure CleanLegacyV2(appDir: String);
var
  rc: Integer;
begin
  StopAndWaitService('UULiteService');
  StopAndWaitService('UULiteDaemon');
  Exec('cmd.exe', '/c sc delete UULiteDaemon >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  StopAndWaitService('ApolloService');
  Exec('cmd.exe', '/c sc delete ApolloService >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Exec('cmd.exe', '/c taskkill /F /IM uulite.exe /IM lited.exe /IM uulaunch.exe /IM uu-ui.exe /IM Moonlight.exe /IM easytier-core.exe /IM sunshine.exe /IM sunshinesvc.exe >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Sleep(400);
  WaitForFileUnlock(appDir + '\uulite.exe');
  WaitForFileUnlock(appDir + '\easytier-core.exe');
  if (PrevInstallDir <> '') and (CompareText(PrevInstallDir, appDir) <> 0) then begin
    WaitForFileUnlock(PrevInstallDir + '\uulite.exe');
    WaitForFileUnlock(PrevInstallDir + '\easytier-core.exe');
  end;

  if DirExists(appDir) then begin
    DelTree(appDir + '\Apollo', True, True, True);
    DelTree(appDir + '\ui', True, True, True);
    DelTree(appDir + '\platforms', True, True, True);
    DelTree(appDir + '\qml', True, True, True);
    DelTree(appDir + '\tls', True, True, True);
    DelTree(appDir + '\imageformats', True, True, True);
    DelTree(appDir + '\iconengines', True, True, True);
    DelTree(appDir + '\networkinformation', True, True, True);
    DelTree(appDir + '\translations', True, True, True);
    DelTree(appDir + '\cache', True, True, True);
    DelTree(appDir + '\logs', True, True, True);
    Exec('cmd.exe', '/c del /F /Q "' + appDir + '\lited.exe" "' + appDir + '\uulaunch.exe" "' + appDir + '\fwsetup.exe" "' + appDir + '\Moonlight.exe" "' + appDir + '\uupair.exe" "' + appDir + '\portable.dat" "' + appDir + '\portable.dat.bak" "' + appDir + '\*.sys" >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  CleanLegacyV2(ExpandConstant('{app}'));
  Result := '';
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  uninstExe, targetDir: String;
  rc: Integer;
begin
  Result := True;

  if CurPageID = ExistingPage.ID then begin
    if ExistingPage.SelectedValueIndex = 0 then begin
      // 覆盖升级当前目录
      WizardForm.DirEdit.Text := PrevInstallDir;
    end else if ExistingPage.SelectedValueIndex = 2 then begin
      // 卸载当前已安装版本
      Result := False;
      if MsgBox('确定要立即卸载当前已安装的 UU Lite 远程吗？' + #13#10 +
                '安装目录：' + PrevInstallDir, mbConfirmation, MB_YESNO) <> IDYES then
        Exit;

      uninstExe := FindExistingUninstaller();
      if (uninstExe <> '') and FileExists(uninstExe) then begin
        Exec(uninstExe, '/SILENT', '', SW_SHOWNORMAL, ewWaitUntilTerminated, rc);
      end else begin
        // 兼容早期手动部署/无卸载器的旧版清理
        CleanLegacyV2(PrevInstallDir);
        Exec('cmd.exe', '/c sc delete UULiteService >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
        if FileExists(PrevInstallDir + '\uulite.exe') then
          Exec(PrevInstallDir + '\uulite.exe', '--fwsetup --remove --dir "' + PrevInstallDir + '"', '', SW_HIDE, ewWaitUntilTerminated, rc);
        DeleteFile(PrevInstallDir + '\uulite.exe');
        DeleteFile(PrevInstallDir + '\WebView2Loader.dll');
        DeleteFile(PrevInstallDir + '\easytier-core.exe');
        DeleteFile(PrevInstallDir + '\easytier-cli.exe');
        DeleteFile(PrevInstallDir + '\Packet.dll');
        DeleteFile(PrevInstallDir + '\wintun.dll');
        RemoveDir(PrevInstallDir);
        RegDeleteValue(HKLM, RUN_KEY, 'UULite');
        RegDeleteValue(HKLM64, RUN_KEY, 'UULite');
        RegDeleteValue(HKCU, RUN_KEY, 'UULite');
      end;

      if not DetectPreviousInstall(PrevInstallDir, PrevInstallVer) then begin
        if MsgBox('已成功卸载本机旧版 UU Lite 远程。' + #13#10#13#10 +
                  '是否退出向导？（选择「否」可立即继续全新安装最新版）',
                  mbInformation, MB_YESNO) = IDYES then begin
          SkipExitPrompt := True;
          WizardForm.Close;
        end else begin
          // 用户选择继续全新安装，直接放行到协议与目录选择页
          Result := True;
        end;
      end;
    end;
  end else if (CurPageID = wpSelectDir) and (not WizardSilent) then begin
    targetDir := RemoveBackslashUnlessRoot(WizardDirValue);
    if FileExists(targetDir + '\uulite.exe') then begin
      if MsgBox('检测到所选文件夹中已存在 UU Lite 程序文件：' + #13#10 +
                targetDir + #13#10#13#10 +
                '是否直接覆盖安装到此目录？（您的原有房间与服务器配置将默认保留）',
                mbConfirmation, MB_YESNO) <> IDYES then
        Result := False;
    end else if DirHasAnyFiles(targetDir) then begin
      if MsgBox('所选文件夹已存在其他文件：' + #13#10 +
                targetDir + #13#10#13#10 +
                '是否仍要将 UU Lite 远程安装到此目录？（建议单独新建或使用 UULite 子目录）',
                mbConfirmation, MB_YESNO) <> IDYES then
        Result := False;
    end;
  end;
end;

function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo,
  MemoComponentsInfo, MemoGroupInfo, MemoTasksInfo: String): String;
var
  modeText, curDir: String;
begin
  curDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  if PrevInstallDir = '' then begin
    modeText := CustomMessage('ReadyModeFresh');
  end else if CompareText(PrevInstallDir, curDir) <> 0 then begin
    modeText := FmtMessage(CustomMessage('ReadyModeMigrate'), [PrevInstallDir, curDir]);
  end else if WizardIsTaskSelected('resetconfig') then begin
    modeText := CustomMessage('ReadyModeOverwriteReset');
  end else begin
    modeText := CustomMessage('ReadyModeOverwrite');
  end;

  Result := CustomMessage('ReadyModeLabel') + NewLine + Space + modeText + NewLine + NewLine;
  if MemoDirInfo <> '' then
    Result := Result + MemoDirInfo + NewLine + NewLine;
  if MemoTasksInfo <> '' then
    Result := Result + MemoTasksInfo;
end;

function GenRandomSecret(): String;
var
  HexChars: String;
  i: Integer;
begin
  HexChars := '0123456789abcdef';
  Result := '';
  for i := 1 to 16 do
    Result := Result + HexChars[Random(16) + 1];
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  cfgDir, dlDir, cfgPath, binPath, startMode: String;
  cfgServer, cfgRoom, cfgSecret: String;
  lines: TArrayOfString;
  rc: Integer;
begin
  if CurStep <> ssPostInstall then Exit;

  // Stage the signed INF only. The authenticated capture pipeline owns the temporary device.
  DeleteFile(ExpandConstant('{app}\headless.enabled'));
  if WizardIsTaskSelected('headless') then begin
    if Exec(ExpandConstant('{sys}\pnputil.exe'),
        '/add-driver "' + ExpandConstant('{tmp}\UULiteVDD\MttVDD.inf') + '"',
        '', SW_HIDE, ewWaitUntilTerminated, rc) and ((rc = 0) or (rc = 3010)) then begin
      if not SaveStringToFile(ExpandConstant('{app}\headless.enabled'), 'MttVDD', False) then
        SuppressibleMsgBox('无屏主机支持未能启用，请使用管理员权限重新安装。', mbError, MB_OK, IDOK);
      if rc = 3010 then
        SuppressibleMsgBox('虚拟显示驱动需要重启系统后生效。', mbInformation, MB_OK, IDOK);
    end else begin
      Log('Virtual display driver staging failed, code ' + IntToStr(rc));
      SuppressibleMsgBox('虚拟显示驱动预装失败，错误码 ' + IntToStr(rc) + '。普通远控仍可使用。', mbError, MB_OK, IDOK);
    end;
  end;

  EnsureWebView2();

  // 若用户取消勾选“开机自启”，主动清理历史遗留的自启注册表项，并将后台服务设为按需手动启动（开机零常驻）
  if WizardIsTaskSelected('autostart') then begin
    startMode := 'auto';
  end else begin
    startMode := 'demand';
    RegDeleteValue(HKLM, RUN_KEY, 'UULite');
    RegDeleteValue(HKLM64, RUN_KEY, 'UULite');
    RegDeleteValue(HKCU, RUN_KEY, 'UULite');
  end;

  WizardForm.StatusLabel.Caption := '正在初始化配置与安全目录权限...';
  cfgDir := ExpandConstant('{commonappdata}\UULite');
  dlDir := cfgDir + '\Download';
  ForceDirectories(cfgDir);
  ForceDirectories(dlDir);

  // 使用与系统语言无关的内置 SID 收紧 ProgramData\UULite ACL（SYSTEM/Administrators 完全控制，Users 只读；Download 可写）。
  Exec('icacls.exe', '"' + cfgDir + '" /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*S-1-5-32-545:(OI)(CI)RX"', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Log('icacls cfgDir -> exit ' + IntToStr(rc));
  Exec('icacls.exe', '"' + dlDir + '" /grant:r "*S-1-5-32-545:(OI)(CI)M"', '', SW_HIDE, ewWaitUntilTerminated, rc);

  cfgPath := cfgDir + '\config.json';
  if WizardIsTaskSelected('resetconfig') and FileExists(cfgPath) then begin
    DeleteFile(cfgPath + '.bak');
    RenameFile(cfgPath, cfgPath + '.bak');
    Log('backed up & reset existing config.json per user selection');
  end;

  if not FileExists(cfgPath) then begin
    // 允许通过命令行 /SERVER= /ROOM= /SECRET= 覆盖默认配置（便于开源通用版批量静默部署）。
    cfgServer := ExpandConstant('{param:SERVER|{#UU_SERVER}}');
    cfgRoom   := ExpandConstant('{param:ROOM|{#UU_ROOM}}');
    cfgSecret := ExpandConstant('{param:SECRET|{#UU_SECRET}}');
    if cfgRoom = '' then cfgRoom := 'local';
    // 公开通用版未提供密钥时生成本机随机 16 位密钥，防止公网/公共 Wi-Fi 无密暴露。
    if cfgSecret = '' then cfgSecret := GenRandomSecret();

    SetArrayLength(lines, 9);
    lines[0] := '{';
    lines[1] := '  "server": "' + JsonEscape(cfgServer) + '",';
    lines[2] := '  "room": "' + JsonEscape(cfgRoom) + '",';
    lines[3] := '  "secret": "' + JsonEscape(cfgSecret) + '",';
    lines[4] := '  "hostname": "' + JsonEscape(GetComputerNameString) + '",';
    lines[5] := '  "quic_port": 48200,';
    lines[6] := '  "http_addr": "127.0.0.1:8790",';
    lines[7] := '  "shared_dir": "' + JsonEscape(dlDir) + '"';
    lines[8] := '}';
    if not SaveStringsToUTF8FileWithoutBOM(cfgPath, lines, False) then
      RaiseException('Failed to write UTF-8 config.json at ' + cfgPath);
  end;

  // 归一化/迁移已有 v2 配置（去 BOM、补齐 quic_port/shared_dir，同时保留已有房间/密钥；若勾选无人值守则写入 allow_bg_control=true）。
  if WizardIsTaskSelected('allowbg') then
    Exec(ExpandConstant('{app}\uulite.exe'), '--init-config --allow-bg-control --config "' + cfgPath + '"', '', SW_HIDE, ewWaitUntilTerminated, rc)
  else
  Exec(ExpandConstant('{app}\uulite.exe'), '--init-config --config "' + cfgPath + '"', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Log('uulite --init-config -> exit ' + IntToStr(rc));

  WizardForm.StatusLabel.Caption := '正在配置 Windows 防火墙规则...';
  // 若覆盖升级更改了安装目录，先清理旧路径防火墙规则与旧目录程序文件，再写入新路径规则
  if (PrevInstallDir <> '') and (CompareText(PrevInstallDir, ExpandConstant('{app}')) <> 0) then begin
    Exec(ExpandConstant('{app}\uulite.exe'), '--fwsetup --remove --dir "' + PrevInstallDir + '"', '', SW_HIDE, ewWaitUntilTerminated, rc);
    DeleteFile(PrevInstallDir + '\uulite.exe');
    DeleteFile(PrevInstallDir + '\WebView2Loader.dll');
    DeleteFile(PrevInstallDir + '\easytier-core.exe');
    DeleteFile(PrevInstallDir + '\easytier-cli.exe');
    DeleteFile(PrevInstallDir + '\Packet.dll');
    DeleteFile(PrevInstallDir + '\wintun.dll');
    DeleteFile(PrevInstallDir + '\unins000.exe');
    DeleteFile(PrevInstallDir + '\unins000.dat');
    RemoveDir(PrevInstallDir);
  end;
  Exec(ExpandConstant('{app}\uulite.exe'), '--fwsetup --dir "' + ExpandConstant('{app}') + '"', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Log('uulite --fwsetup -> exit ' + IntToStr(rc));

  WizardForm.StatusLabel.Caption := '正在注册并启动本地后台服务...';
  binPath := '\"' + ExpandConstant('{app}\uulite.exe') + '\" -service UULiteService -config \"' + cfgPath + '\"';
  Exec('cmd.exe', '/c sc qc UULiteService >nul 2>&1', '', SW_HIDE, ewWaitUntilTerminated, rc);
  if rc = 0 then begin
    Exec('cmd.exe', '/c sc config UULiteService binPath= "' + binPath + '" start= ' + startMode, '', SW_HIDE, ewWaitUntilTerminated, rc);
    if rc <> 0 then RaiseException('sc config UULiteService failed (exit ' + IntToStr(rc) + ')');
  end else begin
    Exec('cmd.exe', '/c sc create UULiteService binPath= "' + binPath + '" start= ' + startMode, '', SW_HIDE, ewWaitUntilTerminated, rc);
    if rc <> 0 then RaiseException('sc create UULiteService failed (exit ' + IntToStr(rc) + ')');
  end;
  Exec('cmd.exe', '/c sc description UULiteService "UU Lite 远程桌面后台服务"', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Exec('cmd.exe', '/c sc failure UULiteService reset= 86400 actions= restart/3000/restart/5000/restart/10000', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Exec('cmd.exe', '/c sc sdset UULiteService "' + SVC_SDDL + '"', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Log('sc sdset UULiteService -> exit ' + IntToStr(rc));

  Exec('cmd.exe', '/c sc start UULiteService', '', SW_HIDE, ewWaitUntilTerminated, rc);
  if (rc <> 0) and (rc <> 1056) then
    RaiseException('sc start UULiteService failed (exit ' + IntToStr(rc) + ')');

  WizardForm.StatusLabel.Caption := '正在等待后台服务就绪...';
  Exec(ExpandConstant('{app}\uulite.exe'), '--wait-service --config "' + cfgPath + '"', '', SW_HIDE, ewWaitUntilTerminated, rc);
  Log('uulite --wait-service -> exit ' + IntToStr(rc));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then begin
    RegDeleteValue(HKLM, RUN_KEY, 'UULite');
    RegDeleteValue(HKLM64, RUN_KEY, 'UULite');
    RegDeleteValue(HKCU, RUN_KEY, 'UULite');
  end;
end;
