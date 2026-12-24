# An administrative extraction is safe on a developer PC. Only install on a fresh CI agent.
[CmdletBinding()]
param([string]$Out, [switch]$Install)

$ErrorActionPreference = 'Stop'
if (!$Out) { $Out = "$PSScriptRoot\..\target\windows" }
$packages = @(Get-ChildItem -Path $Out -Filter 'Nova-*-x64.msi')
if ($packages.Count -ne 1) { throw "Expected one Nova MSI in $Out." }
$msi = $packages[0].FullName
$work = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
New-Item -ItemType Directory -Path $work | Out-Null

function Invoke-Installer([string]$Operation, [string]$Properties = '') {
    $log = "$work\$Operation.log"
    $arguments = "/$Operation `"$msi`" /qn /norestart /l*v `"$log`" $Properties"
    $process = Start-Process msiexec.exe -ArgumentList $arguments -Wait -PassThru
    if ($process.ExitCode) {
        Get-Content $log -Tail 60
        throw "Windows Installer returned $($process.ExitCode)."
    }
}

function Test-Payload([string]$Folder) {
    foreach ($file in 'nova.exe', 'nova-cli.exe', 'LICENSE') {
        if ((Get-FileHash "$Folder\$file").Hash -ne (Get-FileHash "$Out\$file").Hash) {
            throw "The MSI payload differs for $file."
        }
    }
    $env:NOVA_KEYSTORE = '0'
    $env:DBUS_SESSION_BUS_ADDRESS = 'unix:path=/dev/null'
    $env:NOVA_DATA_DIR = "$work\profile"
    & "$Folder\nova-cli.exe" --version
    if ($LASTEXITCODE) { throw 'CLI smoke test failed.' }
}

try {
    Invoke-Installer a "TARGETDIR=`"$work\extract`""
    $exe = @(Get-ChildItem "$work\extract" -Recurse -Filter nova.exe)
    if ($exe.Count -ne 1) { throw 'Desktop executable missing or duplicated.' }
    Test-Payload $exe[0].DirectoryName

    if ($Install) {
        $folder = "$env:ProgramFiles\Tensorworks\Nova"
        $shortcut = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'Nova.lnk'
        if ($env:TF_BUILD -ne 'True' -or (Test-Path $folder) -or (Test-Path $shortcut)) {
            throw 'Installation tests require a clean Azure Pipelines agent.'
        }
        Invoke-Installer i
        try {
            Test-Payload $folder
            if (!(Test-Path $shortcut)) { throw 'Start menu shortcut missing.' }
        } finally {
            Invoke-Installer x
        }
        if ((Test-Path $folder) -or (Test-Path $shortcut)) { throw 'Uninstall left files behind.' }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
