param(
    [switch]$Uninstall,
    [switch]$OpenDefaultApps,
    # Override install/portable folder (the setup wizard passes this).
    [string]$DestinationDir,
    # Portable copy: no Apps & Features entry.
    [switch]$Portable,
    [switch]$NoDesktopShortcut,
    [switch]$NoStartMenuShortcut,
    [switch]$NoFileAssociations
)

$ErrorActionPreference = "Stop"

$InstallDir = if ($DestinationDir) { $DestinationDir } else { Join-Path $env:LOCALAPPDATA "Programs\Photust" }
$ExeTarget  = Join-Path $InstallDir "photust.exe"
$IconTarget = Join-Path $InstallDir "photust.ico"

# Locate the built exe whether this script runs from installer/, the repo
# root (photust.exe sits there), target\release, or the install dir itself.
$SourceExeCandidates = @(
    (Join-Path $PSScriptRoot "photust.exe"),
    (Join-Path $PSScriptRoot "..\photust.exe"),
    (Join-Path $PSScriptRoot "target\release\photust.exe"),
    (Join-Path $PSScriptRoot "..\target\release\photust.exe")
)
$SourceExe = $SourceExeCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
$SourceIconCandidates = @(
    (Join-Path $PSScriptRoot "photust.ico"),
    (Join-Path $PSScriptRoot "..\assets\photust.ico"),
    (Join-Path $PSScriptRoot "assets\photust.ico")
)
$SourceIcon = $SourceIconCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1

$StartMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$StartMenuLnk = Join-Path $StartMenuDir "Photust.lnk"
$DesktopLnk   = Join-Path ([Environment]::GetFolderPath("Desktop")) "Photust.lnk"

$ImageExts = @{
    ".jpg"  = "image/jpeg"
    ".jpeg" = "image/jpeg"
    ".jpe"  = "image/jpeg"
    ".jfif" = "image/jpeg"
    ".png"  = "image/png"
    ".webp" = "image/webp"
    ".bmp"  = "image/bmp"
    ".gif"  = "image/gif"
    ".tif"  = "image/tiff"
    ".tiff" = "image/tiff"
    ".ico"  = "image/x-icon"
    ".qoi"  = "image/qoi"
    ".tga"  = "image/x-tga"
    ".ppm"  = "image/x-portable-pixmap"
    ".pgm"  = "image/x-portable-graymap"
    ".pbm"  = "image/x-portable-bitmap"
    ".pnm"  = "image/x-portable-anymap"
    ".cr2"  = "image/x-canon-cr2"
    ".cr3"  = "image/x-canon-cr3"
    ".nef"  = "image/x-nikon-nef"
    ".arw"  = "image/x-sony-arw"
    ".dng"  = "image/x-adobe-dng"
    ".orf"  = "image/x-olympus-orf"
    ".rw2"  = "image/x-panasonic-rw2"
    ".raf"  = "image/x-fuji-raf"
    ".pef"  = "image/x-pentax-pef"
    ".srw"  = "image/x-samsung-srw"
    ".heic" = "image/heic"
    ".heif" = "image/heif"
    ".heics" = "image/heic-sequence"
    ".heifs" = "image/heif-sequence"
    ".avif" = "image/avif"
    ".avifs" = "image/avif-sequence"
}

$VideoExts = @{
    ".mp4"  = "video/mp4"
    ".m4v"  = "video/x-m4v"
    ".mkv"  = "video/x-matroska"
    ".avi"  = "video/x-msvideo"
    ".mov"  = "video/quicktime"
    ".wmv"  = "video/x-ms-wmv"
    ".webm" = "video/webm"
    ".flv"  = "video/x-flv"
    ".ts"   = "video/mp2t"
    ".mts"  = "video/mp2t"
    ".m2ts" = "video/mp2t"
    ".mpg"  = "video/mpeg"
    ".mpeg" = "video/mpeg"
    ".3gp"  = "video/3gpp"
    ".3g2"  = "video/3gpp2"
    ".ogv"  = "video/ogg"
    ".vob"  = "video/x-ms-vob"
    ".asf"  = "video/x-ms-asf"
    ".rmvb" = "video/x-pn-realvideo"
    ".divx" = "video/x-msvideo"
    # HEVC/H.265: codec inside mp4/mkv/mov/3gp above, plus raw elementary streams
    ".hevc" = "video/hevc"
    ".h265" = "video/hevc"
    ".265"  = "video/hevc"
}

function Remove-OldPicasaView {
    Remove-Item (Join-Path $StartMenuDir "PicasaView.lnk") -Force -ErrorAction SilentlyContinue
    Remove-Item (Join-Path ([Environment]::GetFolderPath("Desktop")) "PicasaView.lnk") -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Classes\PicasaView.Media" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Classes\Applications\picasaview.exe" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\PicasaView" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "PicasaView" -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\PicasaView" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item (Join-Path $env:LOCALAPPDATA "Programs\PicasaView") -Recurse -Force -ErrorAction SilentlyContinue
}

if ($Uninstall) {
    Write-Host "Uninstalling Photust..." -ForegroundColor Yellow
    Remove-OldPicasaView
    Remove-Item $StartMenuLnk -Force -ErrorAction SilentlyContinue
    Remove-Item $DesktopLnk -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Classes\Photust.Image" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Classes\Photust.Video" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Classes\Applications\photust.exe" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Photust" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "Photust" -ErrorAction SilentlyContinue
    Remove-Item "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Photust" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item $InstallDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host "Photust uninstalled." -ForegroundColor Green
    exit 0
}

if (-not $SourceExe) {
    throw "photust.exe not found. Run 'cargo build --release' first, or place photust.exe next to this script (repo root)."
}

# Remove previous PicasaView install cleanly
Remove-OldPicasaView

Write-Host "Installing Photust to $InstallDir ..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -Path $SourceExe -Destination $ExeTarget -Force
if (Test-Path $SourceIcon) {
    Copy-Item -Path $SourceIcon -Destination $IconTarget -Force
}
Copy-Item -Path $PSCommandPath -Destination (Join-Path $InstallDir "install-photust.ps1") -Force

# Shortcuts with embedded modern icon
$WshShell = New-Object -ComObject WScript.Shell
$ShortcutPaths = @()
if (-not $NoStartMenuShortcut) { $ShortcutPaths += $StartMenuLnk }
if (-not $NoDesktopShortcut)   { $ShortcutPaths += $DesktopLnk }
foreach ($lnkPath in $ShortcutPaths) {
    $shortcut = $WshShell.CreateShortcut($lnkPath)
    $shortcut.TargetPath = $ExeTarget
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.Description = "Photust - Superfast Rust Photo & Video Viewer"
    if (Test-Path $IconTarget) {
        $shortcut.IconLocation = "$IconTarget,0"
    }
    $shortcut.Save()
}

if (-not $NoFileAssociations) {

# Separate ProgIDs for Images and Videos so Windows Default Apps lists Photust for BOTH!
foreach ($pair in @(
    @{ Id = "Photust.Image"; Name = "Photust Image"; Type = "image" },
    @{ Id = "Photust.Video"; Name = "Photust Video"; Type = "video" }
)) {
    $p = "HKCU:\Software\Classes\$($pair.Id)"
    New-Item -Path "$p\DefaultIcon" -Force | Out-Null
    New-Item -Path "$p\shell\open\command" -Force | Out-Null
    Set-ItemProperty -Path $p -Name "(Default)" -Value $pair.Name
    Set-ItemProperty -Path $p -Name "FriendlyTypeName" -Value $pair.Name
    Set-ItemProperty -Path $p -Name "PerceivedType" -Value $pair.Type
    Set-ItemProperty -Path "$p\DefaultIcon" -Name "(Default)" -Value "`"$IconTarget`",0"
    Set-ItemProperty -Path "$p\shell\open\command" -Name "(Default)" -Value "`"$ExeTarget`" `"%1`""
}

# Register Applications\photust.exe
$appKey = "HKCU:\Software\Classes\Applications\photust.exe"
New-Item -Path "$appKey\shell\open\command" -Force | Out-Null
New-Item -Path "$appKey\SupportedTypes" -Force | Out-Null
New-Item -Path "$appKey\DefaultIcon" -Force | Out-Null
Set-ItemProperty -Path $appKey -Name "FriendlyAppName" -Value "Photust"
Set-ItemProperty -Path "$appKey\DefaultIcon" -Name "(Default)" -Value "`"$IconTarget`",0"
Set-ItemProperty -Path "$appKey\shell\open\command" -Name "(Default)" -Value "`"$ExeTarget`" `"%1`""
foreach ($ext in ($ImageExts.Keys + $VideoExts.Keys)) {
    Set-ItemProperty -Path "$appKey\SupportedTypes" -Name $ext -Value ""
}

# Register Capabilities (FileAssociations + MIMEAssociations for Windows Photo AND Video player dropdowns!)
$capKey = "HKCU:\Software\Photust\Capabilities"
New-Item -Path "$capKey\FileAssociations" -Force | Out-Null
New-Item -Path "$capKey\MIMEAssociations" -Force | Out-Null
Set-ItemProperty -Path $capKey -Name "ApplicationName" -Value "Photust"
Set-ItemProperty -Path $capKey -Name "ApplicationDescription" -Value "Superfast Picasa-style photo and video viewer written in Rust"
Set-ItemProperty -Path $capKey -Name "ApplicationIcon" -Value "`"$IconTarget`",0"

foreach ($kv in $ImageExts.GetEnumerator()) {
    Set-ItemProperty -Path "$capKey\FileAssociations" -Name $kv.Key -Value "Photust.Image"
    Set-ItemProperty -Path "$capKey\MIMEAssociations" -Name $kv.Value -Value "Photust.Image"
    $owKey = "HKCU:\Software\Classes\$($kv.Key)\OpenWithProgids"
    New-Item -Path $owKey -Force | Out-Null
    Set-ItemProperty -Path $owKey -Name "Photust.Image" -Value "" -Type String
}

foreach ($kv in $VideoExts.GetEnumerator()) {
    Set-ItemProperty -Path "$capKey\FileAssociations" -Name $kv.Key -Value "Photust.Video"
    Set-ItemProperty -Path "$capKey\MIMEAssociations" -Name $kv.Value -Value "Photust.Video"
    $owKey = "HKCU:\Software\Classes\$($kv.Key)\OpenWithProgids"
    New-Item -Path $owKey -Force | Out-Null
    Set-ItemProperty -Path $owKey -Name "Photust.Video" -Value "" -Type String
}

New-Item -Path "HKCU:\Software\RegisteredApplications" -Force | Out-Null
Set-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "Photust" -Value "Software\Photust\Capabilities"

} # /NoFileAssociations

if (-not $Portable) {
# Register Uninstall entry in Apps & Features
$uninstKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Photust"
New-Item -Path $uninstKey -Force | Out-Null
Set-ItemProperty -Path $uninstKey -Name "DisplayName" -Value "Photust"
Set-ItemProperty -Path $uninstKey -Name "DisplayVersion" -Value "0.3.3"
Set-ItemProperty -Path $uninstKey -Name "Publisher" -Value "Photust"
Set-ItemProperty -Path $uninstKey -Name "InstallLocation" -Value $InstallDir
Set-ItemProperty -Path $uninstKey -Name "DisplayIcon" -Value $IconTarget
Set-ItemProperty -Path $uninstKey -Name "NoModify" -Value 1 -Type DWord
Set-ItemProperty -Path $uninstKey -Name "NoRepair" -Value 1 -Type DWord
Set-ItemProperty -Path $uninstKey -Name "UninstallString" -Value "powershell.exe -ExecutionPolicy Bypass -File `"$InstallDir\install-photust.ps1`" -Uninstall"
} # /Portable

Write-Host ""
Write-Host "Photust installed successfully!" -ForegroundColor Green
Write-Host "  Executable : $ExeTarget"
Write-Host "  Icon       : $IconTarget"
Write-Host "  Shortcuts  : Start Menu & Desktop"
Write-Host "  Registered : Photo viewer ($($ImageExts.Count) formats) & Video player ($($VideoExts.Count) formats)"

if ($OpenDefaultApps) {
    Start-Process "ms-settings:defaultapps"
}
