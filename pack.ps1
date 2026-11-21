# Builds the Galaxy setup into dist\Galaxy-<version>-setup.exe.
#   powershell -ExecutionPolicy Bypass -File pack.ps1
# Needs GloriaSetup next to this folder (..\GloriaSetup), or set $env:GLORIA_SETUP.
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$gloria = if ($env:GLORIA_SETUP) { $env:GLORIA_SETUP } else { Join-Path $root '..\GloriaSetup' }
$gloria = Resolve-Path $gloria
$version = (Select-String -Path "$root\Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value

Push-Location $root
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed (galaxy)" }
} finally { Pop-Location }

Push-Location $gloria
try {
    cargo build --release -p gloria-stub -p gloria-pack
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed (GloriaSetup)" }
} finally { Pop-Location }

$app = "$root\target\app"
if (Test-Path $app) { Remove-Item -Recurse -Force $app }
New-Item -ItemType Directory -Force $app | Out-Null
Copy-Item "$root\target\release\galaxy.exe" "$app\galaxy.exe"

$out = "$root\dist"
New-Item -ItemType Directory -Force $out | Out-Null
& "$gloria\target\release\gloria-pack.exe" --app $app --manifest "$root\gloria.toml" --version $version `
    --icon "$root\Galaxy.ico" --stub "$gloria\target\release\gloria-stub.exe" --out $out
if ($LASTEXITCODE -ne 0) { throw "gloria-pack failed" }
Get-ChildItem $out -Filter *-setup.exe | Format-Table Name, Length
