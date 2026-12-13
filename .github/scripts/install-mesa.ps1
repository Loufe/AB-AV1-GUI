param(
    [Parameter(Mandatory)]
    [string] $Package,
    [Parameter(Mandatory)]
    [string] $Root
)

$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
$ProgressPreference = "SilentlyContinue"

# The hosted runner's OpenGL driver is test infrastructure.
$mesa = Join-Path $Root "mesa.7z"
Invoke-WebRequest "https://github.com/mmozeiko/build-mesa/releases/download/26.3.1/mesa-llvmpipe-x64-26.3.1.7z" -OutFile $mesa
if ((Get-FileHash -Algorithm SHA256 -LiteralPath $mesa).Hash -ne "08145a3717e0c1be0d97b74b53070f14eb39cb2f7de22f84fe20d1a581299c12") {
    throw "Unexpected Mesa archive checksum"
}
7z x $mesa "-o$Package" opengl32.dll libEGL.dll
