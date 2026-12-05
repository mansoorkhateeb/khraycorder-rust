# Builds the release package: dist\khraycorder-<version>-windows-x64.zip
# plus SHA256SUMS.txt. Source paths baked into the exe (panic locations) are
# rewritten so the build machine's user folders don't end up in the binary.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }
# RUSTFLAGS replaces .cargo/config.toml's rustflags, so repeat CFG here.
$env:RUSTFLAGS = @(
    '-C control-flow-guard'
    "--remap-path-prefix=$cargoHome=cargo"
    "--remap-path-prefix=$rustupHome=rustup"
    "--remap-path-prefix=$root=khraycorder"
) -join ' '
cargo build --release -p app
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$exe = Join-Path $root 'target\release\khraycorder.exe'
$text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($exe))
if ($text.IndexOf($env:USERPROFILE, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
    throw "the exe still contains $env:USERPROFILE"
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
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
"$hash  $name.zip" | Set-Content (Join-Path $dist 'SHA256SUMS.txt') -Encoding ascii
"$zip`nsha256 $hash"
