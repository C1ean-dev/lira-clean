param([string]$Executable)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (!$Executable) { $Executable = Join-Path $root 'target\native-launcher\release\lira-native.exe' }
$Executable = (Resolve-Path -LiteralPath $Executable).Path
. (Join-Path $PSScriptRoot 'native-uia.ps1')

$testRoot = (Resolve-Path -LiteralPath (Join-Path $root 'target')).Path
$sandbox = Join-Path $testRoot ('lira-launcher-e2e-' + [Guid]::NewGuid().ToString('N'))
$savedPath = $env:Path
$savedLocal = $env:LOCALAPPDATA
$savedNative = $env:LIRA_TEST_NATIVE
$savedVs = $env:VSINSTALLDIR
$savedSdk = $env:WindowsSdkDir
$savedRedist = $env:VCToolsRedistDir
$mika = 'Lira Clean Nativo — Mika [--muted]'
$nara = 'Lira Clean Nativo — Nara [--muted]'
$bat = Join-Path $sandbox 'abrir-lira-nativo.bat'
$profiles = Join-Path $sandbox 'Perfis de teste'
$installed = Join-Path $sandbox 'Local\Programs\lira-clean-native\lira-native.exe'
$built = Join-Path $sandbox 'target\native-launcher\x86_64-pc-windows-msvc\release\lira-native.exe'
$buildLog = Join-Path $sandbox 'builds.txt'
$stdin = Join-Path $sandbox 'stdin.txt'

function Run-Launcher([int]$ExpectedExitCode, [switch]$Normal) {
    $mode = if ($Normal) { '' } else { '--duas-contas' }
    $command = '/d /s /c ""{0}" {2} --nome Mika --mute-audio --dados "{1}""' -f $bat, $profiles, $mode
    $launcher = Start-Process -FilePath $env:ComSpec -ArgumentList $command -WorkingDirectory $PSScriptRoot `
        -RedirectStandardInput $stdin -WindowStyle Hidden -PassThru
    $null = $launcher.Handle
    if (!$launcher.WaitForExit(20000)) {
        $launcher.Kill()
        throw '[--muted] O lançador não terminou a compilação e a instalação.'
    }
    if ($launcher.ExitCode -ne $ExpectedExitCode) {
        throw "[--muted] Esperava o código $ExpectedExitCode do lançador, recebi $($launcher.ExitCode)."
    }
}

function Assert-BuildOpened([int]$ExpectedBuilds) {
    foreach ($file in 'index.aff', 'index.dic', 'license', 'MPL-2.0.txt', 'SOURCE.md') {
        $source = Join-Path $root "src\native-prototype\assets\spelling\pt-BR\$file"
        $destination = Join-Path (Split-Path -Parent $installed) "ortografia\pt-BR\$file"
        if (!(Test-Path -LiteralPath $destination) -or (Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
            throw "[--muted] O lançador não instalou a fonte e a licença do dicionário: $file."
        }
    }
    $null = Wait-Control $mika 'Ainda sem mensagens'
    $null = Wait-Control $nara 'Ainda sem mensagens'
    foreach ($title in $mika, $nara) {
        $null = Wait-Control $title 'Convite do grupo'
        $null = Wait-Control $title 'Copiar convite' -Enabled
        Wait-Absent $title 'Copiar código'
        $window = Find-Named $desktop $children $title
        $process = Get-Process -Id $window.Current.ProcessId
        if ($process.Path -ne $installed) {
            throw "[--muted] '$title' abriu um executável fora da instalação de teste."
        }
    }
    $builds = @(Get-Content -LiteralPath $buildLog).Count
    if ($builds -ne $ExpectedBuilds) { throw "[--muted] Esperava $ExpectedBuilds compilações, recebi $builds." }
    if ((Get-FileHash -LiteralPath $installed).Hash -ne (Get-FileHash -LiteralPath $built).Hash) {
        throw '[--muted] O executável instalado difere do binário informado pelo Cargo.'
    }
    Click-Control $mika 'Editar perfil'
    $null = Wait-Control $mika 'Seu perfil'
}

try {
    foreach ($directory in 'scripts', 'src\native-prototype', 'Local') {
        $null = New-Item -ItemType Directory -Path (Join-Path $sandbox $directory) -Force
    }
    Copy-Item -LiteralPath (Join-Path $root 'abrir-lira-nativo.bat') -Destination $bat
    foreach ($script in 'Abrir-Lira-Nativo.ps1', 'release-local-core.ps1', 'release-setup.ps1') {
        Copy-Item -LiteralPath (Join-Path $root "scripts\$script") -Destination (Join-Path $sandbox 'scripts')
    }
    Copy-Item -LiteralPath (Join-Path $root 'src\native-prototype\Cargo.toml') -Destination (Join-Path $sandbox 'src\native-prototype')
    Copy-Item -LiteralPath (Join-Path $root 'src\native-prototype\assets') -Destination (Join-Path $sandbox 'src\native-prototype') -Recurse
    Set-Content -LiteralPath $stdin -Value ' ' -Encoding Ascii

    $env:LOCALAPPDATA = Join-Path $sandbox 'Local'
    $env:Path = "$sandbox;$savedPath"
    $env:LIRA_TEST_NATIVE = $Executable
    $env:VSINSTALLDIR = Join-Path $sandbox 'Visual Studio'
    $env:WindowsSdkDir = $sandbox
    $env:VCToolsRedistDir = $sandbox
    $cmakeRoot = Join-Path $env:VSINSTALLDIR 'Common7\IDE\CommonExtensions\Microsoft\CMake'
    $null = New-Item -ItemType Directory -Path (Join-Path $cmakeRoot 'CMake\bin'), (Join-Path $cmakeRoot 'Ninja') -Force
    Add-Type -OutputAssembly (Join-Path $sandbox 'cl.exe') -OutputType ConsoleApplication -TypeDefinition @'
public static class BuildToolFixture {
    public static int Main(string[] args) { return args.Length == 1 && args[0] == "--version" ? 0 : 2; }
}
'@
    Copy-Item -LiteralPath (Join-Path $sandbox 'cl.exe') -Destination (Join-Path $cmakeRoot 'CMake\bin\cmake.exe')
    Copy-Item -LiteralPath (Join-Path $sandbox 'cl.exe') -Destination (Join-Path $cmakeRoot 'Ninja\ninja.exe')
    Add-Type -OutputAssembly (Join-Path $sandbox 'cargo.exe') -OutputType ConsoleApplication -TypeDefinition @'
using System;
using System.IO;
using System.Linq;

public static class CargoFixture {
    public static int Main(string[] args) {
        var root = AppDomain.CurrentDomain.BaseDirectory;
        var paths = Environment.GetEnvironmentVariable("PATH").Split(Path.PathSeparator);
        var cmakeRoot = Path.Combine(root, "Visual Studio", "Common7", "IDE", "CommonExtensions", "Microsoft", "CMake");
        if (!paths.Contains(Path.Combine(cmakeRoot, "CMake", "bin"), StringComparer.OrdinalIgnoreCase) ||
            !paths.Contains(Path.Combine(cmakeRoot, "Ninja"), StringComparer.OrdinalIgnoreCase)) {
            Console.Error.WriteLine("O Cargo nao recebeu o CMake e o Ninja do Visual Studio.");
            return 2;
        }
        var manifest = Path.Combine(root, "src", "native-prototype", "Cargo.toml");
        var target = Path.Combine(root, "target", "native-launcher");
        var expected = new[] {
            "build", "--locked", "--release", "--manifest-path", manifest, "--target-dir", target,
            "--bin", "lira-native", "--message-format=json-render-diagnostics"
        };
        if (!Environment.CurrentDirectory.Equals(root.TrimEnd(Path.DirectorySeparatorChar), StringComparison.OrdinalIgnoreCase)
            || string.Join("\n", args) != string.Join("\n", expected) || !File.Exists(manifest)) {
            Console.Error.WriteLine("Argumentos inesperados para o Cargo.");
            return 2;
        }

        var log = Path.Combine(root, "builds.txt");
        var count = File.Exists(log) ? File.ReadAllLines(log).Length + 1 : 1;
        File.AppendAllText(log, count + Environment.NewLine);
        var output = Path.Combine(target, "x86_64-pc-windows-msvc", "release");
        Directory.CreateDirectory(output);
        var artifact = Path.Combine(output, "lira-native.exe");
        File.Copy(Environment.GetEnvironmentVariable("LIRA_TEST_NATIVE"), artifact, true);
        using (var file = File.Open(artifact, FileMode.Append)) {
            file.WriteByte((byte)count);
        }

        Console.WriteLine("{\"reason\":\"compiler-artifact\",\"target\":{\"name\":\"lira-native\",\"kind\":[\"bin\"]},\"executable\":\""
            + artifact.Replace("\\", "\\\\") + "\"}");
        return count == 3 ? 7 : 0;
    }
}
'@
    Run-Launcher 0
    Assert-BuildOpened 1
    $previous = Get-Process -Name 'lira-native' | Where-Object Path -EQ $installed
    $firstHash = (Get-FileHash -LiteralPath $installed).Hash

    Click-Control $mika 'Close window'
    Run-Launcher 0
    Assert-BuildOpened 2
    $currentHash = (Get-FileHash -LiteralPath $installed).Hash
    if ($firstHash -eq $currentHash -or ($previous | Where-Object { !$_.HasExited })) {
        throw '[--muted] O segundo build deveria substituir o executável e reabrir as duas contas.'
    }

    $current = Get-Process -Name 'lira-native' | Where-Object Path -EQ $installed
    Run-Launcher 1
    if (@(Get-Content -LiteralPath $buildLog).Count -ne 3 -or
        (Get-FileHash -LiteralPath $installed).Hash -ne $currentHash -or ($current | Where-Object HasExited)) {
        throw '[--muted] Uma falha do Cargo alterou a instalação ou encerrou as contas abertas.'
    }
    $null = Wait-Control $mika 'Seu perfil'
    Click-Control $mika 'Close window'
    Run-Launcher 0 -Normal
    $null = Wait-Control $mika 'Ainda sem mensagens'
    if (Find-Named $desktop $children $nara) { throw '[--muted] O lançador normal abriu uma segunda conta de teste.' }
    if (@(Get-Content -LiteralPath $buildLog).Count -ne 4 -or
        @(Get-Process -Name 'lira-native' | Where-Object Path -EQ $installed).Count -ne 1) {
        throw '[--muted] O lançador normal não abriu somente a instalação recém-compilada.'
    }
    $null = Wait-Control $mika 'Copiar convite' -Enabled
    Wait-Absent $mika 'Código do grupo local'
    Click-Control $mika 'Criar grupo'
    $null = Wait-Control $mika 'Nome do grupo'
    Wait-Absent $mika 'Grupo pela internet'
    Wait-Absent $mika 'Código do grupo'
    $nameCondition = [Windows.Automation.AndCondition]::new(
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit),
        [Windows.Automation.PropertyCondition]::new([Windows.Automation.AutomationElement]::NameProperty, 'Nome do grupo')
    )
    $value = $null
    $deadline = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $window = Find-Named $desktop $children $mika
        $name = $window.FindFirst($descendants, $nameCondition)
        if ($name -and $name.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$value)) {
            $value.SetValue('Convite acessível pelo lançador')
            do {
                if ($value.Current.Value -ceq 'Convite acessível pelo lançador') { break }
                Start-Sleep -Milliseconds 100
            } while ([DateTime]::UtcNow -lt $deadline)
            break
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    if (!$value -or $value.Current.Value -cne 'Convite acessível pelo lançador') { throw '[--muted] O nome do grupo não recebeu o texto pela interface.' }
    Click-Control $mika 'Confirmar grupo'
    $null = Wait-Control $mika 'Convite do grupo'
    $null = Wait-Control $mika 'Copiar convite' -Enabled
    $null = Wait-Control $mika 'Convite acessível pelo lançador'
    Wait-Absent $mika 'Copiar código'
    Write-Output '[--muted] O lançador compilou a cada execução, abriu o binário recém-instalado e preservou as contas após uma falha do Cargo.'
    Write-Output '[--muted] A abertura normal e --duas-contas usam somente grupos de internet, com Copiar convite visível e sem código local.'
} finally {
    Get-Process -Name 'lira-native' -ErrorAction SilentlyContinue | Where-Object Path -EQ $installed |
        ForEach-Object { Close-Prototype $_ }
    $env:Path = $savedPath
    $env:LOCALAPPDATA = $savedLocal
    $env:LIRA_TEST_NATIVE = $savedNative
    $env:VSINSTALLDIR = $savedVs
    $env:WindowsSdkDir = $savedSdk
    $env:VCToolsRedistDir = $savedRedist
    if (Test-Path -LiteralPath $sandbox) {
        $resolved = (Resolve-Path -LiteralPath $sandbox).Path
        if ($resolved.StartsWith($testRoot.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
            Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
