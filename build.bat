@echo off
chcp 65001 >nul
cd /d "%~dp0"
echo ========================================
echo  Rust + windui 0.40.0 打包 (release)
echo ========================================
cargo build --release
if errorlevel 1 ( echo BUILD FAILED & pause & exit /b 1 )
set "OUT=target\release\srun.exe"
if exist "E:\build-cache\联网登录-rs\release\srun.exe" set "OUT=E:\build-cache\联网登录-rs\release\srun.exe"
mkdir release 2>nul
copy /Y "%OUT%" release\ >nul
if errorlevel 1 ( echo COPY FAILED: 请先在托盘退出正在运行的旧版 srun.exe 再重试 & pause & exit /b 1 )
echo.
echo Done: %~dp0release\srun.exe
echo 注意: 运行需在 release\ 下放 config.json(复制 config.example.json 改名并填账号)
pause