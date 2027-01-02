; Installer of this fork. It has the same identity as the original Audiobookshelf for Windows, so Windows installs it as an update of that:
; same folder, same data folder, same port and settings.
;
;   ISCC.exe /DVersion=2.40.0 installer.iss

#ifndef Version
  #error The version is missing. Use /DVersion=2.40.0
#endif
#ifndef Programs
  #define Programs "..\rust\target\release"
#endif

[Setup]
AppId={{398D8732-4648-4C71-A30C-C0688D46BB13}
AppName=Audiobookshelf
AppVersion=v{#Version}
AppVerName=Audiobookshelf v{#Version}
AppPublisher=BestYohman (fork of Audiobookshelf)
AppPublisherURL=https://github.com/BestYohman/audiobookshelf
AppSupportURL=https://github.com/BestYohman/audiobookshelf
AppUpdatesURL=https://github.com/BestYohman/audiobookshelf/releases
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Audiobookshelf
DisableProgramGroupPage=yes
; Only for the user who is signed in, like the original
PrivilegesRequired=lowest
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=output
OutputBaseFilename=AudiobookshelfInstaller.v{#Version}
SetupIconFile=..\rust\tray\app.ico
UninstallDisplayIcon={app}\AudiobookshelfTray.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; The program is closed below, so that the server can finish its work
CloseApplications=no
SetupLogging=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[InstallDelete]
; What versions before 2.40.0 had in this folder
Type: files; Name: "{app}\*.dll"; Check: HasOldTrayProgram
Type: files; Name: "{app}\libnusqlite3.dll*"
Type: files; Name: "{app}\*.pdb"; Check: HasOldTrayProgram
Type: files; Name: "{app}\*.config"; Check: HasOldTrayProgram
Type: filesandordirs; Name: "{app}\Resources"; Check: HasOldTrayProgram
Type: filesandordirs; Name: "{app}\client-react"

[Files]
Source: "{#Programs}\AudiobookshelfTray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\audiobookshelf.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Audiobookshelf"; Filename: "{app}\AudiobookshelfTray.exe"
Name: "{autodesktop}\Audiobookshelf"; Filename: "{app}\AudiobookshelfTray.exe"; Tasks: desktopicon

[Registry]
; The data folder stays known after uninstalling, for the case that somebody installs again
Root: HKCU; Subkey: "Software\Audiobookshelf"; ValueType: string; ValueName: "DataDir"; ValueData: "{code:GetDataFolder}"
Root: HKCU; Subkey: "Software\Audiobookshelf"; ValueType: string; ValueName: "InstallDir"; ValueData: "{app}"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Audiobookshelf"; ValueType: string; ValueName: "AppVersion"; ValueData: "v{#Version}"; Flags: uninsdeletevalue
; Tells later installers that the database was already saved before the first change to this fork
Root: HKCU; Subkey: "Software\Audiobookshelf"; ValueType: string; ValueName: "Fork"; ValueData: "BestYohman"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Audiobookshelf"; ValueType: none; ValueName: "BundledReactClient"; Flags: deletevalue
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Audiobookshelf"; Flags: dontcreatekey uninsdeletevalue

[Run]
Filename: "{app}\AudiobookshelfTray.exe"; Description: "{cm:LaunchProgram,Audiobookshelf}"; Flags: nowait postinstall

[UninstallDelete]
; The server loads these itself when they are missing
Type: files; Name: "{app}\ffmpeg.exe"
Type: files; Name: "{app}\ffprobe.exe"
Type: files; Name: "{app}\libnusqlite3.dll*"
Type: filesandordirs; Name: "{app}\client-react"
Type: dirifempty; Name: "{app}"

[Code]
const
  CloseMessage = $0010; // WM_CLOSE
  TrayTitle = 'AudiobookshelfTray';
  SettingsKey = 'Software\Audiobookshelf';

var
  DataPage: TInputDirWizardPage;

function KnownDataFolder(var Folder: String): Boolean;
begin
  Result := RegQueryStringValue(HKCU, SettingsKey, 'DataDir', Folder) and (Folder <> '');
end;

procedure InitializeWizard;
var
  Folder: String;
begin
  DataPage := CreateInputDirPage(wpSelectDir, 'Data folder', 'Where should Audiobookshelf keep its data?',
    'The database, covers and backups are kept here. Your books stay where they are.', False, '');
  DataPage.Add('');
  if KnownDataFolder(Folder) then
    DataPage.Values[0] := Folder
  else
    DataPage.Values[0] := ExpandConstant('{localappdata}\Audiobookshelf');
end;

function GetDataFolder(Param: String): String;
begin
  Result := DataPage.Values[0];
end;

// An update keeps the data folder that is in use
function ShouldSkipPage(PageID: Integer): Boolean;
var
  Folder: String;
begin
  Result := (PageID = DataPage.ID) and KnownDataFolder(Folder) and DirExists(Folder);
end;

function HasOldTrayProgram: Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\AudiobookshelfTray.exe.config'));
end;

function CanWriteTo(FileName: String): Boolean;
var
  Stream: TFileStream;
begin
  Result := True;
  if FileExists(FileName) then
  try
    Stream := TFileStream.Create(FileName, fmOpenReadWrite or fmShareExclusive);
    Stream.Free;
  except
    Result := False;
  end;
end;

// Asks the program to close and waits until the server is done. It can take a while if it writes a large book file.
function CloseProgram(Folder: String): Boolean;
var
  Window: HWND;
  Attempts: Integer;
begin
  Window := FindWindowByWindowName(TrayTitle);
  if Window <> 0 then
    PostMessage(Window, CloseMessage, 0, 0);
  Result := False;
  for Attempts := 1 to 260 do
  begin
    Result := CanWriteTo(Folder + '\audiobookshelf.exe') and CanWriteTo(Folder + '\AudiobookshelfTray.exe');
    if Result then
      Break;
    Sleep(500);
  end;
end;

function CopyBeside(Source, Target, Ending: String): Boolean;
begin
  Result := True;
  if FileExists(Source + Ending) then
    Result := CopyFile(Source + Ending, Target + Ending, False)
  else
    DeleteFile(Target + Ending);
end;

function SaveDatabase: Boolean;
var
  Source, Folder, Target, Fork: String;
begin
  Result := True;
  Source := AddBackslash(GetDataFolder('')) + 'config\absdatabase.sqlite';
  if not FileExists(Source) then
    Exit;
  Folder := AddBackslash(GetDataFolder('')) + 'update-backups';
  Target := Folder + '\absdatabase-before-last-update.sqlite';
  // The copy from before the first change to this fork is never overwritten
  if not RegQueryStringValue(HKCU, SettingsKey, 'Fork', Fork) then
    Target := Folder + '\absdatabase-original-' + GetDateTimeString('yyyymmdd-hhnnss', #0, #0) + '.sqlite';
  Result := ForceDirectories(Folder) and CopyFile(Source, Target, False);
  // Changes that are not in the main file yet, or that were cut off and have to be taken back
  Result := Result and CopyBeside(Source, Target, '-wal') and CopyBeside(Source, Target, '-journal');
  if Result then
    Log('Saved the database to ' + Target);
end;

// Nothing is installed when this returns a text
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not CloseProgram(ExpandConstant('{app}')) then
    Result := 'Audiobookshelf is still running. Exit it with its icon next to the clock, then run this again. Nothing was changed.'
  else if not SaveDatabase then
    Result := 'The database could not be copied to the folder "update-backups" in ' + GetDataFolder('') + '. Check if the drive has enough space. Nothing was changed.';
end;

function InitializeUninstall: Boolean;
begin
  Result := CloseProgram(ExpandConstant('{app}'));
  if not Result then
    SuppressibleMsgBox('Audiobookshelf is still running. Exit it with its icon next to the clock, then try again.', mbError, MB_OK, IDOK);
end;
