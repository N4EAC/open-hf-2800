; Inno Setup 6 script for open-hf-2800 (Windows x64, per-user install, no admin required)

#ifndef AppVersion
  #define AppVersion "0.5.0-beta.4"
#endif
#ifndef NumericVersion
  #define NumericVersion "0.5.0.1"
#endif
#ifndef StageDir
  #error "StageDir preprocessor define is required"
#endif
#ifndef OutputDir
  #error "OutputDir preprocessor define is required"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "open-hf-2800-" + AppVersion + "-windows-x64-setup"
#endif

[Setup]
AppId={{8E6B3B5F-2F46-4F1D-9A74-5C0D6B1D2800}
AppName=open-hf-2800
AppVersion={#AppVersion}
AppVerName=open-hf-2800 {#AppVersion}
VersionInfoVersion={#NumericVersion}
AppPublisher=NT7S (open-hf-2800, MIT)
AppPublisherURL=https://github.com/NT7S/open-hf-2800
AppSupportURL=https://github.com/NT7S/open-hf-2800
AppUpdatesURL=https://github.com/NT7S/open-hf-2800/releases
DefaultDirName={autopf}\open-hf-2800
DefaultGroupName=open-hf-2800
AllowNoIcons=yes
LicenseFile={#StageDir}\LICENSE
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
UninstallDisplayIcon={app}\ohf-gui.exe
#ifdef SetupIcon
SetupIconFile={#SetupIcon}
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[InstallDelete]
; Clean up legacy v0.4.x PyInstaller daemon files when upgrading in place to v0.5.0 native Rust.
Type: files; Name: "{app}\ohf-daemon.exe"
Type: filesandordirs; Name: "{app}\_internal"

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\open-hf-2800"; Filename: "{app}\ohf-gui.exe"; WorkingDir: "{app}"
Name: "{group}\open-hf-2800 Terminal UI (ohf-tui)"; Filename: "{app}\ohf-tui.exe"; Parameters: "--local"; WorkingDir: "{app}"
Name: "{group}\open-hf-2800 Command Prompt (CLI & Hamlib)"; Filename: "{cmd}"; Parameters: "/k set ""PATH={app};{app}\hamlib;%PATH%"" && echo open-hf-2800 CLI, TUI and Hamlib rigctld ready. Try: ohf-tui, ohf-modemd --list-audio, or rigctld -l"; WorkingDir: "{userdocs}"
Name: "{group}\Windows Setup Guide"; Filename: "{win}\notepad.exe"; Parameters: """{app}\WINDOWS.md"""; WorkingDir: "{app}"
Name: "{group}\Uninstall open-hf-2800"; Filename: "{uninstallexe}"
Name: "{autodesktop}\open-hf-2800"; Filename: "{app}\ohf-gui.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\ohf-gui.exe"; Description: "{cm:LaunchProgram,open-hf-2800}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\ohf-gui.exe"; Flags: nowait skipifnotsilent; Check: ShouldRelaunchAfterUpdate

[Code]
function ShouldRelaunchAfterUpdate: Boolean;
begin
  Result := ExpandConstant('{param:relaunch|0}') = '1';
end;
