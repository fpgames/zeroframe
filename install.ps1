# Install or update ZeroFrame on Windows (x64):
#   irm https://raw.githubusercontent.com/fpgames/zeroframe/main/install.ps1 | iex
# $env:ZEROFRAME_INSTALL_DIR chooses another folder, $env:ZEROFRAME_VERSION another version (e.g. v0.1.13).
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'https://github.com/fpgames/zeroframe'
    $file = 'zeroframe-windows-x64.zip'
    $dir = if ($env:ZEROFRAME_INSTALL_DIR) { $env:ZEROFRAME_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'ZeroFrame\bin' }
    $version = if ($env:ZEROFRAME_VERSION) { $env:ZEROFRAME_VERSION } else { 'latest' }
    $base = if ($version -eq 'latest') { "$repo/releases/latest/download" } else { "$repo/releases/download/$version" }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('zeroframe-' + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Write-Host "Downloading ZeroFrame ($version)..."
        Invoke-WebRequest -UseBasicParsing "$base/$file" -OutFile "$tmp\$file"
        Invoke-WebRequest -UseBasicParsing "$base/SHA256SUMS.txt" -OutFile "$tmp\SHA256SUMS.txt"
        $line = Get-Content "$tmp\SHA256SUMS.txt" | Where-Object { $_ -match "\s$([regex]::Escape($file))\s*$" } | Select-Object -First 1
        $wanted = if ($line) { ($line -split '\s+')[0] } else { '' }
        $got = (Get-FileHash "$tmp\$file" -Algorithm SHA256).Hash
        if (-not $wanted -or $wanted -ne $got) { throw 'the download is damaged (checksum differs); nothing was installed' }

        Expand-Archive "$tmp\$file" -DestinationPath "$tmp\new"
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $exe = Join-Path $dir 'zeroframe.exe'
        # A running program cannot be overwritten, but it can be moved out of the way.
        Get-ChildItem $dir -Filter 'zeroframe.exe.old-*' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
        if (Test-Path $exe) { Move-Item $exe "$exe.old-$([guid]::NewGuid().ToString('N'))" }
        Move-Item "$tmp\new\zeroframe.exe" $exe
        Get-ChildItem $dir -Filter 'zeroframe.exe.old-*' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
        Write-Host "Installed $(& $exe --version) in $dir"

        # Read and written as it is stored: entries such as %USERPROFILE%\... must stay that way.
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        $user = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if (($user -split ';') -notcontains $dir) {
            $new = (@($user.TrimEnd(';'), $dir) | Where-Object { $_ }) -join ';'
            $key.SetValue('Path', $new, [Microsoft.Win32.RegistryValueKind]::ExpandString)
            # Tells running programs that the environment changed.
            [Environment]::SetEnvironmentVariable('ZEROFRAME_INSTALLED', $null, 'User')
            Write-Host 'Added that folder to your PATH; terminals opened from now on know `zeroframe`.'
        }
        $key.Close()
        if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
        Write-Host 'Next: zeroframe setup            (adds it to the AI agents on this computer)'
        Write-Host 'Optional: zeroframe doctor --fix (installs elevated helper once for administrator games)'
    }
    finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
}
