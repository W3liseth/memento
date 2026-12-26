; Installeur Windows (Inno Setup 6). Il s'installe pour l'utilisateur seul, sans droits
; d'administrateur : Memento peut ainsi se mettre à jour lui-même.
;   iscc /DVersion=1.2.3 installeurs\windows.iss

#ifndef Version
  #error Préciser la version : iscc /DVersion=1.2.3
#endif

[Setup]
; Memento retrouve sa fiche dans le registre par ce nom : ne pas le changer.
AppId=Memento
AppName=Memento
AppVersion={#Version}
AppVerName=Memento {#Version}
UninstallDisplayName=Memento
UninstallDisplayIcon={app}\memento.exe
AppPublisher=W3liseth
AppPublisherURL=https://github.com/W3liseth/memento
VersionInfoVersion={#Version}
PrivilegesRequired=lowest
DefaultDirName={autopf}\Memento
DisableProgramGroupPage=yes
DisableDirPage=auto
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
; Verrou que tient Memento ouvert : l'installeur demande alors de le fermer.
AppMutex=Memento
CloseApplications=no
WizardStyle=modern
SetupIconFile=..\target\icones\memento.ico
Compression=lzma2/max
SolidCompression=yes
OutputDir=..\target\installeurs
OutputBaseFilename=Memento-{#Version}-Windows

[Languages]
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"

[Tasks]
Name: "bureau"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "..\target\release\memento.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Memento"; Filename: "{app}\memento.exe"
Name: "{autodesktop}\Memento"; Filename: "{app}\memento.exe"; Tasks: bureau

[Run]
Filename: "{app}\memento.exe"; Description: "{cm:LaunchProgram,Memento}"; Flags: nowait postinstall skipifsilent

[Registry]
; Le démarrage avec Windows se règle dans Memento ; la désinstallation le retire.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Memento"; Flags: dontcreatekey uninsdeletevalue
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"; ValueType: none; ValueName: "Memento"; Flags: dontcreatekey uninsdeletevalue

[UninstallDelete]
; Restes d'une mise à jour que Memento n'aurait pas encore effacés.
Type: files; Name: "{app}\memento.ancien*"
Type: files; Name: "{app}\memento.nouveau.exe"
