<#
VX Scribe installer for Windows 10 and 11: a step-by-step console wizard.

  irm https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.ps1 | iex
  curl.exe -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.ps1 -o "$env:TEMP\vx-install.ps1"; powershell -ExecutionPolicy Bypass -File "$env:TEMP\vx-install.ps1"
  .\install.ps1                       (from a checkout of the repository)

It installs what the build needs with winget (Git, rustup, Node.js LTS, the Visual Studio C++
Build Tools), builds the vxscribe daemon and the Chrome extension, installs the daemon to
%LOCALAPPDATA%\VXScribe\bin, starts it at every sign-in (Task Scheduler, or the Startup folder
when a task cannot be registered), registers the Chrome pairing helper, lists every
Chrome-family browser profile on the computer, and walks you through loading the extension in
the profiles you pick. Run it again to update in place.

Options (switches when run as a file; the VX_* environment variables also work under iex):
  -DryRun         VX_DRY_RUN=1        print what would be done; change nothing
  -Yes            VX_YES=1            no pauses
  -NoBrowser      VX_NO_BROWSER=1     don't open Chrome, Explorer or the pictures
  -Profiles <p>   VX_PROFILES=<p>     browser profiles to load VX Scribe in: all, none, or their
                                      numbers in the printed list (like 1,3 or 2-5); default all
                                      when unattended or with -Yes
  -RestartNow     VX_RESTART_NOW=1    don't wait for a running recording to end
  -AllowNoGoogle  VX_ALLOW_NO_GOOGLE=1  allow a build without the built-in Google sign-in app
Other settings: VX_REPO_URL, VX_REF, VX_BUILD_ENV_FILE, VX_CHROME_BIN, VX_CHROME_USER_DATA_DIR, VX_CHROME_CDP_PORT,
VX_RECORDING_WAIT_MIN, VX_INSTALL_NO_OPEN (see README.md).

VX_INSTALL_BASE is where the four install scripts are served from. The default is
https://raw.githubusercontent.com/jdgafx/vxscribe/main; for a fork, set it to https://raw.githubusercontent.com/<owner>/<repo>/<branch>.
#>
param(
    [switch]$DryRun,
    [switch]$Yes,
    [switch]$NoBrowser,
    [switch]$RestartNow,
    [switch]$AllowNoGoogle,
    [string]$Profiles = ''
)

$VX_INSTALL_BASE = if ($env:VX_INSTALL_BASE) { $env:VX_INSTALL_BASE } else { 'https://raw.githubusercontent.com/jdgafx/vxscribe/main' }

function Install-VXScribe {
    # A console wizard: Write-Host is what draws it. Nested helpers read the switches from this scope.
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingWriteHost', '', Justification = 'interactive console wizard')]
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSUseShouldProcessForStateChangingFunctions', '', Justification = 'internal helpers; -DryRun is the preview')]
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSReviewUnusedParameter', '', Justification = 'used by nested helper functions')]
    [Diagnostics.CodeAnalysis.SuppressMessageAttribute('PSAvoidUsingPositionalParameters', '', Justification = 'internal helpers')]
    [CmdletBinding()]
    param(
        [bool]$DryRun,
        [bool]$AssumeYes,
        [bool]$NoBrowser,
        [bool]$RestartNow,
        [bool]$AllowNoGoogle,
        [string]$ProfilesArg
    )
    $ErrorActionPreference = 'Stop'
    Set-StrictMode -Version 2

    $ExtensionId = 'ceoaaengebmlofhfbgihcbcpbpjoemak'
    $MinRustMinor = 85
    $TotalSteps = 8
    $script:Step = 0
    $script:Notes = New-Object System.Collections.Generic.List[string]
    $OnWindows = ($env:OS -eq 'Windows_NT')
    if (-not $OnWindows -and -not $DryRun) { throw 'install.ps1 is for Windows. On Linux and macOS use install.sh.' }
    $Interactive = (-not $AssumeYes) -and [Environment]::UserInteractive -and -not [Console]::IsInputRedirected
    # VX_INSTALL_NO_OPEN=1 (automatic when unattended): never open a window (pictures, Explorer, a browser).
    $NoOpen = (-not $Interactive) -or (@('1', 'true', 'yes') -contains "$env:VX_INSTALL_NO_OPEN".ToLower())

    # ------------------------------------------------------------------------------ paths
    $LocalAppData = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData/Local' }
    $UserProfile = if ($env:USERPROFILE) { $env:USERPROFILE } else { $HOME }
    $AppDir = Join-Path $LocalAppData 'VXScribe'
    $BinDir = Join-Path $AppDir 'bin'
    $Bin = Join-Path $BinDir 'vxscribe.exe'
    $ExtDir = Join-Path $AppDir 'extension'
    $SrcDir = Join-Path $AppDir 'src'
    $HostDir = Join-Path $AppDir 'native-host'
    $LogDir = Join-Path $AppDir 'logs'
    # The daemon keeps its data under HOME, which the wrappers below set to the user profile.
    $VxConfigDir = Join-Path $UserProfile '.config\universal-vxscribe'
    $VxDataDir = Join-Path $UserProfile '.local\share\universal-vxscribe'
    $TaskName = 'VX Scribe'
    $HostName = 'com.vxscribe.daemon'
    $HostRegistryKeys = @(
        'HKCU:\Software\Google\Chrome\NativeMessagingHosts',
        'HKCU:\Software\Chromium\NativeMessagingHosts',
        'HKCU:\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts',
        'HKCU:\Software\Microsoft\Edge\NativeMessagingHosts'
    )

    # ------------------------------------------------------------------------- console UI
    function Write-Rule { Write-Host ('-' * 78) -ForegroundColor DarkGray }
    function Write-Ok([string]$m) { Write-Host '  [ok] ' -ForegroundColor Green -NoNewline; Write-Host $m }
    function Write-Info([string]$m) { Write-Host '  [..] ' -ForegroundColor Cyan -NoNewline; Write-Host $m }
    function Write-Warn([string]$m) { Write-Host '  [!!] ' -ForegroundColor Yellow -NoNewline; Write-Host $m }
    function Add-Note([string]$m) { $script:Notes.Add($m) }
    function Stop-Install([string]$m) {
        Write-Host ''
        Write-Host "  [x] $m" -ForegroundColor Red
        if ($script:LogFile -and (Test-Path $script:LogFile)) { Write-Host "  Full log: $($script:LogFile)" }
        throw "VX Scribe install failed: $m"
    }
    function Get-Bar([int]$done) {
        $w = 30; $f = [int][Math]::Floor($done * $w / $TotalSteps)
        return '[' + ('#' * $f) + ('.' * ($w - $f)) + "] $done/$TotalSteps"
    }
    function Write-Step([string]$title) {
        $script:Step++
        Write-Host ''
        Write-Rule
        Write-Host (" Step {0} of {1}  {2}" -f $script:Step, $TotalSteps, $title) -ForegroundColor White -NoNewline
        Write-Host ('   ' + (Get-Bar ($script:Step - 1))) -ForegroundColor DarkGray
        Write-Rule
        Write-Progress -Activity 'Installing VX Scribe' -Status $title -PercentComplete ([int](($script:Step - 1) * 100 / $TotalSteps))
    }
    function Wait-Enter([string]$prompt = 'Press Enter to continue') {
        if ($Interactive) { [void](Read-Host "`n  $prompt") }
    }
    function Invoke-Action([string]$description, [scriptblock]$action) {
        if ($DryRun) { Write-Host "    [dry-run] $description" -ForegroundColor DarkGray; return }
        & $action
    }
    function Test-Command([string]$name) { return [bool](Get-Command $name -ErrorAction SilentlyContinue) }
    function Update-PathFromRegistry {
        if (-not $OnWindows) { return }
        $machine = [Environment]::GetEnvironmentVariable('Path', 'Machine')
        $user = [Environment]::GetEnvironmentVariable('Path', 'User')
        $env:Path = "$machine;$user;$(Join-Path $UserProfile '.cargo\bin')"
    }

    # Run a program with its output in the log and a live progress line.
    function Invoke-Logged([string]$label, [string]$file, [string[]]$arguments, [string]$workDir) {
        if ($DryRun) { Write-Host "    [dry-run] $file $($arguments -join ' ')" -ForegroundColor DarkGray; return }
        $out = "$($script:LogFile).out"; $err = "$($script:LogFile).err"
        Add-Content -Path $script:LogFile -Value "`n> $file $($arguments -join ' ')"
        $start = Get-Date
        $p = Start-Process -FilePath $file -ArgumentList $arguments -WorkingDirectory $workDir -NoNewWindow -PassThru `
            -RedirectStandardOutput $out -RedirectStandardError $err
        while (-not $p.HasExited) {
            $last = ''
            if (Test-Path $err) { $last = Get-Content $err -Tail 1 -ErrorAction SilentlyContinue }
            $secs = [int]((Get-Date) - $start).TotalSeconds
            Write-Progress -Id 1 -ParentId 0 -Activity $label -Status ("{0}s  {1}" -f $secs, $last)
            Start-Sleep -Milliseconds 500
        }
        $p.WaitForExit()
        Write-Progress -Id 1 -Activity $label -Completed
        foreach ($f in @($out, $err)) {
            if (Test-Path $f) { Get-Content $f | Add-Content -Path $script:LogFile; Remove-Item $f -Force }
        }
        if ($p.ExitCode -ne 0) {
            Write-Host "  [x] $label failed (exit $($p.ExitCode)). Last lines of the log:" -ForegroundColor Red
            Get-Content $script:LogFile -Tail 30 | ForEach-Object { Write-Host "    $_" }
            Stop-Install "$label failed"
        }
        Write-Ok ("{0} ({1}s)" -f $label, [int]((Get-Date) - $start).TotalSeconds)
    }

    # ------------------------------------------------------------------------- daemon state
    function Get-DaemonPort {
        $cfg = Join-Path $VxConfigDir 'config.json'
        if (Test-Path $cfg) {
            try {
                $bind = (Get-Content $cfg -Raw | ConvertFrom-Json).bind_addr
                if ($bind -match ':(\d+)$') { return [int]$Matches[1] }
            } catch { Write-Verbose "config.json unreadable: $_" }
        }
        return 47821
    }
    function Get-DaemonHealth {
        $tokenFile = Join-Path $VxConfigDir 'owner_token'
        if (-not (Test-Path $tokenFile)) { return $null }
        $token = (Get-Content $tokenFile -Raw).Trim()
        try {
            return Invoke-RestMethod -Uri "http://127.0.0.1:$(Get-DaemonPort)/api/health" -Headers @{ Authorization = "Bearer $token" } -TimeoutSec 3
        } catch { return $null }
    }
    function Test-Recording {
        $h = Get-DaemonHealth
        return ($null -ne $h -and $h.recording_active -eq $true)
    }
    function Test-DaemonUp {
        try {
            $r = Invoke-WebRequest -Uri "http://127.0.0.1:$(Get-DaemonPort)/" -UseBasicParsing -TimeoutSec 2
            return ($r.StatusCode -eq 200)
        } catch { return $false }
    }

    # ------------------------------------------------------------------------- dependencies
    function Install-WingetPackage([string]$id, [string]$what, [string[]]$extra = @()) {
        if (-not (Test-Command 'winget')) {
            Stop-Install "winget is missing. Install 'App Installer' from the Microsoft Store, then run this again (needed for $what)."
        }
        $wingetArgs = @('install', '--id', $id, '-e', '--silent', '--accept-package-agreements', '--accept-source-agreements') + $extra
        Invoke-Logged "Installing $what (winget $id)" 'winget' $wingetArgs $env:TEMP
        Update-PathFromRegistry
    }

    function Test-VcTool {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (-not (Test-Path $vswhere)) { return $false }
        $path = & $vswhere -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        return [bool]$path
    }

    function Get-RustMinor {
        if (-not (Test-Command 'rustc')) { return -1 }
        $v = & rustc --version
        if ($v -match '^rustc 1\.(\d+)') { return [int]$Matches[1] }
        return -1
    }

    function Confirm-Toolchain {
        Update-PathFromRegistry
        if (Test-Command 'git') { Write-Ok 'Git is installed' } else { Install-WingetPackage 'Git.Git' 'Git' }
        if ($DryRun -or (Test-VcTool)) { Write-Ok 'Visual Studio C++ Build Tools: checked' }
        else {
            Install-WingetPackage 'Microsoft.VisualStudio.2022.BuildTools' 'the Visual Studio C++ Build Tools (several GB, takes a while)' `
                @('--override', '--quiet --wait --norestart --nocache --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended')
            if (-not (Test-VcTool)) { Stop-Install 'The Visual Studio C++ Build Tools did not install. Install "Desktop development with C++" from https://visualstudio.microsoft.com/visual-cpp-build-tools/ and run this again.' }
        }
        if (-not (Test-Command 'rustup')) { Install-WingetPackage 'Rustlang.Rustup' 'Rust (rustup)' }
        if (-not $DryRun) {
            if ((Get-RustMinor) -lt $MinRustMinor) {
                Invoke-Logged 'Installing the stable Rust toolchain' 'rustup' @('default', 'stable') $env:TEMP
                Invoke-Logged 'Updating Rust' 'rustup' @('update', 'stable') $env:TEMP
            }
            if ((Get-RustMinor) -lt $MinRustMinor) { Stop-Install "Rust 1.$MinRustMinor or newer is needed." }
            Write-Ok ("Rust is ready ({0})" -f (& rustc --version))
        } else { Write-Ok 'Rust: checked' }
        $nodeOk = $false
        if (Test-Command 'node') {
            $nv = & node --version
            if ($nv -match '^v(\d+)' -and [int]$Matches[1] -ge 18) { $nodeOk = $true }
        }
        if ($nodeOk) { Write-Ok "Node $(& node --version) is installed" } else { Install-WingetPackage 'OpenJS.NodeJS.LTS' 'Node.js LTS' }
        if (-not $DryRun -and -not (Test-Command 'npm')) { Stop-Install 'npm is not on PATH after installing Node.js. Open a new PowerShell window and run this again.' }
    }

    # ------------------------------------------------------------------------- source
    function Get-Source {
        $here = $null
        if ($PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot 'Cargo.toml')) -and (Test-Path (Join-Path $PSScriptRoot 'extension\manifest.json'))) {
            $here = $PSScriptRoot
        }
        if ($here) { Write-Ok "Building from this checkout: $here"; return $here }
        $url = $env:VX_REPO_URL; $ref = $env:VX_REF
        if (-not $url -and $VX_INSTALL_BASE -match '^https://raw\.githubusercontent\.com/([^/]+)/([^/]+)/([^/]+)') {
            $url = "https://github.com/$($Matches[1])/$($Matches[2]).git"
            if (-not $ref) { $ref = $Matches[3] }
        }
        if (-not $ref) { $ref = 'main' }
        if (-not $url) {
            Stop-Install "This installer is not hosted yet, so it does not know where the VX Scribe source is. Set `$env:VX_REPO_URL to the repository's git URL (and `$env:VX_REF to a branch), or run .\install.ps1 from a checkout."
        }
        if (Test-Path (Join-Path $SrcDir '.git')) {
            Invoke-Logged "Updating the source ($ref)" 'git' @('-C', $SrcDir, 'fetch', '--depth', '1', 'origin', $ref) $AppDir
            Invoke-Logged 'Checking out' 'git' @('-C', $SrcDir, 'checkout', '-q', '-f', 'FETCH_HEAD') $AppDir
        } else {
            Invoke-Action "mkdir $AppDir" { New-Item -ItemType Directory -Force -Path $AppDir | Out-Null }
            Invoke-Logged "Downloading the source ($url, $ref)" 'git' @('clone', '--depth', '1', '--branch', $ref, $url, $SrcDir) $AppDir
        }
        Write-Ok "Source ready: $SrcDir"
        return $SrcDir
    }

    # ------------------------------------------------------------------------- Google build env
    function Set-GoogleBuildEnv {
        if ($env:VXSCRIBE_GOOGLE_CLIENT_ID -and $env:VXSCRIBE_GOOGLE_CLIENT_SECRET) {
            Write-Info 'Building with the built-in Google sign-in app (values come from the environment, never printed)'
            return
        }
        if ($env:VX_BUILD_ENV_FILE) {
            if (-not (Test-Path $env:VX_BUILD_ENV_FILE)) { Stop-Install "VX_BUILD_ENV_FILE cannot be read: $($env:VX_BUILD_ENV_FILE)" }
            foreach ($name in @('VXSCRIBE_GOOGLE_CLIENT_ID', 'VXSCRIBE_GOOGLE_CLIENT_SECRET')) {
                $line = Get-Content $env:VX_BUILD_ENV_FILE | Where-Object { $_ -match "^\s*(export\s+)?$name=" } | Select-Object -Last 1
                if (-not $line) { Stop-Install "$($env:VX_BUILD_ENV_FILE) has no $name= line" }
                $value = ($line -replace '^[^=]*=', '').Trim().Trim('"').Trim("'")
                Set-Item -Path "Env:$name" -Value $value
            }
            Write-Info 'Building with the built-in Google sign-in app (values read from VX_BUILD_ENV_FILE, never printed)'
            return
        }
        if ((Test-Path $Bin) -and (Select-String -Path $Bin -Pattern 'apps.googleusercontent.com' -SimpleMatch -Quiet) -and -not $AllowNoGoogle) {
            Stop-Install "The installed $Bin has a built-in Google sign-in app and this build would not. Set VXSCRIBE_GOOGLE_CLIENT_ID and VXSCRIBE_GOOGLE_CLIENT_SECRET (or VX_BUILD_ENV_FILE), or allow it with VX_ALLOW_NO_GOOGLE=1."
        }
        $env:VXSCRIBE_ALLOW_NO_GOOGLE = '1'
        Write-Info 'Building without a built-in Google sign-in app (Connect Google asks for one in Settings > Sign-in apps)'
        Add-Note 'This build has no built-in Google sign-in app. Add one in Settings > Sign-in apps, or rebuild with VXSCRIBE_GOOGLE_CLIENT_ID and VXSCRIBE_GOOGLE_CLIENT_SECRET set.'
    }

    # ------------------------------------------------------------------------- install pieces
    function Wait-Idle {
        if ($DryRun) { Write-Host '  (dry-run) would wait here for a running recording to end'; return }
        if (-not (Test-Recording)) { return }
        if ($RestartNow) { Write-Warn 'A recording is running; restarting anyway. The daemon finishes it when it starts again.'; return }
        $waitMin = if ($env:VX_RECORDING_WAIT_MIN) { [int]$env:VX_RECORDING_WAIT_MIN } else { 180 }
        $deadline = (Get-Date).AddMinutes($waitMin); $start = Get-Date
        Write-Info "A recording is running. The daemon is replaced only after it ends (waiting up to $waitMin min; -RestartNow skips this)."
        while (Test-Recording) {
            if ((Get-Date) -gt $deadline) { Stop-Install "A recording is still running after $waitMin minutes. Nothing was replaced. Run the installer again when it has ended." }
            Write-Progress -Id 1 -Activity 'Waiting for the recording to end' -Status ("{0} min" -f [int]((Get-Date) - $start).TotalMinutes)
            Start-Sleep -Seconds 15
        }
        Write-Progress -Id 1 -Activity 'Waiting for the recording to end' -Completed
        Write-Ok 'The recording ended'
    }

    function Stop-Daemon {
        Invoke-Action "Stop-ScheduledTask '$TaskName'; stop vxscribe.exe" {
            if (Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue) { Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue }
            Get-Process -Name 'vxscribe' -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $Bin } | Stop-Process -Force
            Start-Sleep -Seconds 1
        }
    }

    function Write-Wrapper {
        # Windows sets no HOME; the daemon keeps its data under HOME, so the wrappers set it.
        $serveCmd = Join-Path $BinDir 'vxscribe-serve.cmd'
        $hostCmd = Join-Path $BinDir 'vxscribe-extension-host.cmd'
        $vbs = Join-Path $BinDir 'vxscribe-hidden.vbs'
        Invoke-Action "write $serveCmd, $hostCmd, $vbs" {
            Set-Content -Path $serveCmd -Encoding ASCII -Value "@echo off`r`nif not defined HOME set `"HOME=%USERPROFILE%`"`r`n`"%~dp0vxscribe.exe`" serve %*`r`n"
            Set-Content -Path $hostCmd -Encoding ASCII -Value "@echo off`r`nif not defined HOME set `"HOME=%USERPROFILE%`"`r`n`"%~dp0vxscribe.exe`" extension-host %*`r`n"
            # Starts the daemon with no console window.
            Set-Content -Path $vbs -Encoding ASCII -Value "CreateObject(`"WScript.Shell`").Run `"`"`"`" & `"$serveCmd`" & `"`"`"`", 0, False`r`n"
        }
        return @{ Serve = $serveCmd; Host = $hostCmd; Vbs = $vbs }
    }

    function Register-Autostart([string]$vbs) {
        $registered = $false
        if ($DryRun) { Write-Host "    [dry-run] Register-ScheduledTask '$TaskName' (at sign-in: wscript.exe `"$vbs`")" -ForegroundColor DarkGray; return 'task' }
        try {
            $user = "$env:USERDOMAIN\$env:USERNAME"
            $action = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument "`"$vbs`""
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $user
            $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero) -StartWhenAvailable
            $principal = New-ScheduledTaskPrincipal -UserId $user -LogonType Interactive -RunLevel Limited
            Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $settings -Principal $principal -Force | Out-Null
            $registered = $true
            Write-Ok "Task Scheduler task '$TaskName' starts VX Scribe at every sign-in"
        } catch {
            Write-Warn "Could not register a scheduled task ($($_.Exception.Message)); using the Startup folder instead."
        }
        $startupLink = Join-Path ([Environment]::GetFolderPath('Startup')) 'VX Scribe.lnk'
        if ($registered) {
            if (Test-Path $startupLink) { Remove-Item $startupLink -Force }
            return 'task'
        }
        $shell = New-Object -ComObject WScript.Shell
        $lnk = $shell.CreateShortcut($startupLink)
        $lnk.TargetPath = 'wscript.exe'
        $lnk.Arguments = "`"$vbs`""
        $lnk.WorkingDirectory = $BinDir
        $lnk.Description = 'VX Scribe daemon'
        $lnk.Save()
        Write-Ok "Startup folder shortcut starts VX Scribe at every sign-in ($startupLink)"
        return 'startup'
    }

    function Start-Daemon([string]$mode, [string]$vbs) {
        Invoke-Action 'start the daemon' {
            if ($mode -eq 'task') { Start-ScheduledTask -TaskName $TaskName }
            else { Start-Process -FilePath 'wscript.exe' -ArgumentList "`"$vbs`"" }
        }
    }

    function Wait-Healthy {
        for ($i = 0; $i -lt 40; $i++) { if (Test-DaemonUp) { return $true }; Start-Sleep -Milliseconds 500 }
        return $false
    }

    function Register-NativeHost([string]$hostCmd) {
        $manifest = Join-Path $HostDir "$HostName.json"
        $json = [ordered]@{
            name            = $HostName
            description     = 'VX Scribe daemon pairing for the VX Scribe Chrome extension'
            path            = $hostCmd
            type            = 'stdio'
            allowed_origins = @("chrome-extension://$ExtensionId/")
        } | ConvertTo-Json
        Invoke-Action "write $manifest and register it for Chrome, Chromium, Brave and Edge (HKCU)" {
            New-Item -ItemType Directory -Force -Path $HostDir | Out-Null
            # No byte-order mark (Set-Content -Encoding UTF8 writes one on Windows PowerShell 5.1).
            [IO.File]::WriteAllText($manifest, $json, (New-Object System.Text.UTF8Encoding $false))
            foreach ($base in $HostRegistryKeys) {
                $key = "$base\$HostName"   # string join: Join-Path needs the HKCU drive to exist
                New-Item -Path $key -Force | Out-Null
                Set-Item -Path $key -Value $manifest
            }
        }
        Write-Ok "Chrome pairing helper registered (extension $ExtensionId)"
    }

    function Show-Picture([string]$path) {
        if (-not (Test-Path $path)) { Write-Warn "picture missing: $path"; return }
        if (-not $NoOpen -and -not $NoBrowser -and -not $DryRun) {
            Start-Process -FilePath $path
            Write-Host '  (opened in your picture viewer)' -ForegroundColor DarkGray
        }
        Write-Host "  Picture: $path"
    }

    # ------------------------------------------------------------------ browser profiles
    # Chrome loads an extension that is not from the Chrome Web Store only when the user clicks
    # Load unpacked on chrome://extensions. For each profile picked here the wizard opens a
    # window in the profile (chrome://extensions itself, with Developer mode turned on, when the
    # browser already has a DevTools port for it; Chrome ignores chrome:// addresses on its
    # command line), puts the folder path on the clipboard, and reads the profile's Preferences
    # (read-only) until VX Scribe shows up there or the user skips it. The pairing helper is in
    # the registry for each browser, which covers every one of its folders.

    # "all" (or nothing), "none", or numbers and ranges like "1,3" or "2-5".
    function ConvertTo-ProfilePick([string]$answer, [int]$total) {
        $a = ("$answer".Trim().ToLower()) -replace ',', ' '
        if ($a -eq '' -or $a -eq 'all') { return @{ Ok = $true; Picks = @(if ($total -gt 0) { 1..$total }) } }
        if ($a -eq 'none' -or $a -eq 'skip') { return @{ Ok = $true; Picks = @() } }
        $picked = New-Object System.Collections.Generic.List[int]
        foreach ($part in @($a -split '\s+' | Where-Object { $_ })) {
            if ($part -match '^(\d+)-(\d+)$') { $lo = [int]$Matches[1]; $hi = [int]$Matches[2] }
            elseif ($part -match '^\d+$') { $lo = [int]$part; $hi = $lo }
            else { return @{ Ok = $false } }
            if ($lo -lt 1 -or $hi -gt $total -or $lo -gt $hi) { return @{ Ok = $false } }
            foreach ($i in $lo..$hi) { $picked.Add($i) }
        }
        if ($picked.Count -eq 0) { return @{ Ok = $false } }
        return @{ Ok = $true; Picks = @($picked | Sort-Object -Unique) }
    }

    function Show-ProfileWizard([string]$src) {
        $tool = Join-Path $src 'installer\tools\browser-profiles.mjs'
        $assets = Join-Path $src 'installer\assets'
        if ($DryRun -and -not (Test-Command 'node')) {
            Write-Host '  (dry-run) would list every Chrome, Chromium, Brave, Edge and Vivaldi profile here and'
            Write-Host '  walk you through Load unpacked in the ones you pick.'
            return
        }
        if (-not (Test-Path $tool)) { Stop-Install "Missing $tool" }
        $listArgs = @($tool, 'list', '--tsv', '--ext', $ExtDir)
        if ($env:VX_CHROME_USER_DATA_DIR) { $listArgs += @('--dir', $env:VX_CHROME_USER_DATA_DIR) }
        $lines = @(& node @listArgs | Where-Object { $_ })
        if ($LASTEXITCODE -ne 0) { Stop-Install "Could not list the browser profiles ($tool)" }
        $rows = @(foreach ($l in $lines) {
            $f = $l -split "`t"
            [pscustomobject]@{ N = $f[0]; Browser = $f[1]; Dir = $f[3]; Profile = $f[4]; Name = $f[5]; Account = $f[6]; Vx = $f[7]; Running = $f[8]; Port = $f[9]; Ext = $f[10]; VxDir = $f[11] }
        })
        if ($rows.Count -eq 0) {
            Write-Warn 'No Chrome, Chromium, Brave, Edge or Vivaldi profile was found on this computer.'
            Write-Host "  Open your browser once, then run this installer again; or load $ExtDir yourself:"
            Write-Host '  chrome://extensions > Developer mode > Load unpacked.'
            Add-Note 'No browser profile was found, so VX Scribe was not loaded in a browser.'
            return
        }
        Write-Host '  Browser profiles on this computer:'
        Write-Host ''
        foreach ($r in $rows) {
            $signed = if ($r.Account -eq '-') { 'not signed in' } else { $r.Account }
            $state = switch -Wildcard ($r.Vx) { 'enabled-other-folder' { "VX loaded (from $($r.VxDir))" } 'enabled' { 'VX loaded' } 'disabled*' { 'VX switched off' } 'session*' { 'VX for this session only' } default { 'VX not loaded' } }
            if ($r.Running -eq 'running') { $state += ', running' }
            if ($r.Port -ne '-') { $state += " (DevTools port $($r.Port))" }
            Write-Host ('  {0,3}. ' -f $r.N) -NoNewline
            Write-Host $r.Browser -ForegroundColor White -NoNewline
            Write-Host " - $($r.Name) [$($r.Profile)] - $signed - $state"
            Write-Host "       $($r.Dir)" -ForegroundColor DarkGray
        }
        Write-Host ''

        $answer = $ProfilesArg
        $choice = $null
        if (-not $answer -and $Interactive) {
            while ($true) {
                $reply = Read-Host '  Load VX Scribe in which profiles? numbers (1,3 or 2-5), all, or none [all]'
                $choice = ConvertTo-ProfilePick $reply $rows.Count
                if ($choice.Ok) { break }
                Write-Warn "Type numbers from 1 to $($rows.Count) (like 1,3 or 2-5), all, or none."
            }
        } else {
            if (-not $answer) { $answer = 'all' }
            $choice = ConvertTo-ProfilePick $answer $rows.Count
            if (-not $choice.Ok) { Stop-Install "-Profiles $($answer): use all, none, or numbers from 1 to $($rows.Count) (like 1,3 or 2-5)" }
        }
        if ($choice.Picks.Count -eq 0) { Write-Info "No profile picked. Later: chrome://extensions > Developer mode > Load unpacked > $ExtDir"; return }

        $results = New-Object System.Collections.Generic.List[string]
        $picturesShown = $false
        foreach ($n in $choice.Picks) {
            $r = $rows[$n - 1]
            $label = "$($r.Browser) - $($r.Name) [$($r.Profile)]"
            Write-Host ''
            Write-Host "  $label" -ForegroundColor White
            Write-Host "  $($r.Dir)" -ForegroundColor DarkGray
            if ($r.Vx -like 'enabled*') {
                Write-Ok 'VX Scribe is already loaded here'
                if ($r.Vx -eq 'enabled-other-folder') { Write-Host "  (from $($r.VxDir); updates go to $($r.Ext): Remove it on chrome://extensions and Load unpacked that folder to get them)" }
                $results.Add("[ok] $($label): already loaded"); continue
            }
            if (-not $picturesShown) {
                $picturesShown = $true
                Write-Host '  In each profile, on chrome://extensions:'
                Write-Host '  1. Developer mode on (the switch at the top right; done for you when the browser has a DevTools port)' -ForegroundColor White
                Show-Picture (Join-Path $assets '01-developer-mode.png')
                Wait-Enter 'Press Enter for the next picture'
                Write-Host '  2. Click Load unpacked and choose the folder the wizard names (it is on your clipboard)' -ForegroundColor White
                Show-Picture (Join-Path $assets '02-load-unpacked.png')
                Write-Host ''
            }
            if ($r.Vx -like 'disabled*') { Write-Host '  VX Scribe is loaded here but switched off: switch it on in the list on chrome://extensions.' }
            if (-not $NoBrowser -and -not $NoOpen -and -not $DryRun) {
                & node $tool open --dir $r.Dir --profile $r.Profile | ForEach-Object { Write-Host "    $_" }
                Set-Clipboard -Value $r.Ext
                Write-Ok 'The folder path is on your clipboard'
            } elseif ($DryRun) {
                & node $tool open --dry-run --dir $r.Dir --profile $r.Profile | ForEach-Object { Write-Host "    [dry-run] $_" -ForegroundColor DarkGray }
            } else {
                Write-Host '  Open this profile yourself (nothing was opened: -NoBrowser, VX_INSTALL_NO_OPEN=1 or unattended).'
            }
            Write-Host '  In this profile''s window go to chrome://extensions (type it in the address bar), turn on'
            Write-Host '  Developer mode, click Load unpacked, and in the folder picker click the address bar,'
            Write-Host '  press Ctrl+V, then Enter, then Select Folder:'
            Write-Host "      $($r.Ext)" -ForegroundColor White
            if ($DryRun) { $results.Add("[..] $($label): (dry-run)"); continue }
            if (-not $Interactive) {
                $msg = & node $tool check --dir $r.Dir --profile $r.Profile --ext $r.Ext
                if ($LASTEXITCODE -eq 0) { Write-Ok "$msg"; $results.Add("[ok] $($label): loaded") }
                else {
                    Write-Info "$msg"
                    $results.Add("[..] $($label): not loaded yet")
                    Add-Note "$label ($($r.Dir)): not loaded yet. chrome://extensions > Developer mode > Load unpacked > $($r.Ext)"
                }
                continue
            }
            while ($true) {
                $reply = Read-Host "`n  Press Enter when VX Scribe shows in the list (or type s and Enter to skip this profile)"
                if ("$reply".Trim().ToLower() -in @('s', 'skip')) {
                    Write-Info "Skipped. Later: chrome://extensions in this profile > Developer mode > Load unpacked > $($r.Ext)"
                    $results.Add("[..] $($label): skipped")
                    Add-Note "$label ($($r.Dir)): skipped. chrome://extensions > Developer mode > Load unpacked > $($r.Ext)"
                    break
                }
                Write-Host '  Checking the profile (Chrome saves it within a few seconds) ...'
                $msg = & node $tool check --dir $r.Dir --profile $r.Profile --ext $r.Ext --wait 15
                if ($LASTEXITCODE -eq 0) { Write-Ok "$msg"; $results.Add("[ok] $($label): loaded"); break }
                Write-Warn "$msg"
                Write-Host "  Make sure you are in the window for $($r.Name), then Load unpacked $($r.Ext)."
            }
        }
        Write-Host ''
        Write-Host '  Profiles' -ForegroundColor White
        foreach ($x in $results) { Write-Host "  $x" }
        Write-Host ''
        Write-Host '  Pin VX Scribe from the puzzle-piece menu and click it. Leave Developer mode on: with it off,'
        Write-Host '  Chrome''s Safety Check calls VX Scribe "may be unsafe" (it says that of every extension that'
        Write-Host '  is not from the Chrome Web Store); keep it, do not click Remove.'
    }

    # ======================================================================== the wizard
    Write-Rule
    Write-Host '  VX Scribe installer  (Windows)' -ForegroundColor White
    Write-Rule
    Write-Host @"

  This sets up VX Scribe, the botless meeting scribe, in $TotalSteps steps:
    1. tools: Git, Rust, Node.js and the C++ build tools (only what is missing)
    2. the source code
    3. build the vxscribe daemon          4. build the Chrome extension
    5. install vxscribe                   6. start it now and at every sign-in
    7. pair Chrome with the daemon        8. load the extension in your browser profiles

"@
    Write-Host '  Before you start, about Chrome:' -ForegroundColor White
    Write-Host @"
  At the end the installer lists every Chrome, Chromium, Brave, Edge and Vivaldi
  profile on this computer, and you pick the ones to use VX Scribe in. For each
  one it opens a window in that profile. There you go to chrome://extensions, turn
  on Developer mode and click Load unpacked; the folder path is on your clipboard.
  Chrome does not let any script do this click for you (its rule for extensions
  that are not from the Chrome Web Store). The installer then checks that the
  profile has VX Scribe before it moves on, or you skip that profile.

  Your Deepgram API key is asked for later, by the extension's first-run screen,
  not by this installer.

  Building takes a while the first time. Your recordings are never touched.
"@
    if ($DryRun) { Write-Host '  DRY RUN: nothing will be changed.' -ForegroundColor Yellow }
    Wait-Enter 'Press Enter to start (Ctrl+C to cancel)'

    if ($DryRun) { $script:LogFile = [IO.Path]::GetTempFileName() }
    else {
        New-Item -ItemType Directory -Force -Path $LogDir | Out-Null
        $script:LogFile = Join-Path $LogDir ("install-{0}.log" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
        Set-Content -Path $script:LogFile -Value "VX Scribe install $(Get-Date -Format o)"
    }

    Write-Step 'Tools: Git, Rust, Node.js, C++ build tools'
    Confirm-Toolchain
    Set-GoogleBuildEnv

    Write-Step 'Source code'
    $src = Get-Source

    Write-Step 'Build the vxscribe daemon'
    Invoke-Logged 'cargo build --release -p vx-app' 'cargo' @('build', '--release', '--locked', '-p', 'vx-app') $src
    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $src 'target' }
    $built = Join-Path $targetDir 'release\vxscribe.exe'
    if (-not $DryRun) {
        if (-not (Test-Path $built)) { Stop-Install "The build finished but $built is missing." }
        Write-Ok "Built $(& $built --version)"
    }

    Write-Step 'Build the Chrome extension'
    Invoke-Logged 'npm run build (extension)' 'cmd.exe' @('/c', 'npm', 'run', 'build') (Join-Path $src 'extension')
    Invoke-Action "copy extension\dist to $ExtDir" {
        $dist = Join-Path $src 'extension\dist'
        if (-not (Test-Path (Join-Path $dist 'manifest.json'))) { Stop-Install 'The extension build did not produce extension\dist\manifest.json' }
        New-Item -ItemType Directory -Force -Path $ExtDir | Out-Null
        # Same folder every time, so Chrome keeps finding it; its Reload button picks up updates.
        Get-ChildItem -Path $ExtDir -Force | Remove-Item -Recurse -Force
        Copy-Item -Path (Join-Path $dist '*') -Destination $ExtDir -Recurse -Force
    }
    Write-Ok "Extension ready to load: $ExtDir"

    Write-Step 'Install vxscribe'
    Wait-Idle
    Stop-Daemon
    Invoke-Action "install $built -> $Bin" {
        New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
        if (Test-Path $Bin) { Copy-Item $Bin (Join-Path $BinDir 'vxscribe.prev.exe') -Force; Write-Info 'Kept the previous daemon as vxscribe.prev.exe' }
        Copy-Item $built $Bin -Force
    }
    $wrappers = Write-Wrapper
    Invoke-Action "add $BinDir to your PATH" {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not $userPath) { $userPath = '' }
        if (($userPath -split ';') -notcontains $BinDir) {
            [Environment]::SetEnvironmentVariable('Path', (($userPath.TrimEnd(';') + ";$BinDir").TrimStart(';')), 'User')
            Add-Note "$BinDir was added to your PATH; open a new window to run vxscribe by name."
        }
    }
    Write-Ok "Installed $Bin"

    Write-Step 'Start VX Scribe now and at every sign-in'
    $mode = Register-Autostart $wrappers.Vbs
    Start-Daemon $mode $wrappers.Vbs
    if (-not $DryRun) {
        if (-not (Wait-Healthy)) {
            $prev = Join-Path $BinDir 'vxscribe.prev.exe'
            if (Test-Path $prev) {
                Stop-Daemon
                Copy-Item $prev $Bin -Force
                Start-Daemon $mode $wrappers.Vbs
                Stop-Install 'The new daemon did not start. The previous one is back in place.'
            }
            Stop-Install "The daemon did not start. Run `"$($wrappers.Serve)`" in a terminal to see why."
        }
        Write-Ok "The daemon is running on http://127.0.0.1:$(Get-DaemonPort)"
    }

    Write-Step 'Pair Chrome with the daemon'
    Register-NativeHost $wrappers.Host

    Write-Step 'Load the extension in your browser profiles'
    Show-ProfileWizard $src

    Write-Progress -Activity 'Installing VX Scribe' -Completed
    Write-Host ''
    Write-Rule
    Write-Host ("  VX Scribe is installed   " + (Get-Bar $TotalSteps)) -ForegroundColor Green
    Write-Rule
    $health = Get-DaemonHealth
    $keyNote = ''
    if ($null -ne $health -and $health.deepgram_key_ready -eq $true) { $keyNote = ' (The daemon already found a Deepgram key on this computer.)' }
    Write-Host @"

  Daemon       $Bin  (running, starts at sign-in)
  Dashboard    http://127.0.0.1:$(Get-DaemonPort)
  Extension    $ExtDir
  Recordings   $VxDataDir\recordings
  Meetings     $VxDataDir\meetings  (transcripts and notes)
  Settings     $VxConfigDir
  Install log  $($script:LogFile)

  Next: click the VX Scribe icon in Chrome. Its first-run screen asks for your
  Deepgram API key; this installer does not ask for it.$keyNote

  Update: run this installer again.   Uninstall: irm $VX_INSTALL_BASE/uninstall.ps1 | iex
  (uninstall keeps your recordings unless you ask it to purge them)
"@
    if ($script:Notes.Count -gt 0) {
        Write-Host '  Notes' -ForegroundColor White
        foreach ($n in $script:Notes) { Write-Host "  - $n" }
    }
}

function Test-EnvFlag([string]$name) { return @('1', 'true', 'yes') -contains ("$([Environment]::GetEnvironmentVariable($name))".ToLower()) }

Install-VXScribe `
    -DryRun ($DryRun -or (Test-EnvFlag 'VX_DRY_RUN')) `
    -AssumeYes ($Yes -or (Test-EnvFlag 'VX_YES')) `
    -NoBrowser ($NoBrowser -or (Test-EnvFlag 'VX_NO_BROWSER')) `
    -RestartNow ($RestartNow -or (Test-EnvFlag 'VX_RESTART_NOW')) `
    -AllowNoGoogle ($AllowNoGoogle -or (Test-EnvFlag 'VX_ALLOW_NO_GOOGLE')) `
    -ProfilesArg $(if ($Profiles) { $Profiles } else { "$env:VX_PROFILES" })
