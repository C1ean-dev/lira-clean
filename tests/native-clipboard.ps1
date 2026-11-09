# Shared by native UI suites. Definitions only; loading this file never reads
# or writes the clipboard. The CLI regression tests substitute a fake provider.
function Invoke-TestClipboard([scriptblock]$Action, [string]$Operation, [double]$TimeoutSeconds = 5, [int]$RetryMilliseconds = 100) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        try { return (& $Action) }
        catch {
            $exception = $_.Exception
            while ($exception -and $exception -isnot [Runtime.InteropServices.ExternalException]) {
                $exception = $exception.InnerException
            }
            if (!$exception) { throw }
            if ($timer.Elapsed.TotalSeconds -ge $TimeoutSeconds) {
                throw [InvalidOperationException]::new("[--muted] Área de transferência ocupada ao $Operation; o prazo de tentativas terminou.", $exception)
            }
            Start-Sleep -Milliseconds $RetryMilliseconds
        }
    }
}
function Get-TestClipboardText {
    Invoke-TestClipboard { [Windows.Forms.Clipboard]::GetText() } 'ler texto'
}
function Set-TestClipboardText([string]$Text) {
    Invoke-TestClipboard { [Windows.Forms.Clipboard]::SetText($Text) } 'gravar texto'
}
function Get-TestClipboardData {
    Invoke-TestClipboard { [Windows.Forms.Clipboard]::GetDataObject() } 'preservar os dados anteriores'
}
function Restore-TestClipboard($Data, [string[]]$IfText) {
    try {
        $null = Invoke-TestClipboard {
            # Recheck on every retry. If the user copied something else during
            # contention, leave that newer clipboard content untouched.
            if ($IfText -ccontains [Windows.Forms.Clipboard]::GetText()) {
                if ($Data) { [Windows.Forms.Clipboard]::SetDataObject($Data, $true, 0, 0) }
                else { [Windows.Forms.Clipboard]::Clear() }
            }
        } 'restaurar os dados anteriores'
    } catch { Write-Warning '[--muted] Não foi possível restaurar a área de transferência após o teste.' }
}
