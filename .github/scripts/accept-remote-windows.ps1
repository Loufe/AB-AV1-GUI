param(
    [Parameter(Mandatory)]
    [string] $WindowsArchive,
    [Parameter(Mandatory)]
    [string] $Root,
    [Parameter(Mandatory)]
    [string] $Distribution,
    [Parameter(Mandatory)]
    [string] $User,
    [Parameter(Mandatory)]
    [string] $LinuxRoot
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$ProgressPreference = "SilentlyContinue"
. (Join-Path $PSScriptRoot "desktop-ui.ps1")

$installed = Join-Path $Root "installed"
$config = Join-Path $Root "synthetic controller profiles"
$logs = Join-Path $Root "synthetic controller logs"
$forbidden = Join-Path $Root "unused controller data"
$emptyPath = Join-Path $Root "empty PATH"
$image = Join-Path $Root "controller.png"
$serverData = "$LinuxRoot/remote acceptance"
New-Item -ItemType Directory -Path $Root, "$config/connections", $emptyPath | Out-Null
Expand-Archive -LiteralPath $WindowsArchive -DestinationPath $installed
$package = Join-Path $installed "crfty-windows"
& (Join-Path $PSScriptRoot "install-mesa.ps1") -Package $package -Root $Root
$keyboard = New-Object -ComObject WScript.Shell

function Invoke-Guest {
    wsl.exe --distribution $Distribution --user $User --exec @args
}

function Wait-Until([scriptblock] $Condition, [int] $Seconds, [string] $Description) {
    $timer = [System.Diagnostics.Stopwatch]::StartNew()
    while (!(& $Condition)) {
        if ($timer.Elapsed.TotalSeconds -ge $Seconds) { throw "Timed out waiting for $Description" }
        Start-Sleep -Milliseconds 150
    }
}

function Start-Captured($Start) {
    $Start.UseShellExecute = $false
    $Start.RedirectStandardOutput = $true
    $Start.RedirectStandardError = $true
    $process = [System.Diagnostics.Process]::Start($Start)
    @{
        Process = $process
        Output = $process.StandardOutput.ReadToEndAsync()
        Errors = $process.StandardError.ReadToEndAsync()
    }
}

function Open-Controller([string] $Profile) {
    $start = [System.Diagnostics.ProcessStartInfo]::new((Join-Path $package "crfty.exe"))
    $start.WorkingDirectory = $package
    $start.ArgumentList.Add("--connect")
    $start.ArgumentList.Add($Profile)
    $start.Environment["PATH"] = $emptyPath
    $start.Environment["CRFTY_PROFILE_DIR"] = $config
    $start.Environment["CRFTY_DATA_DIR"] = $forbidden
    $start.Environment["CRFTY_CONTROLLER_LOG_DIR"] = $logs
    foreach ($name in "CRFTY_AB_AV1", "CRFTY_FFMPEG", "CRFTY_FFPROBE") {
        $null = $start.Environment.Remove($name)
    }
    Start-Captured $start
}

function Get-ControllerLogs {
    if (Test-Path -LiteralPath $logs) {
        (Get-ChildItem -LiteralPath $logs -Filter "*.log" | Get-Content -Raw) -join [Environment]::NewLine
    }
}

function Wait-Window($Process, [string] $Title) {
    Wait-Until {
        $Process.Refresh()
        if ($Process.HasExited) { throw "Expected a Windows window titled $Title" }
        $Process.MainWindowTitle -eq $Title
    } 30 $Title
    $Process.MainWindowHandle
}

function Send-ControllerKeys($Process, [string[]] $Keys) {
    Wait-Until { $keyboard.AppActivate($Process.Id) } 5 "Windows controller keyboard focus"
    foreach ($key in $Keys) {
        $keyboard.SendKeys($key)
        Start-Sleep -Milliseconds 150
    }
}

function Send-ControllerRequest([string] $Body) {
    $request = @{
        Uri = "http://127.0.0.1:$($homeProfile.port)/controller/v1"
        NoProxy = $true
        TimeoutSec = 5
        SkipHttpErrorCheck = $true
        Method = "Post"
        ContentType = "application/json"
        Headers = @{ Authorization = "Bearer $($homeProfile.token)" }
        Body = $Body
    }
    Invoke-WebRequest @request
}

function Get-QueueView {
    # Only the read-only polls may retry an interrupted WSL connection.
    try {
        $reply = Send-ControllerRequest '{"view":{"offset":0}}'
    } catch [System.Net.Http.HttpRequestException], [System.IO.IOException] {
        Write-Warning "Queue read interrupted. Polling again within the existing deadline."
        return $null
    }
    if ($reply.StatusCode -ne 200) { throw "Could not read the Linux queue from Windows" }
    ($reply.Content | ConvertFrom-Json).view
}

$service = $null
$rejected = $null
$controller = $null
try {
    $start = [System.Diagnostics.ProcessStartInfo]::new("wsl.exe")
    $start.CreateNoWindow = $true
    foreach ($arg in "--distribution", $Distribution, "--user", $User, "--exec", "bash",
        "$LinuxRoot/accept-remote-host.sh", "$LinuxRoot/crfty-linux/crfty-cli",
        "$LinuxRoot/crfty-contract-fixture", $serverData, "$LinuxRoot/media") {
        $start.ArgumentList.Add($arg)
    }
    $service = Start-Captured $start
    Wait-Until {
        if ($service.Process.HasExited) { throw "The Linux acceptance harness exited during setup" }
        $PSNativeCommandUseErrorActionPreference = $false
        Invoke-Guest test -f "$serverData/ready"
        $LASTEXITCODE -eq 0
    } 60 "Linux coordinator readiness"

    $homeProfile = (Invoke-Guest cat "$serverData/profiles/server.json" | ConvertFrom-Json)
    $wrongProfile = (Invoke-Guest cat "$serverData/profiles/connections/wrong.json" | ConvertFrom-Json)
    $homeProfile | ConvertTo-Json -Compress | Set-Content -LiteralPath "$config/connections/home.json"
    $wrongProfile | ConvertTo-Json -Compress | Set-Content -LiteralPath "$config/connections/wrong.json"
    Wait-Until {
        try { (Get-QueueView).health -eq "ready" }
        catch { $false }
    } 20 "Windows loopback forwarding to Linux"

    $rejected = Open-Controller "wrong"
    $null = Wait-Window $rejected.Process "CRFty could not start"
    $null = $rejected.Process.CloseMainWindow()
    if (!$rejected.Process.WaitForExit(10000) -or $rejected.Process.ExitCode -eq 0 -or
        (Get-ControllerLogs) -notmatch 'Controller connection failed.*Connection refused') {
        throw "Expected the packaged Windows controller to refuse the wrong token"
    }
    if ((Send-ControllerRequest '{"synthetic private request payload":true}').StatusCode -ne 400) {
        throw "Expected the Linux service to reject an incompatible authenticated request"
    }

    $controller = Open-Controller "home"
    $window = Wait-Window $controller.Process "CRFty"
    $null = Wait-DesktopText $window 'Remote queue' $image
    Invoke-Guest touch "$serverData/interrupt"
    Wait-Until { (Get-ControllerLogs) -match 'Controller connection interrupted' } 20 "a recorded disconnect"
    Invoke-Guest touch "$serverData/resume"
    Wait-Until { (Get-ControllerLogs) -match 'Controller reconnected' } 30 "the same Windows window to reconnect"

    # A queue refresh can disable the button during the click. Retry only
    # navigation while the queue is still visible, never the add command.
    Wait-Until {
        $target = Wait-DesktopText $window 'Add from server(?!\s+to\b)|\bFilms\b' $image
        if ($target.Text -eq 'Films') { return $true }
        Click-DesktopPoint $window $target.X $target.Y
        return $false
    } 20 "the server file browser"
    foreach ($pattern in 'Films', 'Season\s+1', 'Controller\s+clip',
        'Converted', 'Selected') {
        Click-DesktopText $window $pattern $image
    }
    $destination = Wait-DesktopText $window 'Converted\s*/\s*Selected' $image
    $up = Wait-DesktopText $window '^Up\b' $image
    # Text recognition can omit the filled primary button between Up and the destination.
    Click-DesktopPoint $window ([int](($up.X + $destination.X) / 2)) $destination.Y
    $name = 'Controller clip: 01?.mkv'
    Wait-Until {
        $view = Get-QueueView
        $view.pending -eq 1 -and $view.total -eq 1 -and $view.rows[0].name -ceq $name
    } 15 "the Windows file selection in the Linux queue"
    # The controller can start the queue only after it shows the add result.
    $null = Wait-DesktopText $window 'Added\s+1\b' $image
    Send-ControllerKeys $controller.Process @('^{ENTER}')
    Wait-Until {
        $view = Get-QueueView
        $view.session -eq "idle" -and $view.rows[0].status -eq "converted"
    } 240 "conversion of the Windows selection"
    if (!$controller.Process.CloseMainWindow() -or !$controller.Process.WaitForExit(20000) -or
        $controller.Process.ExitCode -ne 0 -or (Test-Path -LiteralPath $forbidden)) {
        throw "The packaged Windows controller did not close cleanly without local queue data"
    }

    $fileLogs = Get-ControllerLogs
    $diagnostics = @($fileLogs, $controller.Output.Result, $controller.Errors.Result,
        $rejected.Output.Result, $rejected.Errors.Result) -join [Environment]::NewLine
    if ($fileLogs -notmatch 'logging started.*directory="folder_[0-9a-f]{12}"' -or
        $fileLogs -notmatch 'Controller connected' -or $fileLogs -notmatch 'Controller reconnected') {
        throw "The Windows controller did not record masking, connection and recovery"
    }
    foreach ($canary in $homeProfile.token, $wrongProfile.token, 'Authorization:', 'Bearer ',
        'synthetic controller profiles', 'synthetic controller logs', 'synthetic private request payload', $name, $Root) {
        if ($diagnostics.Contains($canary, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Windows controller diagnostics exposed a synthetic path, credential or request payload"
        }
    }
    Invoke-Guest touch "$serverData/done"
    if (!$service.Process.WaitForExit(30000) -or $service.Process.ExitCode -ne 0) {
        throw "Linux coordinator failed its output, queue, shutdown or log assertions"
    }
    Write-Host $service.Output.Result
    Write-Host "Windows controller verified a rejected credential, reconnection, server file selection and sanitized logs"
} finally {
    foreach ($child in $controller, $rejected, $service) {
        if ($null -ne $child -and !$child.Process.HasExited) { $child.Process.Kill($true) }
    }
}
