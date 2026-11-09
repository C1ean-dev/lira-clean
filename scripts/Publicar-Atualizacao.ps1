param([switch]$CheckOnly,[switch]$BuildOnly,[switch]$SetupOnly,[string]$Version,[string]$Branch='main')
$ErrorActionPreference='Stop'
. (Join-Path $PSScriptRoot 'release-local-core.ps1')

. (Join-Path $PSScriptRoot 'release-setup.ps1')

function Read-LocalReleaseSettings([string]$Root){
    $settings=@{}
    $config=Join-Path $Root 'release.local.json'
    if(Test-Path -LiteralPath $config){
        $json=Get-Content -LiteralPath $config -Raw | ConvertFrom-Json
        foreach($item in $json.PSObject.Properties){$settings[$item.Name]=$item.Value}
    }
    return $settings
}

function Get-LocalReleasePlan {
    param([string]$Root,[string]$RequestedVersion,[string]$TargetBranch,[hashtable]$Settings,[hashtable]$Tools)
    $node=$Tools.Node
    $gh=$Tools.Gh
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
    $plan=@{Root=$Root;Version=$planVersion.version;Code=$planVersion.code;Repository=$repo;Branch=$TargetBranch;Author=$author;Email=$email;}+$Tools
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
        if($SetupOnly -and ($CheckOnly -or $BuildOnly)){throw 'Use -SetupOnly separadamente.'}
        $settings=Read-LocalReleaseSettings $root
        $tools=Get-LocalReleaseTools $root $settings -Install:(!$CheckOnly)
        if($SetupOnly){
            Write-Host 'Ferramentas de publicacao prontas.' -ForegroundColor Green
        } else {
            $plan=Get-LocalReleasePlan $root $Version $Branch $settings $tools
            Write-Host "Destino: $($plan.Repository), branch $Branch, versao $($plan.Version)." -ForegroundColor Green
            if($CheckOnly){Write-Host 'Pre-requisitos conferidos. Nenhuma compilacao, commit, push ou release foi executada.'}
            else{Invoke-LocalReleasePipeline $plan -BuildOnly:$BuildOnly}
        }
    } catch {Write-Host $_.Exception.Message -ForegroundColor Red;$code=1}
    finally {
        if($transcribing){Stop-Transcript | Out-Null}
        if($locked){$mutex.ReleaseMutex()};$mutex.Dispose();Pop-Location
        Write-Host "Log: $log"
    }
    exit $code
}
