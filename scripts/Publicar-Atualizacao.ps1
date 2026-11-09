param([switch]$CheckOnly,[switch]$BuildOnly,[string]$Version,[string]$Branch='main')
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'release-local-core.ps1')

function Find-ReleaseFile {
    param([string]$Name,[string[]]$Candidates)
    foreach($path in $Candidates){if($path -and (Test-Path -LiteralPath $path -PathType Leaf)){return (Resolve-Path -LiteralPath $path).Path}}
    $command=Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if($command){return $command.Source}
    throw "Ferramenta ausente: $Name. Consulte docs/releases.md e release.local.example.json."
}

function Get-LocalReleasePlan {
    param([string]$Root,[string]$RequestedVersion,[string]$TargetBranch)
    $settings=@{}
    $config=Join-Path $Root 'release.local.json'
    if(Test-Path -LiteralPath $config){$json=Get-Content -LiteralPath $config -Raw | ConvertFrom-Json;foreach($item in $json.PSObject.Properties){$settings[$item.Name]=$item.Value}}
    $localTools=Join-Path $Root 'target/native-validation'
    if($settings.CargoHome){$env:CARGO_HOME=$settings.CargoHome}
    elseif(Test-Path -LiteralPath (Join-Path $localTools 'cargo/bin/cargo.exe')){$env:CARGO_HOME=Join-Path $localTools 'cargo'}
    if($settings.RustupHome){$env:RUSTUP_HOME=$settings.RustupHome}
    elseif($env:CARGO_HOME -eq (Join-Path $localTools 'cargo')){$env:RUSTUP_HOME=Join-Path $localTools 'rustup'}
    if($settings.RustToolchain){$env:RUSTUP_TOOLCHAIN=$settings.RustToolchain}
    $cargoCandidates=@((Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe'))
    if($env:CARGO_HOME){$cargoCandidates=@((Join-Path $env:CARGO_HOME 'bin/cargo.exe'))+$cargoCandidates}
    $cargo=Find-ReleaseFile 'cargo.exe' $cargoCandidates
    $env:Path=(Split-Path -Parent $cargo)+';'+$env:Path
    $node=Find-ReleaseFile 'node.exe' @()
    $gh=Find-ReleaseFile 'gh.exe' @()
    $null=Find-ReleaseFile 'git.exe' @()
    if([Version](Invoke-ReleaseCommand 'NodeVersion' $node @('-p','process.versions.node') $true) -lt [Version]'22.12.0'){throw 'Instale Node.js 22.12 ou posterior.'}
    if($settings.JavaHome){$env:JAVA_HOME=$settings.JavaHome}
    if($env:JAVA_HOME){$env:Path=(Join-Path $env:JAVA_HOME 'bin')+';'+$env:Path}
    $java=Find-ReleaseFile 'java.exe' @()
    $javaVersion=Invoke-ReleaseCommand 'JavaVersion' $java @('--version') $true
    if($javaVersion -notmatch '(?:openjdk|java)\s+(\d+)' -or [int]$Matches[1] -lt 17){throw 'Use Java 17 ou posterior em JAVA_HOME ou JavaHome.'}
    if(!$env:VCToolsRedistDir){
        $vswhere=Find-ReleaseFile 'vswhere.exe' @((Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'))
        $vcvars=Invoke-ReleaseCommand 'VisualCpp' $vswhere @('-latest','-products','*','-requires','Microsoft.VisualStudio.Component.VC.Tools.x86.x64','-find','VC/Auxiliary/Build/vcvars64.bat') $true
        if(!$vcvars -or !(Test-Path -LiteralPath $vcvars)){throw 'Instale as ferramentas C++ x64 do Visual Studio.'}
        $bootstrap=Join-Path $Root 'target/local-release/compiler-env.cmd'
        $null=New-Item -ItemType Directory -Path (Split-Path -Parent $bootstrap) -Force
        $env:LIRA_RELEASE_VCVARS=$vcvars
        [IO.File]::WriteAllText($bootstrap,"@echo off`r`ncall `"%LIRA_RELEASE_VCVARS%`" >nul`r`nif errorlevel 1 exit /b %errorlevel%`r`nset`r`n",[Text.Encoding]::ASCII)
        $compiler=@(& $bootstrap)
        if($LASTEXITCODE -ne 0){throw 'Falha ao preparar o compilador C++.'}
        foreach($entry in $compiler){if($entry -match '^([^=]+)=(.*)$'){[Environment]::SetEnvironmentVariable($Matches[1],$Matches[2],'Process')}}
        Remove-Item -LiteralPath $bootstrap
    }
    $sdk=$settings.AndroidSdk
    if(!$sdk){$sdk=$env:ANDROID_HOME};if(!$sdk){$sdk=$env:ANDROID_SDK_ROOT}
    if(!$sdk){$sdk=Join-Path $env:LOCALAPPDATA 'Android/Sdk'}
    $env:ANDROID_HOME=$sdk;$env:ANDROID_SDK_ROOT=$sdk
    $env:ANDROID_NDK_HOME=Join-Path $sdk 'ndk/28.2.13676358'
    foreach($relative in @('platforms/android-35/android.jar','ndk/28.2.13676358/toolchains/llvm/prebuilt/windows-x86_64/bin/clang.exe')){
        if(!(Test-Path -LiteralPath (Join-Path $sdk $relative))){throw "Android SDK incompleto: $relative. Consulte docs/releases.md."}
    }
    $signer=Find-ReleaseFile 'apksigner.bat' @((Join-Path $sdk 'build-tools/35.0.0/apksigner.bat'))
    $align=Find-ReleaseFile 'zipalign.exe' @((Join-Path $sdk 'build-tools/35.0.0/zipalign.exe'))
    $adb=Find-ReleaseFile 'adb.exe' @((Join-Path $sdk 'platform-tools/adb.exe'))
    $emulator=Find-ReleaseFile 'emulator.exe' @((Join-Path $sdk 'emulator/emulator.exe'))
    $avdManagers=@(Get-ChildItem -LiteralPath (Join-Path $sdk 'cmdline-tools') -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | ForEach-Object {Join-Path $_.FullName 'bin/avdmanager.bat'})
    $avdManager=Find-ReleaseFile 'avdmanager.bat' $avdManagers
    if(!(Test-Path -LiteralPath (Join-Path $sdk 'system-images/android-35/google_apis/x86_64/system.img'))){
        throw 'Instale a imagem system-images;android-35;google_apis;x86_64 para o teste de interface Android.'
    }
    $gradle=Find-ReleaseFile 'gradle.bat' @($settings.Gradle,(Join-Path $Root 'android/gradlew.bat'))
    if($settings.GradleUserHome){$env:GRADLE_USER_HOME=$settings.GradleUserHome}
    if($settings.AndroidUserHome){$env:ANDROID_USER_HOME=$settings.AndroidUserHome}
    $nsis=Find-ReleaseFile 'makensis.exe' @($settings.Nsis,(Join-Path $Root 'target/nsis/compiler/makensis.exe'),(Join-Path ${env:ProgramFiles(x86)} 'NSIS/makensis.exe'))
    $null=Invoke-ReleaseCommand 'Rustfmt' $cargo @('fmt','--version') $true
    $null=Invoke-ReleaseCommand 'Clippy' $cargo @('clippy','--version') $true
    $null=Invoke-ReleaseCommand 'CargoNdk' $cargo @('ndk','--version') $true
    $targets=Invoke-ReleaseCommand 'AndroidRustTarget' rustup @('target','list','--installed') $true
    if($targets -notmatch '(?m)^aarch64-linux-android\r?$' -or $targets -notmatch '(?m)^x86_64-linux-android\r?$'){
        throw 'Execute rustup target add aarch64-linux-android x86_64-linux-android.'
    }
    $null=Invoke-ReleaseCommand 'BranchName' git @('check-ref-format','--branch',$TargetBranch) $true
    $origin=Invoke-ReleaseCommand 'Origin' git @('config','--get','remote.origin.url') $true
    if($origin -notmatch '^(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)([\w.-]+)/([\w.-]+?)(?:\.git)?/?$'){throw 'origin precisa ser um repositorio github.com por HTTPS ou SSH, sem credenciais na URL.'}
    $repo="$($Matches[1])/$($Matches[2])"
    $permission=Invoke-ReleaseCommand 'RepositoryPermission' $gh @('api',"repos/$repo",'--jq','.permissions.push') $true
    if($permission -ne 'true'){throw 'A conta do gh precisa de permissao de escrita neste repositorio. Execute gh auth login.'}
    $user=(Invoke-ReleaseCommand 'GitHubAccount' $gh @('api','user','--jq','{login: .login, id: .id}') $true)|ConvertFrom-Json
    $null=Invoke-ReleaseCommand 'Fetch' git @('fetch','origin',$TargetBranch) $true
    $null=Invoke-ReleaseCommand 'RemoteBase' git @('merge-base','--is-ancestor',"origin/$TargetBranch",'HEAD') $true
    $releases=Invoke-ReleaseCommand 'ReleaseVersions' $gh @('api','--paginate','--slurp',"repos/$repo/releases?per_page=100") $true
    $known=[Collections.Generic.List[object]]::new()
    foreach($page in ($releases | ConvertFrom-Json)){foreach($release in $page){$known.Add(@{tag_name=$release.tag_name;draft=[bool]$release.draft;prerelease=[bool]$release.prerelease})}}
    $tags=Invoke-ReleaseCommand 'ReservedTags' git @('ls-remote','--tags','origin','refs/tags/v*','refs/tags/android-v*') $true
    foreach($line in ($tags -split "`n")){if($line -match '\srefs/tags/((?:android-)?v\d+\.\d+\.\d+)$'){$known.Add(@{tag_name=$Matches[1];draft=$false;prerelease=$false})}}
    $versions=Join-Path $Root 'target/local-release/versions.json'
    [IO.File]::WriteAllText($versions,(ConvertTo-Json -InputObject @($known.ToArray()) -Depth 4),[Text.UTF8Encoding]::new($false))
    $manifest=[IO.File]::ReadAllText((Join-Path $Root 'src/native-prototype/Cargo.toml'))
    if($manifest -notmatch '(?m)^version\s*=\s*"([0-9.]+)"'){throw 'Versao base nao encontrada.'}
    $baseline=$Matches[1]
    $arguments=@('scripts/local-release.mjs','plan',$versions,$baseline)
    if($RequestedVersion){$arguments+=$RequestedVersion}
    $planVersion=(Invoke-ReleaseCommand 'NextVersion' $node $arguments $true)|ConvertFrom-Json
    $author=@(& git config user.name) -join ''
    $email=@(& git config user.email) -join ''
    if(!$author){$author=$user.login};if(!$email){$email="$($user.id)+$($user.login)@users.noreply.github.com"}
    $plan=@{Root=$Root;Version=$planVersion.version;Code=$planVersion.code;Repository=$repo;Branch=$TargetBranch;Author=$author;Email=$email;Cargo=$cargo;Node=$node;Gh=$gh;Gradle=$gradle;Nsis=$nsis;ApkSigner=$signer;ZipAlign=$align;Adb=$adb;Emulator=$emulator;AvdManager=$avdManager}
    foreach($pair in @(@('HostTarget','target/local-release/host'),@('WindowsTarget','target/native-prototype'),@('AndroidTarget','android/rust/target'))){
        $name=$pair[0];$plan[$name]=if($settings[$name]){$settings[$name]}else{Join-Path $Root $pair[1]}
    }
    $null=Get-ReleaseSnapshot $Root
    return $plan
}

if($MyInvocation.InvocationName -ne '.'){
    $root=Split-Path -Parent $PSScriptRoot
    $logs=Join-Path $root 'target/local-release/logs'
    $null=New-Item -ItemType Directory -Path $logs -Force
    $log=Join-Path $logs ((Get-Date -Format 'yyyyMMdd-HHmmss')+'-'+[Guid]::NewGuid().ToString('N').Substring(0,8)+'.log')
    $mutex=[Threading.Mutex]::new($false,'Local\LiraCleanRelease')
    $locked=$false;$transcribing=$false;$code=0
    Push-Location -LiteralPath $root
    try {
        try{$locked=$mutex.WaitOne(0)}catch [Threading.AbandonedMutexException]{$locked=$true}
        if(!$locked){throw 'Outra publicacao local do Lira ja esta em execucao.'}
        Start-Transcript -LiteralPath $log | Out-Null;$transcribing=$true
        $plan=Get-LocalReleasePlan $root $Version $Branch
        Write-Host "Destino: $($plan.Repository), branch $Branch, versao $($plan.Version)." -ForegroundColor Green
        if($CheckOnly){Write-Host 'Pre-requisitos conferidos. Nenhuma compilacao, commit, push ou release foi executada.'}
        else{Invoke-LocalReleasePipeline $plan -BuildOnly:$BuildOnly}
    } catch {Write-Host $_.Exception.Message -ForegroundColor Red;$code=1}
    finally {
        if($transcribing){Stop-Transcript | Out-Null}
        if($locked){$mutex.ReleaseMutex()};$mutex.Dispose();Pop-Location
        Write-Host "Log: $log"
    }
    exit $code
}
