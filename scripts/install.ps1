# Installs the poolgate command for the current user on Windows, from the release archives of
# https://github.com/Djomobil/poolgate. Runs in Windows PowerShell 5.1 and PowerShell 7:
#
#   irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
#
# Settings, all optional, read from environment variables:
#   POOLGATE_INSTALL_VERSION         release to install, e.g. 0.2.0 or v0.2.0 (default: the latest)
#   POOLGATE_INSTALL_DIR             folder for the program (default: %LOCALAPPDATA%\Programs\poolgate)
#   POOLGATE_INSTALL_BASE_URL        where the release files are fetched from: a URL or a local
#                                    folder holding them (for mirrors and tests)
#   POOLGATE_INSTALL_NO_MODIFY_PATH  set to 1 to leave the user PATH unchanged
#
# The archive is checked against its published SHA-256 before it is unpacked. No administrator
# rights are needed: the script writes only the install folder and the user's own PATH, and
# running it again upgrades in place. The only program run after the download is
# `poolgate --version`.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    $Repo = 'Djomobil/poolgate'
    $Bin = 'poolgate'
    $Target = 'x86_64-pc-windows-msvc'

    # Returns PathValue with Entry appended, or $null when Entry is already one of its folders
    # (compared case-insensitively, with environment variables expanded and without a
    # trailing backslash).
    function Add-PathEntry {
        param([string]$PathValue, [string]$Entry)
        $wanted = $Entry.TrimEnd('\')
        $parts = @()
        if ($PathValue) {
            $parts = @($PathValue -split ';' | Where-Object { $_ -ne '' })
        }
        foreach ($part in $parts) {
            if ([Environment]::ExpandEnvironmentVariables($part).TrimEnd('\') -ieq $wanted) {
                return $null
            }
        }
        return ((@($parts) + $Entry) -join ';')
    }

    if ($PSVersionTable.PSEdition -eq 'Core' -and -not $IsWindows) {
        throw "poolgate install: this script is for Windows. On Linux or macOS run: curl -fsSL https://github.com/$Repo/releases/latest/download/install.sh | sh"
    }

    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    if ($arch -eq 'ARM64') {
        if ([Environment]::OSVersion.Version.Build -lt 22000) {
            throw 'poolgate install: Windows 10 on Arm cannot run x64 programs; poolgate needs Windows 11 on Arm or an x64 PC.'
        }
        Write-Host 'Windows on Arm: installing the x64 build, which Windows 11 runs through emulation.'
    } elseif ($arch -ne 'AMD64') {
        throw "poolgate install: no prebuilt poolgate for the processor '$arch'; it needs 64-bit Windows."
    }

    $version = 'latest'
    if ($env:POOLGATE_INSTALL_VERSION) {
        $version = 'v' + ($env:POOLGATE_INSTALL_VERSION.Trim() -replace '^[vV]', '')
        if ($version -notmatch '^v\d+\.\d+\.\d+$') {
            throw "poolgate install: POOLGATE_INSTALL_VERSION must look like 0.2.0 or v0.2.0, not '$($env:POOLGATE_INSTALL_VERSION)'."
        }
    }

    $dir = Join-Path $env:LOCALAPPDATA "Programs\$Bin"
    if ($env:POOLGATE_INSTALL_DIR) { $dir = $env:POOLGATE_INSTALL_DIR }
    $dir = [IO.Path]::GetFullPath($dir).TrimEnd('\')

    if ($env:POOLGATE_INSTALL_BASE_URL) {
        $base = $env:POOLGATE_INSTALL_BASE_URL.TrimEnd('/', '\')
    } elseif ($version -eq 'latest') {
        $base = "https://github.com/$Repo/releases/latest/download"
    } else {
        $base = "https://github.com/$Repo/releases/download/$version"
    }
    $baseIsFolder = ($base -notmatch '^[A-Za-z][A-Za-z0-9+.-]*://') -and (Test-Path -LiteralPath $base -PathType Container)

    # Windows PowerShell 5.1 may not offer TLS 1.2 by default, which GitHub requires.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $archive = "$Bin-$Target.zip"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("poolgate-install-" + [IO.Path]::GetRandomFileName())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $zip = Join-Path $tmp $archive
        $sumFile = Join-Path $tmp "$archive.sha256"
        Write-Host "Downloading $archive ($version) from $base"
        foreach ($pair in @(@($archive, $zip), @("$archive.sha256", $sumFile))) {
            if ($baseIsFolder) { $source = Join-Path $base $pair[0] } else { $source = "$base/$($pair[0])" }
            try {
                if ($baseIsFolder) {
                    Copy-Item -LiteralPath $source -Destination $pair[1]
                } else {
                    Invoke-WebRequest -UseBasicParsing -Uri $source -OutFile $pair[1]
                }
            } catch {
                throw "poolgate install: could not download ${source}: $($_.Exception.Message)"
            }
        }

        $expected = ''
        $sumText = (Get-Content -Raw -LiteralPath $sumFile)
        if ($sumText) { $expected = ($sumText.Trim() -split '\s+')[0].ToLowerInvariant() }
        if ($expected -notmatch '^[0-9a-f]{64}$') {
            throw "poolgate install: $archive.sha256 does not hold a SHA-256 checksum; nothing was installed."
        }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
        if ($expected -ne $actual) {
            throw "poolgate install: checksum mismatch for $archive (expected $expected, got $actual); nothing was installed."
        }
        Write-Host "Checksum verified: $actual"

        $unpacked = Join-Path $tmp 'unpacked'
        Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
        $newExe = Join-Path $unpacked "$Bin.exe"
        if (-not (Test-Path -LiteralPath $newExe -PathType Leaf)) {
            throw "poolgate install: $archive does not contain $Bin.exe; nothing was installed."
        }

        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $dest = Join-Path $dir "$Bin.exe"
        # A running exe cannot be overwritten but can be renamed: move the current one aside,
        # and remove what an earlier upgrade moved aside once it is no longer in use.
        Get-ChildItem -LiteralPath $dir -Filter "$Bin.exe.*.old" -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
        $aside = $null
        if (Test-Path -LiteralPath $dest) {
            $aside = "$dest.$([Guid]::NewGuid().ToString('N')).old"
            Move-Item -LiteralPath $dest -Destination $aside
        }
        try {
            Copy-Item -LiteralPath $newExe -Destination $dest
        } catch {
            if ($aside) { Move-Item -LiteralPath $aside -Destination $dest -Force }
            throw "poolgate install: could not write ${dest}: $($_.Exception.Message)"
        }
        if ($aside) { Remove-Item -LiteralPath $aside -Force -ErrorAction SilentlyContinue }

        foreach ($notice in @('LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-LICENSES.html')) {
            $from = Join-Path $unpacked $notice
            if (Test-Path -LiteralPath $from) { Copy-Item -LiteralPath $from -Destination (Join-Path $dir $notice) -Force }
        }
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }

    if ($env:POOLGATE_INSTALL_NO_MODIFY_PATH -eq '1') {
        Write-Host "Your PATH was left unchanged (POOLGATE_INSTALL_NO_MODIFY_PATH=1)."
    } else {
        # The user PATH is read and written raw, so that %VARIABLES% in it stay unexpanded and
        # the value keeps its REG_EXPAND_SZ type.
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        try {
            $userPath = [string]$envKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $newUserPath = Add-PathEntry -PathValue $userPath -Entry $dir
            if ($null -ne $newUserPath) {
                $envKey.SetValue('Path', $newUserPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                Write-Host "Added $dir to your user PATH."
            }
        } finally {
            $envKey.Close()
        }
        if ($null -ne $newUserPath) {
            # Setting a user variable through .NET broadcasts WM_SETTINGCHANGE, which makes
            # Explorer and terminals opened from now on read the new PATH.
            [Environment]::SetEnvironmentVariable('POOLGATE_INSTALL_REFRESH', '1', 'User')
            [Environment]::SetEnvironmentVariable('POOLGATE_INSTALL_REFRESH', $null, 'User')
        }
    }
    # This PowerShell session can use the command right away.
    $sessionPath = Add-PathEntry -PathValue $env:Path -Entry $dir
    if ($null -ne $sessionPath) { $env:Path = $sessionPath }

    $installed = (& $dest --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or -not $installed) {
        throw "poolgate install: $dest was installed but does not run on this system."
    }
    Write-Host ''
    Write-Host "Installed $installed in $dest"
    Write-Host ''
    Write-Host 'Next, connect this computer to your poolgate server:'
    Write-Host '  poolgate setup'
    Write-Host 'or paste the complete command shown by the server''s web UI when you create this computer''s key.'
}
