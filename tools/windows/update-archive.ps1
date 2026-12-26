# Install the setup EXE silently and pack the folder it creates, including uninstall.exe.
# Use tools/ffmpeg/stage.ps1 to pass the build's file hashes and output folder to this helper.
# Run only on a disposable Windows machine with no installed or running pxlspool and no running CLI.
# Setup can close the app and registers an installation for the current user.
# Use an existing RUNNER_TEMP directory that has no update-archive subdirectory.
param(
    [Parameter(Mandatory)][string]$Installer,
    # SHA-256 by path relative to the installation folder, for every file except uninstall.exe.
    [Parameter(Mandatory)][Collections.IDictionary]$Hashes,
    # Name of the top folder in the archive. The app accepts no other name.
    [Parameter(Mandatory)][string]$Name,
    [Parameter(Mandatory)][string]$Output
)
$ErrorActionPreference = 'Stop'
$work = [IO.Path]::GetFullPath((Join-Path $env:RUNNER_TEMP 'update-archive'))
New-Item -ItemType Directory -Path $work, "$work\packed" | Out-Null
$installed = "$work\$Name"

function Assert-Files([string]$root) {
    $remaining = @{} + $Hashes
    foreach ($item in Get-ChildItem -LiteralPath $root -Recurse -Force) {
        $path = $item.FullName.Substring($root.Length + 1).Replace('\', '/')
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Link $path in $root" }
        if ($item.PSIsContainer) { continue }
        if (-not $remaining.ContainsKey($path)) { throw "Unexpected file $path in $root" }
        if ((Get-FileHash -LiteralPath $item.FullName).Hash -ne $remaining[$path]) { throw "Wrong file $path in $root" }
        $remaining.Remove($path)
    }
    if ($remaining.Count) { throw "Missing $($remaining.Keys -join ', ') in $root" }
}

# NSIS takes the rest of the command line after /D= as the folder, also with spaces and without quotes.
$process = Start-Process -FilePath $Installer -ArgumentList '/S', "/D=$installed" -Wait -PassThru
if ($process.ExitCode -ne 0) { throw "The installer ended with exit code $($process.ExitCode)." }
$Hashes = @{ 'uninstall.exe' = (Get-FileHash -LiteralPath "$installed\uninstall.exe").Hash } + $Hashes
Assert-Files $installed

$archive = "$Output/$Name-update.tar.gz"
& "$env:SystemRoot\System32\tar.exe" -czf $archive --format ustar -C $work $Name
if ($LASTEXITCODE -ne 0) { throw "Cannot pack $archive" }
& "$env:SystemRoot\System32\tar.exe" -xzf $archive -C "$work\packed"
if ($LASTEXITCODE -ne 0) { throw "Cannot unpack $archive" }
Assert-Files "$work\packed\$Name"
