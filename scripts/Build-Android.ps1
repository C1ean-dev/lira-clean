param(
    [string]$SdkRoot=$env:ANDROID_HOME,
    [string]$NdkVersion='28.2.13676358',
    [string[]]$Architectures=@('arm64-v8a'),
    [string]$Gradle,
    [switch]$Tests,
    [switch]$UnsignedRelease
)
$ErrorActionPreference='Stop'
$root=Split-Path -Parent $PSScriptRoot
if(!$Gradle){$Gradle=Join-Path $root 'android\gradlew.bat'}
if(!$SdkRoot -or !(Test-Path -LiteralPath $SdkRoot)){throw 'Informe -SdkRoot com o Android SDK (API 35, build-tools 35.0.0 e NDK 28.2.13676358).'}
foreach($abi in $Architectures){if($abi -notin @('arm64-v8a','x86_64')){throw "ABI não suportada: $abi"}}
$env:ANDROID_HOME=(Resolve-Path -LiteralPath $SdkRoot).Path
$env:ANDROID_NDK_HOME=Join-Path $env:ANDROID_HOME "ndk\$NdkVersion"
if(!(Test-Path -LiteralPath $env:ANDROID_NDK_HOME)){throw "Instale ndk;$NdkVersion pelo sdkmanager."}
$target=Join-Path $root 'android\rust\target'
$env:CARGO_BUILD_BUILD_DIR=$target
$ndkArgs=@('ndk','--platform','26','-o',(Join-Path $root 'android\app\src\main\jniLibs'))
foreach($abi in $Architectures){$ndkArgs+=@('-t',$abi)}
Push-Location $root
try {
    & cargo @ndkArgs build --release --locked --manifest-path android/rust/Cargo.toml --target-dir $target
    if($LASTEXITCODE -ne 0){throw 'Falha na compilação Rust Android.'}
    & node scripts/android-notices.mjs
    if($LASTEXITCODE -ne 0){throw 'Falha ao preparar os avisos das dependências Android.'}
    # cargo-ndk/rust-lld defaults align loadable segments to 16 KB for modern Android.
    $gradleArgs=@('-p',(Join-Path $root 'android'),'--no-daemon',('-PliraAbis='+($Architectures -join ',')))
    $gradleArgs+= $(if($UnsignedRelease){'assembleRelease'}else{'assembleDebug'})
    if($Tests){$gradleArgs+='assembleAndroidTest'}
    & $Gradle @gradleArgs
    if($LASTEXITCODE -ne 0){throw 'Falha ao empacotar o APK Android.'}
    $destination=Join-Path $root 'dist\android';$null=New-Item -ItemType Directory -Path $destination -Force
    $variant=if($UnsignedRelease){'release\app-release-unsigned.apk'}else{'debug\app-debug.apk'}
    $name=if($UnsignedRelease){'Lira-Clean-Android-unsigned.apk'}else{'Lira-Clean-Android-preview.apk'}
    Copy-Item -LiteralPath (Join-Path $root "android\app\build\outputs\apk\$variant") -Destination (Join-Path $destination $name) -Force
    Get-FileHash -LiteralPath (Join-Path $destination $name) -Algorithm SHA256
} finally {Pop-Location}
