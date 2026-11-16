param([Parameter(Mandatory=$true)][string]$Executable)
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'native-uia.ps1')
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class TrayTestWindow {
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
}
'@
$title='Lira Clean Nativo — Bandeja [--muted]'
$data=Join-Path (Split-Path -Parent $PSScriptRoot) ('target\tray-e2e-'+[Guid]::NewGuid().ToString('N'))
$null=New-Item -ItemType Directory -Path $data -Force
$process=$null
function Start-TrayTest {
    param([string[]]$ExtraArgs = @())
    Start-Process -FilePath $Executable -ArgumentList (@('--nome','Bandeja','--dados',('"{0}"' -f $data),'--mute-audio','--fixture-audio','--no-discovery') + $ExtraArgs) -PassThru
}
try {
    $Executable=(Resolve-Path -LiteralPath $Executable).Path
    $process=Start-TrayTest
    $null=Wait-Control $title 'Ainda sem mensagens'
    $window=Find-Named $desktop $children $title
    $window.GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern).Close()
    if(!$process.WaitForExit(10000)){throw '[--muted] Fechar a janela não encerrou o aplicativo.'}
    $process=Start-TrayTest
    $null=Wait-Control $title 'Ainda sem mensagens'
    $window=Find-Named $desktop $children $title
    $handle=[IntPtr]$window.Current.NativeWindowHandle
    $pattern=$window.GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern)
    $pattern.SetWindowVisualState([Windows.Automation.WindowVisualState]::Minimized)
    $deadline=[DateTime]::UtcNow.AddSeconds(10)
    while([TrayTestWindow]::IsWindowVisible($handle)) {
        if([DateTime]::UtcNow -gt $deadline){throw '[--muted] Minimizar não ocultou a janela na bandeja.'}
        Start-Sleep -Milliseconds 120
    }
    if($process.HasExited){throw '[--muted] Minimizar encerrou o processo.'}
    $pattern.Close()
    if(!$process.WaitForExit(10000)){throw '[--muted] Fechar a janela oculta não encerrou o aplicativo.'}
    Write-Output '[--muted] Minimizar oculta a janela e preserva o processo; fechar encerra o aplicativo.'

    # Test exiting via the tray menu while hidden
    $process=Start-TrayTest -ExtraArgs @('--test-tray-quit')
    $null=Wait-Control $title 'Ainda sem mensagens'
    $window=Find-Named $desktop $children $title
    $handle=[IntPtr]$window.Current.NativeWindowHandle
    $pattern=$window.GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern)
    $pattern.SetWindowVisualState([Windows.Automation.WindowVisualState]::Minimized)
    $deadline=[DateTime]::UtcNow.AddSeconds(10)
    while([TrayTestWindow]::IsWindowVisible($handle)) {
        if([DateTime]::UtcNow -gt $deadline){throw '[--muted] Minimizar não ocultou a janela na bandeja antes de sair.'}
        Start-Sleep -Milliseconds 120
    }
    if(!$process.WaitForExit(10000)){throw '[--muted] Sair do Lira Clean pela bandeja não encerrou o processo.'}
    Write-Output '[--muted] Sair do Lira Clean pela bandeja encerra o aplicativo com sucesso.'
}finally{Close-Prototype $process}
