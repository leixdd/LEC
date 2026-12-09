# Windows: builds a release exe and packages it with the README as a portable zip,
# dist\local-email-client-<version>-windows-x64.zip (also staged in dist\windows).
# Same as build.sh under Git Bash. Needs the MSVC build tools (see README); when cargo cannot
# find the MSVC linker, run this from a "Developer PowerShell for VS 2022".
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$Exe = "local-email-client"
$Version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value

cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$Dist = "dist\windows"
$Zip = "dist\$Exe-$Version-windows-x64.zip"
if (Test-Path $Dist) { Remove-Item -Recurse -Force $Dist }
if (Test-Path $Zip) { Remove-Item -Force $Zip }
New-Item -ItemType Directory -Force $Dist | Out-Null
Copy-Item "target\release\$Exe.exe" "$Dist\$Exe.exe"
Copy-Item README.md "$Dist\README.md"
Compress-Archive -Path "$Dist\*" -DestinationPath $Zip -Force
Write-Output "Built $Dist\$Exe.exe and $Zip ($Version)"
