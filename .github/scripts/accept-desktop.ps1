param(
    [Parameter(Mandatory)]
    [string] $Archive,
    [Parameter(Mandatory)]
    [string] $Root
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$ProgressPreference = "SilentlyContinue"

$install = Join-Path $Root "installed"
$data = Join-Path $Root "fresh data"
$results = Join-Path $Root "results"
$emptyPath = Join-Path $Root "empty PATH"
New-Item -ItemType Directory -Path $install, $data, $results, $emptyPath | Out-Null
$sentinel = Join-Path $data "crfty.sentinel"
$database = Join-Path $data "history.db"

$required = @(
    "README.md", "LICENSE", "tools/export_history_v3.py", "docs/HISTORY_IMPORT.md", "docs/REMOTE.md",
    "third-party-notices/egui/egui-icons.txt", "third-party-notices/egui/Hack-Regular.txt",
    "third-party-notices/egui/UFL.txt", "third-party-notices/egui/OFL.txt",
    "third-party-notices/egui/emoji-icon-font-mit-license.txt",
    "third-party-notices/fastframe/NOTICE", "third-party-notices/fastframe/LICENSE",
    "third-party-notices/fastframe/Lucide-LICENSE.txt"
)
if ($IsWindows) {
    Expand-Archive -LiteralPath $Archive -DestinationPath $install
    $package = Join-Path $install "crfty-windows"
    $appPath = Join-Path $package "crfty.exe"
    $fixture = Join-Path $PSScriptRoot "crfty-contract-fixture.exe"
    $required += "crfty.exe", "crfty-media-relay.exe"
} else {
    tar -xzf $Archive -C $install
    $package = Join-Path $install "crfty-linux"
    $appPath = Join-Path $package "crfty"
    $fixture = Join-Path $PSScriptRoot "crfty-contract-fixture"
    chmod +x $fixture
    $required += "crfty", "io.github.loufe.crfty.desktop", "io.github.loufe.crfty.png"
}
foreach ($file in $required) {
    $item = Get-Item -LiteralPath (Join-Path $package $file)
    if ($item.PSIsContainer -or $item.Length -eq 0) { throw "Missing package content: $file" }
}

if ($IsWindows) {
    Add-Type @'
using System.Runtime.InteropServices;
public static class InstalledResources {
    [DllImport("shell32.dll", EntryPoint = "ExtractIconExW", CharSet = CharSet.Unicode, ExactSpelling = true)]
    public static extern uint CountIcons(string file, int index, System.IntPtr large, System.IntPtr small, uint count);
}
'@
    if ([InstalledResources]::CountIcons($appPath, -1, [IntPtr]::Zero, [IntPtr]::Zero, 0) -ne 1) {
        throw "CRFty's Windows icon resource is missing"
    }
    foreach ($binary in $appPath, (Join-Path $package "crfty-media-relay.exe")) {
        $reader = [System.Reflection.PortableExecutable.PEReader]::new([IO.File]::OpenRead($binary))
        try {
            if ($reader.PEHeaders.PEHeader.Subsystem -ne "WindowsGui") {
                throw "Unexpected console subsystem in $binary"
            }
        } finally { $reader.Dispose() }
    }
    # The hosted runner's OpenGL driver is test infrastructure.
    $mesa = Join-Path $Root "mesa.7z"
    Invoke-WebRequest "https://github.com/mmozeiko/build-mesa/releases/download/26.3.1/mesa-llvmpipe-x64-26.3.1.7z" -OutFile $mesa
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $mesa).Hash -ne "08145a3717e0c1be0d97b74b53070f14eb39cb2f7de22f84fe20d1a581299c12") {
        throw "Unexpected Mesa archive checksum"
    }
    7z x $mesa "-o$package" opengl32.dll libEGL.dll
    $keyboard = New-Object -ComObject WScript.Shell
} else {
    desktop-file-validate (Join-Path $package "io.github.loufe.crfty.desktop")
    $icon = identify -ping -format "%m %w %h" (Join-Path $package "io.github.loufe.crfty.png")
    if ($icon -ne "PNG 512 512") { throw "Unexpected Linux desktop icon: $icon" }
    $libraries = ldd $appPath
    if ($libraries -match "not found") { throw "Unresolved native dependencies: $libraries" }
}

function Wait-Until($Condition, [int] $Seconds, [string] $Description) {
    $timer = [System.Diagnostics.Stopwatch]::StartNew()
    while (!(& $Condition)) {
        if ($timer.Elapsed.TotalSeconds -ge $Seconds) { throw "Timed out waiting for $Description" }
        Start-Sleep -Milliseconds 100
    }
}

function Get-AppWindow($Process) {
    $Process.Refresh()
    if ($Process.HasExited) { throw "CRFty exited unexpectedly with code $($Process.ExitCode)" }
    if ($IsWindows) {
        if ($Process.MainWindowTitle -eq "CRFty") { return $Process.MainWindowHandle }
    } else {
        $PSNativeCommandUseErrorActionPreference = $false
        xdotool search --all --onlyvisible --limit 1 --pid $Process.Id --name '^CRFty$'
    }
}

function Open-App([switch] $BlockSearch) {
    $start = [System.Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $appPath
    $start.WorkingDirectory = $package
    $start.UseShellExecute = $false
    $start.Environment["PATH"] = $emptyPath
    $start.Environment["CRFTY_DATA_DIR"] = $data
    foreach ($override in "CRFTY_AB_AV1", "CRFTY_FFMPEG", "CRFTY_FFPROBE") {
        $null = $start.Environment.Remove($override)
    }
    if ($BlockSearch) { $start.Environment["CRFTY_AB_AV1"] = $fixture }
    [System.Diagnostics.Process]::Start($start)
}

function Wait-ForWriter($Process) {
    Wait-ForWindow $Process
    Wait-Until {
        !$Process.HasExited -and
        (Test-Path -LiteralPath $database -PathType Leaf) -and
        (Test-Path -LiteralPath $sentinel -PathType Leaf) -and
        (Get-Content -LiteralPath $sentinel -Raw) -match "pid $($Process.Id)\s*$"
    } 30 "CRFty window and its writer in the data directory"
}

function Wait-ForWindow($Process) {
    if ($IsWindows -and !$Process.WaitForInputIdle(30000)) {
        throw "CRFty did not start processing window messages"
    }
    Wait-Until { Get-AppWindow $Process } 30 "CRFty window"
}

function Send-AppKey($Process, [string] $Windows, [string] $Linux) {
    if ($IsWindows) {
        Wait-Until { $keyboard.AppActivate($Process.Id) } 5 "CRFty keyboard focus"
        $keyboard.SendKeys($Windows)
    } else {
        xdotool windowfocus (Get-AppWindow $Process) key --clearmodifiers $Linux
    }
}

function Save-AppImage($Process, [string] $Name) {
    if (!$IsWindows) {
        Start-Sleep -Milliseconds 350
        /usr/bin/import -window (Get-AppWindow $Process) (Join-Path $results "$Name.png")
    }
}

function Close-App($Process) {
    Wait-Until {
        if ($Process.HasExited) { return $true }
        if ($IsWindows) {
            $null = $Process.CloseMainWindow()
        } else {
            Send-AppKey $Process '^q' 'ctrl+q'
        }
        $Process.WaitForExit(1000)
    } 20 "clean CRFty shutdown"
    if ($Process.ExitCode -ne 0) { throw "CRFty exited with code $($Process.ExitCode)" }
}

function Start-QueueUntil($Process, $Marker) {
    Wait-ForWriter $Process
    Wait-Until {
        if (Test-Path -LiteralPath $Marker -PathType Leaf) { return $true }
        Send-AppKey $Process '^{ENTER}' 'ctrl+Return'
        Start-Sleep -Seconds 2
        $false
    } 180 "installed Queue to produce $Marker"
}

function Assert-CleanShutdown {
    if (!(Test-Path -LiteralPath $database) -or (Test-Path -LiteralPath $sentinel)) {
        throw "CRFty did not close its data directory cleanly"
    }
}

$app = $null
$second = $null
try {
    $app = Open-App
    Wait-ForWriter $app
    Send-AppKey $app '^5' 'ctrl+5'
    Save-AppImage $app "missing-tools"
    $second = Open-App
    Wait-ForWindow $second
    & $fixture installed-desktop locked $data
    Save-AppImage $second "contested-data-directory"
    Close-App $second
    Wait-ForWriter $app
    Close-App $app
    Assert-CleanShutdown
    Write-Host "Missing-tools launch and exclusive writer check passed"

    $tools = & (Join-Path $PSScriptRoot "install-media-tools.ps1") (Join-Path $Root "media tools été 動画")
    if ($IsLinux) {
        bash (Join-Path $PSScriptRoot "accept-headless.sh") $appPath $fixture (Join-Path $Root "headless data") $tools.ab_av1 $tools.ffmpeg $tools.ffprobe
        bash (Join-Path $PSScriptRoot "accept-remote.sh") $appPath $fixture (Join-Path $Root "remote data") $tools.ab_av1 $tools.ffmpeg $tools.ffprobe
    }
    & $fixture installed-desktop seed $data $tools.ab_av1 $tools.ffmpeg $tools.ffprobe
    # A heartbeat proves the search and its descendant are both running.
    $app = Open-App -BlockSearch
    $heartbeat = Join-Path $data "cancel-search-stop.heartbeat"
    Start-QueueUntil $app $heartbeat
    Send-AppKey $app '^3' 'ctrl+3'
    Send-AppKey $app '^f' 'ctrl+f'
    Save-AppImage $app "history-during-search"
    Send-AppKey $app '^q' 'ctrl+q'
    Start-Sleep -Milliseconds 500
    # Reverse Tab selects the last action in the modal, Stop now and close.
    Send-AppKey $app '+{TAB}' 'shift+Tab'
    Start-Sleep -Milliseconds 300
    Save-AppImage $app "confirm-stop"
    Send-AppKey $app '{ENTER}' 'Return'
    if (!$app.WaitForExit(20000) -or $app.ExitCode -ne 0) { throw "Stop now and close failed" }
    Assert-CleanShutdown
    $lastBeat = Get-Content -LiteralPath $heartbeat -Raw
    Start-Sleep -Milliseconds 300
    if ((Get-Content -LiteralPath $heartbeat -Raw) -ne $lastBeat) { throw "Search outlived shutdown" }

    $app = Open-App -BlockSearch
    Start-QueueUntil $app (Join-Path $data "cancel-search-interrupt.heartbeat")
    $app.Kill($true)
    if (!$app.WaitForExit(10000) -or !(Test-Path -LiteralPath $sentinel)) { throw "Expected an interrupted session" }

    $app = Open-App
    Start-QueueUntil $app (Join-Path $data "synthetic clip_av1.mkv")
    Close-App $app
    Assert-CleanShutdown

    $app = Open-App
    Wait-ForWriter $app
    Save-AppImage $app "restored-queue"
    Send-AppKey $app '^3' 'ctrl+3'
    Save-AppImage $app "restored-history"
    Close-App $app
    Assert-CleanShutdown
    & $fixture installed-desktop verify $data
    $logs = Get-ChildItem -LiteralPath (Join-Path $data "private logs") -Filter '*.log' | Get-Content -Raw
    if (!($logs -match 'folder_[0-9a-f]{12}') -or
        $logs -match 'private logs|fresh data|cancel-search|reject-broken|prediction\.mkv|synthetic clip') {
        throw "Expected masked paths in the installed application's synthetic logs"
    }
} catch {
    if (!$IsWindows -and $null -ne $app -and !$app.HasExited) {
        try { Save-AppImage $app "failure" } catch { Write-Warning "Could not capture the failed window: $_" }
    }
    throw
} finally {
    foreach ($process in $second, $app) {
        if ($null -ne $process -and !$process.HasExited) { $process.Kill($true) }
    }
}
