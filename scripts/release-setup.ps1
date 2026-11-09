function Find-ReleaseFile {
    param([string]$Name,[string[]]$Candidates)
    foreach($path in $Candidates){
        if($path -and (Test-Path -LiteralPath $path -PathType Leaf)){return (Resolve-Path -LiteralPath $path).Path}
    }
    $command=Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if($command){return $command.Source}
}

function Require-ReleaseTool([string]$Name,[string[]]$Candidates){
    $file=Find-ReleaseFile $Name $Candidates
    if(!$file){throw "Ferramenta ausente: $Name. Execute Publicar-Atualizacao.cmd -SetupOnly ou consulte docs/releases.md."}
    return $file
}

function Read-ReleaseTool([string]$Name,[string]$File,[string[]]$Arguments){
    if($File){try {return Invoke-ReleaseCommand $Name $File $Arguments $true} catch {Write-Host $_.Exception.Message}}
}

function Update-ReleasePath {
    foreach($scope in @('Machine','User')){
        $path=[Environment]::GetEnvironmentVariable('Path',$scope)
        if($path){$env:Path=(@($env:Path -split ';')+@([Environment]::ExpandEnvironmentVariables($path) -split ';') | Select-Object -Unique) -join ';'}
    }
}

function Install-ReleasePackage([string]$Id,[string[]]$Options=@()){
    $winget=Find-ReleaseFile 'winget.exe' @()
    if(!$winget){throw "WinGet ausente. Instale o App Installer do Windows para preparar $Id."}
    Invoke-ReleaseCommand "Instalar $Id" $winget (@('install','--id',$Id,'--exact','--source','winget','--accept-source-agreements','--accept-package-agreements')+$Options)
    Update-ReleasePath
}

function Save-ReleaseDownload([string]$Uri,[string]$Path){
    Write-Host "Baixando $Uri"
    $ProgressPreference='SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing -Uri $Uri -OutFile $Path
}

function Find-ReleaseJavaHome([string]$ConfiguredHome){
    $java=Find-ReleaseFile 'java.exe' @()
    $fromPath=if($java){Split-Path -Parent (Split-Path -Parent $java)}
    $temurin=@(Get-ChildItem -LiteralPath (Join-Path $env:ProgramFiles 'Eclipse Adoptium') -Directory -Filter 'jdk-17*' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | ForEach-Object {$_.FullName})
    foreach($homePath in @($ConfiguredHome,$env:JAVA_HOME,$fromPath)+$temurin){
        if(!$homePath){continue}
        $java=Join-Path $homePath 'bin/java.exe'
        if(!(Test-Path -LiteralPath $java -PathType Leaf) -or !(Test-Path -LiteralPath (Join-Path $homePath 'bin/javac.exe') -PathType Leaf)){continue}
        $version=Read-ReleaseTool 'JavaVersion' $java @('--version')
        if($version -match '(?:openjdk|java)\s+(\d+)' -and [int]$Matches[1] -ge 17){return $homePath}
    }
}

function Initialize-ReleaseCompiler([string]$Cache,[switch]$Install){
    if($env:VCToolsRedistDir -and $env:WindowsSdkDir -and (Find-ReleaseFile 'cl.exe' @())){return}
    $installer=Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer'
    $wherePath=Join-Path $installer 'vswhere.exe'
    $whereArgs=@('-latest','-products','*','-requires','Microsoft.VisualStudio.Component.VC.Tools.x86.x64','-find','VC/Auxiliary/Build/vcvars64.bat')
    $vswhere=Find-ReleaseFile 'vswhere.exe' @($wherePath)
    $vcvars=Read-ReleaseTool 'VisualCpp' $vswhere $whereArgs
    if(!$vcvars -and $Install){
        $workload='Microsoft.VisualStudio.Workload.VCTools'
        $installed=Read-ReleaseTool 'VisualStudioBuildTools' $vswhere @('-latest','-products','Microsoft.VisualStudio.Product.BuildTools','-property','installationPath')
        if($installed){
            $vsInstaller=Require-ReleaseTool 'vs_installer.exe' @((Join-Path $installer 'vs_installer.exe'))
            Invoke-ReleaseCommand 'Instalar C++ no Visual Studio Build Tools' $vsInstaller @('modify','--installPath',$installed,'--add',$workload,'--includeRecommended','--passive','--norestart')
        } else {
            Install-ReleasePackage 'Microsoft.VisualStudio.2022.BuildTools' @('--override',"--wait --passive --norestart --add $workload --includeRecommended")
        }
        $vswhere=Require-ReleaseTool 'vswhere.exe' @($wherePath)
        $vcvars=Read-ReleaseTool 'VisualCpp' $vswhere $whereArgs
    }
    if(!$vcvars -or !(Test-Path -LiteralPath $vcvars -PathType Leaf)){throw 'Ferramentas C++ x64 indisponiveis. Execute Publicar-Atualizacao.cmd -SetupOnly.'}
    $bootstrap=Join-Path $Cache 'compiler-env.cmd'
    $env:LIRA_RELEASE_VCVARS=$vcvars
    [IO.File]::WriteAllText($bootstrap,"@echo off`r`ncall `"%LIRA_RELEASE_VCVARS%`" >nul`r`nif errorlevel 1 exit /b %errorlevel%`r`nset`r`n",[Text.Encoding]::ASCII)
    try {
        $compiler=@(& $bootstrap)
        if($LASTEXITCODE -ne 0){throw 'Falha ao preparar o compilador C++.'}
        foreach($entry in $compiler){if($entry -match '^([^=]+)=(.*)$'){[Environment]::SetEnvironmentVariable($Matches[1],$Matches[2],'Process')}}
    } finally {Remove-Item -LiteralPath $bootstrap}
    if(!$env:WindowsSdkDir -or !$env:VCToolsRedistDir -or !(Find-ReleaseFile 'cl.exe' @())){throw 'O Visual Studio precisa do Windows SDK e das ferramentas C++ x64 com redistribuivel.'}
}

function Initialize-ReleaseCMake([switch]$Install){
    $cmakePaths=@((Join-Path $env:ProgramFiles 'CMake/bin/cmake.exe'))
    $ninjaPaths=@()
    if($env:VSINSTALLDIR){
        $bundled=Join-Path $env:VSINSTALLDIR 'Common7/IDE/CommonExtensions/Microsoft/CMake'
        $cmakePaths=@((Join-Path $bundled 'CMake/bin/cmake.exe'))+$cmakePaths
        $ninjaPaths+=Join-Path $bundled 'Ninja/ninja.exe'
    }
    foreach($tool in @(
        @{Name='cmake.exe';Package='Kitware.CMake';Paths=$cmakePaths;Check='CMakeVersion'},
        @{Name='ninja.exe';Package='Ninja-build.Ninja';Paths=$ninjaPaths;Check='NinjaVersion'}
    )){
        if($Install -and !(Find-ReleaseFile $tool.Name $tool.Paths)){Install-ReleasePackage $tool.Package}
        $file=Require-ReleaseTool $tool.Name $tool.Paths
        $env:Path=(Split-Path -Parent $file)+';'+$env:Path
        $null=Invoke-ReleaseCommand $tool.Check $file @('--version') $true
    }
}

function Initialize-ReleaseRust([string]$Root,[hashtable]$Settings,[string]$Cache,[switch]$Install){
    $localTools=Join-Path $Root 'target/native-validation'
    if($Settings.CargoHome){$env:CARGO_HOME=$Settings.CargoHome}
    elseif(!$env:CARGO_HOME -and (Test-Path -LiteralPath (Join-Path $localTools 'cargo/bin/cargo.exe'))){$env:CARGO_HOME=Join-Path $localTools 'cargo'}
    if($Settings.RustupHome){$env:RUSTUP_HOME=$Settings.RustupHome}
    elseif(!$env:RUSTUP_HOME -and $env:CARGO_HOME -eq (Join-Path $localTools 'cargo')){$env:RUSTUP_HOME=Join-Path $localTools 'rustup'}
    if($Settings.RustToolchain){$env:RUSTUP_TOOLCHAIN=$Settings.RustToolchain}
    if($Settings.CargoHttpMultiplexing -is [bool]){$env:CARGO_HTTP_MULTIPLEXING=$Settings.CargoHttpMultiplexing.ToString().ToLowerInvariant()}
    $cargoHome=if($env:CARGO_HOME){$env:CARGO_HOME}else{Join-Path $env:USERPROFILE '.cargo'}
    $bin=Join-Path $cargoHome 'bin'
    $rustupPath=Join-Path $bin 'rustup.exe'
    $cargoPath=Join-Path $bin 'cargo.exe'
    $rustup=Find-ReleaseFile 'rustup.exe' @($rustupPath)
    if(!$rustup -and $Install){
        $installer=Join-Path $Cache 'rustup-init.exe'
        Save-ReleaseDownload 'https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe' $installer
        Invoke-ReleaseCommand 'Instalar Rust e Cargo' $installer @('-y','--no-modify-path','--default-host','x86_64-pc-windows-msvc','--default-toolchain','stable','--profile','minimal')
    }
    $rustup=Require-ReleaseTool 'rustup.exe' @($rustupPath)
    $cargo=Require-ReleaseTool 'cargo.exe' @((Join-Path (Split-Path -Parent $rustup) 'cargo.exe'),$cargoPath)
    $env:Path=$bin+';'+(Split-Path -Parent $cargo)+';'+$env:Path
    if($Install -and !(Read-ReleaseTool 'RustToolchain' $rustup @('show','active-toolchain'))){
        if($env:RUSTUP_TOOLCHAIN){Invoke-ReleaseCommand 'Instalar toolchain Rust' $rustup @('toolchain','install',$env:RUSTUP_TOOLCHAIN,'--profile','minimal')}
        else{Invoke-ReleaseCommand 'Instalar toolchain Rust' $rustup @('default','stable')}
    }
    foreach($component in @('rustfmt','clippy')){
        $command=if($component -eq 'rustfmt'){'fmt'}else{'clippy'}
        if(!(Read-ReleaseTool $component $cargo @($command,'--version'))){
            if(!$Install){throw "Componente Rust ausente: $component. Execute Publicar-Atualizacao.cmd -SetupOnly."}
            Invoke-ReleaseCommand "Instalar $component" $rustup @('component','add',$component)
            $null=Invoke-ReleaseCommand $component $cargo @($command,'--version') $true
        }
    }
    if(!(Read-ReleaseTool 'CargoNdk' $cargo @('ndk','--version'))){
        if(!$Install){throw 'cargo-ndk ausente. Execute Publicar-Atualizacao.cmd -SetupOnly.'}
        Invoke-ReleaseCommand 'Instalar cargo-ndk' $cargo @('install','cargo-ndk','--version','4.1.2','--locked')
        $null=Invoke-ReleaseCommand 'CargoNdk' $cargo @('ndk','--version') $true
    }
    $targets=@('aarch64-linux-android','x86_64-linux-android')
    $installed=(Invoke-ReleaseCommand 'AndroidRustTargets' $rustup @('target','list','--installed') $true) -split '\r?\n'
    $missing=@($targets | Where-Object {$_ -notin $installed})
    if($missing.Count){
        if(!$Install){throw 'Destinos Rust para Android ausentes. Execute Publicar-Atualizacao.cmd -SetupOnly.'}
        Invoke-ReleaseCommand 'Instalar destinos Rust para Android' $rustup (@('target','add')+$missing)
    }
    return $cargo
}

function Install-ReleaseAndroidCli([string]$Sdk,[string]$Cache){
    $archive='commandlinetools-win-15859902_latest.zip'
    $hash='90AE805D20434428BFFCB699C290860F19BB5F66A67E6B330067E3DE801FB04A'
    $zip=Join-Path $Cache $archive
    if(!(Test-Path -LiteralPath $zip -PathType Leaf) -or (Get-ReleaseHash $zip) -cne $hash){
        Save-ReleaseDownload "https://dl.google.com/android/repository/$archive" $zip
    }
    if((Get-ReleaseHash $zip) -cne $hash){throw 'Checksum invalido nas ferramentas do Android SDK.'}
    $staging=Join-Path $Cache 'android-cli'
    Expand-Archive -LiteralPath $zip -DestinationPath $staging -Force
    $destination=Join-Path $Sdk 'cmdline-tools/latest'
    $null=New-Item -ItemType Directory -Path $destination -Force
    Get-ChildItem -LiteralPath (Join-Path $staging 'cmdline-tools') | Copy-Item -Destination $destination -Recurse -Force
    return (Join-Path $destination 'bin/sdkmanager.bat')
}

function Get-ReleaseAndroidTools([hashtable]$Settings,[string]$Cache,[switch]$Install){
    $sdk=$Settings.AndroidSdk
    if(!$sdk){$sdk=$env:ANDROID_HOME};if(!$sdk){$sdk=$env:ANDROID_SDK_ROOT}
    if(!$sdk){$sdk=Join-Path $env:LOCALAPPDATA 'Android/Sdk'}
    if($Settings.AndroidUserHome){$env:ANDROID_USER_HOME=$Settings.AndroidUserHome}
    $env:ANDROID_HOME=$sdk;$env:ANDROID_SDK_ROOT=$sdk
    $env:ANDROID_NDK_HOME=Join-Path $sdk 'ndk/28.2.13676358'
    $packages=[ordered]@{
        'platforms;android-35'=@('platforms/android-35/android.jar')
        'ndk;28.2.13676358'=@('ndk/28.2.13676358/toolchains/llvm/prebuilt/windows-x86_64/bin/clang.exe')
        'build-tools;35.0.0'=@('build-tools/35.0.0/apksigner.bat','build-tools/35.0.0/zipalign.exe')
        'platform-tools'=@('platform-tools/adb.exe')
        'emulator'=@('emulator/emulator.exe')
        'system-images;android-35;google_apis;x86_64'=@('system-images/android-35/google_apis/x86_64/system.img')
    }
    $missing=@(foreach($package in $packages.Keys){
        foreach($relative in $packages[$package]){
            if(!(Test-Path -LiteralPath (Join-Path $sdk $relative) -PathType Leaf)){$package;break}
        }
    })
    $cli=@(Get-ChildItem -LiteralPath (Join-Path $sdk 'cmdline-tools') -Directory -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending | Where-Object {
            (Test-Path -LiteralPath (Join-Path $_.FullName 'bin/sdkmanager.bat') -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $_.FullName 'bin/avdmanager.bat') -PathType Leaf)
        }) | Select-Object -First 1
    $sdkManager=if($cli){Join-Path $cli.FullName 'bin/sdkmanager.bat'}
    if(!$sdkManager -and $Install){$sdkManager=Install-ReleaseAndroidCli $sdk $Cache}
    if(!$sdkManager){throw 'Ferramentas do Android SDK ausentes. Execute Publicar-Atualizacao.cmd -SetupOnly.'}
    if($missing.Count){
        if(!$Install){throw "Pacotes do Android SDK ausentes: $($missing -join ', '). Execute Publicar-Atualizacao.cmd -SetupOnly."}
        Write-Host 'Android SDK: revise e confirme as licencas dos pacotes solicitados.'
        Invoke-ReleaseCommand 'Instalar pacotes do Android SDK' $sdkManager (@("--sdk_root=$sdk",'--install')+$missing)
        foreach($package in $missing){
            foreach($relative in $packages[$package]){
                if(!(Test-Path -LiteralPath (Join-Path $sdk $relative) -PathType Leaf)){throw "Pacote Android indisponivel apos a instalacao: $package. Confira as licencas e o log."}
            }
        }
    }
    return @{
        ApkSigner=(Join-Path $sdk 'build-tools/35.0.0/apksigner.bat')
        ZipAlign=(Join-Path $sdk 'build-tools/35.0.0/zipalign.exe')
        Adb=(Join-Path $sdk 'platform-tools/adb.exe')
        Emulator=(Join-Path $sdk 'emulator/emulator.exe')
        AvdManager=(Require-ReleaseTool 'avdmanager.bat' @((Join-Path (Split-Path -Parent $sdkManager) 'avdmanager.bat')))
    }
}

function Get-LocalReleaseTools([string]$Root,[hashtable]$Settings,[switch]$Install){
    $cache=Join-Path $Root 'target/local-release'
    $null=New-Item -ItemType Directory -Path $cache -Force
    $nodePaths=@((Join-Path $env:ProgramFiles 'nodejs/node.exe'))
    $node=Find-ReleaseFile 'node.exe' $nodePaths
    $version=$null
    $versionText=Read-ReleaseTool 'NodeVersion' $node @('-p','process.versions.node')
    $supported=[Version]::TryParse($versionText,[ref]$version) -and $version -ge [Version]'22.12.0'
    if($Install -and !$supported){
        Install-ReleasePackage 'OpenJS.NodeJS.LTS'
        $node=Require-ReleaseTool 'node.exe' $nodePaths
        $versionText=Invoke-ReleaseCommand 'NodeVersion' $node @('-p','process.versions.node') $true
        $supported=[Version]::TryParse($versionText,[ref]$version) -and $version -ge [Version]'22.12.0'
    }
    if(!$supported){throw 'Node.js 22.12 ou posterior indisponivel. Execute Publicar-Atualizacao.cmd -SetupOnly.'}
    $paths=@{
        'git.exe'=@((Join-Path $env:ProgramFiles 'Git/cmd/git.exe'))
        'gh.exe'=@((Join-Path $env:ProgramFiles 'GitHub CLI/gh.exe'))
    }
    $ids=[ordered]@{'git.exe'='Git.Git';'gh.exe'='GitHub.cli'}
    $tools=@{Node=$node}
    foreach($name in $ids.Keys){
        if($Install -and !(Find-ReleaseFile $name $paths[$name])){Install-ReleasePackage $ids[$name]}
        $tools[$name]=Require-ReleaseTool $name $paths[$name]
    }
    $env:Path=(Split-Path -Parent $tools['git.exe'])+';'+$env:Path
    $javaHome=Find-ReleaseJavaHome $Settings.JavaHome
    if(!$javaHome -and $Install){
        Install-ReleasePackage 'EclipseAdoptium.Temurin.17.JDK'
        $javaHome=Find-ReleaseJavaHome $Settings.JavaHome
    }
    if(!$javaHome){throw 'JDK 17 ou posterior indisponivel. Execute Publicar-Atualizacao.cmd -SetupOnly.'}
    $env:JAVA_HOME=$javaHome
    $env:Path=(Join-Path $javaHome 'bin')+';'+$env:Path
    Initialize-ReleaseCompiler $cache -Install:$Install
    Initialize-ReleaseCMake -Install:$Install
    $tools.Cargo=Initialize-ReleaseRust $Root $Settings $cache -Install:$Install
    $tools.Gh=$tools['gh.exe']
    if($Settings.GradleUserHome){$env:GRADLE_USER_HOME=$Settings.GradleUserHome}
    $tools.Gradle=Require-ReleaseTool 'gradle.bat' @($Settings.Gradle,(Join-Path $Root 'android/gradlew.bat'))
    $android=Get-ReleaseAndroidTools $Settings $cache -Install:$Install
    $nsisPaths=@($Settings.Nsis,(Join-Path $Root 'target/nsis/compiler/makensis.exe'),(Join-Path ${env:ProgramFiles(x86)} 'NSIS/makensis.exe'),(Join-Path $env:ProgramFiles 'NSIS/makensis.exe'))
    if($Install -and !(Find-ReleaseFile 'makensis.exe' $nsisPaths)){Install-ReleasePackage 'NSIS.NSIS'}
    $tools.Nsis=Require-ReleaseTool 'makensis.exe' $nsisPaths
    if($Install){$null=Invoke-ReleaseCommand 'GradleVersion' $tools.Gradle @('--version') $true}
    return $tools+$android
}
