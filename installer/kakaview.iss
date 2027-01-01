; KakaView Windows Installer (Inno Setup 6)
; Build via scripts/package-installer.ps1 (produces dist/KakaView-Setup-<version>.exe)

#ifndef MyAppVersion
  #define MyAppVersion "1.0.5"
#endif
#ifndef StageDir
  #define StageDir "..\dist\KakaView"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

#define MyAppName "KakaView"
#define MyAppPublisher "KK Studio"
#define MyAppExeName "kakaview.exe"
#define MyAppId "{{7F3B1C2D-9A4E-4B8D-8E6A-2C5D9F1A3B4C}"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL=https://github.com/kkya11/KakaView
DefaultDirName={localappdata}\Programs\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=KakaView-Setup-{#MyAppVersion}
SetupIconFile={#StageDir}\..\..\assets\kakaview-logo.ico
UninstallDisplayIcon={app}\{#MyAppExeName},0
UninstallDisplayName={#MyAppName}
Compression=lzma2/ultra64
SolidCompression=yes
LZMAUseSeparateProcess=yes
WizardStyle=modern
WizardSizePercent=110
CloseApplications=yes
RestartApplications=yes
ChangesAssociations=yes
LicenseFile={#StageDir}\LICENSE
InfoBeforeFile=
InfoAfterFile=
DisableWelcomePage=no
VersionInfoCompany={#MyAppPublisher}
VersionInfoDescription={#MyAppName} 安装程序
VersionInfoVersion={#MyAppVersion}

[Languages]
Name: "chinesesimplified"; MessagesFile: "languages\ChineseSimplified.isl"

[CustomMessages]
chinesesimplified.NameAndVersion={#MyAppName} 版本 {#MyAppVersion}
TaskAssoc=注册文件“打开方式”与右键“用 KakaView 查看”菜单（不修改系统默认看图软件）
TaskThumbnail=启用资源管理器缩略图（PSD/PSB/AI/PDF/EPS/SVG/TIFF，需要管理员授权）
TaskDesktopIcon=在桌面创建快捷方式
UninstallDeleteData=是否同时删除 KakaView 的个人设置、收藏与缩略图缓存？%n%n选择“是”将彻底清理所有配置和缓存文件；选择“否”仅卸载程序并保留个人配置，方便以后重装继续使用。
PostInstallHint=提示：如需按格式选择打开方式或将 KakaView 设为默认看图软件，请打开程序后点击右上角「…」→「文件关联与打开方式」，在 Windows 设置中确认即可。

[Tasks]
Name: "assoc"; Description: "{cm:TaskAssoc}"; GroupDescription: "文件关联："; Flags: checkedonce
Name: "thumbnail"; Description: "{cm:TaskThumbnail}"; GroupDescription: "文件关联："; Flags: checkedonce
Name: "desktopicon"; Description: "{cm:TaskDesktopIcon}"; GroupDescription: "快捷方式："; Flags: checkedonce

[Files]
Source: "{#StageDir}\kakaview.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#StageDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#StageDir}\使用说明.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
; Do NOT stage install/uninstall-KakaView.bat in Inno installs:
; they call `kakaview.exe --install/--uninstall` (portable mode) which conflicts with Inno's uninstaller.

[UninstallDelete]
; 清理覆盖安装时改名留下的旧组件与目录（静默卸载也会执行，不依赖 usPostUninstall 的 DelTree）
Type: files; Name: "{app}\assets\*.old*"
Type: files; Name: "{app}\assets\gs\bin\*.old*"
Type: filesandordirs; Name: "{app}\assets"
Type: filesandordirs; Name: "{app}\licenses"

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{group}\卸载 {#MyAppName}"; Filename: "{uninstallexe}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"; IconFilename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
; Offer to launch after install; shortcut working directory set via postinstall step below if needed.
Filename: "{app}\{#MyAppExeName}"; Description: "立即启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent

[Code]
var
  ThumbResultCode: Integer;

const
  UninstallRegKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\KakaView';
  ThumbClsid = '{D22D8B07-064F-463A-B34D-D2E60CAB1132}';
  ThumbShellExGuid = '{E357FCCD-A995-4576-B01F-234630154E96}';
  ThumbBackupKey = 'Software\KakaView\ThumbHandlerBackup';

function ProgIdsList(): TArrayOfString;
begin
  SetArrayLength(Result, 33);
  Result[0] := 'KakaView.AI';
  Result[1] := 'KakaView.ARW';
  Result[2] := 'KakaView.AVIF';
  Result[3] := 'KakaView.BMP';
  Result[4] := 'KakaView.CR2';
  Result[5] := 'KakaView.CR3';
  Result[6] := 'KakaView.DDS';
  Result[7] := 'KakaView.DNG';
  Result[8] := 'KakaView.EPS';
  Result[9] := 'KakaView.EXR';
  Result[10] := 'KakaView.GIF';
  Result[11] := 'KakaView.HDR';
  Result[12] := 'KakaView.HEIC';
  Result[13] := 'KakaView.HEIF';
  Result[14] := 'KakaView.ICO';
  Result[15] := 'KakaView.JPG';
  Result[16] := 'KakaView.NEF';
  Result[17] := 'KakaView.NRW';
  Result[18] := 'KakaView.ORF';
  Result[19] := 'KakaView.PDF';
  Result[20] := 'KakaView.PEF';
  Result[21] := 'KakaView.PNG';
  Result[22] := 'KakaView.PNM';
  Result[23] := 'KakaView.PSB';
  Result[24] := 'KakaView.PSD';
  Result[25] := 'KakaView.QOI';
  Result[26] := 'KakaView.RAF';
  Result[27] := 'KakaView.RW2';
  Result[28] := 'KakaView.SRW';
  Result[29] := 'KakaView.SVG';
  Result[30] := 'KakaView.TGA';
  Result[31] := 'KakaView.TIFF';
  Result[32] := 'KakaView.WEBP';
end;

function AllExtsList(): TArrayOfString;
begin
  SetArrayLength(Result, 37);
  Result[0] := 'png';  Result[1] := 'jpg';   Result[2] := 'jpeg';  Result[3] := 'bmp';
  Result[4] := 'gif';  Result[5] := 'webp';  Result[6] := 'tif';   Result[7] := 'tiff';
  Result[8] := 'ico';  Result[9] := 'tga';   Result[10] := 'dds';  Result[11] := 'qoi';
  Result[12] := 'hdr'; Result[13] := 'exr';  Result[14] := 'pbm';  Result[15] := 'pgm';
  Result[16] := 'ppm'; Result[17] := 'psd';  Result[18] := 'psb';  Result[19] := 'pdf';
  Result[20] := 'ai';  Result[21] := 'eps';  Result[22] := 'svg';  Result[23] := 'cr2';
  Result[24] := 'cr3'; Result[25] := 'nef';  Result[26] := 'nrw';  Result[27] := 'arw';
  Result[28] := 'dng'; Result[29] := 'orf';  Result[30] := 'rw2';  Result[31] := 'raf';
  Result[32] := 'pef'; Result[33] := 'srw';  Result[34] := 'heic'; Result[35] := 'heif';
  Result[36] := 'avif';
end;

procedure CleanThumbnailRoot(RootKey: Integer; BackupInRoot: Boolean);
var
  I: Integer;
  Ext, ExPath, Backup: String;
  Hive: Integer;
begin
  Hive := RootKey;
  for I := 0 to 7 do
  begin
    if I = 0 then Ext := 'psd'
    else if I = 1 then Ext := 'psb'
    else if I = 2 then Ext := 'ai'
    else if I = 3 then Ext := 'pdf'
    else if I = 4 then Ext := 'eps'
    else if I = 5 then Ext := 'svg'
    else if I = 6 then Ext := 'tif'
    else Ext := 'tiff';
    ExPath := 'Software\Classes\.' + Ext + '\ShellEx\' + ThumbShellExGuid;
    if RegQueryStringValue(Hive, ExPath, '', Backup) and (CompareText(Backup, ThumbClsid) = 0) then
    begin
      if BackupInRoot and RegQueryStringValue(Hive, ThumbBackupKey, '.' + Ext, Backup) and (Backup <> '') then
        RegWriteStringValue(Hive, ExPath, '', Backup)
      else
        RegDeleteValue(Hive, ExPath, '');
    end;
  end;
  if BackupInRoot then
  begin
    RegDeleteKeyIncludingSubkeys(Hive, ThumbBackupKey);
    { Software\KakaView 是我们的专用父键（只放 ThumbHandlerBackup），删空后一并移除 }
    RegDeleteKeyIncludingSubkeys(Hive, 'Software\KakaView');
  end;
  RegDeleteKeyIncludingSubkeys(Hive, 'Software\Classes\CLSID\' + ThumbClsid);
end;

procedure CleanThumbnailHandler();
begin
  { 新版把 CLSID/ShellEx 与备份写在 HKLM；旧版写在 HKCU。 }
  if IsAdmin then
    CleanThumbnailRoot(HKLM, True)
  else if not UninstallSilent() then
    ShellExec('runas', ExpandConstant('{app}\kakaview.exe'), '--unregister-thumb', '', SW_HIDE, ewWaitUntilTerminated, ThumbResultCode)
  else
    CleanThumbnailRoot(HKLM, True);
  CleanThumbnailRoot(HKCU, False);
  if IsAdmin then
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\CLSID\' + ThumbClsid);
end;

procedure SHChangeNotify(wEventId: Integer; uFlags: Cardinal; dwItem1: Integer; dwItem2: Integer);
  external 'SHChangeNotify@shell32.dll stdcall';

procedure NotifyAssocChanged();
begin
  { SHCNE_ASSOCCHANGED = $08000000, SHCNF_IDLIST = $0000 }
  SHChangeNotify($08000000, $0000, 0, 0);
end;

procedure KillRunningKakaView();
var
  ResultCode: Integer;
  PsCmd, AppDir, EscDir: String;
begin
  { 只结束安装目录下的 kakaview.exe，避免误杀其它目录里独立运行或开发调试中的同名进程。
    若目录含单引号，在 PowerShell 字符串里双写单引号转义。 }
  AppDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}')) + '\';
  EscDir := AppDir;
  StringChangeEx(EscDir, '''', '''''', True);
  AppDir := EscDir;
  PsCmd := '$p = ''' + AppDir + '''; ' +
    'Get-CimInstance Win32_Process -Filter "Name=''kakaview.exe''" -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($p, [System.StringComparison]::OrdinalIgnoreCase) } | ' +
    'ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }';
  Exec('powershell.exe', '-NoProfile -WindowStyle Hidden -Command "' + PsCmd + '"', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(400);
end;

procedure CleanAssociations();
var
  ProgIds, Exts, ValueNames: TArrayOfString;
  I, J: Integer;
  CtxKey, ProgKey, OpenWithPath: String;
begin
  ProgIds := ProgIdsList();
  Exts := AllExtsList();

  { Context menu keys written by register_context_menu / startup }
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\*\shell\KakaView');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\shell\KakaView');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Folder\shell\KakaView');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\Background\shell\KakaView');

  { Remove our ProgIDs (all start with KakaView., never touch other apps' ProgIDs) }
  for I := 0 to GetArrayLength(ProgIds) - 1 do
  begin
    if ProgIds[I] = '' then Continue;
    ProgKey := 'Software\Classes\' + ProgIds[I];
    if Copy(ProgIds[I], 1, 9) = 'KakaView.' then
      RegDeleteKeyIncludingSubkeys(HKCU, ProgKey);
  end;

  { OpenWithProgids values: delete every KakaView.* entry for supported extensions }
  for I := 0 to GetArrayLength(Exts) - 1 do
  begin
    if Exts[I] = '' then Continue;
    OpenWithPath := 'Software\Classes\.' + Exts[I] + '\OpenWithProgids';
    if RegGetValueNames(HKCU, OpenWithPath, ValueNames) then
    begin
      for J := 0 to GetArrayLength(ValueNames) - 1 do
      begin
        if CompareText(Copy(ValueNames[J], 1, 9), 'KakaView.') = 0 then
          RegDeleteValue(HKCU, OpenWithPath, ValueNames[J]);
      end;
    end;
  end;

  { Applications\kakaview.exe + App Paths + RegisteredApplications }
  CleanThumbnailHandler();

  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Applications\kakaview.exe');
  RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Microsoft\Windows\CurrentVersion\App Paths\kakaview.exe');
  RegDeleteValue(HKCU, 'Software\RegisteredApplications', 'kakaview.exe');
  RegDeleteValue(HKCU, 'Software\RegisteredApplications', 'kakaview');

  { Legacy uninstall key written by portable --install (in case an old portable install is being upgraded) }
  if RegKeyExists(HKCU, UninstallRegKey) then
  begin
    if RegQueryStringValue(HKCU, UninstallRegKey, 'UninstallString', CtxKey) then
    begin
      if Pos(Lowercase('kakaview.exe'), Lowercase(CtxKey)) <> 0 then
        RegDeleteKeyIncludingSubkeys(HKCU, UninstallRegKey);
    end;
  end;

  NotifyAssocChanged();
end;

function ValidateInstallDir(Dir: String): Boolean;
var
  WinDir: String;
begin
  Result := False;
  Dir := Trim(Dir);
  Dir := RemoveBackslashUnlessRoot(Dir);
  if (Dir = '') or (Pos('..', Dir) > 0) then
  begin
    MsgBox('请输入有效的安装目录（不能包含 .. ）。', mbError, MB_OK);
    Exit;
  end;
  if (Length(Dir) <= 3) and (Copy(Dir, 2, 1) = ':') then
  begin
    MsgBox('不能安装到磁盘根目录，请选择一个文件夹（例如 D:\Apps\KakaView）。', mbError, MB_OK);
    Exit;
  end;
  WinDir := ExpandConstant('{win}');
  if CompareText(Copy(Dir, 1, Length(WinDir)), WinDir) = 0 then
  begin
    MsgBox('不能安装到 Windows 系统目录。', mbError, MB_OK);
    Exit;
  end;
  Result := True;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if CurPageID = wpSelectDir then
  begin
    Result := ValidateInstallDir(WizardDirValue());
  end;
end;

type
  TMovedDll = record
    Target: String;
    Aside: String;
  end;
var
  MovedAsideDlls: TArrayOfString;
  MovedAsides: TArrayOfString;

procedure RecordMovedDll(const Target, Aside: String);
var
  N: Integer;
begin
  N := GetArrayLength(MovedAsideDlls);
  SetArrayLength(MovedAsideDlls, N + 1);
  SetArrayLength(MovedAsides, N + 1);
  MovedAsideDlls[N] := Target;
  MovedAsides[N] := Aside;
end;

procedure MoveAsideOneLockedDll(const Target: String);
var
  Aside: String;
  Suffix: Integer;
begin
  if not FileExists(Target) then
    Exit;
  { 若旧的 .old 仍被别的进程锁着删不掉，依次尝试 .old1 / .old2 ... }
  Aside := Target + '.old';
  DeleteFile(Aside);
  Suffix := 1;
  while FileExists(Aside) and (Suffix <= 20) do
  begin
    Aside := Target + '.old' + IntToStr(Suffix);
    Suffix := Suffix + 1;
  end;
  if FileExists(Aside) then
    Exit;
  if RenameFile(Target, Aside) then
    RecordMovedDll(Target, Aside);
end;

procedure MoveAsideLockedDlls();
begin
  { 资源管理器的缩略图宿主进程（dllhost）可能仍加载着 pdfium.dll / kakaview_thumb.dll。
    Windows 允许重命名已加载的 DLL 但不允许覆盖写入：先改名为 .old 让位，保证新文件写入成功。
    必须在 PrepareToInstall（Inno 检查文件占用之前）执行，否则 Inno 会先因 DLL 被占用弹出
    「无法自动关闭程序」提示。 }
  MoveAsideOneLockedDll(ExpandConstant('{app}\assets\pdfium.dll'));
  MoveAsideOneLockedDll(ExpandConstant('{app}\assets\kakaview_thumb.dll'));
end;

procedure ClearMovedDlls();
begin
  SetArrayLength(MovedAsideDlls, 0);
  SetArrayLength(MovedAsides, 0);
end;

procedure RestoreMovedAsideDlls();
var
  I: Integer;
  Target, Aside: String;
begin
  for I := 0 to GetArrayLength(MovedAsideDlls) - 1 do
  begin
    Target := MovedAsideDlls[I];
    Aside := MovedAsides[I];
    if not FileExists(Aside) then
      Continue;
    if FileExists(Target) then
      { 新 DLL 已写入（例如安装中途失败退出）：直接丢弃备份 }
      DeleteFile(Aside)
    else
      { 尚未写入新文件（用户取消或提前退出）：恢复原 DLL，避免缩略图失效 }
      RenameFile(Aside, Target);
  end;
  ClearMovedDlls();
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  KillRunningKakaView();
  MoveAsideLockedDlls();
end;

procedure DeinitializeSetup();
begin
  { 若安装未进入文件写入阶段就被取消，MovedAsideDlls 仍非空，把改名的 DLL 还原 }
  RestoreMovedAsideDlls();
end;

function ThumbnailPointsToAppDir(): Boolean;
var
  Inproc, Expected: String;
begin
  Expected := ExpandConstant('{app}\assets\kakaview_thumb.dll');
  Result := RegQueryStringValue(HKLM, 'Software\Classes\CLSID\' + ThumbClsid + '\InprocServer32', '', Inproc)
    and (CompareText(Inproc, Expected) = 0);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ResultCode: Integer;
  ExePath: String;
begin
  if CurStep = ssPostInstall then
  begin
    ExePath := ExpandConstant('{app}\kakaview.exe');
    if WizardIsTaskSelected('assoc') then
    begin
      Exec(ExePath, '--register-default --no-thumb', ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode);
    end;
    if WizardIsTaskSelected('thumbnail') and not ThumbnailPointsToAppDir() then
    begin
      { 覆盖更新且缩略图已指向当前安装目录时跳过注册，避免每次更新都弹一次 UAC 管理员授权框。
        只有尚未启用缩略图，或注册路径还指向别处（例如换了安装目录）时才请求管理员授权。 }
      if IsAdmin then
        Exec(ExePath, '--register-thumb', '', SW_HIDE, ewWaitUntilTerminated, ResultCode)
      else
        ShellExec('runas', ExePath, '--register-thumb', '', SW_HIDE, ewWaitUntilTerminated, ThumbResultCode);
    end;
    { Remove leftover portable bat helpers from older installs so users don't accidentally run portable uninstaller.
      Also drop any portable uninstall entry left behind by an earlier `kakaview.exe --install`. }
    DeleteFile(ExpandConstant('{app}\install-KakaView.bat'));
    DeleteFile(ExpandConstant('{app}\uninstall-KakaView.bat'));
    if RegKeyExists(HKCU, UninstallRegKey) then
    begin
      if RegQueryStringValue(HKCU, UninstallRegKey, 'UninstallString', ExePath) then
      begin
        if (Pos('kakaview.exe', Lowercase(ExePath)) <> 0) and (Pos('--uninstall', Lowercase(ExePath)) <> 0) then
          RegDeleteKeyIncludingSubkeys(HKCU, UninstallRegKey);
      end;
    end;

    { Register our uninstall entry inside the portable Uninstall\KakaView key too? No:
      --register-default never touches Uninstall keys. Keep Inno's own AppId uninstall entry authoritative. }
  end;
end;

function InitializeUninstall(): Boolean;
begin
  Result := True;
  KillRunningKakaView();
  MoveAsideLockedDlls();
end;

procedure DeinitializeUninstall();
begin
  RestoreMovedAsideDlls();
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  AppDir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    { Stop any running instances first so associations are not re-registered on exit }
    KillRunningKakaView();
    CleanAssociations();
  end
  else if CurUninstallStep = usPostUninstall then
  begin
    { 按需下载的 Ghostscript 位于用户目录，无论是否保留个人设置都清理（仅删 runtime\gs 子目录） }
    DelTree(ExpandConstant('{localappdata}\KakaView\runtime\gs'), True, True, True);
    RemoveDir(ExpandConstant('{localappdata}\KakaView\runtime'));
    if UninstallSilent() then
      Exit;
    AppDir := ExpandConstant('{app}');
    if DirExists(AppDir) then
    begin
      { Remove known leftover runtime directories (assets\gs etc.) }
      DelTree(AppDir + '\assets', True, True, True);
      DelTree(AppDir + '\licenses', True, True, True);
      RemoveDir(AppDir);
    end;
    if MsgBox(ExpandConstant('{cm:UninstallDeleteData}'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
    begin
      DelTree(ExpandConstant('{userappdata}\KakaView'), True, True, True);
      DelTree(ExpandConstant('{localappdata}\KakaView'), True, True, True);
    end;
  end;
end;
