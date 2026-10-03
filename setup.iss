; Inno Setup script for the RustASIO driver
; Official build (no dev info in the panel):
;   cargo build --release --no-default-features && ISCC setup.iss
; Output: installer\RustASIO-Setup.exe

#define AppName "RustASIO"
#define AppVersion "0.1.0"
#define DllName "rustasio.dll"

[Setup]
AppId={{F3D9A2C7-51B8-4E06-AD34-9C6E70B1D5F2}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=ThinkInSound
AppPublisherURL=https://github.com/ThinkInSound/RustASIO-Driver
; Registration writes HKLM (COM CLSID + ASIO discovery hive) — must elevate
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DefaultDirName={commonpf64}\{#AppName}
DisableProgramGroupPage=yes
OutputDir=installer
OutputBaseFilename=RustASIO-Setup
Compression=lzma2
SolidCompression=yes

[Files]
Source: "target\release\{#DllName}"; DestDir: "{app}"; Flags: ignoreversion

[Run]
; DllRegisterServer writes both hives: HKCR\CLSID\{...}\InProcServer32 and
; HKLM\SOFTWARE\ASIO\RustASIO (host discovery)
Filename: "{sys}\regsvr32.exe"; Parameters: "/s ""{app}\{#DllName}"""; \
    StatusMsg: "Registering ASIO driver..."

[UninstallRun]
; Per-user RustASIO.toml is deliberately left behind — it's the user's own
; settings. regsvr32 /u removes both registry hives.
Filename: "{sys}\regsvr32.exe"; Parameters: "/u /s ""{app}\{#DllName}"""; \
    RunOnceId: "UnregisterRustASIO"
