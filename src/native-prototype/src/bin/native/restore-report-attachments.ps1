# Recupera os arquivos originais do pacote de anexos do Lira Nativo.
# Extraia o ZIP completo do Gist antes de executar este script.
$ErrorActionPreference = 'Stop'
$manifest = [IO.File]::ReadAllText((Join-Path $PSScriptRoot 'anexos-manifesto.json')) | ConvertFrom-Json
$destination = Join-Path $PSScriptRoot 'Anexos-recuperados'
$null = New-Item -ItemType Directory -Path $destination -Force
foreach ($item in $manifest) {
    if ([IO.Path]::GetFileName($item.name) -cne $item.name -or $item.name -in '.', '..') { throw 'Nome de anexo inválido.' }
    $encoded = ''
    foreach ($part in $item.parts) {
        if ($part -cnotmatch '^anexo-[0-9]+\.parte-[0-9]+\.b64$') { throw 'Parte de anexo inválida.' }
        $encoded += [IO.File]::ReadAllText((Join-Path $PSScriptRoot $part))
    }
    $bytes = [Convert]::FromBase64String($encoded)
    $hash = [Security.Cryptography.SHA256]::Create()
    try { $digest = [BitConverter]::ToString($hash.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant() }
    finally { $hash.Dispose() }
    if ($bytes.Length -ne $item.size -or $digest -cne $item.sha256) { throw "Anexo incompleto ou corrompido: $($item.name)" }
    # Prefixo evita colisões entre nomes iguais. CreateNew preserva arquivos existentes.
    $name = '{0:D3}-{1}' -f ([Array]::IndexOf(@($manifest), $item) + 1), $item.name
    $output = [IO.File]::Open((Join-Path $destination $name), [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
    try { $output.Write($bytes, 0, $bytes.Length) } finally { $output.Dispose() }
    Write-Output "Arquivo recuperado: $name"
}
