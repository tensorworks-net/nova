$ErrorActionPreference = 'Stop'
$name = 'TensorworksNova'
$exe = $env:NOVA_INSTALL_EXE
$base = Join-Path $env:ProgramData 'TensorworksNova'
$sc = Join-Path $env:SystemRoot 'System32\sc.exe'
function Invoke-ServiceControl {
    & $sc @args
    if ($LASTEXITCODE) { throw "Service configuration failed ($LASTEXITCODE)" }
}
if ($env:NOVA_INSTALL_ACTION -eq 'uninstall') {
    Stop-Service -Name $name
    Invoke-ServiceControl delete $name
    exit
}
if (Get-Service -Name $name -ErrorAction SilentlyContinue) { throw 'Uninstall the existing service first' }
if (!$exe.StartsWith(($env:ProgramFiles + '\'), [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Use the installed nova.exe under Program Files'
}
$line = '"{0}" --windows-service --data-dir "{1}\profile" --master-key-file "{1}\master.key" serve' -f $exe,$base
New-Service -Name $name -BinaryPathName $line -StartupType Disabled
try {
    Invoke-ServiceControl config $name obj= "NT SERVICE\$name"
    Invoke-ServiceControl sidtype $name unrestricted
    if (!(Test-Path $base)) { New-Item -ItemType Directory -Path $base | Out-Null }
    $dir = Get-Item -LiteralPath $base -Force
    if ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Invalid service directory' }
    $acl = Get-Acl $base
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin 'S-1-5-18','S-1-5-32-544',[Security.Principal.WindowsIdentity]::GetCurrent().User.Value) { throw 'Untrusted service directory' }
    $acl.SetAccessRuleProtection($true,$false)
    foreach ($rule in $acl.Access) { $acl.RemoveAccessRuleAll($rule) }
    foreach ($sid in 'S-1-5-18','S-1-5-32-544') {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.SecurityIdentifier]::new($sid),'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
    }
    $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new("NT SERVICE\$name",'ReadAndExecute','ContainerInherit,ObjectInherit','None','Allow'))
    Set-Acl $base $acl
    if (!(Test-Path "$base\master.key")) {
        if (Test-Path "$base\profile\service-key.id") { throw 'Restore the original master.key' }
        & $exe init-service-key "$base\master.key"
        if ($LASTEXITCODE) { throw 'Cannot create service credential' }
    }
    if (!(Test-Path "$base\profile")) { New-Item -ItemType Directory -Path "$base\profile" | Out-Null }
    & icacls.exe "$base\profile" /grant "NT SERVICE\${name}:(OI)(CI)M"
    if ($LASTEXITCODE) { throw 'Cannot grant profile access' }
    Invoke-ServiceControl failure $name reset= 86400 actions= restart/10000/restart/30000/restart/60000
    Invoke-ServiceControl failureflag $name 1
    Set-Service -Name $name -StartupType Automatic
    Start-Service -Name $name
} catch {
    Invoke-ServiceControl delete $name
    throw
}
