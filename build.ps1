# Windows: builds a release exe and packages it with the README as a portable zip,
# dist\local-email-client-<version>-windows-x64.zip (also staged in dist\windows).
# Same as build.sh under Git Bash; build.cmd runs this from cmd or a double-click. Needs the MSVC
# build tools (see README). It finds MSVC's link.exe itself, so no Developer PowerShell is needed.
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$Exe = "local-email-client"
$Version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value

# The MSVC linker. When the first link.exe on PATH is not MSVC's (Git's coreutils link.exe in
# Git\usr\bin is no linker) or there is none, find it through vswhere and point cargo at it.
# $env: changes last only for this script and the cargo it starts; nothing else is changed.
if (-not $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER) {
    $First = Get-Command link.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $First -or $First.Source -notmatch '\\VC\\Tools\\MSVC\\') {
        $Linker = $null
        $ProgramFilesX86 = ${env:ProgramFiles(x86)}
        if ($ProgramFilesX86) {
            $VsWhere = Join-Path $ProgramFilesX86 "Microsoft Visual Studio\Installer\vswhere.exe"
            if (Test-Path $VsWhere) {
                $Linker = & $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
                    -find "VC\Tools\MSVC\*\bin\Hostx64\x64\link.exe" | Select-Object -Last 1
            }
        }
        if (-not $Linker -or -not (Test-Path $Linker)) {
            [Console]::Error.WriteLine("The MSVC build tools were not found. Install Visual Studio 2022 or the Build Tools for Visual Studio 2022 with the ""Desktop development with C++"" workload (MSVC x64 and a Windows SDK), then run this again. See README.md.")
            exit 1
        }
        $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = $Linker
        Write-Output "Using the MSVC linker: $Linker"
    }
}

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
