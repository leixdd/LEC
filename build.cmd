@echo off
rem Windows: runs build.ps1 (release build and portable zip) from cmd, PowerShell (`.\build.cmd`)
rem or a double-click, and passes its exit code through. A double-click's window would close at
rem once, so it pauses there.
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1" %*
set "STATUS=%ERRORLEVEL%"
rem Explorer starts a double-clicked script as `cmd.exe /c ""...\build.cmd" "`; cmd and PowerShell
rem never end it with `" "`. Delayed expansion (only from here, so a `!` in the path above is
rem safe) keeps the command line's characters inert.
setlocal EnableDelayedExpansion
echo(!CMDCMDLINE!| findstr /c:"\" \"" >nul && pause
exit /b %STATUS%
