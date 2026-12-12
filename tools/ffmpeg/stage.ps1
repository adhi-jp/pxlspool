# Run after a verified Tauri build. Inspect both installers without running them.
$ErrorActionPreference = 'Stop'
$binaries = 'src-tauri/binaries'
$release = Join-Path $env:CARGO_TARGET_DIR 'x86_64-pc-windows-msvc/release'
$msi = @(Get-ChildItem -LiteralPath "$release/bundle/msi" -File -Filter '*.msi')
$nsis = @(Get-ChildItem -LiteralPath "$release/bundle/nsis" -File -Filter '*.exe')
if ($msi.Count -ne 1 -or $nsis.Count -ne 1) { throw 'Expected one MSI and one NSIS installer.' }

$work = Join-Path $env:RUNNER_TEMP 'inspect-ffmpeg'
New-Item -ItemType Directory -Path $work | Out-Null
function Expand-Payload($archive, $destination) {
    & "$env:ProgramFiles\7-Zip\7z.exe" x -bso0 "-o$destination" $archive
    if ($LASTEXITCODE -ne 0) { throw "Cannot inspect $archive" }
}

$exe = 'ffmpeg-x86_64-pc-windows-msvc.exe'
$hash = (Get-FileHash -LiteralPath "$binaries/$exe").Hash
Expand-Payload "$binaries/ffmpeg-source.zip" "$work/source"
$metadata = Get-Content -LiteralPath "$work/source/BUILD.txt"
if ($metadata -notcontains "$hash  $exe") { throw 'Source archive is for a different executable.' }
$sourceHash = (Get-FileHash -LiteralPath "$work/source/source.tar.gz").Hash
if ((Get-Content tools/ffmpeg/versions.env) -notcontains "FFMPEG_SHA256=$sourceHash") {
    throw 'Source archive does not contain the pinned FFmpeg tarball.'
}

$notices = @("$binaries/ffmpeg-notices.txt", 'src-tauri/licenses/ffmpeg/NOTICE.txt',
             'src-tauri/licenses/ffmpeg/COPYING.GPLv3', 'src-tauri/licenses/ffmpeg/COPYING.LGPLv3')
foreach ($installer in ($msi + $nsis)) {
    $dir = Join-Path $work $installer.BaseName
    Expand-Payload $installer.FullName $dir
    # WiX cabinets use file IDs instead of the installed filenames.
    $name = if ($installer.Extension -eq '.msi') { 'Bin_ffmpeg.exe' } else { 'ffmpeg.exe' }
    if ((Get-FileHash -LiteralPath "$dir/$name").Hash -ne $hash) {
        throw "Wrong FFmpeg in $installer"
    }
    $found = (Get-ChildItem -LiteralPath $dir -File -Recurse | Get-FileHash).Hash
    foreach ($notice in $notices) {
        if ($found -notcontains (Get-FileHash -LiteralPath $notice).Hash) {
            throw "Missing or outdated $notice in $installer"
        }
    }
}

$output = Join-Path $env:RUNNER_TEMP 'release-prep'
New-Item -ItemType Directory -Path $output | Out-Null
Copy-Item -LiteralPath $msi[0].FullName, $nsis[0].FullName, "$binaries/ffmpeg-source.zip" -Destination $output
$checksums = Get-ChildItem -LiteralPath $output -File | ForEach-Object {
    (Get-FileHash -LiteralPath $_.FullName).Hash.ToLowerInvariant() + '  ' + $_.Name
}
Set-Content -LiteralPath "$output/SHA256SUMS" -Value $checksums -Encoding ascii
