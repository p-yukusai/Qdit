; Inno Setup script for the Qdit Windows installer.
;
; Build it from the repository root (the release scripts do this for you):
;   scripts\build.bat -Installer
; or directly:
;   ISCC /DAppVersion=0.1.0 packaging\windows\qdit.iss
;
; qdit.exe is self-contained: FFmpeg, FFprobe and FFplay are embedded in the
; executable (build.rs, assets\ffmpeg\windows) and unpacked into the user cache
; on first run, so there is nothing else to ship.

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#ifndef SourceExe
  #define SourceExe "..\..\target\release\qdit.exe"
#endif

#ifndef SourceDir
  #define SourceDir "..\..\dist"
#endif

#define AppName "Qdit"
#define AppExe "qdit.exe"
#define AppPublisher "Qdit"
#define AppUrl "https://github.com/qdit-editor/qdit"

[Setup]
; Keep this AppId stable: it is how Windows recognises upgrades of Qdit.
AppId={{B7C4E3F1-2B7A-4B6E-9F0D-5A1C2D3E4F50}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}
AppUpdatesURL={#AppUrl}
AppComments=Multi-track video editor with hardware-accelerated FFmpeg
VersionInfoVersion={#AppVersion}
VersionInfoCompany={#AppPublisher}
VersionInfoDescription={#AppName} multi-track video editor
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#AppVersion}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
OutputDir={#SourceDir}
OutputBaseFilename=Qdit-{#AppVersion}-setup-x64
SetupIconFile=..\..\assets\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
#if VER >= EncodeVer(6,3,0)
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#else
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
#endif
MinVersion=10.0
; Administrators get a machine-wide install; anyone else can pick a per-user
; install from the dialog or force one with /CURRENTUSER.
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog commandline
CloseApplications=yes
RestartApplications=no
AllowNoIcons=yes
SetupLogging=yes
ChangesAssociations=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "{#AppExe}"; Flags: ignoreversion
; FFmpeg is embedded in the executable; this is its licence, shipped alongside.
Source: "..\..\assets\ffmpeg\LICENSE.txt"; DestDir: "{app}"; DestName: "FFMPEG-LICENSE.txt"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; DestName: "THIRD-PARTY-LICENSES.txt"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"; Comment: "Multi-track video editor"
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; The launcher only writes to the user cache, which is shared between installs
; and versions, so it is deliberately left alone on uninstall.
Name: "{app}"; Type: dirifempty
