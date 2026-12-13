#Requires -Version 5.1
# Install the latest release for the current user; no administrator required.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $arch = $env:PROCESSOR_ARCHITEW6432
    if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
    if ($env:OS -ne 'Windows_NT' -or $arch -ne 'AMD64') {
        throw "Unsupported platform: $($env:OS)/$arch. Windows x86_64 is required."
    }
    if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is not set.' }

    $installDir = Join-Path $env:LOCALAPPDATA 'engawa\bin'
    $installed = Join-Path $installDir 'engawa.exe'
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('engawa-install-' + [Guid]::NewGuid())
    $staged = $null
    $originalProtocol = [Net.ServicePointManager]::SecurityProtocol
    try {
        [Net.ServicePointManager]::SecurityProtocol = $originalProtocol -bor [Net.SecurityProtocolType]::Tls12
        New-Item -ItemType Directory -Path $tmp | Out-Null
        $archive = Join-Path $tmp 'engawa.zip'
        $url = 'https://github.com/yukimemi/engawa/releases/latest/download/engawa-x86_64-pc-windows-msvc.zip'
        Write-Host 'Downloading the latest engawa for Windows x86_64...'
        Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing -TimeoutSec 300
        Expand-Archive -LiteralPath $archive -DestinationPath $tmp
        $binary = Join-Path $tmp 'engawa.exe'
        & $binary --version
        if ($LASTEXITCODE -ne 0) { throw 'The downloaded engawa could not run.' }

        New-Item -ItemType Directory -Path $installDir -Force | Out-Null
        $staged = Join-Path $installDir ('.engawa-' + [Guid]::NewGuid() + '.exe')
        Copy-Item -LiteralPath $binary -Destination $staged
        # Replace in place without deleting the old binary first. A locked binary fails.
        if ([IO.File]::Exists($installed)) {
            [IO.File]::Replace($staged, $installed, [NullString]::Value)
        }
        else {
            [IO.File]::Move($staged, $installed)
        }
        $staged = $null

        $environmentKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        try {
            # Preserve references such as %USERPROFILE% in the user PATH.
            $userPath = $environmentKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            if (($userPath -split ';') -notcontains $installDir) {
                $newPath = if ([string]::IsNullOrEmpty($userPath)) { $installDir } else { "$userPath;$installDir" }
                if (-not ('EngawaInstaller.NativeMethods' -as [type])) {
                    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
namespace EngawaInstaller {
    public static class NativeMethods {
        [DllImport("user32.dll", CharSet = CharSet.Auto)]
        public static extern IntPtr SendMessageTimeout(
            IntPtr hWnd, uint msg, UIntPtr wParam, string lParam,
            uint flags, uint timeout, out UIntPtr result);
    }
}
'@
                }
                $environmentKey.SetValue('Path', $newPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                $result = [UIntPtr]::Zero
                [void][EngawaInstaller.NativeMethods]::SendMessageTimeout(
                    [IntPtr]0xffff, 0x001a, [UIntPtr]::Zero, 'Environment',
                    0x0002, 5000, [ref]$result)
            }
        }
        finally {
            $environmentKey.Dispose()
        }
        if (($env:Path -split ';') -notcontains $installDir) {
            $env:Path = "$installDir;$env:Path"
        }
        Write-Host "Installed to $installed"
        Write-Host 'The install directory is on PATH in this PowerShell session. Reopen Neovim or other running apps to pick up the change.'
    }
    finally {
        [Net.ServicePointManager]::SecurityProtocol = $originalProtocol
        if ($staged -and (Test-Path -LiteralPath $staged)) {
            Remove-Item -LiteralPath $staged -Force
        }
        if (Test-Path -LiteralPath $tmp) {
            Remove-Item -LiteralPath $tmp -Recurse -Force
        }
    }
}
