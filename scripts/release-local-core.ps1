$ErrorActionPreference='Stop'

function Get-ReleaseHash([string]$Path){
    $stream=[IO.File]::OpenRead($Path)
    $algorithm=[Security.Cryptography.SHA256]::Create()
    try{return [BitConverter]::ToString($algorithm.ComputeHash($stream)).Replace('-','')}
    finally{$algorithm.Dispose();$stream.Dispose()}
}

function Invoke-ReleaseCommand {
    param([string]$Name,[string]$File,[string[]]$Arguments,[bool]$Capture=$false)
    Write-Host "`n[$Name]" -ForegroundColor Cyan
    # Windows PowerShell represents native stderr as ErrorRecord even on success.
    # Log it alongside stdout and let the native exit code decide failure.
    $command=(Get-Command $File -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $ErrorActionPreference='Continue'
    $global:LASTEXITCODE=-1
    $output=@(& $command @Arguments 2>&1 | ForEach-Object {
        if($Capture -and $_ -isnot [Management.Automation.ErrorRecord]){$_}
        else{Write-Host $_}
    })
    if($LASTEXITCODE -ne 0){throw "$Name falhou (codigo $LASTEXITCODE)."}
    if($Capture){return ($output -join "`n")}
}

function Get-ReleaseSnapshot {
    param([string]$Root)
    Push-Location -LiteralPath $Root
    try {
        $tracked=@(& git -c core.quotepath=false ls-files)
        if($LASTEXITCODE -ne 0){throw 'Nao foi possivel listar os arquivos do projeto.'}
        $new=@(& git -c core.quotepath=false ls-files --others --exclude-standard -- src android scripts tests ui desktop docs services .github Publicar-Atualizacao.cmd release.local.example.json)
        if($LASTEXITCODE -ne 0){throw 'Nao foi possivel listar os fontes novos.'}
        $snapshot=@{}
        foreach($path in @($tracked+$new | Where-Object {$_} | Sort-Object -Unique)){
            if($path -eq 'release.local.json' -or $path -match '[\x00-\x1f"]' -or $path -match '(?i)(^|/)\.env(?:$|\.(?!example$))|\.(pem|key|pfx|p12|jks|keystore)$|(^|/)(id_rsa|id_ed25519|credentials)$'){
                throw "Arquivo potencialmente sensivel no conjunto de fontes: $path. Remova-o do Git ou adicione-o ao .gitignore antes de publicar."
            }
            $snapshot[$path]=if(Test-Path -LiteralPath $path -PathType Leaf){Get-ReleaseHash (Join-Path $Root $path)}else{'deleted'}
        }
        return $snapshot
    } finally {Pop-Location}
}

function Assert-ReleaseSnapshot {
    param([hashtable]$Expected,[hashtable]$Actual)
    if($Expected.Count -ne $Actual.Count){throw 'Os fontes mudaram durante a compilacao. Execute novamente.'}
    foreach($path in $Expected.Keys){if(!$Actual.ContainsKey($path) -or $Actual[$path] -cne $Expected[$path]){throw "Fonte alterado durante a compilacao: $path. Execute novamente."}}
}

function Invoke-LocalReleasePipeline {
    param([hashtable]$Plan,[scriptblock]$Run=${function:Invoke-ReleaseCommand},[switch]$BuildOnly)
    function Step([string]$Name,[string]$File,[string[]]$Arguments,[switch]$Capture){& $Run $Name $File $Arguments ([bool]$Capture)}
    $root=$Plan.Root
    $version=$Plan.Version
    $runId=if($Plan.RunId){$Plan.RunId}else{[Guid]::NewGuid().ToString('N')}
    $output=Join-Path $root "dist/releases/$version/$runId"
    $windows=Join-Path $output 'windows'
    $android=Join-Path $output 'android'
    $package=Join-Path $output 'package'
    $installer='Lira-Clean-Nativo-Windows-x64-Setup.exe'
    $apk='Lira-Clean-Android-ARM64-preview.apk'
    foreach($directory in @($windows,$android,$package)){$null=New-Item -ItemType Directory -Path $directory -Force}
    Push-Location -LiteralPath $root
    try {
        $before=Get-ReleaseSnapshot $root
        $head=Step 'SourceHead' git @('rev-parse','HEAD') -Capture
        $env:CARGO_TARGET_DIR=$Plan.HostTarget
        $env:CARGO_PROFILE_RELEASE_STRIP='symbols'
        $env:LIRA_RELEASE_VERSION=$version
        foreach($manifest in @('Cargo.toml','android/rust/Cargo.toml','src/native-prototype/Cargo.toml')){
            Step 'Format' $Plan.Cargo @('fmt','--manifest-path',$manifest,'--','--check')
        }
        Step 'CoreClippy' $Plan.Cargo @('clippy','--locked','--release','--all-features','--all-targets','--','-D','warnings')
        Step 'CoreTests' $Plan.Cargo @('test','--locked','--release','--all-features')
        Step 'MobileTests' $Plan.Cargo @('test','--locked','--release','--manifest-path','android/rust/Cargo.toml')
        Step 'MobileClippy' $Plan.Cargo @('clippy','--locked','--release','--manifest-path','android/rust/Cargo.toml','--all-targets','--','-D','warnings')
        Step 'BuildTestRelay' $Plan.Cargo @('build','--release','--locked','--features','native-media','--bin','lira-p2p-node')
        Step 'BuildTestPeer' $Plan.Cargo @('build','--release','--locked','--manifest-path','android/rust/Cargo.toml','--example','test_peer')
        $nodeTests=@(Get-ChildItem -LiteralPath (Join-Path $root 'tests') -Filter '*.test.mjs' -File | Sort-Object Name | ForEach-Object {$_.FullName})
        Step 'NodeTests' $Plan.Node (@('--test')+$nodeTests)
        $env:CARGO_TARGET_DIR=$Plan.WindowsTarget
        Step 'WindowsTests' $Plan.Cargo @('test','--locked','--release','--manifest-path','src/native-prototype/Cargo.toml','--bin','lira-native')
        Step 'WindowsClippy' $Plan.Cargo @('clippy','--locked','--release','--manifest-path','src/native-prototype/Cargo.toml','--all-targets','--','-D','warnings')
        Step 'BuildWindows' $Plan.Cargo @('build','--locked','--release','--manifest-path','src/native-prototype/Cargo.toml','--bin','lira-native','--timings')
        $native=Join-Path $package 'target/native-prototype'
        $null=New-Item -ItemType Directory -Path (Join-Path $native 'release') -Force
        $nativeExe=Join-Path $native 'release/lira-native.exe'
        Copy-Item -LiteralPath (Join-Path $Plan.WindowsTarget 'release/lira-native.exe') -Destination $nativeExe
        Step 'WindowsResources' $Plan.Node @('scripts/windows-resources.cjs','src/native-prototype/Cargo.toml',$native)
        foreach($relative in @('desktop/lira.ico','ui/assets/Martian-OFL.txt','ui/assets/Pixelify-OFL.txt')){
            $destination=Join-Path $package $relative
            $null=New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force
            Copy-Item -LiteralPath (Join-Path $root $relative) -Destination $destination
        }
        $spelling=Join-Path $package 'src/native-prototype/assets/spelling'
        $null=New-Item -ItemType Directory -Path $spelling -Force
        Copy-Item -LiteralPath (Join-Path $root 'src/native-prototype/assets/spelling/pt-BR') -Destination $spelling -Recurse
        $null=New-Item -ItemType Directory -Path (Join-Path $package 'dist') -Force
        Step 'PackageWindows' $Plan.Nsis @("/DROOT=$package",'/DNATIVE_APP',"/DAPP_VERSION=$version",'src/native-prototype/installer.nsi')
        Copy-Item -LiteralPath (Join-Path $package "dist/$installer") -Destination $windows
        $relay=Join-Path $Plan.HostTarget 'release/lira-p2p-node.exe'
        Copy-Item -LiteralPath $relay -Destination (Join-Path $native 'release/lira-p2p-node.exe')
        $appHash=Get-ReleaseHash $nativeExe
        foreach($journey in @('onboarding','lira','context','reports','updates','catalogs','room-host','tray')){
            Step "WindowsUI:$journey" powershell.exe @('-NoLogo','-NoProfile','-STA','-ExecutionPolicy','Bypass','-File',"tests/native-$journey.e2e.ps1",'-Executable',$nativeExe)
        }
        if((Get-ReleaseHash $nativeExe) -cne $appHash){throw 'O executavel Windows foi alterado durante os testes de interface.'}
        $env:CARGO_TARGET_DIR=$Plan.AndroidTarget
        Step 'BuildAndroid' $Plan.Cargo @('ndk','--platform','26','-t','arm64-v8a','-t','x86_64','-o','android/app/src/main/jniLibs','build','--release','--locked','--manifest-path','android/rust/Cargo.toml','--timings')
        Step 'AndroidClippy' $Plan.Cargo @('ndk','--platform','26','-t','arm64-v8a','clippy','--release','--locked','--manifest-path','android/rust/Cargo.toml','--','-D','warnings')
        Step 'AndroidNotices' $Plan.Node @('scripts/android-notices.mjs')
        $gradleArgs=@('-p','android','--no-daemon',"-PliraVersionName=$version-preview","-PliraVersionCode=$($Plan.Code)")
        Step 'PackageAndroidTests' $Plan.Gradle ($gradleArgs+@('-PliraAbis=arm64-v8a,x86_64','assembleDebug','assembleAndroidTest','lintDebug'))
        Step 'AndroidUI' powershell.exe @('-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File','scripts/Test-AndroidRelease.ps1','-Adb',$Plan.Adb,'-Emulator',$Plan.Emulator,'-AvdManager',$Plan.AvdManager,'-Node',$Plan.Node,'-Relay',$relay,'-Peer',(Join-Path $Plan.HostTarget 'release/examples/test_peer.exe'),'-ReportDirectory',(Join-Path $output 'android-ui'))
        Step 'PackageAndroid' $Plan.Gradle ($gradleArgs+@('-PliraAbis=arm64-v8a','assembleDebug'))
        Copy-Item -LiteralPath (Join-Path $root 'android/app/build/outputs/apk/debug/app-debug.apk') -Destination (Join-Path $android $apk)
        Step 'ApkSignature' $Plan.ApkSigner @('verify','--verbose',(Join-Path $android $apk))
        Step 'ApkAlignment' $Plan.ZipAlign @('-c','-P','16','4',(Join-Path $android $apk))
        Step 'WindowsChecksum' $Plan.Node @('scripts/local-release.mjs','checksum',$windows,$installer)
        Step 'AndroidChecksum' $Plan.Node @('scripts/local-release.mjs','checksum',$android,$apk)
        Assert-ReleaseSnapshot $before (Get-ReleaseSnapshot $root)
        if((Step 'CheckHead' git @('rev-parse','HEAD') -Capture) -cne $head){throw 'O commit mudou durante os testes. Execute novamente.'}
        if($BuildOnly){Write-Host "Build e testes concluidos. Pacotes em $output. Nada foi enviado ao GitHub.";return}
        $paths=@($before.Keys | Sort-Object)
        $pathList=Join-Path $output 'sources.list'
        [IO.File]::WriteAllText($pathList,($paths -join [char]0)+[char]0,[Text.UTF8Encoding]::new($false))
        Step 'StageSources' git @('--literal-pathspecs','add','-A',"--pathspec-from-file=$pathList",'--pathspec-file-nul')
        Step 'CheckUnstaged' git @('diff','--quiet')
        $staged=Step 'StagedSources' git @('diff','--cached','--name-only') -Capture
        if($staged){
            Step 'CommitSources' git @('-c',"user.name=$($Plan.Author)",'-c',"user.email=$($Plan.Email)",'commit','-m',"release: v$version")
        }
        $sha=Step 'ReleaseCommit' git @('rev-parse','HEAD') -Capture
        if($sha -notmatch '^[a-f0-9]{40}$'){throw 'Commit de publicacao invalido.'}
        $committed=@{}
        foreach($path in $before.Keys){if($before[$path] -cne 'deleted'){$committed[$path]=$before[$path]}}
        Assert-ReleaseSnapshot $committed (Get-ReleaseSnapshot $root)
        $windowsTag="v$version"
        $androidTag="android-v$version"
        Step 'PushSources' git @('push','--atomic','origin',"${sha}:refs/heads/$($Plan.Branch)","${sha}:refs/tags/$windowsTag","${sha}:refs/tags/$androidTag")
        foreach($tag in @($windowsTag,$androidTag)){
            $resolvedCommit=Step 'VerifyRemoteCommit' $Plan.Gh @('api',"repos/$($Plan.Repository)/commits/$tag",'--jq','.sha') -Capture
            if($resolvedCommit -cne $sha){throw "O GitHub nao confirmou o commit testado em $tag."}
        }
        $notes=Join-Path $output 'release-notes.md'
        $body="Lira Clean $version`n`nCompilacao local do commit $sha. Testes Rust, Node, Clippy, lint Android e testes de interface Windows e Android aprovados. O percurso Android usa a variante x86_64 no emulador.`n`nInstalador Windows x64 e APK Android ARM64 com licencas e SHA-256. O APK de previa usa a chave de depuracao persistente desta maquina.`n"
        [IO.File]::WriteAllText($notes,$body,[Text.UTF8Encoding]::new($false))
        Step 'DraftWindows' $Plan.Gh @('release','create',$windowsTag,(Join-Path $windows $installer),(Join-Path $windows 'SHA256SUMS.txt'),'--repo',$Plan.Repository,'--draft','--latest=false','--verify-tag','--title',"Lira Clean Nativo $version",'--notes-file',$notes)
        Step 'DraftAndroid' $Plan.Gh @('release','create',$androidTag,(Join-Path $android $apk),(Join-Path $android 'SHA256SUMS.txt'),'--repo',$Plan.Repository,'--draft','--prerelease','--latest=false','--verify-tag','--title',"Lira Clean Android $version - Previa",'--notes-file',$notes)
        foreach($item in @(@($windowsTag,$installer,$windows),@($androidTag,$apk,$android))){
            $tag=$item[0];$filename=$item[1];$localDirectory=$item[2]
            $download=Join-Path $output "verified/$tag"
            $null=New-Item -ItemType Directory -Path $download -Force
            Step 'DownloadDraft' $Plan.Gh @('release','download',$tag,'--repo',$Plan.Repository,'--dir',$download,'--pattern',$filename,'--pattern','SHA256SUMS.txt')
            Step 'VerifyDownload' $Plan.Node @('scripts/local-release.mjs','verify',$download,$filename)
            if((Get-ReleaseHash (Join-Path $download $filename)) -cne (Get-ReleaseHash (Join-Path $localDirectory $filename))){
                throw "O download de $filename difere da compilacao local."
            }
        }
        Step 'PublishAndroid' $Plan.Gh @('release','edit',$androidTag,'--repo',$Plan.Repository,'--draft=false','--prerelease','--latest=false')
        Step 'PublishWindows' $Plan.Gh @('release','edit',$windowsTag,'--repo',$Plan.Repository,'--draft=false','--latest')
        Write-Host "`nPublicado:`nhttps://github.com/$($Plan.Repository)/releases/tag/$windowsTag`nhttps://github.com/$($Plan.Repository)/releases/tag/$androidTag" -ForegroundColor Green
    } finally {Pop-Location}
}
