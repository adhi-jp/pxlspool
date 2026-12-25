# Run after a verified Tauri build, only on a disposable machine. Both installers are inspected first.
# Then the NSIS installer runs, which ends a running pxlspool.
$ErrorActionPreference = 'Stop'
if (Test-Path -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\pxlspool') {
    throw 'pxlspool is installed here. The installer would take over that installation.'
}
$binaries = 'src-tauri/binaries'
$release = Join-Path $env:CARGO_TARGET_DIR 'x86_64-pc-windows-msvc/release'
$msi = @(Get-ChildItem -LiteralPath "$release/bundle/msi" -File -Filter '*.msi')
$nsis = @(Get-ChildItem -LiteralPath "$release/bundle/nsis" -File -Filter '*.exe')
if ($msi.Count -ne 1 -or $nsis.Count -ne 1) { throw 'Expected one MSI and one NSIS installer.' }

# Check Tauri's original names before assigning the public download names.
$version = (Get-Content -LiteralPath 'package.json' -Raw | ConvertFrom-Json).version
if ($msi[0].Name -cne "pxlspool_${version}_x64_en-US.msi" -or
    $nsis[0].Name -cne "pxlspool_${version}_x64-setup.exe") {
    throw "Unexpected Tauri installer names for pxlspool $version on Windows x64."
}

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

# Tauri changes exactly three bytes in the GUI for each installer and
# restores UNK in the build directory. Compare against that same patch.
$gui = [IO.File]::ReadAllBytes("$release/pxlspool.exe")
$prefix = '__TAURI_BUNDLE_TYPE_VAR_'
$offset = [Text.Encoding]::ASCII.GetString($gui).IndexOf($prefix + 'UNK', [StringComparison]::Ordinal)
if ($offset -lt 0) { throw 'Missing Tauri bundle type marker in pxlspool.exe.' }

$application = 'src-tauri/licenses/application'
# Paths in the installation folder. The MSI names some of these files differently.
$expectedFiles = [ordered]@{
    'pxlspool-cli.exe' = "$release/pxlspool-cli.exe"
    'licenses/application/Dependencies.txt' = "$application/Dependencies.txt"
    'licenses/application/Rust.html' = "$application/Rust.html"
    'licenses/application/SOURCES.txt' = "$application/SOURCES.txt"
    'licenses/application/WebView2-LICENSE.txt' = "$application/WebView2-LICENSE.txt"
    'licenses/application/WebView2-NOTICE.txt' = "$application/WebView2-NOTICE.txt"
    'licenses/application/NSIS.txt' = "$application/NSIS.txt"
    'licenses/application/WiX.txt' = "$application/WiX.txt"
    'licenses/ffmpeg/ffmpeg-notices.txt' = "$binaries/ffmpeg-notices.txt"
    'licenses/ffmpeg/NOTICE.txt' = 'src-tauri/licenses/ffmpeg/NOTICE.txt'
    'licenses/ffmpeg/COPYING.GPLv3' = 'src-tauri/licenses/ffmpeg/COPYING.GPLv3'
    'licenses/ffmpeg/COPYING.LGPLv3' = 'src-tauri/licenses/ffmpeg/COPYING.LGPLv3'
    'licenses/pxlspool/LICENSE' = 'LICENSE'
    'licenses/windows-capture/LICENCE' = 'src-tauri/vendor/windows-capture/LICENCE'
    'licenses/fluentui-system-icons/LICENSE.txt' = 'src/lib/LICENSE-fluentui-system-icons.txt'
}
$installedHashes = @{ 'ffmpeg.exe' = $hash }
foreach ($file in $expectedFiles.GetEnumerator()) {
    $installedHashes[$file.Key] = (Get-FileHash -LiteralPath $file.Value).Hash
}
$expectedHashes = Get-FileHash -LiteralPath @($expectedFiles.Values)
foreach ($installer in ($msi + $nsis)) {
    $dir = Join-Path $work $installer.BaseName
    Expand-Payload $installer.FullName $dir
    # WiX cabinets use file IDs instead of the installed filenames.
    $isMsi = $installer.Extension -eq '.msi'
    $name = if ($isMsi) { 'Bin_ffmpeg.exe' } else { 'ffmpeg.exe' }
    if ((Get-FileHash -LiteralPath "$dir/$name").Hash -ne $hash) {
        throw "Wrong FFmpeg in $installer"
    }
    $type = if ($isMsi) { 'MSI' } else { 'NSS' }
    $guiName = if ($isMsi) { 'Path' } else { 'pxlspool.exe' }
    [Text.Encoding]::ASCII.GetBytes($type).CopyTo($gui, $offset + $prefix.Length)
    $stream = [IO.MemoryStream]::new($gui)
    try { $guiHash = (Get-FileHash -InputStream $stream).Hash }
    finally { $stream.Dispose() }
    if ((Get-FileHash -LiteralPath "$dir/$guiName").Hash -ne $guiHash) {
        throw "Wrong pxlspool.exe in $installer"
    }
    if (-not $isMsi) { $installedHashes['pxlspool.exe'] = $guiHash }
    $payloadHashes = (Get-ChildItem -LiteralPath $dir -File -Recurse | Get-FileHash).Hash
    foreach ($expected in $expectedHashes) {
        if ($payloadHashes -notcontains $expected.Hash) {
            throw "Missing or outdated $($expected.Path) in $installer"
        }
    }
}

$output = Join-Path $env:RUNNER_TEMP 'release-prep'
New-Item -ItemType Directory -Path $output | Out-Null
$base = "pxlspool-${version}-windows-x64"
Copy-Item -LiteralPath $msi[0].FullName -Destination "$output/$base.msi"
Copy-Item -LiteralPath $nsis[0].FullName -Destination "$output/$base.exe"
Copy-Item -LiteralPath "$binaries/ffmpeg-source.zip" -Destination $output
& "$PSScriptRoot/../windows/update-archive.ps1" -Installer $nsis[0].FullName -Hashes $installedHashes -Name $base -Output $output
$checksums = Get-ChildItem -LiteralPath $output -File | ForEach-Object {
    (Get-FileHash -LiteralPath $_.FullName).Hash.ToLowerInvariant() + '  ' + $_.Name
}
[IO.File]::WriteAllText("$output/SHA256SUMS", ($checksums -join "`n") + "`n", [Text.Encoding]::ASCII)
