# Run after a locked x64 MSVC release build. -Sign requires the Azure CLI service connection.
[CmdletBinding()]
param(
    [string]$Bin,
    [string]$Out,
    [switch]$Sign
)
$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$root = (Resolve-Path "$PSScriptRoot\..").Path
if (!$Bin) { $Bin = "$root\target\release" }
if (!$Out) { $Out = "$root\target\windows" }
$manifest = Get-Content -LiteralPath "$root\Cargo.toml" -Raw
if ($manifest -notmatch '(?m)^\[workspace\.package\]\s*\r?\nversion = "(\d+\.\d+\.\d+)"') {
    throw 'Expected a three-part workspace version for Windows Installer.'
}
$version = $Matches[1]
$work = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
$payload = New-Item -ItemType Directory -Path "$work\payload" -Force

function Get-NuGetTool([string]$Name, [string]$Release, [string]$Sha256) {
    $url = "https://api.nuget.org/v3-flatcontainer/$Name/$Release/$Name.$Release.nupkg"
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile "$work\$Name.zip"
    if ((Get-FileHash "$work\$Name.zip").Hash -ne $Sha256) { throw "Unexpected $Name package hash." }
    Expand-Archive -LiteralPath "$work\$Name.zip" -DestinationPath "$work\$Name"
}

function Set-NovaSignature([string]$Path) {
    & $tool sign /fd SHA256 /tr http://timestamp.acs.microsoft.com /td SHA256 /dlib $dlib /dmdf "$work\signing.json" $Path
    if ($LASTEXITCODE) { throw "Could not sign $Path." }
    & $tool verify /pa /all /tw $Path
    if ($LASTEXITCODE) { throw "Signature or timestamp verification failed for $Path." }
}

try {
    foreach ($file in 'nova-desktop.exe', 'nova.exe') {
        $path = Join-Path $Bin $file
        $bytes = [IO.File]::ReadAllBytes((Resolve-Path $path).Path)
        $pe = [BitConverter]::ToInt32($bytes, 0x3c)
        if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x4550 -or [BitConverter]::ToUInt16($bytes, $pe + 4) -ne 0x8664) {
            throw "$file is not an x64 Windows executable."
        }
        Copy-Item -LiteralPath $path -Destination $payload
    }
    Copy-Item -LiteralPath "$root\LICENSE" -Destination $payload
    Get-NuGetTool wix 5.0.2 f30ef0c74e2a986126539c5780be93ac24e8136eaf723b1937b26272703ae173
    if ($Sign) {
        if (!$env:NOVA_SIGNING_ENDPOINT -or !$env:NOVA_SIGNING_ACCOUNT -or !$env:NOVA_SIGNING_PROFILE) {
            throw "Missing Azure Artifact Signing configuration."
        }
        Get-NuGetTool microsoft.trusted.signing.client 1.0.95 3bfcf1e0a3cb42af1692f0a8ed45c15de070c2de86f28a59b2795d904d8a920f
        $dlib = "$work\microsoft.trusted.signing.client\bin\x64\Azure.CodeSigning.Dlib.dll"
        $tool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" |
            Where-Object { [version]$_.Directory.Parent.Name -ge [version]'10.0.22621.0' } |
            Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
            Select-Object -First 1 -ExpandProperty FullName
        if (!$tool) { throw 'Install a Windows SDK with x64 SignTool (10.0.22621 or later).' }
        @{
            Endpoint = $env:NOVA_SIGNING_ENDPOINT
            CodeSigningAccountName = $env:NOVA_SIGNING_ACCOUNT
            CertificateProfileName = $env:NOVA_SIGNING_PROFILE
            ExcludeCredentials = @('EnvironmentCredential', 'ManagedIdentityCredential', 'WorkloadIdentityCredential',
                'SharedTokenCacheCredential', 'VisualStudioCredential', 'VisualStudioCodeCredential',
                'AzurePowerShellCredential', 'AzureDeveloperCliCredential', 'InteractiveBrowserCredential')
        } | ConvertTo-Json | Set-Content -Encoding Ascii "$work\signing.json"
        Set-NovaSignature "$payload\nova.exe"
        Set-NovaSignature "$payload\nova-desktop.exe"
    }
    $msi = "$payload\Nova-$version-x64.msi"
    & "$work\wix\tools\net6.0\any\wix.exe" build "$PSScriptRoot\Nova.wxs" -arch x64 -d "Version=$version" `
        -d "Payload=$payload" -d "Icon=$root\crates\nova-desktop\icons\nova.ico" `
        -intermediateFolder "$work\obj" -pdbtype none -o $msi
    if ($LASTEXITCODE) { throw 'WiX build failed.' }
    if ($Sign) { Set-NovaSignature $msi }
    $checksums = Get-ChildItem -File $payload | Sort-Object Name | ForEach-Object {
        "{0}  {1}" -f (Get-FileHash $_.FullName).Hash.ToLowerInvariant(), $_.Name
    }
    [IO.File]::WriteAllText("$payload\SHA256SUMS", ($checksums -join "`n") + "`n", [Text.Encoding]::ASCII)
    $destination = New-Item -ItemType Directory -Path $Out -Force
    Copy-Item -Path "$payload\*" -Destination $destination -Force
    Write-Output "Windows packages in $destination"
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
