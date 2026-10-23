; Inno Setup script for the RustASIO driver
; Official build (no dev info in the panel):
;   cargo build --release --no-default-features && ISCC setup.iss
; Output: installer\RustASIO-Setup.exe

#define AppName "RustASIO"
#define AppVersion "0.1.3"
#define DllName "rustasio.dll"

[Setup]
AppId={{F3D9A2C7-51B8-4E06-AD34-9C6E70B1D5F2}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher=ThinkInSound
AppPublisherURL=https://github.com/ThinkInSound/RustASIO-Driver
; Registration writes HKLM (COM CLSID + ASIO discovery hive) — must elevate
PrivilegesRequired=admin
; Real x64 Windows only. x64compatible would also admit ARM64 Windows, where
; this x64 DLL can't load into native-ARM64 hosts.
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0
DefaultDirName={commonpf64}\{#AppName}
DisableProgramGroupPage=yes
OutputDir=installer
OutputBaseFilename=RustASIO-Setup
Compression=lzma2
SolidCompression=yes

[Files]
; restartreplace / uninsrestartdelete: a running DAW keeps the DLL locked;
; replace or remove it at next reboot instead of failing.
Source: "target\release\{#DllName}"; DestDir: "{app}"; \
    Flags: ignoreversion restartreplace uninsrestartdelete
; GPLv3 + the notices of everything compiled into the DLL travel with it.
Source: "LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Code]
// regsvr32 via Exec instead of [Run] so a failed registration is reported
// instead of the installer claiming success with no driver registered.
// DllRegisterServer writes HKLM\SOFTWARE\Classes\CLSID\{...} (COM loader)
// and HKLM\SOFTWARE\ASIO\RustASIO (host discovery).
function RegSvr(const Args: String): Integer;
var
  Code: Integer;
begin
  if not Exec(ExpandConstant('{sys}\regsvr32.exe'), Args, '', SW_HIDE,
              ewWaitUntilTerminated, Code) then
    Code := -1;
  Result := Code;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if CurStep = ssPostInstall then
  begin
    Code := RegSvr('/s "' + ExpandConstant('{app}\{#DllName}') + '"');
    if Code <> 0 then
      MsgBox('RustASIO was installed, but registering the ASIO driver failed ' +
             '(regsvr32 exit code ' + IntToStr(Code) + ').' + #13#10#13#10 +
             'Hosts will not list RustASIO until it is registered. Try running ' +
             'the installer again, or reboot and reinstall if a DAW was open.',
             mbError, MB_OK);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  // Runs before files are removed, while the DLL is still present.
  // Per-user RustASIO.toml is deliberately left behind — the user's settings.
  if CurUninstallStep = usUninstall then
    RegSvr('/u /s "' + ExpandConstant('{app}\{#DllName}') + '"');
end;
