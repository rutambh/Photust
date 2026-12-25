<#
.SYNOPSIS
    Photust Setup wizard - friendly GUI installer for Windows.

.DESCRIPTION
    Double-click friendly wizard with three modes:
      * Install   - per-user install (%LOCALAPPDATA%\Programs\Photust),
                    shortcuts, Windows "Open with" / Default Apps registration,
                    and an Apps & Features uninstall entry.
      * Portable  - copies photust.exe to a folder you pick. No installation,
                    no registry uninstall entry. Just run it from there.
                    (File associations are optional - portable still works
                    fine with none; photos/video just open via the exe.)
      * Uninstall - removes the per-user install and its registrations.

    Args are forwarded to install-photust.ps1, which does the actual work;
    this script only collects choices and shows progress.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\Photust-Setup.ps1
    # Silent (no GUI) examples:
    powershell -ExecutionPolicy Bypass -File .\Photust-Setup.ps1 -SilentInstall
    powershell -ExecutionPolicy Bypass -File .\Photust-Setup.ps1 -SilentPortable -PortableDir D:\Apps\Photust
    powershell -ExecutionPolicy Bypass -File .\Photust-Setup.ps1 -SilentUninstall
#>
param(
    [switch]$SilentInstall,
    [switch]$SilentPortable,
    [string]$PortableDir,
    [switch]$SilentUninstall,
    [switch]$NoFileAssociations
)

$ErrorActionPreference = "Stop"
$InstallerScript = Join-Path $PSScriptRoot "install-photust.ps1"
if (-not (Test-Path $InstallerScript)) {
    throw "install-photust.ps1 not found next to this wizard ($InstallerScript)."
}

function Invoke-PhotustInstaller {
    param([string[]]$Arguments)
    $log = & powershell.exe -ExecutionPolicy Bypass -File $InstallerScript @Arguments 2>&1
    $code = $LASTEXITCODE
    $log | ForEach-Object { Write-Host $_ }
    if ($code -ne 0) { throw "Installer exited with code $code" }
}

if ($SilentInstall -or $SilentPortable -or $SilentUninstall) {
    if ($SilentUninstall) {
        Invoke-PhotustInstaller @("-Uninstall")
    } elseif ($SilentPortable) {
        if (-not $PortableDir) { $PortableDir = Join-Path $PSScriptRoot "..\PhotustPortable" }
        $a = @("-Portable", "-DestinationDir", $PortableDir, "-NoDesktopShortcut", "-NoStartMenuShortcut")
        if ($NoFileAssociations) { $a += "-NoFileAssociations" }
        Invoke-PhotustInstaller $a
        Write-Host "Portable Photust is ready at $PortableDir\photust.exe"
    } else {
        $a = @()
        if ($NoFileAssociations) { $a += "-NoFileAssociations" }
        Invoke-PhotustInstaller $a
    }
    exit 0
}

# ---------------------------------------------------------------- GUI wizard
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

$form = New-Object System.Windows.Forms.Form
$form.Text = "Photust Setup"
$form.Size = New-Object System.Drawing.Size(560, 430)
$form.StartPosition = "CenterScreen"
$form.FormBorderStyle = "FixedDialog"
$form.MaximizeBox = $false

function New-Label($text, $x, $y, $w = 500) {
    $l = New-Object System.Windows.Forms.Label
    $l.Text = $text; $l.Location = New-Object System.Drawing.Point($x, $y)
    $l.Size = New-Object System.Drawing.Size($w, 40)
    $form.Controls.Add($l)
    return $l
}

New-Label "Welcome to Photust - the fast, lightweight Picasa-style photo & video viewer.`nChoose how you want to use it:" 16 12

$rbInstall = New-Object System.Windows.Forms.RadioButton
$rbInstall.Text = "Install Photust (recommended)"
$rbInstall.Location = New-Object System.Drawing.Point(24, 62)
$rbInstall.Size = New-Object System.Drawing.Size(500, 22)
$rbInstall.Checked = $true
$form.Controls.Add($rbInstall)

$rbPortable = New-Object System.Windows.Forms.RadioButton
$rbPortable.Text = "Portable - copy to a folder, no installation"
$rbPortable.Location = New-Object System.Drawing.Point(24, 88)
$rbPortable.Size = New-Object System.Drawing.Size(500, 22)
$form.Controls.Add($rbPortable)

$rbUninstall = New-Object System.Windows.Forms.RadioButton
$rbUninstall.Text = "Uninstall Photust"
$rbUninstall.Location = New-Object System.Drawing.Point(24, 114)
$rbUninstall.Size = New-Object System.Drawing.Size(500, 22)
$form.Controls.Add($rbUninstall)

$txtPortable = New-Object System.Windows.Forms.TextBox
$txtPortable.Location = New-Object System.Drawing.Point(48, 144)
$txtPortable.Size = New-Object System.Drawing.Size(380, 24)
$txtPortable.Text = Join-Path ([Environment]::GetFolderPath("Desktop")) "PhotustPortable"
$txtPortable.Enabled = $false
$form.Controls.Add($txtPortable)

$btnBrowse = New-Object System.Windows.Forms.Button
$btnBrowse.Text = "Browse..."
$btnBrowse.Location = New-Object System.Drawing.Point(436, 142)
$btnBrowse.Size = New-Object System.Drawing.Size(88, 26)
$btnBrowse.Enabled = $false
$form.Controls.Add($btnBrowse)

$chkDesktop = New-Object System.Windows.Forms.CheckBox
$chkDesktop.Text = "Desktop shortcut"
$chkDesktop.Location = New-Object System.Drawing.Point(24, 182)
$chkDesktop.Checked = $true
$form.Controls.Add($chkDesktop)

$chkStartMenu = New-Object System.Windows.Forms.CheckBox
$chkStartMenu.Text = "Start Menu shortcut"
$chkStartMenu.Location = New-Object System.Drawing.Point(24, 208)
$chkStartMenu.Checked = $true
$form.Controls.Add($chkStartMenu)

$chkAssoc = New-Object System.Windows.Forms.CheckBox
$chkAssoc.Text = "Register in Windows 'Open with' / Default Apps (photos & videos)"
$chkAssoc.Location = New-Object System.Drawing.Point(24, 234)
$chkAssoc.Size = New-Object System.Drawing.Size(500, 22)
$chkAssoc.Checked = $true
$form.Controls.Add($chkAssoc)

$chkDefaults = New-Object System.Windows.Forms.CheckBox
$chkDefaults.Text = "Open Windows Default Apps settings when finished (to pick Photust as your viewer)"
$chkDefaults.Location = New-Object System.Drawing.Point(24, 260)
$chkDefaults.Size = New-Object System.Drawing.Size(520, 22)
$form.Controls.Add($chkDefaults)

$txtLog = New-Object System.Windows.Forms.TextBox
$txtLog.Multiline = $true
$txtLog.ReadOnly = $true
$txtLog.ScrollBars = "Vertical"
$txtLog.Location = New-Object System.Drawing.Point(24, 292)
$txtLog.Size = New-Object System.Drawing.Size(500, 54)
$form.Controls.Add($txtLog)

$btnGo = New-Object System.Windows.Forms.Button
$btnGo.Text = "Continue"
$btnGo.Location = New-Object System.Drawing.Point(340, 354)
$btnGo.Size = New-Object System.Drawing.Size(100, 30)
$form.Controls.Add($btnGo)

$btnCancel = New-Object System.Windows.Forms.Button
$btnCancel.Text = "Cancel"
$btnCancel.Location = New-Object System.Drawing.Point(448, 354)
$btnCancel.Size = New-Object System.Drawing.Size(80, 30)
$form.Controls.Add($btnCancel)

foreach ($rb in @($rbInstall, $rbPortable, $rbUninstall)) {
    $rb.Add_CheckedChanged({
        $portable = $rbPortable.Checked
        $txtPortable.Enabled = $portable
        $btnBrowse.Enabled = $portable
        $installLike = -not $rbUninstall.Checked
        $chkDesktop.Enabled = $installLike
        $chkStartMenu.Enabled = $installLike
        $chkAssoc.Enabled = $installLike
        $chkDefaults.Enabled = $installLike
        $btnGo.Text = if ($rbUninstall.Checked) { "Uninstall" } else { "Continue" }
    })
}

$btnBrowse.Add_Click({
    $dlg = New-Object System.Windows.Forms.FolderBrowserDialog
    $dlg.Description = "Choose the folder Photust will be copied to"
    if ($dlg.ShowDialog() -eq "OK") { $txtPortable.Text = $dlg.SelectedPath }
})

$btnCancel.Add_Click({ $form.Close() })

$btnGo.Add_Click({
    $btnGo.Enabled = $false
    try {
        $txtLog.AppendText("Working...`r`n")
        $form.Refresh()
        if ($rbUninstall.Checked) {
            Invoke-PhotustInstaller @("-Uninstall") *>&1 | ForEach-Object { $txtLog.AppendText("$_`r`n") }
            $txtLog.AppendText("Photust uninstalled.`r`n")
        } elseif ($rbPortable.Checked) {
            $dest = $txtPortable.Text.Trim()
            if (-not $dest) { throw "Please choose a portable folder." }
            $a = @("-Portable", "-DestinationDir", $dest)
            if (-not $chkDesktop.Checked)  { $a += "-NoDesktopShortcut" }
            if (-not $chkStartMenu.Checked) { $a += "-NoStartMenuShortcut" }
            if (-not $chkAssoc.Checked)     { $a += "-NoFileAssociations" }
            Invoke-PhotustInstaller $a *>&1 | ForEach-Object { $txtLog.AppendText("$_`r`n") }
            $txtLog.AppendText("Portable Photust ready at $dest\photust.exe`r`n")
        } else {
            $a = @()
            if (-not $chkDesktop.Checked)  { $a += "-NoDesktopShortcut" }
            if (-not $chkStartMenu.Checked) { $a += "-NoStartMenuShortcut" }
            if (-not $chkAssoc.Checked)     { $a += "-NoFileAssociations" }
            if ($chkDefaults.Checked)       { $a += "-OpenDefaultApps" }
            Invoke-PhotustInstaller $a *>&1 | ForEach-Object { $txtLog.AppendText("$_`r`n") }
            $txtLog.AppendText("Installed successfully.`r`n")
        }
        [System.Windows.Forms.MessageBox]::Show("Done. See the log in the setup window.", "Photust Setup") | Out-Null
    } catch {
        $txtLog.AppendText("ERROR: $($_.Exception.Message)`r`n")
        [System.Windows.Forms.MessageBox]::Show("Something went wrong:`n$($_.Exception.Message)", "Photust Setup") | Out-Null
    } finally {
        $btnGo.Enabled = $true
    }
})

[void]$form.ShowDialog()

