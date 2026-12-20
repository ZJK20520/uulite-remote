@echo off
setlocal
set "LAB=%~dp0test-nat3.py"
set "RC=0"
if "%~1"=="" goto suite
if /I "%~1"=="--suite" goto suite
python -X utf8 -u "%LAB%" %*
exit /b %errorlevel%

:suite
echo [1/4] Double NAT3 - UDP direct
python -X utf8 -u "%LAB%"
if errorlevel 1 set "RC=1"
echo.
echo [2/4] Double NAT3 - 120 ms RTT and 3 percent packet loss
python -X utf8 -u "%LAB%" --rtt-ms 120 --loss 3
if errorlevel 1 set "RC=1"
echo.
echo [3/4] Double NAT3 - all STUN binding replies
python -X utf8 -u "%LAB%" --stun all
if errorlevel 1 set "RC=1"
echo.
echo [4/4] Direct path blocked - no relay expected
python -X utf8 -u "%LAB%" --block --timeout 12
if errorlevel 1 set "RC=1"
echo.
if "%RC%"=="0" (echo PASS - 4/4) else (echo FAIL - see results above)
if "%~1"=="" pause
exit /b %RC%
