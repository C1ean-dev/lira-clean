$ErrorActionPreference = 'Stop'

$project = Split-Path -Parent $PSScriptRoot
$programs = Join-Path $env:LOCALAPPDATA 'Programs'
$candidates = @(
    (Join-Path $programs 'Lira Clean\Lira Clean.exe')
    (Join-Path $programs 'lira-clean\Lira Clean.exe')
    (Join-Path $project 'dist\win-unpacked\Lira Clean.exe')
)
$executable = $candidates |
    ForEach-Object { Get-Item -LiteralPath $_ -ErrorAction SilentlyContinue } |
    Where-Object { $_.VersionInfo.FileVersionRaw -ge [version]'0.1.1.0' } |
    Select-Object -First 1

if (!$executable) {
    Write-Host 'Instale o Lira Clean 0.1.1 ou posterior ou gere o pacote com npm run dist:win.' -ForegroundColor Red
    exit 1
}

Start-Process -FilePath $executable.FullName -ArgumentList '--duas-contas'

