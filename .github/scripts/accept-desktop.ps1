param(
    [Parameter(Mandatory)]
    [string] $Archive,
    [Parameter(Mandatory)]
    [string] $Root
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$ProgressPreference = "SilentlyContinue"
. (Join-Path $PSScriptRoot "desktop-ui.ps1")

$install = Join-Path $Root "installed"
$data = Join-Path $Root "fresh data"
$results = Join-Path $Root "results"
$emptyPath = Join-Path $Root "empty PATH"
New-Item -ItemType Directory -Path $install, $data, $results, $emptyPath | Out-Null
$sentinel = Join-Path $data "crfty.sentinel"
$database = Join-Path $data "history.db"
# Tesseract can join the ampersand to a neighbouring word under the journal banner.
$privacyTabPattern = 'Privacy\s*&\s*data'

$required = @(
    "README.md", "LICENSE", "tools/export_history_v3.py", "docs/HISTORY_IMPORT.md", "docs/REMOTE.md",
    "docs/LIBRARIES.md", "docs/QUEUE.md",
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
    $required += "crfty.exe", "crfty-cli.exe", "crfty-media-relay.exe"
} else {
    tar -xzf $Archive -C $install
    $package = Join-Path $install "crfty-linux"
    $appPath = Join-Path $package "crfty"
    $fixture = Join-Path $PSScriptRoot "crfty-contract-fixture"
    chmod +x $fixture
    $required += "crfty", "crfty-cli", "io.github.loufe.crfty.desktop", "io.github.loufe.crfty.png"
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
    & (Join-Path $PSScriptRoot "install-mesa.ps1") -Package $package -Root $Root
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

function Open-App([switch] $BlockSearch, [string] $DataDirectory = $data) {
    $start = [System.Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $appPath
    $start.WorkingDirectory = $package
    $start.UseShellExecute = $false
    $start.Environment["PATH"] = $emptyPath
    $start.Environment["CRFTY_DATA_DIR"] = $DataDirectory
    foreach ($override in "CRFTY_AB_AV1", "CRFTY_FFMPEG", "CRFTY_FFPROBE") {
        $null = $start.Environment.Remove($override)
    }
    if ($BlockSearch) { $start.Environment["CRFTY_AB_AV1"] = $fixture }
    [System.Diagnostics.Process]::Start($start)
}

function Wait-ForWriter($Process, [string] $DataDirectory = $data) {
    Wait-ForWindow $Process
    $writerDatabase = Join-Path $DataDirectory "history.db"
    $writerSentinel = Join-Path $DataDirectory "crfty.sentinel"
    Wait-Until {
        !$Process.HasExited -and
        (Test-Path -LiteralPath $writerDatabase -PathType Leaf) -and
        (Test-Path -LiteralPath $writerSentinel -PathType Leaf) -and
        (Get-Content -LiteralPath $writerSentinel -Raw) -match "pid $($Process.Id)\s*$"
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
        Start-Sleep -Milliseconds 150
    } else {
        xdotool windowfocus (Get-AppWindow $Process) key --clearmodifiers $Linux
    }
}

function Save-AppImage($Process, [string] $Name) {
    Start-Sleep -Milliseconds 350
    Save-DesktopImage (Get-AppWindow $Process) (Join-Path $results "$Name.png")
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

function Set-PathClipboard([string] $Value) {
    if ($IsWindows) {
        Set-Clipboard -Value $Value
    } else {
        $clipboard = Join-Path $Root "clipboard.txt"
        Set-Content -LiteralPath $clipboard -Value $Value -NoNewline -Encoding utf8NoBOM
        xclip -selection clipboard $clipboard
    }
}

function Get-FileDialog([string] $Title) {
    if ($IsWindows) {
        $dialog = [DesktopInput]::FindWindow("#32770", $Title)
        if ($dialog -ne [IntPtr]::Zero) { return $dialog }
    } else {
        $PSNativeCommandUseErrorActionPreference = $false
        xdotool search --onlyvisible --limit 1 --name "^$Title$"
    }
}

function Set-ExplorerPath($Dialog, [string] $Shortcut, [string] $Path) {
    # Explorer creates the dialog before it accepts input. Enter on the
    # file list could open a different item, so confirm the pasted value.
    $null = [DesktopInput]::SetForegroundWindow($Dialog)
    Wait-Until { [DesktopInput]::GetDlgItem($Dialog, 1) -ne [IntPtr]::Zero } 10 "the picker confirmation button"
    Wait-Until {
        $keyboard.SendKeys($Shortcut)
        Start-Sleep -Milliseconds 200
        $keyboard.SendKeys('^a')
        Set-PathClipboard $Path
        [DesktopInput]::Paste()
        Set-Clipboard -Value 'waiting for path selection'
        $keyboard.SendKeys('^a^c')
        Start-Sleep -Milliseconds 150
        (Get-Clipboard -Raw) -eq $Path
    } 10 "the selected path in the native picker"
    $keyboard.SendKeys('{ENTER}')
}

function Select-WorkflowFolder([string] $Path, [string] $Capture) {
    $title = "Choose folders to analyze"
    Wait-Until { Get-FileDialog $title } 15 "the native Analysis folder picker"
    $dialog = Get-FileDialog $title
    if ($IsWindows) {
        Set-ExplorerPath $dialog '%d' $Path
        $idOk = 1
        Start-Sleep -Milliseconds 750
        $null = Wait-DesktopText $dialog 'workflow media' $Capture
        # Explorer keeps keyboard focus in the breadcrumbs after navigation.
        $previous = [DesktopInput]::SetThreadDpiAwarenessContext([IntPtr](-4))
        try {
            $button = [DesktopInput]::ClientBounds([DesktopInput]::GetDlgItem($dialog, $idOk))
            [DesktopInput]::Click(($button.Left + $button.Right) / 2, ($button.Top + $button.Bottom) / 2)
        } finally { $null = [DesktopInput]::SetThreadDpiAwarenessContext($previous) }
    } else {
        Click-DesktopText $dialog 'Alpha media' $Capture
        $null = Wait-DesktopText $dialog "Conversion\.mkv" $Capture
        xdotool windowfocus $dialog key --clearmodifiers alt+o
    }
    Wait-Until { !(Get-FileDialog $title) } 10 "the native folder picker to accept the selection"
}

function Import-HistoryFile($Process, [string] $Path, [int] $Added, [int] $Duplicates, [string] $Capture) {
    $window = Get-AppWindow $Process
    if ($IsWindows) { $null = [DesktopInput]::ShowWindow($window, 3) }
    Send-AppKey $Process '^3' 'ctrl+3'
    $title = "Import V2 History"
    Click-DesktopText $window $title $Capture
    Wait-Until { Get-FileDialog $title } 15 "the native History file picker"
    $dialog = Get-FileDialog $title
    if ($IsWindows) {
        Set-ExplorerPath $dialog '%n' $Path
    } else {
        Set-PathClipboard $Path
        xdotool windowfocus $dialog key --clearmodifiers ctrl+l sleep 0.2 key ctrl+v sleep 0.3 key Return
    }
    Wait-Until { !(Get-FileDialog $title) } 10 "the native file picker to accept the export"
    foreach ($count in "Added $Added", "Duplicates $Duplicates", "Conflicts 1") {
        $null = Wait-DesktopText $window $count $Capture
    }
}

function Invoke-HistoryScrub($Process, [string] $Capture, [string] $CountPattern) {
    $window = Get-AppWindow $Process
    Send-AppKey $Process '^5' 'ctrl+5'
    Click-DesktopText $window $privacyTabPattern $Capture
    Click-DesktopText $window 'Scrub existing History' $Capture
    $null = Wait-DesktopText $window 'Remove paths from existing History' $Capture
    # The dialog opens on Cancel. Tab moves to the destructive action.
    Send-AppKey $Process '{TAB}' 'Tab'
    Start-Sleep -Milliseconds 300
    Send-AppKey $Process '{ENTER}' 'Return'
    $null = Wait-DesktopText $window "Removed paths from $CountPattern History record" $Capture
}

function Complete-InteractiveWorkflow($Process, [string] $DataDirectory, $Tools) {
    $window = Get-AppWindow $Process
    # Fit the entire action bar on the hosted Windows display.
    if ($IsWindows) { $null = [DesktopInput]::ShowWindow($window, 3) }
    $capture = Join-Path $results "interactive-last.png"
    $config = Join-Path $DataDirectory "config.json"
    Send-AppKey $Process '^5' 'ctrl+5'
    foreach ($missing in 'ab-av1', 'ffmpeg', 'probe') {
        $null = Wait-DesktopText $window "$missing was not found on the search path" (Join-Path $results "interactive-missing-tools.png")
    }
    $null = Wait-DesktopText $window 'Installation [gq]uide' (Join-Path $results "interactive-missing-tools.png")

    foreach ($tool in "ab_av1", "ffmpeg", "ffprobe") {
        $label = $tool.Replace('_', '-')
        $row = Wait-DesktopText $window "$label executable" $capture
        $field = Wait-DesktopText $window 'Search PATH' $capture
        Click-DesktopPoint $window $field.X $row.Y
        Set-PathClipboard $Tools[$tool]
        if ($IsWindows) { [DesktopInput]::Paste() } else { xdotool windowfocus $window key --clearmodifiers ctrl+v }
        Save-DesktopImage $window (Join-Path $results "interactive-$tool.png")
        Send-AppKey $Process '{ENTER}' 'Return'
        Click-DesktopText $window '^Discovery' $capture
        Wait-Until {
            (Test-Path -LiteralPath $config) -and
            (Get-Content -LiteralPath $config -Raw | ConvertFrom-Json).tools.$tool -eq $Tools[$tool]
        } 10 "the $tool Settings edit to persist"
    }
    $null = Wait-DesktopText $window 'Checked when the queue starts' $capture
    Click-DesktopText $window 'Files & output' $capture
    Click-DesktopText $window 'Use hardware decoding when available' $capture
    Click-DesktopText $window $privacyTabPattern $capture
    Click-DesktopText $window 'Mask recognized file paths' $capture
    Click-DesktopText $window 'Omit file paths from new History entries' $capture
    Click-DesktopPrimary $window $capture
    Wait-Until {
        $saved = Get-Content -LiteralPath $config -Raw | ConvertFrom-Json
        $saved.privacy.anonymize_logs -and $saved.privacy.anonymize_history -and !$saved.hardware_decode
    } 10 "the saved privacy and decoding preferences"

    Send-AppKey $Process '^2' 'ctrl+2'
    $null = Wait-DesktopText $window 'Find videos worth converting' $capture
    Click-DesktopPrimary $window $capture
    Select-WorkflowFolder (Join-Path $DataDirectory "workflow media") (Join-Path $results "interactive-picker.png")
    $null = Wait-DesktopText $window '0 of 2 scanned' (Join-Path $results "interactive-discovered.png")
    Click-DesktopPrimary $window $capture
    $null = Wait-DesktopText $window '2 of 2 scanned' (Join-Path $results "interactive-scanned.png")
    Click-DesktopText $window 'Review\.mkv' $capture
    Click-DesktopText $window 'Analyze selected' $capture
    $null = Wait-DesktopText $window 'Added 1 to the queue' $capture
    Send-AppKey $Process '^1' 'ctrl+1'
    Send-AppKey $Process '^{ENTER}' 'ctrl+Return'
    $null = Wait-DesktopText $window '\bAnalyzed\b' $capture 180

    Send-AppKey $Process '^5' 'ctrl+5'
    Click-DesktopText $window 'Media tools' $capture
    $null = Wait-DesktopText $window '\bVerified\b' (Join-Path $results "interactive-verified-tools.png")
    Send-AppKey $Process '^2' 'ctrl+2'
    $null = Wait-DesktopText $window 'Predicted output' (Join-Path $results "interactive-prediction.png") 180
    Click-DesktopText $window 'Conversion\.mkv' $capture
    Click-DesktopPrimary $window $capture
    $null = Wait-DesktopText $window 'Added 1 to the queue' $capture
    Send-AppKey $Process '^1' 'ctrl+1'
    Send-AppKey $Process '^{ENTER}' 'ctrl+Return'
    $output = Join-Path $DataDirectory "workflow media/Conversion_av1.mkv"
    Wait-Until { Test-Path -LiteralPath $output -PathType Leaf } 180 "the interactive AV1 output"
    $null = Wait-DesktopText $window '\bConverted\b' $capture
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

    $degradedData = Join-Path $Root "unsupported queue"
    New-Item -ItemType Directory -Path $degradedData | Out-Null
    $recordCount = [int](& $fixture installed-desktop seed-degraded $degradedData)
    $app = Open-App -DataDirectory $degradedData
    Wait-ForWriter $app $degradedData
    Send-AppKey $app '^3' 'ctrl+3'
    $null = Wait-DesktopText (Get-AppWindow $app) "$recordCount records" (Join-Path $results "degraded-history.png")
    Invoke-HistoryScrub $app (Join-Path $results "degraded-scrub.png") '[1-9][0-9]*'
    Send-AppKey $app '^3' 'ctrl+3'
    $null = Wait-DesktopText (Get-AppWindow $app) "$recordCount records" (Join-Path $results "degraded-scrubbed-history.png")
    Close-App $app
    & $fixture installed-desktop verify-degraded $degradedData

    $importData = Join-Path $Root "import data"
    New-Item -ItemType Directory -Path $importData | Out-Null
    $export = Join-Path $Root "synthetic export.json"
    @'
{"import_version":2,"records":[
  {"record_key":"0000000000000001","status":"converted","path":"/synthetic/Review.mkv","size":5000,"output_size":2000},
  {"record_key":"0000000000000002","status":"analyzed","search_time_ms":65000},
  {"record_key":"0000000000000002","status":"analyzed","search_time_ms":65000},
  {"record_key":"0000000000000001","status":"converted","output_size":9999}
]}
'@ | Set-Content -LiteralPath $export -Encoding utf8NoBOM
    $app = Open-App -DataDirectory $importData
    Wait-ForWriter $app $importData
    Import-HistoryFile $app $export -Added 2 -Duplicates 1 -Capture (Join-Path $results "history-import.png")
    $window = Get-AppWindow $app
    Send-AppKey $app '^4' 'ctrl+4'
    $statistics = Join-Path $results "imported-statistics.png"
    # Tesseract can drop the V beside the underline of the focused heading.
    $null = Wait-DesktopText $window 'Imported V?2 History' $statistics
    $null = Wait-DesktopText $window 'Sizes recorded for 1 of 1' $statistics
    Invoke-HistoryScrub $app (Join-Path $results "history-scrub.png") '1'
    Close-App $app
    $app = Open-App -DataDirectory $importData
    Wait-ForWriter $app $importData
    Import-HistoryFile $app $export -Added 0 -Duplicates 3 -Capture (Join-Path $results "history-retry.png")
    Close-App $app
    & $fixture installed-desktop verify-import $importData $export

    $tools = & (Join-Path $PSScriptRoot "install-media-tools.ps1") (Join-Path $Root "media tools été 動画")
    if ($IsLinux) {
        bash (Join-Path $PSScriptRoot "accept-headless.sh") (Join-Path $package "crfty-cli") $fixture (Join-Path $Root "headless data") $tools.ab_av1 $tools.ffmpeg $tools.ffprobe
        bash (Join-Path $PSScriptRoot "accept-remote.sh") $package $fixture (Join-Path $Root "remote data") $tools.ab_av1 $tools.ffmpeg $tools.ffprobe
    }
    $workflowData = Join-Path $Root "interactive data"
    New-Item -ItemType Directory -Path $workflowData | Out-Null
    & $fixture installed-desktop prepare-workflow $workflowData $tools.ffmpeg
    $app = Open-App -DataDirectory $workflowData
    Wait-ForWriter $app $workflowData
    Complete-InteractiveWorkflow $app $workflowData $tools
    Close-App $app
    $app = Open-App -DataDirectory $workflowData
    Wait-ForWriter $app $workflowData
    Send-AppKey $app '^3' 'ctrl+3'
    $null = Wait-DesktopText (Get-AppWindow $app) '2 records' (Join-Path $results "interactive-restored-history.png")
    Close-App $app
    & $fixture installed-desktop verify-workflow $workflowData $tools.ab_av1 $tools.ffmpeg $tools.ffprobe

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
    if ($null -ne $app -and !$app.HasExited) {
        try { Save-AppImage $app "failure" } catch { Write-Warning "Could not capture the failed window: $_" }
    }
    throw
} finally {
    foreach ($process in $second, $app) {
        if ($null -ne $process -and !$process.HasExited) { $process.Kill($true) }
    }
}
