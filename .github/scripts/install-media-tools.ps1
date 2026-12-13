param(
    [Parameter(Mandatory)]
    [string] $Destination,
    [switch] $Linux
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$ProgressPreference = "SilentlyContinue"

# BtbN's n8.1 builds roll under the latest tag. The contracts verify the
# binaries' behaviour and report the running versions.
$ffmpegBase = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest"
$abAv1Base = "https://github.com/alexheretic/ab-av1/releases/download/v0.11.7"
$download = New-Item -ItemType Directory -Path (Join-Path $Destination "download")
$search = New-Item -ItemType Directory -Path (Join-Path $Destination "search")
$encode = New-Item -ItemType Directory -Path (Join-Path $Destination "encode")
$windowsTools = $IsWindows -and !$Linux
if ($windowsTools) {
    $ffmpegUrl = "$ffmpegBase/ffmpeg-n8.1-latest-win64-gpl-8.1.zip"
    $suffix = ".exe"
} else {
    $ffmpegUrl = "$ffmpegBase/ffmpeg-n8.1-latest-linux64-gpl-8.1.tar.xz"
    $suffix = ""
}
$archive = Join-Path $download.FullName (Split-Path -Leaf $ffmpegUrl)
Invoke-WebRequest $ffmpegUrl -OutFile $archive -MaximumRetryCount 3 -RetryIntervalSec 2
if ($windowsTools) {
    Expand-Archive -LiteralPath $archive -DestinationPath $download.FullName
    Invoke-WebRequest "$abAv1Base/ab-av1.exe" -OutFile (Join-Path $search.FullName "ab-av1.exe") -MaximumRetryCount 3 -RetryIntervalSec 2
} else {
    tar -xf $archive -C $download.FullName
    $abAv1Archive = Join-Path $download.FullName "ab-av1.tar.zst"
    Invoke-WebRequest "$abAv1Base/ab-av1-v0.11.7-x86_64-unknown-linux-musl.tar.zst" -OutFile $abAv1Archive -MaximumRetryCount 3 -RetryIntervalSec 2
    tar -xf $abAv1Archive -C $search.FullName
}

$build = Get-ChildItem -LiteralPath $download.FullName -Directory
if (@($build).Count -ne 1) { throw "Expected one FFmpeg build in the archive" }
foreach ($tool in "ffmpeg", "ffprobe") {
    $file = "$tool$suffix"
    Move-Item -LiteralPath (Join-Path $build.FullName "bin/$file") -Destination $encode.FullName
}
Remove-Item -LiteralPath $download.FullName -Recurse

@{
    ab_av1 = Join-Path $search.FullName "ab-av1$suffix"
    ffmpeg = Join-Path $encode.FullName "ffmpeg$suffix"
    ffprobe = Join-Path $encode.FullName "ffprobe$suffix"
}
