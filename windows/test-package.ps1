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
    $sources = @{ 'nova.exe' = 'nova-desktop.exe'; 'bin\nova.exe' = 'nova.exe'; 'LICENSE' = 'LICENSE' }
    foreach ($file in $sources.Keys) {
        if ((Get-FileHash "$Folder\$file").Hash -ne (Get-FileHash "$Out\$($sources[$file])").Hash) {
            throw "The MSI payload differs for $file."
        }
    }
    $env:NOVA_KEYSTORE = '0'
    $env:DBUS_SESSION_BUS_ADDRESS = 'unix:path=/dev/null'
    $env:NOVA_DATA_DIR = "$work\profile"
    $version = & "$Folder\bin\nova.exe" --version
    if ($LASTEXITCODE -or $version -notmatch '^nova \d+\.\d+\.\d+$') { throw 'CLI smoke test failed.' }
}

function Get-MachinePathEntries {
    [Environment]::GetEnvironmentVariable('Path', 'Machine') -split ';' |
        Where-Object { $_ } | ForEach-Object { $_.TrimEnd('\') }
}

try {
    Invoke-Installer a "TARGETDIR=`"$work\extract`""
    $exe = @(Get-ChildItem "$work\extract" -Recurse -Filter nova.exe |
        Where-Object { $_.Directory.Name -ne 'bin' })
    if ($exe.Count -ne 1) { throw 'Desktop executable missing or duplicated.' }
    Test-Payload $exe[0].DirectoryName

    if ($Install) {
        $folder = "$env:ProgramFiles\Tensorworks\Nova"
        $shortcut = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) 'Nova.lnk'
        $hosted = $env:TF_BUILD -eq 'True' -or $env:RUNNER_ENVIRONMENT -eq 'github-hosted'
        $before = @(Get-MachinePathEntries)
        if (!$hosted -or (Test-Path $folder) -or (Test-Path $shortcut) -or $before -contains "$folder\bin") {
            throw 'Installation tests require a clean CI agent.'
        }
        $originalPath = $env:Path
        Invoke-Installer i
        try {
            Test-Payload $folder
            if (!(Test-Path $shortcut)) { throw 'Start menu shortcut missing.' }
            # The running shell still has its original PATH after installation.
            $env:Path = (Get-MachinePathEntries) -join ';'
            if ($env:Path -ne (($before + "$folder\bin") -join ';')) { throw 'Expected Nova appended to the machine PATH.' }
            if ((Get-Command nova -CommandType Application).Path -ne "$folder\bin\nova.exe") {
                throw 'nova did not resolve to the installed executable.'
            }
        } finally {
            $env:Path = $originalPath
            Invoke-Installer x
        }
        if ((Test-Path $folder) -or (Test-Path $shortcut)) { throw 'Uninstall left files behind.' }
        if (((Get-MachinePathEntries) -join ';') -ne ($before -join ';')) { throw 'Uninstall did not restore PATH.' }
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
