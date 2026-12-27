# Run with: pwsh -NoProfile -File .github/tests/test_updaters.ps1
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
$testRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('flyplayer-tests-' + [guid]::NewGuid().ToString('N'))
$savedTemp = $env:TEMP
$savedLocalAppData = $env:LOCALAPPDATA
$savedAppData = $env:APPDATA
$testState = @{}

function Assert($condition, $message) {
    if (-not $condition) { throw $message }
}
function Invoke-RestMethod($Uri, $Headers, $TimeoutSec) {
    Assert ($Uri -eq 'https://api.github.com/repos/flyster67/FlyPlayer/releases/latest') 'Wrong release URL.'
    Assert ($Headers['User-Agent'] -eq $testState.expectedAgent) 'Wrong User-Agent.'
    return [pscustomobject]@{
        tag_name = 'v2.0.0'
        assets = @([pscustomobject]@{ name = 'FlyPlayer-windows-x86_64.zip'; browser_download_url = 'https://example.test/release.zip' })
    }
}
function Invoke-WebRequest($Uri, $OutFile, [switch]$UseBasicParsing, $TimeoutSec) {
    Assert ($Uri -eq 'https://example.test/release.zip') 'Wrong download URL.'
    if ($testState.emptyDownload) {
        [System.IO.File]::WriteAllBytes($OutFile, [byte[]]@())
    } else {
        Copy-Item -LiteralPath $testState.archive -Destination $OutFile
    }
}
function Get-Process($Name, $ErrorAction, $Id) {
    if ($Id) {
        Assert ($Id -eq 404 -and $testState.waited) 'Parent exit checked before waiting.'
        if ($testState.timeout) { [pscustomobject]@{ Id = $Id } }
        return
    }
    $names = @($Name)
    if (($names -join ',') -eq 'flyplayer') {
        [pscustomobject]@{ Id = 101; Path = (Join-Path $testState.target 'flyplayer.exe') }
        [pscustomobject]@{ Id = 202; Path = (Join-Path ($testState.target + '-other') 'flyplayer.exe') }
        [pscustomobject]@{ Id = 303; Path = $null }
    } elseif (($names -join ',') -eq 'ffmpeg,yt-dlp') {
        [pscustomobject]@{ Id = 102; Path = (Join-Path $testState.target 'ffmpeg.exe') }
        [pscustomobject]@{ Id = 103; Path = (Join-Path $testState.target 'yt-dlp.exe') }
        [pscustomobject]@{ Id = 203; Path = (Join-Path ($testState.target + '-other') 'ffmpeg.exe') }
        [pscustomobject]@{ Id = 304; Path = $null }
    } else {
        Assert $false "Wrong process name: $($names -join ',')"
    }
}
function Stop-Process {
    param([Parameter(ValueFromPipeline)]$InputObject, [switch]$Force)
    process { $testState.stopped += $InputObject.Id }
}
function Wait-Process {
    param([Parameter(ValueFromPipeline)]$InputObject, $Id, $Timeout)
    process {
        if ($Id) {
            Assert ($Id -eq 404 -and $Timeout -eq 15) 'Wrong parent wait.'
            if ($testState.status) {
                Assert ($testState.status.ToString().Trim() -ceq 'FLYPLAYER_READY') 'Waited before notifying the UI.'
            }
            $testState.waited = $true
        } else {
            Assert (($InputObject.Id -in @(101, 102, 103)) -and $Timeout -eq 5) 'Wrong stopped process wait.'
        }
    }
}
function Start-Process($FilePath, $WorkingDirectory) {
    Assert ($FilePath -eq (Join-Path $testState.target 'flyplayer.exe')) 'Wrong launch path.'
    Assert ($WorkingDirectory -eq $testState.target) 'Wrong working directory.'
    $testState.launched = $true
    $testState.launchedContent = (Get-Content -LiteralPath $FilePath -Raw).Trim()
}
function Invoke-StagedUpdate($reply = 'APPLY') {
    $savedInput = [Console]::In
    $savedOutput = [Console]::Out
    $testState.status = [IO.StringWriter]::new()
    $testState.stopped = @()
    $testState.waited = $false
    $testState.launched = $false
    try {
        [Console]::SetIn([IO.StringReader]::new($reply))
        [Console]::SetOut($testState.status)
        & (Join-Path $repoRoot 'scripts/update.ps1') @arguments -NotifyReady
    } finally {
        [Console]::SetIn($savedInput)
        [Console]::SetOut($savedOutput)
    }
}
function New-Object {
    param($ComObject, [Parameter(Position = 0)]$TypeName, [Parameter(Position = 1)]$ArgumentList, [hashtable]$Property)
    if (-not $ComObject) { return Microsoft.PowerShell.Utility\New-Object @PSBoundParameters }
    Assert ($ComObject -eq 'WScript.Shell') 'Wrong shortcut COM object.'
    $shell = [pscustomobject]@{}
    $shell | Add-Member ScriptMethod CreateShortcut {
        param($path)
        Assert ($path.EndsWith('FlyPlayer.lnk')) 'Wrong shortcut path.'
        $shortcut = [pscustomobject]@{ TargetPath = ''; WorkingDirectory = ''; IconLocation = '' }
        $shortcut | Add-Member ScriptMethod Save {
            Assert ($this.TargetPath -eq (Join-Path $testState.target 'flyplayer.exe')) 'Wrong shortcut target.'
            Assert ($this.WorkingDirectory -eq $testState.target) 'Wrong shortcut working directory.'
            Assert ($this.IconLocation -eq "$($this.TargetPath),0") 'Wrong shortcut icon.'
            $testState.shortcutSaved = $true
        }
        return $shortcut
    }
    return $shell
}
# Keep the installer fixture out of the user's registry on every platform.
function New-Item {
    param([string[]]$Path, $ItemType, [switch]$Force)
    if ($Path.Count -eq 1 -and $Path[0] -like 'HKCU:\Software\Classes\flyplayer*') { return }
    Microsoft.PowerShell.Management\New-Item @PSBoundParameters
}
function Set-ItemProperty($Path, $Name, $Value) {
    Assert ($Path -like 'HKCU:\Software\Classes\flyplayer*') 'Unexpected registry path.'
}
# The Programs special folder is unavailable on Linux.
function Join-Path($Path, $ChildPath) {
    if ($Path -eq 'HKCU:\Software\Classes\flyplayer') { return "$Path\$ChildPath" }
    if ($Path -eq '') { $Path = $testRoot }
    Microsoft.PowerShell.Management\Join-Path -Path $Path -ChildPath $ChildPath
}

try {
    $env:TEMP = Join-Path $testRoot 'temp'
    $env:LOCALAPPDATA = Join-Path $testRoot 'local'
    $env:APPDATA = Join-Path $testRoot 'roaming'
    $package = Join-Path $testRoot 'package'
    New-Item -ItemType Directory -Path $env:TEMP, $package -Force | Out-Null
    foreach ($file in @('flyplayer.exe', 'ffmpeg.exe', 'yt-dlp.exe', 'update.ps1', 'Update-FlyPlayer.bat', 'WINDOWS_README.txt', 'config.config', 'extra.txt')) {
        Set-Content -LiteralPath (Join-Path $package $file) -Value "release $file"
    }
    $testState.archive = Join-Path $testRoot 'release.zip'
    Compress-Archive -Path "$package/*" -DestinationPath $testState.archive

    foreach ($scriptName in @('update.ps1', 'install.ps1')) {
        $testState.expectedAgent = if ($scriptName -eq 'update.ps1') { 'FlyPlayer-Updater' } else { 'FlyPlayer-Installer' }
        $testState.target = if ($scriptName -eq 'update.ps1') { Join-Path $testRoot 'portable' } else { Join-Path $env:LOCALAPPDATA 'FlyPlayer' }
        $config = Join-Path $testState.target 'config.config'
        New-Item -ItemType Directory -Path $testState.target -Force | Out-Null
        Set-Content -LiteralPath $config -Value 'personal settings'
        Set-Content -LiteralPath (Join-Path $testState.target 'version.txt') -Value '' -NoNewline

        foreach ($preserve in @($true, $false)) {
            $helper = Join-Path $testState.target 'yt-dlp.exe'
            Set-Content -LiteralPath $helper -Value 'stale helper'
            if (-not $preserve) { Remove-Item -LiteralPath $config }
            $testState.stopped = @()
            $testState.waited = $false
            $testState.launched = $false
            $testState.shortcutSaved = $false
            $testState.emptyDownload = $false
            $arguments = if ($scriptName -eq 'update.ps1') { @{ InstallDir = $testState.target; WaitPid = 404; Relaunch = $true } } else { @{} }
            if ($scriptName -eq 'update.ps1' -and -not $preserve) {
                Invoke-StagedUpdate
            } elseif ($scriptName -eq 'update.ps1') {
                & (Join-Path $repoRoot "scripts/$scriptName") @arguments
            } else {
                Invoke-Expression (Get-Content -LiteralPath (Join-Path $repoRoot 'scripts/install.ps1') -Raw)
            }
            $expectedConfig = if ($preserve) { 'personal settings' } else { 'release config.config' }
            Assert ((Get-Content -LiteralPath $config -Raw).Trim() -eq $expectedConfig) "$scriptName changed config incorrectly."
            Assert ((Get-Content -LiteralPath $helper -Raw).Trim() -eq 'release yt-dlp.exe') "$scriptName left stale yt-dlp.exe."
            Assert ((Get-Content -LiteralPath (Join-Path $testState.target 'version.txt') -Raw).Trim() -eq 'v2.0.0') 'Version fallback failed.'
            Assert (($testState.stopped -join ',') -eq '101,102,103') 'Stopped wrong processes.'
            Assert $testState.launched 'Player did not relaunch.'
            Assert (Test-Path -LiteralPath (Join-Path $testState.target 'extra.txt')) "$scriptName omitted a release file."
            if ($scriptName -eq 'update.ps1') {
                Assert $testState.waited 'Parent process was not awaited.'
            } else {
                Assert $testState.shortcutSaved 'Shortcut was not saved.'
                $userConfig = Join-Path (Join-Path $env:APPDATA 'flyplayer') 'config.config'
                Assert ((Get-Content -LiteralPath $userConfig -Raw).Trim() -eq 'personal settings') 'Installer failed to migrate or preserve user settings.'
            }
            Assert (@(Get-ChildItem -LiteralPath $env:TEMP -Force).Count -eq 0) 'Temporary files were left after success.'
            Set-Content -LiteralPath (Join-Path $testState.target 'version.txt') -Value 'v1.0.0'
        }

        if ($scriptName -eq 'update.ps1') {
            # Reject an incomplete archive before the running player is disturbed.
            $validArchive = $testState.archive
            $testState.archive = Join-Path $testRoot 'incomplete.zip'
            Get-ChildItem -LiteralPath $package | Where-Object { $_.Name -ne 'ffmpeg.exe' } |
                Compress-Archive -DestinationPath $testState.archive
            $failed = $false
            try { Invoke-StagedUpdate }
            catch { $failed = $_.Exception.Message -like '*missing or empty ffmpeg.exe*' }
            Assert ($testState.status.ToString() -like 'Update failed: *missing or empty ffmpeg.exe*') 'UI did not receive staging error.'
            Assert ($failed -and -not $testState.waited -and -not $testState.launched -and $testState.stopped.Count -eq 0) 'Invalid staging disturbed the player.'
            $testState.archive = $validArchive

            $failed = $false
            try { Invoke-StagedUpdate '' }
            catch { $failed = $_.Exception.Message -like '*cancelled before shutdown*' }
            Assert ($failed -and -not $testState.waited -and -not $testState.launched -and $testState.stopped.Count -eq 0) 'Missing approval disturbed the player.'

            $testState.timeout = $true
            $failed = $false
            try { Invoke-StagedUpdate }
            catch { $failed = $_.Exception.Message -like '*Timed out waiting*' }
            Assert ($failed -and $testState.waited -and -not $testState.launched -and $testState.stopped.Count -eq 0) 'Timeout disturbed the player.'
            $testState.timeout = $false

            # Force failure after earlier files have already been installed.
            $player = Join-Path $testState.target 'flyplayer.exe'
            $extra = Join-Path $testState.target 'extra.txt'
            Set-Content -LiteralPath $player -Value 'original player'
            Set-Content -LiteralPath $config -Value 'private settings'
            Remove-Item -LiteralPath $extra, $helper
            New-Item -ItemType Directory -Path $helper | Out-Null
            $testState.launched = $false
            $failed = $false
            try { Invoke-StagedUpdate }
            catch { $failed = $_.Exception.Message -like '*blocks replacement of yt-dlp.exe*' }
            Assert $failed 'The simulated late update failure was not reached.'
            Assert ($testState.launched -and $testState.launchedContent -eq 'original player') 'Did not relaunch the restored player.'
            Assert ((Get-Content -LiteralPath $player -Raw).Trim() -eq 'original player') 'Rollback lost the installed player.'
            Assert ((Get-Content -LiteralPath $config -Raw).Trim() -eq 'private settings') 'Rollback changed personal settings.'
            Assert (-not (Test-Path -LiteralPath $extra)) 'Rollback left a newly installed file.'
            Assert ((Get-Content -LiteralPath (Join-Path $testState.target 'version.txt') -Raw).Trim() -eq 'v1.0.0') 'Failure advanced version.txt.'
            Assert (@(Get-ChildItem -LiteralPath $testState.target -Filter '.flyplayer-backup-*' -Force).Count -eq 0) 'Rollback left unnecessary backups.'
            Remove-Item -LiteralPath $helper

            Set-Content -LiteralPath (Join-Path $testState.target 'version.txt') -Value '  v2.0.0  '
            $testState.launched = $false
            $testState.stopped = @()
            $testState.emptyDownload = $true
            & (Join-Path $repoRoot 'scripts/update.ps1') -InstallDir ($testState.target + [System.IO.Path]::DirectorySeparatorChar) -Relaunch
            Assert ($LASTEXITCODE -eq 0) 'Already-current updater did not exit cleanly.'
            Assert (-not $testState.launched -and $testState.stopped.Count -eq 0) 'Already-current updater disturbed the player.'
            Set-Content -LiteralPath (Join-Path $testState.target 'version.txt') -Value 'v1.0.0'
        }

        $testState.emptyDownload = $true
        $failed = $false
        try { & (Join-Path $repoRoot "scripts/$scriptName") @arguments } catch { $failed = $true }
        Assert $failed 'An empty download was accepted.'
        Assert (@(Get-ChildItem -LiteralPath $env:TEMP -Force).Count -eq 0) 'Temporary files were left after failure.'
    }
    Write-Host 'Updater and installer checks passed.'
} finally {
    $env:TEMP = $savedTemp
    $env:LOCALAPPDATA = $savedLocalAppData
    $env:APPDATA = $savedAppData
    Remove-Item -LiteralPath $testRoot -Recurse -Force -ErrorAction SilentlyContinue
}
