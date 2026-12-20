@echo off
rem Compila o Clip para publicar e copia para a pasta do hub.
rem Nao publique o .exe de um "cargo build --release" comum: ele precisa do VCRUNTIME140.dll
rem e guarda o caminho da sua pasta de usuario.
setlocal
cd /d "%~dp0"
set "PASTA=%~dp0"
set "PASTA=%PASTA:~0,-1%"
set "HUB=%PASTA%\..\..\html\hub_mvp\public\programs"
if not defined CARGO_HOME set "CARGO_HOME=%USERPROFILE%\.cargo"

where cargo >nul 2>nul || (echo cargo nao encontrado no PATH. Instale o Rust: https://rustup.rs & goto :erro)

rem crt-static: o .exe funciona sem instalar mais nada.
rem remap-path-prefix e PDBALTPATH: tiram os caminhos deste computador de dentro do .exe.
set "RUSTFLAGS=-C target-feature=+crt-static --remap-path-prefix=%CARGO_HOME%=cargo --remap-path-prefix=%PASTA%=clip -C link-arg=/PDBALTPATH:%%_PDB%%"
set "CARGO_TARGET_DIR=%PASTA%\target\publicar"

echo Compilando...
cargo build --release --locked || goto :erro

if not exist "%HUB%\" (echo Pasta do hub nao encontrada: "%HUB%" & goto :erro)
copy /y "%CARGO_TARGET_DIR%\release\clip.exe" "%HUB%\Clip.exe" >nul || goto :erro
echo.
echo Pronto: Clip.exe copiado para o hub.
echo Para publicar, rode "npx wrangler deploy" na pasta hub_mvp.
exit /b 0

:erro
echo.
echo Falhou: o Clip.exe do hub nao foi atualizado.
pause
exit /b 1
