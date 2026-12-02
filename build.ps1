param(
    [switch]$Release,
    [switch]$Test
)

$vcvars = "C:\Program Files (x86)\Microsoft Visual Studio\2019\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
if (-not (Test-Path $vcvars)) {
    Write-Error "vcvars64.bat not found at $vcvars"
    exit 1
}

$cmd = if ($Test) {
    "cargo test"
} elseif ($Release) {
    "cargo build --release"
} else {
    "cargo build"
}

cmd /c "call `"$vcvars`" >nul && cd /d `"$PSScriptRoot`" && $cmd"
exit $LASTEXITCODE
