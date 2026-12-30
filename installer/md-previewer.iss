#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif
#ifndef TargetArch
  #define TargetArch "x64"
#endif
#ifndef DllPath
  #define DllPath "..\target\release\md_previewer_handler.dll"
#endif

#if TargetArch == "arm64"
  #define InnoArch "arm64"
#else
  #define InnoArch "x64compatible"
#endif

#define AppName "MD Previewer"
#define AppPublisher "Michael Brewer"
#define AppURL "https://github.com/michaelbrewer/md-previewer-windows"
#define HandlerCLSID "{{E8B7A4F1-6C3D-4A92-9F5E-2B8C1D4E7A30}"
#define PrevhostAppID "{{6d2b5079-2f0b-48dd-ab7f-97cec514d30b}"
#define PreviewHandlerIID "{{8895b1c6-b41f-4c1c-a562-0d564250836f}"

[Setup]
AppId={{9F4C2D18-7B3E-4F12-A8D9-5E21C6B40F71}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}
DefaultDirName={localappdata}\MDPreviewer
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed={#InnoArch}
ArchitecturesInstallIn64BitMode={#InnoArch}
OutputDir=..\dist
OutputBaseFilename=MDPreviewer-{#AppVersion}-windows-{#TargetArch}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes
UninstallDisplayName={#AppName}
LicenseFile=..\LICENSE

[Files]
Source: "{#DllPath}"; DestDir: "{app}"; Flags: ignoreversion restartreplace uninsrestartdelete
Source: "..\assets\mermaid.min.js"; DestDir: "{app}\assets"; Flags: ignoreversion
Source: "..\assets\highlight.min.js"; DestDir: "{app}\assets"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD_PARTY_LICENSES.md"; DestDir: "{app}"; Flags: ignoreversion

[Registry]
; Per-user COM registration (no Administrator elevation required)
Root: HKCU; Subkey: "Software\Classes\CLSID\{#HandlerCLSID}"; ValueType: string; ValueName: ""; ValueData: "{#AppName}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\CLSID\{#HandlerCLSID}"; ValueType: string; ValueName: "DisplayName"; ValueData: "{#AppName}"
Root: HKCU; Subkey: "Software\Classes\CLSID\{#HandlerCLSID}"; ValueType: string; ValueName: "AppID"; ValueData: "{#PrevhostAppID}"
Root: HKCU; Subkey: "Software\Classes\CLSID\{#HandlerCLSID}\InprocServer32"; ValueType: string; ValueName: ""; ValueData: "{app}\md_previewer_handler.dll"
Root: HKCU; Subkey: "Software\Classes\CLSID\{#HandlerCLSID}\InprocServer32"; ValueType: string; ValueName: "ThreadingModel"; ValueData: "Apartment"

; Register in Explorer's PreviewHandlers list
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\PreviewHandlers"; ValueType: string; ValueName: "{#HandlerCLSID}"; ValueData: "{#AppName}"; Flags: uninsdeletevalue

; Bind Markdown file extensions to our Preview Handler without clobbering default open ProgId
Root: HKCU; Subkey: "Software\Classes\.md\shellex\{#PreviewHandlerIID}"; ValueType: string; ValueName: ""; ValueData: "{#HandlerCLSID}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\.markdown\shellex\{#PreviewHandlerIID}"; ValueType: string; ValueName: ""; ValueData: "{#HandlerCLSID}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\.mdown\shellex\{#PreviewHandlerIID}"; ValueType: string; ValueName: ""; ValueData: "{#HandlerCLSID}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\.mkd\shellex\{#PreviewHandlerIID}"; ValueType: string; ValueName: ""; ValueData: "{#HandlerCLSID}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\.mkdn\shellex\{#PreviewHandlerIID}"; ValueType: string; ValueName: ""; ValueData: "{#HandlerCLSID}"; Flags: uninsdeletekey

[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\..\LocalLow\MDPreviewer"
