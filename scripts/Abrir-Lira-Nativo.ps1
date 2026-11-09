$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'release-local-core.ps1')
. (Join-Path $PSScriptRoot 'release-setup.ps1')

$project = Split-Path -Parent $PSScriptRoot
$target = Join-Path $project 'target'
$buildTarget = Join-Path $target 'native-launcher'
$manifest = Join-Path $project 'src\native-prototype\Cargo.toml'
$installDir = Join-Path $env:LOCALAPPDATA 'Programs\lira-clean-native'
$installed = Join-Path $installDir 'lira-native.exe'

function Find-Cargo {
    $command = Get-Command cargo.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($command) { return $command.Source }

    $userCargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    if (Test-Path -LiteralPath $userCargo -PathType Leaf) { return $userCargo }

    $toolchain = Join-Path $target 'native-validation'
    $localCargo = Join-Path $toolchain 'cargo\bin\cargo.exe'
    if (Test-Path -LiteralPath $localCargo -PathType Leaf) {
        $env:CARGO_HOME = Join-Path $toolchain 'cargo'
        $env:RUSTUP_HOME = Join-Path $toolchain 'rustup'
        $env:Path = (Split-Path -Parent $localCargo) + ';' + $env:Path
        return $localCargo
    }

    throw 'Cargo indisponivel. Instale o Rust para Windows com as ferramentas de compilacao C++ do Visual Studio.'
}

function Build-Native {
    $cargo = Find-Cargo
    $null = New-Item -ItemType Directory -Path $buildTarget -Force
    Initialize-ReleaseCompiler $buildTarget
    Initialize-ReleaseCMake -Install
    if (!$env:CARGO_BUILD_BUILD_DIR) {
        $env:CARGO_BUILD_BUILD_DIR = Join-Path $target 'native-prototype'
    }
    Write-Host 'Compilando o Lira Clean Nativo com Cargo...'
    Push-Location -LiteralPath $project
    try {
        $artifacts = @(
            & $cargo build --locked --release --manifest-path $manifest --target-dir $buildTarget `
                --bin lira-native --message-format=json-render-diagnostics | ForEach-Object {
                    $message = ConvertFrom-Json -InputObject $_
                    if ($message.reason -eq 'compiler-artifact' -and $message.target.name -eq 'lira-native' -and
                        $message.target.kind -contains 'bin' -and $message.executable) {
                        $message.executable
                    } elseif ($message.reason -eq 'compiler-message' -and $message.message.rendered) {
                        Write-Host -NoNewline $message.message.rendered
                    }
                }
        )
        if ($LASTEXITCODE -ne 0) { throw "O Cargo nao concluiu a compilacao (codigo $LASTEXITCODE)." }
        if ($artifacts.Count -ne 1 -or [IO.Path]::GetExtension($artifacts[0]) -ne '.exe' -or
            !(Test-Path -LiteralPath $artifacts[0] -PathType Leaf)) {
            throw 'O Cargo nao informou o executavel do Lira Clean Nativo.'
        }
        return $artifacts[0]
    } finally {
        Pop-Location
    }
}

function Close-RunningLira {
    $targetPrefix = $target + '\'
    $running = @(Get-Process -Name 'lira-native' -ErrorAction SilentlyContinue | Where-Object {
        $path = $_.Path
        $path -and ($path -eq $installed -or $path.StartsWith($targetPrefix, [StringComparison]::OrdinalIgnoreCase))
    })
    if (!$running) { return }

    Write-Host 'Fechando as janelas do Lira para aplicar a compilacao...'
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    do {
        $remaining = @($running | Where-Object { !$_.HasExited })
        if (!$remaining) { return }
        foreach ($process in $remaining) {
            try {
                $process.Refresh()
                if (!$process.HasExited) { $null = $process.CloseMainWindow() }
            } catch [InvalidOperationException] {
                if (!$process.HasExited) { throw }
            }
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if ($running | Where-Object { !$_.HasExited }) {
        throw 'Feche as janelas do Lira Clean Nativo e execute o .bat novamente.'
    }
}

$mutex = [Threading.Mutex]::new($false, 'Local\LiraCleanNativeLauncher')
$locked = $false
$staged = $null
try {
    try { $locked = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $locked = $true }
    if (!$locked) {
        Write-Host 'O Lira Clean Nativo ja esta sendo atualizado.'
        return
    }

    $built = Build-Native
    $null = New-Item -ItemType Directory -Path $installDir -Force
    $staged = Join-Path $installDir ("lira-native-" + [Guid]::NewGuid().ToString('N') + '.tmp')
    Copy-Item -LiteralPath $built -Destination $staged
    Close-RunningLira

    Write-Host 'Instalando a compilacao do Lira Clean Nativo...'
    $spelling = Join-Path $installDir 'ortografia\pt-BR'
    $null = New-Item -ItemType Directory -Path $spelling -Force
    Get-ChildItem -LiteralPath (Join-Path $project 'src\native-prototype\assets\spelling\pt-BR') -File |
        Copy-Item -Destination $spelling -Force
    if (Test-Path -LiteralPath $installed -PathType Leaf) {
        [IO.File]::Replace($staged, $installed, [NullString]::Value)
    } else {
        [IO.File]::Move($staged, $installed)
    }

    $arguments = @($args | ForEach-Object {
        '"' + ($_ -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
    })
    if ($arguments.Count) {
        Start-Process -FilePath $installed -ArgumentList $arguments
    } else {
        Start-Process -FilePath $installed
    }
} catch {
    Write-Host $_.Exception.Message -ForegroundColor Red
    exit 1
} finally {
    if ($staged -and (Test-Path -LiteralPath $staged -PathType Leaf)) {
        Remove-Item -LiteralPath $staged -ErrorAction SilentlyContinue
    }
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
