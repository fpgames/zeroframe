# Run by CI: install, install again (an update), and leave the rest of the user's PATH as it was.
$ErrorActionPreference = 'Stop'
$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
$key.SetValue('Path', '%USERPROFILE%\mine', [Microsoft.Win32.RegistryValueKind]::ExpandString)
Get-Content -Raw install.ps1 | Invoke-Expression
Get-Content -Raw install.ps1 | Invoke-Expression
zeroframe --version
if ($LASTEXITCODE -ne 0) { throw 'zeroframe does not run' }
$path = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
if ($path -ne "%USERPROFILE%\mine;$env:LOCALAPPDATA\ZeroFrame\bin") { throw "PATH was changed otherwise: $path" }
