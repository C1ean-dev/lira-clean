$env:ProgramFiles=Join-Path $env:LIRA_FIXTURE_ROOT 'program files'
${env:ProgramFiles(x86)}=$env:ProgramFiles
function Update-ReleasePath {}

function Write-FixtureFile([string]$Path,[string]$Value='fixture'){
    if(![IO.Path]::GetFullPath($Path).StartsWith($env:LIRA_FIXTURE_ROOT+'\',[StringComparison]::OrdinalIgnoreCase)){
        throw 'Caminho fora do diretorio de teste.'
    }
    $null=[IO.Directory]::CreateDirectory((Split-Path -Parent $Path))
    [IO.File]::WriteAllText($Path,$Value,[Text.Encoding]::ASCII)
}

function Record-FixtureStep([string]$Name){
    [IO.File]::AppendAllText((Join-Path $env:LIRA_FIXTURE_ROOT 'steps.txt'),$Name+[Environment]::NewLine,[Text.Encoding]::ASCII)
}

function Save-ReleaseDownload([string]$Uri,[string]$Path){
    if($Uri -cne 'https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe'){throw 'Download inesperado.'}
    Write-FixtureFile $Path
}

function Install-ReleaseAndroidCli([string]$Sdk,[string]$Cache){
    Record-FixtureStep 'Android CLI'
    $bin=Join-Path $Sdk 'cmdline-tools/test/bin'
    Write-FixtureFile (Join-Path $bin 'avdmanager.bat')
    $sdkManager=Join-Path $bin 'sdkmanager.bat'
    Write-FixtureFile $sdkManager
    return $sdkManager
}

function Invoke-ReleaseCommand {
    param([string]$Name,[string]$File,[string[]]$Arguments,[bool]$Capture=$false)
    Record-FixtureStep $Name
    $rust=Join-Path $env:LIRA_FIXTURE_ROOT 'rust'
    switch ($Name){
        'NodeVersion' {return [IO.File]::ReadAllText($File)}
        'GradleVersion' {if($Arguments[-1] -ne '--version'){throw 'A preparacao tentou compilar.'};return 'Gradle 8.11.1'}
        'JavaVersion' {return [IO.File]::ReadAllText($File)}
        'Instalar OpenJS.NodeJS.LTS' {Write-FixtureFile (Join-Path $env:ProgramFiles 'nodejs/node.exe') '24.0.0';return}
        'Instalar Git.Git' {Write-FixtureFile (Join-Path $env:ProgramFiles 'Git/cmd/git.exe');return}
        'Instalar GitHub.cli' {Write-FixtureFile (Join-Path $env:ProgramFiles 'GitHub CLI/gh.exe');return}
        'Instalar Kitware.CMake' {Write-FixtureFile (Join-Path $env:ProgramFiles 'CMake/bin/cmake.exe');return}
        'Instalar Ninja-build.Ninja' {Write-FixtureFile (Join-Path $env:LIRA_FIXTURE_BIN 'ninja.exe');return}
        {$_ -in @('CMakeVersion','NinjaVersion')} {
            if($Arguments[-1] -ne '--version' -or (Get-Command (Split-Path -Leaf $File)).Source -ne $File){throw 'Ferramenta nativa indisponivel no PATH da sessao.'}
            return 'installed'
        }
        'Instalar NSIS.NSIS' {Write-FixtureFile (Join-Path ${env:ProgramFiles(x86)} 'NSIS/makensis.exe');return}
        'Instalar EclipseAdoptium.Temurin.17.JDK' {
            $bin=Join-Path $env:ProgramFiles 'Eclipse Adoptium/jdk-17-fixture/bin'
            Write-FixtureFile (Join-Path $bin 'java.exe') 'openjdk 17.0.1'
            Write-FixtureFile (Join-Path $bin 'javac.exe')
            return
        }
        'Instalar Microsoft.VisualStudio.2022.BuildTools' {
            if($Arguments[-1] -notmatch 'Workload\.VCTools --includeRecommended'){throw 'Carga C++ ausente.'}
            Write-FixtureFile (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe')
            Write-FixtureFile (Join-Path $env:LIRA_FIXTURE_BIN 'cl.exe')
            Write-FixtureFile (Join-Path $env:LIRA_FIXTURE_ROOT 'vcvars64.bat') "@echo off`r`nset WindowsSdkDir=fixture`r`nset VCToolsRedistDir=fixture`r`nset `"ProgramFiles=$env:ProgramFiles`"`r`nset `"ProgramFiles(x86)=${env:ProgramFiles(x86)}`"`r`n"
            return
        }
        'VisualCpp' {return (Join-Path $env:LIRA_FIXTURE_ROOT 'vcvars64.bat')}
        'Instalar Rust e Cargo' {
            if('-y' -notin $Arguments -or '--no-modify-path' -notin $Arguments){throw 'Argumentos inesperados no Rustup.'}
            foreach($name in @('cargo.exe','rustup.exe')){Write-FixtureFile (Join-Path $env:CARGO_HOME "bin/$name")}
            return
        }
        'RustToolchain' {return 'stable-x86_64-pc-windows-msvc (default)'}
        {$_ -in @('rustfmt','clippy','CargoNdk')} {
            if(!(Test-Path -LiteralPath (Join-Path $rust $Name))){throw "Fixture ausente: $Name"}
            return 'installed'
        }
        'Instalar rustfmt' {Write-FixtureFile (Join-Path $rust 'rustfmt');return}
        'Instalar clippy' {Write-FixtureFile (Join-Path $rust 'clippy');return}
        'Instalar cargo-ndk' {
            if('4.1.2' -notin $Arguments -or '--locked' -notin $Arguments){throw 'Versao cargo-ndk ausente.'}
            if($env:CARGO_HTTP_MULTIPLEXING -cne 'false'){throw 'Configuracao local do Cargo ignorada.'}
            Write-FixtureFile (Join-Path $rust 'CargoNdk');return
        }
        'AndroidRustTargets' {
            if(Test-Path -LiteralPath (Join-Path $rust 'targets')){return [IO.File]::ReadAllText((Join-Path $rust 'targets'))}
            return 'x86_64-pc-windows-msvc'
        }
        'Instalar destinos Rust para Android' {Write-FixtureFile (Join-Path $rust 'targets') ($Arguments[2..3] -join "`n");return}
        'Instalar pacotes do Android SDK' {
            if($Arguments[1] -ne '--install'){throw 'Comando Android invalido.'}
            if($env:JAVA_HOME -notlike '*jdk-17-fixture'){throw 'Android recebeu o Java antigo.'}
            $expected=@('ndk;28.2.13676358','build-tools;35.0.0','platform-tools','emulator','system-images;android-35;google_apis;x86_64')
            if(($Arguments[2..($Arguments.Count-1)] -join '|') -ne ($expected -join '|')){throw 'SDK tentou instalar o conjunto errado de pacotes.'}
            foreach($path in @('ndk/28.2.13676358/toolchains/llvm/prebuilt/windows-x86_64/bin/clang.exe','build-tools/35.0.0/apksigner.bat','build-tools/35.0.0/zipalign.exe','platform-tools/adb.exe','emulator/emulator.exe','system-images/android-35/google_apis/x86_64/system.img')){
                Write-FixtureFile (Join-Path $env:ANDROID_HOME $path)
            }
            return
        }
        default {throw "Comando fora da preparacao: $Name"}
    }
}
