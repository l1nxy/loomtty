<#
.SYNOPSIS
    Place Microsoft's ConPTY (conpty.dll + OpenConsole.exe) next to loomtty-server.exe.

.DESCRIPTION
    portable-pty loads a conpty.dll sitting beside the executable before
    falling back to kernel32's, and that conpty.dll hosts sessions in the
    OpenConsole.exe beside it instead of the inbox conhost.exe.

    The inbox conhost (10.0.26100) has a stdin wait-queue race
    (microsoft/terminal#18816) that crashes it when a program injects console
    input while a cooked read is pending - e.g. quitting opencode with Ctrl+C.
    The crash takes every process in the pane down with it. The fix ships in
    the ConPTY NuGet package, not yet in Windows, so we bundle it.

    The package is pinned by version and SHA-256. Files are cached under
    target\conpty so repeated builds don't re-download.

.PARAMETER Dest
    Directory to copy conpty.dll and OpenConsole.exe into (the BinDir).

.PARAMETER Arch
    x64 (default) or arm64.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Dest,
    [ValidateSet('x64', 'arm64')][string]$Arch = 'x64'
)

$ErrorActionPreference = 'Stop'

$Version = '1.25.260930003'
$Sha256  = '02B07B349AF66D801159BDF9E440D4A1CE78BB951F37FC8609731665AFDAE7EE'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$Cache    = Join-Path $RepoRoot "target\conpty\$Version"
$Nupkg    = Join-Path $Cache 'conpty.nupkg'
$Extract  = Join-Path $Cache 'pkg'

if (-not (Test-Path $Extract)) {
    New-Item -ItemType Directory -Force -Path $Cache | Out-Null
    if (-not (Test-Path $Nupkg)) {
        $url = "https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/$Version/microsoft.windows.console.conpty.$Version.nupkg"
        Write-Host "Downloading ConPTY $Version..." -ForegroundColor Cyan
        Invoke-WebRequest -Uri $url -OutFile "$Nupkg.part" -UseBasicParsing
        Move-Item -Force "$Nupkg.part" $Nupkg
    }
    $actual = (Get-FileHash -Algorithm SHA256 $Nupkg).Hash
    if ($actual -ne $Sha256) {
        Remove-Item -Force $Nupkg
        throw "ConPTY package hash mismatch: expected $Sha256, got $actual"
    }
    # A .nupkg is a zip; Expand-Archive insists on the .zip extension.
    $zip = Join-Path $Cache 'conpty.zip'
    Copy-Item -Force $Nupkg $zip
    Expand-Archive -Force -Path $zip -DestinationPath "$Extract.part"
    Remove-Item -Force $zip
    Move-Item -Force "$Extract.part" $Extract
}

New-Item -ItemType Directory -Force -Path $Dest | Out-Null
Copy-Item -Force (Join-Path $Extract "runtimes\win-$Arch\native\conpty.dll") $Dest
Copy-Item -Force (Join-Path $Extract "build\native\runtimes\$Arch\OpenConsole.exe") $Dest
Write-Host "ConPTY $Version ($Arch) -> $Dest" -ForegroundColor Green
