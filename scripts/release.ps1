# Builds the release files: dist\khraycorder.exe (all anyone needs),
# dist\khraycorder-<version>-windows-x64.zip (exe, readme, license) and
# SHA256SUMS.txt. Source paths baked into the exe (panic locations) are
# rewritten so the build machine's user folders don't end up in the binary.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }
# RUSTFLAGS replaces .cargo/config.toml's rustflags, so repeat them here.
$env:RUSTFLAGS = @(
    '-C control-flow-guard'
    '-C target-feature=+crt-static'
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$rustupHome=rustup"
    "--remap-path-prefix=$root=khraycorder"
) -join ' '
# Own target folder: a copy running from target\release can't block the build.
$target = Join-Path $root 'target\package'
cargo build --release -p app --target-dir $target
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$exe = Join-Path $target 'release\khraycorder.exe'
$text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($exe))
if ($text.IndexOf($env:USERPROFILE, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
    throw "the exe still contains $env:USERPROFILE"
}
if ($text -match '(?i)(vcruntime|msvcp)\d+|api-ms-win-crt') {
    throw "the exe needs a C runtime DLL ($($Matches[0])), so it won't start on every PC"
}

$version = (Get-Item $exe).VersionInfo.ProductVersion
$name = "khraycorder-$version-windows-x64"
$dist = Join-Path $root 'dist'
$stage = Join-Path $dist $name
Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item $exe $stage
Copy-Item (Join-Path $root 'scripts\README.txt') $stage
if (Test-Path (Join-Path $root 'LICENSE')) { Copy-Item (Join-Path $root 'LICENSE') $stage }
$zip = Join-Path $dist "$name.zip"
Remove-Item $zip -ErrorAction SilentlyContinue
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
Copy-Item $exe $dist -Force
$sums = foreach ($file in 'khraycorder.exe', "$name.zip") {
    $hash = (Get-FileHash (Join-Path $dist $file) -Algorithm SHA256).Hash.ToLower()
    "$hash  $file"
}
$sums | Set-Content (Join-Path $dist 'SHA256SUMS.txt') -Encoding ascii
$sums
