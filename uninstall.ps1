<#
VX Scribe uninstaller for Windows 10 and 11.

  irm https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.ps1 | iex                (keeps your recordings)
  $env:VX_PURGE=1; irm https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.ps1 | iex   (deletes them too)
  .\uninstall.ps1 [-Purge] [-DryRun] [-Force]                                     (from a checkout)

Removes the sign-in task (or Startup shortcut), the vxscribe daemon, the Chrome pairing helper,
the installed extension folder and the PATH entry. Recordings, meetings, the database and your
settings stay unless you pass -Purge (or set VX_PURGE=1). Chrome keeps the extension listed until
you click Remove on chrome://extensions (Chrome does not let a script do that).
#>
param(
    [switch]$Purge,
    [switch]$DryRun,
    [switch]$Force
)

function Uninstall-VXScribe {
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingWriteHost', '', Justification = 'interactive console output')]
    [CmdletBinding()]
    param([bool]$Purge, [bool]$DryRun, [bool]$Force)
    $ErrorActionPreference = 'Stop'
    Set-StrictMode -Version 2

    $OnWindows = ($env:OS -eq 'Windows_NT')
    if (-not $OnWindows -and -not $DryRun) { throw 'uninstall.ps1 is for Windows. On Linux and macOS use uninstall.sh.' }
    $LocalAppData = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData/Local' }
    $UserProfile = if ($env:USERPROFILE) { $env:USERPROFILE } else { $HOME }
    $AppDir = Join-Path $LocalAppData 'VXScribe'
    $BinDir = Join-Path $AppDir 'bin'
    $Bin = Join-Path $BinDir 'vxscribe.exe'
    $VxConfigDir = Join-Path $UserProfile '.config\universal-vxscribe'
    $VxDataDir = Join-Path $UserProfile '.local\share\universal-vxscribe'
    $VxStateDir = Join-Path $UserProfile '.local\state\universal-vxscribe'
    $TaskName = 'VX Scribe'
    $HostName = 'com.vxscribe.daemon'
    $HostRegistryKeys = @(
        'HKCU:\Software\Google\Chrome\NativeMessagingHosts',
        'HKCU:\Software\Chromium\NativeMessagingHosts',
        'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts',
        'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts'
    )

    function Write-Ok([string]$m) { Write-Host '  [ok] ' -ForegroundColor Green -NoNewline; Write-Host $m }
    function Invoke-Action([string]$description, [scriptblock]$action) {
        if ($DryRun) { Write-Host "    [dry-run] $description" -ForegroundColor DarkGray; return }
        & $action
    }

    Write-Host '  VX Scribe uninstaller' -ForegroundColor White
    Write-Host ''
    if ($DryRun) { Write-Host '  DRY RUN: nothing will be changed.' -ForegroundColor Yellow }

    if (-not $Force -and -not $DryRun) {
        $tokenFile = Join-Path $VxConfigDir 'owner_token'
        if (Test-Path $tokenFile) {
            $port = 47821
            $cfg = Join-Path $VxConfigDir 'config.json'
            if (Test-Path $cfg) {
                try { if ((Get-Content $cfg -Raw | ConvertFrom-Json).bind_addr -match ':(\d+)$') { $port = [int]$Matches[1] } }
                catch { Write-Verbose "config.json unreadable: $_" }
            }
            $health = $null
            try {
                $health = Invoke-RestMethod -Uri "http://127.0.0.1:$port/api/health" -TimeoutSec 3 `
                    -Headers @{ Authorization = "Bearer $((Get-Content $tokenFile -Raw).Trim())" }
            } catch { $health = $null }
            if ($null -ne $health -and $health.recording_active -eq $true) {
                throw 'VX Scribe is recording right now. Run this again when the recording has ended, or pass -Force (the recording so far is kept on disk).'
            }
        }
    }

    Invoke-Action "Unregister-ScheduledTask '$TaskName'" {
        if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) {
            Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
            Write-Ok "Removed the scheduled task '$TaskName'"
        }
    }
    $startupLink = if ($OnWindows) { Join-Path ([Environment]::GetFolderPath('Startup')) 'VX Scribe.lnk' } else { 'Startup\VX Scribe.lnk' }
    Invoke-Action "remove $startupLink" {
        if (Test-Path $startupLink) { Remove-Item $startupLink -Force; Write-Ok "Removed $startupLink" }
    }
    Invoke-Action 'stop vxscribe.exe' {
        Get-Process -Name 'vxscribe' -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Bin } | Stop-Process -Force
        Start-Sleep -Seconds 1
    }
    foreach ($base in $HostRegistryKeys) {
        $key = "$base\$HostName"   # string join: Join-Path needs the HKCU drive to exist
        Invoke-Action "remove registry key $key" {
            if (Test-Path $key) { Remove-Item $key -Recurse -Force; Write-Ok "Removed $key" }
        }
    }
    Invoke-Action "remove $BinDir from your PATH" {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if ($userPath) {
            $kept = ($userPath -split ';') | Where-Object { $_ -and ($_ -ne $BinDir) }
            [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
        }
    }
    Invoke-Action "delete $AppDir (daemon, extension, build source, logs)" {
        if (Test-Path $AppDir) { Remove-Item $AppDir -Recurse -Force; Write-Ok "Removed $AppDir" }
    }

    Write-Host ''
    if ($Purge) {
        foreach ($d in @($VxDataDir, $VxConfigDir, $VxStateDir)) {
            Invoke-Action "delete $d" { if (Test-Path $d) { Remove-Item $d -Recurse -Force; Write-Ok "Deleted $d" } }
        }
        Write-Host '  Everything is gone, including recordings, meetings and settings.' -ForegroundColor White
    } else {
        Write-Host '  Kept your data (delete it with -Purge, or by hand):' -ForegroundColor White
        Write-Host "    Recordings  $VxDataDir\recordings"
        Write-Host "    Meetings    $VxDataDir\meetings  (transcripts and notes)"
        Write-Host "    Database    $VxDataDir\vxscribe.db"
        Write-Host "    Settings    $VxConfigDir  (sign-ins and API keys)"
    }
    Write-Host ''
    Write-Host '  Last step, in Chrome: open chrome://extensions and click Remove on VX Scribe.'
    Write-Host '  Git, Rust, Node.js and the build tools the installer added are left in place.'
}

function Test-EnvFlag([string]$name) { return @('1', 'true', 'yes') -contains ("$([Environment]::GetEnvironmentVariable($name))".ToLower()) }

Uninstall-VXScribe `
    -Purge ($Purge -or (Test-EnvFlag 'VX_PURGE')) `
    -DryRun ($DryRun -or (Test-EnvFlag 'VX_DRY_RUN')) `
    -Force ($Force -or (Test-EnvFlag 'VX_FORCE'))
