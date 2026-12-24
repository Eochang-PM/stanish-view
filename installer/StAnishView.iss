; Inno Setup 6 installer script for StAnish View.
; - Per-user install by default (no UAC needed, supports /SILENT auto-update)
; - Selectable per-extension file associations with embedded per-extension icons
; - Optional post-install launch of Windows Default Apps settings page
;
; Build with:
;   ISCC.exe /DAppVersion=0.1.0 installer\StAnishView.iss

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#define AppName "StAnish View"
#define AppId "StAnishView"
#define AppExeName "stanish-view.exe"
#define AppPublisher "StAnish View"

[Setup]
AppId={{8E9A5F1C-7C42-4B7A-9E35-2F7D9A1B4C62}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
#ifdef AppURL
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}/releases
#endif
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\dist
OutputBaseFilename=StAnishView-Setup-v{#AppVersion}
SetupIconFile=..\crates\viewer-app\assets\icons\app.ico
UninstallDisplayIcon={app}\{#AppExeName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ChangesAssociations=yes
CloseApplications=yes
RestartApplications=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
japanese.AssocGroupImages=画像ファイルの関連付け（既定アプリ候補に登録）
japanese.AssocGroupPsd=PSD ファイルの関連付け
japanese.AssocGroupVideos=動画ファイルの関連付け（既定アプリ候補に登録）
japanese.OpenDefaultApps=Windows の「既定のアプリ」設定を開いて StAnish View を既定に設定する
japanese.LaunchApp=StAnish View を起動する
japanese.DesktopIcon=デスクトップにショートカットを作成する
english.AssocGroupImages=Associate image files (register for Default Apps)
english.AssocGroupPsd=Associate Photoshop (.psd) files
english.AssocGroupVideos=Associate video files (register for Default Apps)
english.OpenDefaultApps=Open Windows Default Apps settings to set StAnish View as default
english.LaunchApp=Launch StAnish View
english.DesktopIcon=Create a desktop shortcut

[Tasks]
Name: "desktopicon"; Description: "{cm:DesktopIcon}"; Flags: unchecked

; --- Image extensions ---
Name: "assoc_png";  Description: "PNG (.png)";          GroupDescription: "{cm:AssocGroupImages}"
Name: "assoc_jpg";  Description: "JPEG (.jpg, .jpeg)";  GroupDescription: "{cm:AssocGroupImages}"
Name: "assoc_webp"; Description: "WebP (.webp)";        GroupDescription: "{cm:AssocGroupImages}"
Name: "assoc_gif";  Description: "GIF (.gif)";          GroupDescription: "{cm:AssocGroupImages}"
Name: "assoc_bmp";  Description: "BMP (.bmp)";          GroupDescription: "{cm:AssocGroupImages}"
Name: "assoc_tga";  Description: "TGA (.tga)";          GroupDescription: "{cm:AssocGroupImages}"
Name: "assoc_tif";  Description: "TIFF (.tif, .tiff)";  GroupDescription: "{cm:AssocGroupImages}"

; --- PSD ---
Name: "assoc_psd";  Description: "Photoshop (.psd)";    GroupDescription: "{cm:AssocGroupPsd}"

; --- Video extensions ---
Name: "assoc_mp4";  Description: "MP4 (.mp4)";          GroupDescription: "{cm:AssocGroupVideos}"
Name: "assoc_mov";  Description: "QuickTime (.mov)";    GroupDescription: "{cm:AssocGroupVideos}"
Name: "assoc_mkv";  Description: "Matroska (.mkv)";     GroupDescription: "{cm:AssocGroupVideos}"
Name: "assoc_webm"; Description: "WebM (.webm)";        GroupDescription: "{cm:AssocGroupVideos}"
Name: "assoc_avi";  Description: "AVI (.avi)";          GroupDescription: "{cm:AssocGroupVideos}"

[Files]
Source: "..\target\release\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE*"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\NOTICE"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Registry]
; --- RegisteredApplications & Capabilities ---
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "{#AppName}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "StAnish View - image and video viewer"
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "{#AppId}"; ValueData: "Software\{#AppId}\Capabilities"; Flags: uninsdeletevalue

; --- Per-extension ProgIDs, dedicated resource icons (-101..-113), OpenWithProgids, Capabilities ---
; PNG (-101)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.png"; ValueType: string; ValueData: "PNG Image ({#AppName})"; Tasks: assoc_png; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.png\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-101"; Tasks: assoc_png
Root: HKCU; Subkey: "Software\Classes\{#AppId}.png\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_png
Root: HKCU; Subkey: "Software\Classes\.png\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.png"; ValueData: ""; Tasks: assoc_png; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".png"; ValueData: "{#AppId}.png"; Tasks: assoc_png; Flags: uninsdeletevalue

; JPG / JPEG (-102)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.jpg"; ValueType: string; ValueData: "JPEG Image ({#AppName})"; Tasks: assoc_jpg; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.jpg\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-102"; Tasks: assoc_jpg
Root: HKCU; Subkey: "Software\Classes\{#AppId}.jpg\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_jpg
Root: HKCU; Subkey: "Software\Classes\.jpg\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.jpg"; ValueData: ""; Tasks: assoc_jpg; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".jpg"; ValueData: "{#AppId}.jpg"; Tasks: assoc_jpg; Flags: uninsdeletevalue

Root: HKCU; Subkey: "Software\Classes\{#AppId}.jpeg"; ValueType: string; ValueData: "JPEG Image ({#AppName})"; Tasks: assoc_jpg; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.jpeg\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-102"; Tasks: assoc_jpg
Root: HKCU; Subkey: "Software\Classes\{#AppId}.jpeg\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_jpg
Root: HKCU; Subkey: "Software\Classes\.jpeg\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.jpeg"; ValueData: ""; Tasks: assoc_jpg; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".jpeg"; ValueData: "{#AppId}.jpeg"; Tasks: assoc_jpg; Flags: uninsdeletevalue

; WEBP (-103)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.webp"; ValueType: string; ValueData: "WebP Image ({#AppName})"; Tasks: assoc_webp; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.webp\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-103"; Tasks: assoc_webp
Root: HKCU; Subkey: "Software\Classes\{#AppId}.webp\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_webp
Root: HKCU; Subkey: "Software\Classes\.webp\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.webp"; ValueData: ""; Tasks: assoc_webp; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webp"; ValueData: "{#AppId}.webp"; Tasks: assoc_webp; Flags: uninsdeletevalue

; GIF (-104)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.gif"; ValueType: string; ValueData: "GIF Image ({#AppName})"; Tasks: assoc_gif; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.gif\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-104"; Tasks: assoc_gif
Root: HKCU; Subkey: "Software\Classes\{#AppId}.gif\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_gif
Root: HKCU; Subkey: "Software\Classes\.gif\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.gif"; ValueData: ""; Tasks: assoc_gif; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".gif"; ValueData: "{#AppId}.gif"; Tasks: assoc_gif; Flags: uninsdeletevalue

; BMP (-105)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.bmp"; ValueType: string; ValueData: "BMP Image ({#AppName})"; Tasks: assoc_bmp; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.bmp\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-105"; Tasks: assoc_bmp
Root: HKCU; Subkey: "Software\Classes\{#AppId}.bmp\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_bmp
Root: HKCU; Subkey: "Software\Classes\.bmp\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.bmp"; ValueData: ""; Tasks: assoc_bmp; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".bmp"; ValueData: "{#AppId}.bmp"; Tasks: assoc_bmp; Flags: uninsdeletevalue

; TGA (-106)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tga"; ValueType: string; ValueData: "TGA Image ({#AppName})"; Tasks: assoc_tga; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tga\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-106"; Tasks: assoc_tga
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tga\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_tga
Root: HKCU; Subkey: "Software\Classes\.tga\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.tga"; ValueData: ""; Tasks: assoc_tga; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".tga"; ValueData: "{#AppId}.tga"; Tasks: assoc_tga; Flags: uninsdeletevalue

; TIF / TIFF (-107)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tif"; ValueType: string; ValueData: "TIFF Image ({#AppName})"; Tasks: assoc_tif; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tif\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-107"; Tasks: assoc_tif
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tif\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_tif
Root: HKCU; Subkey: "Software\Classes\.tif\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.tif"; ValueData: ""; Tasks: assoc_tif; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".tif"; ValueData: "{#AppId}.tif"; Tasks: assoc_tif; Flags: uninsdeletevalue

Root: HKCU; Subkey: "Software\Classes\{#AppId}.tiff"; ValueType: string; ValueData: "TIFF Image ({#AppName})"; Tasks: assoc_tif; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tiff\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-107"; Tasks: assoc_tif
Root: HKCU; Subkey: "Software\Classes\{#AppId}.tiff\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_tif
Root: HKCU; Subkey: "Software\Classes\.tiff\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.tiff"; ValueData: ""; Tasks: assoc_tif; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".tiff"; ValueData: "{#AppId}.tiff"; Tasks: assoc_tif; Flags: uninsdeletevalue

; PSD (-108)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.psd"; ValueType: string; ValueData: "Photoshop Document ({#AppName})"; Tasks: assoc_psd; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.psd\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-108"; Tasks: assoc_psd
Root: HKCU; Subkey: "Software\Classes\{#AppId}.psd\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_psd
Root: HKCU; Subkey: "Software\Classes\.psd\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.psd"; ValueData: ""; Tasks: assoc_psd; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".psd"; ValueData: "{#AppId}.psd"; Tasks: assoc_psd; Flags: uninsdeletevalue

; MP4 (-109)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mp4"; ValueType: string; ValueData: "MP4 Video ({#AppName})"; Tasks: assoc_mp4; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mp4\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-109"; Tasks: assoc_mp4
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mp4\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_mp4
Root: HKCU; Subkey: "Software\Classes\.mp4\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.mp4"; ValueData: ""; Tasks: assoc_mp4; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp4"; ValueData: "{#AppId}.mp4"; Tasks: assoc_mp4; Flags: uninsdeletevalue

; MOV (-110)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mov"; ValueType: string; ValueData: "QuickTime Video ({#AppName})"; Tasks: assoc_mov; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mov\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-110"; Tasks: assoc_mov
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mov\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_mov
Root: HKCU; Subkey: "Software\Classes\.mov\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.mov"; ValueData: ""; Tasks: assoc_mov; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mov"; ValueData: "{#AppId}.mov"; Tasks: assoc_mov; Flags: uninsdeletevalue

; MKV (-111)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mkv"; ValueType: string; ValueData: "Matroska Video ({#AppName})"; Tasks: assoc_mkv; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mkv\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-111"; Tasks: assoc_mkv
Root: HKCU; Subkey: "Software\Classes\{#AppId}.mkv\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_mkv
Root: HKCU; Subkey: "Software\Classes\.mkv\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.mkv"; ValueData: ""; Tasks: assoc_mkv; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mkv"; ValueData: "{#AppId}.mkv"; Tasks: assoc_mkv; Flags: uninsdeletevalue

; WEBM (-112)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.webm"; ValueType: string; ValueData: "WebM Video ({#AppName})"; Tasks: assoc_webm; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.webm\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-112"; Tasks: assoc_webm
Root: HKCU; Subkey: "Software\Classes\{#AppId}.webm\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_webm
Root: HKCU; Subkey: "Software\Classes\.webm\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.webm"; ValueData: ""; Tasks: assoc_webm; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webm"; ValueData: "{#AppId}.webm"; Tasks: assoc_webm; Flags: uninsdeletevalue

; AVI (-113)
Root: HKCU; Subkey: "Software\Classes\{#AppId}.avi"; ValueType: string; ValueData: "AVI Video ({#AppName})"; Tasks: assoc_avi; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\{#AppId}.avi\DefaultIcon"; ValueType: string; ValueData: """{app}\{#AppExeName}"",-113"; Tasks: assoc_avi
Root: HKCU; Subkey: "Software\Classes\{#AppId}.avi\shell\open\command"; ValueType: string; ValueData: """{app}\{#AppExeName}"" ""%1"""; Tasks: assoc_avi
Root: HKCU; Subkey: "Software\Classes\.avi\OpenWithProgids"; ValueType: string; ValueName: "{#AppId}.avi"; ValueData: ""; Tasks: assoc_avi; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\{#AppId}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".avi"; ValueData: "{#AppId}.avi"; Tasks: assoc_avi; Flags: uninsdeletevalue

[Run]
Filename: "ms-settings:defaultapps?registeredAppUser={#AppId}"; Description: "{cm:OpenDefaultApps}"; Flags: shellexec postinstall skipifsilent
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchApp}"; Flags: nowait postinstall skipifsilent
