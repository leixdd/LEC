# Windows: builds a release exe and packages it with the README as a portable zip,
# dist\local-email-client-<version>-windows-x64.zip (also staged in dist\windows).
# Same as build.sh under Git Bash. Needs the MSVC build tools (see README); when cargo cannot
# find the MSVC linker, run this from a "Developer PowerShell for VS 2022".
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$Exe = "local-email-client"
$Version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value

# cargo writes its progress to stderr. With "Stop", Windows PowerShell 5.1 turns that into a
# terminating NativeCommandError once output is redirected (build.ps1 *> log): only cargo's exit
# code decides.
$ErrorActionPreference = "Continue"
cargo build --release
$Status = $LASTEXITCODE
$ErrorActionPreference = "Stop"
if ($Status -ne 0) { exit $Status }

$Dist = "dist\windows"
$Zip = "dist\$Exe-$Version-windows-x64.zip"
if (Test-Path $Dist) { Remove-Item -Recurse -Force $Dist }
if (Test-Path $Zip) { Remove-Item -Force $Zip }
New-Item -ItemType Directory -Force $Dist | Out-Null
Copy-Item "target\release\$Exe.exe" "$Dist\$Exe.exe"
Copy-Item README.md "$Dist\README.md"
Compress-Archive -Path "$Dist\*" -DestinationPath $Zip -Force
Write-Output "Built $Dist\$Exe.exe and $Zip ($Version)"
