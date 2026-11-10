param([Parameter(Mandatory=$true)][string]$Repository,[Parameter(Mandatory=$true)][string]$Sandbox,
    [switch]$PrepareOnly,[string]$ScenarioList,[string]$ResultPath)
$ErrorActionPreference='Stop'
. (Join-Path $Repository 'scripts/release-local-core.ps1')
$results=@()
function Put([string]$Path,[string]$Value){$null=[IO.Directory]::CreateDirectory((Split-Path -Parent $Path));[IO.File]::WriteAllText($Path,$Value,[Text.UTF8Encoding]::new($false))}
$allScenarios=@('success','test-failure','windows-ui-failure','android-ui-failure','source-change','corrupt-apk','corrupt-installer','build-only','secret')
$scenarios=if($ScenarioList){@($ScenarioList.Split(','))}else{$allScenarios}
foreach($scenario in $scenarios){if($scenario -notin $allScenarios){throw "Cenario desconhecido: $scenario"}}
$template=Join-Path $Sandbox 'source-template'
$remoteTemplate=Join-Path $Sandbox 'remote-template.git'
$initialPath=Join-Path $Sandbox 'initial-head.txt'
if(!(Test-Path -LiteralPath $initialPath)){
    $null=[IO.Directory]::CreateDirectory($template)
    $emptyTemplate=Join-Path $Sandbox 'empty-git-template'
    $null=[IO.Directory]::CreateDirectory($emptyTemplate)
    Push-Location -LiteralPath $template
    try{
        Put (Join-Path $template '.gitignore') "/target/`n/dist/`n/android/app/build/`n"
        foreach($path in @('README.md','Cargo.toml','android/rust/Cargo.toml','src/native-prototype/Cargo.toml','src/native-prototype/installer.nsi','src/native-prototype/assets/spelling/pt-BR/license','desktop/lira.ico','ui/assets/Martian-OFL.txt','ui/assets/Pixelify-OFL.txt','tests/sample.test.mjs')){Put (Join-Path $template $path) 'fixture'}
        foreach($path in @('scripts/local-release.mjs','scripts/release-policy.mjs')){Put (Join-Path $template $path) ([IO.File]::ReadAllText((Join-Path $Repository $path)))}
        & git init -q "--template=$emptyTemplate"
        & git config commit.gpgsign false
        & git add -- .
        & git -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm initial
        if($LASTEXITCODE -ne 0){throw 'Falha ao criar repositorio temporario.'}
        $initial=(& git rev-parse HEAD) -join ''
        & git init --bare -q "--template=$emptyTemplate" $remoteTemplate
        if($LASTEXITCODE -ne 0){throw 'Falha ao criar remoto temporario.'}
        Put $initialPath $initial
    }finally{Pop-Location}
}
if($PrepareOnly){return}
$initial=[IO.File]::ReadAllText($initialPath)
$nodePath=(Get-Command node.exe).Source
Write-Output 'LIRA_RELEASE_FIXTURE_READY'
foreach($scenario in $scenarios){
    $timer=[Diagnostics.Stopwatch]::StartNew()
    $root=Join-Path $Sandbox $scenario
    # Copy the tiny Git fixtures, including hidden files, with separate mutable
    # indexes/objects/remotes for every scenario. Never share Git worktrees.
    Copy-Item -LiteralPath $template -Destination $root -Recurse -Force
    $remote=Join-Path $Sandbox "$scenario-remote.git"
    Copy-Item -LiteralPath $remoteTemplate -Destination $remote -Recurse -Force
    $config=Join-Path $root '.git/config'
    [IO.File]::AppendAllText($config,("`n[remote `"origin`"]`n`turl = `"{0}`"`n" -f $remote.Replace('\','/')),[Text.UTF8Encoding]::new($false))
    Push-Location -LiteralPath $root
    try {
        Put (Join-Path $root 'README.md') 'new release'
        Put (Join-Path $root 'scripts/new-source.mjs') 'export {}'
        Put (Join-Path $root 'avatar.png') 'personal file must stay untracked'
        if($scenario -eq 'secret'){Put (Join-Path $root 'scripts/private.pem') 'secret fixture'}
        $plan=@{Root=$root;RunId='fixture';Version='1.2.3';Code=1002003;Repository='fixture/repo';Branch='main';Author='Fixture';Email='fixture@example.invalid';Cargo='fake-cargo';Node=$nodePath;Gh='fake-gh';Gradle='fake-gradle';Nsis='fake-nsis';ApkSigner='fake-signer';ZipAlign='fake-align';HostTarget=(Join-Path $root 'target/host');WindowsTarget=(Join-Path $root 'target/windows');AndroidTarget=(Join-Path $root 'target/android')}
        $output=Join-Path $root 'dist/releases/1.2.3/fixture'
        $installer='Lira-Clean-Nativo-Windows-x64-Setup.exe'
        $apk='Lira-Clean-Android-ARM64-preview.apk'
        $files=@($installer,$apk,'SHA256SUMS.txt')
        $draft=Join-Path $Sandbox "$scenario-draft"
        $plan.Adb='fake-adb';$plan.Emulator='fake-emulator';$plan.AvdManager='fake-avdmanager'
        $script:calls=[Collections.Generic.List[string]]::new()
        $runner={
            param($Name,$File,$Arguments,$Capture)
            $script:calls.Add($Name)
            if($scenario -eq 'test-failure' -and $Name -eq 'CoreTests'){throw 'fixture test failure'}
            if($scenario -eq 'windows-ui-failure' -and $Name -eq 'WindowsUI:lira'){throw 'fixture Windows UI failure'}
            if($scenario -eq 'android-ui-failure' -and $Name -eq 'AndroidUI'){throw 'fixture Android UI failure'}
            if($Name -eq 'NodeTests' -and $scenario -eq 'source-change'){Put (Join-Path $root 'README.md') 'concurrent edit'}
            if($Name -in @('SourceHead','CheckHead','StageSources','CheckUnstaged','StagedSources','CommitSources','ReleaseCommit','PushSources')){
                $value=@(& git @Arguments);if($LASTEXITCODE -ne 0){throw "fixture git failed: $Name"};if($Capture){return ($value -join "`n")};return
            }
            if($Name -eq 'BuildWindows'){Put (Join-Path $plan.WindowsTarget 'release/lira-native.exe') 'MZ-app'}
            if($Name -eq 'BuildTestRelay'){Put (Join-Path $plan.HostTarget 'release/lira-p2p-node.exe') 'MZ-relay'}
            if($Name -like 'WindowsUI:*'){
                $exe=$Arguments[-1]
                if(!($exe.StartsWith($output)) -or [IO.File]::ReadAllText($exe) -cne 'MZ-app'){throw 'A interface nao usou o executavel empacotado.'}
            }
            if($Name -eq 'PackageAndroidTests' -and '-PliraAbis=arm64-v8a,x86_64' -notin $Arguments){throw 'O pacote de teste nao inclui a arquitetura do emulador.'}
            if($Name -eq 'AndroidUI' -and ('-Emulator' -notin $Arguments -or 'fake-emulator' -notin $Arguments)){throw 'O teste Android nao recebeu o emulador isolado.'}
            if($Name -eq 'PackageWindows'){
                $package=$Arguments[0].Substring('/DROOT='.Length)
                Put (Join-Path $package 'dist/Lira-Clean-Nativo-Windows-x64-Setup.exe') 'MZ-installer'
            }
            if($Name -eq 'PackageAndroid'){
                if('-PliraVersionName=1.2.3-preview' -notin $Arguments -or '-PliraVersionCode=1002003' -notin $Arguments){throw 'Versao Android nao foi aplicada ao pacote.'}
                $path=Join-Path $root 'android/app/build/outputs/apk/debug/app-debug.apk'
                $null=New-Item -ItemType Directory -Path (Split-Path -Parent $path) -Force
                [IO.File]::WriteAllBytes($path,[byte[]]@(80,75,3,4,0,0,0,0))
            }
            if($Name -in @('ReleaseChecksums','VerifyDownload')){
                Invoke-ReleaseCommand $Name $File $Arguments $false;return
            }
            if($Name -eq 'VerifyRemoteCommit'){
                $tag=$Arguments[1].Split('/')[-1]
                $value=@(& git "--git-dir=$remote" rev-parse "refs/tags/$tag")
                if($LASTEXITCODE -ne 0){throw 'Tag de publicacao ausente.'}
                return ($value -join '')
            }
            if($Name -eq 'DraftRelease'){
                if($Arguments[2] -cne 'v1.2.3' -or '--draft' -notin $Arguments -or '--prerelease' -in $Arguments){throw 'Rascunho precisa usar a tag estavel.'}
                $assets=@($Arguments[3..5] | ForEach-Object {Split-Path -Leaf $_})
                if(($assets -join '|') -cne ($files -join '|')){throw 'Os dois pacotes e os checksums precisam estar no mesmo rascunho.'}
                $null=New-Item -ItemType Directory -Path $draft
                Copy-Item -LiteralPath $Arguments[3..5] -Destination $draft
            }
            if($Name -eq 'DownloadDraft'){
                if($Arguments[2] -cne 'v1.2.3'){throw 'Download precisa usar a tag do rascunho.'}
                $directory=$Arguments[[Array]::IndexOf($Arguments,'--dir')+1]
                for($i=0;$i -lt $Arguments.Count;$i++){
                    if($Arguments[$i] -eq '--pattern'){Copy-Item -LiteralPath (Join-Path $draft $Arguments[$i+1]) -Destination $directory}
                }
                if($scenario -eq 'corrupt-apk'){[IO.File]::AppendAllText((Join-Path $directory $apk),'tampered')}
                if($scenario -eq 'corrupt-installer'){[IO.File]::AppendAllText((Join-Path $directory $installer),'tampered')}
            }
            if($Name -eq 'PublishRelease'){
                if($Arguments[2] -cne 'v1.2.3' -or '--draft=false' -notin $Arguments -or '--latest' -notin $Arguments -or '--prerelease' -in $Arguments){throw 'Publicacao precisa promover o mesmo rascunho a release estavel.'}
            }
        }
        $failure=$null
        try{Invoke-LocalReleasePipeline $plan $runner -BuildOnly:($scenario -eq 'build-only')}catch{$failure=$_.Exception.Message}
        $published=@($script:calls | Where-Object {$_ -like 'Publish*'}).Count
        if($scenario -eq 'success'){
            if($failure -or $published -ne 1){throw "Success path failed: $failure"}
            $releaseSteps=@($script:calls | Where-Object {$_ -in @('DraftRelease','DownloadDraft','VerifyDownload','PublishRelease')})
            if(($releaseSteps -join '|') -cne 'DraftRelease|DownloadDraft|VerifyDownload|PublishRelease'){throw 'A release precisa ser criada e verificada uma vez antes de publicar.'}
            $journeys=@($script:calls | Where-Object {$_ -like 'WindowsUI:*'})
            if($journeys.Count -ne 8 -or !$script:calls.Contains('AndroidUI') -or $script:calls.IndexOf('AndroidUI') -gt $script:calls.IndexOf('PushSources')){throw 'Publicacao sem todos os testes de interface.'}
            $finalHead=(& git rev-parse HEAD) -join ''
            if($finalHead -eq $initial){throw 'Automatic source commit missing.'}
            if(((& git "--git-dir=$remote" rev-parse refs/heads/main) -join '') -ne $finalHead){throw 'O push nao enviou o commit testado.'}
            if(((& git "--git-dir=$remote" tag --list) -join '|') -cne 'v1.2.3'){throw 'O push precisa criar uma unica tag de release.'}
            if(((& git ls-files scripts/new-source.mjs) -join '') -ne 'scripts/new-source.mjs'){throw 'New source file missing from commit.'}
        } elseif($scenario -eq 'build-only'){
            if($failure -or $published -ne 0 -or $script:calls.Contains('PushSources') -or ((& git rev-parse HEAD) -join '') -ne $initial){throw 'BuildOnly changed git or published.'}
        } else {
            if(!$failure -or $published -ne 0){throw "Failure did not stop publication: $scenario"}
            if($scenario -notlike 'corrupt-*' -and ($script:calls.Contains('PushSources') -or $script:calls.Contains('CommitSources'))){throw 'A falha deveria impedir commit e push.'}
            if($scenario -eq 'windows-ui-failure' -and $failure -cne 'fixture Windows UI failure'){throw $failure}
            if($scenario -eq 'android-ui-failure' -and $failure -cne 'fixture Android UI failure'){throw $failure}
            if($scenario -like 'corrupt-*' -and (!$script:calls.Contains('VerifyDownload') -or $failure -notmatch '^VerifyDownload falhou')){throw "Falha esperada ao verificar download: $failure"}
        }
        if(((& git ls-files avatar.png) -join '') -ne ''){throw 'Personal untracked avatar was committed.'}
        $results+=@{scenario=$scenario;passed=$true;durationMs=[Math]::Round($timer.Elapsed.TotalMilliseconds)}
    } finally {Pop-Location}
}
if(!$ResultPath){$ResultPath=Join-Path $Sandbox 'results.json'}
ConvertTo-Json -InputObject @($results) | Set-Content -LiteralPath $ResultPath -Encoding utf8
Write-Output 'Publicacao local E2E: sucesso, falhas, integridade, concorrencia e arquivos pessoais passaram.'
