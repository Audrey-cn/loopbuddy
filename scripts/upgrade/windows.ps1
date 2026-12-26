#requires -Version 7.0
# Real installer upgrade on one disposable GitHub-hosted Windows VM per package type.
# The workflow verifies both downloads. This test does not exercise the in-app updater.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('MSI', 'NSIS')][string]$Kind,
    [Parameter(Mandatory)][string]$OldInstaller,
    [Parameter(Mandatory)][string]$NewInstaller,
    [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$OldVersion,
    [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$NewVersion
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (!$IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or
    'github-hosted' -notin @($env:RUNNER_ENVIRONMENT, $env:LOOPBUDDY_UPGRADE_RUNNER)) {
    throw 'This upgrade test requires a fresh GitHub-hosted Windows runner.'
}
if ([version]$NewVersion -le [version]$OldVersion) { throw 'Expected a newer candidate version.' }

$extension = if ($Kind -eq 'MSI') { '.msi' } else { '.exe' }
$previous = Get-Item -LiteralPath $OldInstaller
$candidate = Get-Item -LiteralPath $NewInstaller
foreach ($item in @($previous, $candidate)) {
    if ($item.PSIsContainer -or $item.Extension -ne $extension -or $item.Length -eq 0) {
        throw "Expected a nonempty $extension installer."
    }
}

$locations = @(
    "$env:LOCALAPPDATA\LoopBuddy\loopbuddy.exe"
    "$env:LOCALAPPDATA\Programs\LoopBuddy\loopbuddy.exe"
    "$env:ProgramFiles\LoopBuddy\loopbuddy.exe"
    "${env:ProgramFiles(x86)}\LoopBuddy\loopbuddy.exe"
)
function Get-LoopBuddyRegistration {
    foreach ($root in 'HKCU:\Software', 'HKLM:\Software', 'HKLM:\Software\WOW6432Node') {
        Get-ItemProperty -Path "$root\Microsoft\Windows\CurrentVersion\Uninstall\*" -ErrorAction SilentlyContinue |
            Where-Object { $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -eq 'LoopBuddy' }
    }
}

if ((Get-LoopBuddyRegistration) -or (Get-Process -Name loopbuddy -ErrorAction SilentlyContinue) -or
    ($locations | Where-Object { Test-Path -LiteralPath $_ })) {
    throw 'Refusing to modify a pre-existing LoopBuddy installation or process.'
}

$scratch = Join-Path $env:RUNNER_TEMP ("loopbuddy-$Kind-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $scratch | Out-Null
$env:LOOPBUDDY_CONFIG_DIR = $scratch
$env:WORKBUDDY_AUTH_FILE = Join-Path $scratch 'absent.cn'
$env:WORKBUDDY_AI_AUTH_FILE = Join-Path $scratch 'absent.global'
$env:WEBVIEW2_USER_DATA_FOLDER = Join-Path $scratch 'webview'
$env:LOOPBUDDY_SHOW_WINDOW = '0'
$socket = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
try {
    $socket.Start()
    $port = $socket.LocalEndpoint.Port
} finally { $socket.Stop() }
$config = Join-Path $scratch 'config.json'
@{
    port = $port
    variant = 'global'
    auto_start = $true
    api_key = [guid]::NewGuid().ToString('N')
} | ConvertTo-Json | Set-Content -LiteralPath $config -Encoding utf8NoBOM
$configHash = (Get-FileHash -LiteralPath $config).Hash

function Install-LoopBuddyPackage([string]$Path, [string]$Version, [bool]$Upgrade) {
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.UseShellExecute = $false
    if ($Kind -eq 'MSI') {
        $info.FileName = "$env:SystemRoot\System32\msiexec.exe"
        $options = @('/i', $Path, '/qn', '/norestart', '/L*v', "$scratch\$Version.log")
    } else {
        $info.FileName = $Path
        $options = @('/S')
        if ($Upgrade) { $options += '/UPDATE' }
    }
    foreach ($option in $options) { $info.ArgumentList.Add($option) }
    $installer = [Diagnostics.Process]::Start($info)
    if (!$installer.WaitForExit(240000)) { throw "$Kind $Version install timed out." }
    if ($installer.ExitCode -ne 0) { throw "$Kind $Version installer exited $($installer.ExitCode)." }
    $registration = @(Get-LoopBuddyRegistration)
    if ($registration.Count -ne 1 -or
        $registration[0].DisplayVersion -notmatch ('^' + [regex]::Escape($Version) + '(\.0)?$')) {
        throw "Expected one LoopBuddy registration at version $Version after $Kind installation."
    }
    $paths = @($locations | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf })
    if ($paths.Count -ne 1) { throw "Expected one installed LoopBuddy executable, found $($paths.Count)." }
    Write-Host "PASS $Kind $Version installer exited 0, one registered installation at $($paths[0])"
    return $paths[0]
}

function Test-LoopBuddyInstallation([string]$Executable, [string]$Version) {
    if (Get-Process -Name loopbuddy -ErrorAction SilentlyContinue) {
        throw 'Unexpected LoopBuddy process before explicit launch.'
    }
    $app = Start-Process -FilePath $Executable -WorkingDirectory $scratch -PassThru
    try {
        $url = "http://127.0.0.1:$port"
        $deadline = [datetime]::UtcNow.AddSeconds(45)
        while ($true) {
            if ($app.HasExited) { throw "$Kind $Version exited at startup with $($app.ExitCode)." }
            try {
                $health = Invoke-RestMethod -Uri "$url/health" -NoProxy -TimeoutSec 3
                break
            } catch {
                if ([datetime]::UtcNow -gt $deadline) { throw }
                Start-Sleep -Milliseconds 250
            }
        }
        $status = Invoke-RestMethod -Uri "$url/status" -NoProxy -TimeoutSec 3
        if (!$health.ok -or $health.service -ne 'loopbuddy' -or $health.version -ne $Version -or
            !$status.ok -or $status.port -ne $port -or $status.variant -ne 'global') {
            throw "$Kind $Version returned incorrect health information or ignored the original settings."
        }
        # v0.1.2 returns the version on /health only.
        if ($Version -eq $NewVersion -and $status.version -ne $Version) {
            throw 'The upgraded /status response did not return the expected version.'
        }
        $listeners = @(Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort $port -State Listen)
        $running = @(Get-Process -Name loopbuddy)
        if ($listeners.Count -ne 1 -or $listeners[0].OwningProcess -ne $app.Id -or
            $running.Count -ne 1 -or $running[0].Id -ne $app.Id) {
            throw 'Expected exactly one instance and the same process owning the local listener.'
        }
        Write-Host "PASS $Kind $Version launched, one process owns port $port, /health and /status agree"
    } finally {
        # The tray window is hidden. Stop only the process explicitly started by this test.
        if (!$app.HasExited -and (!$app.CloseMainWindow() -or !$app.WaitForExit(5000))) {
            Write-Host "Stopping test-owned hidden process $($app.Id) before continuing"
            if (!$app.HasExited) { $app.Kill() }
        }
        if (!$app.WaitForExit(10000)) { throw 'Test process did not exit.' }
    }
    if ((Get-Process -Name loopbuddy -ErrorAction SilentlyContinue) -or
        (Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue)) {
        throw 'A LoopBuddy process or listener remained active.'
    }
    if ((Get-FileHash -LiteralPath $config).Hash -ne $configHash) { throw 'Configuration changed.' }
    Write-Host "PASS $Kind $Version process exited, port released, configuration preserved byte-for-byte"
}

$oldPath = Install-LoopBuddyPackage $previous.FullName $OldVersion $false
Test-LoopBuddyInstallation $oldPath $OldVersion
$oldHash = (Get-FileHash -LiteralPath $oldPath).Hash
$newPath = Install-LoopBuddyPackage $candidate.FullName $NewVersion $true
if ($newPath -ne $oldPath -or (Get-FileHash -LiteralPath $newPath).Hash -eq $oldHash) {
    throw 'The new package did not replace the previous executable in place.'
}
Test-LoopBuddyInstallation $newPath $NewVersion
Test-LoopBuddyInstallation $newPath $NewVersion
Write-Host "PASS $Kind manual installer upgrade $OldVersion -> $NewVersion"
