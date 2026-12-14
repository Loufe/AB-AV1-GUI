param(
    [Parameter(Mandatory)] [string] $Root,
    [Parameter(Mandatory)] [string] $Distribution,
    [Parameter(Mandatory)] [string] $User,
    [Parameter(Mandatory)] [string] $LinuxRoot
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
. "$PSScriptRoot/desktop-ui.ps1"
$tools = & "$PSScriptRoot/install-media-tools.ps1" -Destination "$Root/worker-tools"
$linuxTest = "$LinuxRoot/worker-test"
$guest = @("--distribution", $Distribution, "--user", $User, "--exec")
$profiles = New-Item -ItemType Directory -Path "$Root/worker-profiles"
$null = New-Item -ItemType Directory -Path "$profiles/workers", "$profiles/connections"
$scratch = (wsl.exe @guest wslpath -a $Root).Trim()
$server = [Diagnostics.ProcessStartInfo]::new("wsl.exe")
$server.UseShellExecute = $false
foreach ($item in $guest + @("env", "CRFTY_AB_AV1=$LinuxRoot/media/search/ab-av1",
    "CRFTY_FFMPEG=$LinuxRoot/media/encode/ffmpeg", "CRFTY_FFPROBE=$LinuxRoot/media/encode/ffprobe",
    "bash", "$LinuxRoot/accept-worker.sh", "$LinuxRoot/crfty-linux/crfty-cli", $linuxTest, "windows", $scratch)) {
    $server.ArgumentList.Add($item)
}
function Wait-GuestMarker([string] $Name, [int] $Seconds) {
    $PSNativeCommandUseErrorActionPreference = $false
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($service.HasExited -or ($worker -and $worker.HasExited) -or $timer.Elapsed.TotalSeconds -gt $Seconds) {
            throw "The Linux service and Windows desktop did not reach $Name"
        }
        Start-Sleep -Milliseconds 250
        wsl.exe @guest test -f "$linuxTest/$Name"
    } until ($LASTEXITCODE -eq 0)
}

$service = [Diagnostics.Process]::Start($server)
$worker = $null
try {
    Wait-GuestMarker "ready" 60
    wsl.exe @guest cat "$linuxTest/profiles/worker.json" | Set-Content "$profiles/workers/home.json"
    wsl.exe @guest cat "$linuxTest/profiles/server.json" | Set-Content "$profiles/connections/home.json"
    $start = [Diagnostics.ProcessStartInfo]::new("$Root/installed/crfty-windows/crfty.exe")
    $start.UseShellExecute = $false
    $start.ArgumentList.Add("--connect")
    $start.ArgumentList.Add("home")
    $start.ArgumentList.Add("--contribute")
    $start.Environment["CRFTY_PROFILE_DIR"] = $profiles.FullName
    $start.Environment["CRFTY_WORKER_SCRATCH"] = $Root
    $start.Environment["CRFTY_AB_AV1"] = $tools.ab_av1
    $start.Environment["CRFTY_FFMPEG"] = $tools.ffmpeg
    $start.Environment["CRFTY_FFPROBE"] = $tools.ffprobe
    $worker = [Diagnostics.Process]::Start($start)
    Wait-GuestMarker "both-active" 300
    $worker.Refresh()
    $window = $worker.MainWindowHandle
    if (!$worker.CloseMainWindow()) { throw "Cannot request contribution shutdown" }
    $null = Wait-DesktopText $window 'This device is contributing' "$Root/contribution.png"
    $keyboard = New-Object -ComObject WScript.Shell
    if (!$keyboard.AppActivate($worker.Id)) { throw "Cannot focus the contributing window" }
    # Finish and close has initial focus. Stopping would invalidate the output assertions.
    $keyboard.SendKeys('{ENTER}')
    if (!$worker.WaitForExit(300000) -or $worker.ExitCode -ne 0) {
        throw "The contributing desktop did not drain and close cleanly"
    }
    wsl.exe @guest touch "$linuxTest/closed"
    if (!$service.WaitForExit(300000) -or $service.ExitCode -ne 0) {
        throw "The installed Windows worker and Linux host did not complete separate whole files"
    }
    if (Get-ChildItem -LiteralPath "$Root/.crfty-worker" -Directory -Filter "crfty-run-*") {
        throw "Worker did not receive durable settlement before shutdown"
    }
} finally {
    foreach ($child in $worker, $service) {
        if ($child -and !$child.HasExited) { $child.Kill($true) }
    }
}
