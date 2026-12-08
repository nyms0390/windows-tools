# Run on Windows; the installer only writes inside the temporary profiles created by this test, and starts no host.
# It installs -Exe with nothing downloaded, as from a release zip: the test writes the version and SHA-256 into a copy
# of -Installer the way the release workflow does.
param([Parameter(Mandatory=$true)][string]$Installer, [Parameter(Mandatory=$true)][string]$Exe)

$ErrorActionPreference = 'Stop'
# Resolved now: the test runs from a temporary folder.
$Installer = (Resolve-Path -LiteralPath $Installer).Path
$Exe = (Resolve-Path -LiteralPath $Exe).Path
$base = Join-Path ([IO.Path]::GetTempPath()) ('windows-tools-test-' + [guid]::NewGuid())
$originalLocal = $env:LOCALAPPDATA
$expected = (Get-FileHash -LiteralPath $Exe).Hash.ToLowerInvariant()
$name = 'windows-tools-host.exe'
$env:WT_NO_START = '1'

function Run-Installer([string]$case, [int]$exit, [string]$message) {
    $output = & $env:ComSpec /d /c 'install.cmd <nul 2>&1'
    if ($LASTEXITCODE -ne $exit -or ($output -join ' ') -notmatch [regex]::Escape($message)) {
        throw "$case failed (exit $LASTEXITCODE): $($output -join ' ')"
    }
    Write-Output "PASS $case"
}

New-Item -ItemType Directory -Path $base | Out-Null
Push-Location $base
try {
    $env:LOCALAPPDATA = Join-Path $base 'profile'
    $dest = Join-Path $env:LOCALAPPDATA "Programs\WindowsTools\$name"
    Copy-Item -LiteralPath $Installer -Destination 'install.cmd'
    Copy-Item -LiteralPath $Exe -Destination $name
    Run-Installer 'installer not from a release' 1 'not from a release'
    if (Test-Path $dest) { throw 'An unreleased installer installed something' }

    $text = (Get-Content -Raw -LiteralPath $Installer).
        Replace("`$version = 'unreleased';", "`$version = 'v0.0.0-test';").
        Replace("`$expected = 'unreleased';", "`$expected = '$expected';")
    [IO.File]::WriteAllText((Join-Path $base 'install.cmd'), $text)

    Move-Item $name 'official.exe'
    Run-Installer 'no executable beside the installer' 1 "No $name beside this installer"
    Set-Content -LiteralPath $name -Value 'corrupt'
    Run-Installer 'wrong executable' 1 'SHA-256 mismatch'
    if ((Test-Path $dest) -or (Get-ChildItem (Split-Path $dest) -Filter '*.tmp')) { throw 'Partial installation' }
    Copy-Item -LiteralPath 'official.exe' -Destination $name -Force
    Run-Installer 'fresh install' 0 'installed.'
    if ((Get-FileHash $dest).Hash -ne $expected) { throw 'Wrong installed file' }
    Run-Installer 'already installed' 0 'already installed'
    Set-Content $dest 'older version'
    Run-Installer 'replace another version' 0 'installed.'
    if ((Get-FileHash $dest).Hash -ne $expected) { throw 'Another version was not replaced' }
} finally {
    Pop-Location
    $env:LOCALAPPDATA = $originalLocal
    Remove-Item Env:WT_NO_START
    Remove-Item -LiteralPath $base -Recurse -Force
}
