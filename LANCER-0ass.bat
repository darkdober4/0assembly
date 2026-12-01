@echo off
setlocal
cd /d "%~dp0"
echo ============================================
echo  0ass - lanceur
echo ============================================
echo.
echo  1) Scanner ce projet        (0ass scan)
echo  2) Voir le dernier rapport  (0ass report)
echo  3) Rapport au format JSON   (0ass report --json)
echo  4) Interface graphique      (0ass gui)
echo  5) Initialiser 0ass.toml    (0ass init)
echo  6) Aide                    (0ass --help)
echo  0) Quitter
echo.
set /p choix="Choix : "
if "%choix%"=="1" 0ass.exe scan
if "%choix%"=="2" 0ass.exe report
if "%choix%"=="3" 0ass.exe report --json
if "%choix%"=="4" 0ass.exe gui
if "%choix%"=="5" 0ass.exe init
if "%choix%"=="6" 0ass.exe --help
echo.
pause
