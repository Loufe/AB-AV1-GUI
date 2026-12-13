param(
    [Parameter(Mandatory)] [string] $Root,
    [Parameter(Mandatory)] [string] $Distribution,
    [Parameter(Mandatory)] [string] $User,
    [Parameter(Mandatory)] [string] $LinuxRoot
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$tools = & "$PSScriptRoot/install-media-tools.ps1" -Destination "$Root/worker-tools"
$linuxTest = "$LinuxRoot/worker-test"
$guest = @("--distribution", $Distribution, "--user", $User, "--exec")
$profiles = New-Item -ItemType Directory -Path "$Root/worker-profiles"
$null = New-Item -ItemType Directory -Path "$profiles/workers"
$scratch = (wsl.exe @guest wslpath -a $Root).Trim()
$server = [Diagnostics.ProcessStartInfo]::new("wsl.exe")
$server.UseShellExecute = $false
foreach ($item in $guest + @("env", "CRFTY_AB_AV1=$LinuxRoot/media/search/ab-av1",
    "CRFTY_FFMPEG=$LinuxRoot/media/encode/ffmpeg", "CRFTY_FFPROBE=$LinuxRoot/media/encode/ffprobe",
    "bash", "$LinuxRoot/accept-worker.sh", "$LinuxRoot/crfty-linux/crfty", $linuxTest, "windows", $scratch)) {
    $server.ArgumentList.Add($item)
}
$service = [Diagnostics.Process]::Start($server)
$worker = $null
try {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($service.HasExited -or $timer.Elapsed.TotalSeconds -gt 60) {
            throw "Linux worker test server failed to start"
        }
        Start-Sleep -Milliseconds 250
        $PSNativeCommandUseErrorActionPreference = $false
        wsl.exe @guest test -f "$linuxTest/ready"
    } until ($LASTEXITCODE -eq 0)
    $PSNativeCommandUseErrorActionPreference = $true
    wsl.exe @guest cat "$linuxTest/profiles/worker.json" | Set-Content "$profiles/workers/home.json"
    $start = [Diagnostics.ProcessStartInfo]::new("$Root/installed/crfty-windows/crfty.exe")
    $start.UseShellExecute = $false
    $start.ArgumentList.Add("--worker")
    $start.ArgumentList.Add("home")
    $start.Environment["CRFTY_PROFILE_DIR"] = $profiles.FullName
    $start.Environment["CRFTY_WORKER_SCRATCH"] = $Root
    $start.Environment["CRFTY_AB_AV1"] = $tools.ab_av1
    $start.Environment["CRFTY_FFMPEG"] = $tools.ffmpeg
    $start.Environment["CRFTY_FFPROBE"] = $tools.ffprobe
    $worker = [Diagnostics.Process]::Start($start)
    if (!$service.WaitForExit(540000) -or $service.ExitCode -ne 0) {
        throw "The installed Windows worker and Linux host did not complete separate whole files"
    }
    if (!$worker.WaitForExit(20000)) { throw "Worker did not exit on loss of the service" }
    if (Get-ChildItem -LiteralPath "$Root/.crfty-worker" -Directory -Filter "crfty-run-*") {
        throw "Worker did not receive durable settlement before shutdown"
    }
} finally {
    foreach ($child in $worker, $service) {
        if ($child -and !$child.HasExited) { $child.Kill($true) }
    }
}
